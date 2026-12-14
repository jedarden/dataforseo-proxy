//! A local fake DataForSEO for integration tests (plan §10.1, §10.3).
//!
//! The sandbox cannot produce cost, failure or timing, so tests run against
//! this fake instead. It speaks just enough HTTP/1.1 on a raw TCP listener
//! to answer `reqwest` faithfully, and can be reconfigured between calls:
//!
//! - **delay** — hold each answer for a configured time (`set_delay`);
//! - **failure** — a DataForSEO-shaped task failure (HTTP 200 with
//!   `status_code` 40501, EC-05) or an HTTP error status (`set_task_status`,
//!   `set_http_status`);
//! - **over-charge** — report a top-level `cost` above the endpoint's
//!   configured maximum (`set_cost_micro`, EC-03);
//! - **dropped connection** — read the whole request, then close the socket
//!   without answering (`set_drop_connections`, plan §8.2);
//! - **id_list** — the three `POST */id_list` paths return the calls of
//!   their own family in DataForSEO's history shape, paged, with the tag in
//!   `metadata` when asked; end times in the future are rejected (plan §6.2).
//!   `add_external_call` adds spend that did not come through the proxy;
//! - **rejected credential** — `set_password` makes every other one HTTP 401;
//! - **user_data** — the free `appendix/user_data` GET with a `login` field
//!   the proxy must remove (plan §13.1).
//!
//! Everything here is synthetic: no fixture in this module comes from the
//! paid API, and no keyword or project name in it is real research data.

#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// What the next paid-style call looks like. Fields are independent so a
/// test can over-charge without also failing, and so on.
#[derive(Debug, Clone)]
pub struct FakeConfig {
    /// The top-level `cost` the fake reports, in micro-dollars.
    pub cost_micro: i64,
    /// The first task's `status_code` (`20000` ok; `40501` = failure).
    pub task_status: i64,
    /// The top-level `status_code` (`20000` ok).
    pub top_status: i64,
    /// The HTTP status of the reply.
    pub http_status: u16,
    /// Hold each reply this long before sending it.
    pub delay: Duration,
    /// Read the request, then close the socket without answering.
    pub drop_connections: bool,
    /// Answer paid calls with an error body that carries no `cost` field
    /// (EC-04: an upstream error the proxy cannot price).
    pub no_cost: bool,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            cost_micro: 0,
            task_status: 20_000,
            top_status: 20_000,
            http_status: 200,
            delay: Duration::ZERO,
            drop_connections: false,
            no_cost: false,
        }
    }
}

/// One call the fake saw.
#[derive(Debug, Clone)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub body: String,
    /// The task `tag`, when the body carried one as a string.
    pub tag: Option<String>,
    /// The synthetic provider task id this call was given.
    pub task_id: String,
    /// The cost the fake reported for this call (config at the moment).
    pub cost_micro: i64,
    /// When the fake saw it.
    pub posted: OffsetDateTime,
}

struct Shared {
    config: Mutex<FakeConfig>,
    calls: Mutex<Vec<Call>>,
    counter: AtomicU64,
    /// The only password accepted; `None` accepts any.
    password: Mutex<Option<String>>,
}

/// Handle to the running fake. Clone cheaply; the state is shared.
#[derive(Clone)]
pub struct FakeDfs {
    pub addr: SocketAddr,
    shared: Arc<Shared>,
}

impl FakeDfs {
    pub async fn start() -> Self {
        Self::start_with(FakeConfig::default()).await
    }

    pub async fn start_with(config: FakeConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake DataForSEO");
        let addr = listener.local_addr().expect("fake address");
        let shared = Arc::new(Shared {
            config: Mutex::new(config),
            calls: Mutex::new(Vec::new()),
            counter: AtomicU64::new(0),
            password: Mutex::new(None),
        });
        let loop_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let shared = Arc::clone(&loop_shared);
                tokio::spawn(async move {
                    serve_connection(stream, shared).await;
                });
            }
        });
        Self { addr, shared }
    }

    fn config(&self) -> FakeConfig {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .clone()
    }

    /// Report this cost (micro-dollars) on the next paid-style calls.
    pub fn set_cost_micro(&self, cost_micro: i64) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .cost_micro = cost_micro;
    }

    /// The first task's `status_code` on the next calls (failure = 40501).
    pub fn set_task_status(&self, status: i64) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .task_status = status;
    }

    /// The top-level `status_code` on the next calls.
    pub fn set_top_status(&self, status: i64) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .top_status = status;
    }

    /// The HTTP status of the next replies.
    pub fn set_http_status(&self, status: u16) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .http_status = status;
    }

    /// Delay every reply by this long.
    pub fn set_delay(&self, delay: Duration) {
        self.shared.config.lock().expect("fake config mutex").delay = delay;
    }

    /// Read each request, then drop the connection without answering.
    pub fn set_drop_connections(&self, drop: bool) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .drop_connections = drop;
    }

    /// Answer paid calls with an error body that has no `cost` (EC-04).
    pub fn set_no_cost(&self, no_cost: bool) {
        self.shared
            .config
            .lock()
            .expect("fake config mutex")
            .no_cost = no_cost;
    }

    /// Accept only this password; every other request gets HTTP 401.
    pub fn set_password(&self, password: &str) {
        *self.shared.password.lock().expect("fake password mutex") = Some(password.to_string());
    }

    /// A charged call the proxy did not make, in the history `posted` ago.
    pub fn add_external_call(&self, path: &str, cost_micro: i64, posted: Duration) {
        let n = self.shared.counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.shared
            .calls
            .lock()
            .expect("fake calls mutex")
            .push(Call {
                method: "POST".to_string(),
                path: path.to_string(),
                body: String::new(),
                tag: None,
                task_id: format!("fake-task-{n}"),
                cost_micro,
                posted: OffsetDateTime::now_utc() - posted,
            });
    }

    /// Every call the fake has seen so far.
    pub fn calls(&self) -> Vec<Call> {
        self.shared.calls.lock().expect("fake calls mutex").clone()
    }

    /// Calls that represent a charged DataForSEO request: POSTs to a
    /// `/v3/...` path that is neither the free `user_data` nor an `id_list`.
    pub fn paid_calls(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| self.is_paid_shape(c))
            .collect()
    }

    pub fn paid_call_count(&self) -> usize {
        self.paid_calls().len()
    }

    fn is_paid_shape(&self, call: &Call) -> bool {
        call.method == "POST"
            && call.path.starts_with("/v3/")
            && !call.path.ends_with("/id_list")
            && call.path != "/v3/appendix/user_data"
    }
}

async fn serve_connection(mut stream: TcpStream, shared: Arc<Shared>) {
    let request = match read_request(&mut stream).await {
        Some(request) => request,
        None => return, // malformed or empty: just close
    };

    // Record every call before any behaviour: the provider saw the request
    // even when the answer is delayed or the connection is dropped.
    let call = record_call(&request, &shared);

    let config = shared.config.lock().expect("fake config mutex").clone();
    if config.drop_connections {
        // Accepted, then gone: exactly the shape §8.2's "dropped connection"
        // describes. Dropping the stream resets the connection.
        return;
    }
    if !config.delay.is_zero() {
        tokio::time::sleep(config.delay).await;
    }

    let mut status = config.http_status;
    let password = shared.password.lock().expect("fake password mutex").clone();
    let body = if password.is_some_and(|p| request.password != p) {
        status = 401;
        json!({"status_code": 40_100, "status_message": "Not authorized.", "cost": 0})
            .to_string()
            .into_bytes()
    } else if request.path == "/v3/appendix/user_data" {
        user_data_body()
    } else if request.path.ends_with("/id_list") {
        id_list_body(&shared, &request)
    } else {
        paid_body(&call, &config)
    };

    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let written = stream.write_all(response.as_bytes()).await;
    let flushed = stream.write_all(&body).await;
    let _ = stream.shutdown().await;
    let _ = (written, flushed); // a failed write only ends the fake's reply
}

struct RawRequest {
    method: String,
    path: String,
    body: Vec<u8>,
    /// The password of the Basic header, empty without one.
    password: String,
}

/// Read one HTTP/1.1 request: headers until the blank line, then
/// `Content-Length` bytes of body. Bounded, because the fake only ever
/// faces the proxy and the tests.
async fn read_request(stream: &mut TcpStream) -> Option<RawRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 256 * 1024 {
            return None;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_length = 0usize;
    let mut password = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().ok()?;
        }
        if name.trim().eq_ignore_ascii_case("authorization") {
            password = basic_password(value.trim()).unwrap_or_default();
        }
    }
    if content_length > 4 * 1024 * 1024 {
        return None;
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Some(RawRequest {
        method,
        path,
        body,
        password,
    })
}

fn basic_password(header: &str) -> Option<String> {
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(header.strip_prefix("Basic ")?)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    Some(text.split_once(':')?.1.to_string())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn record_call(request: &RawRequest, shared: &Shared) -> Call {
    let n = shared.counter.fetch_add(1, Ordering::SeqCst) + 1;
    let task_id = format!("fake-task-{n}");
    let body_text = String::from_utf8_lossy(&request.body).into_owned();
    let tag = serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|v| v.get(0)?.get("tag")?.as_str().map(str::to_owned));
    let cost_micro = shared.config.lock().expect("fake config mutex").cost_micro;
    let call = Call {
        method: request.method.clone(),
        path: request.path.clone(),
        body: body_text,
        tag,
        task_id,
        cost_micro,
        posted: OffsetDateTime::now_utc(),
    };
    shared
        .calls
        .lock()
        .expect("fake calls mutex")
        .push(call.clone());
    call
}

/// A paid-style reply in the DataForSEO response shape: top-level status and
/// cost, one task carrying the synthetic id, the echoed `tag` in `data`, and
/// the configured statuses (a failed task is HTTP 200 with 40501, EC-05).
/// With `no_cost`, an error body without any `cost` field instead (EC-04):
/// the proxy cannot price it and must count the reservation as `unknown`.
fn paid_body(call: &Call, config: &FakeConfig) -> Vec<u8> {
    if config.no_cost {
        return json!({
            "status_code": 50_000i64,
            "status_message": "Upstream error; no price reported.",
            "tasks": [{
                "id": call.task_id,
                "status_code": 50_000i64,
                "status_message": "Upstream error; no price reported.",
                "result_count": 0,
                "result": [],
            }],
        })
        .to_string()
        .into_bytes();
    }
    let cost = micros_as_json_number(config.cost_micro);
    let mut task = json!({
        "id": call.task_id,
        "status_code": config.task_status,
        "status_message": if config.task_status == 20_000 { "Ok." } else { "Task failed." },
        "cost": cost.clone(),
        "result_count": 0,
        "result": [],
    });
    if let Some(tag) = &call.tag {
        task["data"] = json!({ "tag": tag });
    }
    json!({
        "status_code": config.top_status,
        "status_message": if config.top_status == 20_000 { "Ok." } else { "Error." },
        "cost": cost,
        "tasks": [task],
    })
    .to_string()
    .into_bytes()
}

/// Provider history (plan §6.2) as `id_list` returns it: the charged calls of
/// the endpoint's family between the two times, one page of them, with the
/// tag under `metadata` when asked. A `datetime_to` in the future is task
/// error 40501, as observed on the real API.
fn id_list_body(shared: &Shared, request: &RawRequest) -> Vec<u8> {
    let asked: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let asked = &asked[0];
    let time = |key: &str| asked[key].as_str().map(str::to_owned).unwrap_or_default();
    let (from, to) = (time("datetime_from"), time("datetime_to"));
    let family = request.path.trim_end_matches("id_list");
    let history_time = |at: OffsetDateTime| dataforseo_proxy::reconcile::provider_time(at);
    let reply = |status: i64, result: Value| {
        json!({
            "status_code": 20_000,
            "status_message": "Ok.",
            "cost": 0,
            "tasks": [{"status_code": status, "cost": 0, "result": result}],
        })
        .to_string()
        .into_bytes()
    };
    if to > history_time(OffsetDateTime::now_utc()) {
        return reply(40_501, Value::Null);
    }
    let calls = shared.calls.lock().expect("fake calls mutex");
    let offset = asked["offset"].as_u64().unwrap_or(0) as usize;
    let limit = asked["limit"].as_u64().unwrap_or(1000) as usize;
    let entries: Vec<Value> = calls
        .iter()
        .filter(|c| c.method == "POST" && c.path.starts_with(family))
        .filter(|c| !c.path.ends_with("/id_list"))
        .filter(|c| {
            let posted = history_time(c.posted);
            posted >= from && posted <= to
        })
        .skip(offset)
        .take(limit)
        .map(|c| {
            let mut entry = json!({
                "id": c.task_id,
                "datetime_posted": history_time(c.posted),
                "status": "20000",
                "cost": micros_as_json_number(c.cost_micro),
            });
            if asked["include_metadata"] == true {
                entry["metadata"] = json!({"api": "example"});
                if let Some(tag) = &c.tag {
                    entry["metadata"]["tag"] = json!(tag);
                }
            }
            entry
        })
        .collect();
    reply(20_000, Value::Array(entries))
}

/// The free endpoint (plan §13.1): carries a `login` field the proxy must
/// remove before the caller sees it.
fn user_data_body() -> Vec<u8> {
    json!({
        "status_code": 20_000,
        "status_message": "Ok.",
        "cost": 0,
        "login": "fake-login@example.invalid",
        "money": { "balance": 10_000.0, "limits": {} },
        "price": { "serp_google_organic_live_advanced": 0.002 },
    })
    .to_string()
    .into_bytes()
}

/// Micro-dollars as the JSON number the real API would send, without
/// precision games: the fake's costs are small enough that the shortest
/// `f64` round-trips through the proxy's exact text parser.
fn micros_as_json_number(micro: i64) -> Value {
    json!(micro as f64 / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_a_post_with_the_configured_cost() {
        let fake = FakeDfs::start_with(FakeConfig {
            cost_micro: 40_000,
            ..FakeConfig::default()
        })
        .await;
        let mut stream = TcpStream::connect(fake.addr).await.expect("connect");
        // Content-Length is computed from the body: a mismatched one would
        // leave the fake waiting for bytes that never come.
        let body = br#"[{"keyword":"example keyword here"}]"#;
        let request = format!(
            "POST /v3/serp/google/organic/live/advanced HTTP/1.1\r\n\
             Content-Length: {}\r\n\r\n",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send head");
        stream.write_all(body).await.expect("send body");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        let text = String::from_utf8(response).expect("utf8");
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert!(text.contains("\"cost\":0.04"), "cost in the body: {text}");
        assert!(text.contains("fake-task-1"), "synthetic id: {text}");
        let calls = fake.paid_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].cost_micro, 40_000);
        assert_eq!(calls[0].tag, None);
    }

    #[tokio::test]
    async fn drop_connections_closes_without_a_response() {
        let fake = FakeDfs::start().await;
        fake.set_drop_connections(true);
        let mut stream = TcpStream::connect(fake.addr).await.expect("connect");
        stream
            .write_all(
                b"POST /v3/serp/google/organic/live/advanced HTTP/1.1\r\nContent-Length: 2\r\n\r\n[]",
            )
            .await
            .expect("send");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        assert!(
            response.is_empty(),
            "a dropped connection answers nothing: {response:?}"
        );
        assert_eq!(fake.paid_call_count(), 1, "the provider saw the request");
    }

    #[tokio::test]
    async fn id_list_lists_seen_calls_with_tags() {
        let fake = FakeDfs::start_with(FakeConfig {
            cost_micro: 120,
            ..FakeConfig::default()
        })
        .await;
        let mut stream = TcpStream::connect(fake.addr).await.expect("connect");
        let body = br#"[{"keyword":"example keyword","tag":"dfs-proxy:example-project:abc"}]"#;
        let head = format!(
            "POST /v3/serp/google/organic/live/advanced HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.expect("send head");
        stream.write_all(body).await.expect("send body");
        let mut ignored = Vec::new();
        let _ = stream.read_to_end(&mut ignored).await;

        let mut stream = TcpStream::connect(fake.addr).await.expect("connect 2");
        let query = json!([{
            "datetime_from": "2000-01-01 00:00:00 +00:00",
            "datetime_to": dataforseo_proxy::reconcile::provider_time(OffsetDateTime::now_utc()),
            "include_metadata": true,
        }])
        .to_string();
        let head = format!(
            "POST /v3/serp/id_list HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            query.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("send head 2");
        stream
            .write_all(query.as_bytes())
            .await
            .expect("send body 2");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read 2");
        let text = String::from_utf8(response).expect("utf8");
        assert!(text.contains("dfs-proxy:example-project:abc"), "{text}");
        assert!(text.contains("fake-task-1"), "{text}");
        let parsed: Value =
            serde_json::from_str(text.split("\r\n\r\n").nth(1).expect("body after headers"))
                .expect("json");
        let result = &parsed["tasks"][0]["result"];
        assert_eq!(result.as_array().expect("result").len(), 1);
    }
}
