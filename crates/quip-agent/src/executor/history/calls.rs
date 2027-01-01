//! A proposed invocation and a recorded outcome are different history steps.
//! Never serialize the provider item that accompanied a call.

use super::{ContentBlock, SecretRedactor, Value, json};
use crate::secrets::{is_credential_header, is_secret_name};

pub(super) fn visible_call(
    block: &ContentBlock,
    text: &mut String,
    secrets: Option<&SecretRedactor>,
) {
    let ContentBlock::ToolCall {
        name,
        arguments,
        call_id,
        ..
    } = block
    else {
        return;
    };
    // Scrub fields before JSON escaping or splitting into pages. The
    // history reader checks the joined text again before doing a search.
    let mut call = json!({"name":name, "call_id":call_id, "arguments":arguments});
    if let Some(secrets) = secrets {
        secrets.redact_json(&mut call);
    }
    scrub_fields(&mut call, &|s| super::redact(s, secrets));
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("Tool request: ");
    text.push_str(&call.to_string());
}

fn scrub_fields(value: &mut Value, scrub: &impl Fn(&mut String)) {
    match value {
        Value::String(s) => scrub(s),
        Value::Array(items) => {
            for item in items {
                scrub_fields(item, scrub);
            }
        }
        Value::Object(fields) => {
            for (mut key, mut item) in std::mem::take(fields) {
                if key == "encrypted_content"
                    || is_secret_name(&key)
                    || is_credential_header(&key, "")
                {
                    item = Value::String("<redacted>".into());
                } else {
                    scrub_fields(&mut item, scrub);
                }
                scrub(&mut key);
                if fields.insert(key, item).is_some() {
                    // Two original names mapped to the same redacted key.
                    *value = Value::String("<redacted>".into());
                    return;
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_retain_ids_and_arguments_but_never_provider_blocks_or_credentials() {
        let secrets = SecretRedactor::new(
            [("API_TOKEN", "fixture-\"value")],
            &crate::secrets::Credentials::new(),
        );
        let mut text = "Checking".to_string();
        for part in [
            ContentBlock::thinking("hidden"),
            ContentBlock::tool_call(
                "check-17",
                "bash",
                json!({
                    "command": "check 'fixture-\"value'",
                    "headers":[{"Authorization":"private", "encrypted_content":"opaque"}],
                    "nested":{"fixture-\"value": "ordinary"},
                }),
            ),
            ContentBlock::tool_call("check-18", "read", json!({"path":"雪.txt"})),
        ] {
            visible_call(&part, &mut text, Some(&secrets));
        }
        assert_eq!(text.lines().count(), 3);
        for term in [
            "check-17",
            "check-18",
            "command",
            "ordinary",
            "雪.txt",
            "<redacted:API_TOKEN>",
        ] {
            assert!(text.contains(term), "{term}");
        }
        for term in ["fixture-", "hidden", "opaque", "private"] {
            assert!(!text.contains(term), "{term}");
        }
    }
}
