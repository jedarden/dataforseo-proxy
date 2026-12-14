//! Property (plan §7.3, §10.1): the request key treats two tasks as the
//! same when only object-key order, `keywords`/`targets` order, `tag`, or a
//! number's formatting differ — and as different for any other change.
//! Case and defaults stay significant, so "any other difference" covers
//! letter case, added and removed fields, array order for ordinary arrays,
//! and every value change.

use dataforseo_proxy::request::{HostKind, request_key};
use serde_json::{Value, json};

/// A tiny deterministic PRNG (splitmix64) so the property run is stable
/// across machines without adding a dependency.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// Fisher–Yates over JSON text key–value pairs, so "reordered keys" is
/// exercised at the text level before parsing, not just inside `Value`.
fn shuffled_task_text(order: &[(String, Value)], rng: &mut SplitMix64) -> String {
    let mut order: Vec<(String, Value)> = order.to_vec();
    for i in (1..order.len()).rev() {
        let j = rng.below(i + 1);
        order.swap(i, j);
    }
    let members: Vec<String> = order
        .into_iter()
        .map(|(key, value)| format!("{}:{}", serde_json::to_string(&key).expect("key"), value))
        .collect();
    format!("[{{{}}}]", members.join(","))
}

/// One random task object as key–value pairs, plus the same data as a
/// parsed `Value` for mutations.
fn random_task(rng: &mut SplitMix64) -> Vec<(String, Value)> {
    let strings = [
        "example keyword",
        "Example Keyword",
        "EXAMPLE KEYWORD",
        "example keyword!",
        "example-keyword",
        "another example keyword",
    ];
    let mut members: Vec<(String, Value)> = Vec::new();

    let push = |rng: &mut SplitMix64, members: &mut Vec<(String, Value)>, key: &str| {
        let value = match key {
            "keyword" | "language_code" | "se_domain" => {
                json!(strings[rng.below(strings.len())])
            }
            "depth" | "location_code" => json!(rng.below(100) as i64 + 1),
            "priority" => json!(rng.below(2) as i64),
            "load_async_ai_overviews" => json!(rng.chance(50)),
            "skip_failed_tasks" => json!(rng.chance(50)),
            "nothing" => json!(null),
            "inner" => {
                json!({"tag": rng.below(50) as i64, "note": strings[rng.below(strings.len())]})
            }
            "keywords" => {
                let n = rng.below(4) + 1;
                let items: Vec<Value> = (0..n)
                    .map(|_| json!(strings[rng.below(strings.len())]))
                    .collect();
                Value::Array(items)
            }
            "targets" => {
                let n = rng.below(4) + 1;
                let items: Vec<Value> = (0..n)
                    .map(|_| json!(strings[rng.below(strings.len())]))
                    .collect();
                Value::Array(items)
            }
            "search_param" => {
                // Distinct elements so reversing is always a real change.
                let n = rng.below(4) + 1;
                let items: Vec<Value> = (0..n).map(|i| json!((i as i64) * 17 + 3)).collect();
                Value::Array(items)
            }
            other => unreachable!("unknown pool key {other}"),
        };
        members.push((key.to_string(), value));
    };

    // `tag` is present often (the proxy owns it and strips it); a random
    // selection of the other keys fills the task.
    if rng.chance(60) {
        push(rng, &mut members, "keyword");
    }
    for key in [
        "depth",
        "location_code",
        "language_code",
        "se_domain",
        "priority",
        "load_async_ai_overviews",
        "skip_failed_tasks",
        "nothing",
        "inner",
        "keywords",
        "targets",
        "search_param",
    ] {
        if rng.chance(45) {
            push(rng, &mut members, key);
        }
    }
    if rng.chance(70) {
        members.push((
            "tag".to_string(),
            json!(format!("caller-tag-{}", rng.below(1000))),
        ));
    }
    if members.is_empty() {
        push(rng, &mut members, "keyword");
    }
    members
}

fn key_of(task: &Value) -> String {
    request_key(
        HostKind::Live,
        "/v3/serp/google/organic/live/advanced",
        task,
    )
}

fn parse_task_text(text: &str) -> Value {
    let parsed: Value = serde_json::from_str(text).expect("generated task text parses");
    parsed
        .as_array()
        .and_then(|a| a.first())
        .expect("one task")
        .clone()
}

#[test]
fn reordering_never_changes_the_key_but_any_other_difference_does() {
    let mut rng = SplitMix64::new(0xDF53_76F9_E626_5EED);

    for iteration in 0..500 {
        let members = random_task(&mut rng);
        let base_text = shuffled_task_text(&members, &mut rng);
        let base = parse_task_text(&base_text);
        let base_key = key_of(&base);

        // --- Same key: reordering, tag changes, number formatting. ---
        let reordered_text = shuffled_task_text(&members, &mut rng);
        let reordered = parse_task_text(&reordered_text);
        assert_eq!(
            key_of(&reordered),
            base_key,
            "iteration {iteration}: reordered object keys must give one key"
        );

        let mut tagged = base.clone();
        if let Some(map) = tagged.as_object_mut() {
            map.insert("tag".to_string(), json!("a-completely-different-tag"));
        }
        assert_eq!(
            key_of(&tagged),
            base_key,
            "iteration {iteration}: a caller tag must not change the key"
        );

        // An integer re-sent as the same value in float form.
        let mut float_form = base.clone();
        if let Some(depth) = float_form.get("depth").and_then(Value::as_i64) {
            float_form
                .as_object_mut()
                .expect("tasks are objects")
                .insert("depth".to_string(), json!(depth as f64));
            assert_eq!(
                key_of(&float_form),
                base_key,
                "iteration {iteration}: 10 and 10.0 are one key"
            );
        }

        // `keywords` and `targets` order does not change the answer, so it
        // must not change the key. Reversing the array is a genuine reorder
        // whenever its elements are not all identical.
        for sort_key in ["keywords", "targets"] {
            let mut shuffled = base.clone();
            if let Some(Value::Array(items)) = shuffled.get(sort_key).cloned()
                && items.len() >= 2
            {
                let rev: Vec<Value> = items.iter().rev().cloned().collect();
                shuffled
                    .as_object_mut()
                    .expect("tasks are objects")
                    .insert(sort_key.to_string(), Value::Array(rev));
                assert_eq!(
                    key_of(&shuffled),
                    base_key,
                    "iteration {iteration}: {sort_key} order must not change the key"
                );
            }
        }

        // --- Different key: every other difference. ---
        let key_pool = [
            "keyword",
            "language_code",
            "se_domain",
            "depth",
            "location_code",
            "priority",
            "load_async_ai_overviews",
            "skip_failed_tasks",
            "nothing",
            "inner",
            "keywords",
            "targets",
            "search_param",
        ];
        let mut mutated_any = false;
        for member_key in &key_pool {
            let original = match base.get(*member_key) {
                Some(v) => v.clone(),
                None => continue,
            };
            let mutated = mutate_value(&original, &mut rng);
            let mutated = match mutated {
                Some(v) => v,
                None => continue, // no meaningful mutation for this shape
            };
            let mut variant = base.clone();
            variant
                .as_object_mut()
                .expect("tasks are objects")
                .insert(member_key.to_string(), mutated);
            assert_ne!(
                key_of(&variant),
                base_key,
                "iteration {iteration}: changing {member_key} must change the key"
            );
            mutated_any = true;
        }

        // Adding a field is a difference.
        let mut added = base.clone();
        added
            .as_object_mut()
            .expect("tasks are objects")
            .insert("calc_strategy".to_string(), json!(1));
        assert_ne!(key_of(&added), base_key, "adding a field changes the key");

        // Removing a field is a difference.
        let mut removed = base.clone();
        if let Some(map) = removed.as_object_mut() {
            let removable = map
                .keys()
                .find(|k| k.as_str() != "tag")
                .expect("a non-tag key exists")
                .clone();
            map.remove(&removable);
            assert_ne!(
                key_of(&removed),
                base_key,
                "removing a field changes the key"
            );
        }

        // Letter case is significant — flip the case of the keyword value,
        // whichever case the generator drew.
        let current = base
            .get("keyword")
            .and_then(Value::as_str)
            .unwrap_or("example keyword")
            .to_string();
        let flipped = if current.chars().any(|c| c.is_lowercase()) {
            current.to_uppercase()
        } else {
            current.to_lowercase()
        };
        let mut cased = base.clone();
        cased
            .as_object_mut()
            .expect("tasks are objects")
            .insert("keyword".to_string(), json!(flipped));
        assert_ne!(key_of(&cased), base_key, "letter case changes the key");

        assert!(
            mutated_any,
            "iteration {iteration}: the generator should produce mutable members"
        );
    }
}

/// One semantic mutation of a value — the same field, different meaning.
/// Number *formatting* is deliberately absent: it must not change the key.
fn mutate_value(value: &Value, rng: &mut SplitMix64) -> Option<Value> {
    match value {
        Value::Null => Some(json!(1)),
        Value::Bool(b) => Some(json!(!b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(json!(i.wrapping_add(1)))
            } else {
                n.as_f64().map(|f| json!(f + 1.0))
            }
        }
        Value::String(s) => Some(json!(format!("{s}!"))),
        Value::Array(items) => {
            if items.iter().any(|i| i.is_string()) {
                // keywords/targets: change one element's text.
                let mut items = items.clone();
                let idx = rng.below(items.len());
                let element = items[idx].as_str().expect("string element").to_string();
                items[idx] = json!(format!("{element}!"));
                Some(Value::Array(items))
            } else {
                // An order-significant array: reverse it. Distinct elements
                // make that a real change; equal elements need an edit.
                let rev: Vec<Value> = items.iter().rev().cloned().collect();
                if rev == *items {
                    let mut items = items.clone();
                    let first = items[0].as_i64().expect("int element");
                    items[0] = json!(first + 1);
                    Some(Value::Array(items))
                } else {
                    Some(Value::Array(rev))
                }
            }
        }
        Value::Object(map) => {
            // A nested object: change one of its values, or add one.
            let mut out = map.clone();
            if let Some((_, inner_value)) = out.iter_mut().next()
                && let Some(mutated) = mutate_value(inner_value, rng)
            {
                *inner_value = mutated;
                return Some(Value::Object(out));
            }
            out.insert("added".to_string(), json!(1));
            Some(Value::Object(out))
        }
    }
}

/// The key binds the host kind and the endpoint path (plan §7.3).
#[test]
fn host_kind_and_endpoint_are_part_of_the_key() {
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
    let other_endpoint = request_key(
        HostKind::Sandbox,
        "/v3/keywords_data/google_ads/search_volume/live",
        &task,
    );
    assert_ne!(live, sandbox);
    assert_ne!(sandbox, other_endpoint);
    assert_ne!(live, other_endpoint);
}
