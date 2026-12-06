//! Scope diagnostics without exposing provider credentials.
use super::{auth::Principal, documents::read_client};
use crate::{error::ApiResult, AppState};
use axum::{
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};
use uuid::Uuid;

fn summary(scope: Option<&str>) -> Value {
    let scopes: Option<Vec<&str>> = scope.map(|s| s.split_whitespace().collect());
    let content = match &scopes {
        None => "unknown",
        Some(s)
            if s.contains(&"https://www.googleapis.com/auth/drive.readonly")
                || s.contains(&"https://www.googleapis.com/auth/drive") =>
        {
            "all_files"
        }
        Some(s) if s.contains(&"https://www.googleapis.com/auth/drive.file") => "selected_files",
        Some(_) => "none",
    };
    json!({"scopes_known": scopes.is_some(), "granted_scopes": scopes, "drive_content_access": content})
}

pub(super) async fn get(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    Path(account_id): Path<Uuid>,
) -> ApiResult<Response> {
    p.scope("sources:read")?;
    p.account(account_id)?;
    let (_, token) = read_client(&state, account_id).await?;
    let mut result = summary(token.scope.as_deref());
    result["account_id"] = json!(account_id);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_metadata_selected_full_and_unknown_grants() {
        for (scope, expected) in [
            (None, "unknown"),
            (Some(""), "none"),
            (Some("https://www.googleapis.com/auth/drive.metadata.readonly https://www.googleapis.com/auth/documents.readonly"), "none"),
            (Some("https://www.googleapis.com/auth/drive.file"), "selected_files"),
            (Some("https://www.googleapis.com/auth/drive.readonly"), "all_files"),
            (Some("https://www.googleapis.com/auth/drive"), "all_files"),
            (Some("https://www.googleapis.com/auth/drive.readonly.fake"), "none"),
        ] {
            let result = summary(scope);
            assert_eq!(result["drive_content_access"], expected);
            assert_eq!(result["scopes_known"], scope.is_some());
        }
    }
}
