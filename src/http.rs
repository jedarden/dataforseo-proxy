//! Routes, headers and error bodies (plan §6.1, §14.1, §14.4).
//!
//! Every configured endpoint is registered as an **exact-match** route for
//! both host kinds: `/v3/…` (live) and `/sandbox/v3/…`. There is no prefix
//! or wildcard matching, so a crafted path cannot turn the proxy into a
//! relay (plan §3, §11). Everything else falls to the fallback and is
//! refused with 403 `endpoint_not_allowed`.
//!
//! Sandbox paid routes store and replay answers (EC-14). Live **paid**
//! routes are registered but refuse until the ledger turns them on —
//! plan §3 requires a committed reservation before any paid request, so
//! this build has no code path that sends one. Live **free** endpoints
//! (`max_cost_usd = "0"`, here `appendix/user_data`) are forwarded without
//! storing, and `login` is removed from the response (plan §13.1). Request
//! bodies above 1 MiB are refused; response bodies are returned exactly as
//! DataForSEO sent them.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{MatchedPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::{
    config::EndpointRoute,
    request::{self, BodyError, HostKind},
    store::{NewResponse, Store, now_rfc3339},
    upstream::{Upstream, UpstreamError},
};

/// Request bodies above 1 MiB are refused (plan §14.4).
pub const BODY_LIMIT: usize = 1_048_576;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub upstream: Upstream,
    pub endpoints: Arc<Vec<EndpointRoute>>,
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route("/ready", get(ready));
    for endpoint in state.endpoints.iter() {
        if endpoint.max_cost.is_paid() {
            // Paid: the sandbox route works today; the live route refuses
            // until the ledger owns reservations (plan §3, §9 Phase 1).
            app = app
                .route(&format!("/sandbox{}", endpoint.path), post(sandbox_call))
                .route(&endpoint.path, post(live_paid_not_served));
        } else {
            // Free: forwarded against both hosts, never stored (§13.1).
            app = app.route(&endpoint.path, get(free_call_live)).route(
                &format!("/sandbox{}", endpoint.path),
                get(free_call_sandbox),
            );
        }
    }
    app.fallback(not_allowed).with_state(state)
}

async fn ready(State(state): State<AppState>) -> Response {
    if state.store.is_readable() {
        (StatusCode::OK, "ready\n").into_response()
    } else {
        proxy_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_unavailable",
            "database is not readable",
        )
    }
}

/// Every path that is not in the configuration is refused (plan §3).
async fn not_allowed(uri: axum::http::Uri) -> Response {
    proxy_error(
        StatusCode::FORBIDDEN,
        "endpoint_not_allowed",
        &format!("endpoint {} is not in the configuration", uri.path()),
    )
}

/// Live paid routes exist so the endpoint list is exact on both host kinds,
/// but they refuse until the ledger turns them on: plan §3 requires a
/// committed ledger row before any paid request, and without the ledger
/// there is no way to write one.
async fn live_paid_not_served(matched: MatchedPath) -> Response {
    proxy_error(
        StatusCode::FORBIDDEN,
        "endpoint_not_allowed",
        &format!(
            "endpoint {} is configured, but live paid calls are served only \
             when the ledger is active; use /sandbox{} at no cost",
            matched.as_str(),
            matched.as_str()
        ),
    )
}

async fn free_call_live(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
) -> Response {
    // The registered route for the live host is the upstream path itself.
    free_call(state, matched.as_str().to_string(), HostKind::Live, headers).await
}

async fn free_call_sandbox(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
) -> Response {
    let upstream_path = matched
        .as_str()
        .strip_prefix("/sandbox")
        .expect("sandbox routes always carry the /sandbox prefix")
        .to_string();
    free_call(state, upstream_path, HostKind::Sandbox, headers).await
}

/// Forward a free call and drop `login` from the response. Free calls are
/// never stored and never write a ledger row (plan §13.1).
async fn free_call(
    state: AppState,
    upstream_path: String,
    kind: HostKind,
    headers: HeaderMap,
) -> Response {
    let project = match basic_username(&headers) {
        Some(name) => name,
        None => {
            return proxy_error(
                StatusCode::UNAUTHORIZED,
                "project_required",
                "send the project name as the Basic username",
            );
        }
    };
    if let Err(message) = request::validate_project(&project) {
        return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
    }

    match state.upstream.call_free(kind, &upstream_path).await {
        Ok(reply) => {
            let body = remove_login_field(&reply.body);
            json_body(
                StatusCode::from_u16(reply.http_status).unwrap_or(StatusCode::BAD_GATEWAY),
                body,
                [],
            )
        }
        Err(e) => upstream_error_response(&e),
    }
}

async fn sandbox_call(
    State(state): State<AppState>,
    matched: MatchedPath,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Bodies above 1 MiB are refused with the §14.4 shape (413
    // body_too_large). Reading is bounded here rather than by an extractor
    // default limit, so the error is a proxy error, not a plain rejection.
    let body: Bytes = match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return proxy_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "request body is above 1 MiB",
            );
        }
    };
    // The registered route is /sandbox + the configured upstream path.
    let upstream_path = matched
        .as_str()
        .strip_prefix("/sandbox")
        .expect("sandbox routes always carry the /sandbox prefix");

    // Callers send the project name as the Basic username; any password is
    // ignored and never forwarded (plan §14.1).
    let project = match basic_username(&headers) {
        Some(name) => name,
        None => {
            return proxy_error(
                StatusCode::UNAUTHORIZED,
                "project_required",
                "send the project name as the Basic username",
            );
        }
    };
    if let Err(message) = request::validate_project(&project) {
        return proxy_error(StatusCode::BAD_REQUEST, "invalid_project", &message);
    }

    if let Some(len) = content_length(&headers)
        && len > BODY_LIMIT
    {
        return proxy_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "request body is above 1 MiB",
        );
    }

    let task = match request::extract_single_task(&body) {
        Ok(task) => task,
        Err(err) => return body_error_response(&err),
    };
    let key = request::request_key(HostKind::Sandbox, upstream_path, &task);

    // A stored answer inside the reuse window costs nothing (EC-14).
    if let Some(hit) = state.store.find_reusable(&key) {
        return json_body(
            StatusCode::OK,
            hit.body.into(),
            [
                ("X-DFS-Cache", "hit"),
                ("X-DFS-Called-At", hit.called_at.as_str()),
                ("X-DFS-Stored", "true"),
            ],
        );
    }

    // Miss: call the sandbox, store the exact body, replay it later.
    let sent_body = body.clone();
    match state.upstream.call_sandbox(upstream_path, body).await {
        Ok(reply) => {
            let inspection = request::inspect_response(&reply.body);
            let called_at = now_rfc3339();
            let row = NewResponse {
                ledger_id: None, // sandbox rows carry no ledger row (EC-14)
                provider_id: inspection.provider_id.as_deref(),
                request_key: &key,
                endpoint: upstream_path,
                project: &project,
                request_json: &String::from_utf8_lossy(&sent_body),
                called_at: &called_at,
                http_status: reply.http_status,
                reusable: inspection.reusable,
                body: &reply.body,
            };
            let mut stored_header = "true";
            if let Err(e) = state.store.insert(&row) {
                // The caller still gets the body; the failure is loud
                // (Scenario 5 keeps serving, storage problems are visible).
                eprintln!("warning: could not store response: {e}");
                stored_header = "false";
            }
            json_body(
                StatusCode::from_u16(reply.http_status).unwrap_or(StatusCode::BAD_GATEWAY),
                reply.body,
                [
                    ("X-DFS-Cache", "miss"),
                    ("X-DFS-Called-At", called_at.as_str()),
                    ("X-DFS-Stored", stored_header),
                ],
            )
        }
        Err(e) => upstream_error_response(&e),
    }
}

/// Remove every `login` field from a JSON body (plan §13.1: user_data is
/// returned with `login` removed). A body that is not JSON passes through
/// unchanged; when nothing is removed the original bytes are returned so
/// responses stay byte-exact.
fn remove_login_field(body: &[u8]) -> Bytes {
    let mut value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Bytes::copy_from_slice(body),
    };
    if remove_login(&mut value) {
        match serde_json::to_vec(&value) {
            Ok(bytes) => Bytes::from(bytes),
            Err(_) => Bytes::copy_from_slice(body),
        }
    } else {
        Bytes::copy_from_slice(body)
    }
}

fn remove_login(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut removed = map.remove("login").is_some();
            for item in map.values_mut() {
                removed |= remove_login(item);
            }
            removed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |any, item| remove_login(item) | any),
        _ => false,
    }
}

fn content_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn basic_username(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, _ignored_password) = text.split_once(':')?;
    Some(user.to_string())
}

fn body_error_response(err: &BodyError) -> Response {
    let status = match err.status {
        "400" => StatusCode::BAD_REQUEST,
        other => {
            eprintln!("warning: unmapped body error status {other}");
            StatusCode::BAD_REQUEST
        }
    };
    proxy_error(status, err.code, &err.message)
}

fn upstream_error_response(err: &UpstreamError) -> Response {
    match err {
        UpstreamError::CredentialMissing | UpstreamError::CredentialUnreadable(_) => proxy_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "credential_invalid",
            "the API credential is missing or unreadable",
        ),
        UpstreamError::Connect(_) => proxy_error(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the upstream host could not be reached",
        ),
        UpstreamError::Timeout(_) => proxy_error(
            StatusCode::GATEWAY_TIMEOUT,
            "upstream_timeout",
            "the upstream host did not answer in time",
        ),
        UpstreamError::Other(_) => proxy_error(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the upstream call failed",
        ),
    }
}

/// §14.4: proxy errors are JSON with an `X-DFS-Proxy-Error` header, so a
/// proxy error is never mistaken for a DataForSEO one.
fn proxy_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({"error": {"code": code, "message": message, "retryable": false}});
    let mut response = (status, axum::Json(body)).into_response();
    if let Ok(value) = header::HeaderValue::from_str(code) {
        response.headers_mut().insert("X-DFS-Proxy-Error", value);
    }
    response
}

fn json_body<const N: usize>(
    status: StatusCode,
    body: Bytes,
    headers: [(&'static str, &str); N],
) -> Response {
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_is_removed_wherever_it_appears() {
        let body = br#"{"status_code":20000,"cost":0,"login":"user@example.invalid","money":{"balance":5000},"price":{"serp":0.002},"tasks":[{"login":"nested"}]}"#;
        let cleaned = remove_login_field(body);
        let text = String::from_utf8(cleaned.to_vec()).expect("utf8");
        assert!(!text.contains("login"), "login must be gone: {text}");
        assert!(text.contains("balance"), "the rest of the body stays");
        assert!(text.contains("serp"), "nested numbers stay");
    }

    #[test]
    fn a_body_without_login_is_returned_byte_for_byte() {
        let body = br#"{"status_code":20000,"cost":0}"#;
        assert_eq!(remove_login_field(body), Bytes::from_static(body));
        // Non-JSON bodies pass through untouched.
        assert_eq!(remove_login_field(b"oops"), Bytes::from_static(b"oops"));
    }
}
