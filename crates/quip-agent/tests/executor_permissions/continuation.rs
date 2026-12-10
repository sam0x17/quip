//! A widening that arrives while the model writes a final answer. The answer
//! may say that the model could not do what it now can, so the turn goes on
//! for one more request instead of waiting for the user to say "go ahead".
use super::notes::{
    NoAgents, WIDENED, messages, notes_and_edits, research_chat, roles, run_turn, system_prompt,
};
use super::*;

/// The note of a widening from research settings to full access during a
/// final answer.
const CONTINUE: &str = "[Quip] Agent permissions changed while you were writing your last \
     message. Now allowed: file writes, shell commands. If you stopped because you lacked them, \
     continue now; otherwise reply only with \"OK\".";

/// The text of the hidden note a request ends with.
fn last_note(request: &Value) -> &str {
    let last = messages(request).last().unwrap();
    assert_eq!(last["role"], "user", "{last}");
    last["content"][0]["text"].as_str().unwrap()
}

/// The roles of the messages the turn added to the journal, with `note` for
/// a permissions note.
fn turn_messages(fixture: &Fixture) -> Vec<&'static str> {
    fixture
        .history()
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) => Some(match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
                Role::System => "system",
            }),
            NodePayload::CustomMessage { .. } => Some("note"),
            _ => None,
        })
        .collect()
}

fn queue_steering(fixture: &Fixture, text: &str) {
    let mut store = fixture.journal.store.lock().unwrap();
    store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: fixture.run.session_id,
                branch_id: fixture.run.branch_id,
                lease: fixture.run.lease(),
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::Steering,
                    text: text.into(),
                    expanded: None,
                    attachments: Vec::new(),
                },
            }),
            1_000,
        )
        .unwrap();
}

/// A final answer written while research settings widen to full access is
/// followed, in the same turn, by a request with the new tools and a note
/// asking the model to continue. Saving the same settings again while it
/// continues starts nothing more.
#[tokio::test]
async fn a_widening_during_a_final_answer_continues_the_turn_once() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = research_chat(&model);
    let second = run_turn(&fixture, async {
        let (stream, first) = model.next().await;
        assert!(!tool_names(&first).contains("bash"));
        ceiling.set(AgentPermissions::FULL);
        say(stream, "I can only read files, so I cannot write it.").await;
        let (stream, second) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        say(stream, "Written.").await;
        second
    })
    .await;

    assert!(tool_names(&second).is_superset(&names(&["write", "edit", "bash"])));
    assert!(!system_prompt(&second).contains("Agent permissions"));
    assert_eq!(roles(&second), ["user", "assistant", "user"]);
    assert_eq!(
        messages(&second)[2]["content"],
        "I can only read files, so I cannot write it."
    );
    assert_eq!(last_note(&second), CONTINUE);
    assert_eq!(
        turn_messages(&fixture),
        ["user", "assistant", "note", "assistant"]
    );
    let (notes, edits) = notes_and_edits(&fixture);
    assert!(edits.is_empty());
    assert!(matches!(
        notes[0].payload,
        NodePayload::CustomMessage { display: false, .. }
    ));
}

/// The set a final answer was continued for continues none of the answers
/// after it, even when the permissions narrow and widen to it again while
/// the continuation is prepared and written. A change while it is prepared
/// rewrites its note.
#[tokio::test]
async fn a_final_answer_is_continued_once_for_each_set_of_permissions() {
    const NO_SHELL_OR_SUB_AGENTS: AgentPermissions = AgentPermissions {
        spawn: false,
        ..NO_SHELL
    };
    let mut model = ScriptedModel::start(true).await;
    let (mut fixture, ceiling) = research_chat(&model);
    fixture.executor.coordinated = Some(Arc::new(NoAgents));
    let continued = run_turn(&fixture, async {
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, _) = model.next().await;
        ceiling.set(NO_SHELL);
        say(stream, "I can only read files.").await;
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        assert_eq!(
            last_note(&counted),
            "[Quip] Agent permissions changed while you were writing your last message. Now \
             allowed: file writes. If you stopped because you lacked them, continue now; \
             otherwise reply only with \"OK\"."
        );
        ceiling.set(NO_SHELL_OR_SUB_AGENTS);
        count(stream).await;
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, continued) = model.next().await;
        assert!(!is_count(&continued));
        // Back to the set the answer was continued for.
        ceiling.set(NO_SHELL);
        say(stream, "Written.").await;
        continued
    })
    .await;

    assert!(tool_names(&continued).contains("write"));
    assert!(!tool_names(&continued).contains("agent_spawn"));
    assert_eq!(roles(&continued), ["user", "assistant", "user"]);
    assert_eq!(
        last_note(&continued),
        "[Quip] Agent permissions changed while you were writing your last message. Now \
         allowed: file writes. No longer allowed: sub-agents. If you stopped because you lacked \
         them, continue now; otherwise reply only with \"OK\"."
    );
    let (notes, edits) = notes_and_edits(&fixture);
    assert_eq!((notes.len(), edits.len()), (2, 1), "one note rewritten");
    assert_eq!(
        turn_messages(&fixture),
        ["user", "assistant", "note", "note", "assistant"]
    );
}

/// A continuation whose widening is undone before its request is sent has
/// nothing to ask: its note is taken back and the turn ends with the final
/// answer, as it would have without the widening.
#[tokio::test]
async fn a_continuation_whose_widening_is_undone_before_it_is_sent_ends_the_turn() {
    let mut model = ScriptedModel::start(true).await;
    let (fixture, ceiling) = research_chat(&model);
    run_turn(&fixture, async {
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, _) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        say(stream, "I can only read files.").await;
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        assert_eq!(last_note(&counted), CONTINUE);
        ceiling.set(AgentPermissions::RESEARCH);
        count(stream).await;
    })
    .await;

    let (notes, edits) = notes_and_edits(&fixture);
    let [note] = notes.as_slice() else {
        panic!("expected the withdrawn note: {notes:?}");
    };
    let [edit] = edits.as_slice() else {
        panic!("expected one edit: {edits:?}");
    };
    assert_eq!(
        edit.payload,
        NodePayload::ContextEdit {
            target: note.id,
            replacement: None
        }
    );
}

/// A message the user queued while the final answer was written is answered
/// first, followed by a plain note of the change.
#[tokio::test]
async fn a_queued_message_goes_before_a_widening_during_a_final_answer() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = research_chat(&model);
    let second = run_turn(&fixture, async {
        let (stream, _) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        queue_steering(&fixture, "Use the shell if you can.");
        say(stream, "I can only read files.").await;
        let (stream, second) = model.next().await;
        say(stream, "Done.").await;
        second
    })
    .await;

    assert!(tool_names(&second).contains("bash"));
    assert_eq!(roles(&second), ["user", "assistant", "user", "user"]);
    let messages = messages(&second);
    assert_eq!(
        messages[3]["content"][0]["text"],
        "Use the shell if you can."
    );
    assert_eq!(last_note(&second), WIDENED);
}

/// Under full access with no change, and after a narrowing, a final answer
/// ends the turn.
#[tokio::test]
async fn a_final_answer_without_a_widening_ends_the_turn() {
    for during in [AgentPermissions::FULL, NO_SHELL] {
        let mut model = ScriptedModel::start(false).await;
        let mut fixture = Fixture::with_system(model.endpoint.clone(), false);
        fixture.executor.permissions = Some(AgentPermissions::FULL);
        let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
        run_turn(&fixture, async {
            let (stream, _) = model.next().await;
            ceiling.set(during);
            say(stream, "Done.").await;
        })
        .await;
        assert_eq!(turn_messages(&fixture), ["user", "assistant"], "{during:?}");
    }
}

/// A goal attempt's completion report written during a widening settles as
/// the model wrote it: the attempt ends there.
#[tokio::test]
async fn a_goal_report_written_during_a_widening_ends_the_attempt() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = research_chat(&model);
    let report = "Nothing was left to write.\n```quip-goal\n{\"revision\": 1}\n```";
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture.executor.execute_with_goal_prompt(
                fixture.run.lease(),
                Cancellation::new(),
                Some("Write the notes.")
            ),
            async {
                let (stream, _) = model.next().await;
                ceiling.set(AgentPermissions::FULL);
                say(stream, report).await;
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert_eq!(turn_messages(&fixture), ["user", "assistant"]);
}
