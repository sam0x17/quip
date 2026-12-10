//! A refused call names what it needed and the most deliberate restriction
//! that excluded it.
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
        [ContentBlock::Text { text }] => text.clone(),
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
            "Shell commands are turned off in Quip's agent permissions. The user can turn them \
             on at any time with /permissions or in /settings; bash then appears in your tool \
             list.",
        ),
        settings(
            NO_SPAWN,
            ("agent_spawn", json!({"objective": "Inspect the fixture."})),
            "spawn",
            "Starting sub-agents is turned off in Quip's agent permissions. The user can turn \
             it on at any time with /permissions or in /settings; agent_spawn then appears in \
             your tool list.",
        ),
        Case {
            external: Some(browser),
            ..settings(
                NO_BROWSER,
                (browser, json!({})),
                "browser",
                "Browser tools are turned off in Quip's agent permissions. The user can turn \
                 them on at any time with /permissions or in /settings; mcp__lightpanda__goto \
                 then appears in your tool list.",
            )
        },
        Case {
            external: Some(NOTE_TOOL),
            ..settings(
                NO_SHELL,
                (NOTE_TOOL, json!({})),
                "full_access",
                "MCP tools need full agent permissions in Quip settings. The user can turn them \
                 on with /permissions full.",
            )
        },
        Case {
            external: Some("ext__hello__greet"),
            ..settings(
                NO_SHELL,
                ("ext__hello__greet", json!({})),
                "full_access",
                "Extension tools need full agent permissions in Quip settings. The user can turn \
                 them on with /permissions full.",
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
            "This agent works in a read-only research workspace, so shell commands are not \
             available.",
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

/// A tool the chat does not have is refused without naming a permission.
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
