use super::*;
use quip_runtime::interchange_client::{
    EnvView, ExternalAgent, ForeignImportOptions, ForeignSource, commit_foreign_import,
    prepare_foreign_import, stage_foreign_import,
};

/// A synthetic Claude Code session that ends in a call with no result.
fn unanswered(cwd: &str) -> String {
    let lines = [
        json!({"role": "user", "content": "Delete the build cache."}),
        json!({"role": "assistant", "id": "msg_1", "model": "claude-test", "content": [
            {"type": "tool_use", "id": "toolu_09", "name": "Bash",
             "input": {"command": "rm -rf build-cache"}}]}),
    ];
    let mut out = String::new();
    for (index, message) in lines.iter().enumerate() {
        let line = json!({
            "type": message["role"],
            "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
            "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
            "sessionId": "5b0e8c1e-0000-4000-8000-000000000000",
            "cwd": cwd,
            "timestamp": format!("2026-12-01T10:0{index}:00.000Z"),
            "message": message,
        });
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out
}

#[tokio::test]
async fn an_imported_unanswered_call_is_never_run_by_the_next_turn() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let cwd = fixture.cwd.to_str().unwrap().to_owned();
    let transcript = fixture
        .cwd
        .join("5b0e8c1e-0000-4000-8000-000000000000.jsonl");
    fs::write(&transcript, unanswered(&cwd)).unwrap();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))])
        .unwrap();
    let options = ForeignImportOptions {
        agent: ExternalAgent::ClaudeCode,
        source: ForeignSource::Path(transcript),
        cwd: Some(fixture.cwd.clone()),
        use_recorded_cwd: false,
        fit: FitMode::Auto,
        policy: FitPolicy::default(),
    };
    let upload = prepare_foreign_import(
        &EnvView::from_vars(Vec::<(String, String)>::new()),
        &options,
        &fixture.cwd,
    )
    .unwrap();
    let preview = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap();
    assert!(!preview.read_only);
    let receipt = bounded(commit_foreign_import(
        &mut client,
        &preview,
        Some(environment),
    ))
    .await
    .unwrap();
    let session = receipt.session;

    let ServerResult::Branch(branch) = ask(
        &mut client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected branch");
    };
    let mut start = prompt(&session, branch.context_revision);
    let Command::BeginTurn { message, .. } = &mut start.command else {
        unreachable!()
    };
    *message = Message::text(Role::User, "What happened last time?");
    let run = receipt_run(&command(
        ask(&mut client, ClientAction::StartTurn(Box::new(start))).await,
    ));
    let (mut stream, body) = request(&listener).await;
    let messages = body["messages"].as_array().unwrap();
    let results: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(
        results.len(),
        1,
        "the imported call has its synthetic result"
    );
    assert_eq!(messages.last().unwrap()["role"], "user");
    reply(
        &mut stream,
        &(delta(json!({"content": "Nothing ran."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(
        invocations(&mut client, run.id).await.is_empty(),
        "no tool was prepared for the imported call"
    );
    drop(client);
    daemon.stop().await;
}

/// A Claude Code import is fitted to the custom prompt the next turn would
/// use, so a saved prompt changes the fit without a restart: a prompt that
/// leaves no room refuses the import, and clearing it lets the same import
/// fit. A saved reserve moves the trigger it is fitted below. A commit after
/// a save fits again rather than reusing its inspection. The chat has the
/// shipped 32,768-token context.
#[tokio::test]
async fn an_import_is_fitted_to_the_saved_custom_prompt() {
    use quip_runtime::{ServeOptions, Settings, SettingsBaseline, SettingsStore};

    let fixture = Fixture::new();
    let cwd = fixture.cwd.to_str().unwrap().to_owned();
    let transcript = fixture
        .cwd
        .join("5b0e8c1e-0000-4000-8000-000000000000.jsonl");
    fs::write(&transcript, unanswered(&cwd)).unwrap();
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let large = "Follow the house style. ".repeat(2_600);
    let startup = store
        .initialize(Settings {
            system_prompt: large.clone(),
            ..Settings::default()
        })
        .unwrap();
    let mut config = ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1/chat/completions",
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        32_768,
        4096,
    )
    .unwrap();
    config.custom_system_prompt = large.as_str().into();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution: Some(config),
            settings: Some(SettingsBaseline::new(
                store.clone(),
                Some(startup.clone()),
                startup.settings.clone(),
            )),
            ..ServeOptions::default()
        })
        .await;
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save([(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))])
        .unwrap();
    let upload = prepare_foreign_import(
        &EnvView::from_vars(Vec::<(String, String)>::new()),
        &ForeignImportOptions {
            agent: ExternalAgent::ClaudeCode,
            source: ForeignSource::Path(transcript),
            cwd: Some(fixture.cwd.clone()),
            use_recorded_cwd: false,
            fit: FitMode::Auto,
            policy: FitPolicy::default(),
        },
        &fixture.cwd,
    )
    .unwrap();
    let too_small = "the destination has 0 usable tokens";

    let error = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap_err();
    assert!(error.to_string().contains(too_small), "{error}");

    let mut settings = startup.settings.clone();
    settings.system_prompt.clear();
    let cleared = store.update(&startup.stamp, settings.clone()).unwrap();
    let preview = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap();
    let fit = preview.fit.as_ref().expect("an automatic fit");
    // Half of the usable tokens, which an import needs at least 8,192 of.
    assert!(fit.budget_tokens >= 4_096, "{fit:?}");

    // A 4,096-token reserve raises the trigger from 24,576 to 28,672 tokens,
    // and half the extra room goes to the budget.
    settings.context.reserve_tokens = Some(4_096);
    let reserved = store.update(&cleared.stamp, settings.clone()).unwrap();
    let wider = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap();
    assert_eq!(
        wider.fit.as_ref().expect("an automatic fit").budget_tokens,
        fit.budget_tokens + 2_048
    );

    settings.context.reserve_tokens = None;
    settings.system_prompt = large;
    store.update(&reserved.stamp, settings).unwrap();
    let error = bounded(commit_foreign_import(
        &mut client,
        &preview,
        Some(environment),
    ))
    .await
    .unwrap_err();
    assert!(error.to_string().contains(too_small), "{error}");
    let ServerResult::Sessions(sessions) =
        ask(&mut client, ClientAction::ListSessions { limit: 10 }).await
    else {
        panic!("expected sessions");
    };
    assert!(sessions.is_empty(), "nothing was imported: {sessions:?}");
    drop(client);
    daemon.stop().await;
}
