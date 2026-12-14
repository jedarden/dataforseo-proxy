//! Endpoint and body checks, plus the request key (plan §6.1, §7.3).
//!
//! Two requests are the same when the upstream host kind, the endpoint path
//! and the canonical JSON of the single task are the same. Canonical form:
//! object keys sorted, numbers compared by value, `keywords` and `targets`
//! arrays sorted (their order does not change the answer), every other array
//! kept in order, and `tag` removed from the task because the proxy replaces
//! it. Nothing else is normalized: letter case and defaults stay significant,
//! so two requests that might differ are treated as different.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Upstream host kind. Part of the key so a sandbox answer can never be
/// served for a live request or the other way around (plan §7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKind {
    Live,
    Sandbox,
}

impl HostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HostKind::Live => "live",
            HostKind::Sandbox => "sandbox",
        }
    }
}

/// A request-body problem, mapped onto §14.4 error codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyError {
    pub status: &'static str, // HTTP status text of the axum code, set in http.rs
    pub code: &'static str,
    pub message: String,
}

impl BodyError {
    fn invalid_body(message: impl Into<String>) -> Self {
        Self {
            status: "400",
            code: "invalid_body",
            message: message.into(),
        }
    }

    fn one_task_required(message: impl Into<String>) -> Self {
        Self {
            status: "400",
            code: "one_task_required",
            message: message.into(),
        }
    }

    fn callback_not_allowed(field: &str) -> Self {
        Self {
            status: "400",
            code: "callback_not_allowed",
            message: format!("task must not contain {field}; results must not be sent elsewhere"),
        }
    }
}

/// SHA-256 hex of `host_kind \n endpoint \n canonical task` (plan §7.3).
pub fn request_key(host_kind: HostKind, endpoint: &str, task: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(host_kind.as_str());
    hasher.update(b"\n");
    hasher.update(endpoint.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical_task(task).as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Canonical JSON text of one task object (plan §7.3).
pub fn canonical_task(task: &Value) -> String {
    let mut out = String::new();
    // `tag` is removed only at the task's own level: that is the field the
    // proxy owns (plan §6.2). A param named `tag` deeper inside a call keeps
    // contributing to the key.
    write_value(&mut out, task, /*strip_tag=*/ true);
    out
}

fn write_value(out: &mut String, value: &Value, strip_tag: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => write_number(out, n),
        Value::String(s) => write_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item, false);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort(); // byte order; serde_json objects are read-only here
            out.push('{');
            let mut first = true;
            for key in keys {
                if strip_tag && key == "tag" {
                    continue;
                }
                let item = &map[key];
                if !first {
                    out.push(',');
                }
                first = false;
                write_string(out, key);
                out.push(':');
                if is_sorted_array(key, item) {
                    write_sorted_array(out, item);
                } else {
                    write_value(out, item, false);
                }
            }
            out.push('}');
        }
    }
}

fn is_sorted_array(key: &str, value: &Value) -> bool {
    (key == "keywords" || key == "targets") && value.is_array()
}

/// `keywords` and `targets` are sorted because their order does not change
/// the answer (plan §7.3). Elements are compared by canonical form, so
/// `1` and `1.0` sort together and objects compare by their sorted fields.
fn write_sorted_array(out: &mut String, value: &Value) {
    let items = value.as_array().expect("checked by is_sorted_array");
    let mut rendered: Vec<String> = items
        .iter()
        .map(|item| {
            let mut s = String::new();
            write_value(&mut s, item, false);
            s
        })
        .collect();
    rendered.sort();
    out.push('[');
    out.push_str(&rendered.join(","));
    out.push(']');
}

/// Numbers are compared by value (plan §7.3): `1`, `1.0` and `1e0` collapse
/// to the same text. Integers keep full precision; fractions use the
/// shortest representation serde_json produces for their `f64` value.
fn write_number(out: &mut String, n: &serde_json::Number) {
    if let Some(i) = n.as_i64() {
        out.push_str(&i.to_string());
        return;
    }
    if let Some(u) = n.as_u64() {
        out.push_str(&u.to_string());
        return;
    }
    match n.as_f64() {
        // 0.0 and -0.0 compare equal, so one canonical form covers both.
        Some(0.0) => out.push('0'),
        Some(f) if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0 => {
            out.push_str(&(f as i64).to_string());
        }
        Some(f) => {
            if let Some(n) = serde_json::Number::from_f64(f) {
                out.push_str(&n.to_string());
            } else {
                out.push_str("null"); // NaN and infinity cannot appear in parsed JSON
            }
        }
        None => out.push_str("null"),
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push_str(&serde_json::to_string(s).expect("string serialization cannot fail"));
}

/// DataForSEO POST bodies are a JSON array of task objects; one task per
/// request keeps one key, one cost and one reservation together (EC-01).
pub fn extract_single_task(body: &[u8]) -> Result<Value, BodyError> {
    let parsed: Value = serde_json::from_slice(body)
        .map_err(|e| BodyError::invalid_body(format!("body is not valid JSON: {e}")))?;
    let tasks = parsed
        .as_array()
        .ok_or_else(|| BodyError::invalid_body("body must be a JSON array of tasks"))?;
    if tasks.len() != 1 {
        return Err(BodyError::one_task_required(format!(
            "body must hold exactly one task, found {}",
            tasks.len()
        )));
    }
    let task = tasks[0].clone();
    if !task.is_object() {
        return Err(BodyError::invalid_body("task must be a JSON object"));
    }
    for field in ["postback_url", "pingback_url"] {
        if task.get(field).is_some() {
            return Err(BodyError::callback_not_allowed(field));
        }
    }
    Ok(task)
}

/// Project names (EC-10): `[a-z0-9][a-z0-9._-]{0,63}`; `external` is reserved
/// for spend that bypassed the proxy (plan §6.2).
pub fn validate_project(name: &str) -> Result<(), String> {
    if name == "external" {
        return Err("`external` is a reserved project name".to_string());
    }
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(format!(
            "project name must be 1..=64 bytes, got {}",
            bytes.len()
        ));
    }
    let ok_later =
        |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-';
    let ok_first = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !ok_first(bytes[0]) || !bytes[1..].iter().all(|&b| ok_later(b)) {
        return Err("project name must match [a-z0-9][a-z0-9._-]{0,63}".to_string());
    }
    Ok(())
}

/// What the response tells the store (plan §3, §7.1): a response may be
/// reused only when the top-level and the first task `status_code` are both
/// `20000`, and its provider task id, when present, is unique in storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseInspection {
    pub provider_id: Option<String>,
    pub reusable: bool,
}

pub fn inspect_response(body: &[u8]) -> ResponseInspection {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return ResponseInspection {
                provider_id: None,
                reusable: false,
            };
        }
    };
    let top_ok = parsed.get("status_code").and_then(Value::as_i64) == Some(20_000);
    let task0 = parsed
        .get("tasks")
        .and_then(Value::as_array)
        .and_then(|t| t.first());
    let task_ok = task0
        .and_then(|t| t.get("status_code"))
        .and_then(Value::as_i64)
        == Some(20_000);
    let provider_id = task0
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    ResponseInspection {
        provider_id,
        reusable: top_ok && task_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key_of(task: &Value) -> String {
        request_key(
            HostKind::Sandbox,
            "/v3/serp/google/organic/live/advanced",
            task,
        )
    }

    #[test]
    fn key_order_does_not_change_the_key() {
        let a = json!({"keyword": "example keyword", "depth": 10});
        let b = json!({"depth": 10, "keyword": "example keyword"});
        assert_eq!(key_of(&a), key_of(&b));
    }

    #[test]
    fn tag_is_removed_from_the_key() {
        let a = json!({"keyword": "example keyword", "tag": "one"});
        let b = json!({"keyword": "example keyword", "tag": "two"});
        assert_eq!(key_of(&a), key_of(&b));
    }

    #[test]
    fn numbers_are_compared_by_value() {
        let a = json!({"depth": 10});
        let b = json!({"depth": 10.0});
        let c = json!({"depth": 1e1});
        assert_eq!(key_of(&a), key_of(&b));
        assert_eq!(key_of(&a), key_of(&c));
    }

    #[test]
    fn keywords_array_is_sorted() {
        let a = json!({"keywords": ["a", "b"]});
        let b = json!({"keywords": ["b", "a"]});
        assert_eq!(key_of(&a), key_of(&b));
    }

    #[test]
    fn targets_array_of_objects_is_sorted_by_content() {
        let a = json!({"targets": [{"target": "a.example"}, {"target": "b.example"}]});
        let b = json!({"targets": [{"target": "b.example"}, {"target": "a.example"}]});
        assert_eq!(key_of(&a), key_of(&b));
    }

    #[test]
    fn other_arrays_keep_their_order() {
        let a = json!({"location_code": 2840, "search_param": [{"p": 1}, {"p": 2}]});
        let b = json!({"location_code": 2840, "search_param": [{"p": 2}, {"p": 1}]});
        assert_ne!(key_of(&a), key_of(&b));
    }

    #[test]
    fn nested_tag_field_still_counts() {
        let a = json!({"keyword": "example keyword", "inner": {"tag": 1}});
        let b = json!({"keyword": "example keyword", "inner": {"tag": 2}});
        assert_ne!(key_of(&a), key_of(&b));
    }

    #[test]
    fn letter_case_stays_significant() {
        let a = json!({"keyword": "Example Keyword"});
        let b = json!({"keyword": "example keyword"});
        assert_ne!(key_of(&a), key_of(&b));
    }

    #[test]
    fn key_binds_host_kind_and_endpoint() {
        let task = json!({"keyword": "example keyword"});
        let live = request_key(
            HostKind::Live,
            "/v3/serp/google/organic/live/advanced",
            &task,
        );
        let sandbox = request_key(
            HostKind::Sandbox,
            "/v3/serp/google/organic/live/advanced",
            &task,
        );
        let other = request_key(
            HostKind::Sandbox,
            "/v3/serp/bing/organic/live/advanced",
            &task,
        );
        assert_ne!(live, sandbox);
        assert_ne!(sandbox, other);
    }

    #[test]
    fn canonical_form_is_stable_json() {
        let out = canonical_task(&json!({"b": 1, "a": [2, 1], "s": "x\"y"}));
        assert_eq!(out, r#"{"a":[2,1],"b":1,"s":"x\"y"}"#);
    }

    #[test]
    fn single_task_is_extracted() {
        // DataForSEO POST bodies are a top-level JSON array of task objects.
        let body = br#"[{"keyword":"example keyword"}]"#;
        let task = extract_single_task(body).expect("one task");
        assert_eq!(task, json!({"keyword": "example keyword"}));
    }

    #[test]
    fn zero_or_several_tasks_are_refused() {
        let err = extract_single_task(b"[]").unwrap_err();
        assert_eq!(err.code, "one_task_required");
        let err = extract_single_task(br#"[{"keyword":"a"},{"keyword":"b"}]"#).unwrap_err();
        assert_eq!(err.code, "one_task_required");
    }

    #[test]
    fn broken_bodies_are_invalid() {
        assert_eq!(
            extract_single_task(b"not json").unwrap_err().code,
            "invalid_body"
        );
        assert_eq!(
            extract_single_task(br#"{"keyword":"a"}"#).unwrap_err().code,
            "invalid_body"
        );
    }

    #[test]
    fn callbacks_are_refused() {
        let err = extract_single_task(
            br#"[{"keyword":"a","postback_url":"https://example.invalid/cb"}]"#,
        )
        .unwrap_err();
        assert_eq!(err.code, "callback_not_allowed");
        let err = extract_single_task(
            br#"[{"keyword":"a","pingback_url":"https://example.invalid/cb"}]"#,
        )
        .unwrap_err();
        assert_eq!(err.code, "callback_not_allowed");
    }

    #[test]
    fn project_names_are_validated() {
        assert!(validate_project("example-project").is_ok());
        assert!(validate_project("a").is_ok());
        assert!(validate_project("proj_01.sub-x").is_ok());
        assert!(validate_project("").is_err());
        assert!(validate_project("-lead").is_err());
        assert!(validate_project("Project").is_err());
        assert!(validate_project("has space").is_err());
        assert!(validate_project("external").is_err());
        assert!(validate_project(&"x".repeat(65)).is_err());
    }

    #[test]
    fn reusable_only_when_both_status_codes_are_20000() {
        let good = br#"{"status_code":20000,"cost":0,"tasks":[{"id":"sandbox-task-1","status_code":20000,"cost":0,"result":[]}]}"#;
        let ins = inspect_response(good);
        assert!(ins.reusable);
        assert_eq!(ins.provider_id.as_deref(), Some("sandbox-task-1"));

        // Sandbox reports invalid fields as 40501 inside HTTP 200.
        let failed_task =
            br#"{"status_code":20000,"cost":0,"tasks":[{"id":"x","status_code":40501,"cost":0}]}"#;
        assert!(!inspect_response(failed_task).reusable);

        let failed_top =
            br#"{"status_code":40100,"cost":0,"tasks":[{"id":"x","status_code":40100,"cost":0}]}"#;
        assert!(!inspect_response(failed_top).reusable);

        assert!(!inspect_response(b"<html>not json</html>").reusable);
    }
}
