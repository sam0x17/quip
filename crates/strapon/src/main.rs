use clap::{Args, Parser, Subcommand};
use std::{io::IsTerminal, path::PathBuf};
use strapon_runtime::{Client, EnvironmentStore, RuntimePaths};
use strapon_types::*;

mod print;

#[derive(Parser)]
#[command(
    version,
    about = "Local agent runtime (development build)",
    long_about = "Local coding agent with a persistent daemon. Open a terminal chat, resume an existing session, or use --print for a single response. The daemon must already be running; managed inference installation is still in development.",
    subcommand_precedence_over_arg = true
)]
struct Arguments {
    /// Override the persistent daemon and session state directory.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Override the global configuration directory.
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,
    /// Initial prompt for a new chat, or the prompt to submit in print mode.
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    /// Submit one prompt, print the final assistant answer, and exit.
    #[arg(short = 'p', long)]
    print: bool,
    /// Emit versioned JSONL records in print mode.
    #[arg(long)]
    json: bool,
    /// Open the cross-project session picker (alias for `resume`).
    #[arg(long, conflicts_with_all = ["continue_last", "session"])]
    resume: bool,
    /// Continue the most recent chat in the current directory.
    #[arg(long = "continue", conflicts_with_all = ["resume", "session"])]
    continue_last: bool,
    /// Attach to this session (alias for `resume ID`).
    #[arg(long, conflicts_with_all = ["resume", "continue_last"])]
    session: Option<SessionId>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Open the cross-project picker, or attach directly to a session.
    Resume { session: Option<SessionId> },
    /// Attach to the most recent chat in the current directory.
    Continue,
    /// Internal process handoff used after a durable tool start and PID binding.
    #[command(name = "__exec-gate", hide = true)]
    ExecGate,
    /// Run the foreground daemon; user-service installation comes in a later milestone.
    Daemon {
        #[command(subcommand)]
        command: DaemonAction,
    },
    /// Show the running daemon and its durable event cursor.
    Status,
    /// Manage persistent sessions.
    Session {
        #[command(subcommand)]
        command: SessionAction,
    },
    /// Inspect or control daemon-owned turns.
    Run {
        #[command(subcommand)]
        command: RunAction,
    },
    /// Read the append-only journal after a durable cursor.
    Events {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Proxy the versioned, newline-delimited local protocol on stdin/stdout.
    Rpc,
    /// Print this invocation's state and config directories.
    Path,
}

#[derive(Subcommand)]
enum DaemonAction {
    Run(DaemonRun),
}

#[derive(Args)]
struct DaemonRun {
    /// Full chat-completions URL. Omitting it starts a journal-only daemon.
    #[arg(long)]
    endpoint: Option<String>,
    /// Full tokenizer URL using the same model template as generation.
    #[arg(long, requires = "endpoint")]
    tokenizer_endpoint: Option<String>,
    /// Read the API key from this environment variable; never put its value in argv.
    #[arg(long, requires = "endpoint")]
    auth_env: Option<String>,
    /// Model name served by the configured Qwen-compatible endpoint.
    #[arg(long, default_value = "local-qwen4", requires = "endpoint")]
    model: String,
    /// Context capacity supported by this endpoint and hardware profile.
    #[arg(long, default_value_t = 1_048_576, requires = "endpoint")]
    context_tokens: u64,
    /// Maximum output tokens, including reasoning.
    #[arg(long, default_value_t = 32_768, requires = "endpoint")]
    output_tokens: u32,
}

#[derive(Subcommand)]
enum RunAction {
    Show {
        id: RunId,
    },
    List {
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        after: Option<RunId>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Request turn cancellation; the daemon waits for tool cleanup.
    Cancel {
        id: RunId,
        #[arg(long)]
        epoch: Option<u64>,
    },
    /// Resume a paused, blocked, or interrupted run after its blockers are resolved.
    Resume {
        id: RunId,
        #[arg(long)]
        epoch: Option<u64>,
    },
}

#[derive(Subcommand)]
enum SessionAction {
    New {
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        parent: Option<SessionId>,
    },
    List {
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    Show {
        id: SessionId,
    },
    Rename {
        id: SessionId,
        name: String,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Append a user message without starting inference.
    Append {
        id: SessionId,
        text: String,
    },
    /// Submit a prompt and return its durable run receipt without waiting for completion.
    Prompt {
        id: SessionId,
        text: String,
    },
    History {
        id: SessionId,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
}

fn main() {
    if let Err(error) = launch() {
        eprintln!("strapon: {error}");
        let code = error
            .downcast_ref::<print::PrintExitError>()
            .map_or(1, |error| i32::from(error.exit_code()));
        std::process::exit(code);
    }
}

fn launch() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = Arguments::parse();
    // The process gate must work without HOME or a daemon connection, and must
    // not start async worker threads before replacing its own process image.
    if matches!(arguments.command, Some(Action::ExecGate)) {
        strapon_tools::exec_shell_gate()?;
        return Ok(());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(arguments))
}

async fn run(arguments: Arguments) -> Result<(), Box<dyn std::error::Error>> {
    let chat = chat_target(&arguments)?;
    let paths = match (arguments.state_dir, arguments.config_dir) {
        (Some(state), Some(config)) => RuntimePaths::new(state, config)?,
        (state, config) => {
            let defaults = RuntimePaths::from_environment()?;
            RuntimePaths::new(
                state.unwrap_or(defaults.state),
                config.unwrap_or(defaults.config),
            )?
        }
    };
    if let Some(chat) = chat {
        return run_chat(
            paths,
            chat,
            arguments.prompt,
            arguments.print,
            arguments.json,
        )
        .await;
    }
    let action = arguments.command.expect("administrative subcommand");
    match action {
        Action::Resume { .. } | Action::Continue => unreachable!("chat handled above"),
        Action::ExecGate => unreachable!("exec gate is handled before runtime startup"),
        Action::Daemon {
            command: DaemonAction::Run(options),
        } => {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let shutdown = async move {
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            };
            if let Some(endpoint) = options.endpoint {
                let mut endpoint = strapon_models::EndpointConfig::new(&endpoint)?;
                if let Some(tokenizer) = options.tokenizer_endpoint {
                    endpoint = endpoint.with_tokenizer_endpoint(&tokenizer)?;
                }
                if let Some(key) = options.auth_env {
                    let value = std::env::var(&key).map_err(
                        |_| "the requested model authentication variable is absent or not UTF-8",
                    )?;
                    if value.is_empty() {
                        return Err("the requested model authentication variable is empty".into());
                    }
                    endpoint = endpoint.with_api_key(value);
                }
                let config = strapon_runtime::ExecutionConfig::qwen_with_endpoint(
                    endpoint,
                    &options.model,
                    std::env::current_exe()?,
                    options.context_tokens,
                    options.output_tokens,
                )?;
                strapon_runtime::serve_with_executor(paths, config, shutdown).await?;
            } else {
                strapon_runtime::serve(paths, shutdown).await?;
            }
        }
        Action::Path => println!(
            "{}",
            serde_json::json!({"state": paths.state, "config": paths.config})
        ),
        action => {
            let mut client = Client::connect(&paths).await?;
            let request = match action {
                Action::Status => ClientAction::Status,
                Action::Events { after, limit } => ClientAction::ReadEvents { after, limit },
                Action::Session { command } => session_action(command, &paths, &mut client).await?,
                Action::Run { command } => run_action(command, &mut client).await?,
                Action::Rpc => {
                    strapon_runtime::proxy_rpc(
                        &mut client,
                        &mut tokio::io::BufReader::new(tokio::io::stdin()),
                        &mut tokio::io::stdout(),
                    )
                    .await?;
                    return Ok(());
                }
                Action::Daemon { .. }
                | Action::Path
                | Action::ExecGate
                | Action::Resume { .. }
                | Action::Continue => unreachable!(),
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&client.request(request).await?)?
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatTarget {
    New,
    Resume(Option<SessionId>),
    Continue,
}

fn chat_target(arguments: &Arguments) -> Result<Option<ChatTarget>, Box<dyn std::error::Error>> {
    let alias = if arguments.resume {
        Some(ChatTarget::Resume(None))
    } else if arguments.continue_last {
        Some(ChatTarget::Continue)
    } else {
        arguments
            .session
            .map(|session| ChatTarget::Resume(Some(session)))
    };
    match &arguments.command {
        None => Ok(Some(alias.unwrap_or(ChatTarget::New))),
        Some(Action::Resume { session }) if alias.is_none() => {
            Ok(Some(ChatTarget::Resume(*session)))
        }
        Some(Action::Continue) if alias.is_none() => Ok(Some(ChatTarget::Continue)),
        Some(_) if alias.is_some() => Err("choose a chat alias or a subcommand, not both".into()),
        Some(_) if arguments.print || arguments.json || arguments.prompt.is_some() => {
            Err("prompt, --print, and --json apply to chat commands only".into())
        }
        Some(_) => Ok(None),
    }
}

async fn run_chat(
    paths: RuntimePaths,
    target: ChatTarget,
    explicit_prompt: Option<String>,
    print_requested: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let stdin_is_terminal = std::io::stdin().is_terminal();
    let print_mode =
        print_requested || json || !stdin_is_terminal || !std::io::stdout().is_terminal();
    if print_mode {
        let input = if stdin_is_terminal {
            String::new()
        } else {
            read_input(tokio::io::stdin()).await?
        };
        let prompt = combine_prompt(explicit_prompt, input)?;
        let selection = match target {
            ChatTarget::New => print::SessionSelection::New {
                cwd: std::env::current_dir()?,
            },
            ChatTarget::Resume(Some(session)) => print::SessionSelection::Existing(session),
            ChatTarget::Resume(None) => {
                return Err(
                    "the session picker needs a terminal; use --session ID for print mode".into(),
                );
            }
            ChatTarget::Continue => print::SessionSelection::Continue {
                cwd: std::env::current_dir()?,
            },
        };
        return print::run(
            paths,
            print::PrintOptions {
                selection,
                prompt,
                json,
            },
        )
        .await;
    }
    let launch = match target {
        ChatTarget::New => strapon_tui::LaunchMode::New {
            cwd: std::env::current_dir()?,
            initial_prompt: explicit_prompt,
        },
        ChatTarget::Resume(session) => {
            if explicit_prompt.is_some() {
                return Err("enter a prompt after attaching, or use --print with --session".into());
            }
            strapon_tui::LaunchMode::Resume { session }
        }
        ChatTarget::Continue => {
            if explicit_prompt.is_some() {
                return Err("enter a prompt after attaching, or use --print --continue".into());
            }
            strapon_tui::LaunchMode::Continue {
                cwd: std::env::current_dir()?,
            }
        }
    };
    strapon_tui::run(paths, launch).await?;
    Ok(())
}

const MAX_INPUT_BYTES: usize = MAX_STORED_TEXT_BYTES;

async fn read_input(
    reader: impl tokio::io::AsyncRead + Unpin,
) -> Result<String, Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    reader
        .take((MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err("piped input exceeds 4 MiB; supply a file for the agent to read".into());
    }
    String::from_utf8(bytes)
        .map_err(|_| "piped input must be UTF-8; supply a file for binary content".into())
}

fn combine_prompt(
    explicit: Option<String>,
    input: String,
) -> Result<String, Box<dyn std::error::Error>> {
    let prompt = match (explicit, input.is_empty()) {
        // Pi prepends piped input without inserting an extra separator.
        (Some(prompt), false) => format!("{input}{prompt}"),
        (Some(prompt), true) => prompt,
        (None, _) => input,
    };
    if prompt.trim().is_empty() {
        return Err("print mode needs a prompt argument or UTF-8 input on stdin".into());
    }
    if prompt.len() > MAX_INPUT_BYTES {
        return Err("combined prompt exceeds 4 MiB; supply a file for the agent to read".into());
    }
    Ok(prompt)
}

async fn run_action(
    command: RunAction,
    client: &mut Client,
) -> Result<ClientAction, Box<dyn std::error::Error>> {
    Ok(match command {
        RunAction::Show { id } => ClientAction::GetRun { run_id: id },
        RunAction::List {
            session,
            after,
            limit,
        } => ClientAction::ListRuns {
            session_id: session,
            after,
            limit,
        },
        RunAction::Cancel { id, epoch } => {
            let epoch = run_epoch(client, id, epoch).await?;
            ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
                lease: RunLease { run_id: id, epoch },
            })))
        }
        RunAction::Resume { id, epoch } => {
            let expected_epoch = run_epoch(client, id, epoch).await?;
            ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                run_id: id,
                expected_epoch,
            })))
        }
    })
}

async fn run_epoch(
    client: &mut Client,
    id: RunId,
    epoch: Option<u64>,
) -> Result<u64, Box<dyn std::error::Error>> {
    if let Some(epoch) = epoch {
        return Ok(epoch);
    }
    let ServerResult::Run(run) = client.request(ClientAction::GetRun { run_id: id }).await? else {
        return Err("daemon returned the wrong result type".into());
    };
    Ok(run.epoch)
}

async fn get_session(
    client: &mut Client,
    id: SessionId,
) -> Result<Session, Box<dyn std::error::Error>> {
    match client
        .request(ClientAction::GetSession { session_id: id })
        .await?
    {
        ServerResult::Session(session) => Ok(session),
        _ => Err("daemon returned the wrong result type".into()),
    }
}

async fn session_action(
    command: SessionAction,
    paths: &RuntimePaths,
    client: &mut Client,
) -> Result<ClientAction, Box<dyn std::error::Error>> {
    let submit = matches!(&command, SessionAction::Prompt { .. });
    Ok(match command {
        SessionAction::New { name, cwd, parent } => {
            let cwd = std::fs::canonicalize(cwd.unwrap_or(std::env::current_dir()?))?;
            let environment = EnvironmentStore::open(&paths.state)?.capture_current()?;
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: parent,
                cwd: cwd
                    .to_str()
                    .ok_or("working directory must be UTF-8")?
                    .to_owned(),
                name,
                environment: Some(environment),
            })))
        }
        SessionAction::List { limit } => ClientAction::ListSessions { limit },
        SessionAction::Show { id } => ClientAction::GetSession { session_id: id },
        SessionAction::Rename { id, name, revision } => {
            let expected_revision = match revision {
                Some(revision) => revision,
                None => get_session(client, id).await?.metadata_revision,
            };
            ClientAction::Execute(Box::new(CommandRequest::new(Command::RenameSession {
                session_id: id,
                expected_revision,
                name,
            })))
        }
        SessionAction::Append { id, text } | SessionAction::Prompt { id, text } => {
            let session = get_session(client, id).await?;
            let ServerResult::Branch(branch) = client
                .request(ClientAction::GetBranch {
                    branch_id: session.active_branch,
                })
                .await?
            else {
                return Err("daemon returned the wrong result type".into());
            };
            if submit {
                ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id: id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, text),
                })))
            } else {
                ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
                    session_id: id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::User, text)),
                    lease: None,
                    consume_mail: None,
                })))
            }
        }
        SessionAction::History { id, limit } => ClientAction::ReadBranch {
            branch_id: get_session(client, id).await?.active_branch,
            before: None,
            limit,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_defaults_aliases_and_administrative_commands_are_unambiguous() {
        for (argv, expected) in [
            (vec!["strapon"], Some(ChatTarget::New)),
            (vec!["strapon", "fix the tests"], Some(ChatTarget::New)),
            (vec!["strapon", "resume"], Some(ChatTarget::Resume(None))),
            (vec!["strapon", "--resume"], Some(ChatTarget::Resume(None))),
            (vec!["strapon", "continue"], Some(ChatTarget::Continue)),
            (vec!["strapon", "--continue"], Some(ChatTarget::Continue)),
            (vec!["strapon", "status"], None),
            (vec!["strapon", "__exec-gate"], None),
            (
                vec!["strapon", "--print", "--", "status"],
                Some(ChatTarget::New),
            ),
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert_eq!(chat_target(&arguments).unwrap(), expected);
        }
        let session = SessionId::new();
        for argv in [
            vec!["strapon".to_owned(), "resume".into(), session.to_string()],
            vec![
                "strapon".to_owned(),
                "--session".into(),
                session.to_string(),
            ],
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert_eq!(
                chat_target(&arguments).unwrap(),
                Some(ChatTarget::Resume(Some(session)))
            );
        }
        for argv in [
            vec!["strapon", "--print", "status"],
            vec!["strapon", "--resume", "status"],
            vec!["strapon", "--continue", "resume"],
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert!(chat_target(&arguments).is_err());
        }
        assert!(Arguments::try_parse_from(["strapon", "--resume", "--continue"]).is_err());
    }

    #[tokio::test]
    async fn piped_input_preserves_order_and_rejects_invalid_or_oversized_bytes() {
        let input = read_input("data\n".as_bytes()).await.unwrap();
        assert_eq!(
            combine_prompt(Some("analyze this".into()), input).unwrap(),
            "data\nanalyze this"
        );
        assert_eq!(
            combine_prompt(None, "standalone".into()).unwrap(),
            "standalone"
        );
        assert!(combine_prompt(None, " \n".into()).is_err());
        assert!(read_input([0xff].as_slice()).await.is_err());
        let oversized = vec![b'x'; MAX_INPUT_BYTES + 1];
        assert!(read_input(oversized.as_slice()).await.is_err());
    }

    #[test]
    fn daemon_requires_an_explicit_endpoint_before_enabling_inference() {
        let arguments = Arguments::try_parse_from(["strapon", "daemon", "run"]).unwrap();
        let Some(Action::Daemon {
            command: DaemonAction::Run(options),
        }) = arguments.command
        else {
            panic!("expected daemon run");
        };
        assert!(options.endpoint.is_none());
        assert_eq!(options.context_tokens, 1_048_576);
        assert_eq!(options.output_tokens, 32_768);
        for option in [
            "--model",
            "--context-tokens",
            "--output-tokens",
            "--tokenizer-endpoint",
            "--auth-env",
        ] {
            assert!(
                Arguments::try_parse_from(["strapon", "daemon", "run", option, "42"]).is_err(),
                "{option} needs --endpoint"
            );
        }
    }

    #[test]
    fn explicit_profile_and_authentication_reference_parse() {
        let arguments = Arguments::try_parse_from([
            "strapon",
            "daemon",
            "run",
            "--endpoint",
            "http://127.0.0.1:8000/v1/chat/completions",
            "--model",
            "local-test",
            "--context-tokens",
            "8192",
            "--output-tokens",
            "1024",
            "--tokenizer-endpoint",
            "http://127.0.0.1:8000/v1/tokenize",
            "--auth-env",
            "STRAPON_TEST_API_KEY",
        ])
        .unwrap();
        let Some(Action::Daemon {
            command: DaemonAction::Run(options),
        }) = arguments.command
        else {
            panic!("expected daemon run");
        };
        assert_eq!(options.model, "local-test");
        assert_eq!(options.context_tokens, 8192);
        assert_eq!(options.output_tokens, 1024);
        assert!(options.tokenizer_endpoint.is_some());
        assert_eq!(options.auth_env.as_deref(), Some("STRAPON_TEST_API_KEY"));
    }

    #[test]
    fn run_commands_preserve_ids_and_pagination() {
        let run = RunId::new();
        let session = SessionId::new();
        let arguments = Arguments::try_parse_from([
            "strapon",
            "run",
            "list",
            "--session",
            &session.to_string(),
            "--after",
            &run.to_string(),
            "--limit",
            "7",
        ])
        .unwrap();
        let Some(Action::Run { command }) = arguments.command else {
            panic!("expected run command");
        };
        assert!(matches!(
            command,
            RunAction::List {
                session: Some(parsed_session),
                after: Some(parsed_run),
                limit: 7
            } if parsed_session == session && parsed_run == run
        ));
        for verb in ["show", "cancel"] {
            let arguments =
                Arguments::try_parse_from(["strapon", "run", verb, &run.to_string()]).unwrap();
            let Some(Action::Run { command }) = arguments.command else {
                panic!("expected run command");
            };
            match (verb, command) {
                ("show", RunAction::Show { id })
                | ("cancel", RunAction::Cancel { id, epoch: None }) => {
                    assert_eq!(id, run)
                }
                _ => panic!("wrong run action"),
            }
        }
        let arguments = Arguments::try_parse_from([
            "strapon",
            "run",
            "resume",
            &run.to_string(),
            "--epoch",
            "9",
        ])
        .unwrap();
        assert!(matches!(arguments.command, Some(Action::Run {
            command: RunAction::Resume { id, epoch: Some(9) }
        }) if id == run));
    }
}
