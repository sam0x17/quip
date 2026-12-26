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

#[test]
fn read_session_nodes_and_its_page_keep_their_wire_shapes() {
    let action = ClientAction::ReadSessionNodes {
        session_id: SESSION.parse().unwrap(),
        after: Some(NODE.parse().unwrap()),
        limit: 256,
    };
    let wire = json!({"type":"read_session_nodes","data":{
        "session_id":SESSION,"after":NODE,"limit":256
    }});
    assert_eq!(serde_json::to_value(&action).unwrap(), wire);
    // The first page may leave the cursor out.
    let first: ClientAction = serde_json::from_value(json!({"type":"read_session_nodes","data":{
        "session_id":SESSION,"limit":256
    }}))
    .unwrap();
    assert!(matches!(
        first,
        ClientAction::ReadSessionNodes {
            after: None,
            limit: 256,
            ..
        }
    ));

    let node = ConversationNode {
        step_ms: None,
        id: NODE.parse().unwrap(),
        session_id: SESSION.parse().unwrap(),
        branch_id: BRANCH.parse().unwrap(),
        parent: None,
        payload: NodePayload::Message(Message::text(Role::User, "hello")),
        created_at: 1_700_000_000_000,
    };
    let answer = ServerResult::SessionNodes(vec![node.clone()]);
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["type"], "session_nodes");
    assert_eq!(wire["data"][0], serde_json::to_value(&node).unwrap());
    let ServerResult::SessionNodes(read) = serde_json::from_value(wire).unwrap() else {
        panic!("expected session nodes");
    };
    assert_eq!(read, [node]);
}

#[test]
fn agent_capacity_is_an_opt_in_on_the_existing_list_request() {
    // A previous daemon ignores the additional field and keeps its cursor.
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum PreviousAction {
        ListAgents {
            parent_id: SessionId,
            after: Option<AgentId>,
            limit: u32,
        },
    }

    let parent = SESSION.parse::<SessionId>().unwrap();
    let old = json!({"type":"list_agents","data":{
        "parent_id":SESSION,"after":null,"limit":9
    }});
    let plain: ClientAction = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(
        plain,
        ClientAction::ListAgents {
            visible_only: false,
            include_capacity: false,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(plain).unwrap(), old);
    assert_eq!(
        serde_json::to_value(ServerResult::Agents(vec![])).unwrap(),
        json!({"type":"agents","data":[]})
    );

    let request = serde_json::to_value(ClientAction::ListAgents {
        parent_id: parent,
        after: None,
        limit: 9,
        visible_only: true,
        include_capacity: true,
    })
    .unwrap();
    assert_eq!(request["data"]["include_capacity"], true);
    assert_eq!(request["data"]["visible_only"], true);
    let PreviousAction::ListAgents {
        parent_id,
        after,
        limit,
    } = serde_json::from_value(request).unwrap();
    assert_eq!((parent_id, after, limit), (parent, None, 9));

    for parallel_now in [None, Some(0), Some(2)] {
        let room = AdditionalAgents {
            parallel_now,
            including_queued: 7,
        };
        let wire = serde_json::to_value(ServerResult::AgentsWithCapacity {
            agents: vec![],
            additional_agents: room,
        })
        .unwrap();
        assert_eq!(
            wire,
            json!({"type":"agents_with_capacity","data":{
                "agents":[],"additional_agents":{"parallel_now":parallel_now,"including_queued":7}
            }})
        );
        let ServerResult::AgentsWithCapacity {
            agents,
            additional_agents,
        } = serde_json::from_value(wire).unwrap()
        else {
            panic!("expected an agent page")
        };
        assert!(agents.is_empty());
        assert_eq!(additional_agents, room);
    }
}
