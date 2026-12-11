use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_types::*;
use serde_json::json;

#[test]
fn max_size_prompt_text_round_trips_under_both_frame_limits() {
    let prefix = "/review 雪\n";
    let text = format!(
        "{prefix}{}",
        "\x01".repeat(MAX_STORED_TEXT_BYTES - prefix.len())
    );
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::ExpandPromptTemplate {
            session_id: SessionId::new(),
            input: text.clone(),
            templates_only: false,
        },
    };
    let mut frame = serde_json::to_vec(&request).unwrap();
    frame.push(b'\n');
    assert!(frame.len() <= MAX_FRAME_BYTES);
    let decoded: ClientRequest = serde_json::from_slice(&frame).unwrap();
    let ClientAction::ExpandPromptTemplate { input, .. } = decoded.action else {
        panic!("expected a prompt expansion request");
    };
    assert_eq!(input, text);

    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: request.request_id,
        result: Ok(ServerResult::ExpandedPrompt(Some(text.clone()))),
    };
    let mut frame = serde_json::to_vec(&response).unwrap();
    frame.push(b'\n');
    assert!(frame.len() <= MAX_FRAME_BYTES);
    let decoded: ServerResponse = serde_json::from_slice(&frame).unwrap();
    let Ok(ServerResult::ExpandedPrompt(Some(expanded))) = decoded.result else {
        panic!("expected an expanded prompt");
    };
    assert_eq!(expanded, text);
}

#[test]
fn expansion_checks_the_decoded_text_size_on_every_wire_path() {
    let text = "x".repeat(MAX_STORED_TEXT_BYTES + 1);
    let session_id = SessionId::new();
    let request = ClientAction::ExpandPromptTemplate {
        session_id,
        input: text.clone(),
        templates_only: false,
    };
    let encoded = STANDARD.encode(&text);
    let response = ServerResult::ExpandedPrompt(Some(text));
    assert!(serde_json::to_vec(&request).is_err());
    assert!(serde_json::to_vec(&response).is_err());

    let request = json!({ "type": "expand_prompt_template", "data": {
        "session_id": session_id, "input": encoded,
    } });
    let response = json!({ "type": "expanded_prompt", "data": encoded });
    assert!(serde_json::from_value::<ClientAction>(request).is_err());
    assert!(serde_json::from_value::<ServerResult>(response).is_err());
}

#[test]
fn expansion_distinguishes_empty_text_from_a_missing_template() {
    for expected in [None, Some(String::new())] {
        let wire = serde_json::to_value(ServerResult::ExpandedPrompt(expected.clone())).unwrap();
        let ServerResult::ExpandedPrompt(actual) = serde_json::from_value(wire).unwrap() else {
            panic!("expected a prompt expansion result");
        };
        assert_eq!(actual, expected);
    }
    for invalid in ["%%%", "/w=="] {
        let response = json!({ "type": "expanded_prompt", "data": invalid });
        assert!(serde_json::from_value::<ServerResult>(response).is_err());
    }
}

/// A daemon from before `templates_only` decodes neither more nor less than
/// it did, and ignores the field when it is set.
#[test]
fn templates_only_is_sent_only_when_set() {
    let session_id = SessionId::new();
    let encoded = STANDARD.encode("/skill:x");
    for templates_only in [false, true] {
        let request = ClientAction::ExpandPromptTemplate {
            session_id,
            input: "/skill:x".into(),
            templates_only,
        };
        let mut data = json!({ "session_id": session_id, "input": encoded });
        if templates_only {
            data["templates_only"] = json!(true);
        }
        let wire = json!({ "type": "expand_prompt_template", "data": data });
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        let ClientAction::ExpandPromptTemplate {
            templates_only: decoded,
            ..
        } = serde_json::from_value(wire).unwrap()
        else {
            panic!("expected a prompt expansion request");
        };
        assert_eq!(decoded, templates_only);
    }
}
