//! Routes, headers and error bodies (plan §6.1, §14.1, §14.4).
//!
//! Phase 0 registers one route per configured endpoint under `/sandbox`
//! (§14.1) and refuses everything else, so the proxy cannot be turned into a
//! generic gateway (§3). Request bodies above 1 MiB are refused; response
//! bodies are returned exactly as DataForSEO sent them.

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
use serde_json::json;

use crate::{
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
    pub endpoints: Arc<Vec<String>>,
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/health", get(|| async { "ok\n" }))
        .route("/ready", get(ready));
    for path in state.endpoints.iter() {
        app = app.route(&format!("/sandbox{path}"), post(sandbox_call));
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
            "the sandbox could not be reached",
        ),
        UpstreamError::Timeout(_) => proxy_error(
            StatusCode::GATEWAY_TIMEOUT,
            "upstream_timeout",
            "the sandbox did not answer in time",
        ),
        UpstreamError::Other(_) => proxy_error(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "the sandbox call failed",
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
