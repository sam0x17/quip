//! Compare public session records against captured reference shapes. The
//! provider is synthetic and the capture contains no conversation content.

use serde_json::{Value, json};
use std::{fs, path::Path};

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/rpc"))
}

fn reference(file: &str) -> Value {
    let bytes = fs::read(root().join("reference").join(file)).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn keys(value: &Value, except: &Value) -> Vec<String> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .filter(|key| {
            !except
                .as_array()
                .is_some_and(|skip| skip.iter().any(|field| field == key.as_str()))
        })
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn shape(record: &Value, extra: &Value) -> Value {
    let response = record["type"] == "response";
    let mut fields = keys(record, &extra[if response { "response" } else { "event" }]);
    let mut shape = json!({"type": record["type"]});
    for field in ["command", "success"] {
        if let Some(value) = record.get(field) {
            shape[field] = value.clone();
        }
    }
    if let Some(role) = record["message"].get("role") {
        shape["role"] = role.clone();
    }
    if let Some(delta) = record["assistantMessageEvent"].get("type") {
        shape["delta"] = delta.clone();
    }
    if let Some(data) = record.get("data") {
        let command = record["command"].as_str().unwrap();
        let remaining = keys(data, &extra[command]);
        if command == "abort" && remaining.is_empty() {
            fields.retain(|field| field != "data");
        } else {
            shape["dataKeys"] = json!(remaining);
        }
    }
    shape["keys"] = json!(fields);
    shape
}

/// A preview delta may not reach the reader before the committed message.
/// Check every delta that did arrive, including its enclosing block.
fn comparable(records: &[Value]) -> (Vec<&Value>, Vec<&Value>, Vec<&Value>) {
    let mut events = Vec::new();
    let mut queue = Vec::new();
    let mut answers = Vec::new();
    for record in records {
        match record["type"].as_str().unwrap() {
            "response" => answers.push(record),
            "queue_update" => queue.push(record),
            "message_start" | "message_end" if record["role"] == "system" => {}
            "message_update"
                if matches!(
                    record["delta"].as_str(),
                    Some("toolcall_delta" | "text_delta")
                ) =>
            {
                let prior: &&Value = events.last().expect("delta within a block");
                let start = record["delta"]
                    .as_str()
                    .unwrap()
                    .replace("_delta", "_start");
                assert_eq!(prior["delta"], start);
                assert_eq!(prior["keys"], record["keys"]);
            }
            _ => events.push(record),
        }
    }
    answers.sort_by_key(|record| record["command"].as_str().unwrap());
    (events, queue, answers)
}

/// Match every compatible event and top-level key, including response
/// payload keys. Additional fields are explicitly listed in the fixture.
pub fn compare(name: &str, records: &[Value]) {
    let captured = reference("events.json");
    let differences = reference("divergences.json");
    assert_eq!(captured["version"], "1.8.0");
    assert_eq!(differences["version"], captured["version"]);
    let expected = captured["scenarios"][name].as_array().unwrap();
    let actual: Vec<_> = records
        .iter()
        .map(|record| shape(record, &differences["extraKeys"]))
        .collect();
    assert!(!actual.iter().any(|row| row["role"] == "system"));
    let (events, queue, responses) = comparable(&actual);
    let (mut reference, expected_queue, expected_responses) = comparable(expected);
    if name == "tool-turn" {
        // This parent replies before the call. Require the same text block
        // as a basic prompt and leave the captured tool sequence intact.
        let index = reference
            .iter()
            .position(|row| row["delta"] == "toolcall_start")
            .unwrap();
        let basic = captured["scenarios"]["basic-prompt"].as_array().unwrap();
        let text = basic
            .iter()
            .filter(|row| matches!(row["delta"].as_str(), Some("text_start" | "text_end")));
        reference.splice(index..index, text);
        // A streamed tool can start while the preceding text block is
        // still open. Both ends then arrive in order at message commit.
        if events
            .get(index + 1)
            .is_some_and(|row| row["delta"] == "toolcall_start")
        {
            reference.swap(index + 1, index + 2);
        }
    }
    assert_eq!(events.len(), reference.len(), "{name}: {events:?}");
    for (index, (row, expected)) in events.iter().zip(reference).enumerate() {
        assert_eq!(*row, expected, "{name} event {index}");
    }
    assert_eq!(queue, expected_queue, "{name} queue");
    assert_eq!(responses, expected_responses, "{name} responses");
}

/// The named requests of a wire scenario. Tests supply their own model
/// replies and barriers and can replace runtime values such as a session ID.
pub fn inputs(name: &str) -> Vec<Value> {
    records(name, "in")
}

fn records(name: &str, direction: &str) -> Vec<Value> {
    let path = root().join("v1").join(format!("{name}.jsonl"));
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut entry: Value = serde_json::from_str(line).unwrap();
            assert!(matches!(entry["dir"].as_str(), Some("in" | "out")));
            (entry["dir"] == direction).then(|| entry["record"].take())
        })
        .collect()
}

#[derive(Default)]
struct Bindings {
    ids: std::collections::BTreeMap<String, uuid::Uuid>,
    seq: Option<u64>,
}

impl Bindings {
    fn matches(&mut self, expected: &Value, actual: &Value) {
        match expected {
            Value::Object(fields) => {
                for (field, pattern) in fields {
                    self.matches(
                        pattern,
                        actual
                            .get(field)
                            .unwrap_or_else(|| panic!("missing {field} in {actual}")),
                    );
                }
            }
            Value::String(token) if token == "$any" => {}
            Value::String(token) if token == "$seq" => {
                let seq = actual.as_u64().unwrap();
                assert!(
                    self.seq.is_none_or(|last| last < seq),
                    "non-increasing cursor {seq}"
                );
                self.seq = Some(seq);
            }
            Value::String(token) if token == "$ts" => {
                if let Some(text) = actual.as_str() {
                    assert!(text.contains('T') && text.ends_with('Z'), "{text}");
                } else {
                    assert!(actual.as_u64().is_some_and(|n| n > 0));
                }
            }
            Value::String(token) if token.starts_with("$uuid:") => {
                let id = uuid::Uuid::parse_str(actual.as_str().unwrap()).unwrap();
                assert_eq!(*self.ids.entry(token.clone()).or_insert(id), id, "{token}");
            }
            _ => assert_eq!(actual, expected),
        }
    }
}

/// Check selected durable milestones in order. Responses are matched by
/// ID and command, independently of read concurrency. A response cannot
/// overtake a journal event its receipt promises to have written.
pub fn verify(name: &str, actual: &[Value]) {
    let mut bindings = Bindings::default();
    let mut next = 0;
    let mut seen = std::collections::BTreeSet::new();
    let expected = records(name, "out");
    assert!(!expected.is_empty());
    for record in expected {
        let found = if record["type"] == "response" {
            let index = actual
                .iter()
                .enumerate()
                .position(|(i, row)| {
                    !seen.contains(&i)
                        && row["type"] == "response"
                        && row["id"] == record["id"]
                        && row["command"] == record["command"]
                })
                .unwrap_or_else(|| panic!("{name} missing reply for {record}"));
            assert!(seen.insert(index));
            if let Some(last) = actual[index]["events"]["last"].as_u64() {
                assert!(
                    !actual[index + 1..]
                        .iter()
                        .any(|row| row["seq"].as_u64().is_some_and(|n| n <= last)),
                    "{name} event arrived after its response"
                );
            }
            &actual[index]
        } else {
            let index = actual[next..]
                .iter()
                .position(|row| row["type"] == record["type"])
                .unwrap_or_else(|| panic!("{name} missing event {record} after {next}"));
            next += index + 1;
            &actual[next - 1]
        };
        bindings.matches(&record, found);
    }
    assert_eq!(
        seen.len(),
        actual
            .iter()
            .filter(|row| row["type"] == "response")
            .count(),
        "{name} unexpected reply"
    );
}
