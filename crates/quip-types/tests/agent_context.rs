use quip_types::{AgentSpawnArgs, ContextRequest};
use serde_json::{from_value, json, to_value};

#[test]
fn spawn_context_has_one_string_grammar_and_is_absent_on_old_commands() {
    let mut args: AgentSpawnArgs = from_value(json!({"objective": "Read"})).unwrap();
    assert_eq!(args.context, None);
    assert!(to_value(&args).unwrap().get("context").is_none());
    for (wire, request) in [
        ("default", ContextRequest::Default),
        ("full", ContextRequest::Full),
        ("10000", ContextRequest::Tokens(10_000)),
        ("1048576", ContextRequest::Tokens(1_048_576)),
        ("9999999", ContextRequest::Tokens(9_999_999)),
    ] {
        args.context = Some(request);
        let value = to_value(&args).unwrap();
        assert_eq!(value["context"], wire);
        assert_eq!(from_value::<AgentSpawnArgs>(value).unwrap(), args);
    }
    for invalid in [
        "max",
        "full ",
        "9999",
        "065536",
        "1.2e5",
        "+64000",
        "10000000",
        "１２３４５",
    ] {
        assert!(from_value::<ContextRequest>(json!(invalid)).is_err());
    }
    assert!(from_value::<ContextRequest>(json!(65536)).is_err());
}
