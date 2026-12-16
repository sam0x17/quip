//! What a message does in each state of the chat's run, and turns against
//! a fake daemon: `abort` racing the prompts being prepared and sent, a
//! start held while the turn it replaces stops, queued images, the queue
//! taken back, `resume_run` and SIGINT.

use super::*;
use crate::rpc::{
    RpcExit, RpcSignal,
    input::Input,
    test_daemon::{FakeDaemon, fixture, session},
    tests::{LIMIT, answers, send, shared, spawn_serve},
};
use quip_types::{ErrorCode, GoalStatusKind, SessionId, ToolInvocation};
use std::{collections::HashMap, sync::atomic::Ordering};
use tokio::{
    io::{AsyncBufReadExt, BufReader, DuplexStream, Lines},
    sync::mpsc,
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture image";

fn run(branch_id: BranchId, state: RunState, pause_requested: bool) -> Run {
    Run {
        id: RunId::new(),
        session_id: SessionId::new(),
        branch_id,
        epoch: 3,
        state,
        reason: None,
        pause_requested,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    }
}

#[test]
fn each_run_state_decides_what_a_message_does() {
    use QueuedInputKind::{FollowUp, Steering};
    let root = session(SessionId::new(), 0);
    let mut child = root.clone();
    child.parent_id = Some(SessionId::new());
    let branch = Branch {
        id: root.active_branch,
        session_id: root.id,
        head: None,
        context_revision: 4,
    };
    let other = BranchId::new();
    let decide = |ask, session: &Session, run: Option<&Run>, goal: Option<GoalStatusKind>| {
        let chat = Chat {
            session: session.clone(),
            branch: branch.clone(),
            run: run.cloned(),
            goal: goal.map(|status| GoalCard {
                id: None,
                objective: "ship it".into(),
                status,
                blocked_on: None,
            }),
        };
        plan(ask, &chat).map_err(|error| (error.code, error.message))
    };
    let refused = |code, message: &str| Err((code, message.to_owned()));

    // Idle: a prompt starts a turn, whatever it says about queueing.
    for ask in [Ask::Prompt(None), Ask::Prompt(Some(Steering))] {
        assert_eq!(decide(ask, &root, None, None), Ok(Plan::Start(None)));
    }
    let done = run(branch.id, RunState::Completed, false);
    assert_eq!(
        decide(Ask::Prompt(None), &root, Some(&done), None),
        Ok(Plan::Start(None))
    );
    assert_eq!(
        decide(Ask::Queue(Steering), &root, None, None),
        refused(RpcErrorCode::NotRunning, NOT_RUNNING)
    );

    // Working: queue for the turn, on the turn's branch.
    for state in [RunState::Running, RunState::Waiting] {
        let working = run(other, state, false);
        assert_eq!(
            decide(Ask::Prompt(None), &root, Some(&working), None),
            refused(RpcErrorCode::Conflict, STREAMING)
        );
        let queued = Ok(Plan::Queue {
            lease: working.lease(),
            branch_id: other,
            kind: FollowUp,
        });
        assert_eq!(
            decide(Ask::Prompt(Some(FollowUp)), &root, Some(&working), None),
            queued
        );
        assert_eq!(
            decide(Ask::Queue(FollowUp), &child, Some(&working), None),
            queued
        );
        // Still pausing, as asked.
        let pausing = run(branch.id, state, true);
        for ask in [Ask::Prompt(None), Ask::Prompt(Some(Steering))] {
            assert_eq!(
                decide(ask, &root, Some(&pausing), None),
                refused(RpcErrorCode::Conflict, PAUSING)
            );
        }
        assert_eq!(
            decide(Ask::Queue(Steering), &root, Some(&pausing), None),
            refused(RpcErrorCode::Conflict, PAUSING)
        );
    }

    // Stopped: a root chat's turn on the active branch with no unfinished
    // goal is started over; any other goes on with resume_run.
    for state in [RunState::Paused, RunState::Interrupted] {
        let stopped = run(branch.id, state, state == RunState::Paused);
        let over = Ok(Plan::Start(Some(stopped.lease())));
        assert_eq!(decide(Ask::Prompt(None), &root, Some(&stopped), None), over);
        assert_eq!(
            decide(
                Ask::Prompt(Some(Steering)),
                &root,
                Some(&stopped),
                Some(GoalStatusKind::Complete)
            ),
            over
        );
        let unfinished = refused(RpcErrorCode::Conflict, UNFINISHED);
        for goal in [GoalStatusKind::Paused, GoalStatusKind::Running] {
            assert_eq!(
                decide(Ask::Prompt(None), &root, Some(&stopped), Some(goal)),
                unfinished
            );
        }
        assert_eq!(
            decide(Ask::Prompt(None), &child, Some(&stopped), None),
            unfinished
        );
        let elsewhere = run(other, state, true);
        assert_eq!(
            decide(Ask::Prompt(None), &root, Some(&elsewhere), None),
            unfinished
        );
        assert_eq!(
            decide(Ask::Queue(Steering), &root, Some(&stopped), None),
            refused(RpcErrorCode::NotRunning, NOT_RUNNING)
        );
    }
    // A blocked turn goes on with resume_run, which the answer says with
    // the reason it is blocked.
    let mut blocked = run(branch.id, RunState::Blocked, false);
    assert_eq!(
        decide(Ask::Prompt(None), &root, Some(&blocked), None),
        refused(
            RpcErrorCode::Conflict,
            "The unfinished turn is blocked; send resume_run to continue it."
        )
    );
    blocked.reason = Some("model request failed".into());
    assert_eq!(
        decide(Ask::Prompt(None), &root, Some(&blocked), None),
        refused(
            RpcErrorCode::Conflict,
            "The unfinished turn is blocked: model request failed; send resume_run to continue it."
        )
    );
    assert_eq!(
        decide(Ask::Queue(FollowUp), &root, Some(&blocked), None),
        refused(RpcErrorCode::NotRunning, NOT_RUNNING)
    );
}

#[test]
fn a_turn_waiting_for_a_recorded_effect_says_how_to_record_it() {
    let run = RunId::new();
    let (bash, edit) = (ToolInvocationId::new(), ToolInvocationId::new());
    let one = [(bash, "bash".to_owned())];
    let answer = unsettled(run, &one, false);
    assert_eq!(answer.code, RpcErrorCode::Conflict);
    assert_eq!(
        answer.message,
        format!(
            "The turn is blocked on a tool call whose effect is unknown (bash {bash}). Check what it did, record it with `quip run reconcile-effect {run} {bash} succeeded|failed`, then send resume_run."
        )
    );
    let two = [(bash, "bash".to_owned()), (edit, "edit".to_owned())];
    assert_eq!(
        unsettled(run, &two, false).message,
        format!(
            "The turn is blocked on 2 tool calls whose effects are unknown (bash {bash}, edit {edit}). Check what each did, record each with `quip run reconcile-effect {run} <tool-id> succeeded|failed`, then send resume_run."
        )
    );
    // Nothing outside an ephemeral chat can record its effects.
    assert_eq!(
        unsettled(run, &one, true).message,
        format!(
            "The turn is blocked on a tool call whose effect is unknown (bash {bash}). An ephemeral chat's tool calls cannot be recorded from outside the chat; check what it did, then send new_session to go on in a new chat."
        )
    );

    // A refused replacement keeps the daemon's reason.
    let refusal = RpcError::new(
        RpcErrorCode::Conflict,
        "conflict: a goal's turn cannot be replaced",
    );
    assert_eq!(
        not_replaced(&refusal).message,
        "An unfinished turn cannot be replaced: a goal's turn cannot be replaced; send resume_run to continue it."
    );
}

#[test]
fn images_are_decoded_numbered_and_checked() {
    let image = |data: &str| Image { data: data.into() };
    let png = STANDARD.encode(PNG);
    let prompt = user_prompt("look".into(), vec![image(&png), image(&png)]).unwrap();
    let labels: Vec<_> = prompt
        .attachments
        .iter()
        .map(|file| file.item.label.as_str())
        .collect();
    assert_eq!(labels, ["[image 1]", "[image 2]"]);
    assert_eq!(prompt.attachments[0].item.source.media_type, "image/png");
    let error = user_prompt("look".into(), vec![image(&png), image("%%")]).unwrap_err();
    assert_eq!(error.code, RpcErrorCode::InvalidRequest);
    assert!(
        error.message.starts_with("Image 2 is not valid base64"),
        "{error}"
    );
    let error = user_prompt("look".into(), vec![image(&STANDARD.encode("text"))]).unwrap_err();
    assert_eq!(
        error.message,
        "Image 1: expected a PNG, JPEG, GIF or WebP image"
    );
    let many = (0..17).map(|_| image(&png)).collect();
    let error = user_prompt("look".into(), many).unwrap_err();
    assert_eq!(
        error.message,
        "attachments exceed the limit of 16 files or 32 MiB per prompt"
    );
}

/// The command loop against a fake daemon, with its stdin and stdout and
/// the sender of its signals.
struct Loop {
    daemon: FakeDaemon,
    stdin: DuplexStream,
    lines: Lines<BufReader<DuplexStream>>,
    signals: mpsc::Sender<RpcSignal>,
    serving: tokio::task::JoinHandle<(RpcExit, bool)>,
    _fixture: crate::rpc::test_daemon::Fixture,
}

impl Loop {
    async fn start() -> Self {
        let fixture = fixture();
        let (rpc_stdout, stdout) = tokio::io::duplex(64 * 1024);
        let shared = shared(&fixture, rpc_stdout).await;
        let (stdin, rpc_stdin) = tokio::io::duplex(1024 * 1024);
        let (signals, receiver) = mpsc::channel(4);
        let serving = spawn_serve(shared, Input::new(BufReader::new(rpc_stdin)), receiver);
        let mut lines = BufReader::new(stdout).lines();
        lines.next_line().await.unwrap();
        Self {
            daemon: fixture.daemon.clone(),
            stdin,
            lines,
            signals,
            serving,
            _fixture: fixture,
        }
    }

    async fn send(&mut self, records: &[Value]) {
        send(&mut self.stdin, records).await;
    }

    /// The next `count` responses, by `id`.
    async fn answers(&mut self, count: usize) -> HashMap<String, Value> {
        answers(&mut self.lines, count).await.into_iter().collect()
    }

    /// The next `count` responses, by `id`, and the other records written
    /// before the last of them.
    async fn answers_among_records(
        &mut self,
        count: usize,
    ) -> (HashMap<String, Value>, Vec<Value>) {
        let mut answers = HashMap::new();
        let mut records = Vec::new();
        while answers.len() < count {
            let line = tokio::time::timeout(LIMIT, self.lines.next_line())
                .await
                .expect("a record arrives")
                .unwrap()
                .unwrap();
            let record: Value = serde_json::from_str(&line).unwrap();
            match record["id"].as_str() {
                Some(id) if record["type"] == "response" => {
                    answers.insert(id.to_owned(), record);
                }
                _ => records.push(record),
            }
        }
        (answers, records)
    }

    /// Waits until the daemon has received `count` turn commands.
    async fn turn_actions(&self, count: usize) -> Vec<&'static str> {
        tokio::time::timeout(LIMIT, async {
            loop {
                let actions = self.daemon.turn_actions.lock().unwrap().clone();
                if actions.len() >= count {
                    break actions;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the daemon receives the turn commands")
    }

    /// Whether a response arrives within a moment.
    async fn quiet(&mut self) -> bool {
        tokio::time::timeout(Duration::from_millis(150), self.lines.next_line())
            .await
            .is_err()
    }
}

#[tokio::test]
async fn abort_cancels_a_prompt_waiting_behind_a_change_and_sends_no_turn() {
    let mut rpc = Loop::start().await;
    // The rename's command is held, so the prompt waits behind it.
    rpc.send(&[
        json!({"id": "rename", "type": "set_session_name", "name": "first"}),
        json!({"id": "prompt", "type": "prompt", "message": "hello"}),
    ])
    .await;
    holding(&rpc).await;
    rpc.send(&[json!({"id": "abort", "type": "abort"})]).await;
    let answered = rpc.answers(2).await;
    assert_eq!(
        answered["prompt"]["code"], "cancelled",
        "{}",
        answered["prompt"]
    );
    assert_eq!(
        answered["abort"]["data"],
        json!({}),
        "{}",
        answered["abort"]
    );
    rpc.daemon.release.notify_one();
    let renamed = rpc.answers(1).await;
    assert_eq!(renamed["rename"]["success"], true);
    assert!(rpc.daemon.turn_actions.lock().unwrap().is_empty());
    rpc.serving.abort();
}

/// Waits until the daemon holds a durable command, such as a rename.
async fn holding(rpc: &Loop) {
    tokio::time::timeout(LIMIT, async {
        while rpc.daemon.commands.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the daemon receives the command");
}

#[tokio::test]
async fn abort_cancels_a_resume_waiting_behind_a_change_and_nothing_resumes() {
    let mut rpc = Loop::start().await;
    rpc.daemon.set_run(RunState::Paused, true);
    rpc.send(&[
        json!({"id": "rename", "type": "set_session_name", "name": "first"}),
        json!({"id": "resume", "type": "resume_run"}),
    ])
    .await;
    holding(&rpc).await;
    rpc.send(&[json!({"id": "abort", "type": "abort"})]).await;
    let answered = rpc.answers(2).await;
    assert_eq!(
        answered["resume"]["code"], "cancelled",
        "{}",
        answered["resume"]
    );
    assert_eq!(
        answered["abort"]["data"],
        json!({}),
        "{}",
        answered["abort"]
    );
    rpc.daemon.release.notify_one();
    assert_eq!(rpc.answers(1).await["rename"]["success"], true);
    assert!(rpc.daemon.turn_actions.lock().unwrap().is_empty());
    assert_eq!(rpc.daemon.run_state(), Some(RunState::Paused));
    rpc.serving.abort();
}

/// A first slash message keeps its place while the commands are listed, so
/// a change read after it, such as a rename or another chat, waits and
/// never comes first.
#[tokio::test]
async fn a_change_read_after_a_slash_prompt_waits_for_its_turn_to_start() {
    let mut rpc = Loop::start().await;
    rpc.daemon.hold_listings.store(true, Ordering::SeqCst);
    rpc.send(&[
        json!({"id": "review", "type": "prompt", "message": "/review the code"}),
        json!({"id": "rename", "type": "set_session_name", "name": "later"}),
    ])
    .await;
    tokio::time::timeout(LIMIT, async {
        while rpc.daemon.listings.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the prompt lists the commands");
    assert!(rpc.quiet().await);
    assert_eq!(rpc.daemon.commands.load(Ordering::SeqCst), 0);
    rpc.daemon.listing_release.notify_one();
    let answered = rpc.answers(1).await;
    let review = &answered["review"];
    assert_eq!(review["data"]["disposition"], "started", "{review}");
    assert_eq!(*rpc.daemon.turn_actions.lock().unwrap(), ["start"]);
    holding(&rpc).await;
    rpc.daemon.release.notify_one();
    assert_eq!(rpc.answers(1).await["rename"]["success"], true);
    rpc.serving.abort();
}

#[tokio::test]
async fn cancel_stops_a_prompt_during_its_upload_and_no_turn_starts() {
    let mut rpc = Loop::start().await;
    rpc.daemon.hold_uploads.store(true, Ordering::SeqCst);
    let image = json!({"type": "image", "data": STANDARD.encode(PNG), "mimeType": "image/png"});
    rpc.send(&[json!({"id": "prompt", "type": "prompt", "message": "look", "images": [image]})])
        .await;
    tokio::time::timeout(LIMIT, async {
        while rpc.daemon.uploads.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let closed = rpc.daemon.closed.load(Ordering::SeqCst);
    rpc.send(&[json!({"id": "stop", "type": "cancel", "targetId": "prompt"})])
        .await;
    let answered = rpc.answers(2).await;
    assert_eq!(answered["stop"]["data"], json!({"state": "cancelled"}));
    assert_eq!(answered["prompt"]["code"], "cancelled");
    // The upload's connection closes with it.
    tokio::time::timeout(LIMIT, async {
        while rpc.daemon.closed.load(Ordering::SeqCst) == closed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(rpc.daemon.turn_actions.lock().unwrap().is_empty());
    rpc.serving.abort();
}

#[tokio::test]
async fn abort_waits_for_a_turn_being_started_then_pauses_it() {
    let mut rpc = Loop::start().await;
    rpc.daemon.hold_starts.store(true, Ordering::SeqCst);
    rpc.send(&[json!({"id": "prompt", "type": "prompt", "message": "hello"})])
        .await;
    rpc.turn_actions(1).await;
    // Once sent, the start is too late to cancel.
    rpc.send(&[json!({"id": "late", "type": "cancel", "targetId": "prompt"})])
        .await;
    let answered = rpc.answers(1).await;
    assert_eq!(answered["late"]["data"], json!({"state": "too_late"}));
    rpc.send(&[
        json!({"id": "abort", "type": "abort"}),
        json!({"id": "ping", "type": "ping"}),
    ])
    .await;
    // Abort waits for the start; ping does not.
    let answered = rpc.answers(1).await;
    assert!(answered.contains_key("ping"), "{answered:?}");
    assert!(rpc.quiet().await);
    assert_eq!(*rpc.daemon.turn_actions.lock().unwrap(), ["start"]);
    rpc.daemon.turn_release.notify_one();
    let answered = rpc.answers(2).await;
    let prompt = &answered["prompt"];
    assert_eq!(prompt["data"]["disposition"], "started", "{prompt}");
    assert!(prompt["commandId"].is_string(), "{prompt}");
    let abort = &answered["abort"];
    assert_eq!(abort["data"]["runId"], prompt["data"]["runId"], "{abort}");
    assert_eq!(abort["data"]["state"], "paused", "{abort}");
    assert!(abort["data"].get("goal").is_none(), "{abort}");
    assert_eq!(*rpc.daemon.turn_actions.lock().unwrap(), ["start", "pause"]);
    rpc.serving.abort();
}

/// A start the daemon refuses because the chat changed is decided again,
/// but not after an abort read while it was being sent.
#[tokio::test]
async fn a_start_refused_during_an_abort_is_not_sent_again() {
    let mut rpc = Loop::start().await;
    rpc.daemon.hold_starts.store(true, Ordering::SeqCst);
    rpc.daemon
        .turn_refusals
        .lock()
        .unwrap()
        .push_back((ErrorCode::Conflict, "the branch changed"));
    rpc.send(&[json!({"id": "prompt", "type": "prompt", "message": "hello"})])
        .await;
    rpc.turn_actions(1).await;
    rpc.send(&[json!({"id": "abort", "type": "abort"})]).await;
    assert!(rpc.quiet().await, "abort waits for the start being sent");
    rpc.daemon.turn_release.notify_one();
    let answered = rpc.answers(2).await;
    assert_eq!(
        answered["prompt"]["code"], "cancelled",
        "{}",
        answered["prompt"]
    );
    assert_eq!(
        answered["abort"]["data"],
        json!({}),
        "{}",
        answered["abort"]
    );
    assert_eq!(*rpc.daemon.turn_actions.lock().unwrap(), ["start"]);
    assert_eq!(rpc.daemon.run_state(), None);

    // Without an abort, the refused start reads the chat and starts.
    rpc.daemon.hold_starts.store(false, Ordering::SeqCst);
    rpc.daemon
        .turn_refusals
        .lock()
        .unwrap()
        .push_back((ErrorCode::Conflict, "the branch changed"));
    rpc.send(&[json!({"id": "again", "type": "prompt", "message": "hello"})])
        .await;
    let answered = rpc.answers(1).await;
    let again = &answered["again"];
    assert_eq!(again["data"]["disposition"], "started", "{again}");
    assert_eq!(
        *rpc.daemon.turn_actions.lock().unwrap(),
        ["start", "start", "start"]
    );
    assert_eq!(rpc.daemon.run_state(), Some(RunState::Running));
    rpc.serving.abort();
}

#[tokio::test]
async fn cancelling_abort_stops_only_its_wait() {
    let mut rpc = Loop::start().await;
    rpc.daemon.set_run(RunState::Running, false);
    rpc.daemon.slow_pause.store(true, Ordering::SeqCst);
    rpc.send(&[json!({"id": "abort", "type": "abort"})]).await;
    rpc.turn_actions(1).await;
    assert!(rpc.quiet().await, "abort waits while the turn is pausing");
    rpc.send(&[json!({"id": "stop", "type": "cancel", "targetId": "abort"})])
        .await;
    let answered = rpc.answers(2).await;
    assert_eq!(answered["stop"]["data"], json!({"state": "cancelled"}));
    let abort = &answered["abort"];
    assert_eq!(abort["code"], "cancelled", "{abort}");
    assert_eq!(abort["applied"], true, "{abort}");
    let run = rpc.daemon.run.lock().unwrap().clone().unwrap();
    assert!(run.pause_requested, "the pause stays requested");
    // A prompt meanwhile hears that the turn is still pausing.
    rpc.send(&[json!({"id": "prompt", "type": "prompt", "message": "again"})])
        .await;
    let answered = rpc.answers(1).await;
    assert_eq!(answered["prompt"]["error"], PAUSING);
    rpc.serving.abort();
}

#[tokio::test]
async fn a_start_held_while_the_paused_turn_stops_says_so_and_abort_stops_it() {
    let mut rpc = Loop::start().await;
    let paused = rpc.daemon.set_run(RunState::Paused, true);
    rpc.daemon
        .turn_refusals
        .lock()
        .unwrap()
        .push_back((ErrorCode::Busy, EXECUTOR_FINISHING));
    rpc.send(&[json!({"id": "over", "type": "prompt", "message": "start over"})])
        .await;
    let (answered, records) = rpc.answers_among_records(1).await;
    let over = &answered["over"];
    assert_eq!(over["data"]["disposition"], "started", "{over}");
    assert_eq!(
        records,
        [json!({
            "type": "notice",
            "level": "info",
            "text": "Waiting for the paused turn to stop; the new turn starts next.",
        })]
    );
    let starts = rpc.daemon.starts.lock().unwrap().clone();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0], starts[1], "the same command is sent again");
    let Command::BeginTurn { supersede, .. } = &starts[0].command else {
        panic!("expected a turn");
    };
    assert_eq!(*supersede, Some(paused.lease()));
    assert_eq!(rpc.daemon.run_state(), Some(RunState::Running));

    // A start the daemon keeps holding back stops at abort, unsent.
    rpc.daemon.set_run(RunState::Paused, true);
    rpc.daemon
        .turn_refusals
        .lock()
        .unwrap()
        .extend([(ErrorCode::Busy, EXECUTOR_FINISHING); 64]);
    rpc.send(&[json!({"id": "held", "type": "prompt", "message": "again"})])
        .await;
    let (_, records) = {
        let line = tokio::time::timeout(LIMIT, rpc.lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        ((), serde_json::from_str::<Value>(&line).unwrap())
    };
    assert_eq!(records["type"], "notice", "{records}");
    rpc.send(&[json!({"id": "abort", "type": "abort"})]).await;
    let answered = rpc.answers(2).await;
    assert_eq!(
        answered["held"]["code"], "cancelled",
        "{}",
        answered["held"]
    );
    assert_eq!(
        answered["abort"]["data"],
        json!({}),
        "{}",
        answered["abort"]
    );
    assert_eq!(rpc.daemon.run_state(), Some(RunState::Paused));
    rpc.serving.abort();
}

#[tokio::test]
async fn queued_messages_name_their_images_and_clear_queue_takes_them_back() {
    let mut rpc = Loop::start().await;
    rpc.send(&[json!({"id": "idle", "type": "steer", "message": "faster"})])
        .await;
    let answered = rpc.answers(1).await;
    assert_eq!(answered["idle"]["code"], "not_running");
    assert_eq!(answered["idle"]["error"], NOT_RUNNING);

    rpc.daemon.set_run(RunState::Running, false);
    let image = json!({"type": "image", "data": STANDARD.encode(PNG), "mimeType": "image/png"});
    rpc.send(&[
        json!({"id": "busy", "type": "prompt", "message": "hello"}),
        json!({"id": "steer", "type": "steer", "message": "look", "images": [image]}),
        json!({"id": "later", "type": "prompt", "message": "", "images": [image], "streamingBehavior": "followUp"}),
    ])
    .await;
    let answered = rpc.answers(3).await;
    assert_eq!(answered["busy"]["error"], STREAMING);
    assert_eq!(answered["busy"]["code"], "conflict");
    for id in ["steer", "later"] {
        assert_eq!(
            answered[id]["data"]["disposition"], "queued",
            "{}",
            answered[id]
        );
    }
    let queued = rpc.daemon.queued.lock().unwrap().clone();
    assert_eq!(
        answered["steer"]["data"]["queuedId"],
        queued[0].id.to_string()
    );
    assert_eq!(queued[0].kind, QueuedInputKind::Steering);
    assert_eq!(queued[0].text.complete(), Some("look [image 1]"));
    assert_eq!(
        queued[0].expanded.as_ref().and_then(|body| body.complete()),
        Some("look")
    );
    assert!(queued[0].attachments[0].selected_by(queued[0].text.complete().unwrap()));
    assert_eq!(queued[1].kind, QueuedInputKind::FollowUp);
    assert_eq!(queued[1].text.complete(), Some("[image 1]"));
    assert_eq!(queued[1].expanded, None);
    let uploads = rpc.daemon.uploads.lock().unwrap().clone();
    assert_eq!(uploads[0], queued[0].attachments[0].source);

    rpc.send(&[json!({"id": "clear", "type": "clear_queue"})])
        .await;
    let answered = rpc.answers(1).await;
    assert_eq!(
        answered["clear"]["data"],
        json!({"steering": ["look"], "followUp": ["[image 1]"]})
    );
    assert!(rpc.daemon.queued.lock().unwrap().is_empty());
    rpc.serving.abort();
}

#[tokio::test]
async fn resume_run_continues_only_an_unfinished_turn_that_is_not_working() {
    let mut rpc = Loop::start().await;
    rpc.send(&[json!({"id": "none", "type": "resume_run"})])
        .await;
    assert_eq!(rpc.answers(1).await["none"]["code"], "not_running");
    let blocked = rpc.daemon.set_run(RunState::Blocked, false);
    rpc.send(&[json!({"id": "resume", "type": "resume_run"})])
        .await;
    let answered = rpc.answers(1).await;
    let resume = &answered["resume"];
    assert_eq!(resume["data"]["runId"], blocked.id.to_string(), "{resume}");
    assert!(resume["commandId"].is_string(), "{resume}");
    let run = rpc.daemon.run.lock().unwrap().clone().unwrap();
    assert_eq!((run.state, run.epoch), (RunState::Running, 2));
    rpc.send(&[json!({"id": "again", "type": "resume_run"})])
        .await;
    assert_eq!(rpc.answers(1).await["again"]["code"], "conflict");
    rpc.serving.abort();
}

fn tool(run: &Run, name: &str, state: ToolState) -> ToolInvocation {
    ToolInvocation {
        id: ToolInvocationId::new(),
        run_id: run.id,
        session_id: run.session_id,
        call_id: format!("call-{name}"),
        name: name.into(),
        arguments: json!({}),
        effect: quip_types::EffectKind::Mutating,
        state,
        process: None,
        outcome: None,
        result_node_id: None,
    }
}

#[tokio::test]
async fn a_turn_blocked_on_an_unknown_effect_says_how_to_record_it() {
    let mut rpc = Loop::start().await;
    let blocked = rpc.daemon.set_run(RunState::Blocked, true);
    let unknown = tool(&blocked, "bash", ToolState::OutcomeUnknown);
    let earlier = tool(&blocked, "read", ToolState::Settled);
    let other = tool(
        &run(blocked.branch_id, RunState::Blocked, false),
        "edit",
        ToolState::OutcomeUnknown,
    );
    rpc.daemon
        .tools
        .lock()
        .unwrap()
        .extend([earlier, other, unknown.clone()]);
    rpc.daemon.turn_refusals.lock().unwrap().push_back((
        ErrorCode::Conflict,
        "conflict: unknown tool outcomes require reconciliation before resume",
    ));
    rpc.send(&[
        json!({"id": "prompt", "type": "prompt", "message": "go on"}),
        json!({"id": "resume", "type": "resume_run"}),
    ])
    .await;
    let answered = rpc.answers(2).await;
    let expected = format!(
        "The turn is blocked on a tool call whose effect is unknown (bash {}). Check what it did, record it with `quip run reconcile-effect {} {} succeeded|failed`, then send resume_run.",
        unknown.id, blocked.id, unknown.id
    );
    for id in ["prompt", "resume"] {
        assert_eq!(answered[id]["code"], "conflict", "{}", answered[id]);
    }
    assert_eq!(answered["prompt"]["error"], expected);
    assert_eq!(
        answered["resume"]["error"],
        format!("conflict: unknown tool outcomes require reconciliation before resume\n{expected}")
    );
    assert_eq!(*rpc.daemon.turn_actions.lock().unwrap(), ["resume"]);

    // A start refused in place of a paused turn keeps the daemon's reason.
    rpc.daemon.tools.lock().unwrap().clear();
    rpc.daemon.set_run(RunState::Paused, true);
    rpc.daemon.turn_refusals.lock().unwrap().extend(
        [(
            ErrorCode::Conflict,
            "conflict: the unfinished turn is answering an agent's mail",
        ); 2],
    );
    rpc.send(&[json!({"id": "over", "type": "prompt", "message": "start over"})])
        .await;
    let answered = rpc.answers(1).await;
    assert_eq!(
        answered["over"]["error"],
        "An unfinished turn cannot be replaced: the unfinished turn is answering an agent's mail; send resume_run to continue it."
    );
    assert_eq!(
        *rpc.daemon.turn_actions.lock().unwrap(),
        ["resume", "start", "start"]
    );
    rpc.serving.abort();
}

#[tokio::test]
async fn sigint_pauses_the_working_turn_and_a_second_soon_after_exits() {
    let mut rpc = Loop::start().await;
    rpc.daemon.set_run(RunState::Running, false);
    rpc.signals.send(RpcSignal::Interrupt).await.unwrap();
    assert_eq!(rpc.turn_actions(1).await, ["pause"]);
    // The process keeps serving.
    rpc.send(&[json!({"id": "ping", "type": "ping"})]).await;
    assert_eq!(rpc.answers(1).await["ping"]["success"], true);
    assert!(!rpc.serving.is_finished());
    rpc.signals.send(RpcSignal::Interrupt).await.unwrap();
    let (exit, _) = tokio::time::timeout(LIMIT, &mut rpc.serving)
        .await
        .expect("a second SIGINT exits")
        .unwrap();
    assert_eq!(exit, RpcExit::Interrupted);
}
