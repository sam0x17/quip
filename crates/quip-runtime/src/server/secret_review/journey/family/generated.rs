//! Exercise the real shell gate and journal. Assemble both canaries
//! only in the command so public tool arguments do not contain either.
use super::*;
use quip_types::secret_use::{ASK, CAPTURE, CLEAR, RUN, WAIT};

const GENERATE: &str = r"printf '%s%s\r\n' synthetic- value && printf '%s%s' X- Reflected >&2";
const USE: &str = r#"IFS= read -r line && [ "$line" = prefix:synthetic-'value' ] && printf '%s' "$line" && printf '%s%s' X- Reflected >&2"#;
pub(super) const SUCCESS: &str = "Command succeeded. Output withheld.";
const CLEARED: &str = "Secret cleared.";

// Match the provider's receipt against the exact invocation. In particular,
// denying a reference must happen before the gate binds a process to it.
pub(super) async fn check(
    client: &mut Client,
    step: &Step,
    run_id: RunId,
    name: &str,
    args: &Value,
    expected: &str,
) -> ToolInvocationId {
    let id = step.result(name, args, expected);
    journal(client, id, run_id, name, args, expected).await
}

pub(super) async fn journal(
    client: &mut Client,
    id: &str,
    run_id: RunId,
    name: &str,
    args: &Value,
    expected: &str,
) -> ToolInvocationId {
    let ServerResult::Tools(tools) = client
        .request(ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 16,
        })
        .await
        .unwrap()
    else {
        panic!("missing native command journal");
    };
    let mut matching = tools.iter().filter(|tool| tool.call_id == id);
    let tool = matching.next().expect("missing native command");
    assert!(matching.next().is_none());
    assert_eq!(tool.run_id, run_id);
    assert_eq!(tool.name, name);
    assert!(tool.arguments == *args);
    assert_eq!(tool.state, ToolState::Settled);
    assert_eq!(tool.effect, EffectKind::Mutating);
    let denied = matches!(expected, WITHDRAWN | DECLINED);
    assert_eq!(
        tool.process.is_some(),
        !denied && !matches!(name, CLEAR | ASK | WAIT)
    );
    assert!(tool.result_node_id.is_some());
    let outcome = tool.outcome.as_ref().unwrap();
    assert_eq!(outcome.is_error, denied);
    assert!(outcome.structured_content.is_null());
    assert!(outcome.content == [ContentBlock::text(expected)]);
    tool.id
}

pub(in super::super) async fn run(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    run_id: RunId,
    case: &str,
) {
    let first = Step::next(listener).await;
    assert!(!first.child);
    if case == "native-capture-error" {
        // The helper writes a usable value, then exits unsuccessfully.
        // The run must block without publishing even a reference to it.
        first
            .tool(
                "partial",
                CAPTURE,
                json!({"command":format!("{GENERATE}; exit 9")}),
            )
            .await;
        return;
    }
    let capture = json!({"command":GENERATE});
    first.tool("generate", CAPTURE, capture.clone()).await;
    let generated = Step::next(listener).await;
    let reference = Step::public_label(generated.receipt(CAPTURE, &capture).1);
    check(
        client,
        &generated,
        run_id,
        CAPTURE,
        &capture,
        reference.label(),
    )
    .await;
    let stdin = format!("prefix:{}\n", reference.label());
    if case == "native-run-error" {
        generated
            .tool(
                "partial",
                RUN,
                json!({"command":format!("{USE}; exit 9"), "stdin":stdin}),
            )
            .await;
        return;
    }
    assert_eq!(case, "native-generated");
    let use_args = json!({"command":USE, "stdin":stdin});
    let clear_args = json!({"reference":reference});
    generated.tool("consume", RUN, use_args.clone()).await;
    let used = Step::next(listener).await;
    check(client, &used, run_id, RUN, &use_args, SUCCESS).await;

    // A separate ordinary tool can encounter the value. It must retain
    // the public text and scrub the active value before writing its result.
    let probe = json!({"command":r"printf 'probe:%s%s\n' synthetic- value"});
    used.tool("echo", "bash", probe.clone()).await;
    let scrubbed = Step::next(listener).await;
    scrubbed.result("bash", &probe, "probe:<redacted>");

    // Hold the parent's next request while the child attempts both
    // operations. The parent must still be able to use its original value.
    scrubbed
        .tool(
            "assign",
            "agent_spawn",
            json!({
                "objective": format!("Check the public label {}.", reference.label()),
                "workspace":"worktree",
            }),
        )
        .await;
    let a = Step::next(listener).await;
    let b = Step::next(listener).await;
    assert_ne!(a.child, b.child);
    let (parent, child) = if a.child { (b, a) } else { (a, b) };
    child.includes(reference.label());
    let family = snapshot(client, root, &reference).await;
    let child_run = family.child.lease.run_id;
    // The original terminal refuses this request. The parent retains
    // its own value, and the child gets no authority to clear it.
    child.tool("foreign-use", RUN, use_args.clone()).await;
    let denied = Step::next(listener).await;
    assert!(denied.child);
    check(client, &denied, child_run, RUN, &use_args, DECLINED).await;
    denied
        .tool("foreign-clear", CLEAR, clear_args.clone())
        .await;
    let denied = Step::next(listener).await;
    assert!(denied.child);
    check(client, &denied, child_run, CLEAR, &clear_args, WITHDRAWN).await;

    parent.tool("again", RUN, use_args.clone()).await;
    let repeated = Step::next(listener).await;
    assert!(!repeated.child);
    check(client, &repeated, run_id, RUN, &use_args, SUCCESS).await;
    // Losing the last active filter mid-generation would correctly
    // withhold the child's answer. Finish that step before clearing.
    denied.done().await;
    completed(client, root, family.child.session, child_run).await;
    repeated.tool("clear", CLEAR, clear_args.clone()).await;
    let cleared = Step::next(listener).await;
    check(client, &cleared, run_id, CLEAR, &clear_args, CLEARED).await;
    cleared.tool("stale", RUN, use_args.clone()).await;
    let stale = Step::next(listener).await;
    check(client, &stale, run_id, RUN, &use_args, WITHDRAWN).await;
    stale.done().await;
    drain::root(listener, client, root).await;
}

// The final sentinel also checks that the typed fence's trailing newline
// survived. Assemble each canary only in the helper.
pub(in super::super) async fn typed(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    run_id: RunId,
) {
    let first = Step::next(listener).await;
    assert!(!first.child);
    let text = first.request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .to_string();
    let refs = Reference::occurrences(&text).unwrap();
    let [(_, inline), (_, fence)] = refs.as_slice() else {
        panic!("expected two typed labels")
    };
    let args = json!({
        "command":r#"IFS= read -r a && IFS= read -r b && IFS= read -r c && IFS= read -r d &&
            [ "$a" = synthetic-'value' ] && [ "$b" = fenced-'row-a' ] &&
            [ "$c" = fenced-'row-b' ] && [ "$d" = end ] && printf '%s\n' "$a" "$b" "$c""#,
        "stdin":format!("{}\n{}end\n", inline.label(), fence.label())
    });
    first.tool("typed", RUN, args.clone()).await;
    let used = Step::next(listener).await;
    Box::pin(check(client, &used, run_id, RUN, &args, SUCCESS)).await;
    used.done().await;

    // Keep the two provider turns out of the same debug future. Both
    // drive the full daemon and CLI on the test thread's normal stack.
    Box::pin(typed_again(listener, client, root, run_id, args, fence)).await;
}

async fn typed_again(
    listener: &TcpListener,
    client: &mut Client,
    root: SessionId,
    run_id: RunId,
    args: Value,
    fence: &Reference,
) {
    let second = Step::next(listener).await;
    second.includes("Use both again. Filter only");
    let other = second.reference();
    let ServerResult::ActiveRun(Some(current)) =
        Box::pin(client.request(ClientAction::GetActiveRun { session_id: root }))
            .await
            .unwrap()
    else {
        panic!("missing second native turn")
    };
    assert_ne!(current.id, run_id);
    let denied_args = json!({"command":"cat", "stdin":other});
    second.tool("filter-only", RUN, denied_args.clone()).await;
    let denied = Step::next(listener).await;
    Box::pin(check(
        client,
        &denied,
        current.id,
        RUN,
        &denied_args,
        WITHDRAWN,
    ))
    .await;
    denied.tool("reuse", RUN, args.clone()).await;
    let reused = Step::next(listener).await;
    Box::pin(check(client, &reused, current.id, RUN, &args, SUCCESS)).await;
    let clear = json!({"reference":fence});
    reused.tool("forget", CLEAR, clear.clone()).await;
    let cleared = Step::next(listener).await;
    Box::pin(check(client, &cleared, current.id, CLEAR, &clear, CLEARED)).await;
    cleared.tool("mixed-stale", RUN, args.clone()).await;
    let stale = Step::next(listener).await;
    Box::pin(check(client, &stale, current.id, RUN, &args, WITHDRAWN)).await;
    stale.done().await;
}

// Both turns originate at the same fullscreen editor. Track their public
// stages separately so a replay cannot stand in for a fresh decision.
const REUSE: &str = "Use both again.";
const CREATE: &str = "Generate a test value.";
const AGAIN: &str = "Use the generated value.";

// The PTY rejects even partial canaries. Assemble them only in the helper.
pub(super) fn editor_capture() -> Value {
    json!({"command":r"printf '%s%s%s\n' syn thetic- value && printf '%s%s' X- Reflected >&2"})
}

#[derive(Default)]
struct EditorTurn {
    stage: std::sync::OnceLock<secret_use::NativeBatch>,
    submitted: std::sync::OnceLock<()>,
    received: std::sync::OnceLock<()>,
}

#[derive(Default)]
pub(in super::super) struct EditorTraffic {
    origin: Option<&'static str>,
    asked: std::sync::OnceLock<secret_use::NativeAsk>,
    committed: std::sync::OnceLock<()>,
    first: EditorTurn,
    reuse: EditorTurn,
}

impl EditorTraffic {
    pub(in super::super) fn new(case: &str) -> Option<Self> {
        let origin = match case {
            "native-ask-reuse" => Some(ASK),
            "native-generated-reuse" => Some(CAPTURE),
            "native-editor" => None,
            _ => return None,
        };
        Some(Self {
            origin,
            ..Self::default()
        })
    }

    fn create_call(&self) -> (&'static str, Value) {
        match self.origin {
            Some(ASK) => (ASK, json!({})),
            Some(CAPTURE) => (CAPTURE, editor_capture()),
            _ => panic!("unexpected editor fixture"),
        }
    }

    fn followup(&self) -> &'static str {
        match self.origin {
            Some(ASK) => "Use the requested value.",
            Some(_) => AGAIN,
            None => REUSE,
        }
    }

    pub(in super::super) fn observe(&self, action: &secret_use::Exchange) {
        use secret_use::Exchange;
        match action {
            Exchange::StageNative { batch } => {
                assert!(batch.valid());
                let turn = if let Some(first) = self.first.stage.get() {
                    assert!(self.first.received.get().is_some());
                    assert!(batch.entries.is_empty(), "reuse must stage no new bodies");
                    assert_eq!(batch.attachment, first.attachment);
                    assert_eq!((batch.root, batch.branch), (first.root, first.branch));
                    assert!(batch.revision > first.revision);
                    assert_ne!(batch.command, first.command);
                    assert_ne!(batch.batch, first.batch);
                    assert_ne!(batch.prompt, first.prompt);
                    assert_ne!(batch.run, first.run);
                    &self.reuse
                } else {
                    assert_eq!(batch.revision, 0);
                    if self.origin.is_some() {
                        assert!(batch.entries.is_empty(), "generation must stage no bodies");
                    } else {
                        let [inline, fence] = batch.entries.as_slice() else {
                            panic!("expected two editor entries");
                        };
                        assert_eq!(inline.length as usize, "synthetic-value".len());
                        assert_eq!(fence.length as usize, "fenced-row-a\nfenced-row-b\n".len());
                    }
                    &self.first
                };
                assert!(
                    turn.stage.set(batch.as_ref().clone()).is_ok(),
                    "duplicate stage"
                );
                eprintln!(
                    "native-editor received stage entries={}",
                    batch.entries.len()
                );
            }
            Exchange::SubmitNative {
                attachment,
                batch,
                text,
            } => {
                let turn = if self.reuse.stage.get().is_some() {
                    &self.reuse
                } else {
                    &self.first
                };
                let stage = turn.stage.get().expect("submission without stage");
                assert_eq!((*attachment, *batch), (stage.attachment, stage.batch));
                assert!(stage.request(text.clone()).is_some());
                if stage.revision > 0 {
                    assert!(text == self.followup(), "unexpected reuse prompt");
                } else {
                    assert!(text == &self.projection(), "incorrect editor projection");
                }
                assert!(turn.submitted.set(()).is_ok(), "duplicate submission");
                eprintln!("native-editor received submission");
            }
            Exchange::AnswerAsk { ask, length } => {
                assert_eq!(self.origin, Some(ASK));
                assert_eq!(*length as usize, "synthetic-value".len());
                let stage = self.first.stage.get().unwrap();
                assert_eq!(ask.attachment, stage.attachment);
                assert!(ask.valid());
                assert_eq!(ask.actor.root, stage.root);
                assert_eq!(ask.actor.branch, stage.branch);
                assert_eq!(ask.actor.lease.run_id, stage.run);
                assert!(self.asked.set(*ask).is_ok());
            }
            Exchange::CommitAsk { ask } => {
                assert_eq!(Some(ask), self.asked.get());
                assert!(self.committed.set(()).is_ok());
            }
            Exchange::DeclineAsk { .. } => panic!("unexpected entry refusal"),
            Exchange::Protect { .. } => panic!("unexpected extra body"),
            _ => {}
        }
    }

    fn projection(&self) -> String {
        if self.origin.is_some() {
            return if self.origin == Some(ASK) {
                "Ask for a test value."
            } else {
                CREATE
            }
            .to_owned();
        }
        let entries = &self.first.stage.get().unwrap().entries;
        format!(
            "Use ✦ {} and {}.",
            entries[0].reference.label(),
            entries[1].reference.label()
        )
    }

    pub(in super::super) fn receipt(&self, receipt: &CommandOutcome) {
        for turn in [&self.first, &self.reuse] {
            if let Some(stage) = turn.stage.get()
                && stage.command == receipt.command_id
            {
                assert!(turn.submitted.get().is_some());
                assert!(matches!(&receipt.result, CommandResult::Run(run) if run.id == stage.run));
                assert!(turn.received.set(()).is_ok(), "duplicate receipt");
                eprintln!("native-editor encoded start receipt");
            }
        }
    }

    pub(in super::super) fn verify(&self, runs: &[Run], decoy: RunId) -> RunId {
        assert_eq!(runs.len(), 2);
        assert_eq!(self.asked.get().is_some(), self.origin == Some(ASK));
        assert_eq!(self.committed.get().is_some(), self.origin == Some(ASK));
        for turn in [&self.first, &self.reuse] {
            let stage = turn.stage.get().expect("missing stage");
            assert!(turn.received.get().is_some(), "missing start receipt");
            assert_ne!(stage.run, decoy, "the editor must create its own run");
            let run = runs
                .iter()
                .find(|run| run.id == stage.run)
                .expect("missing editor run");
            assert_eq!((run.session_id, run.branch_id), (stage.root, stage.branch));
            if stage.revision == 0 {
                assert_eq!(run.state, RunState::Completed);
            }
        }
        // The surrounding journey checks completion of the last turn.
        self.reuse.stage.get().unwrap().run
    }

    pub(in super::super) async fn verify_tools(&self, client: &mut Client, root: SessionId) {
        let first = self.origin.unwrap_or(RUN);
        for (turn, name) in [(&self.first, first), (&self.reuse, RUN)] {
            let run_id = turn.stage.get().unwrap().run;
            let ServerResult::Tools(rows) = client
                .request(ClientAction::ListRunTools {
                    run_id,
                    after: None,
                    limit: 2,
                })
                .await
                .unwrap()
            else {
                panic!("missing editor journal");
            };
            let [tool] = rows.as_slice() else {
                panic!("expected one command per turn");
            };
            assert_eq!((tool.session_id, tool.run_id), (root, run_id));
            assert_eq!(tool.name, name);
            assert_eq!(tool.state, ToolState::Settled);
        }
    }

    pub(in super::super) async fn answer(
        &self,
        listener: &TcpListener,
        client: &mut Client,
        root: SessionId,
        branch: BranchId,
    ) {
        // Let the PTY report its last visible cues if the UI stalls.
        // The surrounding journey bounds all four accepts.
        let mut captured: Option<Reference> = None;
        let first_answer = if self.origin.is_some() {
            "Value generated."
        } else {
            "Command checked."
        };
        for (turn, id, answer) in [
            (&self.first, "editor", first_answer),
            (&self.reuse, "reuse", "Reuse confirmed."),
        ] {
            let first = Step::read(listener.accept().await.unwrap().0).await;
            assert!(!first.child);
            let stage = turn.stage.get().expect("provider before stage");
            assert_eq!((stage.root, stage.branch), (root, branch));
            let messages = first.request["messages"].as_array().unwrap();
            let mut users = messages.iter().filter(|m| m["role"] == "user");
            let text = users.next().unwrap()["content"].to_string();
            let reuse = stage.revision > 0;
            if reuse {
                let followup = users.next().expect("missing reuse prompt")["content"].to_string();
                assert!(
                    followup.contains(self.followup())
                        && Reference::occurrences(&followup).unwrap().is_empty()
                );
                first.includes(first_answer);
            }
            assert!(users.next().is_none());
            assert!(
                text.contains(&self.projection()),
                "wrong provider projection"
            );
            let (name, args) = if self.origin.is_some() {
                assert!(Reference::occurrences(&text).unwrap().is_empty());
                if reuse {
                    let label = captured.as_ref().expect("missing generated ID");
                    // The model must get this same public ID from prior history.
                    // Neither user prompt contains an ID and neither stage
                    // transfers a body. Only the original connection can use it.
                    let (method, args) = self.create_call();
                    let previous = first.receipt(method, &args).1;
                    assert!(
                        Step::public_label(previous) == *label,
                        "generated ID changed"
                    );
                    (
                        RUN,
                        json!({
                            "command":r#"IFS= read -r line && [ "$line" = prefix:syn'the'tic-'value' ] &&
                                ! IFS= read -r more && [ -z "$more" ] && printf '%s' "$line""#,
                            "stdin": format!("prefix:{}\n", label.label())
                        }),
                    )
                } else {
                    self.create_call()
                }
            } else {
                (RUN, typed_input(&text))
            };
            if name == ASK {
                let tools = first.request["tools"].as_array().unwrap();
                assert_eq!(
                    tools
                        .iter()
                        .filter(|t| t["function"]["name"] == ASK)
                        .count(),
                    1
                );
            }
            first.tool(id, name, args.clone()).await;
            eprintln!("native-editor requested {id} command");
            let used = Step::read(listener.accept().await.unwrap().0).await;
            assert!(!used.child);
            let expected = if matches!(name, CAPTURE | ASK) {
                let reference = Step::public_label(used.receipt(name, &args).1);
                captured.insert(reference).label()
            } else {
                SUCCESS
            };
            Box::pin(check(client, &used, stage.run, name, &args, expected)).await;
            eprintln!("native-editor verified {id} receipt and journal");
            respond(used.stream, json!({"content":answer}), "stop").await;
            eprintln!("native-editor sent {id} answer");
        }
    }
}

fn typed_input(text: &str) -> Value {
    let refs = Reference::occurrences(text).unwrap();
    let [(_, inline), (_, fence)] = refs.as_slice() else {
        panic!("expected two editor labels")
    };
    // Both calls use the original IDs. The second must work without
    // another value in its prompt or any new staged bodies.
    // Never place either complete test value in public arguments.
    // Check the trailing newline via a sentinel, then require EOF.
    json!({
        "command":r#"IFS= read -r a && IFS= read -r b && IFS= read -r c && IFS= read -r d &&
                    [ "$a" = syn'the'tic-'value' ] && [ "$b" = fenced-'row-a' ] &&
                    [ "$c" = fenced-'row-b' ] && [ "$d" = end ] &&
                    ! IFS= read -r more && [ -z "$more" ] && printf '%s\n' "$a" "$b" "$c""#,
        "stdin": format!("{}\n{}end\n", inline.label(), fence.label())
    })
}
