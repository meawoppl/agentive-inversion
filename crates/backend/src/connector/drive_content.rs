//! Streaming, account-delegated downloads. Google tokens and file bodies stay out of logs.
use super::{
    auth::Principal,
    documents::{read_client_with_timeout, validate_document_id},
};
use crate::{
    error::{ApiError, ApiResult},
    AppState,
};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderValue},
    response::{IntoResponse, Response},
    Extension,
};
use serde::Deserialize;
use uuid::Uuid;

const METADATA_LIMIT: usize = 16 * 1024;
const GOOGLE_FILES: &str = "https://www.googleapis.com/drive/v3/files";

#[derive(Deserialize)]
pub(super) struct ContentQuery {
    account_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    name: String,
    mime_type: String,
    size: Option<String>,
    capabilities: DownloadCapabilities,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadCapabilities {
    can_download: bool,
}

pub(super) async fn get(
    State(state): State<AppState>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    Query(q): Query<ContentQuery>,
) -> Response {
    let result = async {
        p.scope("sources:read")?;
        p.account(q.account_id)?;
        validate_document_id(&id)?;
        let (client, token) =
            read_client_with_timeout(&state, q.account_id, std::time::Duration::from_secs(180))
                .await?;
        download(
            &client,
            &token.access_token,
            GOOGLE_FILES,
            &id,
            q.account_id,
            &state.auth_config.google_client_id,
        )
        .await
    }
    .await;
    let mut response = match result {
        Ok(r) => r,
        Err(e) => e.into_response(),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn check(
    response: reqwest::Response,
    account: Uuid,
    client_id: &str,
) -> ApiResult<reqwest::Response> {
    match response.status().as_u16() {
        200 => Ok(response),
        401 | 403 => Err(super::google_errors::failure(
            response,
            "Drive download (requires drive.readonly consent)",
            account,
            client_id,
        )
        .await),
        404 => Err(ApiError::not_found("Google Drive file")),
        status => Err(ApiError::Conflict(format!(
            "Google Drive download unavailable (HTTP {status}); retry later."
        ))),
    }
}
fn transport_error(_: reqwest::Error) -> ApiError {
    ApiError::Conflict("Google Drive download interrupted or timed out; retry later.".into())
}

// The production URL is fixed; tests supply a loopback provider, never a caller-controlled URL.
async fn download(
    client: &reqwest::Client,
    token: &str,
    base: &str,
    id: &str,
    account: Uuid,
    client_id: &str,
) -> ApiResult<Response> {
    let url = format!("{base}/{id}");
    let mut meta = check(
        client
            .get(&url)
            .query(&[
                ("fields", "name,mimeType,size,capabilities(canDownload)"),
                ("supportsAllDrives", "true"),
            ])
            .bearer_auth(token)
            .send()
            .await
            .map_err(transport_error)?,
        account,
        client_id,
    )
    .await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = meta.chunk().await.map_err(transport_error)? {
        if bytes.len() + chunk.len() > METADATA_LIMIT {
            return Err(ApiError::Conflict(
                "Google Drive metadata exceeded the response limit".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let meta: Metadata = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::Conflict("Google Drive returned invalid file metadata".into()))?;
    if !meta.capabilities.can_download {
        return Err(ApiError::Forbidden("This Google account cannot download this file; check the owner's download restrictions.".into()));
    }
    if meta.mime_type.starts_with("application/vnd.google-apps.") {
        return Err(ApiError::bad_request("Native Google files, folders and shortcuts are not binary downloads. Use /documents/{id} for Docs; Sheets/Slides export is not supported by this endpoint. For shortcuts, use the target file ID."));
    }
    let size = meta
        .size
        .as_deref()
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| ApiError::Conflict("Google Drive returned an invalid file size".into()))?;
    let response = check(
        client
            .get(&url)
            .query(&[("alt", "media"), ("supportsAllDrives", "true")])
            .bearer_auth(token)
            .send()
            .await
            .map_err(transport_error)?,
        account,
        client_id,
    )
    .await?;
    let expected = response.content_length().or(size);
    let stream =
        futures::stream::try_unfold((response, 0u64), move |(mut response, count)| async move {
            let chunk = response
                .chunk()
                .await
                .map_err(|_| std::io::Error::other("Drive download interrupted"))?;
            match chunk {
                Some(chunk) => {
                    let count = count + chunk.len() as u64;
                    Ok(Some((chunk, (response, count))))
                }
                None if expected.is_some_and(|n| n != count) => {
                    Err(std::io::Error::other("Drive download incomplete"))
                }
                None => Ok(None),
            }
        });
    let mut result = Body::from_stream(stream).into_response();
    let headers = result.headers_mut();
    // Always force attachment/octet-stream: never serve user-controlled HTML as active content.
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::CONTENT_DISPOSITION, disposition(&meta.name));
    if let Some(n) = expected {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(n));
    }
    Ok(result)
}
fn disposition(name: &str) -> HeaderValue {
    let safe: String = name
        .chars()
        .take(180)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches([' ', '.']);
    let safe = if safe.is_empty() { "download" } else { safe };
    HeaderValue::from_str(&format!("attachment; filename=\"{safe}\""))
        .expect("ASCII sanitized filename")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use std::collections::HashMap;
    async fn provider(
        meta: serde_json::Value,
        status: u16,
        content: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/file",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let meta = meta.clone();
                let content = content.clone();
                async move {
                    assert_eq!(q.get("supportsAllDrives").unwrap(), "true");
                    if status != 200 {
                        return (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            axum::Json(meta),
                        )
                            .into_response();
                    }
                    if q.get("alt").map(String::as_str) == Some("media") {
                        // Unknown-length body exercises streaming without buffering.
                        Body::from_stream(futures::stream::iter(vec![Ok::<_, std::io::Error>(
                            content,
                        )]))
                        .into_response()
                    } else {
                        axum::Json(meta).into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, task)
    }
    fn metadata() -> serde_json::Value {
        serde_json::json!({"name":"tax\r\n\"/return.pdf", "mimeType":"application/pdf", "capabilities":{"canDownload":true}})
    }
    async fn request(
        meta: serde_json::Value,
        status: u16,
        content: Vec<u8>,
    ) -> (ApiResult<Response>, tokio::task::JoinHandle<()>) {
        let (base, task) = provider(meta, status, content).await;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        (
            download(
                &client,
                "test-token",
                &base,
                "file",
                Uuid::nil(),
                "public.apps.googleusercontent.com",
            )
            .await,
            task,
        )
    }
    #[tokio::test]
    async fn streams_binary_without_corruption_and_sanitizes_headers() {
        let data = vec![0, 255, 128, 10, 13, 37, 80, 68, 70];
        let (r, t) = request(metadata(), 200, data.clone()).await;
        let r = r.unwrap();
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            r.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"tax____return.pdf\""
        );
        assert_eq!(
            axum::body::to_bytes(r.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            data
        );
        t.abort();
    }
    #[tokio::test]
    async fn checks_restrictions_native_files_and_invalid_size() {
        for (field, value) in [
            ("capabilities", serde_json::json!({"canDownload":false})),
            (
                "mimeType",
                serde_json::json!("application/vnd.google-apps.spreadsheet"),
            ),
            ("size", serde_json::json!("invalid")),
        ] {
            let mut m = metadata();
            m[field] = value;
            let (r, t) = request(m, 200, vec![]).await;
            assert!(r.is_err());
            t.abort();
        }
    }
    #[tokio::test]
    async fn rejects_incomplete_stream_using_metadata_size() {
        let mut meta = metadata();
        meta["size"] = serde_json::json!("2048");
        let (r, t) = request(meta, 200, vec![7; 1025]).await;
        assert!(axum::body::to_bytes(r.unwrap().into_body(), 4096)
            .await
            .is_err());
        t.abort();
    }
    #[tokio::test]
    async fn media_failures_and_timeouts_are_not_successful_downloads() {
        for mode in ["denied", "timeout"] {
            let app = Router::new().route("/file", get(move |Query(q): Query<HashMap<String, String>>| async move {
                if !q.contains_key("alt") {
                    return axum::Json(metadata()).into_response();
                }
                match mode {
                    "denied" => (axum::http::StatusCode::FORBIDDEN, axum::Json(serde_json::json!({"error":{"errors":[{"reason":"insufficientPermissions"}]}}))).into_response(),
                    _ => Body::from_stream(futures::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        Ok::<_, std::io::Error>(vec![1u8])
                    })).into_response(),
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(200))
                .build()
                .unwrap();
            let result = download(&client, "test-token", &base, "file", Uuid::nil(), "test").await;
            if mode == "timeout" {
                // A timeout before headers or while streaming must fail, never yield a complete file.
                if let Ok(response) = result {
                    assert!(axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .is_err());
                }
            } else {
                assert!(result.is_err());
            }
            task.abort();
        }
    }
    #[tokio::test]
    async fn streams_past_old_caps_with_and_without_declared_size() {
        use futures::StreamExt;
        const CHUNKS: u64 = 129;
        const CHUNK: usize = 1024 * 1024;
        for declared in [false, true] {
            let app = Router::new().route(
                "/file",
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    if !q.contains_key("alt") {
                        let mut meta = metadata();
                        if declared {
                            meta["size"] = serde_json::json!((CHUNKS * CHUNK as u64).to_string());
                        }
                        return axum::Json(meta).into_response();
                    }
                    Body::from_stream(futures::stream::iter(
                        (0..CHUNKS).map(|_| Ok::<_, std::io::Error>(vec![42u8; CHUNK])),
                    ))
                    .into_response()
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let response = download(
                &reqwest::Client::new(),
                "test",
                &base,
                "file",
                Uuid::nil(),
                "test",
            )
            .await
            .unwrap();
            let mut stream = response.into_body().into_data_stream();
            let mut count = 0u64;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.unwrap();
                assert!(chunk.iter().all(|b| *b == 42));
                count += chunk.len() as u64;
            }
            assert_eq!(count, CHUNKS * CHUNK as u64);
            task.abort();
        }
    }
    #[tokio::test]
    async fn provider_errors_do_not_expose_response_body() {
        for status in [403, 404, 429, 500, 302] {
            let m = serde_json::json!({"error":{"message":"SECRET", "errors":[{"reason":"insufficientPermissions"}]}});
            let (r, t) = request(m, status, vec![]).await;
            let e = r.unwrap_err().to_string();
            assert!(!e.contains("SECRET"));
            if status == 403 {
                assert!(e.contains("Reconnect"));
                assert!(e.contains("drive.readonly"));
            }
            t.abort();
        }
    }
}
