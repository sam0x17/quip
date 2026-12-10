//! What a model under full access is sent stays as it was: knowing that
//! permissions can change costs a full-access chat nothing.
use super::*;
use std::path::Path;

/// The requests of the full-access turn below, recorded before the executor
/// told the model anything about its permissions.
const FULL_ACCESS_REQUESTS: &str = "tests/executor_permissions/full_access_requests.json";

/// `request` with each durable call ID, which is new in every run, replaced
/// by one placeholder.
fn without_call_ids(request: Value) -> Value {
    match request {
        Value::String(text) if text.starts_with("call_") && text.len() == 41 => {
            Value::String("call_<id>".into())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(without_call_ids).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, without_call_ids(value)))
                .collect(),
        ),
        other => other,
    }
}

/// A root chat under full access, as almost everyone runs, that calls a
/// tool and answers while the settings are saved again with the same
/// permissions. Its requests are the ones recorded before the executor told
/// the model anything about permissions, and the turn adds only its own
/// messages to the journal. `QUIP_BLESS_REQUESTS=1` records the requests
/// again, for a deliberate change to what every request carries.
#[tokio::test]
async fn a_full_access_turn_sends_the_recorded_requests_and_adds_only_its_messages() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    // A root chat has an MCP adapter even with no server enabled.
    with_mcp(&mut fixture, &Arc::new(InferenceProbe::default()));
    let before = fixture.history().len();
    let script = async {
        let (stream, first) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        respond(
            stream,
            "text/event-stream",
            &tool_reply("look", "ls", json!({})).bytes,
        )
        .await;
        let (stream, second) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        say(stream, "Done.").await;
        [first, second]
    };
    let (outcome, requests) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);

    let requests = Value::Array(requests.into_iter().map(without_call_ids).collect());
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(FULL_ACCESS_REQUESTS);
    if std::env::var_os("QUIP_BLESS_REQUESTS").is_some() {
        let text = serde_json::to_string_pretty(&requests).unwrap();
        std::fs::write(&path, text + "\n").unwrap();
    }
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        requests == recorded,
        "the requests differ from {FULL_ACCESS_REQUESTS}:\n{}",
        serde_json::to_string_pretty(&requests).unwrap()
    );

    let added: Vec<_> = fixture.history()[before..]
        .iter()
        .map(|node| match &node.payload {
            NodePayload::Message(message) => message.role,
            other => panic!("only the turn's messages are added: {other:?}"),
        })
        .collect();
    assert_eq!(added, [Role::Assistant, Role::Tool, Role::Assistant]);
}
