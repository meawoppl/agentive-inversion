//! Targeted receipt proposals, including archived mail and mail absent from ingestion.
//! Sending is a separate, opt-in capability; ordinary cron grants remain proposal-only.
use super::{
    auth::Principal,
    models::{ActionRow, IdRow},
    work::validate_reference,
};
use crate::{
    db,
    error::{ApiError, ApiResult},
    models::NewEmail,
    pollers::gmail_client::{EmailMessage, GmailClient},
    AppState,
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Extension, Json,
};
use chrono::Utc;
use diesel::{
    sql_query,
    sql_types::{Array, Bool, Text, Uuid as SqlUuid},
    OptionalExtension,
};
use diesel_async::{AsyncConnection, RunQueryDsl};
use shared_types::connector::{
    ActionInfo, ActionRequest, AutoArchiveCategory, AutoArchiveRequest, Effect,
    ReceiptForwardApproval, ReceiptForwardRequest,
};
use uuid::Uuid;

fn authorize(p: &Principal, account: Uuid) -> ApiResult<Uuid> {
    p.scope("sources:read")?;
    p.scope("work:write")?;
    p.scope("actions:propose")?;
    p.account(account)?;
    p.connection()
}
fn validate(input: &ReceiptForwardRequest) -> ApiResult<()> {
    validate_reference(&input.repository_commit, &input.repository_path)?;
    if input.gmail_id.is_empty()
        || input.gmail_id.len() > 128
        || !input.gmail_id.bytes().all(|b| b.is_ascii_hexdigit())
        || input.reason.trim().is_empty()
        || input.reason.len() > 8000
    {
        return Err(ApiError::bad_request(
            "A Gmail message ID and bounded receipt rationale are required",
        ));
    }
    Ok(())
}
fn decision(input: &ReceiptForwardApproval) -> AutoArchiveRequest {
    AutoArchiveRequest {
        category: AutoArchiveCategory::ExplicitUserRequest,
        reason: input.user_request.clone(),
        reviewed_at: input.reviewed_at,
        thread_message_ids: input.thread_message_ids.clone(),
        task_ids: vec![],
    }
}
pub(super) fn check_thread(
    input: &ReceiptForwardApproval,
    source: &str,
    messages: &[EmailMessage],
    destination: &str,
) -> anyhow::Result<()> {
    super::autoarchive::check_thread(&decision(input), source, messages)?;
    let message = messages
        .iter()
        .find(|m| m.id == source)
        .ok_or_else(|| anyhow::anyhow!("Source missing"))?;
    anyhow::ensure!(
        !message.labels.iter().any(|l| l == "SENT"),
        "Cannot forward a sent message as an original receipt"
    );
    let destination = destination.to_lowercase();
    anyhow::ensure!(
        !messages.iter().any(|m| m.labels.iter().any(|l| l == "SENT")
            && m.to.iter().chain(m.cc.iter()).any(|a| a
                .to_lowercase()
                .split(['<', '>', ' ', ','])
                .any(|part| part == destination))),
        "Thread already contains a send to the receipt destination; inspect instead of resending"
    );
    Ok(())
}

pub async fn propose(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    Json(input): Json<ReceiptForwardRequest>,
) -> ApiResult<Json<ActionInfo>> {
    let cid = authorize(&p, input.account_id)?;
    validate(&input)?;
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .ok_or_else(|| ApiError::bad_request("Idempotency-Key required (1-200 bytes)"))?
        .to_string();
    // Replay succeeds without another provider read. Changed payloads cannot reuse keys.
    let mut c = state.pool.get().await?;
    if let Some(row) =
        sql_query("SELECT * FROM connector_actions WHERE connection_id=$1 AND idempotency_key=$2")
            .bind::<SqlUuid, _>(cid)
            .bind::<Text, _>(&key)
            .get_result::<ActionRow>(&mut c)
            .await
            .optional()?
    {
        let source = db::emails::get_by_id(&mut c, row.email_id).await?;
        let previous: ActionRequest = serde_json::from_str(&row.request_json)?;
        if source.account_id != input.account_id
            || source.gmail_id != input.gmail_id
            || !previous.claim_id.is_nil()
            || previous.reason != input.reason
            || previous.repository_commit != input.repository_commit
            || previous.repository_path != input.repository_path
            || row.kind != "forward_receipt"
        {
            return Err(ApiError::Conflict(
                "Idempotency key reused for a different request".into(),
            ));
        }
        return Ok(Json(row.try_into()?));
    }
    let account = db::google_accounts::get_by_id(&mut c, input.account_id).await?;
    drop(c);
    let gmail = GmailClient::from_account(&account).await?;
    let message = gmail.get_message(&input.gmail_id).await?;
    let messages = gmail.get_thread(&message.thread_id).await?;
    check_thread(
        &ReceiptForwardApproval {
            user_request: input.reason.clone(),
            reviewed_at: Utc::now(),
            thread_message_ids: messages.iter().map(|m| m.id.clone()).collect(),
        },
        &input.gmail_id,
        &messages,
        &crate::services::triage::forward_to_address(),
    )?;
    let row = store(&state, &p, &input, &key, &message).await?;
    state
        .review_events
        .publish(vec![input.account_id], Some(cid));
    Ok(Json(row.try_into()?))
}

/// Provider reads happen outside this transaction; this only records a proposal.
pub(super) async fn store(
    state: &AppState,
    p: &Principal,
    input: &ReceiptForwardRequest,
    key: &str,
    message: &EmailMessage,
) -> ApiResult<ActionRow> {
    let cid = authorize(p, input.account_id)?;
    validate(input)?;
    if message.id != input.gmail_id {
        return Err(ApiError::bad_request("Provider source mismatch"));
    }
    let destination = crate::services::triage::forward_to_address();
    if destination.contains(['\r', '\n']) || !destination.contains('@') {
        return Err(ApiError::Config("Invalid receipt destination".into()));
    }
    let mut c = state.pool.get().await?;
    c.transaction::<ActionRow,ApiError,_>(async move |c| {
        sql_query("SELECT id FROM connector_connections WHERE id=$1 AND revoked_at IS NULL AND expires_at>now() AND $2=ANY(account_ids) AND 'actions:propose'=ANY(scopes) AND 'work:write'=ANY(scopes) FOR UPDATE").bind::<SqlUuid,_>(cid).bind::<SqlUuid,_>(input.account_id).get_result::<IdRow>(&mut *c).await?;
        let new=NewEmail {account_id:input.account_id,gmail_id:message.id.clone(),thread_id:message.thread_id.clone(),history_id:message.history_id.map(|n|n as i64),subject:message.subject.clone(),from_address:message.from.clone(),from_name:None,to_addresses:message.to.iter().cloned().map(Some).collect(),cc_addresses:Some(message.cc.iter().cloned().map(Some).collect()),snippet:Some(message.snippet.clone()),body_text:message.body_text.clone(),body_html:message.body_html.clone(),labels:Some(message.labels.iter().cloned().map(Some).collect()),has_attachments:message.has_attachments,received_at:message.received_at.unwrap_or_else(Utc::now)};
        if let Some(inserted)=db::emails::insert(c,new).await? {
            sql_query("UPDATE emails SET archived_in_gmail=$2 WHERE id=$1").bind::<SqlUuid,_>(inserted.id).bind::<Bool,_>(!message.labels.iter().any(|l|l=="INBOX")).execute(&mut *c).await?;
        }
        let email=sql_query("SELECT id FROM emails WHERE account_id=$1 AND gmail_id=$2 FOR UPDATE").bind::<SqlUuid,_>(input.account_id).bind::<Text,_>(&input.gmail_id).get_result::<IdRow>(&mut *c).await?;
        let request=ActionRequest {email_id:email.id,claim_id:Uuid::nil(),reason:input.reason.clone(),repository_commit:input.repository_commit.clone(),repository_path:input.repository_path.clone(),effect:Effect::ForwardReceipt};
        let encoded=serde_json::to_string(&request)?;
        if let Some(previous)=sql_query("SELECT * FROM connector_actions WHERE connection_id=$1 AND idempotency_key=$2").bind::<SqlUuid,_>(cid).bind::<Text,_>(key).get_result::<ActionRow>(&mut *c).await.optional()? {
            if previous.request_json!=encoded{return Err(ApiError::Conflict("Idempotency key reused for a different request".into()));}return Ok(previous);
        }
        // Never create a second forward for the same original, even across connections.
        if let Some(previous)=sql_query("SELECT * FROM connector_actions WHERE email_id=$1 AND kind='forward_receipt' AND status NOT IN ('rejected','cancelled')").bind::<SqlUuid,_>(email.id).get_result::<ActionRow>(&mut *c).await.optional()? {
            return Err(ApiError::Conflict(format!("Receipt forward {} already exists ({})",previous.id,previous.status)));
        }
        sql_query("INSERT INTO connector_actions(id,connection_id,email_id,idempotency_key,request_json,kind,status,forward_to) VALUES($1,$2,$3,$4,$5,'forward_receipt','proposed',$6) RETURNING *").bind::<SqlUuid,_>(Uuid::new_v4()).bind::<SqlUuid,_>(cid).bind::<SqlUuid,_>(email.id).bind::<Text,_>(key).bind::<Text,_>(encoded).bind::<Text,_>(destination).get_result::<ActionRow>(&mut *c).await.map_err(Into::into)
    }).await
}

pub async fn queue(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
    Json(input): Json<ReceiptForwardApproval>,
) -> ApiResult<Json<ActionInfo>> {
    p.scope("actions:forward_receipts")?;
    let cid = p.connection()?;
    let encoded = serde_json::to_string(&input)?;
    let mut c = state.pool.get().await?;
    let row=c.transaction::<ActionRow,ApiError,_>(async move |c| {
        sql_query("SELECT id FROM connector_connections WHERE id=$1 AND revoked_at IS NULL AND expires_at>now() AND 'actions:forward_receipts'=ANY(scopes) FOR UPDATE").bind::<SqlUuid,_>(cid).get_result::<IdRow>(&mut *c).await?;
        let row=sql_query("SELECT a.* FROM connector_actions a JOIN emails e ON e.id=a.email_id JOIN connector_connections origin ON origin.id=a.connection_id WHERE a.id=$1 AND origin.owner_email=$2 AND origin.revoked_at IS NULL AND origin.expires_at>now() AND e.account_id=ANY($3) AND a.kind='forward_receipt' FOR UPDATE OF a").bind::<SqlUuid,_>(id).bind::<Text,_>(&p.email).bind::<Array<SqlUuid>,_>(&p.account_ids).get_result::<ActionRow>(&mut *c).await?;
        if let Some(previous)=&row.receipt_forward_approval_json {if previous==&encoded{return Ok(row);}return Err(ApiError::Conflict("Receipt authorization already recorded; inspect its outcome".into()));}
        if row.status!="proposed" {return Err(ApiError::Conflict("Only a pending receipt forward can be queued".into()));}
        super::autoarchive::validate(&decision(&input))?;
        sql_query("UPDATE connector_actions SET status='queued',receipt_forward_approval_json=$2,approved_by=$3,approved_connection_id=$4,updated_at=now() WHERE id=$1 RETURNING *").bind::<SqlUuid,_>(id).bind::<Text,_>(encoded).bind::<Text,_>(&p.email).bind::<SqlUuid,_>(cid).get_result::<ActionRow>(&mut *c).await.map_err(Into::into)
    }).await?;
    let source = db::emails::get_by_id(&mut c, row.email_id).await?;
    state
        .review_events
        .publish(vec![source.account_id], Some(cid));
    Ok(Json(row.try_into()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_grant_is_not_generic_approval() {
        let p = Principal {
            email: "a@example.com".into(),
            connection_id: Some(Uuid::new_v4()),
            account_ids: vec![],
            scopes: vec!["actions:forward_receipts".into()],
        };
        assert!(p.scope("actions:approve").is_err());
        assert!(authorize(&p, Uuid::new_v4()).is_err());
    }
    #[test]
    fn fresh_snapshot_required() {
        let mut input = ReceiptForwardApproval {
            user_request: "Forward this invoice to Ramp".into(),
            reviewed_at: Utc::now(),
            thread_message_ids: vec!["abc".into()],
        };
        assert!(super::super::autoarchive::validate(&decision(&input)).is_ok());
        input.reviewed_at -= chrono::Duration::minutes(16);
        assert!(super::super::autoarchive::validate(&decision(&input)).is_err());
    }
    #[test]
    fn thread_guard_covers_archived_receipts_changes_and_prior_sends() {
        let mut messages = vec![EmailMessage {
            id: "abc".into(),
            thread_id: "def".into(),
            subject: "Receipt".into(),
            from: "vendor@example.com".into(),
            to: vec!["owner@example.com".into()],
            cc: vec![],
            snippet: String::new(),
            body_text: None,
            body_html: None,
            received_at: None,
            history_id: None,
            labels: vec![],
            has_attachments: true,
        }];
        let mut input = ReceiptForwardApproval {
            user_request: "Forward this verified receipt".into(),
            reviewed_at: Utc::now(),
            thread_message_ids: vec!["abc".into()],
        };
        assert!(check_thread(
            &input,
            "abc",
            &messages,
            &crate::services::triage::forward_to_address()
        )
        .is_ok());
        input.thread_message_ids.push("new".into());
        assert!(check_thread(
            &input,
            "abc",
            &messages,
            &crate::services::triage::forward_to_address()
        )
        .is_err());
        input.thread_message_ids.pop();
        for label in ["SPAM", "TRASH", "DRAFT", "SENT"] {
            messages[0].labels = vec![label.into()];
            assert!(check_thread(
                &input,
                "abc",
                &messages,
                &crate::services::triage::forward_to_address()
            )
            .is_err());
        }
        messages[0].labels.clear();
        let mut sent = messages[0].clone();
        sent.id = "sent".into();
        sent.labels = vec!["SENT".into()];
        sent.to = vec![format!(
            "Ramp <{}>",
            crate::services::triage::forward_to_address()
        )];
        messages.push(sent);
        input.thread_message_ids.push("sent".into());
        assert!(check_thread(
            &input,
            "abc",
            &messages,
            &crate::services::triage::forward_to_address()
        )
        .is_err());
    }
}
