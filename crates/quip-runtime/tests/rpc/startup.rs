use super::*;

/// Starts the RPC and returns its start error and whatever it wrote.
async fn start_failure(fixture: &Fixture, selection: RpcSelection) -> (RpcStartError, Vec<u8>) {
    let options = fixture.options(selection, PreparedSetup::default(), RpcTuning::default());
    start_failure_with(fixture, options).await
}

async fn start_failure_with(fixture: &Fixture, options: RpcOptions) -> (RpcStartError, Vec<u8>) {
    let (_stdin, rpc_stdin) = tokio::io::duplex(1024);
    let (rpc_stdout, mut stdout) = tokio::io::duplex(1024);
    let (_signals, receiver) = mpsc::channel(1);
    let error = bounded(serve_rpc(
        &fixture.paths,
        options,
        rpc_stdin,
        rpc_stdout,
        receiver,
    ))
    .await
    .unwrap_err();
    let mut written = Vec::new();
    bounded(stdout.read_to_end(&mut written)).await.unwrap();
    (error, written)
}

#[tokio::test]
async fn startup_binds_the_chat_it_selects_and_a_failed_start_writes_nothing() {
    let fixture = Fixture::new();
    let (error, written) = start_failure(&fixture, RpcSelection::Continue).await;
    assert!(
        matches!(error, RpcStartError::DaemonUnavailable(_)),
        "{error:?}"
    );
    assert!(written.is_empty());

    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let (error, written) = start_failure(&fixture, RpcSelection::Existing(SessionId::new())).await;
    assert!(matches!(error, RpcStartError::NotFound(_)), "{error:?}");
    assert!(written.is_empty());
    let mut options = fixture.options(
        RpcSelection::New { ephemeral: true },
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    options.cwd = fixture.cwd.join("missing");
    let (error, written) = start_failure_with(&fixture, options).await;
    assert!(
        matches!(&error, RpcStartError::Failed(message) if message.contains("missing")),
        "{error:?}"
    );
    assert!(written.is_empty());

    let older = fixture.session(&mut client, "older").await;
    let newer = fixture.session(&mut client, "newer").await;
    let options = fixture.options(
        RpcSelection::Continue,
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    assert_eq!(ready["session"]["id"], newer.id.to_string());
    assert_eq!(host.close().await, RpcExit::InputClosed);

    // The chat gets the process's flags before rpc_ready reports it.
    let setup = PreparedSetup {
        name: Some("named by flag".into()),
        ..PreparedSetup::default()
    };
    let options = fixture.options(
        RpcSelection::Existing(older.id),
        setup,
        RpcTuning::default(),
    );
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    assert_eq!(ready["session"]["name"], "named by flag");
    let exit = host.signal(RpcSignal::Terminate { exit_code: 143 }).await;
    assert_eq!(
        (exit, exit.code()),
        (RpcExit::Terminated { exit_code: 143 }, 143)
    );

    let options = fixture.options(
        RpcSelection::Existing(older.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, _) = fixture.rpc(options, 64 * 1024).await;
    let exit = host.signal(RpcSignal::Interrupt).await;
    assert_eq!((exit, exit.code()), (RpcExit::Interrupted, 130));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn continuing_where_no_saved_chat_exists_starts_a_saved_chat_there() {
    let fixture = Fixture::new();
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    // An ephemeral chat in the directory is not one to continue.
    let options = fixture.options(
        RpcSelection::New { ephemeral: true },
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    let ephemeral = ready["session"]["id"].clone();
    assert_eq!(host.close().await, RpcExit::InputClosed);

    let setup = PreparedSetup {
        name: Some("continued".into()),
        ..PreparedSetup::default()
    };
    let options = fixture.options(RpcSelection::Continue, setup, RpcTuning::default());
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    let started = ready["session"]["id"].clone();
    assert_ne!(started, ephemeral);
    assert_eq!(ready["session"]["ephemeral"], false, "{ready}");
    assert_eq!(ready["session"]["name"], "continued");
    assert_eq!(host.close().await, RpcExit::InputClosed);

    // The chat it started is saved, so the next continue binds it.
    let options = fixture.options(
        RpcSelection::Continue,
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    assert_eq!(ready["session"]["id"], started);
    assert_eq!(host.close().await, RpcExit::InputClosed);
    let session_id: SessionId = started.as_str().unwrap().parse().unwrap();
    let ServerResult::Session(session) = client
        .request(ClientAction::GetSession { session_id })
        .await
        .unwrap()
    else {
        panic!("expected the chat");
    };
    assert_eq!(
        std::fs::canonicalize(&session.cwd).unwrap(),
        std::fs::canonicalize(&fixture.cwd).unwrap()
    );
    drop(client);
    daemon.stop().await;
}

/// The chat's own saved tool selection, as the daemon reads it.
async fn saved_tools(client: &mut Client, session_id: SessionId) -> ToolFlagRecord {
    let ServerResult::ChatTools(state) =
        ask(client, ClientAction::GetChatTools { session_id }).await
    else {
        panic!("expected the chat's tool selection");
    };
    state.record
}

/// An existing chat opened without tool flags keeps its saved selection,
/// and one opened with them takes theirs in its place, as print mode's
/// chat does, with the name the flags give the chat the process starts with.
#[tokio::test]
async fn an_existing_chat_keeps_its_saved_tools_without_tool_flags_and_takes_theirs_with_them() {
    let fixture = Fixture::new();
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint, None).await;
    let chat = fixture.session(&mut client, "saved tools").await;
    let saved = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    let expected_revision = saved_tools(&mut client, chat.id).await.revision;
    ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::SetChatTools {
            session_id: chat.id,
            expected_revision,
            flags: saved.clone(),
        }))),
    )
    .await;
    let selected = saved_tools(&mut client, chat.id).await;
    assert_eq!(selected.flags, saved);

    let options = fixture.options(
        RpcSelection::Existing(chat.id),
        PreparedSetup::default(),
        RpcTuning::default(),
    );
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    assert_eq!(ready["session"]["id"], chat.id.to_string());
    assert_eq!(host.close().await, RpcExit::InputClosed);
    assert_eq!(
        saved_tools(&mut client, chat.id).await,
        selected,
        "without tool flags the saved selection stays as it was"
    );

    let flags = ToolFlags {
        exclude: vec!["bash".into()],
        ..ToolFlags::default()
    };
    let setup = PreparedSetup {
        tools: Some(flags.clone()),
        name: Some("renamed by flag".into()),
        ..PreparedSetup::default()
    };
    let options = fixture.options(RpcSelection::Existing(chat.id), setup, RpcTuning::default());
    let (host, ready) = fixture.rpc(options, 64 * 1024).await;
    assert_eq!(ready["session"]["id"], chat.id.to_string());
    assert_eq!(ready["session"]["name"], "renamed by flag");
    assert_eq!(host.close().await, RpcExit::InputClosed);
    let replaced = saved_tools(&mut client, chat.id).await;
    assert_eq!(replaced.flags, flags);
    assert!(replaced.revision > selected.revision, "{replaced:?}");
    drop(client);
    daemon.stop().await;
}
