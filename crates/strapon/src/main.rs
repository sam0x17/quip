use clap::{CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use strapon_runtime::{Client, EnvironmentStore, RuntimePaths};
use strapon_types::*;

#[derive(Parser)]
#[command(
    version,
    about = "Local agent runtime (development build)",
    long_about = "Development build of strapon's durable runtime. This milestone provides journal/daemon diagnostics; interactive inference is not implemented yet."
)]
struct Arguments {
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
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
    /// Inspect and exercise persistent sessions.
    Session {
        #[command(subcommand)]
        command: SessionAction,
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
    Run,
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
    Append {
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
        std::process::exit(1);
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
    let Some(action) = arguments.command else {
        Arguments::command().print_help()?;
        println!();
        return Ok(());
    };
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
    match action {
        Action::ExecGate => unreachable!("exec gate is handled before runtime startup"),
        Action::Daemon {
            command: DaemonAction::Run,
        } => {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            strapon_runtime::serve(paths, async move {
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            })
            .await?;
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
                Action::Rpc => {
                    strapon_runtime::proxy_rpc(
                        &mut client,
                        &mut tokio::io::BufReader::new(tokio::io::stdin()),
                        &mut tokio::io::stdout(),
                    )
                    .await?;
                    return Ok(());
                }
                Action::Daemon { .. } | Action::Path | Action::ExecGate => unreachable!(),
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&client.request(request).await?)?
            );
        }
    }
    Ok(())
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
        SessionAction::Append { id, text } => {
            let session = get_session(client, id).await?;
            let ServerResult::Branch(branch) = client
                .request(ClientAction::GetBranch {
                    branch_id: session.active_branch,
                })
                .await?
            else {
                return Err("daemon returned the wrong result type".into());
            };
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
        SessionAction::History { id, limit } => ClientAction::ReadBranch {
            branch_id: get_session(client, id).await?.active_branch,
            before: None,
            limit,
        },
    })
}
