use super::*;
use crate::rpc::test_daemon::session;
use quip_types::{
    BlobRef, ChatModelPreferences, ChatModelState, GoalCard, GoalCheckpoint, GoalRecord,
    GoalRevision, GoalRevisionKind, ModelRetry, NodeId, PreviewToolCall, QueuedInputKind,
    QueuedInputPreview, ReasoningLevel, RunLease, Session, SystemPatch, TokenUsage,
    ToolInvocationId, ToolOutcome, TurnWait,
};
use serde_json::json;

const TOOL_CALL: &str = "call-1";

fn models(model: &str, thinking: &str) -> ChatModelState {
    ChatModelState {
        turn_preferences: None,
        session_id: SessionId::new(),
        preferences: ChatModelPreferences::default(),
        models: ["qwen", "gemma"]
            .into_iter()
            .map(|id| ChatModel {
                id: id.into(),
                name: id.to_uppercase(),
                provider: "local".into(),
                thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
                context_tokens: 65_536,
                output_tokens: 4096,
                images: false,
                context: None,
                display_id: None,
                external: None,
                local: None,
            })
            .collect(),
        display: DisplayProfile {
            model: model.into(),
            thinking: thinking.into(),
            context_tokens: 65_536,
            automatic_compaction: true,
            context_policy: None,
        },
        context_limit: 65_536,
        context_choices: Vec::new(),
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: None,
        providers: Vec::new(),
        switch_thinking: Default::default(),
        switch_effort: Default::default(),
        thinking_default: None,
    }
}

/// One chat's journal, and the records its translator writes.
struct Chat {
    session: Session,
    run: Run,
    seq: EventSequence,
    at: TimestampMs,
    translator: Translator,
}

impl Chat {
    fn new() -> Self {
        Self::bound(None, None).0
    }

    /// A chat whose run, if any, and goal are read at binding, and the
    /// records the binding writes.
    fn bound(run: Option<RunState>, goal: Option<GoalStatusKind>) -> (Self, Vec<Value>) {
        let session = session(SessionId::new(), 0);
        let run_record = Run {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            epoch: 1,
            state: run.unwrap_or(RunState::Running),
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        };
        let binding = Binding {
            session: session.clone(),
            run: run.map(|_| run_record.clone()),
            goal: goal.map(|status| GoalCard {
                id: None,
                objective: "ship it".into(),
                status,
                blocked_on: None,
            }),
            models: models("qwen", "high"),
        };
        let (translator, out) = Translator::bind(binding, 10);
        let chat = Self {
            session,
            run: run_record,
            seq: 10,
            at: 1_000,
            translator,
        };
        (chat, records(out))
    }

    fn journal(&mut self, event: Event, hydrated: Hydrated) -> Vec<Value> {
        self.seq += 1;
        self.at += 10;
        let event = JournalEvent {
            version: 1,
            sequence: self.seq,
            recorded_at: self.at,
            session_id: self.session.id,
            event,
        };
        records(self.translator.event(&event, hydrated))
    }

    fn event(&mut self, event: Event) -> Vec<Value> {
        self.journal(event, Hydrated::default())
    }

    fn run(&mut self, state: RunState) -> Vec<Value> {
        if self.run.state != state
            && matches!(self.run.state, RunState::Running | RunState::Waiting)
            && !matches!(state, RunState::Running | RunState::Waiting)
        {
            self.run.epoch += 1;
        }
        self.run.state = state;
        self.event(Event::RunChanged(self.run.clone()))
    }

    fn start(&mut self) -> Vec<Value> {
        self.run.epoch += 1;
        self.run(RunState::Running)
    }

    fn node(&mut self, payload: NodePayload) -> Vec<Value> {
        let node = ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: self.session.id,
            branch_id: self.session.active_branch,
            parent: None,
            payload,
            created_at: self.at + 5,
        };
        self.event(Event::NodeAppended {
            node,
            context_revision: 0,
        })
    }

    fn user(&mut self, text: &str) -> Vec<Value> {
        self.node(NodePayload::Message(Message::text(Role::User, text)))
    }

    fn reply(&mut self, content: Vec<ContentBlock>) -> Vec<Value> {
        self.node(NodePayload::Message(Message {
            role: Role::Assistant,
            content,
            tool_call_id: None,
            model: Some("qwen".into()),
            usage: Some(TokenUsage {
                input: 10,
                output: 2,
                ..TokenUsage::default()
            }),
        }))
    }

    fn tool_result(&mut self, text: &str) -> Vec<Value> {
        self.node(NodePayload::Message(Message {
            role: Role::Tool,
            content: vec![ContentBlock::Text {
                text: text.into(),
                item: None,
            }],
            tool_call_id: Some(TOOL_CALL.into()),
            model: None,
            usage: None,
        }))
    }

    fn tool(&mut self, state: ToolState) -> Vec<Value> {
        let outcome = (state == ToolState::Settled).then(|| ToolOutcome {
            content: vec![ContentBlock::Text {
                text: "file.txt".into(),
                item: None,
            }],
            is_error: false,
            structured_content: json!({"exitCode": 0}),
        });
        self.event(Event::ToolChanged(ToolInvocation {
            id: ToolInvocationId::new(),
            run_id: self.run.id,
            session_id: self.session.id,
            call_id: TOOL_CALL.into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
            effect: quip_types::EffectKind::Mutating,
            state,
            process: None,
            outcome,
            result_node_id: None,
        }))
    }

    fn preview(&mut self, preview: Preview) -> Vec<Value> {
        self.preview_with_usage(preview, TokenUsage::default(), None)
    }

    fn preview_with_usage(
        &mut self,
        preview: Preview,
        usage: TokenUsage,
        cache_apart: Option<bool>,
    ) -> Vec<Value> {
        let preview = TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart,
            lease: RunLease {
                run_id: self.run.id,
                epoch: self.run.epoch,
            },
            stream_id: preview.stream.into(),
            revision: 1,
            phase: preview.phase,
            text: preview.text.into(),
            thinking: preview.thinking.into(),
            tools: preview.tools,
            usage,
            truncated: false,
            notices: preview.notices.into_iter().map(String::from).collect(),
            text_offset: preview.text_offset,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: preview.wait,
        };
        records(self.translator.preview(&preview, self.seq))
    }
}

struct Preview {
    stream: &'static str,
    phase: TurnPhase,
    text: &'static str,
    text_offset: u64,
    thinking: &'static str,
    tools: Vec<PreviewToolCall>,
    wait: Option<TurnWait>,
    notices: Vec<&'static str>,
}

fn text(stream: &'static str, text: &'static str, text_offset: u64) -> Preview {
    Preview {
        stream,
        phase: TurnPhase::Generating,
        text,
        text_offset,
        thinking: "",
        tools: Vec::new(),
        wait: None,
        notices: Vec::new(),
    }
}

fn notice(text: &str) -> Value {
    json!({"type": "notice", "level": "warning", "text": text})
}

fn records(out: Vec<Out>) -> Vec<Value> {
    out.into_iter()
        .map(|out| {
            if let Some(seq) = out.record.get("seq") {
                assert_eq!(
                    out.seq,
                    seq.as_u64(),
                    "a record carries the sequence of the event it comes from"
                );
            } else if out.seq.is_some() {
                assert_eq!(
                    out.record["type"], "resync",
                    "only a resync has a cursor instead"
                );
            }
            out.record
        })
        .collect()
}

/// Each record's type, with a message update's event type after a colon.
fn kinds(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .map(|record| {
            let kind = record["type"].as_str().unwrap();
            match record["assistantMessageEvent"]["type"].as_str() {
                Some(event) => format!("{kind}:{event}"),
                None => kind.to_owned(),
            }
        })
        .collect()
}

fn find<'a>(records: &'a [Value], kind: &str) -> &'a Value {
    records
        .iter()
        .find(|record| record["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {records:#?}"))
}

fn text_block(text: &str) -> ContentBlock {
    ContentBlock::Text {
        text: text.into(),
        item: None,
    }
}

#[test]
fn a_turn_streams_from_previews_and_ends_with_the_stored_reply() {
    let mut chat = Chat::new();
    let started = chat.start();
    assert_eq!(kinds(&started), ["agent_start", "turn_start"]);
    assert_eq!(started[0]["seq"], 11);
    let user = chat.user("hi");
    assert_eq!(kinds(&user), ["message_start", "message_end"]);
    assert_eq!(user[1]["message"]["role"], "user");
    let first = chat.preview(text("s1", "Hel", 0));
    assert_eq!(
        kinds(&first),
        [
            "message_start",
            "message_update:text_start",
            "message_update:text_delta"
        ]
    );
    assert!(first.iter().all(|record| record.get("seq").is_none()));
    assert_eq!(first[0]["message"]["stopReason"], "pending");
    assert_eq!(first[0]["message"]["model"], "qwen");
    assert_eq!(first[2]["assistantMessageEvent"]["delta"], "Hel");
    let more = chat.preview(text("s1", "Hello", 0));
    assert_eq!(kinds(&more), ["message_update:text_delta"]);
    assert_eq!(more[0]["assistantMessageEvent"]["delta"], "lo");
    assert_eq!(more[0]["assistantMessageEvent"]["contentIndex"], 0);
    assert!(chat.preview(text("s1", "Hello", 0)).is_empty());
    let reply = chat.reply(vec![text_block("Hello")]);
    assert_eq!(
        kinds(&reply),
        ["message_update:text_end", "message_end", "turn_end"]
    );
    assert_eq!(reply[0]["assistantMessageEvent"]["content"], "Hello");
    assert_eq!(reply[1]["message"]["stopReason"], "stop");
    assert_eq!(reply[2]["toolResults"], json!([]));
    assert_eq!(reply[2]["message"], reply[1]["message"]);
    // A late preview of the finished stream is ignored.
    assert!(chat.preview(text("s1", "Hello", 0)).is_empty());
    let ended = chat.run(RunState::Completed);
    assert_eq!(kinds(&ended), ["agent_end", "agent_settled"]);
    let messages = ended[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(ended[0]["willRetry"], false);
    assert_eq!(ended[1]["aborted"], false);
}

#[test]
fn a_stream_that_lost_bytes_writes_a_gap_and_continues_from_the_newer_tail() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.preview(text("s1", "abc", 0));
    let gap = chat.preview(text("s1", "ghij", 6));
    assert_eq!(kinds(&gap), ["resync", "message_update:text_delta"]);
    assert_eq!(
        gap[0],
        json!({
            "type": "resync", "reason": "stream_gap", "runId": chat.run.id,
            "contentIndex": 0, "lostBytes": 3, "cursor": chat.seq,
        })
    );
    assert_eq!(gap[1]["assistantMessageEvent"]["delta"], "ghij");
    let next = chat.preview(text("s1", "hijk", 7));
    assert_eq!(next[0]["assistantMessageEvent"]["delta"], "k");
}

#[test]
fn a_reply_no_preview_streamed_gets_each_block_start_from_the_stored_message() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("list the files");
    let reply = chat.reply(vec![
        ContentBlock::Thinking {
            text: "use ls".into(),
            seal: None,
        },
        text_block("Listing."),
        ContentBlock::ToolCall {
            call_id: TOOL_CALL.into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
            item: None,
        },
    ]);
    assert_eq!(
        kinds(&reply),
        [
            "message_start",
            "message_update:thinking_start",
            "message_update:thinking_end",
            "message_update:text_start",
            "message_update:text_end",
            "message_update:toolcall_start",
            "message_update:toolcall_end",
            "message_end",
        ]
    );
    let indexes: Vec<_> = reply[1..7]
        .iter()
        .map(|record| record["assistantMessageEvent"]["contentIndex"].clone())
        .collect();
    assert_eq!(indexes, [0, 0, 1, 1, 2, 2]);
    assert_eq!(reply[5]["assistantMessageEvent"]["toolName"], "bash");
    assert_eq!(
        reply[6]["assistantMessageEvent"]["toolCall"]["id"],
        TOOL_CALL
    );
    assert_eq!(reply[7]["message"]["stopReason"], "toolUse");
    let started = chat.tool(ToolState::Started);
    assert_eq!(
        started,
        [json!({
            "type": "tool_execution_start", "seq": chat.seq, "toolCallId": TOOL_CALL,
            "toolName": "bash", "args": {"command": "ls"},
        })]
    );
    let settled = chat.tool(ToolState::Settled);
    assert_eq!(
        settled,
        [json!({
            "type": "tool_execution_end", "seq": chat.seq, "toolCallId": TOOL_CALL,
            "toolName": "bash",
            "result": {"content": [{"type": "text", "text": "file.txt"}], "details": {"exitCode": 0}},
            "isError": false, "durationMs": 10,
        })]
    );
    // The result node's tool change repeats nothing.
    assert!(chat.tool(ToolState::Settled).is_empty());
    let result = chat.tool_result("file.txt");
    assert_eq!(kinds(&result), ["message_start", "message_end", "turn_end"]);
    assert_eq!(result[1]["message"]["role"], "toolResult");
    assert_eq!(result[1]["message"]["toolName"], "bash");
    assert_eq!(result[2]["message"]["stopReason"], "toolUse");
    assert_eq!(result[2]["toolResults"], json!([result[1]["message"]]));
    // The next stream opens the next turn.
    assert_eq!(
        kinds(&chat.preview(text("s2", "Done", 0))),
        [
            "turn_start",
            "message_start",
            "message_update:text_start",
            "message_update:text_delta"
        ]
    );
}

#[test]
fn streamed_tool_calls_end_at_the_index_their_deltas_used() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("go");
    let call = |arguments: &str| PreviewToolCall {
        index: 0,
        call_id: TOOL_CALL.into(),
        name: "bash".into(),
        arguments: arguments.into(),
        arguments_offset: 0,
    };
    let preview = |arguments| Preview {
        tools: vec![call(arguments)],
        ..text("s1", "Run", 0)
    };
    let first = chat.preview(preview("{\"comm"));
    assert_eq!(
        kinds(&first),
        [
            "message_start",
            "message_update:text_start",
            "message_update:text_delta",
            "message_update:toolcall_start",
            "message_update:toolcall_delta",
        ]
    );
    assert_eq!(first[3]["assistantMessageEvent"]["contentIndex"], 1);
    assert_eq!(first[3]["assistantMessageEvent"]["id"], TOOL_CALL);
    let more = chat.preview(preview("{\"command\":\"ls\"}"));
    assert_eq!(more[0]["assistantMessageEvent"]["delta"], "and\":\"ls\"}");
    let reply = chat.reply(vec![
        text_block("Run"),
        ContentBlock::ToolCall {
            call_id: TOOL_CALL.into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
            item: None,
        },
    ]);
    assert_eq!(
        kinds(&reply),
        [
            "message_update:text_end",
            "message_update:toolcall_end",
            "message_end"
        ]
    );
    assert_eq!(reply[1]["assistantMessageEvent"]["contentIndex"], 1);
}

#[test]
fn a_preview_of_a_stream_nothing_asked_for_is_a_late_one_and_ignored() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.reply(vec![text_block("Hello")]);
    // A stream published once more after its reply, under a new name, or
    // before any input reached the executor.
    assert!(chat.preview(text("s9", "Hello", 0)).is_empty());
    assert!(chat.preview(text("s9", "Hello again", 0)).is_empty());
    assert_eq!(
        kinds(&chat.user("more")),
        ["turn_start", "message_start", "message_end"]
    );
    assert_eq!(
        kinds(&chat.preview(text("s10", "Sure", 0)))[0],
        "message_start"
    );
}

#[test]
fn a_late_preview_of_a_finished_stream_after_its_tool_result_is_ignored() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("go");
    chat.preview(text("s1", "Hel", 0));
    chat.reply(vec![
        text_block("Hello"),
        ContentBlock::ToolCall {
            call_id: TOOL_CALL.into(),
            name: "bash".into(),
            arguments: json!({"command": "ls"}),
            item: None,
        },
    ]);
    chat.tool(ToolState::Started);
    chat.tool(ToolState::Settled);
    assert_eq!(
        kinds(&chat.tool_result("file.txt")),
        ["message_start", "message_end", "turn_end"]
    );
    // A snapshot taken before the tool ran and read after its result, which
    // lets a new stream begin: the reply finished this one.
    assert!(chat.preview(text("s1", "Hello", 0)).is_empty());
    assert_eq!(
        kinds(&chat.run(RunState::Completed)),
        ["agent_end", "agent_settled"]
    );
}

#[test]
fn a_run_paused_mid_stream_ends_the_reply_aborted_and_settles_aborted() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.preview(text("s1", "partial", 0));
    chat.run.pause_requested = true;
    let paused = chat.run(RunState::Paused);
    assert_eq!(
        kinds(&paused),
        ["message_end", "turn_end", "agent_end", "agent_settled"]
    );
    assert_eq!(paused[0]["message"]["stopReason"], "aborted");
    assert_eq!(
        paused[0]["message"]["content"],
        json!([{"type": "text", "text": "partial"}])
    );
    assert_eq!(paused[3]["aborted"], true);
    assert!(chat.preview(text("s1", "partial more", 0)).is_empty());
}

#[test]
fn a_run_stopped_before_its_reply_ends_the_turn_with_an_empty_aborted_message() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.run.reason = Some("the model is unavailable".into());
    let blocked = chat.run(RunState::Blocked);
    assert_eq!(
        kinds(&blocked),
        [
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
            "agent_settled"
        ]
    );
    assert_eq!(blocked[1]["message"]["content"], json!([]));
    assert_eq!(blocked[1]["message"]["stopReason"], "aborted");
    assert_eq!(blocked[4]["aborted"], false, "only a pause request aborts");

    // A pause that cuts a tool short leaves the run blocked, aborted.
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.run.pause_requested = true;
    chat.run.reason = Some("tool reported an uncertain external effect".into());
    let stopped = chat.run(RunState::Blocked);
    assert_eq!(stopped.last().unwrap()["type"], "agent_settled");
    assert_eq!(stopped.last().unwrap()["aborted"], true);
    // One that finished before the pause took effect is not.
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.run.pause_requested = true;
    let completed = chat.run(RunState::Completed);
    assert_eq!(completed.last().unwrap()["aborted"], false);
}

#[test]
fn an_interrupted_reply_ends_with_its_failure() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.preview(text("s1", "Hal", 0));
    let interrupted = chat.node(NodePayload::InterruptedAssistant {
        run_id: chat.run.id,
        content: vec![text_block("Hal")],
        model: Some("qwen".into()),
        usage: None,
        reason: "stream ended".into(),
        partial_response: Value::Null,
        failure: Some(quip_types::AttemptFailure {
            message: "HTTP 500".into(),
            cause: None,
            retry_attempt: None,
            provider_code: None,
            status: None,
        }),
    });
    assert_eq!(kinds(&interrupted), ["message_end", "turn_end"]);
    assert_eq!(interrupted[0]["message"]["stopReason"], "error");
    assert_eq!(interrupted[0]["message"]["errorMessage"], "HTTP 500");
    assert_eq!(interrupted[1]["toolResults"], json!([]));
}

#[test]
fn a_scheduled_retry_ends_the_agent_without_settling_and_its_attempt_starts_another() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.run.model_retry = Some(ModelRetry {
        attempt: 1,
        max_attempts: 3,
        cause: None,
        error: "HTTP 503".into(),
        status: ModelRetryStatus::Scheduled {
            delay_ms: 2000,
            scheduled_at: 0,
            eligible_at: 2000,
        },
    });
    let waiting = chat.run(RunState::Waiting);
    assert_eq!(
        kinds(&waiting),
        [
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
            "auto_retry_start"
        ]
    );
    assert_eq!(waiting[3]["willRetry"], true);
    assert_eq!(waiting[4]["attempt"], 1);
    assert_eq!(waiting[4]["maxAttempts"], 3);
    assert_eq!(waiting[4]["delayMs"], 2000);
    assert_eq!(waiting[4]["errorMessage"], "HTTP 503");
    assert!(chat.run(RunState::Waiting).is_empty());
    chat.run.model_retry.as_mut().unwrap().status = ModelRetryStatus::Requesting { started_at: 2 };
    assert_eq!(
        kinds(&chat.run(RunState::Running)),
        ["agent_start", "turn_start"]
    );
    chat.reply(vec![text_block("ok")]);
    chat.run.model_retry = None;
    let success = chat.run(RunState::Running);
    assert_eq!(kinds(&success), ["auto_retry_end"]);
    assert_eq!(success[0]["attempt"], 1);
    assert_eq!(success[0]["success"], true);
    assert_eq!(
        kinds(&chat.run(RunState::Completed)),
        ["agent_end", "agent_settled"]
    );
}

#[test]
fn a_retry_cancelled_during_its_backoff_ends_and_settles() {
    let mut chat = Chat::new();
    chat.start();
    chat.run.model_retry = Some(ModelRetry {
        attempt: 1,
        max_attempts: 3,
        cause: None,
        error: "HTTP 503".into(),
        status: ModelRetryStatus::Scheduled {
            delay_ms: 2000,
            scheduled_at: 0,
            eligible_at: 2000,
        },
    });
    chat.run(RunState::Waiting);
    chat.run.model_retry.as_mut().unwrap().status = ModelRetryStatus::Cancelled;
    chat.run.pause_requested = true;
    let cancelled = chat.run(RunState::Paused);
    assert_eq!(
        kinds(&cancelled),
        ["auto_retry_end", "agent_end", "agent_settled"]
    );
    assert_eq!(cancelled[0]["success"], false);
    assert_eq!(cancelled[0]["finalError"], "Retry cancelled");
    assert_eq!(cancelled[1]["messages"], json!([]));
    assert_eq!(cancelled[2]["aborted"], true);
    assert!(chat.run(RunState::Paused).is_empty());
}

#[test]
fn waiting_without_a_retry_writes_the_run_state_and_does_not_end_the_agent() {
    let mut chat = Chat::new();
    chat.start();
    let waiting = chat.run(RunState::Waiting);
    assert_eq!(
        waiting,
        [json!({"type": "run_state", "seq": chat.seq, "runId": chat.run.id, "state": "waiting"})]
    );
    let running = chat.run(RunState::Running);
    assert_eq!(running[0]["state"], "running");
    assert_eq!(kinds(&running), ["run_state"]);
}

#[test]
fn a_waiting_turn_writes_each_change_of_its_wait_and_the_end_of_it() {
    let mut chat = Chat::new();
    chat.start();
    let waiting = |wait| Preview {
        phase: TurnPhase::WaitingForModel,
        wait,
        ..text("s1", "", 0)
    };
    let run_id = chat.run.id;
    let queued = chat.preview(waiting(Some(TurnWait::queued(2))));
    assert_eq!(
        queued,
        [json!({"type": "run_wait", "runId": run_id, "wait": {"kind": "queued", "ahead": 2}})]
    );
    // A change in the constraint alone is visible, once.
    let constrained = TurnWait::Queued {
        ahead: 2,
        waiting_for: Some(quip_types::PoolWait::FreeSlot),
    };
    assert_eq!(
        chat.preview(waiting(Some(constrained)))[0]["wait"],
        json!({"kind": "queued", "ahead": 2, "waiting_for": "free_slot"})
    );
    assert!(chat.preview(waiting(Some(constrained))).is_empty());
    assert_eq!(
        chat.preview(waiting(Some(TurnWait::queued(1))))[0]["wait"],
        json!({"kind": "queued", "ahead": 1})
    );
    // A wait a newer daemon names is no wait here.
    assert_eq!(
        chat.preview(waiting(Some(TurnWait::Unknown))),
        [json!({"type": "run_wait", "runId": run_id, "wait": null})]
    );
    assert_eq!(
        chat.preview(waiting(Some(TurnWait::Model)))[0]["wait"],
        json!({"kind": "model"})
    );
    // Generating ends the wait before the reply's first record.
    let generating = chat.preview(text("s1", "Hi", 0));
    assert_eq!(
        generating[0],
        json!({"type": "run_wait", "runId": run_id, "wait": null})
    );
    assert_eq!(kinds(&generating)[1], "message_start");
}

const PIPE_NOTICE: &str = "Quip is using your Codex login through the Codex pipe.";

/// A provider notice comes before the preview's own records and is written
/// once per run attempt, however many of its previews carry it.
#[test]
fn each_provider_notice_is_written_once_per_run_attempt() {
    let mut chat = Chat::new();
    chat.start();
    let first = chat.preview(Preview {
        notices: vec![PIPE_NOTICE],
        ..text("s1", "Hi", 0)
    });
    assert_eq!(first[0], notice(PIPE_NOTICE));
    assert_eq!(kinds(&first)[1], "message_start");
    // A later preview of the attempt carries it too; only a new one is
    // written.
    let untested = "Codex 0.200.0 is newer than the versions Quip was tested with.";
    let later = chat.preview(Preview {
        notices: vec![PIPE_NOTICE, untested],
        ..text("s1", "Hi there", 0)
    });
    let written: Vec<&Value> = later
        .iter()
        .filter(|record| record["type"] == "notice")
        .collect();
    assert_eq!(written, [&notice(untested)]);
    // The next attempt writes it again.
    chat.reply(vec![text_block("Hi there")]);
    chat.run(RunState::Completed);
    chat.start();
    let waiting = Preview {
        phase: TurnPhase::WaitingForModel,
        notices: vec![PIPE_NOTICE],
        ..text("s2", "", 0)
    };
    assert_eq!(chat.preview(waiting), [notice(PIPE_NOTICE)]);
}

/// The daemon counts a notice as shown once this process has the preview,
/// so a preview that comes with the page that ended its run still writes
/// it, and nothing else.
#[test]
fn a_notice_in_a_preview_after_its_run_ended_is_still_written() {
    let mut chat = Chat::new();
    chat.start();
    let attempt = chat.run.epoch;
    chat.run(RunState::Completed);
    // The preview is the ended attempt's.
    chat.run.epoch = attempt;
    let late = chat.preview(Preview {
        notices: vec![PIPE_NOTICE],
        ..text("s1", "Hi", 0)
    });
    assert_eq!(late, [notice(PIPE_NOTICE)]);
}

#[test]
fn a_run_that_completes_while_its_goal_goes_on_settles_when_the_goal_stops() {
    let (mut chat, _) = Chat::bound(None, Some(GoalStatusKind::Running));
    chat.start();
    chat.user("work");
    chat.reply(vec![text_block("step one")]);
    let completed = chat.run(RunState::Completed);
    assert_eq!(kinds(&completed), ["agent_end"]);
    assert_eq!(completed[0]["goalContinues"], true);
    // The goal's next run starts and completes too.
    assert_eq!(kinds(&chat.start()), ["agent_start", "turn_start"]);
    chat.reply(vec![text_block("step two")]);
    assert_eq!(kinds(&chat.run(RunState::Completed)), ["agent_end"]);
    let goal = goal(&chat.session, GoalSlot::History, GoalStatusKind::Complete);
    let id = goal.goal.id;
    let changed = chat.event(Event::GoalChanged(goal));
    assert_eq!(
        changed,
        [
            json!({"type": "goal_changed", "seq": chat.seq, "goal": id, "status": "complete"}),
            json!({"type": "agent_settled", "seq": chat.seq, "aborted": false}),
        ]
    );
}

fn goal(session: &Session, slot: GoalSlot, status: GoalStatusKind) -> GoalRevision {
    GoalRevision {
        goal: GoalRecord {
            id: GoalId::new(),
            session_id: session.id,
            revision: 1,
            slot,
            queue_order: None,
            checkpoint: GoalCheckpoint {
                controller_revision: 1,
                status,
                wake_at: None,
                attempt: None,
                state: BlobRef {
                    sha256: "0".repeat(64),
                    byte_length: 0,
                    media_type: "application/json".into(),
                },
            },
        },
        kind: GoalRevisionKind::Transition,
        handoff_from: None,
        detail: None,
    }
}

#[test]
fn an_unknown_tool_outcome_ends_the_tool_and_the_turn_without_its_result() {
    let mut chat = Chat::new();
    chat.start();
    chat.reply(vec![ContentBlock::ToolCall {
        call_id: TOOL_CALL.into(),
        name: "bash".into(),
        arguments: json!({}),
        item: None,
    }]);
    chat.tool(ToolState::Started);
    let unknown = chat.tool(ToolState::OutcomeUnknown);
    assert_eq!(kinds(&unknown), ["tool_execution_end", "turn_end"]);
    assert_eq!(unknown[0]["isError"], true);
    assert_eq!(unknown[0]["outcome"], "unknown");
    assert_eq!(unknown[1]["toolResults"], json!([]));
}

#[test]
fn a_run_working_at_binding_opens_at_once_and_its_older_states_are_ignored() {
    let (mut chat, bound) = Chat::bound(Some(RunState::Running), None);
    assert_eq!(kinds(&bound), ["agent_start", "turn_start"]);
    assert!(bound.iter().all(|record| record.get("seq").is_none()));
    chat.run.epoch = 0;
    assert!(chat.run(RunState::Running).is_empty());
    chat.run.epoch = 1;
    assert!(chat.run(RunState::Running).is_empty());
    assert_eq!(
        kinds(&chat.preview(text("s1", "Hi", 0))),
        [
            "message_start",
            "message_update:text_start",
            "message_update:text_delta"
        ]
    );
    // A run paused at binding opens nothing.
    let (_, bound) = Chat::bound(Some(RunState::Paused), None);
    assert!(bound.is_empty());
}

#[test]
fn a_rewound_stream_resumes_session_events_at_the_next_run() {
    let mut chat = Chat::new();
    chat.start();
    chat.translator.detach();
    assert!(chat.user("hi").is_empty());
    assert!(chat.preview(text("s1", "Hi", 0)).is_empty());
    assert!(chat.run(RunState::Completed).is_empty());
    assert_eq!(kinds(&chat.start()), ["agent_start", "turn_start"]);
}

#[test]
fn a_run_replayed_from_before_another_branch_was_selected_shows_its_nodes() {
    let mut chat = Chat::new();
    let branch_id = BranchId::new();
    let selection = Event::BranchSelected {
        branch_id,
        metadata_revision: 1,
    };
    chat.event(selection.clone());
    // The stream rewinds to before the selection and replays a run on the
    // branch selected then.
    chat.translator.detach();
    assert_eq!(kinds(&chat.start()), ["agent_start", "turn_start"]);
    let user = chat.user("hi");
    assert_eq!(kinds(&user), ["message_start", "message_end"]);
    assert_eq!(user[1]["message"]["role"], "user");
    let reply = chat.reply(vec![text_block("Hello")]);
    assert_eq!(
        kinds(&reply),
        [
            "message_start",
            "message_update:text_start",
            "message_update:text_end",
            "message_end",
            "turn_end"
        ]
    );
    assert_eq!(reply[3]["message"]["stopReason"], "stop");
    assert_eq!(
        reply[3]["message"]["content"],
        json!([{"type": "text", "text": "Hello"}])
    );
    let ended = chat.run(RunState::Completed);
    assert_eq!(kinds(&ended), ["agent_end", "agent_settled"]);
    assert_eq!(ended[0]["messages"].as_array().unwrap().len(), 2);
    // The selection comes again after the run.
    assert_eq!(kinds(&chat.event(selection)), ["branch_changed"]);
}

#[test]
fn a_compaction_preview_starts_compaction_and_its_checkpoint_ends_it() {
    let mut chat = Chat::new();
    chat.start();
    let preview = Preview {
        phase: TurnPhase::Compacting,
        ..text("s1", "", 0)
    };
    assert_eq!(
        chat.preview(preview),
        [json!({"type": "compaction_start", "reason": "threshold"})]
    );
    let kept = NodeId::new();
    let ended = chat.node(NodePayload::Compaction {
        summary: "the story so far".into(),
        first_kept: Some(kept),
        source_revision: 0,
        system_checkpoint: SystemPatch {
            sections: Vec::new(),
            text: None,
            tools_added: Vec::new(),
            tools_removed: Vec::new(),
        },
        controller_notes: None,
    });
    assert_eq!(
        ended,
        [json!({
            "type": "compaction_end", "seq": chat.seq, "reason": "threshold",
            "result": {"summary": "the story so far", "firstKeptEntryId": kept.to_string()},
            "aborted": false, "willRetry": false,
        })]
    );
}

fn checkpoint(summary: &str) -> NodePayload {
    NodePayload::Compaction {
        summary: summary.into(),
        first_kept: None,
        source_revision: 0,
        system_checkpoint: SystemPatch {
            sections: Vec::new(),
            text: None,
            tools_added: Vec::new(),
            tools_removed: Vec::new(),
        },
        controller_notes: None,
    }
}

impl Chat {
    /// Appends the node `id` with `payload` to `branch_id`.
    fn node_at(&mut self, id: NodeId, branch_id: BranchId, payload: NodePayload) -> Vec<Value> {
        let node = ConversationNode {
            step_ms: None,
            id,
            session_id: self.session.id,
            branch_id,
            parent: None,
            payload,
            created_at: self.at + 5,
        };
        self.event(Event::NodeAppended {
            node,
            context_revision: 0,
        })
    }
}

#[test]
fn a_compaction_this_process_started_is_manual_from_start_to_checkpoint() {
    let mut chat = Chat::new();
    let node = NodeId::new();
    assert_eq!(
        records(chat.translator.manual(Manual::Started(node))),
        [json!({"type": "compaction_start", "reason": "manual"})]
    );
    // Another chat's checkpoint, or an earlier one, ends nothing.
    let other = chat.node(checkpoint("older"));
    assert_eq!(other[1]["reason"], "threshold", "{other:?}");
    let branch_id = chat.session.active_branch;
    let ended = chat.node_at(node, branch_id, checkpoint("the story so far"));
    assert_eq!(
        ended,
        [json!({
            "type": "compaction_end", "seq": chat.seq, "reason": "manual",
            "result": {"summary": "the story so far", "firstKeptEntryId": node.to_string()},
            "aborted": false, "willRetry": false,
        })],
        "the start was written when the job started"
    );
    // The job's end after its checkpoint writes nothing more.
    let late = Manual::Ended {
        node,
        aborted: true,
        error: None,
    };
    assert!(chat.translator.manual(late).is_empty());
}

#[test]
fn a_manual_compaction_that_ends_without_a_checkpoint_says_why() {
    let mut chat = Chat::new();
    let cancelled = NodeId::new();
    chat.translator.manual(Manual::Started(cancelled));
    // A rewound stream still follows the job.
    chat.translator.detach();
    let aborted = Manual::Ended {
        node: cancelled,
        aborted: true,
        error: Some("ignored".into()),
    };
    assert_eq!(
        records(chat.translator.manual(aborted)),
        [
            json!({"type": "compaction_end", "reason": "manual", "aborted": true, "willRetry": false})
        ]
    );
    let failed = NodeId::new();
    let mut manual = ManualCompaction::default();
    assert_eq!(manual.change(Manual::Started(failed)).len(), 1);
    // A translator made after the job started follows it.
    chat.translator.adopt(manual);
    let error = Manual::Ended {
        node: failed,
        aborted: false,
        error: Some("Nothing to compact (session too small)".into()),
    };
    assert_eq!(
        records(chat.translator.manual(error)),
        [json!({
            "type": "compaction_end", "reason": "manual", "aborted": false, "willRetry": false,
            "errorMessage": "Compaction failed: Nothing to compact (session too small)",
        })]
    );
}

#[test]
fn each_of_two_manual_compactions_ends_on_its_own() {
    let mut chat = Chat::new();
    let (first, second) = (NodeId::new(), NodeId::new());
    chat.translator.manual(Manual::Started(first));
    assert_eq!(
        records(chat.translator.manual(Manual::Started(second))),
        [json!({"type": "compaction_start", "reason": "manual"})],
        "a second compact writes its own start"
    );
    // The daemon refuses the second while the first runs.
    let refused = Manual::Ended {
        node: second,
        aborted: false,
        error: Some("active work prevents starting this summary".into()),
    };
    assert_eq!(
        records(chat.translator.manual(refused))[0]["reason"],
        "manual"
    );
    // The first job's checkpoint still ends it as manual.
    let branch_id = chat.session.active_branch;
    let ended = chat.node_at(first, branch_id, checkpoint("the first job"));
    assert_eq!(kinds(&ended), ["compaction_end"], "{ended:?}");
    assert_eq!(ended[0]["reason"], "manual");
    assert_eq!(ended[0]["result"]["summary"], "the first job");
}

#[test]
fn a_manual_checkpoint_on_another_branch_still_ends_the_job() {
    let mut chat = Chat::new();
    let node = NodeId::new();
    chat.translator.manual(Manual::Started(node));
    let ended = chat.node_at(node, BranchId::new(), checkpoint("elsewhere"));
    assert_eq!(kinds(&ended), ["compaction_end"]);
    assert_eq!(ended[0]["reason"], "manual");
    // Other branches' nodes still write nothing.
    assert!(
        chat.node_at(NodeId::new(), BranchId::new(), checkpoint("x"))
            .is_empty()
    );
}

#[test]
fn chat_changes_write_their_records() {
    let mut chat = Chat::new();
    let queue = vec![
        QueuedInputPreview {
            observer_reply: false,
            reply_during_tool: None,
            waiting_for_workspace: false,
            id: None,
            goal_id: None,
            kind: QueuedInputKind::Steering,
            preview: "stop".into(),
            images: vec![BlobRef {
                sha256: "a".repeat(64),
                media_type: "image/png".into(),
                byte_length: 100,
            }],
        },
        QueuedInputPreview {
            observer_reply: false,
            reply_during_tool: None,
            waiting_for_workspace: false,
            id: None,
            goal_id: None,
            kind: QueuedInputKind::FollowUp,
            preview: "then this".into(),
            images: Vec::new(),
        },
    ];
    let mut answered = queue[0].clone();
    answered.reply_during_tool = Some("Still building.".into());
    answered.id = Some(NodeId::new());
    let snapshot = shape::queue(vec![answered.clone(), queue[1].clone()]);
    assert_eq!(
        snapshot,
        json!({"steering": [], "followUp": ["then this"],
        "toolDialogue": [{"id": answered.id, "preview": "stop", "reply":"Still building."}]})
    );
    let branch_id = chat.session.active_branch;
    let changed = chat.journal(
        Event::InputQueueChanged { branch_id },
        Hydrated {
            queue: Some(queue),
            ..Hydrated::default()
        },
    );
    assert_eq!(
        changed,
        [
            json!({"type": "queue_update", "seq": chat.seq, "steering": ["stop"], "followUp": ["then this"]})
        ]
    );
    let renamed = chat.event(Event::SessionRenamed {
        name: "Plans".into(),
        metadata_revision: 1,
    });
    assert_eq!(renamed[0]["name"], "Plans");
    let cleared = chat.event(Event::SessionRenamed {
        name: String::new(),
        metadata_revision: 2,
    });
    assert_eq!(
        cleared,
        [json!({"type": "session_info_changed", "seq": chat.seq})]
    );
    let archived = chat.event(Event::SessionArchived {
        metadata_revision: 3,
    });
    assert_eq!(
        archived,
        [json!({"type": "session_archived", "seq": chat.seq})]
    );
    let thinking = chat.journal(
        Event::ChatModelsChanged {
            preferences: ChatModelPreferences::default(),
        },
        Hydrated {
            models: Some(models("qwen", "off")),
            ..Hydrated::default()
        },
    );
    assert_eq!(
        thinking,
        [json!({"type": "thinking_level_changed", "seq": chat.seq, "level": "off"})]
    );
    let model = chat.journal(
        Event::ChatModelsChanged {
            preferences: ChatModelPreferences::default(),
        },
        Hydrated {
            models: Some(models("gemma", "off")),
            ..Hydrated::default()
        },
    );
    assert_eq!(kinds(&model), ["model_changed"]);
    assert_eq!(model[0]["model"]["id"], "gemma");
}

#[test]
fn another_branch_selected_mid_stream_writes_a_resync_and_drops_the_stream() {
    let mut chat = Chat::new();
    chat.start();
    chat.user("hi");
    chat.preview(text("s1", "Hel", 0));
    let branch_id = BranchId::new();
    let selected = chat.event(Event::BranchSelected {
        branch_id,
        metadata_revision: 1,
    });
    assert_eq!(
        selected,
        [
            json!({"type": "branch_changed", "seq": chat.seq, "branchId": branch_id}),
            json!({"type": "resync", "reason": "branch_changed", "cursor": chat.seq}),
        ]
    );
    // Nodes of the old branch are no longer shown.
    assert!(chat.user("old branch").is_empty());
}

#[test]
fn agent_end_lists_its_messages_within_eight_mebibytes() {
    let mut chat = Chat::new();
    chat.start();
    let big = "x".repeat(5 * 1024 * 1024);
    chat.user(&big);
    chat.user(&big);
    chat.user("small");
    let ended = chat.run(RunState::Completed);
    let end = find(&ended, "agent_end");
    assert_eq!(end["messages"].as_array().unwrap().len(), 1);
    assert_eq!(end["messagesOmitted"], 3, "the empty aborted reply too");
}

#[test]
fn a_stream_keeps_its_prompt_convention_when_the_next_model_changes() {
    let mut chat = Chat::new();
    chat.translator.display = Some(models("codex/gpt-5.5", "high").display);
    chat.start();
    chat.user("hi");
    let usage = TokenUsage {
        input: 14,
        output: 41,
        cache_read: 4096,
        cache_write: 322,
        generation: None,
    };
    let first = chat.preview_with_usage(text("s1", "Hel", 0), usage.clone(), None);
    assert_eq!(first.last().unwrap()["usage"]["input"], 14);
    chat.translator.display = Some(models("qwen", "high").display);
    let more = chat.preview_with_usage(text("s1", "Hello", 0), usage.clone(), None);
    assert_eq!(more[0]["usage"]["input"], 14);
    assert_eq!(more[0]["usage"]["totalTokens"], 4473);

    // A client attaching after preferences changed still sees the
    // accounting of the model that actually started the stream.
    let mut late = Chat::new();
    late.translator.display = Some(models("qwen", "high").display);
    late.start();
    late.user("hi");
    let update = late.preview_with_usage(text("s2", "Hello", 0), usage, Some(true));
    let shown = &update.last().unwrap()["usage"];
    assert_eq!(shown["input"], 14);
    assert_eq!(shown["totalTokens"], 4473);
}
