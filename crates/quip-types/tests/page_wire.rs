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
fn active_agent_window_is_optional_for_older_peers() {
    let legacy = json!({"agent_id": SESSION, "name": "Ada", "model": "fixture",
                        "run_id": null, "started_at_ms": 42, "phase": null, "state": "running"});
    let mut agent: ActiveAgent = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(agent.context_tokens, None);
    assert_eq!(json!(agent), legacy);
    agent.context_tokens = Some(262_144);
    assert_eq!(json!(agent)["context_tokens"], 262_144);
    assert_eq!(
        serde_json::from_value::<ActiveAgent>(json!(agent)).unwrap(),
        agent
    );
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

#[test]
fn compact_history_is_an_opt_in_on_the_existing_branch_request() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum PreviousAction {
        ReadBranch {
            branch_id: BranchId,
            before: Option<NodeId>,
            limit: u32,
        },
    }

    let old = json!({"type":"read_branch","data":{
        "branch_id":BRANCH,"before":NODE,"limit":100
    }});
    let plain: ClientAction = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(
        plain,
        ClientAction::ReadBranch { compact: false, .. }
    ));
    assert_eq!(serde_json::to_value(plain).unwrap(), old);

    let request = serde_json::to_value(ClientAction::ReadBranch {
        branch_id: BRANCH.parse().unwrap(),
        before: Some(NODE.parse().unwrap()),
        limit: 100,
        compact: true,
    })
    .unwrap();
    assert_eq!(request["data"]["compact"], true);
    let PreviousAction::ReadBranch {
        branch_id,
        before,
        limit,
    } = serde_json::from_value(request).unwrap();
    assert_eq!(branch_id.to_string(), BRANCH);
    assert_eq!(before.unwrap().to_string(), NODE);
    assert_eq!(limit, 100);
}

fn history_pair() -> [ConversationNode; 2] {
    let older = ConversationNode {
        id: NODE.parse().unwrap(),
        parent: Some(NodeId::new()),
        session_id: SESSION.parse().unwrap(),
        branch_id: BRANCH.parse().unwrap(),
        payload: NodePayload::Message(Message::text(Role::User, "one\n\ttwo")),
        created_at: 1_700_000_000_000,
        step_ms: None,
    };
    let newer = ConversationNode {
        id: NodeId::new(),
        parent: Some(older.id),
        payload: NodePayload::ContextEdit {
            target: older.id,
            replacement: None,
        },
        created_at: older.created_at + 1,
        step_ms: Some(0),
        ..older.clone()
    };
    [newer, older]
}

#[test]
fn compact_history_round_trips_the_page_boundary_content_and_timing() {
    for parent in [None, Some(NodeId::new())] {
        let mut nodes = history_pair();
        nodes[1].parent = parent;
        let plain = serde_json::to_vec(&ServerResult::Nodes(nodes.to_vec())).unwrap();
        let wire = serde_json::to_vec(&BranchPage::reply(nodes.to_vec())).unwrap();
        assert!(wire.len() < plain.len());
        let ServerResult::BranchPage(page) = serde_json::from_slice(&wire).unwrap() else {
            panic!("expected shared branch identifiers");
        };
        nodes.reverse();
        assert_eq!(page.into_chronological().unwrap(), nodes);
    }
}

#[test]
fn compact_history_falls_back_when_nodes_cannot_share_a_header() {
    let [newer, older] = history_pair();
    let ordinary = |nodes: Vec<ConversationNode>| {
        let reply = BranchPage::reply(nodes.clone());
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            json!({"type":"nodes","data":nodes})
        );
    };
    ordinary(vec![]);
    ordinary(vec![older.clone()]);
    let mut fork = older.clone();
    fork.branch_id = BranchId::new();
    ordinary(vec![newer.clone(), fork]);
    let mut foreign = older.clone();
    foreign.session_id = SessionId::new();
    ordinary(vec![newer.clone(), foreign]);
    let mut gap = older;
    gap.id = NodeId::new();
    ordinary(vec![newer, gap]);
}

#[test]
fn compact_history_keeps_the_same_json_depth_for_imported_entries() {
    let mut nodes = history_pair();
    let request_id = CommandId::new();
    let readable = |result| {
        let wire = serde_json::to_vec(&ServerResponse {
            version: PROTOCOL_VERSION,
            request_id,
            result: Ok(result),
        })
        .unwrap();
        serde_json::from_slice::<ServerResponse>(&wire).is_ok()
    };
    let mut nested = json!(null);
    let mut covered = false;
    for depth in 1..=128 {
        nested = serde_json::Value::Array(vec![nested]);
        if depth < 110 {
            continue;
        }
        nodes[0].payload = NodePayload::ImportedOpaque {
            source_format: "test".into(),
            original: nested.clone(),
        };
        if readable(ServerResult::Nodes(nodes.to_vec())) {
            covered = true;
            assert!(readable(BranchPage::reply(nodes.to_vec())), "depth {depth}");
        }
    }
    assert!(covered);
}

#[test]
fn compact_history_rejects_missing_or_repeated_origins() {
    let mut data = serde_json::to_value(BranchPage::reply(history_pair().to_vec())).unwrap();
    let origin = data["data"][1]["origin"].take();
    assert_eq!(origin["session_id"], SESSION);
    assert_eq!(origin["branch_id"], BRANCH);
    let invalid = |data| {
        let ServerResult::BranchPage(page) = serde_json::from_value(data).unwrap() else {
            panic!("expected a compact page");
        };
        assert!(page.into_chronological().is_none());
    };
    invalid(data.clone());
    data["data"][1]["origin"] = origin.clone();
    data["data"][0]["origin"] = origin;
    invalid(data);
}
