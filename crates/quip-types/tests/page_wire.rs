use quip_types::*;
use serde_json::json;

const SESSION: &str = "018f0000-0000-7000-8000-000000000002";
const BRANCH: &str = "018f0000-0000-7000-8000-000000000003";
const NODE: &str = "018f0000-0000-7000-8000-000000000004";

#[test]
fn read_context_and_its_page_keep_their_wire_shapes() {
    let action = ClientAction::ReadContext {
        session_id: SESSION.parse().unwrap(),
        offset: 40,
        limit: 0,
    };
    let wire = json!({"type":"read_context","data":{
        "session_id":SESSION,"offset":40,"limit":0
    }});
    assert_eq!(serde_json::to_value(&action).unwrap(), wire);
    let read: ClientAction = serde_json::from_value(wire).unwrap();
    assert!(matches!(
        read,
        ClientAction::ReadContext {
            offset: 40,
            limit: 0,
            ..
        }
    ));

    let page = ContextPage {
        branch_id: BRANCH.parse().unwrap(),
        context_revision: 12,
        total: 41,
        messages: vec![ContextMessage {
            node_id: NODE.parse().unwrap(),
            created_at: 1_700_000_000_000,
            message: Message::text(Role::User, "hello"),
        }],
    };
    let answer = ServerResult::Context(Box::new(page.clone()));
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["type"], "context");
    assert_eq!(
        wire["data"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["branch_id", "context_revision", "total", "messages"]
    );
    assert_eq!(
        wire["data"]["messages"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["node_id", "created_at", "message"]
    );
    assert_eq!(
        wire["data"]["messages"][0]["message"],
        serde_json::to_value(Message::text(Role::User, "hello")).unwrap()
    );
    let ServerResult::Context(read) = serde_json::from_value(wire).unwrap() else {
        panic!("expected a context page");
    };
    assert_eq!(*read, page);
}
