//! The name map (design 3.10): the worker names the agents a window refers
//! to before the update that paints it, asks the daemon only about agents
//! no spawn in the window names, remembers the answers for the chat, and
//! stays quiet when the daemon cannot answer.

use super::summaries::{
    Reply, Step, active_run, answer, attached_worker, drain, finished, get_branch, get_session,
    mailbox, queued_inputs, read_branch, read_newer, refused, serve, step, summaries,
};
use super::*;
use crate::transcript::AgentNames;
use serde_json::json;

/// A child chat, its root parent, and a child of its own.
struct Family {
    main: Session,
    chat: Session,
    branch: Branch,
    grandchild: SessionId,
    helper: SessionId,
    stranger: SessionId,
}

fn family() -> Family {
    let (main, _) = session();
    let (chat, branch) = session();
    let chat = Session {
        parent_id: Some(main.id),
        root_id: main.id,
        name: "Reviewer".into(),
        ..chat
    };
    Family {
        main,
        chat,
        branch,
        grandchild: SessionId::new(),
        helper: SessionId::new(),
        stranger: SessionId::new(),
    }
}

fn node(branch: &Branch, payload: NodePayload) -> ConversationNode {
    ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent: None,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        payload,
    }
}

fn mail(from: SessionId) -> NodePayload {
    let id = MailId::new();
    NodePayload::AgentMail {
        items: vec![AgentInboxItem::new(
            MailItem {
                sequence: 1,
                mail: AgentMail {
                    id,
                    from,
                    to: SessionId::new(),
                    reply_to: None,
                    kind: MailKind::Update,
                    body: "Hello.".into(),
                    attachments: Vec::new(),
                },
            },
            Some(AgentMailContext::new(id, id, AgentMailOrigin::Agent)),
        )],
        framing: None,
        envelope: None,
    }
}

/// A window that reports to the parent, hears from it and from a child
/// spawned before the window, writes to an agent that is neither, and
/// spawns a child it names itself.
fn window(family: &Family) -> Vec<ConversationNode> {
    let calls = vec![
        ContentBlock::ToolCall {
            call_id: "report".into(),
            name: "agent_send".into(),
            arguments: json!({ "recipient": family.main.id, "kind": "result", "body": "Done." }),
            item: None,
        },
        ContentBlock::ToolCall {
            call_id: "spawn".into(),
            name: "agent_spawn".into(),
            arguments: json!({ "name": "Helper", "objective": "Help." }),
            item: None,
        },
        ContentBlock::ToolCall {
            call_id: "stray".into(),
            name: "agent_send".into(),
            arguments: json!({ "recipient": family.stranger, "kind": "update", "body": "Hi." }),
            item: None,
        },
    ];
    let result = |call_id: &str, text: String| {
        node(
            &family.branch,
            NodePayload::Message(Message {
                tool_call_id: Some(call_id.into()),
                ..Message::text(Role::Tool, text)
            }),
        )
    };
    let delivered = || {
        let id = MailId::new();
        json!([{ "id": id, "correlation_id": id, "origin": "agent" }, 1]).to_string()
    };
    vec![
        node(
            &family.branch,
            NodePayload::Message(Message::text(Role::User, "Go.")),
        ),
        node(
            &family.branch,
            NodePayload::Message(Message {
                content: calls,
                ..Message::text(Role::Assistant, "")
            }),
        ),
        result("report", delivered()),
        result(
            "spawn",
            json!({ "command_id": CommandId::new(), "first_event": 1, "last_event": 2,
                "result": { "kind": "agent", "data": { "id": family.helper } } })
            .to_string(),
        ),
        result("stray", delivered()),
        node(&family.branch, mail(family.main.id)),
        node(&family.branch, mail(family.grandchild)),
    ]
}

fn record(id: SessionId, parent: SessionId) -> AgentRecord {
    AgentRecord {
        context: None,
        model_approval_required: false,
        id,
        parent_id: parent,
        root_id: parent,
        branch_id: BranchId::new(),
        parent_goal: None,
        depth: 2,
        objective: "Grep.".into(),
        model: "model".into(),
        permissions: AgentPermissions::FULL,
        workspace: AgentWorkspace::Research,
        state: AgentState::Running,
        reason: None,
        result: None,
        revision: 1,
        created_at: 1,
        updated_at: 1,
        assignment_event: 0,
        pause_cause: None,
    }
}

/// Expect a lookup of `id`, answered by `reply`.
fn get_named(id: SessionId, reply: Reply) -> Step {
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSession { session_id } if *session_id == id),
            "{action:?}"
        );
        reply
    })
}

/// Expect the first page of `parent`'s children, answered by `reply`.
fn list_children(parent: SessionId, reply: Reply) -> Step {
    list_children_after(parent, None, reply)
}

fn list_children_after(parent: SessionId, cursor: Option<SessionId>, reply: Reply) -> Step {
    step(move |action| {
        assert!(
            matches!(
                action,
                ClientAction::ListAgents { parent_id, after, limit: 256, visible_only: false, include_capacity: false }
                    if *parent_id == parent && *after == cursor
            ),
            "{action:?}"
        );
        reply
    })
}

fn history_names(updates: &[Update]) -> AgentNames {
    assert!(
        !updates
            .iter()
            .any(|update| matches!(update, Update::Error { .. })),
        "name failures are not errors"
    );
    let mut histories = updates.iter().filter_map(|update| match update {
        Update::History { names, .. } => Some(names.clone()),
        _ => None,
    });
    let names = histories.next().expect("a history update");
    assert!(histories.next().is_none(), "one history update");
    names
}

#[tokio::test]
async fn a_window_carries_the_names_of_the_agents_it_refers_to() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let family = family();
        let nodes = window(&family);
        let mut longer = nodes.clone();
        // A reply after the window, which the next read brings.
        longer.push(ConversationNode {
            step_ms: None,
            parent: nodes.last().map(|node| node.id),
            ..node(&family.branch, mail(family.grandchild))
        });
        let grandchild = Session {
            id: family.grandchild,
            parent_id: Some(family.chat.id),
            name: "Grepper".into(),
            ..family.chat.clone()
        };
        let steps = vec![
            get_session(&family.chat),
            get_branch(&family.branch, 2),
            read_branch(&nodes),
            summaries(&["stray", "spawn", "report"], answer(Vec::new(), &[])),
            // The parent is the root chat: `main`.
            get_named(
                family.main.id,
                Ok(ServerResult::Session(family.main.clone())),
            ),
            list_children(
                family.chat.id,
                Ok(ServerResult::Agents(vec![
                    record(family.grandchild, family.chat.id),
                    record(family.helper, family.chat.id),
                ])),
            ),
            list_children_after(
                family.chat.id,
                Some(family.helper),
                Ok(ServerResult::Agents(vec![])),
            ),
            get_named(family.grandchild, Ok(ServerResult::Session(grandchild))),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // The next window asks about no agent again.
            get_session(&family.chat),
            get_branch(&family.branch, 3),
            read_newer(&longer),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &family.chat, &family.branch);
        worker.refresh().await.unwrap();
        let expected: AgentNames = [
            (family.main.id, "main".to_owned()),
            (family.grandchild, "Grepper".to_owned()),
            (family.helper, "Helper".to_owned()),
        ]
        .into_iter()
        .collect();
        assert_eq!(history_names(&drain(&mut rx)), expected);
        worker.refresh().await.unwrap();
        assert_eq!(history_names(&drain(&mut rx)), expected);
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_automatic_name_is_looked_up_once_for_the_launch_and_wait() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let family = family();
        let child = Session {
            id: family.helper,
            parent_id: Some(family.chat.id),
            name: "Boltzmann".into(),
            ..family.chat.clone()
        };
        let call = |name: &str, arguments| {
            node(
                &family.branch,
                NodePayload::Message(Message {
                    content: vec![ContentBlock::ToolCall {
                        call_id: name.into(),
                        name: name.into(),
                        arguments,
                        item: None,
                    }],
                    ..Message::text(Role::Assistant, "")
                }),
            )
        };
        let nodes = [
            call("agent_spawn", json!({"objective":"Check the tests."})),
            node(
                &family.branch,
                NodePayload::Message(Message {
                    tool_call_id: Some("agent_spawn".into()),
                    ..Message::text(
                        Role::Tool,
                        json!({
                            "command_id": CommandId::new(),
                            "result": {"kind":"agent","data":record(child.id, family.chat.id)}
                        })
                        .to_string(),
                    )
                }),
            ),
            call("agent_wait", json!({"kind":"child","agent_id":child.id})),
        ];
        let steps = vec![
            list_children(
                family.chat.id,
                Ok(ServerResult::Agents(vec![record(child.id, family.chat.id)])),
            ),
            get_named(child.id, Ok(ServerResult::Session(child))),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, _rx) = attached_worker(paths, &family.chat, &family.branch);
        let expected = AgentNames::from([(family.helper, "Boltzmann".into())]);
        // Launch alone, full history on resume, and a window with only the wait.
        for window in [&nodes[..2], &nodes[..], &nodes[2..]] {
            assert_eq!(worker.names_for(&family.chat, window).await, expected);
        }
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_latest_child_wait_gets_a_lookup_even_after_64_other_children() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let older: Vec<_> = (0..256).map(|_| SessionId::new()).collect();
        let family = family();
        let parent = family.chat.id;
        let wait = |id: SessionId| {
            node(
                &family.branch,
                NodePayload::Message(Message {
                    content: vec![ContentBlock::ToolCall {
                        call_id: "wait".into(),
                        name: "agent_wait".into(),
                        arguments: json!({"kind": "child", "agent_id": id}),
                        item: None,
                    }],
                    ..Message::text(Role::Assistant, "")
                }),
            )
        };
        let mut nodes: Vec<_> = older
            .iter()
            .map(|&id| node(&family.branch, mail(id)))
            .collect();
        nodes.push(wait(family.helper));
        let children = older.iter().map(|&id| record(id, parent)).collect();
        let mut steps = vec![
            list_children(parent, Ok(ServerResult::Agents(children))),
            list_children_after(
                parent,
                Some(older[255]),
                Ok(ServerResult::Agents(vec![record(
                    family.grandchild,
                    parent,
                )])),
            ),
            // A byte-limited page can end before the latest child.
            list_children_after(
                parent,
                Some(family.grandchild),
                Ok(ServerResult::Agents(vec![record(family.helper, parent)])),
            ),
        ];
        // Only the last lookup changes. The other children keep daemon order.
        for id in older[192..255].iter().copied().chain([family.helper]) {
            let child = Session {
                id,
                parent_id: Some(parent),
                name: "Helper".into(),
                ..family.chat.clone()
            };
            steps.push(get_named(id, Ok(ServerResult::Session(child))));
        }
        // Loading older history needs more names. The lookup may fail.
        steps.push(list_children(parent, refused(ErrorCode::Busy)));
        // A later wait for another chat's child must never read its session.
        let stranger = record(family.stranger, family.main.id);
        steps.push(list_children(
            parent,
            Ok(ServerResult::Agents(vec![stranger])),
        ));
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, _rx) = attached_worker(paths, &family.chat, &family.branch);
        // Open on the last 64 senders and the wait, then page back.
        let names = worker.names_for(&family.chat, &nodes[192..]).await;
        assert_eq!(names.len(), 64);
        assert_eq!(
            names.get(&family.helper).map(String::as_str),
            Some("Helper")
        );
        assert_eq!(worker.agent_names.known(older[255]), None);
        assert_eq!(worker.names_for(&family.chat, &nodes).await, names);
        let names = worker
            .names_for(&family.chat, &[wait(family.stranger)])
            .await;
        assert!(names.is_empty());
        assert_eq!(worker.agent_names.known(family.stranger), Some(None));
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn names_the_daemon_cannot_give_are_quiet_and_asked_for_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let family = family();
        let nodes = window(&family);
        let mut longer = nodes.clone();
        // A reply after the window, which the next read brings.
        longer.push(ConversationNode {
            step_ms: None,
            parent: nodes.last().map(|node| node.id),
            ..node(&family.branch, mail(family.grandchild))
        });
        let middle = Session {
            parent_id: Some(SessionId::new()),
            name: "Planner".into(),
            ..family.main.clone()
        };
        let steps = vec![
            get_session(&family.chat),
            get_branch(&family.branch, 2),
            read_branch(&nodes),
            summaries(&["stray", "spawn", "report"], answer(Vec::new(), &[])),
            get_named(family.main.id, refused(ErrorCode::Busy)),
            list_children(family.chat.id, refused(ErrorCode::Busy)),
            active_run(None),
            queued_inputs(),
            mailbox(),
            // The next window asks again. A parent that is itself a child
            // goes by its name, and an agent that is no child goes unnamed.
            get_session(&family.chat),
            get_branch(&family.branch, 3),
            read_newer(&longer),
            get_named(family.main.id, Ok(ServerResult::Session(middle))),
            list_children(
                family.chat.id,
                Ok(ServerResult::Agents(vec![record(
                    family.grandchild,
                    family.chat.id,
                )])),
            ),
            list_children_after(
                family.chat.id,
                Some(family.grandchild),
                Ok(ServerResult::Agents(vec![])),
            ),
            get_named(family.grandchild, refused(ErrorCode::NotFound)),
            active_run(None),
            mailbox(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            serve(&mut stream, steps).await;
            finished(stream).await;
        });

        let (mut worker, mut rx) = attached_worker(paths, &family.chat, &family.branch);
        worker.refresh().await.unwrap();
        let spawned: AgentNames = [(family.helper, "Helper".to_owned())].into_iter().collect();
        assert_eq!(history_names(&drain(&mut rx)), spawned);
        worker.refresh().await.unwrap();
        let mut expected = spawned;
        expected.insert(family.main.id, "Planner".into());
        assert_eq!(history_names(&drain(&mut rx)), expected);
        assert_eq!(worker.agent_names.known(family.stranger), Some(None));
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}
