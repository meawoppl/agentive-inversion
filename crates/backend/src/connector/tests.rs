use super::auth::{hash, Principal};
#[test]
fn connection_cannot_approve_its_own_effects() {
    let p = Principal {
        email: "test@example.com".into(),
        connection_id: Some(uuid::Uuid::new_v4()),
        account_ids: vec![],
        scopes: vec!["actions:propose".into()],
    };
    assert!(p.admin().is_err());
    assert!(p.scope("actions:propose").is_ok());
    assert!(p.scope("legacy:export").is_err());
    assert!(p.account(uuid::Uuid::new_v4()).is_err());
}
#[test]
fn stored_token_digest_is_deterministic_and_not_the_secret() {
    assert_eq!(hash("secret"), hash("secret"));
    assert_ne!(hash("secret"), hash("different"));
    assert_eq!(hash("secret").len(), 64);
}

/// Run only against an isolated disposable database. The normal unit suite
/// remains database-free; CI runs this test in a dedicated Postgres service.
#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL"]
async fn connector_database_contract() {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use diesel::{
        sql_query,
        sql_types::{Text, Uuid as SqlUuid},
        Connection,
    };
    use diesel_async::{
        pooled_connection::{deadpool::Pool, AsyncDieselConnectionManager},
        RunQueryDsl,
    };
    use diesel_migrations::MigrationHarness;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tower::ServiceExt;
    use uuid::Uuid;
    let url = std::env::var("TEST_DATABASE_URL").expect("isolated TEST_DATABASE_URL required");
    let mut migration_conn = diesel::PgConnection::establish(&url).unwrap();
    migration_conn
        .run_pending_migrations(crate::db::MIGRATIONS)
        .unwrap();
    let pool = Pool::builder(AsyncDieselConnectionManager::new(url))
        .build()
        .unwrap();
    let cfg = crate::auth::types::AuthConfig {
        jwt_secret: "test-connector-secret-not-production".into(),
        allowed_emails: vec!["owner@example.com".into()],
        token_duration_days: 7,
        cookie_name: "auth_token".into(),
        google_client_id: "test".into(),
        google_client_secret: "test".into(),
        auth_redirect_uri: "http://localhost:3000/api/auth/callback".into(),
    };
    let admin = crate::auth::jwt::create_token(&cfg, "owner@example.com", None).unwrap();
    let state = crate::AppState {
        pool: pool.clone(),
        review_events: Default::default(),
        auth_config: Arc::new(cfg),
        triage_health: Arc::new(tokio::sync::RwLock::new(Default::default())),
    };
    let app = crate::build_app(
        state.clone(),
        &crate::config::Config {
            host: "127.0.0.1".into(),
            port: 3000,
            cors_allowed_origins: vec![],
        },
    );
    let mut c = pool.get().await.unwrap();
    sql_query("TRUNCATE connector_actions,connector_claims,connector_pairings,connector_connections,emails,google_accounts CASCADE").execute(&mut c).await.unwrap();
    let account = Uuid::new_v4();
    let other = Uuid::new_v4();
    for (id, email) in [(account, "owner@example.com"), (other, "other@example.com")] {
        sql_query("INSERT INTO google_accounts(id,email,refresh_token) VALUES($1,$2,'fake')")
            .bind::<SqlUuid, _>(id)
            .bind::<Text, _>(email)
            .execute(&mut c)
            .await
            .unwrap();
    }
    let email = Uuid::new_v4();
    let hidden = Uuid::new_v4();
    for (id, aid) in [(email, account), (hidden, other)] {
        sql_query("INSERT INTO emails(id,account_id,gmail_id,thread_id,subject,from_address,to_addresses,body_text,received_at) VALUES($1,$2,$3,'thread','Test','sender@example.com',ARRAY['owner@example.com'],'Private body',now())").bind::<SqlUuid,_>(id).bind::<SqlUuid,_>(aid).bind::<Text,_>(id.to_string()).execute(&mut c).await.unwrap();
    }
    sql_query("UPDATE emails SET processed=true WHERE id=$1")
        .bind::<SqlUuid, _>(email)
        .execute(&mut c)
        .await
        .unwrap();
    sql_query("INSERT INTO agent_decisions(id,source_type,source_id,decision_type,proposed_action,reasoning,confidence,status) VALUES($1,'email',$2,'archive','{}','legacy pending',0.9,'proposed')")
        .bind::<SqlUuid,_>(Uuid::new_v4()).bind::<SqlUuid,_>(email).execute(&mut c).await.unwrap();
    drop(c);
    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        token: Option<&str>,
        admin: Option<&str>,
        body: Value,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        if let Some(a) = admin {
            b = b
                .header("cookie", format!("auth_token={a}"))
                .header("origin", "http://localhost:3000")
                .header("x-agentive-request", "1");
        }
        if let Some(k) = key {
            b = b.header("idempotency-key", k);
        }
        let response = app
            .clone()
            .oneshot(b.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 2_000_000).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)})),
        )
    }
    let (status, _) = call(
        &app,
        "GET",
        "/api/v1/capabilities",
        None,
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    async fn pair(
        app: &axum::Router,
        admin: &str,
        account: Uuid,
        review: bool,
        receipt_forwarding: bool,
    ) -> (String, String) {
        let (status, start) = call(
            app,
            "POST",
            "/api/v1/pairings",
            None,
            None,
            json!({"name":"contract-test","review":review}),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{start}");
        let id = start["id"].as_str().unwrap();
        let secret = start["device_secret"].as_str().unwrap();
        let (_, pending) = call(
            app,
            "POST",
            &format!("/api/v1/pairings/{id}/poll"),
            None,
            None,
            json!({"device_secret":secret}),
            None,
        )
        .await;
        assert_eq!(pending["status"], "pending");
        let (s, grant) = call(
            app,
            "POST",
            &format!("/api/v1/pairings/{id}/approve"),
            None,
            Some(admin),
            json!({"account_ids":[account],"receipt_forwarding":receipt_forwarding}),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{grant}");
        let (s, ready) = call(
            app,
            "POST",
            &format!("/api/v1/pairings/{id}/poll"),
            None,
            None,
            json!({"device_secret":secret}),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{ready}");
        (
            ready["token"].as_str().unwrap().into(),
            grant["id"].as_str().unwrap().into(),
        )
    }
    let (agent, agent_id) = pair(&app, &admin, account, false, false).await;
    let (reviewer, _) = pair(&app, &admin, account, true, false).await;

    // Calendar writes require explicit owner opt-in, never inherited from proposal rights.
    let calendar_body = json!({"account_id":account,"calendar_id":"primary","summary":"Private appointment","start":"2099-01-08T17:00:00Z","end":"2099-01-08T19:00:00Z","reason":"User requested"});
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/calendar/event",
        Some(&agent),
        None,
        calendar_body.clone(),
        Some("cal-1"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let permission = format!("/api/v1/connections/{agent_id}/calendar-permission");
    let (s, _) = call(
        &app,
        "POST",
        &permission,
        Some(&agent),
        None,
        json!({"enabled":true}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, grant) = call(
        &app,
        "POST",
        &permission,
        None,
        Some(&admin),
        json!({"enabled":true}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{grant}");
    assert!(grant["scopes"]
        .as_array()
        .unwrap()
        .contains(&json!("calendar:write")));
    let mut hidden_calendar = calendar_body.clone();
    hidden_calendar["account_id"] = json!(other);
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/calendar/event",
        Some(&agent),
        None,
        hidden_calendar,
        Some("cal-2"),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    for endpoint in ["calendars", "event"] {
        let (s, _) = call(
            &app,
            "GET",
            &format!(
                "/api/v1/calendar/{endpoint}?account_id={other}&calendar_id=primary&event_id=abc"
            ),
            Some(&agent),
            None,
            json!(null),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }
    // Replay returns the durable receipt, even if its original date is now in the past.
    let mut c = pool.get().await.unwrap();
    let body: super::calendar::Write = serde_json::from_value(calendar_body.clone()).unwrap();
    sql_query("INSERT INTO connector_calendar_operations(connection_id,request_key,account_id,request_hash,request_json,status,result_json) VALUES($1,'cal-replay',$2,$3,$4,'succeeded',$5)")
        .bind::<SqlUuid,_>(Uuid::parse_str(&agent_id).unwrap()).bind::<SqlUuid,_>(account)
        .bind::<Text,_>(hash(&serde_json::to_string(&body).unwrap())).bind::<Text,_>(serde_json::to_string(&body).unwrap()).bind::<Text,_>(json!({"status":"succeeded","event":{"id":"stable"}}).to_string()).execute(&mut c).await.unwrap();
    drop(c);
    let (s, replayed) = call(
        &app,
        "POST",
        "/api/v1/calendar/event",
        Some(&agent),
        None,
        calendar_body.clone(),
        Some("cal-replay"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(replayed["event"]["id"], "stable");
    let mut changed = calendar_body;
    changed["summary"] = json!("Changed");
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/calendar/event",
        Some(&agent),
        None,
        changed,
        Some("cal-replay"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &app,
        "POST",
        &permission,
        None,
        Some(&admin),
        json!({"enabled":false}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // A separate interactive connection must explicitly opt into real receipt sends.
    let (receipt_token, receipt_cid) = pair(&app, &admin, account, false, true).await;
    let (status, caps) = call(
        &app,
        "GET",
        "/api/v1/capabilities",
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(caps["receipt_forwarding"], false);
    let (_, caps) = call(
        &app,
        "GET",
        "/api/v1/capabilities",
        Some(&receipt_token),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(caps["receipt_forwarding"], true);
    assert!(!caps["scopes"]
        .as_array()
        .unwrap()
        .contains(&json!("actions:approve")));
    let rp = Principal {
        email: "owner@example.com".into(),
        connection_id: Some(Uuid::parse_str(&receipt_cid).unwrap()),
        account_ids: vec![account],
        scopes: vec![
            "sources:read".into(),
            "work:write".into(),
            "actions:propose".into(),
            "actions:forward_receipts".into(),
        ],
    };
    let input = shared_types::connector::ReceiptForwardRequest {
        account_id: account,
        gmail_id: "abcdef012345".into(),
        reason: "Verified paid receipt; forward to Ramp".into(),
        repository_commit: "c".repeat(40),
        repository_path: "research/receipt-batch.json".into(),
    };
    let msg = crate::pollers::gmail_client::EmailMessage {
        id: input.gmail_id.clone(),
        thread_id: "receipt-thread".into(),
        subject: "Receipt".into(),
        from: "vendor@example.com".into(),
        to: vec!["owner@example.com".into()],
        cc: vec![],
        snippet: "Paid".into(),
        body_text: Some("Paid $1".into()),
        body_html: None,
        received_at: Some(chrono::Utc::now()),
        history_id: None,
        labels: vec![],
        has_attachments: true,
    };
    let r = super::receipt_forwards::store(&state, &rp, &input, "receipt-targeted", &msg)
        .await
        .unwrap();
    let same = super::receipt_forwards::store(&state, &rp, &input, "receipt-targeted", &msg)
        .await
        .unwrap();
    assert_eq!(r.id, same.id);
    let mut changed = input.clone();
    changed.reason = "Different".into();
    assert!(
        super::receipt_forwards::store(&state, &rp, &changed, "receipt-targeted", &msg)
            .await
            .is_err()
    );
    assert!(
        super::receipt_forwards::store(&state, &rp, &input, "receipt-duplicate", &msg)
            .await
            .is_err()
    );
    let mut wrong = input.clone();
    wrong.account_id = other;
    assert!(
        super::receipt_forwards::store(&state, &rp, &wrong, "receipt-hidden", &msg)
            .await
            .is_err()
    );
    let mut c = pool.get().await.unwrap();
    let imported = crate::db::emails::get_by_id(&mut c, r.email_id)
        .await
        .unwrap();
    assert!(imported.archived_in_gmail);
    let count: super::models::IdRow =
        sql_query("SELECT id FROM connector_actions WHERE id=$1 AND status='proposed'")
            .bind::<SqlUuid, _>(r.id)
            .get_result(&mut c)
            .await
            .unwrap();
    assert_eq!(count.id, r.id);
    drop(c);
    let path = format!("/api/v1/actions/{}/forward-receipt", r.id);
    let receipt_decision = json!({"user_request":"Matt requested this exact receipt forwarded to Ramp in Portal","reviewed_at":chrono::Utc::now(),"thread_message_ids":[input.gmail_id]});
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&agent),
        None,
        receipt_decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&reviewer),
        None,
        receipt_decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, queued) = call(
        &app,
        "POST",
        &path,
        Some(&receipt_token),
        None,
        receipt_decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{queued}");
    assert_eq!(queued["status"], "queued");
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&receipt_token),
        None,
        receipt_decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s,_)=call(&app,"POST",&path,Some(&receipt_token),None,json!({"user_request":"changed","reviewed_at":chrono::Utc::now(),"thread_message_ids":[input.gmail_id]}),None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // Revocation after queuing is checked by the worker before touching Google.
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_connections SET revoked_at=now() WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(&receipt_cid).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    super::actions::tick(&state).await.unwrap();
    let mut c = pool.get().await.unwrap();
    let cancelled = sql_query("SELECT * FROM connector_actions WHERE id=$1")
        .bind::<SqlUuid, _>(r.id)
        .get_result::<super::models::ActionRow>(&mut c)
        .await
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    drop(c);
    // Auto-archive has a separate, effect-limited grant and immutable decision.
    let auto_id = Uuid::new_v4();
    let auto_request = json!({"email_id":email,"claim_id":Uuid::new_v4(),"reason":"Archive test","repository_commit":"a".repeat(40),"repository_path":"triage/test.json","effect":{"type":"archive"}});
    let mut c = pool.get().await.unwrap();
    sql_query("INSERT INTO connector_actions(id,connection_id,email_id,idempotency_key,request_json,kind,status) VALUES($1,$2,$3,'auto-test',$4,'archive','proposed')")
        .bind::<SqlUuid,_>(auto_id).bind::<SqlUuid,_>(Uuid::parse_str(&agent_id).unwrap()).bind::<SqlUuid,_>(email).bind::<Text,_>(auto_request.to_string()).execute(&mut c).await.unwrap();
    drop(c);
    let decision = json!({"category":"bulk_mail","reason":"Routine newsletter; nothing outstanding","reviewed_at":chrono::Utc::now(),"thread_message_ids":[email.to_string()],"task_ids":[]});
    let path = format!("/api/v1/actions/{auto_id}/autoarchive");
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&reviewer),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (foreign_agent, foreign_id) = pair(&app, &admin, other, false, false).await;
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&foreign_agent),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, a) = call(
        &app,
        "POST",
        &path,
        Some(&agent),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["status"], "queued");
    assert_eq!(a["auto_archive"]["category"], "bulk_mail");
    let (s, a) = call(
        &app,
        "POST",
        &path,
        Some(&agent),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(a["id"], auto_id.to_string());
    let mut changed = decision.clone();
    changed["reason"] = json!("Different decision");
    let (s, _) = call(&app, "POST", &path, Some(&agent), None, changed, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_connections SET scopes=array_remove(scopes,'actions:autoarchive') WHERE id=$1").bind::<SqlUuid,_>(Uuid::parse_str(&agent_id).unwrap()).execute(&mut c).await.unwrap();
    drop(c);
    let (s, _) = call(
        &app,
        "POST",
        &path,
        Some(&agent),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Worker cancels a queued automatic effect when its narrow grant is removed.
    super::actions::tick(&state).await.unwrap();
    let (_, a) = call(
        &app,
        "GET",
        &format!("/api/v1/actions/{auto_id}"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(a["status"], "cancelled");
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_connections SET scopes=array_append(scopes,'actions:autoarchive') WHERE id=$1").bind::<SqlUuid,_>(Uuid::parse_str(&agent_id).unwrap()).execute(&mut c).await.unwrap();
    // Leave the remainder of this contract's fixtures unchanged.
    sql_query("DELETE FROM connector_actions WHERE id=$1")
        .bind::<SqlUuid, _>(auto_id)
        .execute(&mut c)
        .await
        .unwrap();
    sql_query("UPDATE connector_connections SET revoked_at=now() WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(&foreign_id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    // Draft authorization, request-key conflicts, and ownership fail before Google.
    for (source, key, expected) in [
        (hidden, Some("draft-key"), StatusCode::FORBIDDEN),
        (email, None, StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = call(
            &app,
            "POST",
            &format!("/api/v1/sources/{source}/drafts"),
            Some(&agent),
            None,
            json!({"body_text":"test reply"}),
            key,
        )
        .await;
        assert_eq!(status, expected);
    }
    let draft_op = Uuid::new_v4();
    let mut c = pool.get().await.unwrap();
    let reserve = "INSERT INTO connector_drafts(id,connection_id,email_id,request_key,request_hash,thread_id) VALUES($1,$2,$3,'draft-key','original-hash','thread') ON CONFLICT(connection_id,request_key) DO NOTHING";
    let cid = Uuid::parse_str(&agent_id).unwrap();
    assert_eq!(
        sql_query(reserve)
            .bind::<SqlUuid, _>(draft_op)
            .bind::<SqlUuid, _>(cid)
            .bind::<SqlUuid, _>(email)
            .execute(&mut c)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sql_query(reserve)
            .bind::<SqlUuid, _>(Uuid::new_v4())
            .bind::<SqlUuid, _>(cid)
            .bind::<SqlUuid, _>(email)
            .execute(&mut c)
            .await
            .unwrap(),
        0
    );
    drop(c);
    let (status, _) = call(
        &app,
        "POST",
        &format!("/api/v1/sources/{email}/drafts"),
        Some(&agent),
        None,
        json!({"body_text":"different request"}),
        Some("draft-key"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &app,
        "GET",
        &format!("/api/v1/drafts/{draft_op}"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Missing content scope must fail before token refresh or provider access.
    let mut c = pool.get().await.unwrap();
    sql_query(
        "UPDATE connector_connections SET scopes=array_remove(scopes,'sources:read') WHERE id=$1",
    )
    .bind::<SqlUuid, _>(cid)
    .execute(&mut c)
    .await
    .unwrap();
    drop(c);
    let (status, body) = call(
        &app,
        "GET",
        &format!("/api/v1/drive/files/file/content?account_id={account}"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.to_string().contains("sources:read"));
    let (status, _) = call(
        &app,
        "GET",
        &format!("/api/v1/accounts/{account}/permissions"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut c = pool.get().await.unwrap();
    sql_query(
        "UPDATE connector_connections SET scopes=array_append(scopes,'sources:read') WHERE id=$1",
    )
    .bind::<SqlUuid, _>(cid)
    .execute(&mut c)
    .await
    .unwrap();
    drop(c);
    // Docs authorization is checked before touching Google or refreshing tokens.
    for (path, expected) in [
        (
            format!("/api/v1/accounts/{other}/permissions"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/v1/drive/files/file/content?account_id={other}"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/v1/drive/files/bad.id/content?account_id={account}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/api/v1/documents/example?account_id={other}"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/v1/documents/bad:id?account_id={account}"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _) = call(&app, "GET", &path, Some(&agent), None, json!(null), None).await;
        assert_eq!(status, expected);
    }
    let (_, login) = call(
        &app,
        "GET",
        "/api/auth/login",
        None,
        None,
        json!(null),
        None,
    )
    .await;
    let url = reqwest::Url::parse(login["auth_url"].as_str().unwrap()).unwrap();
    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert!(query["scope"]
        .split_whitespace()
        .any(|scope| scope == super::documents::DOCS_SCOPE));
    assert!(query["scope"]
        .split_whitespace()
        .any(|scope| scope == "https://www.googleapis.com/auth/drive.readonly"));
    assert_eq!(query["include_granted_scopes"], "true");
    assert_eq!(query["prompt"], "consent");

    let (s, source) = call(
        &app,
        "GET",
        &format!("/api/v1/sources/{email}?body=true"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{source}");
    assert_eq!(source["body_text"], "Private body");
    let (s, _) = call(
        &app,
        "GET",
        &format!("/api/v1/sources/{hidden}"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Check the grant before any provider call.
    let (s, _) = call(
        &app,
        "GET",
        &format!("/api/v1/sources/{hidden}/thread"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    for (path, expected) in [
        (
            format!("/api/v1/drive/files?account_id={other}"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/v1/drive/files?account_id={account}&limit=101"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/api/v1/mail/search?account_id={other}&q=kruze"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/v1/mail/search?account_id={account}&q="),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _) = call(&app, "GET", &path, Some(&agent), None, json!(null), None).await;
        assert_eq!(status, expected);
    }
    let a = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&agent),
        None,
        json!({"limit":1}),
        None,
    );
    let b = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&agent),
        None,
        json!({"limit":1}),
        None,
    );
    let (a, b) = tokio::join!(a, b);
    assert_eq!(a.0, StatusCode::OK, "{}", a.1);
    assert_eq!(b.0, StatusCode::OK, "{}", b.1);
    assert_eq!(
        a.1["items"].as_array().unwrap().len() + b.1["items"].as_array().unwrap().len(),
        1
    );
    let claim = if a.1["items"].as_array().unwrap().is_empty() {
        b.1
    } else {
        a.1
    };
    let mut c = pool.get().await.unwrap();
    let claim_connection =
        sql_query("SELECT connection_id AS id FROM connector_claims WHERE email_id=$1")
            .bind::<SqlUuid, _>(email)
            .get_result::<super::models::IdRow>(&mut c)
            .await
            .unwrap()
            .id;
    super::work::defer_failed_read(&state, email, claim_connection, Some(404))
        .await
        .unwrap();
    let (status, _) = call(
        &app,
        "POST",
        &format!(
            "/api/v1/work/claims/{}/release",
            claim["claim_id"].as_str().unwrap()
        ),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, deferred) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&agent),
        None,
        json!({"limit":1}),
        None,
    )
    .await;
    assert!(
        deferred["items"].as_array().unwrap().is_empty(),
        "release must preserve read backoff"
    );
    sql_query("UPDATE connector_claims SET read_retry_after=now()-interval '1 second'")
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let expired_cid = claim["claim_id"].as_str().unwrap();
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_claims SET expires_at=now()-interval '1 second'")
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let (s, claim) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&agent),
        None,
        json!({"limit":1}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let cid = claim["claim_id"].as_str().unwrap();
    assert_ne!(cid, expired_cid);
    let stale = json!({"email_id":email,"disposition":"kept","repository_commit":"a".repeat(40),"repository_path":"tasks/test.json"});
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/work/claims/{expired_cid}/complete"),
        Some(&agent),
        None,
        stale,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&reviewer),
        None,
        json!({"limit":1}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let request = json!({"email_id":email,"claim_id":cid,"reason":"Recorded in Git","repository_commit":"a".repeat(40),"repository_path":"tasks/test.json","effect":{"type":"report_spam"}});
    let (s, action) = call(
        &app,
        "POST",
        "/api/v1/actions",
        Some(&agent),
        None,
        request.clone(),
        Some("test-key"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{action}");
    let id = action["id"].as_str().unwrap();
    assert_eq!(action["kind"], "report_spam");
    assert_eq!(action["status"], "proposed");
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/autoarchive"),
        Some(&agent),
        None,
        decision.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND); // Spam cannot use archive delegation.

    let (s, replay) = call(
        &app,
        "POST",
        "/api/v1/actions",
        Some(&agent),
        None,
        request.clone(),
        Some("test-key"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(replay["id"], action["id"]);
    let mut altered = request.clone();
    altered["reason"] = json!("Changed");
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/actions",
        Some(&agent),
        None,
        altered,
        Some("test-key"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/approve"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/approve"),
        None,
        Some(&admin),
        json!(null),
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "Website cookie must not approve provider actions"
    );
    let (s, list) = call(
        &app,
        "GET",
        "/api/v1/actions?status=proposed",
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/approve"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    // Unknown label changes are retryable only by reviewers.
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_actions SET status='unknown' WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/retry"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/retry"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/dismiss"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    sql_query("UPDATE connector_actions SET status='unknown',kind='archive',error='Missing provider message' WHERE id=$1")
        .bind::<SqlUuid,_>(Uuid::parse_str(id).unwrap()).execute(&mut c).await.unwrap();
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/dismiss"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/dismiss"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, dismissed) = call(
        &app,
        "GET",
        &format!("/api/v1/actions/{id}"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(dismissed["status"], "cancelled");
    assert_eq!(dismissed["error"], "Missing provider message");
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/retry"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    for kind in ["report_spam", "create_calendar_event", "forward_receipt"] {
        sql_query("UPDATE connector_actions SET status='unknown',kind=$2 WHERE id=$1")
            .bind::<SqlUuid, _>(Uuid::parse_str(id).unwrap())
            .bind::<Text, _>(kind)
            .execute(&mut c)
            .await
            .unwrap();
        let (status, _) = call(
            &app,
            "POST",
            &format!("/api/v1/actions/{id}/dismiss"),
            Some(&reviewer),
            None,
            json!(null),
            None,
        )
        .await;
        assert_eq!(
            status,
            if kind == "forward_receipt" {
                StatusCode::CONFLICT
            } else {
                StatusCode::NO_CONTENT
            }
        );
    }
    // Restore fixture for subsequent worker authorization checks.
    sql_query("UPDATE connector_actions SET status='queued',kind='report_spam' WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let completion = json!({"email_id":email,"disposition":"recorded","repository_commit":"a".repeat(40),"repository_path":"tasks/test.json"});
    for _ in 0..2 {
        let (s, r) = call(
            &app,
            "POST",
            &format!("/api/v1/work/claims/{cid}/complete"),
            Some(&agent),
            None,
            completion.clone(),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{r}");
    }
    let (s, _) = call(
        &app,
        "POST",
        "/api/v1/actions",
        Some(&agent),
        None,
        request.clone(),
        Some("different-key"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // A completed work claim can only be reused to revise a rejected proposal.
    let revision_path = format!("/api/v1/actions/{id}/revise");
    let (s, _) = call(
        &app,
        "POST",
        &revision_path,
        Some(&agent),
        None,
        request.clone(),
        Some("revision-key"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_actions SET status='proposed' WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/actions/{id}/reject"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let mut wrong_source = request.clone();
    wrong_source["email_id"] = json!(Uuid::new_v4());
    let (s, _) = call(
        &app,
        "POST",
        &revision_path,
        Some(&agent),
        None,
        wrong_source,
        Some("wrong-source"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, revised) = call(
        &app,
        "POST",
        &revision_path,
        Some(&agent),
        None,
        request.clone(),
        Some("revision-key"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{revised}");
    assert_ne!(revised["id"], action["id"]);
    assert_eq!(revised["status"], "proposed");
    assert!(revised["approved_by"].is_null());
    assert!(revised["request"]["reason"].as_str().unwrap().contains(id));
    let (s, replay) = call(
        &app,
        "POST",
        &revision_path,
        Some(&agent),
        None,
        request.clone(),
        Some("revision-key"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(replay["id"], revised["id"]);
    let (s, _) = call(
        &app,
        "POST",
        &revision_path,
        Some(&agent),
        None,
        request.clone(),
        Some("duplicate-revision"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, previous) = call(
        &app,
        "GET",
        &format!("/api/v1/actions/{id}"),
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(previous["status"], "rejected");
    // Reset disposable test fixtures for the worker authorization checks.
    let mut c = pool.get().await.unwrap();
    sql_query("DELETE FROM connector_actions WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(revised["id"].as_str().unwrap()).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    sql_query("UPDATE connector_actions SET status='queued' WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/v1/connections/{agent_id}/revoke"),
        None,
        Some(&admin),
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(
        &app,
        "GET",
        "/api/v1/capabilities",
        Some(&agent),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Revoking a proposal's authority cancels queued effects before any provider call.
    super::actions::tick(&state).await.unwrap();
    let (s, action) = call(
        &app,
        "GET",
        &format!("/api/v1/actions/{id}"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(action["status"], "cancelled");
    let mut c = pool.get().await.unwrap();
    sql_query(
        "UPDATE connector_actions SET status='running',updated_at=now()-interval '11 minutes'",
    )
    .execute(&mut c)
    .await
    .unwrap();
    drop(c);
    super::actions::tick(&state).await.unwrap();
    let (_, action) = call(
        &app,
        "GET",
        &format!("/api/v1/actions/{id}"),
        Some(&reviewer),
        None,
        json!(null),
        None,
    )
    .await;
    assert_eq!(action["status"], "unknown");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/connections/{agent_id}/revoke"))
                .header("cookie", format!("auth_token={admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "Cookie mutations require same-origin CSRF protection"
    );
    let (s, _) = call(
        &app,
        "POST",
        "/api/todos",
        None,
        Some(&admin),
        json!({"title":"Must not create a second authority"}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::GONE);
    // Exercise the actual upgrade, push, and live credential revocation boundary.
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let (socket_token, socket_id) = pair(&app, &admin, account, false, false).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let live_app = app.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, live_app).await.unwrap();
    });
    let mut request = format!("ws://{address}/api/v1/events")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {socket_token}").parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    async fn next_text(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(message) = socket.next().await {
                if let Message::Text(text) = message.unwrap() {
                    return text;
                }
            }
            panic!("socket closed before invalidation");
        })
        .await
        .unwrap()
    }
    assert_eq!(next_text(&mut socket).await, "{\"type\":\"invalidate\"}");
    state
        .review_events
        .publish(vec![account], Some(Uuid::parse_str(&socket_id).unwrap()));
    assert_eq!(next_text(&mut socket).await, "{\"type\":\"invalidate\"}");
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE connector_connections SET revoked_at=now() WHERE id=$1")
        .bind::<SqlUuid, _>(Uuid::parse_str(&socket_id).unwrap())
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    state
        .review_events
        .publish(vec![account], Some(Uuid::parse_str(&socket_id).unwrap()));
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(message) = socket.next().await {
            match message.unwrap() {
                Message::Close(_) => break,
                Message::Text(_) => panic!("revoked socket received a hint"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    server.abort();
    // Reconsideration and legacy coverage, with a fresh authorized connection.
    let (audit_agent, audit_connection) = pair(&app, &admin, account, false, false).await;
    let legacy = Uuid::new_v4();
    let stale = Uuid::new_v4();
    let recent = Uuid::new_v4();
    let archived = Uuid::new_v4();
    let protected = Uuid::new_v4();
    let old_claim = Uuid::new_v4();
    let mut c = pool.get().await.unwrap();
    for source in [legacy, stale, recent, archived, protected] {
        sql_query("INSERT INTO emails(id,account_id,gmail_id,thread_id,subject,from_address,to_addresses,body_text,received_at,processed,archived_in_gmail) VALUES($1,$2,$3,$3,'Follow up','sender@example.com',ARRAY['owner@example.com'],'Body',now(),true,$4)")
            .bind::<SqlUuid,_>(source).bind::<SqlUuid,_>(account).bind::<Text,_>(source.to_string())
            .bind::<diesel::sql_types::Bool,_>(source==archived).execute(&mut c).await.unwrap();
        if source != legacy {
            sql_query("INSERT INTO connector_claims(email_id,claim_id,connection_id,expires_at,completed_at,disposition,repository_commit,repository_path) VALUES($1,$2,$3,now()-interval '1 day',now()-interval '2 days','kept','old','triage/old.json')")
                .bind::<SqlUuid,_>(source).bind::<SqlUuid,_>(old_claim)
                .bind::<SqlUuid,_>(Uuid::parse_str(&audit_connection).unwrap()).execute(&mut c).await.unwrap();
        }
    }
    sql_query("UPDATE connector_claims SET completed_at=now() WHERE email_id=$1")
        .bind::<SqlUuid, _>(recent)
        .execute(&mut c)
        .await
        .unwrap();
    sql_query("INSERT INTO connector_actions(id,connection_id,email_id,idempotency_key,request_json,kind,status) VALUES($1,$2,$3,'protected-rejection','{}','archive','rejected')")
        .bind::<SqlUuid,_>(Uuid::new_v4()).bind::<SqlUuid,_>(Uuid::parse_str(&audit_connection).unwrap()).bind::<SqlUuid,_>(protected).execute(&mut c).await.unwrap();
    drop(c);
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        json!({"reconsider":true,"limit":50}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let items = r["items"].as_array().unwrap();
    assert!(items.iter().any(|x| x["id"] == stale.to_string()));
    for excluded in [legacy, recent, archived, protected] {
        assert!(
            !items.iter().any(|x| x["id"] == excluded.to_string()),
            "unexpected source {excluded}"
        );
    }
    let (s, r)=call(&app,"POST",&format!("/api/v1/work/claims/{old_claim}/complete"),Some(&audit_agent),None,json!({"email_id":stale,"disposition":"kept","repository_commit":"a".repeat(40),"repository_path":"triage/test.json"}),None).await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "old generation must be fenced: {r}"
    );
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        json!({"source_ids":[legacy,recent,stale,archived,protected,hidden],"limit":50}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let items = r["items"].as_array().unwrap();
    assert_eq!(
        items.len(),
        2,
        "only legacy and explicitly selected recent source: {r}"
    );
    for included in [legacy, recent] {
        assert!(items.iter().any(|x| x["id"] == included.to_string()));
    }
    // A later reply reopens a fresh keep decision, but not across accounts.
    let followup = Uuid::new_v4();
    let mut c = pool.get().await.unwrap();
    sql_query("INSERT INTO emails(id,account_id,gmail_id,thread_id,subject,from_address,to_addresses,body_text,received_at,processed) VALUES($1,$2,$3,$3,'Old question','sender@example.com',ARRAY['owner@example.com'],'Body',now()-interval '2 hours',true)")
        .bind::<SqlUuid,_>(followup).bind::<SqlUuid,_>(account).bind::<Text,_>(followup.to_string()).execute(&mut c).await.unwrap();
    sql_query("INSERT INTO connector_claims(email_id,claim_id,connection_id,expires_at,completed_at,disposition) VALUES($1,$2,$3,now(),now()-interval '1 hour','kept')")
        .bind::<SqlUuid,_>(followup).bind::<SqlUuid,_>(Uuid::new_v4()).bind::<SqlUuid,_>(Uuid::parse_str(&audit_connection).unwrap()).execute(&mut c).await.unwrap();
    let reply = Uuid::new_v4();
    sql_query("INSERT INTO emails(id,account_id,gmail_id,thread_id,subject,from_address,to_addresses,body_text,received_at) VALUES($1,$2,$3,$4,'Reply','sender@example.com',ARRAY['owner@example.com'],'Body',now())")
        .bind::<SqlUuid,_>(reply).bind::<SqlUuid,_>(other).bind::<Text,_>(reply.to_string()).bind::<Text,_>(followup.to_string()).execute(&mut c).await.unwrap();
    drop(c);
    let (_, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        json!({"reconsider":true,"limit":50}),
        None,
    )
    .await;
    assert!(!r["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["id"] == followup.to_string()));
    let mut c = pool.get().await.unwrap();
    sql_query("UPDATE emails SET account_id=$2 WHERE id=$1")
        .bind::<SqlUuid, _>(reply)
        .bind::<SqlUuid, _>(account)
        .execute(&mut c)
        .await
        .unwrap();
    drop(c);
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        json!({"reconsider":true,"limit":50}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert!(r["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["id"] == followup.to_string()));
    for status in [
        "proposed",
        "queued",
        "running",
        "unknown",
        "succeeded",
        "cancelled",
        "rejected",
    ] {
        let mut c = pool.get().await.unwrap();
        sql_query("UPDATE connector_actions SET status=$2 WHERE email_id=$1")
            .bind::<SqlUuid, _>(protected)
            .bind::<Text, _>(status)
            .execute(&mut c)
            .await
            .unwrap();
        drop(c);
        let (s, r) = call(
            &app,
            "POST",
            "/api/v1/work/claims",
            Some(&audit_agent),
            None,
            json!({"source_ids":[protected]}),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{r}");
        assert!(
            r["items"].as_array().unwrap().is_empty(),
            "must preserve {status} action"
        );
    }
    // Explicit feedback can revisit a legacy rejection, never a connector effect.
    let rejected_legacy = Uuid::new_v4();
    let mut c = pool.get().await.unwrap();
    sql_query("INSERT INTO emails(id,account_id,gmail_id,thread_id,subject,from_address,to_addresses,body_text,received_at) VALUES($1,$2,$3,$3,'Legacy rejected','sender@example.com',ARRAY['owner@example.com'],'Body',now())")
        .bind::<SqlUuid,_>(rejected_legacy).bind::<SqlUuid,_>(account).bind::<Text,_>(rejected_legacy.to_string()).execute(&mut c).await.unwrap();
    let decision = Uuid::new_v4();
    sql_query("INSERT INTO agent_decisions(id,source_type,source_id,decision_type,proposed_action,reasoning,confidence,status) VALUES($1,'email',$2,'create_todo','{}','old rejection',0.9,'rejected')")
        .bind::<SqlUuid,_>(decision).bind::<SqlUuid,_>(rejected_legacy).execute(&mut c).await.unwrap();
    drop(c);
    let (_, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        json!({"source_ids":[rejected_legacy]}),
        None,
    )
    .await;
    assert!(r["items"].as_array().unwrap().is_empty());
    for request in [
        json!({"legacy_feedback":"revisit"}),
        json!({"source_ids":[rejected_legacy],"legacy_feedback":" "}),
        json!({"source_ids":[rejected_legacy],"legacy_feedback":"revisit","reconsider":true}),
        json!({"source_ids":vec![rejected_legacy;11],"legacy_feedback":"revisit"}),
    ] {
        let (s, _) = call(
            &app,
            "POST",
            "/api/v1/work/claims",
            Some(&audit_agent),
            None,
            request,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    let selection = json!({"source_ids":[rejected_legacy,protected,archived,hidden,stale],"legacy_feedback":"User explicitly asked to revisit these sources"});
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        selection.clone(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["items"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["items"][0]["id"], rejected_legacy.to_string());
    let (_, r) = call(
        &app,
        "POST",
        "/api/v1/work/claims",
        Some(&audit_agent),
        None,
        selection,
        None,
    )
    .await;
    assert!(
        r["items"].as_array().unwrap().is_empty(),
        "live lease must be protected"
    );
    let mut c = pool.get().await.unwrap();
    let preserved = sql_query("SELECT id FROM agent_decisions WHERE id=$1 AND status='rejected'")
        .bind::<SqlUuid, _>(decision)
        .load::<super::models::IdRow>(&mut c)
        .await
        .unwrap();
    assert_eq!(preserved.len(), 1);
}
