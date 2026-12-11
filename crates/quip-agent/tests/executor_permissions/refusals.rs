//! A refused call names what it needed and the most deliberate restriction
//! that excluded it, and is decided before it starts: it settles from
//! prepared, so a crash never leaves it started.
use super::*;

const NO_SPAWN: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::FULL
};

const READ_ONLY: AgentPermissions = AgentPermissions {
    files: AgentFileAccess::Read,
    shell: false,
    ..AgentPermissions::FULL
};

/// A chat with `cap` (none for a root chat in these tests), in a research
/// workspace when `research`, under a settings ceiling of `ceiling`.
fn refusal_fixture(
    model: &ScriptedModel,
    cap: Option<AgentPermissions>,
    research: bool,
    ceiling: AgentPermissions,
) -> (Fixture, Ceiling) {
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = cap;
    fixture.executor.research_workspace = research;
    let ceiling = Ceiling::install(&mut fixture, ceiling);
    (fixture, ceiling)
}

/// An external adapter offering `tool`, which these tests never let run.
fn external(fixture: &Fixture, tool: &str) -> Arc<Discovering> {
    Arc::new(Discovering::new(
        fixture,
        &Arc::new(InferenceProbe::default()),
        tool.into(),
        true,
    ))
}

/// Runs a turn whose model calls `name` once, after the settings narrowed
/// to `narrowed` while it wrote the call, when given, and then ends. Returns
/// the settled call and the request after it, which shows the refusal.
async fn refused(
    fixture: &Fixture,
    model: &mut ScriptedModel,
    (ceiling, narrowed): (&Ceiling, Option<AgentPermissions>),
    (name, arguments): (&str, Value),
) -> (ToolInvocation, Value) {
    let script = async {
        let (stream, _) = model.next().await;
        if let Some(narrowed) = narrowed {
            ceiling.set(narrowed);
        }
        respond(
            stream,
            "text/event-stream",
            &tool_reply("refused", name, arguments).bytes,
        )
        .await;
        let (stream, next) = model.next().await;
        say(stream, "Noted.").await;
        next
    };
    let (outcome, next) = tokio::time::timeout(Duration::from_secs(10), async {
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
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    let text = refusal_text(&tool);
    assert!(next["messages"].to_string().contains(&text), "{next}");
    (tool, next)
}

fn refusal_text(tool: &ToolInvocation) -> String {
    match tool.outcome.as_ref().unwrap().content.as_slice() {
        [ContentBlock::Text { text, .. }] => text.clone(),
        content => panic!("expected one text block: {content:?}"),
    }
}

fn denied(tool: &ToolInvocation) -> &Value {
    &tool.outcome.as_ref().unwrap().structured_content["permission_denied"]
}

/// Each source names its cause in the text the model reads and in the
/// call's structured content. Calls the settings refuse were written before
/// the settings narrowed; the others the model was never offered, as a
/// model may still call.
#[tokio::test]
async fn refusals_name_the_capability_and_its_source() {
    struct Case {
        cap: Option<AgentPermissions>,
        ceiling: AgentPermissions,
        narrowed: Option<AgentPermissions>,
        external: Option<&'static str>,
        call: (&'static str, Value),
        denied: Value,
        text: &'static str,
    }
    let settings = |narrowed, call, capability, text| Case {
        cap: Some(AgentPermissions::FULL),
        ceiling: AgentPermissions::FULL,
        narrowed: Some(narrowed),
        external: None,
        call,
        denied: json!({"capability": capability, "source": "settings"}),
        text,
    };
    let browser = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let browser: &'static str = browser.leak();
    let cases = [
        settings(
            NO_SHELL,
            ("bash", json!({"command": "touch ran"})),
            "shell",
            "Shell commands are turned off in Quip's agent permissions. The user can turn them on \
             at any time with /permissions or in /settings, under Agent permissions and \
             coordination; bash then appears in your tool list.",
        ),
        settings(
            READ_ONLY,
            ("bash", json!({"command": "touch ran"})),
            "shell",
            "Shell commands and file writes are turned off in Quip's agent permissions. The user \
             can turn them on at any time with /permissions or in /settings, under Agent \
             permissions and coordination; bash then appears in your tool list.",
        ),
        settings(
            NO_SPAWN,
            ("agent_spawn", json!({"objective": "Inspect the fixture."})),
            "spawn",
            "Starting sub-agents is turned off in Quip's agent permissions. The user can turn it \
             on at any time with /permissions or in /settings, under Agent permissions and \
             coordination; agent_spawn then appears in your tool list.",
        ),
        Case {
            external: Some(browser),
            ..settings(
                NO_BROWSER,
                (browser, json!({})),
                "browser",
                "Browser tools are turned off in Quip's agent permissions. The user can turn them \
                 on at any time with /permissions or in /settings, under Agent permissions and \
                 coordination; mcp__lightpanda__goto then appears in your tool list.",
            )
        },
        Case {
            external: Some(NOTE_TOOL),
            ..settings(
                NO_SHELL,
                (NOTE_TOOL, json!({})),
                "full_access",
                "MCP tools need full agent permissions in Quip settings. The user can allow \
                 everything with /permissions or in /settings, under Agent permissions and \
                 coordination.",
            )
        },
        Case {
            external: Some("ext__hello__greet"),
            ..settings(
                NO_SHELL,
                ("ext__hello__greet", json!({})),
                "full_access",
                "Extension tools need full agent permissions in Quip settings. The user can allow \
                 everything with /permissions or in /settings, under Agent permissions and \
                 coordination.",
            )
        },
        Case {
            cap: Some(NO_SHELL),
            narrowed: None,
            denied: json!({"capability": "shell", "source": "assignment"}),
            text: "Shell commands are outside the permissions your parent gave you. Ask your \
                   parent with agent_send if you need them.",
            ..settings(NO_SHELL, ("bash", json!({"command": "touch ran"})), "", "")
        },
    ];
    for case in cases {
        let mut model = ScriptedModel::start(false).await;
        let (mut fixture, ceiling) = refusal_fixture(&model, case.cap, false, case.ceiling);
        if let Some(tool) = case.external {
            let adapter = external(&fixture, tool);
            if tool.starts_with(LIGHTPANDA_TOOL_PREFIX) {
                fixture.executor.browser = Some(adapter);
            } else if tool.starts_with("mcp__") {
                fixture.executor.mcp = Some(adapter);
            } else {
                fixture.executor.extensions = Some(adapter);
            }
        }
        let (tool, _) = refused(
            &fixture,
            &mut model,
            (&ceiling, case.narrowed),
            (case.call.0, case.call.1),
        )
        .await;
        assert_eq!(refusal_text(&tool), case.text);
        assert_eq!(denied(&tool), &case.denied, "{}", case.call.0);
        assert!(!fixture.root.path().join("ran").exists());
    }
}

/// A research-workspace child under read-only settings is refused the shell
/// because of its workspace, and a child whose assignment and the settings
/// both exclude the shell because of its assignment: the most deliberate
/// cause, which no settings change lifts.
#[tokio::test]
async fn the_most_deliberate_restriction_names_a_refusal() {
    for (cap, research, source, text) in [
        (
            AgentPermissions::RESEARCH,
            true,
            "workspace",
            "This agent works in a read-only research workspace, so shell commands and file \
             writes are not available.",
        ),
        (
            NO_SHELL,
            false,
            "assignment",
            "Shell commands are outside the permissions your parent gave you. Ask your parent \
             with agent_send if you need them.",
        ),
    ] {
        let mut model = ScriptedModel::start(false).await;
        let ceiling = if research { READ_ONLY } else { NO_SHELL };
        let (fixture, ceiling) = refusal_fixture(&model, Some(cap), research, ceiling);
        let (tool, _) = refused(
            &fixture,
            &mut model,
            (&ceiling, None),
            ("bash", json!({"command": "touch ran"})),
        )
        .await;
        assert_eq!(refusal_text(&tool), text);
        assert_eq!(
            denied(&tool),
            &json!({"capability": "shell", "source": source})
        );
    }
}

/// While part of the settings file cannot be read, a refusal by the
/// settings says that a change allowing more waits, and on which keys: the
/// user may already have turned the shell on.
#[tokio::test]
async fn a_refusal_under_settings_read_in_part_says_a_widening_waits() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = refusal_fixture(
        &model,
        Some(AgentPermissions::FULL),
        false,
        AgentPermissions::FULL,
    );
    *ceiling.0.lock().unwrap() = executor::Ceiling::Limited {
        permissions: NO_SHELL,
        unread: "agents.permission is unknown".into(),
    };
    let (tool, _) = refused(
        &fixture,
        &mut model,
        (&ceiling, None),
        ("bash", json!({"command": "touch ran"})),
    )
    .await;
    assert_eq!(
        refusal_text(&tool),
        "Shell commands are turned off in Quip's agent permissions. The user can turn them on at \
         any time with /permissions or in /settings, under Agent permissions and coordination; \
         bash then appears in your tool list. Part of Quip's settings file cannot be read \
         (settings.toml: agents.permission is unknown), so a change that allows more waits until \
         the user fixes it; quip doctor shows the problem."
    );
    assert_eq!(
        denied(&tool),
        &json!({"capability": "shell", "source": "settings"})
    );
    assert!(!fixture.root.path().join("ran").exists());
}

/// A tool the chat does not have is refused before it starts, without
/// naming a permission.
#[tokio::test]
async fn a_tool_the_chat_does_not_have_is_refused_without_naming_a_permission() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = refusal_fixture(
        &model,
        Some(AgentPermissions::FULL),
        false,
        AgentPermissions::FULL,
    );
    let (tool, _) = refused(
        &fixture,
        &mut model,
        (&ceiling, None),
        (NOTE_TOOL, json!({})),
    )
    .await;
    assert_eq!(
        refusal_text(&tool),
        format!("Tool {NOTE_TOOL} is not available in this chat.")
    );
    assert_eq!(
        tool.outcome.unwrap().structured_content,
        json!({"not_started": true})
    );
}

/// Runs the next daemon's recovery just before a call settles, as a crash
/// there would leave the journal: the executor's lease is fenced, so
/// nothing it does after deciding the call commits.
struct CrashBeforeSettle {
    inner: Arc<MemoryJournal>,
    armed: AtomicBool,
}

impl Journal for CrashBeforeSettle {
    fn advance_input(
        &self,
        lease: RunLease,
        boundary: quip_store::InputBoundary,
    ) -> JournalFuture<'_, quip_store::InputAdvance> {
        self.inner.advance_input(lease, boundary)
    }

    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution> {
        if matches!(
            request.command,
            Command::SettleTool { .. } | Command::SettleToolAndAppend { .. }
        ) && self.armed.swap(false, Ordering::SeqCst)
        {
            let recovered = self.inner.store.lock().unwrap().recover_interrupted(2_000);
            assert_eq!(recovered.unwrap().len(), 1);
        }
        self.inner.execute_with_disposition(request)
    }

    fn get_session(&self, id: SessionId) -> JournalFuture<'_, Session> {
        self.inner.get_session(id)
    }

    fn get_branch(&self, id: BranchId) -> JournalFuture<'_, Branch> {
        self.inner.get_branch(id)
    }

    fn get_run(&self, id: RunId) -> JournalFuture<'_, Run> {
        self.inner.get_run(id)
    }

    fn get_tool(&self, id: ToolInvocationId) -> JournalFuture<'_, ToolInvocation> {
        self.inner.get_tool(id)
    }

    fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>> {
        self.inner.read_branch(id, before, limit)
    }

    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>> {
        self.inner.list_run_tools(id, after, limit)
    }
}

/// A call refused while still prepared settles from there. A crash after
/// the decision and before the settlement leaves it prepared, so recovery
/// interrupts the run instead of blocking it on an unknown outcome, and the
/// resumed run decides the call again and settles it without reconciliation.
#[tokio::test]
async fn a_crash_after_the_refusal_is_decided_leaves_the_call_prepared() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling) = refusal_fixture(
        &model,
        Some(AgentPermissions::FULL),
        false,
        AgentPermissions::FULL,
    );
    fixture.executor.journal = Arc::new(CrashBeforeSettle {
        inner: fixture.journal.clone(),
        armed: AtomicBool::new(true),
    });
    let script = async {
        let (stream, _) = model.next().await;
        ceiling.set(NO_SHELL);
        respond(
            stream,
            "text/event-stream",
            &tool_reply("refused", "bash", json!({"command": "touch ran"})).bytes,
        )
        .await;
    };
    let (crashed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert!(crashed.is_err(), "the crashed executor commits nothing");
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Prepared, "never started");
    let interrupted = fixture.saved_run();
    assert_eq!(interrupted.state, RunState::Interrupted);

    let resumed = {
        let mut store = fixture.journal.store.lock().unwrap();
        let receipt = store
            .execute(
                &CommandRequest::new(Command::ResumeRun {
                    run_id: interrupted.id,
                    expected_epoch: interrupted.epoch,
                }),
                3_000,
            )
            .expect("no outcome to reconcile");
        let CommandResult::Run(run) = receipt.result else {
            panic!("resume returns the run");
        };
        run
    };
    let script = async {
        let (stream, next) = model.next().await;
        say(stream, "Noted.").await;
        next
    };
    let (outcome, next) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(resumed.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(!tool_names(&next).contains("bash"));
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    assert!(tool.outcome.as_ref().unwrap().not_started());
    assert_eq!(
        denied(&tool),
        &json!({"capability": "shell", "source": "settings"})
    );
    assert!(!fixture.root.path().join("ran").exists());
}
