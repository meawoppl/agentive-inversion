//! Explicitly delegated personal calendar writes. No guests, invitations, or series edits.
use super::{
    auth::{hash, Principal},
    documents::read_client,
};
use crate::{
    error::{ApiError, ApiResult},
    AppState,
};
use axum::{
    extract::{Query, State},
    http::HeaderMap,
    Extension, Json,
};
use chrono::{DateTime, Utc};
use diesel::{
    sql_query,
    sql_types::{Text, Uuid as SqlUuid},
    OptionalExtension,
};
use diesel_async::RunQueryDsl;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub account_id: Uuid,
    pub calendar_id: Option<String>,
    pub event_id: Option<String>,
}
fn segment(s: &str) -> ApiResult<()> {
    if s.is_empty()
        || s.len() > 1024
        || s.chars().any(char::is_control)
        || s.contains('/')
        || s == "."
        || s == ".."
    {
        return Err(ApiError::bad_request(
            "Expected a calendar/event ID, not a URL",
        ));
    }
    Ok(())
}
fn url(calendar: &str, event: Option<&str>) -> String {
    let base = format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events",
        urlencoding::encode(calendar)
    );
    match event {
        Some(id) => format!("{base}/{}", urlencoding::encode(id)),
        None => base,
    }
}
async fn response(r: reqwest::Response, state: &AppState, account: Uuid) -> ApiResult<Value> {
    if !r.status().is_success() {
        if r.status().as_u16() == 412 {
            return Err(ApiError::Conflict(
                "Calendar event changed; read it again before updating".into(),
            ));
        }
        if r.status().as_u16() == 404 {
            return Err(ApiError::not_found("Calendar or event"));
        }
        return Err(super::google_errors::failure(
            r,
            "Calendar",
            account,
            &state.auth_config.google_client_id,
        )
        .await);
    }
    r.json().await.map_err(|e| anyhow::Error::from(e).into())
}
/// IDs, access roles and timezone; paginate including hidden calendars.
pub async fn list(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    Query(q): Query<Target>,
) -> ApiResult<Json<Value>> {
    p.scope("sources:read")?;
    p.account(q.account_id)?;
    let (client, token) = read_client(&state, q.account_id).await?;
    let mut items = Vec::new();
    let mut page = None::<String>;
    loop {
        let mut call = client
            .get("https://www.googleapis.com/calendar/v3/users/me/calendarList")
            .bearer_auth(&token.access_token)
            .query(&[("showHidden", "true"), ("maxResults", "250")]);
        if let Some(t) = &page {
            call = call.query(&[("pageToken", t)]);
        }
        let v = response(
            call.send().await.map_err(anyhow::Error::from)?,
            &state,
            q.account_id,
        )
        .await?;
        for c in v["items"].as_array().into_iter().flatten() {
            if c["deleted"] != true {
                items.push(json!({"id":c["id"],"summary":c["summary"],"primary":c["primary"],"access_role":c["accessRole"],"time_zone":c["timeZone"]}));
            }
        }
        page = v["nextPageToken"].as_str().map(str::to_owned);
        if page.is_none() {
            break;
        }
    }
    Ok(Json(json!({"account_id":q.account_id,"calendars":items})))
}
pub async fn get(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    Query(q): Query<Target>,
) -> ApiResult<Json<Value>> {
    p.scope("sources:read")?;
    p.account(q.account_id)?;
    let cal = q
        .calendar_id
        .ok_or_else(|| ApiError::bad_request("calendar_id required"))?;
    let id = q
        .event_id
        .ok_or_else(|| ApiError::bad_request("event_id required"))?;
    segment(&cal)?;
    segment(&id)?;
    let (client, token) = read_client(&state, q.account_id).await?;
    Ok(Json(
        response(
            client
                .get(url(&cal, Some(&id)))
                .bearer_auth(&token.access_token)
                .send()
                .await
                .map_err(anyhow::Error::from)?,
            &state,
            q.account_id,
        )
        .await?,
    ))
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub account_id: Uuid,
    pub calendar_id: String,
    /// Omit for creation. Updates require an etag from a fresh GET.
    pub event_id: Option<String>,
    pub etag: Option<String>,
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    #[serde(default = "private")]
    pub visibility: String,
    #[serde(default = "opaque")]
    pub transparency: String,
    pub reason: String,
}
fn private() -> String {
    "private".into()
}
fn opaque() -> String {
    "opaque".into()
}
impl Write {
    fn validate(&self) -> ApiResult<()> {
        segment(&self.calendar_id)?;
        if let Some(id) = &self.event_id {
            segment(id)?;
        }
        if self.event_id.is_some() != self.etag.is_some()
            || self
                .etag
                .as_ref()
                .is_some_and(|e| e.is_empty() || e.len() > 512 || e.chars().any(char::is_control))
        {
            return Err(ApiError::bad_request(
                "Updates require the current event etag; creates must omit etag",
            ));
        }
        if self.summary.trim().is_empty()
            || self.summary.len() > 500
            || self.reason.trim().is_empty()
            || self.reason.len() > 4000
            || self.end <= self.start
            || self.description.as_ref().is_some_and(|s| s.len() > 20000)
            || self.location.as_ref().is_some_and(|s| s.len() > 2000)
            || !["private", "default"].contains(&self.visibility.as_str())
            || !["opaque", "transparent"].contains(&self.transparency.as_str())
        {
            return Err(ApiError::bad_request(
                "Invalid event fields, time range, visibility or reason",
            ));
        }
        Ok(())
    }
    fn payload(&self, operation: &str) -> Value {
        json!({"summary":self.summary,"description":self.description,"location":self.location,"start":{"dateTime":self.start},"end":{"dateTime":self.end},"visibility":self.visibility,"transparency":self.transparency,"extendedProperties":{"private":{"agentiveOperation":operation}}})
    }
}
#[derive(diesel::QueryableByName)]
struct Operation {
    #[diesel(sql_type=Text)]
    request_hash: String,
    #[diesel(sql_type=Text)]
    status: String,
    #[diesel(sql_type=diesel::sql_types::Nullable<Text>)]
    result_json: Option<String>,
}
fn safe_to_update(v: &Value) -> bool {
    v["status"] != "cancelled"
        && v["eventType"].as_str().is_none_or(|t| t == "default")
        && v["attendees"].as_array().is_none_or(Vec::is_empty)
        && v["recurrence"].as_array().is_none_or(Vec::is_empty)
        && v["recurringEventId"].is_null()
}
pub async fn write(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    headers: HeaderMap,
    Json(input): Json<Write>,
) -> ApiResult<Json<Value>> {
    p.scope("calendar:write")?;
    p.account(input.account_id)?;
    let connection = p.connection()?;
    input.validate()?;
    let key = headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 200
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        })
        .ok_or_else(|| ApiError::bad_request("Stable Idempotency-Key required"))?;
    let request_json = serde_json::to_string(&input)?;
    let digest = hash(&request_json);
    let op = hash(&format!("{connection}:{key}"));
    let event_id = input.event_id.clone().unwrap_or_else(|| op.clone());
    let mut db = state.pool.get().await?;
    let prior=sql_query("SELECT request_hash,status,result_json FROM connector_calendar_operations WHERE connection_id=$1 AND request_key=$2")
        .bind::<SqlUuid,_>(connection).bind::<Text,_>(key).get_result::<Operation>(&mut db).await.optional()?;
    if let Some(row) = &prior {
        if row.request_hash != digest {
            return Err(ApiError::Conflict(
                "Idempotency key already used with different event fields".into(),
            ));
        }
        if let Some(result) = &row.result_json {
            return Ok(Json(serde_json::from_str(result)?));
        }
        if row.status == "failed" {
            return Err(ApiError::Conflict(
                "Operation failed; read the event and use a new key for a revised request".into(),
            ));
        }
    } else if input.start <= Utc::now() {
        return Err(ApiError::bad_request("Event start must be in the future"));
    }
    drop(db);
    let (client, token) = read_client(&state, input.account_id).await?;
    // Resolve primary and verify write permission before reserving or sending effects.
    let cal = response(
        client
            .get(format!(
                "https://www.googleapis.com/calendar/v3/users/me/calendarList/{}",
                urlencoding::encode(&input.calendar_id)
            ))
            .bearer_auth(&token.access_token)
            .send()
            .await
            .map_err(anyhow::Error::from)?,
        &state,
        input.account_id,
    )
    .await?;
    if !matches!(cal["accessRole"].as_str(), Some("owner" | "writer")) {
        return Err(ApiError::Forbidden(
            "Selected calendar is not writable".into(),
        ));
    }
    let cal_id = cal["id"]
        .as_str()
        .ok_or_else(|| ApiError::Conflict("Calendar ID missing".into()))?;
    let endpoint = url(cal_id, Some(&event_id));
    if prior.is_some() {
        // Reconciliation only: never replay a possibly applied PATCH after later human edits.
        let live = response(
            client
                .get(&endpoint)
                .bearer_auth(&token.access_token)
                .send()
                .await
                .map_err(anyhow::Error::from)?,
            &state,
            input.account_id,
        )
        .await?;
        if live
            .pointer("/extendedProperties/private/agentiveOperation")
            .and_then(Value::as_str)
            != Some(&op)
        {
            return Err(ApiError::Conflict("Outcome unresolved; do not repeat with another key. Inspect the event before recovery".into()));
        }
        return finish(&state, connection, key, cal_id, live).await;
    }
    let mut payload = input.payload(&op);
    if input.event_id.is_some() {
        let live = response(
            client
                .get(&endpoint)
                .bearer_auth(&token.access_token)
                .send()
                .await
                .map_err(anyhow::Error::from)?,
            &state,
            input.account_id,
        )
        .await?;
        if !safe_to_update(&live) {
            return Err(ApiError::bad_request(
                "Only standalone events without guests can be updated",
            ));
        }
        if live["etag"].as_str() != input.etag.as_deref() {
            return Err(ApiError::Conflict("Event changed; read it again".into()));
        }
        // Preserve other clients' private metadata.
        let mut properties = live["extendedProperties"]["private"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        properties.insert("agentiveOperation".into(), json!(op));
        payload["extendedProperties"]["private"] = json!(properties);
    } else {
        payload["id"] = json!(event_id);
    }
    let mut db = state.pool.get().await?;
    let won=sql_query("INSERT INTO connector_calendar_operations(connection_id,request_key,account_id,request_hash,request_json,status) VALUES($1,$2,$3,$4,$5,'pending') ON CONFLICT DO NOTHING")
        .bind::<SqlUuid,_>(connection).bind::<Text,_>(key).bind::<SqlUuid,_>(input.account_id).bind::<Text,_>(&digest).bind::<Text,_>(&request_json).execute(&mut db).await?;
    drop(db);
    if won != 1 {
        return Err(ApiError::Conflict(
            "Operation already reserved; retry the same request/key to reconcile".into(),
        ));
    }
    let call = if let Some(etag) = &input.etag {
        client
            .patch(&endpoint)
            .header(reqwest::header::IF_MATCH, etag)
    } else {
        client.post(url(cal_id, None))
    };
    let result = call
        .query(&[("sendUpdates", "none")])
        .bearer_auth(&token.access_token)
        .json(&payload)
        .send()
        .await;
    let r = result.map_err(|_| {
        ApiError::Conflict(
            "Calendar outcome uncertain; retry the SAME request/key to reconcile".into(),
        )
    })?;
    if r.status().is_client_error() && r.status().as_u16() != 409 && r.status().as_u16() != 429 {
        let mut db = state.pool.get().await?;
        sql_query("UPDATE connector_calendar_operations SET status='failed',updated_at=now() WHERE connection_id=$1 AND request_key=$2 AND status='pending'").bind::<SqlUuid,_>(connection).bind::<Text,_>(key).execute(&mut db).await?;
    }
    let event = response(r, &state, input.account_id).await?;
    finish(&state, connection, key, cal_id, event).await
}
async fn finish(
    state: &AppState,
    connection: Uuid,
    key: &str,
    calendar: &str,
    event: Value,
) -> ApiResult<Json<Value>> {
    let result = json!({"status":"succeeded","calendar_id":calendar,"event":event});
    let mut db = state.pool.get().await?;
    sql_query("UPDATE connector_calendar_operations SET status='succeeded',result_json=$3,updated_at=now() WHERE connection_id=$1 AND request_key=$2").bind::<SqlUuid,_>(connection).bind::<Text,_>(key).bind::<Text,_>(result.to_string()).execute(&mut db).await?;
    Ok(Json(result))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_fields_and_safe_updates() {
        let base = json!({"account_id":Uuid::new_v4(),"calendar_id":"primary","summary":"Appointment","start":"2027-01-08T17:00:00Z","end":"2027-01-08T19:00:00Z","reason":"User requested"});
        let w: Write = serde_json::from_value(base.clone()).unwrap();
        assert!(w.validate().is_ok());
        assert_eq!(w.payload("op")["visibility"], "private");
        for field in ["attendees", "recurrence", "sendUpdates"] {
            let mut v = base.clone();
            v[field] = json!([]);
            assert!(serde_json::from_value::<Write>(v).is_err());
        }
        let mut v = base.clone();
        v["event_id"] = json!("abc");
        assert!(serde_json::from_value::<Write>(v)
            .unwrap()
            .validate()
            .is_err());
        assert!(safe_to_update(&json!({"eventType":"default"})));
        for v in [
            json!({"attendees":[{}]}),
            json!({"recurrence":["RRULE:FREQ=DAILY"]}),
            json!({"recurringEventId":"a"}),
            json!({"status":"cancelled"}),
            json!({"eventType":"outOfOffice"}),
        ] {
            assert!(!safe_to_update(&v));
        }
        for s in ["", "../x", "https://example.com", "a\nb"] {
            assert!(segment(s).is_err());
        }
        assert_eq!(
            url("a@example.com", Some("abc")),
            "https://www.googleapis.com/calendar/v3/calendars/a%40example.com/events/abc"
        );
    }
}
