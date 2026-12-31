use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use quip_runtime::chat_setup::{self, ChatSetup, PreparedSetup};
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths};
use quip_types::*;
use std::{
    io::IsTerminal,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

mod agent_cli;
mod antigravity;
mod argv;
mod asset_download;
mod capacity_view;
mod cargo_install;
mod chat_flags;
mod clean_cli;
mod companion;
mod completions;
mod connect_cli;
mod daemon_cli;
mod dashboard;
mod deliver_cli;
mod diagnostics;
mod doctor_cli;
mod engine_cli;
mod env_cli;
mod exit;
mod export_cli;
mod extension_cli;
mod external_cli;
#[cfg(test)]
mod fake_daemon;
mod goal_cli;
mod import_cli;
mod launch_resources;
mod launch_wait;
mod list_models;
mod mcp_cli;
mod media;
mod migration_cli;
mod model_cli;
mod print;
#[cfg(feature = "native-secrets")]
mod private_cli;
mod probe_cli;
mod provider_cli;
mod release_update;
mod reopen;
mod rpc_cli;
mod session_env_cli;
mod session_flags;
mod session_tools_cli;
mod settings_cli;
mod settings_tui;
mod setup_cli;
mod source_update;
mod theme_cli;
mod trust_cli;
mod update_cli;
mod utility_cli;

use chat_flags::ChatFlags;
use daemon_cli::DaemonAction;
use settings_cli::SettingsAction;

/// `<version> (<commit>)`: the release and the source commit this build
/// names, or `unknown` when it was built outside a Git checkout without
/// `QUIP_BUILD_COMMIT`. The doctor's `version` check prints the same. A test
/// build with fault points adds ` (fault-injection)`, so a fixture can refuse
/// a binary that would ignore its plan and the package rehearsal can prove the
/// installed one has none.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let version = quip_runtime::build_identity().version_text();
    if quip_types::fault::ENABLED {
        format!("{version} (fault-injection)")
    } else {
        version
    }
});

#[derive(Parser)]
#[command(
    name = "quip",
    version = VERSION.as_str(),
    about = "Local agent runtime (development build)",
    long_about = "Local coding agent with a persistent daemon. Open a terminal chat, resume an existing session, or use --print for a single response. Run quip setup on a supported Mac to install the model and start the daemon. On x86_64 Linux, quip setup --linux-candidate installs the experimental RTX 4090 profile. Use quip doctor to check the installation.",
    subcommand_precedence_over_arg = true
)]
struct Arguments {
    /// Override the persistent daemon and session state directory.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Override the global configuration directory.
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,
    /// Choose how chat uses the terminal screen. Without it, chat uses the
    /// saved ui.tui_mode setting, which defaults to fullscreen.
    #[arg(long, global = true, value_enum, overrides_with = "tui_mode")]
    tui_mode: Option<TuiMode>,
    /// Prompt and @file attachments for --print. Bare text shows help.
    #[arg(value_name = "PROMPT_OR_@FILE")]
    prompt: Vec<String>,
    // A repeated chat option is not an error: its last occurrence wins.
    /// Submit one prompt, print the final assistant answer, and exit.
    #[arg(short = 'p', long, overrides_with = "print")]
    print: bool,
    /// Emit versioned JSONL records in print mode.
    #[arg(long, overrides_with = "json")]
    json: bool,
    /// In print mode, report waits for the daemon or the model on stderr
    /// even when it is not a terminal. Chat accepts it and changes nothing
    /// yet.
    #[arg(long)]
    verbose: bool,
    /// Chat output format. RPC reads session commands from stdin.
    #[arg(long, value_enum, overrides_with = "mode")]
    mode: Option<ChatMode>,
    #[command(flatten)]
    selection: SelectionArgs,
    /// Export a Quip or version 3 session file to HTML and exit.
    #[arg(
        long,
        num_args = 1..=2,
        value_names = ["SESSION_FILE", "OUTPUT"],
        conflicts_with_all = ["ephemeral", "resume", "continue_last", "session", "fork", "session_id", "print", "json", "mode"]
    )]
    export: Option<Vec<PathBuf>>,
    #[command(flatten)]
    chat: ChatFlags,
    /// The version whose **Update now** started this process, which then
    /// does not offer an update. Every release must accept it, because the
    /// release before it passes it.
    #[arg(long, hide = true, value_name = "VERSION")]
    updated_from: Option<String>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ChatMode {
    Text,
    Json,
    Rpc,
}

#[derive(clap::Args, Default)]
struct SelectionArgs {
    /// Start a chat whose transcript lives only in daemon memory.
    #[arg(
        long,
        visible_alias = "no-session",
        overrides_with = "ephemeral",
        conflicts_with_all = ["resume", "continue_last", "session"]
    )]
    ephemeral: bool,
    /// Open the cross-project session picker (alias for `resume`).
    #[arg(
        short = 'r',
        long,
        overrides_with = "resume",
        conflicts_with_all = ["continue_last", "session"]
    )]
    resume: bool,
    /// Continue the most recent chat in the current directory.
    #[arg(
        short = 'c',
        long = "continue",
        overrides_with = "continue_last",
        conflicts_with_all = ["resume", "session"]
    )]
    continue_last: bool,
    /// Open a session by file path or full/partial ID
    #[arg(
        long,
        value_name = "PATH|ID",
        allow_hyphen_values = true,
        overrides_with = "session",
        conflicts_with_all = ["resume", "continue_last"]
    )]
    session: Option<String>,
}

impl SelectionArgs {
    fn target(&self) -> Option<ChatTarget> {
        if self.ephemeral {
            Some(ChatTarget::Ephemeral)
        } else if self.resume {
            Some(ChatTarget::Resume(None))
        } else if self.continue_last {
            Some(ChatTarget::Continue)
        } else {
            self.session.clone().map(ChatTarget::Session)
        }
    }
}

impl Arguments {
    fn bare_prompt(&self) -> bool {
        // Clap can also parse a subcommand after a free word. Never run
        // that command for a typo such as "quip please clean".
        !self.prompt.is_empty()
            && !self.print
            && self.mode.is_none()
            && !self.json
            && self.export.is_none()
            && self.selection.target().is_none()
            && self.chat.session_id.is_none()
            && self.chat.fork.is_none()
            && self.chat.list_models.is_none()
    }

    fn rpc(&self) -> bool {
        self.mode == Some(ChatMode::Rpc)
            || matches!(self.command, Some(Action::Rpc { raw_ipc: false, .. }))
    }

    fn selection(&self) -> &SelectionArgs {
        match &self.command {
            Some(Action::Rpc { selection, .. }) if selection.target().is_some() => selection,
            _ => &self.selection,
        }
    }

    /// The chat flags given before any subcommand, then those after `resume`
    /// or `continue`, which come later on the command line and so win.
    fn chat_flags(&self) -> ChatFlags {
        match &self.command {
            Some(
                Action::Resume { chat, .. } | Action::Continue { chat } | Action::Rpc { chat, .. },
            ) => self.chat.clone().then(chat.clone()),
            _ => self.chat.clone(),
        }
    }

    /// The errors of `--session` and `--fork`, which the reference CLI
    /// checks after the chat flags, the version and `--export`. The
    /// `resume` and `continue` subcommands count as `--resume` and
    /// `--continue`.
    fn session_diagnostics(&self) -> Vec<chat_setup::Diagnostic> {
        let selected = self.selection();
        let flags = self.chat_flags();
        session_flags::diagnostics(
            flags.fork.as_deref(),
            &session_flags::Choices {
                session: selected.session.as_deref(),
                session_id: flags.session_id.as_deref(),
                continue_last: selected.continue_last
                    || matches!(self.command, Some(Action::Continue { .. })),
                resume: selected.resume || matches!(self.command, Some(Action::Resume { .. })),
                ephemeral: selected.ephemeral,
            },
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ExportFormat {
    Html,
    Jsonl,
}

impl From<ExportFormat> for SessionExportFormat {
    fn from(format: ExportFormat) -> Self {
        match format {
            ExportFormat::Html => Self::Html,
            ExportFormat::Jsonl => Self::Jsonl,
        }
    }
}

/// A `.jsonl` destination selects JSONL, and anything else is HTML.
/// An explicit format wins; without a path the file is named after the chat.
fn export_destination(
    id: SessionId,
    path: Option<PathBuf>,
    format: Option<ExportFormat>,
) -> (PathBuf, SessionExportFormat) {
    let format = format.map(SessionExportFormat::from).unwrap_or_else(|| {
        path.as_deref()
            .map_or(SessionExportFormat::Html, SessionExportFormat::for_path)
    });
    let path = path.unwrap_or_else(|| {
        PathBuf::from(quip_runtime::default_export_name(&id.to_string(), format))
    });
    (path, format)
}

/// `quip --export FILE [OUT]` writes `quip-session-<file name>.html` by default.
fn offline_export_destination(input: &std::path::Path, output: Option<PathBuf>) -> PathBuf {
    output.unwrap_or_else(|| {
        let stem = input
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "export".into());
        PathBuf::from(quip_runtime::default_export_name(
            &stem,
            SessionExportFormat::Html,
        ))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum TuiMode {
    Fullscreen,
    Regular,
}

impl From<TuiMode> for quip_tui::TerminalMode {
    fn from(mode: TuiMode) -> Self {
        match mode {
            TuiMode::Fullscreen => Self::Fullscreen,
            TuiMode::Regular => Self::Regular,
        }
    }
}

#[derive(Subcommand)]
enum Action {
    /// Print shell completion instructions for model commands.
    Completions {
        #[arg(value_enum)]
        shell: completions::Shell,
    },
    /// Open a remote Quip chat over SSH, keeping this terminal and clipboard local.
    Connect(connect_cli::Options),
    /// Review private input in an installed local chat by exact name or full ID.
    #[cfg(feature = "native-secrets")]
    Private { chat: String },
    /// Resolve the remote endpoint and chat before starting a local terminal client.
    #[command(name = "__connect", hide = true)]
    ConnectEndpoint,
    /// Open the cross-project picker, or attach directly to a session.
    Resume {
        session: Option<SessionId>,
        #[command(flatten)]
        chat: ChatFlags,
    },
    /// Attach to the most recent chat in the current directory.
    Continue {
        #[command(flatten)]
        chat: ChatFlags,
    },
    /// Internal process handoff used after a durable tool start and PID binding.
    #[command(name = "__exec-gate", hide = true)]
    ExecGate,
    /// Read AppKit clipboard contents for the terminal client.
    #[cfg(target_os = "macos")]
    #[command(name = "__clipboard-read", hide = true)]
    ClipboardRead { name: Option<String> },
    /// Own the process group of an interactive shell until its daemon disconnects.
    #[command(name = "__shell-guard", hide = true)]
    ShellGuard,
    /// Append a detached shell job's output to its spool file.
    #[command(name = "__job-spool", hide = true)]
    JobSpool { limit: u64 },
    /// Run or manage the per-user daemon.
    Daemon {
        #[command(subcommand)]
        command: DaemonAction,
    },
    /// Enable and start the installed Quip service.
    Start,
    /// Stop the installed Quip service.
    Stop {
        /// Pause active work before stopping the service.
        #[arg(long)]
        force: bool,
    },
    /// Restart the installed Quip service.
    Restart {
        /// Pause active work before restarting the service.
        #[arg(long)]
        force: bool,
    },
    /// Inspect or control the daemon's inference engine.
    Engine {
        #[command(subcommand)]
        command: engine_cli::EngineAction,
    },
    /// Install and start managed inference on Apple Silicon or an NVIDIA RTX 4090.
    Setup(setup_cli::SetupArgs),
    /// Measure this host's model capacity, or plan it with --plan.
    #[command(after_long_help = probe_cli::AFTER_HELP)]
    Probe(probe_cli::ProbeArgs),
    /// List or select measured capacity plans for a resident model on this Mac.
    Capacity {
        #[command(subcommand)]
        command: probe_cli::plans::Command,
    },
    /// Inspect and update global settings.
    Settings {
        #[command(subcommand)]
        command: SettingsAction,
    },
    /// Manage Quip conversation import skills in other coding tools.
    Skills {
        #[command(subcommand)]
        command: companion::Skills,
    },
    /// Inspect and manage configured MCP servers.
    Mcp {
        #[command(subcommand)]
        command: mcp_cli::McpAction,
    },
    /// Inspect and manage configured native extensions.
    #[command(visible_alias = "extensions")]
    Extension {
        #[command(subcommand)]
        command: extension_cli::ExtensionAction,
    },
    /// Review and save which folders may start their project MCP servers and
    /// extensions and put their project skills first.
    Trust {
        #[command(subcommand)]
        command: trust_cli::TrustAction,
    },
    /// Check for updates and switch the installed CLI and daemon together.
    Update(update_cli::UpdateArgs),
    /// Remove cached update builds and managed oMLX inference data. Keep models and chats.
    Clean,
    /// Inspect the chats and settings of your previous setup before migration.
    Migration {
        #[command(subcommand)]
        command: migration_cli::MigrationAction,
    },
    /// Show installed models and available downloads, or manage a local model.
    #[command(visible_alias = "models")]
    Model {
        /// Print the model inventory as a single JSON object.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        command: Option<model_cli::ModelAction>,
    },
    /// Watch GPU use, running chats and agents. Redirect output for a JSON snapshot.
    Status {
        /// Print the daemon status once, even in a terminal.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the external model providers: Claude Code's configuration as Quip uses it.
    Provider {
        #[command(subcommand)]
        command: provider_cli::ProviderAction,
    },
    /// Check local configuration, service status, and startup prerequisites.
    Doctor {
        /// Print the diagnostic report as JSON.
        #[arg(long)]
        json: bool,
        /// Run `quip probe` with its defaults first, then the full report.
        #[arg(long)]
        probe: bool,
    },
    /// Check theme files for the terminal.
    Theme {
        #[command(subcommand)]
        command: theme_cli::ThemeAction,
    },
    /// Manage persistent sessions.
    Session {
        #[command(subcommand)]
        command: SessionAction,
    },
    /// Manage the private environment snapshots that chats run with.
    Env {
        #[command(subcommand)]
        command: env_cli::EnvAction,
    },
    /// Manage persistent goals in a session.
    Goal(goal_cli::GoalArgs),
    /// Manage coordinated agents and their mail.
    #[command(visible_alias = "agent")]
    Agents(agent_cli::AgentArgs),
    /// Deliver a message from outside Quip, read from stdin, to a chat as
    /// external mail.
    Deliver(deliver_cli::DeliverArgs),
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
    /// Serve a chat over newline-delimited JSON on stdin and stdout.
    Rpc {
        #[arg(long, hide = true)]
        raw_ipc: bool,
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        chat: ChatFlags,
        #[arg(value_name = "PROMPT_OR_@FILE")]
        prompt: Vec<String>,
    },
    /// Print this invocation's state and config directories.
    Path,
}

#[derive(Clone, Copy, ValueEnum)]
enum EffectOutcome {
    Succeeded,
    Failed,
}

#[derive(Subcommand)]
enum RunAction {
    /// List unresolved external effects: with --session, the chat's tool
    /// calls whose outcome is unknown; otherwise those of interrupted
    /// ephemeral chats.
    UncertainEffects {
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        after: Option<ToolInvocationId>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Record a verified outcome for a tool invocation whose outcome is
    /// unknown, in a chat or an ephemeral chat. Nothing resumes; the chat
    /// reads a quiet notice.
    ReconcileEffect {
        run_id: RunId,
        tool_id: ToolInvocationId,
        #[arg(value_enum)]
        outcome: EffectOutcome,
    },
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
    /// List the background jobs still running: long bash calls that moved
    /// to the background so their chat could read mail. With --kill, stop
    /// one; its chat hears that you killed it.
    Jobs {
        /// Only this chat's jobs.
        #[arg(long)]
        session: Option<SessionId>,
        /// The job to kill: its ID, or a unique start or end of it, such as
        /// the eight characters the terminal shows.
        #[arg(long, value_name = "JOB")]
        kill: Option<String>,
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
        /// List deleted (archived) chats instead, most recently deleted first.
        #[arg(long)]
        archived: bool,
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
    /// Delete a chat by archiving it with its delegated agent chats. Paused
    /// work is cancelled; the transcript stays restorable.
    Archive {
        id: SessionId,
        #[arg(long)]
        revision: Option<u64>,
        /// Print the command receipt as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restore a deleted (archived) chat and its delegated agent chats.
    Unarchive {
        id: SessionId,
        #[arg(long)]
        revision: Option<u64>,
        /// Print the command receipt as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Select an existing branch without starting a turn.
    SelectBranch {
        id: SessionId,
        branch: BranchId,
        #[arg(long)]
        revision: Option<Revision>,
    },
    /// List the active and inactive paths in one session.
    Tree {
        id: SessionId,
        #[arg(long)]
        after: Option<NodeId>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Attach the same session to an earlier or alternate tree entry.
    Navigate {
        id: SessionId,
        node: NodeId,
    },
    /// Copy the path before a user message into an independent session.
    Fork {
        id: SessionId,
        node: NodeId,
    },
    /// Copy the active path through its leaf into an independent session.
    Clone {
        id: SessionId,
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
    /// Write a chat to HTML (the active branch) or JSONL (every branch), or
    /// with `--to` as a new Claude Code session or Codex thread.
    #[command(after_long_help = export_cli::AFTER_HELP)]
    Export(export_cli::ExportArgs),
    /// Create a new chat from a Quip JSONL export, a version 3 session file, or
    /// a Claude Code, Codex or Antigravity CLI conversation (`--from`).
    #[command(after_long_help = import_cli::AFTER_HELP)]
    Import(import_cli::ImportArgs),
    /// List local Claude Code, Codex or Antigravity CLI conversations.
    External {
        #[command(subcommand)]
        command: external_cli::ExternalAction,
    },
    /// Bind a chat to this terminal's environment from its next turn, and
    /// optionally move it to another directory.
    #[command(after_long_help = session_env_cli::AFTER_HELP)]
    RefreshEnv(session_env_cli::RefreshEnvArgs),
    /// Show a chat's saved tool selection, or replace or clear it.
    #[command(after_long_help = session_tools_cli::AFTER_HELP)]
    Tools(session_tools_cli::ToolsArgs),
}

/// Errors can carry text from files and peers. Escape control characters other
/// than line breaks and tabs so they cannot drive the terminal.
fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() && !matches!(character, '\n' | '\t') {
                character.escape_default().collect()
            } else {
                character.to_string()
            }
        })
        .collect()
}

fn main() {
    install_tls_provider();
    if let Err(error) = launch() {
        if error.is::<doctor_cli::ChecksFailed>() || error.is::<theme_cli::ProblemsFound>() {
            std::process::exit(1);
        }
        // Argument diagnostics are printed as they are, without the `quip:` prefix.
        if let Some(diagnostics) = error.downcast_ref::<diagnostics::CliDiagnostics>() {
            diagnostics.print();
            std::process::exit(exit::code_for(error.as_ref()).code());
        }
        if let Some(end) = error.downcast_ref::<rpc_cli::End>() {
            std::process::exit(end.0.code());
        }
        // The probe command said how its run ended.
        if let Some(exit) = error.downcast_ref::<probe_cli::ProbeExit>() {
            std::process::exit(exit.0);
        }
        if let Some(failure) = error.downcast_ref::<diagnostics::Failure>() {
            failure.print();
            std::process::exit(exit::code_for(error.as_ref()).code());
        }
        eprintln!("quip: {}", terminal_safe(&error.to_string()));
        std::process::exit(exit::code_for(error.as_ref()).code());
    }
}

/// Make ring the process-default rustls provider. Quip's own clients name
/// their provider, but the Pirate Face fallback links librqbit, whose TLS
/// stack brings aws-lc-rs too. With both compiled in, rustls cannot choose a
/// default, so a dependency that builds a TLS configuration without naming a
/// provider would panic.
fn install_tls_provider() {
    // The provider Quip's own clients already name. rustls deprecates it only
    // because ring has no post-quantum key exchange.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    // Only fails when a provider is already installed, which is just as good.
    let _ = provider.install_default();
}

/// The state and config directories: the ones named, else the defaults.
fn runtime_paths(
    state: Option<PathBuf>,
    config: Option<PathBuf>,
) -> Result<RuntimePaths, Box<dyn std::error::Error>> {
    Ok(match (state, config) {
        (Some(state), Some(config)) => RuntimePaths::new(state, config)?,
        (state, config) => {
            let defaults = RuntimePaths::from_environment()?;
            RuntimePaths::new(
                state.unwrap_or(defaults.state),
                config.unwrap_or(defaults.config),
            )?
        }
    })
}

fn launch() -> Result<(), Box<dyn std::error::Error>> {
    // Only a locally verified replacement is asked this question. A
    // predecessor sees --version first and cannot open a chat.
    if std::env::args_os()
        .skip(1)
        .eq(["--version", connect_cli::PROTOCOL_FLAG])
    {
        println!("{}", quip_types::PROTOCOL_VERSION);
        return Ok(());
    }
    if std::env::args_os().skip(1).eq([reopen::FLAG]) {
        return reopen::resume();
    }
    let line = argv::normalize(std::env::args_os(), Arguments::command());
    let arguments = match Arguments::try_parse_from(&line.args) {
        Ok(arguments) if line.refused().is_empty() => arguments,
        parsed => {
            // A chat command line reports the options clap refused, and
            // those the normalizer refused before clap could misread them,
            // in the reference CLI's words, after its chat flags'
            // diagnostics, and exits 1. Its flags are checked before the
            // help or the version is printed too, and an error among them
            // exits 1 instead. Other command lines keep clap's error, or,
            // when clap read them, stop at the options the normalizer
            // refused.
            let found = chat_line_diagnostics(&line).or_else(|| {
                parsed
                    .is_ok()
                    .then(|| diagnostics::with_refused(Vec::new(), line.refused()))
            });
            if let Some(found) = found {
                diagnostics::report(found)?;
            }
            // Each refused option is an error, so only clap's error is left.
            parsed.unwrap_or_else(|error| error.exit())
        }
    };
    if arguments.bare_prompt() {
        diagnostics::report(arguments.chat.setup().1)?;
        Arguments::command().print_long_help()?;
        return Ok(());
    }
    if let Some(Action::Completions { shell }) = arguments.command {
        completions::run(shell)?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if let Some(Action::ClipboardRead { name }) = &arguments.command {
        quip_tui::write_macos_clipboard(name.as_deref())?;
        return Ok(());
    }
    // The process gate must work without HOME or a daemon connection, and must
    // not start async worker threads before replacing its own process image.
    if matches!(arguments.command, Some(Action::ExecGate)) {
        quip_tools::exec_shell_gate_with_path(utility_cli::shell_path)?;
        return Ok(());
    }
    if matches!(arguments.command, Some(Action::ShellGuard)) {
        quip_tools::run_shell_guard()?;
        return Ok(());
    }
    // A job's output outlives the daemon through this spooler, which needs
    // nothing else.
    if let Some(Action::JobSpool { limit }) = arguments.command {
        quip_tools::run_job_spool(limit)?;
        return Ok(());
    }
    // Test builds read their fault plan here, after the helpers above, which
    // must never act on one. Other builds read nothing.
    let role = match &arguments.command {
        Some(Action::Daemon {
            command: DaemonAction::Run(_) | DaemonAction::ServeManaged { .. },
        }) => quip_types::fault::Role::Daemon,
        _ => quip_types::fault::Role::Cli,
    };
    quip_types::fault::init_from_env(role)
        .map_err(|error| format!("{}: {error}", quip_types::fault::FAULTS_VARIABLE))?;
    if matches!(
        &arguments.command,
        Some(Action::Session {
            command: SessionAction::Export(export_cli::ExportArgs { to: Some(_), .. })
        })
    ) {
        export_cli::capture_local_offset();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let rpc = arguments.rpc();
    let result = runtime.block_on(run(arguments));
    // A credential command still running, such as a hung `apiKeyHelper`
    // whose request was dropped, holds a thread of the blocking pool, and
    // dropping the runtime waits for it: stop it first.
    quip_runtime::providers::stop_credential_commands();
    if rpc {
        // Tokio may have a blocking stdin read pending when the host
        // terminates RPC without closing its end of the pipe.
        runtime.shutdown_background();
    } else {
        drop(runtime);
    }
    result
}

/// The diagnostics of a chat command line clap refused, that holds an
/// option the normalizer refused, or that asks for the help or the version,
/// which clap answers as soon as it reads `--help` or `--version`. The
/// command line is read again with those as plain switches and without each
/// refused option, so every chat flag is checked wherever it stands, and
/// the refused options are reported after them. The session flags' errors
/// follow those when neither holds an error and the version was not asked
/// for, before any long option the command does not define, as the
/// reference CLI checks `--fork` only once the command line parsed. A
/// command line for another command, or one that still does not parse, has
/// none. A command line clap refuses for options it does not allow
/// together, such as `--session` and `--resume`, is read again without that
/// rule, keeping the options clap refuses for other reasons, and has
/// diagnostics only when it forks and they hold an error, which then names
/// those options as a command line that forks next to one of them does.
fn chat_line_diagnostics(line: &argv::Line) -> Option<Vec<chat_setup::Diagnostic>> {
    use clap::{Arg, ArgAction, FromArgMatches, builder::Resettable};
    let plain = |command: clap::Command| {
        command
            .disable_help_flag(true)
            .disable_version_flag(true)
            .arg(
                Arg::new("plain_help")
                    .short('h')
                    .long("help")
                    .action(ArgAction::SetTrue),
            )
            .arg(
                Arg::new("plain_version")
                    .short('V')
                    .long("version")
                    .action(ArgAction::SetTrue),
            )
    };
    let command = plain(Arguments::command())
        .mut_subcommand("resume", plain)
        .mut_subcommand("continue", plain)
        .mut_subcommand("rpc", plain);
    let (mut matches, refused, together) = match argv::read_leniently(line, command.clone()) {
        Some((matches, refused)) => (matches, refused, false),
        None => {
            let apart = ["ephemeral", "resume", "continue_last", "session"]
                .into_iter()
                .fold(command, |command, id| {
                    command.mut_arg(id, |arg| arg.conflicts_with(Resettable::Reset))
                });
            let (matches, refused) = argv::read_leniently(line, apart)?;
            (matches, refused, true)
        }
    };
    let asked = |matches: &clap::ArgMatches| {
        matches
            .try_get_one::<bool>("plain_version")
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false)
    };
    let version = asked(&matches) || matches.subcommand().is_some_and(|(_, sub)| asked(sub));
    let arguments = Arguments::from_arg_matches_mut(&mut matches).ok()?;
    if !matches!(
        arguments.command,
        None | Some(Action::Resume { .. } | Action::Continue { .. } | Action::Rpc { .. })
    ) {
        return None;
    }
    let found = diagnostics::with_refused_then(arguments.chat_flags().setup().1, refused, || {
        if version {
            Vec::new()
        } else {
            arguments.session_diagnostics()
        }
    });
    let stopped = found
        .iter()
        .any(|diagnostic| diagnostic.kind == chat_setup::DiagnosticKind::Error);
    if together && (arguments.chat_flags().fork.is_none() || !stopped) {
        return None;
    }
    Some(found)
}

async fn run(arguments: Arguments) -> Result<(), Box<dyn std::error::Error>> {
    // A chat needs the directory it starts in. It is checked before any flag
    // is read.
    if arguments.export.is_none() && matches!(chat_target(&arguments), Ok(Some(_))) {
        process_cwd()?;
    }
    // Argument diagnostics come first: an invalid --thinking level
    // is a warning and is ignored.
    let chat_flags = arguments.chat_flags();
    let (setup, flag_diagnostics) = chat_flags.setup();
    diagnostics::report(flag_diagnostics)?;
    if let Some(export) = &arguments.export {
        if arguments.command.is_some() || !arguments.prompt.is_empty() {
            return Err("--export takes a session file and an optional output path only".into());
        }
        // `~` and `file://` expand in both paths, and the output prints as given.
        let normalize = |path: &PathBuf| {
            path.to_str()
                .map_or_else(|| path.clone(), quip_runtime::normalize_path)
        };
        let input = normalize(&export[0]);
        let output = offline_export_destination(&input, export.get(1).map(normalize));
        // The upstream wording and exit status for `--export`.
        match tokio::task::spawn_blocking(move || {
            quip_runtime::render_session_file(&input, &output)
        })
        .await?
        {
            Ok(exported) => println!("Exported to: {}", exported.path.display()),
            Err(error) => {
                eprintln!("Error: {}", terminal_safe(&error.to_string()));
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    diagnostics::report(arguments.session_diagnostics())?;
    let chat = chat_target(&arguments)?;
    let rpc = arguments.rpc();
    let format = match (arguments.json, arguments.mode) {
        (true, Some(ChatMode::Json | ChatMode::Text)) => {
            return Err("choose --json or --mode, not both".into());
        }
        (true, _) => print::Format::Native,
        (_, Some(ChatMode::Json)) => print::Format::Session,
        _ => print::Format::Text,
    };
    if rpc && (arguments.print || arguments.json || chat_flags.list_models.is_some()) {
        return Err("RPC mode cannot be combined with --print, --json or --list-models".into());
    }
    if arguments.mode.is_some() && chat.is_none() {
        return Err("--mode applies to chat commands only".into());
    }
    if rpc {
        let more = match &arguments.command {
            Some(Action::Rpc { prompt, .. }) => prompt.as_slice(),
            _ => &[],
        };
        rpc_cli::check_prompt(arguments.prompt.iter().chain(more))?;
    }
    // A stdio tool server must start without a daemon or profile discovery.
    if let Some(Action::Mcp {
        command: mcp_cli::McpAction::Media(options),
    }) = &arguments.command
    {
        return media::serve(options).await;
    }
    if let Some(Action::Migration {
        command: migration_cli::MigrationAction::Inventory(source),
    }) = &arguments.command
    {
        return migration_cli::inventory(source);
    }
    // External sessions are local. Only interactive sessions need a receipt.
    if let Some(Action::Session {
        command: SessionAction::External { command },
    }) = &arguments.command
    {
        let listing = external_cli::run(command, || {
            runtime_paths(arguments.state_dir.clone(), arguments.config_dir.clone())
        });
        if matches!(
            command,
            external_cli::ExternalAction::List {
                from: external_cli::ExternalSource::Antigravity,
                ..
            }
        ) {
            return antigravity::interruptible(listing).await;
        }
        return listing.await;
    }
    if let Some(Action::Model { command, json }) = &arguments.command {
        if *json && command.is_some() {
            return Err(
                "For a model subcommand that supports --json, put the flag after the subcommand."
                    .into(),
            );
        }
        if let Some(command) = command
            && command.uses_service()
        {
            let paths = runtime_paths(arguments.state_dir, arguments.config_dir)?;
            return model_cli::jobs::run(&paths, command).await;
        }
        // `download` asks the service which job holds a model's lock it
        // cannot take, when the service's directories are known.
        let service = runtime_paths(arguments.state_dir, arguments.config_dir.clone()).ok();
        let config = match arguments.config_dir {
            Some(config) => config,
            None => RuntimePaths::from_environment()?.config,
        };
        return model_cli::run(&config, service.as_ref(), command.as_ref(), *json).await;
    }
    let paths = runtime_paths(arguments.state_dir, arguments.config_dir)?;
    // The models are listed before piped input is read or a chat opens, and
    // the command exits 0 even when a model flag is wrong.
    if let (Some(_), Some(search)) = (&chat, &chat_flags.list_models) {
        let print_mode = arguments.print || format != print::Format::Text;
        list_models::run(&paths, &setup, search.as_deref(), print_mode).await;
        return Ok(());
    }
    if let Some(Action::Setup(args)) = &arguments.command {
        setup_cli::preflight(&paths, args).await?;
    }
    if let Some(chat) = chat {
        let mut paths = paths;
        if chat_flags.resources != launch_resources::ResourceArgs::default() {
            paths.launch = chat_flags.resources.resolve(&process_cwd()?)?.into();
        }
        if chat_flags.session_id.is_some() {
            std::sync::Arc::make_mut(&mut paths.launch).exact_session = true;
        }
        if rpc {
            return rpc_cli::run(
                paths,
                chat,
                &setup,
                chat_flags.session_id.as_deref(),
                arguments.verbose,
            )
            .await;
        }
        return run_chat(
            paths,
            chat,
            &setup,
            &chat_flags,
            arguments.prompt,
            arguments.print,
            format,
            arguments.verbose,
            arguments.tui_mode.map(Into::into),
            arguments.updated_from.is_some(),
        )
        .await;
    }
    let action = arguments.command.expect("administrative subcommand");
    match action {
        Action::Resume { .. } | Action::Continue { .. } => unreachable!("chat handled above"),
        #[cfg(target_os = "macos")]
        Action::ClipboardRead { .. } => {
            unreachable!("clipboard read is handled before runtime startup")
        }
        Action::ExecGate | Action::ShellGuard | Action::JobSpool { .. } => {
            unreachable!("exec gate is handled before runtime startup")
        }
        Action::Connect(options) => {
            connect_cli::run(&paths, options, arguments.tui_mode.map(Into::into), None).await?
        }
        #[cfg(feature = "native-secrets")]
        Action::Private { chat } => private_cli::run(paths, &chat).await?,
        Action::ConnectEndpoint => connect_cli::endpoint(&paths).await?,
        Action::Daemon { command } => daemon_cli::run(paths, command).await?,
        Action::Start => daemon_cli::run(paths, DaemonAction::Start).await?,
        Action::Stop { force } => daemon_cli::run(paths, DaemonAction::Stop { force }).await?,
        Action::Restart { force } => {
            daemon_cli::run(paths, DaemonAction::Restart { force }).await?
        }
        Action::Engine { command } => engine_cli::run(paths, command).await?,
        Action::Doctor { json, probe } => {
            let probed = if probe {
                probe_cli::before_doctor(&paths, json).await
            } else {
                0
            };
            doctor_cli::run(&paths, json).await?;
            if probed != 0 {
                return Err(probe_cli::ProbeExit(probed).into());
            }
        }
        Action::Provider { command } => provider_cli::run(&paths, command).await?,
        Action::Setup(args) => setup_cli::run(paths, args).await?,
        Action::Probe(args) => probe_cli::run(&paths, &args).await?,
        Action::Capacity { command } => probe_cli::plans::run(&paths, command).await?,
        Action::Settings { command } => settings_cli::run(paths, command).await?,
        Action::Skills { command } => companion::run(&paths, command)?,
        Action::Mcp { command } => mcp_cli::run(paths, command).await?,
        Action::Extension { command } => extension_cli::run(paths, command).await?,
        Action::Trust { command } => trust_cli::run(paths, command).await?,
        Action::Update(options) => update_cli::run(paths, options).await?,
        Action::Completions { .. } => unreachable!("completed before runtime startup"),
        Action::Clean => clean_cli::run(&paths).await?,
        Action::Goal(options) => goal_cli::run(paths, options).await?,
        Action::Agents(options) => agent_cli::run(paths, options).await?,
        Action::Deliver(options) => deliver_cli::run(&paths, options).await?,
        Action::Migration { command } => migration_cli::run(paths, command).await?,
        Action::Env { command } => env_cli::run(&paths, command).await?,
        Action::Theme { command } => theme_cli::run(&paths, command)?,
        Action::Path => println!(
            "{}",
            serde_json::json!({"state": paths.state, "config": paths.config})
        ),
        Action::Session { command }
            if matches!(
                command,
                SessionAction::Archive { .. } | SessionAction::Unarchive { .. }
            ) =>
        {
            archive_session(&paths, command).await?
        }
        Action::Session {
            command: SessionAction::Export(args),
        } => export_cli::run(&paths, args).await?,
        Action::Status { json: false }
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() =>
        {
            dashboard::run(&paths).await?
        }
        Action::Status { json } => {
            let mut client = exit::connect(&paths).await?;
            let reply = client.request(ClientAction::Status).await?;
            let ServerResult::Status { daemon_pid, .. } = &reply else {
                return Err("unexpected response to status".into());
            };
            let mut status = serde_json::to_value(&reply)?;
            // These reads are optional. A timeout closes the stream, so
            // recover it for the next read without repeating the slow one.
            let models = model_cli::jobs::status_models(&mut client, &paths).await;
            reconnect_status(&paths, &mut client, *daemon_pid).await;
            let connected = !client.needs_reconnect();
            let capacity = capacity_line(&paths, &mut client).await;
            if connected {
                reconnect_status(&paths, &mut client, *daemon_pid).await;
            }
            let engine = engine_status(&mut client).await;
            if let Some(data) = status
                .get_mut("data")
                .and_then(serde_json::Value::as_object_mut)
            {
                if let Some(engine) = &engine {
                    let mut fields = serde_json::to_value(engine)?;
                    for key in [
                        "gpu_wait",
                        "gpus",
                        "next_gpus",
                        "gpu_switch_error",
                        "gpu_budgets",
                        "pool",
                    ] {
                        if let Some(value) = fields.get_mut(key) {
                            data.insert(key.into(), value.take());
                        }
                    }
                }
                if let Some(line) = &capacity {
                    data.insert("capacity".into(), line.clone().into());
                }
                if let Some(models) = &models {
                    data.insert("models".into(), models.value.clone());
                }
            }
            println!("{}", serde_json::to_string_pretty(&status)?);
            // The JSON stays parseable; a person at a terminal also sees
            // the lines.
            if !json && std::io::stderr().is_terminal() {
                if let Some(line) = capacity {
                    eprintln!("{line}");
                }
                if let Some(line) = engine.as_ref().and_then(capacity_view::engine_gpus) {
                    eprintln!("{line}");
                }
                for line in models.iter().flat_map(|models| &models.lines) {
                    eprintln!("{line}");
                }
            }
        }
        Action::Session {
            command: SessionAction::Import(args),
        } => {
            let acp = matches!(args.from, Some(external_cli::ExternalSource::Antigravity));
            let import = import_cli::run(&paths, args);
            if acp {
                antigravity::interruptible(import).await?;
            } else {
                import.await?;
            }
        }
        Action::Session {
            command: SessionAction::RefreshEnv(args),
        } => session_env_cli::run(&paths, args).await?,
        Action::Session {
            command: SessionAction::Tools(args),
        } => session_tools_cli::run(&paths, args).await?,
        action => {
            let mut client = exit::connect(&paths).await?;
            let request = match action {
                #[cfg(target_os = "macos")]
                Action::ClipboardRead { .. } => unreachable!("handled before runtime startup"),
                Action::Events { after, limit } => ClientAction::ReadEvents { after, limit },
                Action::Session { command } => session_action(command, &paths, &mut client).await?,
                Action::Run { command } => match run_action(command, &mut client).await? {
                    Some(request) => request,
                    None => return Ok(()),
                },
                Action::Rpc { .. } => {
                    quip_runtime::proxy_ipc(
                        &mut client,
                        &mut tokio::io::BufReader::new(tokio::io::stdin()),
                        &mut tokio::io::stdout(),
                    )
                    .await?;
                    return Ok(());
                }
                #[cfg(feature = "native-secrets")]
                Action::Private { .. } => unreachable!("private terminal handled above"),
                Action::Connect(_)
                | Action::ConnectEndpoint
                | Action::Daemon { .. }
                | Action::Status { .. }
                | Action::Start
                | Action::Stop { .. }
                | Action::Restart { .. }
                | Action::Engine { .. }
                | Action::Doctor { .. }
                | Action::Provider { .. }
                | Action::Setup(_)
                | Action::Probe(_)
                | Action::Capacity { .. }
                | Action::Settings { .. }
                | Action::Skills { .. }
                | Action::Mcp { .. }
                | Action::Extension { .. }
                | Action::Trust { .. }
                | Action::Completions { .. }
                | Action::Clean
                | Action::Update(_)
                | Action::Goal(_)
                | Action::Agents(_)
                | Action::Deliver(_)
                | Action::Migration { .. }
                | Action::Env { .. }
                | Action::Theme { .. }
                | Action::Model { .. }
                | Action::Path
                | Action::ExecGate
                | Action::ShellGuard
                | Action::JobSpool { .. }
                | Action::Resume { .. }
                | Action::Continue { .. } => unreachable!(),
            };
            // A prompt or resume waits while a capacity probe holds new turns.
            let result = print::request_past_probe(&mut client, request).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
    }
    Ok(())
}

/// How long `quip status` waits for the engine's status.
const ENGINE_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Why a model dispatch waits for the GPU. The daemon answers its own status
/// from the journal, so this asks the engine. A transition in progress, an
/// external backend or a daemon from before the GPU wait shows nothing.
async fn engine_gpu_wait(client: &mut Client) -> Option<String> {
    engine_status(client).await?.gpu_wait
}

/// On a lost stream only, check the replacement still serves the same daemon
/// before combining optional status fields. This must never start a daemon.
async fn reconnect_status(paths: &RuntimePaths, client: &mut Client, daemon_pid: u32) {
    if !client.needs_reconnect() {
        return;
    }
    let connect = async {
        let mut next = Client::connect(paths).await.ok()?;
        match next.request(ClientAction::Status).await.ok()? {
            ServerResult::Status {
                daemon_pid: pid, ..
            } if pid == daemon_pid => Some(next),
            _ => None,
        }
    };
    if let Ok(Some(next)) = tokio::time::timeout(ENGINE_STATUS_TIMEOUT, connect).await {
        *client = next;
    }
}

async fn engine_status(client: &mut Client) -> Option<EngineStatus> {
    let status = client.request(ClientAction::Engine(EngineCommand::Status));
    match tokio::time::timeout(ENGINE_STATUS_TIMEOUT, status).await {
        Ok(Ok(ServerResult::Engine(status))) => Some(status),
        _ => None,
    }
}

/// `quip status`'s capacity line: the daemon's capacity and running probe,
/// or what the saved settings and receipts give when the daemon does not
/// answer, as a daemon from before the capacity protocol does not.
async fn capacity_line(paths: &RuntimePaths, client: &mut Client) -> Option<String> {
    let request = client.request(ClientAction::Capacity(Box::new(CapacityCommand::Status)));
    let live = match tokio::time::timeout(ENGINE_STATUS_TIMEOUT, request).await {
        Ok(Ok(ServerResult::Capacity(status))) => Some(*status),
        _ => None,
    };
    capacity_view::status_from(live.as_ref(), || {
        quip_runtime::SettingsStore::open(&paths.config)
            .and_then(|store| store.load())
            .ok()
            .and_then(|snapshot| {
                capacity_view::CapacityView::read(&snapshot.settings, &paths.state, &paths.config)
            })
    })
}

/// This process's working directory. When it was removed, the error is
/// the upstream one, which `main` prints in red before exiting 1.
fn process_cwd() -> Result<PathBuf, Box<dyn std::error::Error>> {
    std::env::current_dir().map_err(|error| -> Box<dyn std::error::Error> {
        if error.kind() == std::io::ErrorKind::NotFound {
            Box::new(diagnostics::Failure::missing_process_cwd())
        } else {
            Box::new(error)
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ChatTarget {
    New,
    Ephemeral,
    Resume(Option<SessionId>),
    Continue,
    /// `--session`: a chat by its ID or the start of it, or a session file.
    Session(String),
    /// `--fork`: the same, copied into the current directory.
    Fork(String),
}

fn chat_target(arguments: &Arguments) -> Result<Option<ChatTarget>, Box<dyn std::error::Error>> {
    let alias = arguments.selection().target();
    match &arguments.command {
        Some(Action::Rpc {
            raw_ipc: true,
            chat,
            prompt,
            ..
        }) if !chat.is_empty() || !prompt.is_empty() => {
            Err("--raw-ipc does not accept chat flags or prompts".into())
        }
        Some(Action::Rpc {
            raw_ipc: false,
            selection,
            ..
        }) if arguments.selection.target().is_some() && selection.target().is_some() => {
            Err("choose one session for RPC mode".into())
        }
        Some(Action::Rpc { raw_ipc: false, .. })
            if arguments.mode.is_some_and(|mode| mode != ChatMode::Rpc) =>
        {
            Err("the rpc command requires RPC mode".into())
        }
        None | Some(Action::Rpc { raw_ipc: false, .. }) => {
            Ok(Some(match (alias, arguments.chat_flags().fork) {
                (None, Some(fork)) => ChatTarget::Fork(fork),
                (alias, _) => alias.unwrap_or(ChatTarget::New),
            }))
        }
        Some(Action::Resume { session, .. }) if alias.is_none() => {
            Ok(Some(ChatTarget::Resume(*session)))
        }
        Some(Action::Continue { .. }) if alias.is_none() => Ok(Some(ChatTarget::Continue)),
        #[cfg(feature = "native-secrets")]
        Some(Action::Private { chat }) if chat.trim().is_empty()
            || chat.contains(char::is_control)
            || arguments.tui_mode == Some(TuiMode::Regular)
            || arguments.updated_from.is_some()
            || arguments.verbose
            || arguments.mode.is_some() => {
            Err("Use quip private with one saved chat name or full ID in a local fullscreen terminal.".into())
        }
        Some(_) if alias.is_some() => Err("choose a chat alias or a subcommand, not both".into()),
        Some(_) if arguments.print || arguments.json || !arguments.prompt.is_empty() => {
            Err("prompt, --print, and --json apply to chat commands only".into())
        }
        Some(_) if !arguments.chat.is_empty() => {
            Err("chat flags apply to chat commands only".into())
        }
        Some(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_chat(
    paths: RuntimePaths,
    mut target: ChatTarget,
    setup: &ChatSetup,
    flags: &ChatFlags,
    arguments: Vec<String>,
    print_requested: bool,
    format: print::Format,
    verbose: bool,
    terminal_mode: Option<quip_tui::TerminalMode>,
    updated: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let stdin_is_terminal = std::io::stdin().is_terminal();
    let print_mode = print_requested
        || format != print::Format::Text
        || !stdin_is_terminal
        || !std::io::stdout().is_terminal();
    // The steps below that need the daemon before print mode or the
    // terminal connects wait through an update or restart as they do, and
    // say so as they do.
    let mut daemon = if print_mode {
        launch_wait::LaunchWait::print(format == print::Format::Native, verbose)
    } else {
        launch_wait::LaunchWait::terminal()
    };
    // The chat `--session` or `--fork` names is found before the model
    // flags resolve; it opens once the prompt is read. A terminal launch
    // waits for a running daemon's answers only as long as the terminal
    // would.
    let fork = matches!(target, ChatTarget::Fork(_));
    let lookup_wait = (!print_mode).then_some(session_flags::TERMINAL_WAIT);
    let named = match &target {
        ChatTarget::Session(value) | ChatTarget::Fork(value) => {
            Some(session_flags::find(&paths, value, &process_cwd()?, fork, lookup_wait).await?)
        }
        _ => None,
    };
    // The model flags resolve before any file, piped input or chat is read,
    // so a bad --model stops with its error before the terminal changes.
    let (mut chat_setup, warnings) = match prepare_chat_setup(&paths, setup, &mut daemon).await {
        Ok(prepared) => prepared,
        Err(error) => {
            // A resumed chat's missing stored directory stops the launch before
            // the model flags resolve.
            let resumed = match (&target, &named) {
                (ChatTarget::Resume(Some(session_id)), _) => Some(*session_id),
                (ChatTarget::Session(_), Some(named)) => named.chat().map(|chat| chat.id),
                _ => None,
            };
            if print_mode && let Some(session_id) = resumed {
                print::check_stored_directory(&paths, session_id).await?;
            }
            return Err(error);
        }
    };
    // Print mode writes the setup's warnings now, before anything else is
    // read, by dropping them; the terminal shows them after its first chat.
    let warnings = if print_mode {
        drop(warnings);
        None
    } else {
        Some(warnings)
    };
    let mut paths_to_read = Vec::new();
    let mut explicit = None;
    for argument in arguments {
        if let Some(path) = argument.strip_prefix('@').filter(|path| !path.is_empty()) {
            paths_to_read.push(PathBuf::from(path));
        } else if explicit.replace(argument).is_some() {
            return Err(
                "quote the initial prompt as one argument; list each @file separately".into(),
            );
        }
    }
    // Capture attachments before creating a session. Paths are never opened by the daemon.
    let cwd = process_cwd()?;
    // Print mode ignores the theme flags, which apply only to the terminal.
    let presentation = flags.presentation(&cwd);
    let mut content = tokio::task::spawn_blocking(move || {
        quip_runtime::prompt::UserPrompt::with_files(&paths_to_read, &cwd)
    })
    .await??;
    if let Some(text) = explicit {
        content.append_invocation(&text);
    }
    if content.text.len() > MAX_INPUT_BYTES {
        return Err("combined prompt exceeds 4 MiB; supply a file for the agent to read".into());
    }
    let explicit_prompt = (!content.text.is_empty()).then_some(content);
    if print_mode {
        let input = if stdin_is_terminal {
            String::new()
        } else {
            read_input(tokio::io::stdin()).await?
        };
        let mut prompt = explicit_prompt.unwrap_or_default();
        prompt.prepend_stdin(&input);
        if prompt.text.trim().is_empty() {
            return Err("print mode needs a prompt argument or UTF-8 input on stdin".into());
        }
        prompt.validate_ordinary_input()?;
        chat_setup.initial_id = session_flags::reserve(
            &paths,
            flags.session_id.as_deref(),
            &mut target,
            lookup_wait,
            &mut daemon,
        )
        .await?;
        let selection = match target {
            ChatTarget::New | ChatTarget::Ephemeral => print::SessionSelection::New {
                ephemeral: target == ChatTarget::Ephemeral,
                cwd: process_cwd()?,
            },
            ChatTarget::Resume(Some(session)) => print::SessionSelection::Existing(session),
            ChatTarget::Session(_) | ChatTarget::Fork(_) => print::SessionSelection::Existing(
                open_named(
                    &paths,
                    named,
                    fork,
                    chat_setup.initial_id,
                    lookup_wait,
                    &mut daemon,
                )
                .await?,
            ),
            ChatTarget::Resume(None) => {
                return Err(
                    "the session picker needs a terminal; use --session ID for print mode".into(),
                );
            }
            ChatTarget::Continue => print::SessionSelection::Continue {
                cwd: process_cwd()?,
            },
        };
        return print::run(
            paths,
            print::PrintOptions {
                selection,
                prompt,
                format,
                verbose,
                setup: chat_setup,
            },
        )
        .await;
    }
    // Capture the launcher identity before starting any update.
    let mut client = reopen::options(&paths, None);
    if !flags.offline {
        client.manual_update = Some(update_cli::manual::check(&paths, None));
    }
    // This also covers upgrades from builds without companion skills
    // and tools the user installed after Quip.
    companion::refresh(&paths);
    let _updates = (!flags.offline).then(|| update_cli::automatic::watch(&paths));
    if !flags.offline
        && let Some(code) = release_update::before_chat(&paths, updated).await
    {
        // The update prompt ends the process before the terminal starts, so
        // the warnings it would have shown print now, as `exit` drops nothing.
        drop(warnings);
        std::process::exit(code);
    }
    chat_setup.initial_id = session_flags::reserve(
        &paths,
        flags.session_id.as_deref(),
        &mut target,
        lookup_wait,
        &mut daemon,
    )
    .await?;
    let launch = match target {
        ChatTarget::New | ChatTarget::Ephemeral => quip_tui::LaunchMode::New {
            ephemeral: target == ChatTarget::Ephemeral,
            cwd: process_cwd()?,
            initial_prompt: explicit_prompt,
        },
        // The prompt goes to the chat once it is shown and the chat flags
        // have applied; with the picker, to the chat chosen there.
        ChatTarget::Resume(session) => quip_tui::LaunchMode::Resume {
            session,
            initial_prompt: explicit_prompt,
        },
        ChatTarget::Continue => quip_tui::LaunchMode::Continue {
            cwd: process_cwd()?,
            initial_prompt: explicit_prompt,
        },
        // Imported or copied only now, after an update prompt that may end
        // the process.
        ChatTarget::Session(_) | ChatTarget::Fork(_) => quip_tui::LaunchMode::Resume {
            session: Some(
                open_named(
                    &paths,
                    named,
                    fork,
                    chat_setup.initial_id,
                    lookup_wait,
                    &mut daemon,
                )
                .await?,
            ),
            initial_prompt: explicit_prompt,
        },
    };
    client.source = Some(Arc::new(settings_tui::SettingsSource));
    client.presentation = presentation;
    let outcome = client
        .open(
            paths.clone(),
            quip_tui::Launch {
                mode: launch,
                setup: chat_setup,
                warnings: warnings
                    .map(diagnostics::Deferred::take)
                    .unwrap_or_default(),
            },
            terminal_mode,
        )
        .await;
    reopen::finish(&paths, None, flags.offline, outcome)
}

/// Opens the chat `--session` or `--fork` named, found before the model
/// flags resolved: imported, copied into the current directory, or as it
/// is, waiting for the daemon as `daemon` says.
async fn open_named(
    paths: &RuntimePaths,
    named: Option<session_flags::Named>,
    fork: bool,
    destination: Option<SessionId>,
    lookup_wait: Option<std::time::Duration>,
    daemon: &mut launch_wait::LaunchWait,
) -> Result<SessionId, Box<dyn std::error::Error>> {
    let named = named.ok_or("no chat was named")?;
    session_flags::open(
        paths,
        named,
        fork,
        destination,
        &process_cwd()?,
        lookup_wait,
        daemon,
    )
    .await
}

/// A launch the chat refused prints a red error and exits 1.
fn chat_error(error: quip_tui::TuiError) -> Box<dyn std::error::Error> {
    match error {
        quip_tui::TuiError::Failure(message) => Box::new(diagnostics::Failure::new(message)),
        error => Box::new(error),
    }
}

/// How long a client waits for the daemon's model catalog.
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The daemon's model catalog, read again from the daemon that starts next
/// when the one that answered goes away or drains to stop.
async fn read_catalog(
    paths: &RuntimePaths,
    daemon: &mut launch_wait::LaunchWait,
) -> Result<ChatModelCatalog, Box<dyn std::error::Error>> {
    let mut client = daemon.connect(paths).await?;
    loop {
        let Ok(read) =
            tokio::time::timeout(CATALOG_TIMEOUT, chat_setup::catalog(&mut client)).await
        else {
            return Err(daemon.stop("the daemon did not list its models in time".into()));
        };
        match read {
            Ok(catalog) => {
                daemon.done()?;
                return Ok(catalog);
            }
            Err(error) if launch_wait::is_outage(&error) => {
                client = daemon.recover(paths, error).await?;
            }
            Err(error) => return Err(daemon.stop(error.into())),
        }
    }
}

/// Resolves `--provider`, `--model`, `--thinking` and `--models` once for
/// the process, before a session opens. Only a named model or a model scope
/// needs the daemon's catalog, for which `daemon` waits through an update
/// or restart. Errors print in red and exit 1. Warnings, such as a model
/// pattern's, wait for the client that opens the chat.
async fn prepare_chat_setup(
    paths: &RuntimePaths,
    setup: &ChatSetup,
    daemon: &mut launch_wait::LaunchWait,
) -> Result<(PreparedSetup, diagnostics::Deferred), Box<dyn std::error::Error>> {
    let (prepared, diagnostics) = if setup.needs_catalog() {
        let catalog = read_catalog(paths, daemon).await?;
        // A new chat here resolves Claude and Codex with this environment,
        // so the flags see the rows it will list (EP §6.1).
        let claude = provider_cli::flags_claude(paths);
        let codex = provider_cli::flags_codex(paths);
        let catalog = provider_cli::with_providers(catalog, claude.as_ref(), codex.as_ref());
        let setup = ChatSetup {
            models: provider_cli::resolve_aliases(&setup.models, claude.as_ref()),
            ..setup.clone()
        };
        chat_setup::resolve(&setup, &catalog)
    } else {
        chat_setup::resolve(setup, &ChatModelCatalog::default())
    };
    Ok((prepared, diagnostics::defer(diagnostics)?))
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

/// The request a run subcommand sends, or None when it printed its result.
async fn run_action(
    command: RunAction,
    client: &mut Client,
) -> Result<Option<ClientAction>, Box<dyn std::error::Error>> {
    Ok(Some(match command {
        RunAction::UncertainEffects {
            session: Some(session),
            ..
        } => {
            use quip_tools::process::{Liveness, ProcessInspector, SystemInspector};

            // A process observation is local to this query. It never settles
            // the effect or changes the journal's recorded identity.
            #[derive(serde::Serialize)]
            struct UncertainEffect {
                #[serde(flatten)]
                tool: ToolInvocation,
                process_state: Option<&'static str>,
            }

            let inspector = SystemInspector::default();
            let unknown: Vec<_> = client
                .unknown_tools(session)
                .await?
                .into_iter()
                .map(|tool| {
                    let process_state =
                        tool.process
                            .as_ref()
                            .map(|process| match inspector.liveness(process) {
                                Liveness::Running => "running",
                                Liveness::Exited => "exited",
                                Liveness::Reused => "reused",
                                Liveness::Rebooted => "rebooted",
                                Liveness::Unknown(_) => "unknown",
                            });
                    UncertainEffect {
                        tool,
                        process_state,
                    }
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&unknown)?);
            return Ok(None);
        }
        RunAction::UncertainEffects {
            session: None,
            after,
            limit,
        } => ClientAction::ListUncertainEphemeralEffects { after, limit },
        RunAction::ReconcileEffect {
            run_id,
            tool_id,
            outcome,
        } => {
            let succeeded = matches!(outcome, EffectOutcome::Succeeded);
            // A chat's tool call is in the journal; an ephemeral chat's is not.
            match client.request(ClientAction::GetTool { tool_id }).await {
                Ok(ServerResult::Tool(tool)) if tool.run_id == run_id => {
                    let receipt = client.reconcile_tool(tool_id, succeeded).await?;
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                    return Ok(None);
                }
                Ok(ServerResult::Tool(_)) => {
                    return Err(format!("{tool_id} belongs to another run").into());
                }
                Ok(_) | Err(RuntimeError::Remote(_)) => {}
                Err(error) => return Err(error.into()),
            }
            ClientAction::ReconcileEphemeralEffect {
                run_id,
                tool_id,
                is_error: !succeeded,
            }
        }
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
        RunAction::Jobs {
            session,
            kill: None,
        } => ClientAction::ListJobs {
            session_id: session,
        },
        RunAction::Jobs {
            session,
            kill: Some(job),
        } => ClientAction::KillJob {
            job_id: running_job(client, session, &job).await?,
        },
    }))
}

/// The running job `word` names: its whole ID, or a unique start or end of
/// it.
async fn running_job(
    client: &mut Client,
    session_id: Option<SessionId>,
    word: &str,
) -> Result<JobId, Box<dyn std::error::Error>> {
    // KillJob carries only an ID. With --session, check membership even
    // for a full ID. Keep direct, unscoped lookups independent of ListJobs.
    let full = word.parse::<JobId>().ok();
    if let (None, Some(id)) = (session_id, full) {
        return Ok(id);
    }
    let ServerResult::Jobs(jobs) = client
        .request(ClientAction::ListJobs { session_id })
        .await?
    else {
        return Err("daemon returned the wrong result type".into());
    };
    let word = word.to_lowercase();
    let named = jobs
        .iter()
        .filter(|job| session_id.is_none_or(|session| job.session_id == session))
        .filter(|job| {
            if let Some(id) = full {
                return job.id == id;
            }
            let id = job.id.to_string();
            !word.is_empty() && (id.starts_with(&word) || id.ends_with(&word))
        })
        .collect::<Vec<_>>();
    match named.as_slice() {
        [job] => Ok(job.id),
        [] => Err(format!("no running background job is {word}; quip run jobs lists them").into()),
        _ => Err(format!("{word} names several running jobs; give more of its ID").into()),
    }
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

async fn session_revision(
    client: &mut Client,
    id: SessionId,
    revision: Option<Revision>,
) -> Result<Revision, Box<dyn std::error::Error>> {
    Ok(match revision {
        Some(revision) => revision,
        None => get_session(client, id).await?.metadata_revision,
    })
}

/// Archive or restore a chat, printing a sentence unless `--json` asks for
/// the receipt that neighboring session commands print.
async fn archive_session(
    paths: &RuntimePaths,
    command: SessionAction,
) -> Result<(), Box<dyn std::error::Error>> {
    let (json, restore) = match &command {
        SessionAction::Archive { json, .. } => (*json, false),
        SessionAction::Unarchive { json, .. } => (*json, true),
        _ => return Err("expected an archive or unarchive command".into()),
    };
    let mut client = exit::connect(paths).await?;
    let request = session_action(command, paths, &mut client).await?;
    let result = client.request(request).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }
    let ServerResult::Command(outcome) = result else {
        return Err("daemon returned the wrong result type".into());
    };
    let CommandResult::Session(session) = outcome.result else {
        return Err("daemon returned the wrong result type".into());
    };
    println!("{}", archive_summary(&session, restore));
    Ok(())
}

fn archive_summary(session: &Session, restore: bool) -> String {
    let name = session.name.trim();
    let name = if name.is_empty() {
        "Untitled chat"
    } else {
        name
    };
    let id = session.id;
    if restore {
        format!("Restored chat {name} ({id}).")
    } else {
        format!("Deleted chat {name} ({id}). Restore it with quip session unarchive {id}.")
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
                tools: None,
            })))
        }
        SessionAction::List {
            limit,
            archived: false,
        } => ClientAction::ListSessions { limit },
        SessionAction::List {
            limit,
            archived: true,
        } => ClientAction::ListArchivedSessions {
            before: None,
            limit,
        },
        SessionAction::Archive { id, revision, .. } => {
            ClientAction::Execute(Box::new(CommandRequest::new(Command::ArchiveSession {
                session_id: id,
                expected_revision: session_revision(client, id, revision).await?,
            })))
        }
        SessionAction::Unarchive { id, revision, .. } => {
            ClientAction::Execute(Box::new(CommandRequest::new(Command::UnarchiveSession {
                session_id: id,
                expected_revision: session_revision(client, id, revision).await?,
            })))
        }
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
        SessionAction::SelectBranch {
            id,
            branch,
            revision,
        } => {
            let expected_revision = match revision {
                Some(revision) => revision,
                None => get_session(client, id).await?.metadata_revision,
            };
            ClientAction::Execute(Box::new(CommandRequest::new(Command::SelectBranch {
                session_id: id,
                expected_revision,
                branch_id: branch,
            })))
        }
        SessionAction::Tree { id, after, limit } => ClientAction::ReadSessionTree {
            session_id: id,
            after,
            limit,
        },
        SessionAction::Navigate { id, node } => {
            let (session, branch) = get_active_branch(client, id).await?;
            ClientAction::Execute(Box::new(CommandRequest::new(Command::NavigateTree {
                session_id: id,
                expected_revision: session.metadata_revision,
                expected_context_revision: branch.context_revision,
                node_id: node,
                branch_id: BranchId::new(),
            })))
        }
        SessionAction::Fork { id, node } => {
            fork_request(client, id, SessionForkTarget::BeforeUser(node)).await?
        }
        SessionAction::Clone { id } => {
            fork_request(client, id, SessionForkTarget::ActiveLeaf).await?
        }
        SessionAction::Prompt { id, text } => {
            let (session, _) = print::bind(client, id).await?;
            let turn = print::prepare_turn(client, &session, RunId::new(), text.into()).await?;
            ClientAction::StartTurn(Box::new(turn))
        }
        SessionAction::Append { id, text } => {
            let (_, branch) = get_active_branch(client, id).await?;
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
            compact: false,
        },
        SessionAction::Export(_) | SessionAction::Import(_) | SessionAction::External { .. } => {
            unreachable!("transfers are handled before request dispatch")
        }
        SessionAction::RefreshEnv(_) => {
            unreachable!("environment refreshes are handled before request dispatch")
        }
        SessionAction::Tools(_) => {
            unreachable!("tool selections are handled before request dispatch")
        }
    })
}

async fn get_active_branch(
    client: &mut Client,
    id: SessionId,
) -> Result<(Session, Branch), Box<dyn std::error::Error>> {
    let session = get_session(client, id).await?;
    let ServerResult::Branch(branch) = client
        .request(ClientAction::GetBranch {
            branch_id: session.active_branch,
        })
        .await?
    else {
        return Err("daemon returned the wrong result type".into());
    };
    Ok((session, branch))
}

async fn fork_request(
    client: &mut Client,
    id: SessionId,
    target: SessionForkTarget,
) -> Result<ClientAction, Box<dyn std::error::Error>> {
    let (session, branch) = get_active_branch(client, id).await?;
    Ok(ClientAction::Execute(Box::new(CommandRequest::new(
        Command::ForkSession {
            source_session_id: id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            target,
            id: SessionId::new(),
            branch_id: BranchId::new(),
            cwd: None,
            environment: None,
        },
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_job_kills_check_full_ids_and_abbreviations_against_the_chat() {
        let (_root, paths) = fake_daemon::paths();
        let session = SessionId::new();
        let own: JobId = "12345678-0000-0000-0000-0000abcdef01".parse().unwrap();
        let other: JobId = "87654321-0000-0000-0000-0000abcdef01".parse().unwrap();
        let job = |id, session_id| JobRecord {
            id,
            session_id,
            run_id: RunId::new(),
            tool_id: ToolInvocationId::new(),
            command: "fixture".into(),
            process: ProcessIdentity {
                pid: 1,
                start_identity: "fixture".into(),
                boot_identity: "fixture".into(),
                process_group: None,
            },
            started_at: 1,
            timeout_at: JobRecord::NO_TIMEOUT,
            state: JobState::Running,
            exit_code: None,
            output: None,
            ended_at: None,
        };
        // Include a second chat's job with the same suffix to check that
        // the CLI only resolves jobs belonging to the requested chat.
        let jobs = vec![job(own, session), job(other, SessionId::new())];
        let daemon = fake_daemon::serve(&paths, move |action| {
            assert!(matches!(
                action,
                ClientAction::ListJobs { session_id: Some(id) } if *id == session
            ));
            Ok(ServerResult::Jobs(jobs.clone()))
        });
        let mut client = Client::connect(&paths).await.unwrap();
        let kill = |word| RunAction::Jobs {
            session: Some(session),
            kill: Some(word),
        };
        for word in [own.to_string(), own.0.simple().to_string(), own.short()] {
            assert!(matches!(
                run_action(kill(word), &mut client).await.unwrap(),
                Some(ClientAction::KillJob { job_id }) if job_id == own
            ));
        }
        for word in [other.to_string(), "87654321".into()] {
            let error = run_action(kill(word), &mut client).await.unwrap_err();
            assert!(error.to_string().contains("no running background job"));
        }
        drop(client);
        assert_eq!(daemon.await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn unscoped_full_job_id_still_needs_no_listing() {
        let (_root, paths) = fake_daemon::paths();
        let daemon = fake_daemon::serve(&paths, |_| panic!("unexpected job lookup"));
        let mut client = Client::connect(&paths).await.unwrap();
        let id = JobId::new();
        let command = RunAction::Jobs {
            session: None,
            kill: Some(id.to_string()),
        };
        assert!(matches!(
            run_action(command, &mut client).await.unwrap(),
            Some(ClientAction::KillJob { job_id }) if job_id == id
        ));
        drop(client);
        assert!(daemon.await.unwrap().is_empty());
    }

    #[test]
    fn bare_prompts_show_help_without_changing_explicit_launch_modes() {
        for line in [
            "quip typo",
            "quip verify models",
            "quip please clean",
            "quip hello",
            "quip @file",
        ] {
            assert!(
                Arguments::try_parse_from(line.split_whitespace())
                    .unwrap()
                    .bare_prompt(),
                "{line}"
            );
        }
        for line in [
            "quip",
            "quip resume",
            "quip --print hello",
            "quip -p hello",
            "quip --mode=rpc hello",
            "quip model download qwen4-standard",
            "quip completions zsh",
        ] {
            assert!(
                !Arguments::try_parse_from(line.split_whitespace())
                    .unwrap()
                    .bare_prompt(),
                "{line}"
            );
        }
    }

    /// Clap checks a command's definition only when it first parses one in a
    /// debug build, so a clash, such as a chat flag that takes the ID of
    /// another option, would stop every `quip` command. `--verbose` is print
    /// mode's own option, which the chat flags must not refuse.
    #[test]
    fn the_command_definition_is_valid_and_takes_verbose_in_print_mode() {
        Arguments::command().debug_assert();
        let arguments =
            Arguments::try_parse_from(["quip", "--print", "--verbose", "hello"]).unwrap();
        assert!(arguments.print && arguments.verbose);
        assert!(arguments.chat.setup().1.is_empty());
    }

    #[test]
    fn ring_is_the_default_tls_provider_although_aws_lc_rs_is_linked() {
        // The mirror's BitTorrent client links the second provider into the CLI.
        let aws_lc_rs = rustls::crypto::aws_lc_rs::default_provider();
        assert_eq!(format!("{:?}", aws_lc_rs.key_provider), "AwsLcRs");
        install_tls_provider();
        install_tls_provider();
        let provider = rustls::crypto::CryptoProvider::get_default().expect("a default provider");
        assert_eq!(format!("{:?}", provider.key_provider), "Ring");
        // Without a default, two linked providers make this panic.
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert_eq!(
            format!("{:?}", config.crypto_provider().key_provider),
            "Ring"
        );
    }

    #[test]
    fn a_refused_chat_launch_prints_as_a_startup_failure_and_exits_one() {
        let message =
            "Error: wait for the current response to finish before changing the session tree";
        let error = chat_error(quip_tui::TuiError::Failure(message.into()));
        let failure = error.downcast_ref::<diagnostics::Failure>().unwrap();
        assert_eq!(failure.to_string(), message);
        assert_eq!(exit::code_for(error.as_ref()).code(), 1);
        let error = chat_error(quip_tui::TuiError::Unreachable("gone".into()));
        assert!(error.downcast_ref::<diagnostics::Failure>().is_none());
        assert_eq!(exit::code_for(error.as_ref()), exit::ExitCode::Unreachable);
    }

    #[test]
    fn terminal_safe_errors_escape_control_characters_but_keep_line_breaks() {
        assert_eq!(
            terminal_safe("bad \u{1b}[2J\r\u{7}name\n\tnext λ"),
            "bad \\u{1b}[2J\\r\\u{7}name\n\tnext λ"
        );
    }

    #[test]
    fn export_destinations_follow_the_extension_rules() {
        let id = SessionId::new();
        assert_eq!(
            export_destination(id, None, None),
            (
                PathBuf::from(format!("quip-session-{id}.html")),
                SessionExportFormat::Html
            )
        );
        assert_eq!(
            export_destination(id, None, Some(ExportFormat::Jsonl)),
            (
                PathBuf::from(format!("quip-session-{id}.jsonl")),
                SessionExportFormat::Jsonl
            )
        );
        assert_eq!(
            export_destination(id, Some("out/chat.jsonl".into()), None).1,
            SessionExportFormat::Jsonl
        );
        assert_eq!(
            export_destination(id, Some("chat.json".into()), None).1,
            SessionExportFormat::Html
        );
        assert_eq!(
            export_destination(id, Some("chat.jsonl".into()), Some(ExportFormat::Html)).1,
            SessionExportFormat::Html
        );
        assert_eq!(
            offline_export_destination(std::path::Path::new("dir/2026_abc.jsonl"), None),
            PathBuf::from("quip-session-2026_abc.html")
        );
    }

    #[test]
    fn export_and_import_arguments_parse() {
        let arguments = Arguments::try_parse_from(["quip", "--export", "in.jsonl"]).unwrap();
        assert_eq!(arguments.export, Some(vec![PathBuf::from("in.jsonl")]));
        assert!(arguments.prompt.is_empty());
        let arguments =
            Arguments::try_parse_from(["quip", "--export", "in.jsonl", "out.html"]).unwrap();
        assert_eq!(
            arguments.export,
            Some(vec![PathBuf::from("in.jsonl"), PathBuf::from("out.html")])
        );
        assert!(Arguments::try_parse_from(["quip", "--export"]).is_err());
        assert!(Arguments::try_parse_from(["quip", "--print", "--export", "in.jsonl"]).is_err());
        let id = SessionId::new();
        let arguments = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "export".into(),
            id.to_string(),
            "--format".into(),
            "jsonl".into(),
        ])
        .unwrap();
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::Export(export_cli::ExportArgs {
                    id: actual,
                    path: None,
                    format: Some(ExportFormat::Jsonl),
                    to: None,
                    ..
                })
            }) if actual == id
        ));
        let arguments = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "export".into(),
            id.to_string(),
            "--to".into(),
            "codex".into(),
            "--codex-provider".into(),
            "lb".into(),
            "--fill".into(),
            "0.8".into(),
            "--dry-run".into(),
            "--json".into(),
        ])
        .unwrap();
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::Export(export_cli::ExportArgs {
                    to: Some(external_cli::ExternalSource::Codex),
                    codex_provider: Some(ref provider),
                    fill: Some(fill),
                    dry_run: true,
                    json: true,
                    path: None,
                    ..
                })
            }) if provider == "lb" && fill == 0.8
        ));
        // A destination file or format belongs to the HTML and JSONL export,
        // and the export flags need a target.
        for conflicting in [
            vec!["chat.html", "--to", "claude"],
            vec!["--format", "html", "--to", "codex"],
            vec!["--dry-run"],
            vec!["--codex-provider", "lb"],
        ] {
            let mut argv = vec![
                "quip".to_owned(),
                "session".into(),
                "export".into(),
                id.to_string(),
            ];
            argv.extend(conflicting.iter().map(|arg| (*arg).to_owned()));
            assert!(Arguments::try_parse_from(argv).is_err(), "{conflicting:?}");
        }
        let arguments =
            Arguments::try_parse_from(["quip", "session", "import", "chat.jsonl", "--cwd", "/tmp"])
                .unwrap();
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::Import(import_cli::ImportArgs { path: Some(path), cwd: Some(cwd), from: None, .. })
            }) if path == std::path::Path::new("chat.jsonl") && cwd == std::path::Path::new("/tmp")
        ));
        let arguments = Arguments::try_parse_from([
            "quip",
            "session",
            "import",
            "--from",
            "codex",
            "--session-id",
            "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b",
            "--fill",
            "0.7",
            "--budget-tokens",
            "40000",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::Import(import_cli::ImportArgs {
                    path: None,
                    from: Some(external_cli::ExternalSource::Codex),
                    session_id: Some(_),
                    budget_tokens: Some(40_000),
                    dry_run: true,
                    json: true,
                    ..
                })
            })
        ));
        for invalid in [
            vec!["quip", "session", "import", "--session-id", "x"],
            vec!["quip", "session", "import", "--latest"],
            vec![
                "quip", "session", "import", "--from", "claude", "f.jsonl", "--latest",
            ],
            vec![
                "quip",
                "session",
                "import",
                "--from",
                "claude",
                "--cwd",
                "/tmp",
                "--use-recorded-cwd",
            ],
        ] {
            assert!(Arguments::try_parse_from(&invalid).is_err(), "{invalid:?}");
        }
    }

    /// **Update now** re-executes the chat with the marker first, whatever
    /// the original arguments were.
    #[test]
    fn the_update_marker_precedes_any_chat_arguments() {
        for (rest, expected) in [
            (vec![], ChatTarget::New),
            (vec!["resume"], ChatTarget::Resume(None)),
            (vec!["continue", "--model", "m"], ChatTarget::Continue),
            (
                vec![
                    "--tui-mode",
                    "regular",
                    "--thinking",
                    "high",
                    "fix the tests",
                ],
                ChatTarget::New,
            ),
            (vec!["--", "--updated-from"], ChatTarget::New),
        ] {
            let argv = ["quip", "--updated-from", "0.1.0"].into_iter().chain(rest);
            let argv =
                argv::normalize(argv.map(std::ffi::OsString::from), Arguments::command()).args;
            let arguments = Arguments::try_parse_from(&argv).unwrap();
            assert_eq!(arguments.updated_from.as_deref(), Some("0.1.0"), "{argv:?}");
            assert_eq!(chat_target(&arguments).unwrap(), Some(expected), "{argv:?}");
        }
        let arguments = Arguments::try_parse_from(["quip"]).unwrap();
        assert_eq!(arguments.updated_from, None);
    }

    #[test]
    fn chat_defaults_aliases_and_administrative_commands_are_unambiguous() {
        for (argv, expected) in [
            (vec!["quip"], Some(ChatTarget::New)),
            (vec!["quip", "--ephemeral"], Some(ChatTarget::Ephemeral)),
            (vec!["quip", "fix the tests"], Some(ChatTarget::New)),
            (vec!["quip", "resume"], Some(ChatTarget::Resume(None))),
            (vec!["quip", "--resume"], Some(ChatTarget::Resume(None))),
            (vec!["quip", "continue"], Some(ChatTarget::Continue)),
            (vec!["quip", "--continue"], Some(ChatTarget::Continue)),
            (vec!["quip", "status"], None),
            (vec!["quip", "__exec-gate"], None),
            (vec!["quip", "__job-spool", "1024"], None),
            (
                vec!["quip", "--print", "--", "status"],
                Some(ChatTarget::New),
            ),
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert_eq!(chat_target(&arguments).unwrap(), expected);
        }
        let session = SessionId::new();
        let arguments = Arguments::try_parse_from(["quip", "resume", &session.to_string()]);
        assert_eq!(
            chat_target(&arguments.unwrap()).unwrap(),
            Some(ChatTarget::Resume(Some(session)))
        );
        // `--session` and `--fork` keep their value as given, for the
        // daemon to resolve or the CLI to import.
        for (argv, expected) in [
            (
                vec!["quip", "--session", "3F2A"],
                ChatTarget::Session("3F2A".into()),
            ),
            (
                vec!["quip", "--session", "-chat.jsonl", "-p", "hi"],
                ChatTarget::Session("-chat.jsonl".into()),
            ),
            (
                vec!["quip", "--fork", "3f2a"],
                ChatTarget::Fork("3f2a".into()),
            ),
            (
                vec!["quip", "-p", "--fork", "./chat.jsonl", "hi"],
                ChatTarget::Fork("./chat.jsonl".into()),
            ),
        ] {
            let arguments = Arguments::try_parse_from(&argv).unwrap();
            assert_eq!(chat_target(&arguments).unwrap(), Some(expected), "{argv:?}");
            assert!(arguments.session_diagnostics().is_empty(), "{argv:?}");
        }
        for argv in [
            vec!["quip", "--print", "status"],
            vec!["quip", "--session", "3f2a", "status"],
            vec!["quip", "--fork", "3f2a", "status"],
            vec!["quip", "--ephemeral", "resume"],
            vec!["quip", "--ephemeral", "status"],
            vec!["quip", "--resume", "status"],
            vec!["quip", "--continue", "resume"],
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert!(chat_target(&arguments).is_err());
        }
        assert!(Arguments::try_parse_from(["quip", "--resume", "--continue"]).is_err());
        // The short forms and `--no-session`, which keep their conflicts.
        for (argv, expected) in [
            (vec!["quip", "-r"], ChatTarget::Resume(None)),
            (vec!["quip", "-c", "-p", "hi"], ChatTarget::Continue),
            (vec!["quip", "-pc"], ChatTarget::Continue),
            (vec!["quip", "--no-session"], ChatTarget::Ephemeral),
            (
                vec!["quip", "--no-session", "-p", "hi"],
                ChatTarget::Ephemeral,
            ),
        ] {
            let arguments = Arguments::try_parse_from(&argv).unwrap();
            assert_eq!(chat_target(&arguments).unwrap(), Some(expected), "{argv:?}");
        }
        for argv in [
            vec!["quip", "-r", "-c"],
            vec!["quip", "--no-session", "-c"],
            vec!["quip", "--no-session", "--resume"],
            vec!["quip", "--ephemeral", "-r"],
        ] {
            assert!(Arguments::try_parse_from(&argv).is_err(), "{argv:?}");
        }
        assert!(
            chat_target(&Arguments::try_parse_from(["quip", "-c", "status"]).unwrap()).is_err()
        );
        let regular = Arguments::try_parse_from(["quip", "resume", "--tui-mode=regular"]).unwrap();
        assert_eq!(regular.tui_mode, Some(TuiMode::Regular));
        // Without the flag, the terminal reads `[ui].tui_mode`; the flag is
        // never saved.
        let saved = Arguments::try_parse_from(["quip", "resume"]).unwrap();
        assert_eq!(saved.tui_mode, None);
        assert_eq!(
            chat_target(&regular).unwrap(),
            Some(ChatTarget::Resume(None))
        );
    }

    /// A repeated chat option is no error, and its last value wins.
    #[test]
    fn the_last_of_a_repeated_chat_option_wins() {
        let (first, last) = (SessionId::new(), SessionId::new());
        let arguments = Arguments::try_parse_from([
            "quip",
            "-p",
            "--print",
            "--json",
            "--json",
            "--session",
            &first.to_string(),
            "--session",
            &last.to_string(),
            "--tui-mode",
            "regular",
            "--tui-mode=fullscreen",
        ])
        .unwrap();
        assert!(arguments.print && arguments.json);
        assert_eq!(arguments.selection.session, Some(last.to_string()));
        assert_eq!(arguments.tui_mode, Some(TuiMode::Fullscreen));
        for argv in [
            ["quip", "-r", "--resume"],
            ["quip", "-c", "--continue"],
            ["quip", "--no-session", "--ephemeral"],
        ] {
            let arguments = Arguments::try_parse_from(argv).unwrap();
            assert!(chat_target(&arguments).unwrap().is_some(), "{argv:?}");
        }
        let regular = Arguments::try_parse_from(["quip", "status", "--tui-mode=regular"]).unwrap();
        assert_eq!(regular.tui_mode, Some(TuiMode::Regular));
    }

    /// `--fork` refuses every other way to choose the chat, in the reference
    /// CLI's order, the `resume` and `continue` subcommands as `--resume`
    /// and `--continue`, and neither it nor `--session` takes an empty value.
    #[test]
    fn a_fork_names_the_choices_it_cannot_join() {
        for (argv, expected) in [
            (
                vec!["quip", "--fork", "a", "--session", "b"],
                vec!["Error: --fork cannot be combined with --session"],
            ),
            (
                vec!["quip", "--fork", "a", "-c"],
                vec!["Error: --fork cannot be combined with --continue"],
            ),
            (
                vec!["quip", "-r", "--fork", "a"],
                vec!["Error: --fork cannot be combined with --resume"],
            ),
            (
                vec!["quip", "--fork", "a", "--ephemeral"],
                vec!["Error: --fork cannot be combined with --no-session"],
            ),
            (
                vec!["quip", "resume", "--fork", "a"],
                vec!["Error: --fork cannot be combined with --resume"],
            ),
            (
                vec!["quip", "--fork", "a", "continue"],
                vec!["Error: --fork cannot be combined with --continue"],
            ),
            (
                vec!["quip", "--fork", ""],
                vec!["Error: --fork requires a session ID"],
            ),
            (
                vec!["quip", "--session", "", "-p", "hi"],
                vec!["Error: --session requires a session ID"],
            ),
            (vec!["quip", "--fork", "a", "--fork", "b"], vec![]),
        ] {
            let arguments = Arguments::try_parse_from(&argv).unwrap();
            let found: Vec<String> = arguments
                .session_diagnostics()
                .iter()
                .map(ToString::to_string)
                .collect();
            assert_eq!(found, expected, "{argv:?}");
        }
        // `--export` keeps its conflicts, `--fork` among them.
        assert!(Arguments::try_parse_from(["quip", "--export", "a.jsonl", "--fork", "b"]).is_err());
    }

    /// A command line clap refuses for options it does not allow together
    /// names them as the reference CLI does when it also forks, after the
    /// chat flags' errors, and keeps clap's error otherwise. The version
    /// is printed before the session flags are checked.
    #[test]
    fn a_forking_line_that_clap_refuses_names_its_conflicts() {
        let found = |argv: &[&str]| {
            let line = argv::normalize(
                argv.iter().map(std::ffi::OsString::from),
                Arguments::command(),
            );
            chat_line_diagnostics(&line).map(|found| {
                found
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<String>>()
            })
        };
        assert_eq!(
            found(&["quip", "--fork", "a", "--session", "b", "--resume"]),
            Some(vec![
                "Error: --fork cannot be combined with --session, --resume".to_owned()
            ])
        );
        assert_eq!(
            found(&["quip", "--fork", "a", "-c", "-r", "-h"]),
            Some(vec![
                "Error: --fork cannot be combined with --continue, --resume".to_owned()
            ])
        );
        assert_eq!(
            found(&["quip", "--fork", "a", "-n", "", "-c", "-r"]),
            Some(vec!["Error: --name requires a non-empty value".to_owned()])
        );
        // A short option it cannot read, or `--name` without its value,
        // stops the command line before `--fork` is checked, also next to
        // options clap refuses together, which are kept.
        for (argv, expected) in [
            (
                &["quip", "--fork", "a", "-r", "-x"][..],
                "Error: Unknown option: -x",
            ),
            (
                &["quip", "--fork", "a", "-r", "-n"],
                "Error: --name requires a value",
            ),
            (
                &["quip", "--fork", "a", "--session", "b", "--resume", "-x"],
                "Error: Unknown option: -x",
            ),
            (
                &["quip", "--fork", "a", "-r", "--foo"],
                "Error: --fork cannot be combined with --resume",
            ),
        ] {
            assert_eq!(found(argv), Some(vec![expected.to_owned()]), "{argv:?}");
        }
        assert_eq!(found(&["quip", "--session", "b", "--resume"]), None);
        assert_eq!(found(&["quip", "--session", "b", "--resume", "-x"]), None);
        assert_eq!(
            found(&[
                "quip",
                "--fork",
                "a",
                "--session",
                "b",
                "--resume",
                "--version"
            ]),
            None
        );
        assert_eq!(found(&["quip", "--fork", "a", "--export", "x.jsonl"]), None);
        assert_eq!(
            found(&["quip", "--fork", "a", "--session", "b", "--version"]),
            Some(Vec::new())
        );
        assert_eq!(
            found(&["quip", "--fork", "a", "--session", "b", "--help"]),
            Some(vec![
                "Error: --fork cannot be combined with --session".to_owned()
            ])
        );
    }

    #[tokio::test]
    async fn piped_input_preserves_order_and_rejects_invalid_or_oversized_bytes() {
        let input = read_input("data\n".as_bytes()).await.unwrap();
        let mut prompt = quip_runtime::prompt::UserPrompt::from("analyze this");
        prompt.prepend_stdin(&input);
        assert_eq!(prompt.text, "data\nanalyze this");
        assert!(read_input([0xff].as_slice()).await.is_err());
        let oversized = vec![b'x'; MAX_INPUT_BYTES + 1];
        assert!(read_input(oversized.as_slice()).await.is_err());
    }

    #[test]
    fn session_archive_commands_parse_and_summarize() {
        let id = SessionId::new();
        let archive = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "archive".into(),
            id.to_string(),
            "--json".into(),
        ])
        .unwrap();
        assert!(chat_target(&archive).unwrap().is_none());
        assert!(matches!(
            archive.command,
            Some(Action::Session {
                command: SessionAction::Archive {
                    id: parsed,
                    revision: None,
                    json: true,
                },
            }) if parsed == id
        ));
        let restore = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "unarchive".into(),
            id.to_string(),
            "--revision".into(),
            "4".into(),
        ])
        .unwrap();
        assert!(matches!(
            restore.command,
            Some(Action::Session {
                command: SessionAction::Unarchive {
                    id: parsed,
                    revision: Some(4),
                    json: false,
                },
            }) if parsed == id
        ));
        let listed =
            Arguments::try_parse_from(["quip", "session", "list", "--archived", "--limit", "5"])
                .unwrap();
        assert!(matches!(
            listed.command,
            Some(Action::Session {
                command: SessionAction::List {
                    limit: 5,
                    archived: true,
                },
            })
        ));
        assert!(Arguments::try_parse_from(["quip", "session", "archive"]).is_err());

        let mut session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/tmp".into(),
            name: String::new(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 2,
            created_at: 1,
            updated_at: 1,
            archived: true,
            binding: None,
        };
        assert_eq!(
            archive_summary(&session, false),
            format!(
                "Deleted chat Untitled chat ({id}). Restore it with quip session unarchive {id}."
            )
        );
        session.name = "Plans".into();
        assert_eq!(
            archive_summary(&session, true),
            format!("Restored chat Plans ({id}).")
        );
    }

    #[test]
    fn refresh_env_arguments_parse() {
        let id = SessionId::new();
        let arguments = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "refresh-env".into(),
            id.to_string(),
        ])
        .unwrap();
        assert!(chat_target(&arguments).unwrap().is_none());
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::RefreshEnv(session_env_cli::RefreshEnvArgs {
                    id: parsed,
                    cwd: None,
                    revision: None,
                    no_descendants: false,
                    dry_run: false,
                }),
            }) if parsed == id
        ));
        let arguments = Arguments::try_parse_from([
            "quip".to_owned(),
            "session".into(),
            "refresh-env".into(),
            id.to_string(),
            "--cwd".into(),
            "/tmp".into(),
            "--revision".into(),
            "3".into(),
            "--no-descendants".into(),
            "--dry-run".into(),
        ])
        .unwrap();
        assert!(matches!(
            arguments.command,
            Some(Action::Session {
                command: SessionAction::RefreshEnv(session_env_cli::RefreshEnvArgs {
                    cwd: Some(ref cwd),
                    revision: Some(3),
                    no_descendants: true,
                    dry_run: true,
                    ..
                }),
            }) if cwd == std::path::Path::new("/tmp")
        ));
        assert!(Arguments::try_parse_from(["quip", "session", "refresh-env"]).is_err());
    }

    #[test]
    fn runtime_lifecycle_aliases_parse_force_for_stop_and_restart() {
        let start = Arguments::try_parse_from(["quip", "start"]).unwrap();
        assert!(matches!(start.command, Some(Action::Start)));
        assert!(chat_target(&start).unwrap().is_none());
        assert!(Arguments::try_parse_from(["quip", "start", "--force"]).is_err());

        for (flag, expected) in [(None, false), (Some("--force"), true)] {
            for verb in ["stop", "restart"] {
                let args =
                    Arguments::try_parse_from(["quip", verb].into_iter().chain(flag)).unwrap();
                assert!(chat_target(&args).unwrap().is_none());
                assert!(match (verb, args.command) {
                    ("stop", Some(Action::Stop { force }))
                    | ("restart", Some(Action::Restart { force })) => force == expected,
                    _ => false,
                });
            }
        }
    }

    #[test]
    fn run_commands_preserve_ids_and_pagination() {
        let run = RunId::new();
        let session = SessionId::new();
        let arguments = Arguments::try_parse_from([
            "quip",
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
                Arguments::try_parse_from(["quip", "run", verb, &run.to_string()]).unwrap();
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
        let arguments =
            Arguments::try_parse_from(["quip", "run", "resume", &run.to_string(), "--epoch", "9"])
                .unwrap();
        assert!(matches!(arguments.command, Some(Action::Run {
            command: RunAction::Resume { id, epoch: Some(9) }
        }) if id == run));
    }
}
