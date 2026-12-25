use crate::capacity_view::{AUTO_PROBE_IDLE_NOTE, CapacityView};
use crate::provider_cli;
use quip_runtime::{
    AppliedSettings, AppliedState, Client, CredentialMode, ExecutionSettings, RuntimeError,
    RuntimePaths, Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore,
    applied_state,
    capacity::{
        grouped,
        host::{Eligibility, GpuChoice},
    },
    engine::{
        EngineIntent, INVALID_ENGINE_INTENT,
        omlx::{OmlxError, provision},
        read_engine_intent,
    },
    goals_paused_notice, lifecycle_status,
    service::{
        CommandRunner, ManagerState, ServiceError, ServiceManager, ServiceSpec, ServiceStatus,
        SystemCommandRunner,
    },
    settings::AgentsRead,
    trust::TrustStore,
};
use quip_runtime::{
    providers::{EnabledProviders, ProcessSpawner},
    settings::{ProviderEnabled, ProvidersSettings},
};
use quip_types::{
    CapacityCommand, ClientAction, ErrorCode, LifecycleStatus, MemoryMode, ProviderState,
    ServerResult,
};
use serde::Serialize;
use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

mod environments;
mod gpus;

#[derive(Debug)]
pub(crate) struct ChecksFailed;

impl std::fmt::Display for ChecksFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("one or more local checks failed")
    }
}

impl std::error::Error for ChecksFailed {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    Notice,
    /// Something to act on that is not a failure, such as an engine that
    /// `quip engine stop` left stopped.
    #[serde(rename = "warn")]
    Warning,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Notice => "notice",
            Self::Warning => "warn",
            Self::Failed => "failed",
        }
    }
}

#[derive(Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    detail: String,
    /// Structured facts behind the detail, in JSON output only.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct Report {
    version: &'static str,
    /// The source commit `quip --version` names, or `unknown`.
    commit: &'static str,
    os: &'static str,
    architecture: &'static str,
    checks: Vec<Check>,
}

impl Report {
    fn record(&mut self, name: &'static str, status: Status, detail: impl Into<String>) {
        self.checks.push(Check {
            name,
            status,
            detail: detail.into(),
            data: None,
        });
    }

    fn write(&self, json: bool, mut output: impl Write) -> io::Result<()> {
        if json {
            serde_json::to_writer_pretty(&mut output, self)?;
            writeln!(output)?;
        } else {
            writeln!(
                output,
                "Quip {} on {} {}",
                self.version, self.os, self.architecture
            )?;
            // A detail can name a path or carry an error's text.
            for item in &self.checks {
                writeln!(
                    output,
                    "[{}] {}  {}",
                    item.status.label(),
                    item.name,
                    crate::terminal_safe(&item.detail)
                )?;
            }
        }
        output.flush()
    }
}

pub(crate) async fn run(
    paths: &RuntimePaths,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let executable = env::current_exe()?;
    let build = quip_runtime::build_identity();
    let mut report = Report {
        version: build.version(),
        commit: build.short_commit(),
        os: env::consts::OS,
        architecture: env::consts::ARCH,
        checks: Vec::new(),
    };
    report.record("version", Status::Ok, build.to_string());
    // The GPU options and choice of the configured profile, so doctor
    // checks the GPU the engine would select; settings doctor cannot read
    // check the defaults.
    let (gpu, choice) = SettingsStore::open(&paths.config)
        .ok()
        .and_then(|store| store.load().ok())
        .map(|snapshot| {
            (
                snapshot.settings.execution.gpu_options(),
                snapshot.settings.effective_gpus(),
            )
        })
        .unwrap_or_default();
    let (status, detail) = tokio::task::spawn_blocking(move || host_check(gpu, &choice)).await?;
    report.record("managed_backend_host", status, detail);
    check_tools(&mut report, &executable);
    let (daemon, service) = tokio::join!(
        inspect_daemon(paths),
        inspect_service(paths, executable.clone())
    );
    let engine = daemon
        .as_ref()
        .ok()
        .and_then(|daemon| daemon.as_ref()?.engine.as_ref());
    gpus::check(&mut report, paths, engine).await;
    let gpu_wait = engine.and_then(|engine| engine.gpu_wait.clone());
    let (lifecycle, live) = match daemon {
        Ok(Some(daemon)) => (Ok(Some(daemon.status)), daemon.capacity),
        Ok(None) => (Ok(None), LiveCapacity::default()),
        Err(error) => (Err(error), LiveCapacity::default()),
    };
    let status = report_daemon(&mut report, lifecycle);
    if let Some(wait) = gpu_wait {
        report.record(
            "gpu_wait",
            Status::Notice,
            format!("A model dispatch waits for the GPU: {wait}"),
        );
    }
    let identity = status.as_ref().map(|status| &status.identity);
    let installed = report_service(&mut report, service);
    if cfg!(target_os = "linux") && installed {
        let home = env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        let uid = rustix::process::geteuid().as_raw();
        check_linger(&mut report, &SystemCommandRunner, uid, &home).await;
    }
    let credential_mode = if identity.map_or(installed, |daemon| daemon.service_id.is_some()) {
        CredentialMode::Service
    } else {
        CredentialMode::Foreground
    };
    check_settings(
        &mut report,
        paths,
        &executable,
        status.as_ref(),
        credential_mode,
        live,
    );
    for finding in quip_runtime::models::remove::inspect(paths) {
        use quip_runtime::models::remove::StoreCheck;
        let (status, detail) = match finding {
            StoreCheck::Verified(line) => (Status::Ok, line),
            StoreCheck::Notice(line) => (Status::Notice, line),
            StoreCheck::Failed(line) => (Status::Failed, line),
        };
        report.record("model_storage", status, detail);
    }
    check_goals(&mut report, status.as_ref());
    check_providers(&mut report, paths).await;
    environments::check(&mut report, paths).await;
    check_trust(&mut report, paths);

    report.write(json, io::stdout().lock())?;
    if report
        .checks
        .iter()
        .any(|check| check.status == Status::Failed)
    {
        return Err(ChecksFailed.into());
    }
    Ok(())
}

/// Whether this host meets the managed backend's requirements. On Linux it
/// runs the bounded `nvidia-smi` queries, so it runs off the async runtime.
fn host_check(
    gpu: quip_runtime::capacity::host::EligibilityOptions,
    choice: &GpuChoice,
) -> (Status, String) {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        match provision::probe_host() {
            Ok(host) => (
                Status::Ok,
                format!(
                    "macOS {} and {} GiB of unified memory meet oMLX setup requirements.",
                    host.macos_major,
                    host.memory_bytes >> 30
                ),
            ),
            Err(provision::ProvisionError::Ineligible(ineligible)) => {
                (Status::Notice, ineligible.summary())
            }
            Err(error) => (Status::Notice, error.to_string()),
        }
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        (
            Status::Notice,
            candidate_host_detail(&quip_runtime::engine::candidate_host(gpu, choice)),
        )
    } else {
        (
            Status::Notice,
            "Managed oMLX requires native Apple Silicon macOS.".into(),
        )
    }
}

/// The Linux candidate's requirements this machine misses, or that it meets
/// them, then each fact the check noted, such as a GPU that drives a display.
fn candidate_host_detail(eligibility: &Eligibility) -> String {
    let mut detail = String::from("Managed CUDA inference is still being qualified.");
    if eligibility.is_eligible() {
        detail.push_str(" This machine meets the RTX 4090 candidate's requirements.");
    }
    for requirement in &eligibility.unmet {
        detail.push(' ');
        detail.push_str(&requirement.line());
        detail.push('.');
    }
    for notice in &eligibility.notices {
        detail.push(' ');
        detail.push_str(notice);
    }
    detail
}

fn executable_file(path: &Path) -> bool {
    path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

fn check_tools(report: &mut Report, executable: &Path) {
    let shell = env::var_os("SHELL").map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from);
    if shell.is_absolute() && executable_file(&shell) {
        report.record("shell", Status::Ok, "The current shell is executable.");
    } else {
        report.record(
            "shell",
            Status::Failed,
            "SHELL must name an absolute executable file for new chats.",
        );
    }
    let git_available = env::var_os("PATH").is_some_and(|value| {
        env::split_paths(&value).any(|directory| executable_file(&directory.join("git")))
    });
    if git_available {
        report.record("git", Status::Ok, "Git is available on PATH.");
    } else {
        report.record(
            "git",
            Status::Notice,
            "Git on PATH is required for coding-agent worktrees.",
        );
    }
    if !executable_file(executable) {
        report.record(
            "execution_helper",
            Status::Failed,
            "The current Quip executable is unavailable for shell tool handoff.",
        );
    }
}

/// The running daemon's lifecycle status, its capacity as it applies it
/// now, and why a model dispatch waits for the GPU while one does.
struct LiveDaemon {
    status: LifecycleStatus,
    capacity: LiveCapacity,
    engine: Option<quip_types::EngineStatus>,
}

/// What the running daemon applies now, which can differ from what the
/// saved settings and records resolve to. Without a daemon both are empty.
#[derive(Default)]
struct LiveCapacity {
    /// When it executes turns, the context ceiling its generation applies.
    context_tokens: Option<u64>,
    /// Select the cap by model once the saved settings have been read.
    status: Option<Box<quip_types::CapacityStatus>>,
}

async fn inspect_daemon(paths: &RuntimePaths) -> Result<Option<LiveDaemon>, &'static str> {
    let live = tokio::time::timeout(Duration::from_secs(4), async {
        let mut client = match Client::connect(paths).await {
            Ok(client) => client,
            Err(RuntimeError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(socket_error(error)),
        };
        let status = lifecycle_status(&mut client).await.map_err(socket_error)?;
        if status.identity.state_dir != paths.state || status.identity.config_dir != paths.config {
            return Err("The running daemon uses a different state or config directory.");
        }
        let context_tokens = match client.request(ClientAction::GetDisplayProfile).await {
            Ok(ServerResult::DisplayProfile(profile)) => {
                profile.map(|profile| profile.context_tokens)
            }
            _ => None,
        };
        // A daemon from before capacity requests holds no cap.
        let capacity = match client
            .request(ClientAction::Capacity(Box::new(CapacityCommand::Status)))
            .await
        {
            Ok(ServerResult::Capacity(status)) => Some(status),
            _ => None,
        };
        Ok(Some((
            client,
            LiveDaemon {
                status,
                capacity: LiveCapacity {
                    context_tokens,
                    status: capacity,
                },
                engine: None,
            },
        )))
    })
    .await
    .map_err(|_| "The daemon status request timed out.")??;
    let Some((mut client, mut live)) = live else {
        return Ok(None);
    };
    // The engine status has its own bound, so a slow backend never hides
    // the daemon's status.
    live.engine = crate::engine_status(&mut client).await;
    Ok(Some(live))
}

fn socket_error(error: RuntimeError) -> &'static str {
    match error {
        RuntimeError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            "Permission denied on the local daemon socket."
        }
        RuntimeError::ForeignPeer => "The daemon socket belongs to another user.",
        RuntimeError::Remote(error) if error.code == ErrorCode::VersionMismatch => {
            "The daemon and CLI use different protocol versions."
        }
        _ => "The local daemon socket could not exchange status.",
    }
}

fn report_daemon(
    report: &mut Report,
    daemon: Result<Option<LifecycleStatus>, &'static str>,
) -> Option<LifecycleStatus> {
    let daemon = match daemon {
        Ok(Some(daemon)) => daemon,
        Ok(None) => {
            report.record(
                "daemon",
                Status::Notice,
                "No daemon listening at the selected state directory.",
            );
            return None;
        }
        Err(detail) => {
            report.record("daemon", Status::Failed, detail);
            return None;
        }
    };
    let mode = if daemon.identity.service_id.is_some() {
        "user service"
    } else {
        "foreground"
    };
    let (status, admission) = if daemon.admission_open {
        (Status::Ok, "admission open")
    } else {
        (Status::Notice, "admission closed")
    };
    report.record(
        "daemon",
        status,
        format!(
            "Socket responded from PID {} ({mode}, {admission}).",
            daemon.identity.pid
        ),
    );
    Some(daemon)
}

async fn inspect_service(
    paths: &RuntimePaths,
    executable: PathBuf,
) -> Result<ServiceStatus, (Status, String)> {
    use quip_runtime::binding::{self, BindingCheck};
    match binding::check(paths) {
        BindingCheck::Bound => {}
        BindingCheck::Absent => {
            return Err((
                Status::Notice,
                "No daemon state binding at the selected state directory.".into(),
            ));
        }
        // A daemon would refuse these directories; say how to rebind them.
        BindingCheck::Mismatch(mismatch) => {
            return Err((Status::Failed, sentence(&mismatch.to_string())));
        }
        BindingCheck::Unusable(problem) => {
            return Err((
                Status::Failed,
                format!("Could not use the daemon state binding: {problem}."),
            ));
        }
    }
    inspect_bound_service(paths, executable)
        .await
        .map_err(|(status, detail)| (status, detail.into()))
}

/// Capitalize the first letter of a lower-case error for a report line.
fn sentence(text: &str) -> String {
    let mut characters = text.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

async fn inspect_bound_service(
    paths: &RuntimePaths,
    executable: PathBuf,
) -> Result<ServiceStatus, (Status, &'static str)> {
    let home = env::var_os("HOME").map(PathBuf::from).ok_or((
        Status::Notice,
        "HOME is unset. The user service could not be inspected.",
    ))?;
    let manager = ServiceSpec::for_current_user(paths.clone(), executable, home)
        .and_then(|spec| ServiceManager::new(spec, Arc::new(SystemCommandRunner)))
        .map_err(|_| (Status::Failed, "Invalid service paths or executable."))?;
    tokio::time::timeout(Duration::from_secs(8), manager.status())
        .await
        .map_err(|_| {
            (
                Status::Failed,
                "The service manager status request timed out.",
            )
        })?
        .map_err(|error| match error {
            ServiceError::Ownership(_) => (
                Status::Failed,
                "Service ownership differs from its registration. See quip daemon status.",
            ),
            ServiceError::ManagerTransition(_) => (
                Status::Notice,
                "The service manager is changing the daemon process.",
            ),
            ServiceError::Degraded(_) => (
                Status::Failed,
                "The service requires recovery. See quip daemon status.",
            ),
            ServiceError::ManagerTimeout => (
                Status::Failed,
                "The service manager status request timed out.",
            ),
            _ => (
                Status::Failed,
                "The user service status could not be read. See quip daemon status.",
            ),
        })
}

fn report_service(report: &mut Report, service: Result<ServiceStatus, (Status, String)>) -> bool {
    let service = match service {
        Ok(service) => service,
        Err((status, detail)) => {
            report.record("service", status, detail);
            return false;
        }
    };
    let state = match service.manager_state {
        ManagerState::Running => "running",
        ManagerState::Stopped => "stopped",
        ManagerState::Restarting => "restarting",
        ManagerState::Unloaded => "unloaded",
    };
    let (status, detail) = if service.pending.as_deref() == Some("awaiting_activation") {
        let advice = quip_runtime::daemon_state::DaemonTransition::AwaitingActivation.advice();
        (
            Status::Notice,
            format!(
                "Service generation {} is {state}. {}.",
                service.generation,
                sentence(advice)
            ),
        )
    } else if service.pending.is_some() {
        (
            Status::Notice,
            format!(
                "Service generation {} has a pending operation.",
                service.generation
            ),
        )
    } else if service.installed {
        let status = if service.manager_state == ManagerState::Running {
            Status::Ok
        } else {
            Status::Notice
        };
        (
            status,
            format!("Service generation {} is {state}.", service.generation),
        )
    } else {
        (
            Status::Notice,
            "No Quip user service is registered for this state directory.".into(),
        )
    };
    report.record("service", status, detail);
    service.installed
}

/// Read lingering without changing it. Enabling it is the user's choice.
async fn check_linger(report: &mut Report, runner: &dyn CommandRunner, uid: u32, home: &Path) {
    match quip_runtime::service::linger(runner, uid, home)
        .await
        .notice()
    {
        None => report.record(
            "service_linger",
            Status::Ok,
            "User lingering is on. systemd keeps the Quip daemon running after logout.",
        ),
        Some(notice) => report.record("service_linger", Status::Notice, notice),
    }
}

/// The external providers' lines (EP §8.2), resolved in this process with
/// the shell's environment and working directory. They are notices, not
/// failures, unless the provider is `enabled = "on"`.
async fn check_providers(report: &mut Report, paths: &RuntimePaths) {
    // An unreadable settings file already failed `desired_settings`.
    let Ok(settings) = provider_cli::saved_providers(paths) else {
        return;
    };
    let spawner = ProcessSpawner::new(env::temp_dir()).allow_explicit_queries();
    let enabled = EnabledProviders {
        claude: check_claude(report, paths, &settings, &spawner).await,
        codex: check_codex(report, paths, &settings, &spawner).await,
    };
    reserved_ids(report, paths, enabled);
}

fn record_checks(report: &mut Report, checks: Vec<provider_cli::ProviderCheck>, on: bool) {
    for check in checks {
        let status = match check.level {
            provider_cli::Level::Ok => Status::Ok,
            provider_cli::Level::Failed if on => Status::Failed,
            provider_cli::Level::Notice | provider_cli::Level::Failed => Status::Notice,
        };
        report.record(check.name, status, check.detail);
    }
}

/// The local models a chat hides behind an enabled provider's reserved
/// prefix (EP §6.1, §15 Q11): those under it, unless every local id is
/// reserved, as a chat's list decides.
fn reserved_ids(report: &mut Report, paths: &RuntimePaths, enabled: EnabledProviders) {
    let Ok(catalog) = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .and_then(|snapshot| snapshot.settings.chat_model_catalog(paths))
    else {
        return;
    };
    let listed: Vec<&str> = enabled
        .listed_local(&catalog.models)
        .map(|model| model.id.as_str())
        .collect();
    for model in catalog
        .models
        .iter()
        .filter(|model| !listed.contains(&model.id.as_str()))
    {
        let (check, prefix, name) = if model.id.starts_with("claude/") {
            ("providers.claude.ids", "claude/", "Claude")
        } else {
            ("providers.codex.ids", "codex/", "Codex")
        };
        report.record(
            check,
            Status::Notice,
            format!(
                "The local model {} is hidden while {name} models are enabled: {prefix} ids are reserved for them.",
                model.id
            ),
        );
    }
}

/// Claude's lines; true when Claude is enabled, so its prefix is reserved.
async fn check_claude(
    report: &mut Report,
    paths: &RuntimePaths,
    settings: &ProvidersSettings,
    spawner: &ProcessSpawner,
) -> bool {
    if settings.claude.enabled == ProviderEnabled::Off {
        report.record(
            "providers.claude",
            Status::Notice,
            "Claude models are disabled in settings ([providers.claude] enabled = \"off\").",
        );
        return false;
    }
    let mut claude = match provider_cli::resolve(settings, None) {
        Ok(claude) => claude,
        Err(error) => {
            report.record("providers.claude", Status::Notice, error.to_string());
            return false;
        }
    };
    claude.set_session_state(provider_cli::session_state(paths));
    let (mut checks, _) =
        provider_cli::claude_checks(&mut claude, spawner, provider_cli::Mode::Doctor).await;
    checks.extend(quip_runtime::providers::claude_gateway_lines(
        &claude,
        &paths.state,
        false,
    ));
    record_checks(
        report,
        checks,
        settings.claude.enabled == ProviderEnabled::On,
    );
    claude.state() != ProviderState::Disabled
}

/// Codex's lines; true when Codex is enabled, so its prefix is reserved.
async fn check_codex(
    report: &mut Report,
    paths: &RuntimePaths,
    settings: &ProvidersSettings,
    spawner: &ProcessSpawner,
) -> bool {
    if settings.codex.enabled == ProviderEnabled::Off {
        report.record(
            "providers.codex",
            Status::Notice,
            "Codex models are disabled in settings ([providers.codex] enabled = \"off\").",
        );
        return false;
    }
    let mut codex = match provider_cli::resolve_codex(settings, None, spawner) {
        Ok(codex) => codex,
        Err(error) => {
            report.record("providers.codex", Status::Notice, error.to_string());
            return false;
        }
    };
    codex.set_pipe_state(provider_cli::pipe_state(paths));
    let (checks, _) =
        provider_cli::codex_checks(&mut codex, spawner, provider_cli::Mode::Doctor).await;
    record_checks(
        report,
        checks,
        settings.codex.enabled == ProviderEnabled::On,
    );
    codex.state() != ProviderState::Disabled
}

fn check_settings(
    report: &mut Report,
    paths: &RuntimePaths,
    executable: &Path,
    daemon: Option<&LifecycleStatus>,
    credential_mode: CredentialMode,
    live: LiveCapacity,
) {
    let store = match SettingsStore::open(&paths.config) {
        Ok(store) => store,
        Err(error) => {
            report.record("desired_settings", Status::Failed, error.to_string());
            return;
        }
    };
    let snapshot: Option<SettingsSnapshot> = match store.load() {
        Ok(snapshot) => {
            report.record(
                "desired_settings",
                Status::Ok,
                format!("Saved settings revision {}.", snapshot.stamp.revision),
            );
            Some(snapshot)
        }
        Err(SettingsError::Missing) => {
            report.record(
                "desired_settings",
                Status::Notice,
                "No settings.toml at the selected config directory.",
            );
            None
        }
        Err(error) => {
            report.record("desired_settings", Status::Failed, error.to_string());
            check_agent_settings(report, &store, &error);
            return;
        }
    };
    let saved = snapshot.as_ref().map(|snapshot| &snapshot.settings);
    let presentation = quip_tui::presentation::check(
        &paths.config,
        saved.map_or(&[], |settings| settings.theme_paths.as_slice()),
        saved.and_then(|settings| settings.appearance.theme.as_deref()),
    );
    report.record(
        "presentation",
        if presentation.problems == 0 {
            Status::Ok
        } else {
            Status::Notice
        },
        presentation.lines.join("\n"),
    );
    let desired = snapshot.as_ref().map(|snapshot| &snapshot.stamp);
    let mut runs_saved = false;
    match store.load_applied(&paths.state) {
        Ok(record) => {
            check_applied(report, desired, record.as_ref(), daemon);
            runs_saved = runs_saved_settings(desired, record.as_ref(), daemon);
        }
        Err(error) => report.record("applied_settings", Status::Failed, error.to_string()),
    }

    if let Some(snapshot) = &snapshot {
        check_backend(
            report,
            &snapshot.settings,
            paths,
            executable,
            credential_mode,
        );
        check_engine(report, &snapshot.settings, paths);
        check_capacity(report, &snapshot.settings, paths, live, runs_saved);
        check_previous_defaults(report, &snapshot.settings);
        check_lightpanda(report, &snapshot.settings);
    }
}

/// What a running daemon makes of settings that do not load whole: it reads
/// the agent permissions from their own tables but widens nothing from such
/// a file, keeps those it last read for a newer file, and holds turns while
/// they cannot be read.
fn check_agent_settings(report: &mut Report, store: &SettingsStore, error: &SettingsError) {
    if let SettingsError::UnsupportedVersion(version) = error
        && *version > quip_runtime::settings::SETTINGS_SCHEMA_VERSION
    {
        report.record(
            "agent_settings",
            Status::Notice,
            "Settings were saved by a newer Quip; restart the daemon to use them.",
        );
        return;
    }
    match store.load_agents() {
        AgentsRead::Held(keys) => report.record(
            "agent_settings",
            Status::Failed,
            format!(
                "Waiting for settings.toml ({keys}). Turns, goal attempts and child turns wait until it is fixed."
            ),
        ),
        AgentsRead::Ready { unread, .. } => report.record(
            "agent_settings",
            Status::Notice,
            format!(
                "Part of settings.toml cannot be read ({}). Running turns keep their tools; until it is fixed, a narrowing of the agent permissions applies at once and a widening waits.",
                unread.unwrap_or_else(|| error.to_string())
            ),
        ),
        AgentsRead::Missing => {}
    }
    check_tool_settings(report, store);
}

/// A `[tools]` table a running daemon cannot read, which holds turns as
/// agent tables that cannot be read do. A file a newer Quip saved keeps the
/// table last in force instead, which `check_agent_settings` reports.
fn check_tool_settings(report: &mut Report, store: &SettingsStore) {
    if let Err(keys) = store.load_tools() {
        report.record(
            "tool_settings",
            Status::Failed,
            format!(
                "Waiting for settings.toml ({keys}). Turns, goal attempts and child turns wait until it is fixed."
            ),
        );
    }
}

/// Whether the managed engine starts with the daemon, from the intent that
/// `quip engine stop` and `quip engine start` record, read with the parser
/// the daemon uses when it starts.
fn check_engine(report: &mut Report, settings: &Settings, paths: &RuntimePaths) {
    if settings.execution.managed_model().is_none() {
        return;
    }
    let (status, detail) = engine_detail(read_engine_intent(&paths.state), &paths.state);
    report.record("engine", status, detail);
}

fn engine_detail(intent: Result<EngineIntent, RuntimeError>, state: &Path) -> (Status, String) {
    match intent {
        Ok(EngineIntent::Inhibited) => (
            Status::Warning,
            "The inference engine is stopped by `quip engine stop` (intent inhibited-v1) and \
             stays stopped across daemon restarts. Run `quip engine start` to use it."
                .into(),
        ),
        Ok(EngineIntent::Enabled) => (
            Status::Ok,
            "The inference engine starts with the daemon (intent enabled-v1).".into(),
        ),
        Ok(EngineIntent::Unrecorded) => (
            Status::Ok,
            "The inference engine starts with the daemon; `quip engine stop` has not stopped it."
                .into(),
        ),
        // Only a value this build does not know is the file's fault.
        Err(RuntimeError::State(message)) if message == INVALID_ENGINE_INTENT => (
            Status::Failed,
            format!(
                "{message}: the daemon does not start while {} holds it. Remove that file to \
                 start the engine with the daemon.",
                state.join("inference-engine").display()
            ),
        ),
        // The directory or file cannot be trusted or read. Removing the file
        // would drop an inhibition that keeps a shared GPU released.
        Err(error) => (
            Status::Failed,
            format!(
                "{error}: the daemon cannot read the engine intent in {} and does not start. \
                 Make the directory and its inference-engine file owned by you and private \
                 (`chmod 700` on the directory, `chmod 600` on the file), and keep the file: \
                 it records whether `quip engine stop` stopped the engine.",
                state.display()
            ),
        ),
    }
}

/// Whether the running daemon applied the saved settings without startup
/// overrides: it started from them, or applied every later change without
/// a restart, which leaves the settings an engine start reads as they were
/// saved. Only then does its next engine start use what the saved settings
/// resolve to.
fn runs_saved_settings(
    desired: Option<&SettingsStamp>,
    applied: Option<&AppliedSettings>,
    daemon: Option<&LifecycleStatus>,
) -> bool {
    desired.is_some()
        && daemon.is_some_and(|daemon| applied_state(desired, applied, daemon).is_applied())
}

/// Report the context ceiling and instance count the saved settings and
/// capacity receipts give, why, and what the last probe did. `runs_saved`
/// says whether the running daemon applied the saved settings.
fn check_capacity(
    report: &mut Report,
    settings: &Settings,
    paths: &RuntimePaths,
    live: LiveCapacity,
    runs_saved: bool,
) {
    let Some(view) = CapacityView::read(settings, &paths.state, &paths.config) else {
        return;
    };
    let applies = match settings.execution {
        ExecutionSettings::ExternalQwen(_) => Applies::DaemonStart,
        _ if runs_saved => Applies::EngineStart,
        _ => Applies::SavedSettings,
    };
    let (mut status, mut detail) = capacity_detail(&view, applies, live.context_tokens);
    let cap_tokens = live
        .status
        .as_deref()
        .and_then(|status| view.live_cap(status));
    if let Some(cap) = cap_tokens {
        status = Status::Notice;
        detail.push_str(&live_cap_text(cap));
    }
    let memory_bytes = quip_runtime::capacity::host::HostFacts::detect()
        .mac()
        .and_then(|mac| mac.memory_bytes);
    // Measured offload numbers hold while the run's candidate for it
    // applies, so a switch to it uses them.
    let offload_candidate = view.report.as_ref().is_some_and(|report| {
        let offload = crate::settings_tui::with_memory_mode(settings, MemoryMode::SsdPle);
        crate::settings_tui::mode_candidate(paths, &offload, report).is_some()
    });
    if let Some(suggestion) = view.memory_suggestion(memory_bytes, offload_candidate) {
        detail.push(' ');
        detail.push_str(&suggestion);
    }
    report.checks.push(Check {
        name: "capacity",
        status,
        detail,
        data: Some(view.json(cap_tokens)),
    });
}

/// The cap the running daemon holds chats to after capacity errors.
fn live_cap_text(cap: u64) -> String {
    format!(
        " The running daemon holds chats to {} tokens after capacity errors until the engine \
         launches again.",
        grouped(cap)
    )
}

/// When the ceiling that the saved settings and receipts resolve to now
/// takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applies {
    /// An external endpoint's: the daemon resolves it when it starts.
    DaemonStart,
    /// A managed engine's, whose running daemon applied the saved settings:
    /// the daemon resolves the receipt each time it starts the engine.
    EngineStart,
    /// A managed engine's, whose saved settings no running daemon applied
    /// yet: the daemon reads settings when it starts.
    SavedSettings,
}

/// The capacity check for `view`, which the saved settings and receipts
/// resolve to now, against `live`, the running daemon's ceiling, which can
/// be older.
fn capacity_detail(view: &CapacityView, applies: Applies, live: Option<u64>) -> (Status, String) {
    let capacity = &view.capacity;
    let mut status = Status::Ok;
    let requested = if let Some(Ok(rows)) = view.rows {
        format!(
            "{rows} simultaneous requests at {} tokens each (capacity.plan)",
            grouped(capacity.configured)
        )
    } else if capacity.automatic {
        "automatic".to_owned()
    } else if view.managed() {
        format!(
            "{} tokens (context_tokens pin)",
            grouped(capacity.configured)
        )
    } else {
        format!(
            "{} tokens (the endpoint's context)",
            grouped(capacity.configured)
        )
    };
    let mut detail = format!(
        "Context ceiling {}; requested {requested}. {}.",
        view.ceiling(),
        view.instances()
    );
    if let Some(memory) = view.memory() {
        detail.push_str(&format!(" Model memory: {}.", memory.label()));
    }
    if let Some(Err(reason)) = view.rows {
        status = Status::Notice;
        detail.push_str(&format!(" Using one row because {reason}."));
    }
    let unmeasured = capacity.automatic && view.unmeasured();
    if let Some(problem) = view.receipt_problem() {
        status = Status::Notice;
        detail.push(' ');
        detail.push_str(&problem);
        detail.push_str(&format!(" Using {} tokens", grouped(capacity.limit)));
        match capacity.floor {
            // A measurement on fewer of the GPUs stands in for the fallback.
            Some(floor) if unmeasured => detail.push_str(&format!(
                ", provisional from a measurement on {}, until a probe measures the {} GPUs.",
                crate::capacity_view::gpus(floor.gpus),
                capacity.gpus
            )),
            None if unmeasured => {
                detail.push_str(", the conservative default, until it is measured again.");
            }
            _ => detail.push('.'),
        }
    } else if unmeasured && view.managed() {
        status = Status::Notice;
    }
    if (unmeasured || view.receipt_problem().is_some())
        && view.managed()
        && view.auto_probe.notifies()
    {
        detail.push_str(" The optional `quip probe` command tests a stable context size.");
        if view.auto_probe == quip_types::AutoProbe::Idle {
            detail.push_str(&format!(" {AUTO_PROBE_IDLE_NOTE}"));
        }
    }
    if let Some(notice) = view.last_run_notice() {
        status = Status::Notice;
        detail.push(' ');
        detail.push_str(&notice);
    }
    for notice in view.health_notices(quip_runtime::now_ms()) {
        status = Status::Notice;
        detail.push(' ');
        detail.push_str(&notice);
    }
    for unreadable in &view.unreadable {
        status = Status::Notice;
        detail.push_str(&format!(" Unreadable {unreadable}."));
    }
    if let Some(live) = live.filter(|live| *live != capacity.limit) {
        status = Status::Notice;
        let live = grouped(live);
        detail.push_str(&match applies {
            Applies::EngineStart if view.rows.is_some() => format!(
                " The running engine uses {live} tokens. The next engine launch reads the saved rows plan and checks its measurement."
            ),
            Applies::EngineStart => format!(
                " The running engine uses {live} tokens. The daemon reads capacity receipts each \
                 time it starts the engine, so `quip engine restart` applies a new one; \
                 settings apply when the daemon starts."
            ),
            Applies::SavedSettings => format!(
                " The running engine uses {live} tokens. The running daemon has not applied the \
                 saved settings, so `quip engine restart` still uses the settings it started \
                 with; restart the daemon to apply them."
            ),
            Applies::DaemonStart => format!(
                " The running daemon uses {live} tokens; it reads settings and capacity receipts \
                 when it starts."
            ),
        });
    }
    detail.push_str(" Chats can choose a lower ceiling in /model.");
    (status, detail)
}

/// Earlier setup releases saved managed llama.cpp's defaults explicitly, and
/// the saved values now pin the context too small for Quip's prompt or the
/// output at 1,024 tokens. Setup explains this too.
fn check_previous_defaults(report: &mut Report, settings: &Settings) {
    if let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution
        && let Some(notice) = managed.previous_defaults_notice()
    {
        report.record("previous_defaults", Status::Notice, notice);
    }
}

fn check_lightpanda(report: &mut Report, settings: &Settings) {
    let (status, detail) = match (
        settings.lightpanda,
        settings.lightpanda_executable.as_deref(),
    ) {
        (false, _) => (Status::Ok, "Disabled in saved settings."),
        (true, Some(path)) if executable_file(path) => {
            (Status::Ok, "The configured Lightpanda file is executable.")
        }
        (true, Some(_)) => (
            Status::Notice,
            "The configured Lightpanda file is unavailable or lacks execute permission.",
        ),
        (true, None) => (
            Status::Notice,
            "Lightpanda is enabled. Set lightpanda_executable or install it with the managed backend during setup.",
        ),
    };
    report.record("lightpanda", status, detail);
}

/// A running daemon has applied the saved settings when it started from them
/// or applied every later change without a restart.
fn check_applied(
    report: &mut Report,
    desired: Option<&SettingsStamp>,
    applied: Option<&AppliedSettings>,
    daemon: Option<&LifecycleStatus>,
) {
    let Some(applied) = applied else {
        report.record(
            "applied_settings",
            Status::Notice,
            "No recorded daemon settings application.",
        );
        return;
    };
    let revision = applied.captured.as_ref().map_or_else(
        || "startup defaults".into(),
        |stamp| format!("revision {}", stamp.revision),
    );
    let Some(daemon) = daemon.filter(|daemon| daemon.identity == applied.daemon) else {
        report.record(
            "applied_settings",
            Status::Notice,
            format!("Last daemon loaded {revision}."),
        );
        return;
    };
    let (status, detail) = match applied_state(desired, Some(applied), daemon) {
        AppliedState::Started => (
            Status::Ok,
            format!("The running daemon loaded the saved settings at {revision}."),
        ),
        AppliedState::AppliedLive => (
            Status::Ok,
            format!(
                "The running daemon loaded {revision} and applied saved revision {} without a restart.",
                desired.map_or(0, |stamp| stamp.revision)
            ),
        ),
        AppliedState::RestartRequired { paths } => (
            Status::Notice,
            format!(
                "The running daemon loaded {revision}. Saved changes to {} take effect at the next daemon start.",
                summarize(&paths)
            ),
        ),
        AppliedState::Overrides { changes_applied } => (
            Status::Notice,
            match (changes_applied, desired) {
                (false, _) => format!(
                    "The running daemon loaded {revision} with startup overrides. Saved settings differ from startup."
                ),
                (true, Some(stamp)) if applied.captured.as_ref() != Some(stamp) => format!(
                    "The running daemon loaded {revision} with startup overrides and applied saved revision {} without a restart.",
                    stamp.revision
                ),
                (true, _) => {
                    format!("The running daemon loaded {revision} with startup overrides.")
                }
            },
        ),
        AppliedState::Invalid { error } => (
            Status::Notice,
            format!(
                "The running daemon loaded {revision} and keeps its last valid settings: {error}"
            ),
        ),
        AppliedState::Pending | AppliedState::Unrecorded => (
            Status::Notice,
            format!("The running daemon loaded {revision}. Saved settings differ from startup."),
        ),
    };
    report.record("applied_settings", status, detail);
}

/// Goals the running daemon paused when it started, because the settings it
/// started from do not resume goals after a restart. The count stays for the
/// daemon's life, so the hint covers only goals that are still paused.
fn check_goals(report: &mut Report, daemon: Option<&LifecycleStatus>) {
    let Some(paused) = daemon
        .map(|daemon| daemon.goals_paused_at_startup)
        .filter(|paused| *paused > 0)
    else {
        return;
    };
    report.record(
        "goals",
        Status::Notice,
        format!(
            "{}. Resume any goal still paused with /goal resume in its chat or quip goal SESSION_ID resume.",
            goals_paused_notice(paused)
        ),
    );
}

/// The saved project trust decisions: none, how many of each kind, or why
/// the store cannot be used.
fn check_trust(report: &mut Report, paths: &RuntimePaths) {
    let snapshot = TrustStore::new(&paths.state).snapshot();
    let file = &snapshot.file;
    let (status, detail) = match &snapshot.problem {
        Some(problem) => (Status::Failed, crate::trust_cli::invalid_store(problem)),
        None if file.records.is_empty() && file.sessions.is_empty() => (
            Status::Ok,
            "No project trust decisions are saved.".to_owned(),
        ),
        None => {
            let explicit = file
                .records
                .values()
                .filter(|record| record.is_explicit())
                .count();
            (
                Status::Ok,
                format!(
                    "Saved project trust decisions: {} for folders ({explicit} chosen, {} following a parent folder) and {} for single chats.",
                    file.records.len(),
                    file.records.len() - explicit,
                    file.sessions.len(),
                ),
            )
        }
    };
    report.record("project_trust", status, detail);
}

/// Up to four paths, then a count of the rest.
fn summarize(paths: &[String]) -> String {
    let mut shown = paths.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > 4 {
        shown.push_str(&format!(" and {} more", paths.len() - 4));
    }
    shown
}

fn check_backend(
    report: &mut Report,
    settings: &Settings,
    paths: &RuntimePaths,
    executable: &Path,
    credential_mode: CredentialMode,
) {
    let (status, detail) = match &settings.execution {
        ExecutionSettings::JournalOnly => (
            Status::Notice,
            "Saved execution mode is journal-only.".into(),
        ),
        ExecutionSettings::ExternalQwen(_) => match settings
            .execution_config(executable.to_path_buf(), credential_mode)
        {
            Ok(_) => (
                Status::Ok,
                "External Qwen endpoint and configured credentials pass startup validation.".into(),
            ),
            Err(error) => (Status::Failed, error.to_string()),
        },
        ExecutionSettings::ManagedLlamaCpp(managed) => {
            match quip_runtime::engine::ManagedLlamaPlan::preflight(
                settings,
                paths,
                executable.to_owned(),
            ) {
                Ok(_) => (
                    Status::Notice,
                    format!(
                        "Verified CUDA candidate files for {}. Hardware inference qualification is pending.",
                        managed.model
                    ),
                ),
                Err(error) => (Status::Failed, error.to_string()),
            }
        }
        ExecutionSettings::ManagedOmlx(managed) => {
            match settings.managed_omlx_plan(&paths.config, executable.to_path_buf()) {
                Ok(_) => (
                    Status::Ok,
                    format!(
                        "Managed oMLX preflight passed for {} (model copies: {}, {}% reserved for macOS). Weights match the local verification receipt.",
                        managed.model,
                        managed
                            .instances
                            .map_or_else(|| "automatic".into(), |count| count.to_string()),
                        managed.os_reserve_percent
                    ),
                ),
                Err(SettingsError::ManagedOmlx(OmlxError::Io(error)))
                    if error.kind() == io::ErrorKind::NotFound =>
                {
                    let detail = if executable_file(&managed.python) {
                        format!(
                            "Managed oMLX model files are missing. Run quip model download {}.",
                            managed.model
                        )
                    } else {
                        "Managed oMLX Python is missing. Run quip setup.".into()
                    };
                    (Status::Failed, detail)
                }
                Err(error) => (Status::Failed, error.to_string()),
            }
        }
    };
    report.record("backend", status, detail);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity_view::{
        Change, Parts, stale_changes,
        tests::{MEASURED_AT, mac_target, receipt, split_target, subset_floor, view},
    };
    use quip_runtime::{
        capacity::{
            AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION, CapacityProbeReport, CapacityReceipt,
            HostFact, ProbeDecision, ProbePhase, ProbeRun, ReceiptLookup, fingerprint,
            health::{CapacityError, CapacityErrorKind, HealthRecord},
            host::{
                EligibilityOptions, GpuInventory, HostFacts, LinuxFacts, PlatformFacts,
                gpu::{ComputeMode, GpuComputeApp, GpuDetails, GpuDevice, GpuFreeMemory, GpuUsage},
            },
        },
        service::{CommandFuture, CommandOutput, ManagerCommand},
    };
    use std::{ffi::OsString, sync::Mutex};

    /// Answers `loginctl` and records every invocation.
    struct FakeRunner {
        reply: Option<&'static str>,
        seen: Mutex<Vec<Vec<OsString>>>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
            self.seen.lock().unwrap().push(command.arguments);
            let reply = self.reply;
            Box::pin(async move {
                let stdout = reply.ok_or_else(|| {
                    ServiceError::Io(io::Error::new(io::ErrorKind::NotFound, "no loginctl"))
                })?;
                Ok(CommandOutput {
                    code: Some(0),
                    stdout: stdout.into(),
                    stderr: Vec::new(),
                })
            })
        }
    }

    async fn linger_check(reply: Option<&'static str>) -> (Status, String, Vec<Vec<OsString>>) {
        let runner = FakeRunner {
            reply,
            seen: Mutex::default(),
        };
        let mut report = Report {
            version: "test",
            commit: "unknown",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        check_linger(&mut report, &runner, 1000, Path::new("/home/fixture")).await;
        let [check] = report.checks.as_slice() else {
            panic!("expected one check")
        };
        assert_eq!(check.name, "service_linger");
        (
            check.status,
            check.detail.clone(),
            runner.seen.into_inner().unwrap(),
        )
    }

    fn agent_settings_check(text: &str) -> Option<(Status, String)> {
        settings_check(text, "agent_settings")
    }

    /// The check `name` that a saved file holding `text` gives.
    fn settings_check(text: &str, name: &str) -> Option<(Status, String)> {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let store = SettingsStore::open(&config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let file = config.join("settings.toml");
        std::fs::write(&file, text).unwrap();
        let error = store.load().unwrap_err();
        let mut report = Report {
            version: "test",
            commit: "unknown",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        check_agent_settings(&mut report, &store, &error);
        report
            .checks
            .iter()
            .find(|check| check.name == name)
            .map(|check| (check.status, check.detail.clone()))
    }

    #[test]
    fn doctor_reports_a_tools_table_the_daemon_holds_turns_for() {
        let text = "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[tools]\ndefault = [\"sk-not-shown\"]\n";
        let (status, detail) = settings_check(text, "tool_settings").unwrap();
        assert!(status == Status::Failed, "{detail}");
        assert_eq!(
            detail,
            "Waiting for settings.toml (tools.default is invalid). Turns, goal attempts and child turns wait until it is fixed."
        );
        // The agent permissions' notice about a file read in part names the
        // refused list by key too.
        let (status, detail) = settings_check(text, "agent_settings").unwrap();
        assert!(status == Status::Notice, "{detail}");
        assert!(detail.contains("tools.default"), "{detail}");
        assert!(!detail.contains("sk-not-shown"), "{detail}");
        // A table that reads is not reported.
        let unknown = text.replace("revision = 1\n", "revision = 1\nfuture = 1\n");
        let unknown = unknown.replace("default = [\"sk-not-shown\"]", "exclude = [\"bash\"]");
        assert!(settings_check(&unknown, "tool_settings").is_none());
        assert!(settings_check(&unknown, "agent_settings").is_some());
        // A newer Quip's table holds nothing: the daemon keeps the one last
        // in force until it restarts.
        let newer = "schema_version = 2\nrevision = 1\n\n[tools]\nallow = [\"read\"]\n";
        assert!(settings_check(newer, "tool_settings").is_none());
        assert!(settings_check(newer, "agent_settings").is_some());
    }

    #[test]
    fn doctor_reports_settings_the_daemon_holds_turns_for_or_keeps_reading() {
        let (status, detail) =
            agent_settings_check("schema_version = 1\nrevision = 1\nbroken = [\n").unwrap();
        assert!(status == Status::Failed, "{detail}");
        assert!(
            detail.starts_with("Waiting for settings.toml (invalid TOML at line "),
            "{detail}"
        );
        let (status, detail) =
            agent_settings_check("schema_version = 1\nrevision = 1\nfuture = \"sk-not-shown\"\n")
                .unwrap();
        assert!(status == Status::Notice, "{detail}");
        assert!(detail.starts_with("Part of settings.toml cannot be read (future is unknown)."));
        assert!(!detail.contains("sk-not-shown"));
        // A misspelled restriction is named, never reported as fine.
        let (status, detail) = agent_settings_check(
            "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[agents.permission]\nfiles = \"read\"\n",
        )
        .unwrap();
        assert!(status == Status::Notice, "{detail}");
        assert!(
            detail.contains("(agents.permission is unknown)")
                && detail.contains("a widening waits"),
            "{detail}"
        );
        let (status, detail) = agent_settings_check("schema_version = 2\nrevision = 1\n").unwrap();
        assert!(status == Status::Notice, "{detail}");
        assert_eq!(
            detail,
            "Settings were saved by a newer Quip; restart the daemon to use them."
        );
    }

    #[test]
    fn doctor_explains_who_can_finish_a_published_update() {
        let mut report = Report {
            version: "test",
            commit: "unknown",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        let mut service = ServiceStatus {
            service_id: "test".into(),
            platform: quip_runtime::service::ServicePlatform::Systemd,
            registration: "/private/unit".into(),
            installed: true,
            executable: Some("/private/executable".into()),
            previous_executable: None,
            enabled: true,
            inhibited: true,
            manager_state: ManagerState::Stopped,
            generation: 2,
            pending: Some("awaiting_activation".into()),
            daemon: None,
        };
        assert!(report_service(&mut report, Ok(service.clone())));
        let check = &report.checks[0];
        assert_eq!(check.status, Status::Notice);
        assert!(check.detail.contains("generation 2 is stopped"));
        assert!(check.detail.contains("awaiting activation"));
        assert!(check.detail.contains("original approval and proof"));
        assert!(check.detail.contains("--activate-drained"));
        assert!(!check.detail.contains("private"));
        service.pending = Some("updating".into());
        assert!(report_service(&mut report, Ok(service)));
        assert_eq!(
            report.checks[1].detail,
            "Service generation 2 has a pending operation."
        );
    }

    #[tokio::test]
    async fn doctor_reports_lingering_and_only_prints_the_enable_command() {
        let (status, detail, seen) = linger_check(Some("Linger=yes\n")).await;
        assert!(status == Status::Ok, "{detail}");
        assert!(detail.contains("after logout"), "{detail}");
        assert_eq!(
            seen,
            [["show-user", "1000", "--property=Linger"]
                .map(OsString::from)
                .to_vec()]
        );

        for reply in [Some("Linger=no\n"), None] {
            let (status, detail, seen) = linger_check(reply).await;
            // Missing lingering is advice, not a failed installation.
            assert!(status == Status::Notice, "{detail}");
            assert!(detail.contains("`loginctl enable-linger`"), "{detail}");
            assert!(detail.contains("log out"), "{detail}");
            // Doctor never runs enable-linger itself.
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0][0], "show-user");
        }
    }

    /// One RTX 4090 that drives a display in Exclusive_Process mode.
    struct DisplayGpu;

    impl GpuInventory for DisplayGpu {
        fn devices(&self) -> io::Result<Vec<GpuDevice>> {
            Ok(vec![GpuDevice {
                uuid: "GPU-00000001-2345-6789-abcd-ef0123456789".into(),
                name: "NVIDIA GeForce RTX 4090".into(),
                compute_capability: Some("8.9".into()),
                memory_total_mib: Some(24_564),
                driver: Some("595.91.07".into()),
            }])
        }

        fn details(&self) -> io::Result<Vec<GpuDetails>> {
            Ok(vec![GpuDetails {
                uuid: "GPU-00000001-2345-6789-abcd-ef0123456789".into(),
                compute_mode: Some(ComputeMode::ExclusiveProcess),
                mig_enabled: None,
                display_active: Some(true),
                index: Some(0),
                pci_bus_id: Some("00000000:01:00.0".into()),
            }])
        }

        fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
            unreachable!("eligibility reads no free memory")
        }

        fn usage(&self) -> io::Result<Vec<GpuUsage>> {
            unreachable!("eligibility reads no GPU usage")
        }

        fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
            unreachable!("eligibility reads no compute processes")
        }
    }

    fn linux_host(memory_total_kib: u64) -> HostFacts {
        HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(memory_total_kib),
                ..LinuxFacts::default()
            }),
        }
    }

    /// A report of `receipt`'s measurement on a host with `facts`.
    fn probe_report(receipt: &CapacityReceipt, facts: Vec<HostFact>) -> CapacityProbeReport {
        CapacityProbeReport {
            rows: None,
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "r1".into(),
            probe_version: 1,
            build: "quip 0.1.0 (unknown)".into(),
            measured_at_ms: receipt.measured_at_ms,
            duration_ms: 1,
            profile: receipt.profile.clone(),
            host_facts: facts,
            conditions: Default::default(),
            steps: Vec::new(),
            memory_model: None,
            vram_model: None,
            decision: ProbeDecision {
                context_tokens: receipt.context_tokens,
                output_tokens: 32_768,
                instances: receipt.profile.instances,
                parallel: 1,
                quantization: None,
                ple_ssd_offload: false,
                limited_by: "fixture".into(),
                reasons: Vec::new(),
            },
            alternatives: Vec::new(),
            quantizations: Vec::new(),
            devices: Vec::new(),
            tensor_split: Vec::new(),
            pipeline: None,
        }
    }

    /// Doctor suggests SSD-backed embeddings when memory limits the
    /// resident ceiling, with the report's measured numbers, or the
    /// benchmark's when the probe did not measure offload; never once
    /// offload is on.
    #[test]
    fn the_capacity_check_suggests_ssd_backed_embeddings_when_memory_limits_the_ceiling() {
        let target = mac_target(true);
        let measured = receipt(&target, 589_824);
        let mut report = probe_report(&measured, Vec::new());
        report.memory_model = Some(quip_runtime::capacity::MemoryModel {
            resident_bytes: 62_706_000_000,
            bytes_per_token: 46_080,
            guard_bytes_per_token: None,
        });
        let offload = quip_runtime::capacity::ProbeAlternative {
            instances: Some(1),
            ple_ssd_offload: Some(true),
            quantization: None,
            available: true,
            measured: true,
            context_tokens: Some(1_048_576),
            reason: None,
            resident_bytes: Some(39_663_000_000),
        };
        let suggest = |report: CapacityProbeReport, candidate: bool| {
            view(
                target.clone(),
                ReceiptLookup::Matched(measured.clone()),
                Parts {
                    report: Some(report),
                    ..Parts::default()
                },
            )
            .memory_suggestion(Some(128 << 30), candidate)
        };
        let mut with_offload = report.clone();
        with_offload.alternatives.push(offload);
        assert_eq!(
            suggest(with_offload.clone(), true).as_deref(),
            Some(
                "Memory limits the resident ceiling of 589,824 tokens; SSD-backed embeddings \
                 keep 36.9 GiB per instance resident instead of 58.4 GiB and allow 1,048,576 \
                 tokens (measured), about 10% slower: choose Model memory in /settings or run \
                 `quip settings set execution.qwen4_ple_ssd_offload true`."
            )
        );
        // Without the run's offload candidate a switch runs at the
        // fallback until a probe, so the number is only a prediction.
        let expired = suggest(with_offload, false).unwrap();
        assert!(
            expired.contains("(predicted from the measured footprint)"),
            "{expired}"
        );
        let benchmark = suggest(report.clone(), false).unwrap();
        assert!(benchmark.contains("(benchmark estimate)"), "{benchmark}");

        let mut pinned = target.clone();
        pinned.profile.ple_ssd_offload = true;
        let on = view(
            pinned.clone(),
            ReceiptLookup::Matched(receipt(&pinned, 589_824)),
            Parts {
                report: Some(report),
                ..Parts::default()
            },
        );
        assert_eq!(on.memory(), Some(quip_types::MemoryMode::SsdPle));
        assert_eq!(on.memory_suggestion(Some(128 << 30), true), None);
    }

    fn run(phase: ProbePhase, detail: &str) -> ProbeRun {
        ProbeRun {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "r2".into(),
            phase,
            backend: "omlx".into(),
            model: "qwen4-abliterated".into(),
            started_at_ms: MEASURED_AT,
            updated_at_ms: MEASURED_AT,
            engine: None,
            previous_receipt: None,
            candidate: None,
            detail: Some(detail.into()),
            measurements: None,
        }
    }

    const CHOOSE: &str = " Chats can choose a lower ceiling in /model.";
    const PROBE: &str = " The optional `quip probe` command tests a stable context size.";

    /// The capacity check names the ceiling and where it comes from for
    /// each receipt state: a measurement, a stale one with the changed
    /// fact, none, one below the minimum, and a context pin.
    #[test]
    fn the_capacity_check_explains_each_receipt_state() {
        let target = mac_target(true);
        let measured = receipt(&target, 589_824);
        let check = |lookup, parts| {
            capacity_detail(
                &view(target.clone(), lookup, parts),
                Applies::EngineStart,
                None,
            )
        };
        assert_eq!(
            check(
                ReceiptLookup::Matched(measured.clone()),
                Parts {
                    report: Some(probe_report(&measured, Vec::new())),
                    ..Parts::default()
                }
            ),
            (
                Status::Ok,
                "Context ceiling 589,824 tokens (measured 2026-12-09, probe v1); requested \
                 automatic. 1 instance (recommended 1). Model memory: Resident."
                    .to_owned()
                    + CHOOSE
            )
        );

        let fallback = "Context ceiling 262,144 tokens (conservative default; not measured); \
                        requested automatic. 1 instance (automatic). Model memory: \
                        Resident.";
        assert_eq!(
            check(ReceiptLookup::Missing, Parts::default()),
            (Status::Notice, fallback.to_owned() + PROBE + CHOOSE)
        );
        // Doctor says so under `off` as well; `idle` adds that the daemon
        // measures by itself.
        let off = Parts {
            auto_probe: quip_types::AutoProbe::Off,
            ..Parts::default()
        };
        assert_eq!(
            check(ReceiptLookup::Missing, off),
            (Status::Notice, fallback.to_owned() + CHOOSE)
        );
        let idle = Parts {
            auto_probe: quip_types::AutoProbe::Idle,
            ..Parts::default()
        };
        assert_eq!(
            check(ReceiptLookup::Missing, idle),
            (
                Status::Notice,
                format!("{fallback}{PROBE} {AUTO_PROBE_IDLE_NOTE}{CHOOSE}")
            )
        );
        assert_eq!(
            check(
                ReceiptLookup::Stale {
                    receipt: measured.clone(),
                    changed: Default::default(),
                },
                Parts {
                    changes: vec![Change {
                        label: "driver".into(),
                        before: "595.91.07".into(),
                        after: "600.12.01".into(),
                    }],
                    ..Parts::default()
                }
            ),
            (
                Status::Notice,
                fallback.to_owned()
                    + " The saved measurement of 589,824 tokens from 2026-12-09 is for another \
                       profile: driver 595.91.07 → 600.12.01. Using 262,144 tokens, the \
                       conservative default, until it is measured again."
                    + PROBE
                    + CHOOSE
            )
        );
        let small = receipt(&target, 8_192);
        assert_eq!(
            check(ReceiptLookup::BelowMinimum(small), Parts::default()),
            (
                Status::Notice,
                fallback.to_owned()
                    + " The saved measurement of 8,192 tokens is below the 16,384-token minimum \
                       and is ignored. Using 262,144 tokens, the conservative default, until it \
                       is measured again."
                    + PROBE
                    + CHOOSE
            )
        );

        // A pin below the measurement sets the ceiling; without a
        // measurement it is still the pin, and nothing asks for a probe.
        let pinned = mac_target(false);
        let check_pinned = |lookup| {
            capacity_detail(
                &view(pinned.clone(), lookup, Parts::default()),
                Applies::EngineStart,
                None,
            )
        };
        assert_eq!(
            check_pinned(ReceiptLookup::Matched(receipt(&pinned, 589_824))),
            (
                Status::Ok,
                "Context ceiling 524,288 tokens (the context pin; measured 589,824 on \
                 2026-12-09, probe v1); requested 524,288 tokens (context_tokens pin). 1 instance \
                 (automatic). Model memory: Resident."
                    .to_owned()
                    + CHOOSE
            )
        );
        assert_eq!(
            check_pinned(ReceiptLookup::Missing),
            (
                Status::Ok,
                "Context ceiling 524,288 tokens (configured backend limit; not measured on this \
                 host); requested 524,288 tokens (context_tokens pin). 1 instance (automatic). \
                 Model memory: Resident."
                    .to_owned()
                    + CHOOSE
            )
        );
    }

    /// Beside a stale receipt, a measurement on fewer of the GPUs sets the
    /// ceiling: the doctor calls it provisional, never the conservative
    /// default, and still suggests a probe, and the JSON says the fallback
    /// does not apply and names the floor. Without a receipt it says the
    /// same, and without the floor the fallback applies.
    #[test]
    fn a_provisional_floor_is_not_the_conservative_default() {
        let target = split_target();
        let mut one_gpu = target.profile.clone();
        one_gpu.backend_revision = "b9000 preset:89abcdef".into();
        let stale = ReceiptLookup::Stale {
            receipt: CapacityReceipt::new(
                one_gpu,
                184_320,
                MEASURED_AT,
                "quip-probe v1 llama.cpp k=1: fixture; run r1",
            ),
            changed: Default::default(),
        };
        let listed = Change {
            label: "GPUs listed".into(),
            before: "GPU-e97ced9a…".into(),
            after: "GPU-e97ced9a… and GPU-f3a81c52…".into(),
        };
        let ceiling = "Context ceiling 184,320 tokens (measured on 2026-12-09 on 1 GPU; \
                       provisional across 2 GPUs until a probe measures them); requested \
                       automatic. 1 instance. Model memory: SSD-backed embeddings.";
        let floored = view(
            target.clone(),
            stale.clone(),
            Parts {
                changes: vec![listed.clone()],
                ..subset_floor()
            },
        );
        assert_eq!(
            capacity_detail(&floored, Applies::EngineStart, None),
            (
                Status::Notice,
                ceiling.to_owned()
                    + " The saved measurement of 184,320 tokens from 2026-12-09 is for another \
                       profile: GPUs listed GPU-e97ced9a… → GPU-e97ced9a… and GPU-f3a81c52…. \
                       Using 184,320 tokens, provisional from a measurement on 1 GPU, until a \
                       probe measures the 2 GPUs."
                    + PROBE
                    + CHOOSE
            )
        );
        let json = floored.json(None);
        assert_eq!(json["context_tokens"], 184_320);
        assert_eq!(
            json["fallback"],
            serde_json::json!({ "context_tokens": 32_768, "applies": false })
        );
        assert_eq!(
            json["floor"],
            serde_json::json!({
                "context_tokens": 184_320,
                "measured_at": MEASURED_AT,
                "gpus": 1,
                "launch_gpus": 2,
            })
        );

        let missing = view(target.clone(), ReceiptLookup::Missing, subset_floor());
        assert_eq!(
            capacity_detail(&missing, Applies::EngineStart, None),
            (Status::Notice, ceiling.to_owned() + PROBE + CHOOSE)
        );
        assert_eq!(missing.json(None)["fallback"]["applies"], false);

        let fallback = view(
            target,
            stale,
            Parts {
                changes: vec![listed],
                ..Parts::default()
            },
        );
        let (_, detail) = capacity_detail(&fallback, Applies::EngineStart, None);
        assert!(
            detail.contains("Using 32,768 tokens, the conservative default, until it is measured"),
            "{detail}"
        );
        let json = fallback.json(None);
        assert_eq!(json["fallback"]["applies"], true);
        assert!(json["floor"].is_null(), "{json}");
    }

    /// The JSON carries the receipt, pins, fallback, stale fields, last run
    /// and the last launch, and no GPU UUID beyond its last four characters.
    #[test]
    fn the_capacity_json_names_its_sources_and_cuts_gpu_uuids() {
        let uuid = |tail: &str| format!("GPU-0b3c56a1-1111-2222-3333-44445555{tail}");
        let facts = |tail: &str| {
            vec![
                HostFact::new("os", "linux"),
                HostFact::new("gpu.0.model", "NVIDIA GeForce RTX 4090"),
                HostFact::new("gpu.0.uuid", uuid(tail)),
            ]
        };
        let mut target = mac_target(true);
        let mut measured_profile = target.profile.clone();
        measured_profile.host = fingerprint(&facts("6789"));
        target.profile.host = fingerprint(&facts("4321"));
        let measured = CapacityReceipt::new(
            measured_profile,
            184_320,
            MEASURED_AT,
            "quip-probe v1 llama k=1: fixture; run r1",
        );
        let report = probe_report(&measured, facts("6789"));
        let changes = stale_changes(&measured, Some(&report), &target, &facts("4321"));
        assert_eq!(
            changes,
            [Change {
                label: "GPU UUID".into(),
                before: "…6789".into(),
                after: "…4321".into(),
            }]
        );
        let lookup = ReceiptLookup::Stale {
            receipt: measured.clone(),
            changed: Default::default(),
        };
        // The engine ran on the fallback, without a receipt, and met two
        // capacity errors and three degraded loads.
        let now = quip_runtime::now_ms();
        let mut health = HealthRecord::new(&target.profile.backend, &target.profile.model, None);
        for (ago, prompt_tokens) in [(2_000, 200_000), (1_000, 150_000)] {
            health.errors.push(CapacityError {
                at_ms: now - ago,
                kind: CapacityErrorKind::MemoryAdmission,
                prompt_tokens,
                ceiling_tokens: 262_144,
            });
        }
        health.suspect_at_ms = Some(now - 500);
        let applied = AppliedCapacity::new(
            &target.profile,
            &lookup,
            &target.resolve_lookup(lookup.clone()),
            1,
            MEASURED_AT,
        );
        let view = view(
            target.clone(),
            lookup,
            Parts {
                changes,
                pins: crate::capacity_view::Pins {
                    instances: Some(1),
                    ..Default::default()
                },
                report: Some(report),
                run: Some(run(
                    ProbePhase::Deferred,
                    &format!("{} was in use by another process.", uuid("6789")),
                )),
                applied: Some(applied),
                health: Some(health),
                auto_probe: quip_types::AutoProbe::Off,
                unreadable: Vec::new(),
                floor: None,
            },
        );
        let (status, detail) = capacity_detail(&view, Applies::EngineStart, None);
        assert_eq!(status, Status::Notice);
        // Doctor keeps the diagnosis even when suggestions are disabled.
        assert!(!detail.contains("Run /probe"), "{detail}");
        assert!(
            detail.contains(
                "Capacity errors at 150,000 tokens (2 in 24 h); the measured ceiling may be too \
                 high for current memory use. Choose a lower ceiling in /model."
            ) && detail.contains("3 llama.cpp loads in 24 hours did not land entirely on the GPU"),
            "{detail}"
        );
        assert!(
            detail.contains("for another profile: GPU UUID …6789 → …4321. Using 262,144 tokens")
                && detail.contains(
                    "The last probe was deferred on 2026-12-09: GPU …6789 was in use by another \
                 process."
                ),
            "{detail}"
        );
        let json = view.json(None);
        let text = json.to_string();
        assert!(!text.contains("0b3c56a1"), "{text}");
        assert_eq!(json["receipt"]["state"], "stale");
        assert_eq!(json["receipt"]["measured_at"], MEASURED_AT);
        assert_eq!(
            json["receipt"]["method"],
            "quip-probe v1 llama k=1: fixture; run r1"
        );
        assert_eq!(json["pins"]["instances"], 1);
        assert!(json["pins"]["context_tokens"].is_null());
        assert_eq!(json["fallback"]["context_tokens"], 262_144);
        assert_eq!(json["fallback"]["applies"], true);
        assert_eq!(json["stale_fields"][0]["field"], "GPU UUID");
        assert_eq!(json["stale_fields"][0]["after"], "…4321");
        assert_eq!(json["last_run"]["phase"], "deferred");
        assert_eq!(json["last_run"]["run_id"], "r2");
        assert_eq!(json["health"]["context_tokens"], 262_144);
        assert_eq!(json["health"]["receipt_applied"], false);
        assert_eq!(json["health"]["capacity_errors_24h"], 2);
        // The record's errors call for a cap, but only a running daemon
        // holds one, and none answered.
        assert_eq!(json["health"]["recorded_cap_tokens"], 135_000);
        assert!(json["health"]["cap_tokens"].is_null(), "{json}");
        assert_eq!(view.json(Some(135_000))["health"]["cap_tokens"], 135_000);
        assert_eq!(
            live_cap_text(135_000),
            " The running daemon holds chats to 135,000 tokens after capacity errors until the \
             engine launches again."
        );
        assert_eq!(json["health"]["suspect"], true);
        assert_eq!(json["auto_probe"], "off");
        assert_eq!(json["context_tokens"], 262_144);
    }

    #[test]
    fn mac_rows_name_the_checked_window_or_the_reason_for_one_row() {
        let mut target = mac_target(false);
        target.configured = 131_072;
        let lookup = ReceiptLookup::Matched(receipt(&target, 131_072));
        let mut view = view(target, lookup, Parts::default());
        view.rows = Some(Ok(4));
        let (_, detail) = capacity_detail(&view, Applies::EngineStart, Some(262_144));
        assert!(detail.contains("4 simultaneous requests at 131,072 tokens each"));
        assert!(detail.contains("next engine launch reads the saved rows plan"));
        view.rows = Some(Err("the Mac rows check needs an explicit full probe"));
        let (status, detail) = capacity_detail(&view, Applies::EngineStart, None);
        assert_eq!(status, Status::Notice);
        assert!(
            detail
                .contains("Using one row because the Mac rows check needs an explicit full probe.")
        );
    }

    #[test]
    fn a_managed_engine_applies_a_new_context_at_its_next_start() {
        let target = mac_target(false);
        let view = view(target, ReceiptLookup::Missing, Parts::default());
        let resolved = "Context ceiling 524,288 tokens (configured backend limit; not measured on \
                        this host); requested 524,288 tokens (context_tokens pin). 1 instance \
                        (automatic). Model memory: Resident.";
        assert_eq!(
            capacity_detail(&view, Applies::EngineStart, Some(524_288)),
            (Status::Ok, resolved.to_owned() + CHOOSE)
        );
        assert_eq!(
            capacity_detail(&view, Applies::EngineStart, Some(32_768)),
            (
                Status::Notice,
                resolved.to_owned()
                    + " The running engine uses 32,768 tokens. The daemon reads capacity \
                       receipts each time it starts the engine, so `quip engine restart` \
                       applies a new one; settings apply when the daemon starts."
                    + CHOOSE
            )
        );
    }

    #[test]
    fn the_doctor_explains_a_saved_previous_default_output_pin() {
        let mut report = Report {
            version: "test",
            commit: "unknown",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        let managed = |output_tokens| Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(
                quip_runtime::settings::ManagedLlamaSettings {
                    output_tokens,
                    ..Default::default()
                },
            ),
            ..Settings::default()
        };
        check_previous_defaults(&mut report, &managed(Some(4_096)));
        check_previous_defaults(&mut report, &managed(None));
        check_previous_defaults(&mut report, &Settings::default());
        assert!(report.checks.is_empty());
        check_previous_defaults(&mut report, &managed(Some(1_024)));
        let [check] = &report.checks[..] else {
            panic!("one check")
        };
        assert_eq!(
            (check.name, check.status),
            ("previous_defaults", Status::Notice)
        );
        assert!(
            check.detail.contains("`output_tokens = 1024` line"),
            "{}",
            check.detail
        );
    }

    /// Saved settings that the running daemon has not applied, such as a
    /// context pin saved while work was active, take effect at the next
    /// daemon start, not at `quip engine restart`.
    #[test]
    fn saved_settings_the_running_daemon_has_not_applied_wait_for_a_daemon_start() {
        let view = view(mac_target(false), ReceiptLookup::Missing, Parts::default());
        assert_eq!(
            capacity_detail(&view, Applies::SavedSettings, Some(1_048_576)),
            (
                Status::Notice,
                "Context ceiling 524,288 tokens (configured backend limit; not measured on this \
                 host); requested 524,288 tokens (context_tokens pin). 1 instance (automatic). \
                 Model memory: Resident. The running engine uses 1,048,576 tokens. The running daemon has not applied \
                 the saved settings, so `quip engine restart` still uses the settings it \
                 started with; restart the daemon to apply them. Chats can choose a lower \
                 ceiling in /model."
                    .into()
            )
        );

        let stamp = |revision| SettingsStamp {
            revision,
            digest: format!("sha256:{revision}"),
        };
        let identity = quip_types::DaemonIdentity {
            instance_id: quip_types::CommandId::new(),
            pid: 4_242,
            state_dir: "/state".into(),
            config_dir: "/config".into(),
            executable: "/bin/quip".into(),
            service_id: None,
        };
        let running = |identity: &quip_types::DaemonIdentity,
                       settings: Option<quip_types::LiveSettingsStatus>| {
            LifecycleStatus {
                identity: identity.clone(),
                generation: 0,
                admission_open: true,
                operation: None,
                settings,
                goals_paused_at_startup: 0,
                update_busy: false,
            }
        };
        let daemon = running(&identity, None);
        let applied = AppliedSettings {
            application: "quip".into(),
            schema_version: 1,
            state_dir: "/state".into(),
            config_dir: "/config".into(),
            daemon: identity.clone(),
            captured: Some(stamp(3)),
            effective_digest: "sha256:effective".into(),
            has_overrides: false,
            applied_at_ms: 1,
        };
        let saved = stamp(3);
        assert!(runs_saved_settings(
            Some(&saved),
            Some(&applied),
            Some(&daemon)
        ));
        // Saved again since the daemon started, which the daemon has not
        // reported applying.
        assert!(!runs_saved_settings(
            Some(&stamp(4)),
            Some(&applied),
            Some(&daemon)
        ));
        // A daemon that applied the later save without a restart runs it,
        // unless part of it waits for one.
        let live = |restart_pending: Vec<String>| {
            running(
                &identity,
                Some(quip_types::LiveSettingsStatus {
                    structural: Some(stamp(3).to_revision()),
                    hot: Some(stamp(4).to_revision()),
                    restart_pending,
                    error: None,
                }),
            )
        };
        assert!(runs_saved_settings(
            Some(&stamp(4)),
            Some(&applied),
            Some(&live(Vec::new()))
        ));
        assert!(!runs_saved_settings(
            Some(&stamp(4)),
            Some(&applied),
            Some(&live(vec!["capacity.auto_probe".into()]))
        ));
        // Started with overrides, recorded by another daemon, with no
        // daemon running, or with no saved settings.
        let overridden = AppliedSettings {
            has_overrides: true,
            ..applied.clone()
        };
        let other = running(
            &quip_types::DaemonIdentity {
                pid: 4_343,
                ..identity.clone()
            },
            None,
        );
        assert!(!runs_saved_settings(
            Some(&saved),
            Some(&overridden),
            Some(&daemon)
        ));
        assert!(!runs_saved_settings(
            Some(&saved),
            Some(&applied),
            Some(&other)
        ));
        assert!(!runs_saved_settings(Some(&saved), Some(&applied), None));
        assert!(!runs_saved_settings(Some(&saved), None, Some(&daemon)));
        let startup = AppliedSettings {
            captured: None,
            ..applied
        };
        assert!(!runs_saved_settings(None, Some(&startup), Some(&daemon)));
    }

    /// The engine check reads the intent with the daemon's parser: an
    /// enabled or unrecorded engine is ok, one `quip engine stop` left
    /// stopped warns with the command that starts it, and an intent the
    /// daemon refuses is the daemon's own error, with advice that depends on
    /// whether the value or the directory is at fault.
    #[test]
    fn the_engine_check_follows_the_intent_the_daemon_honors() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let check = |state: &Path| engine_detail(read_engine_intent(state), state);
        assert_eq!(
            check(&state),
            (
                Status::Ok,
                "The inference engine starts with the daemon; `quip engine stop` has not \
                 stopped it."
                    .into()
            )
        );
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let write = |intent: &[u8]| {
            let path = state.join("inference-engine");
            let _ = std::fs::remove_file(&path);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(intent)
                .unwrap();
        };
        write(b"enabled-v1\n");
        assert_eq!(
            check(&state),
            (
                Status::Ok,
                "The inference engine starts with the daemon (intent enabled-v1).".into()
            )
        );
        write(b"inhibited-v1\n");
        let (status, detail) = check(&state);
        assert_eq!(status, Status::Warning);
        assert_eq!(status.label(), "warn");
        assert_eq!(
            detail,
            "The inference engine is stopped by `quip engine stop` (intent inhibited-v1) and \
             stays stopped across daemon restarts. Run `quip engine start` to use it."
        );
        write(b"probing-v1\n");
        let daemon = read_engine_intent(&state).unwrap_err().to_string();
        assert_eq!(daemon, "invalid managed engine intent");
        let (status, detail) = check(&state);
        assert_eq!(status, Status::Failed);
        assert!(
            detail.starts_with(&format!("{daemon}: the daemon does not start")),
            "{detail}"
        );
        assert!(detail.contains("inference-engine"), "{detail}");

        // A state directory the daemon cannot trust is not the file's fault:
        // the advice keeps an inhibition that holds a shared GPU released.
        write(b"inhibited-v1\n");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        let daemon = read_engine_intent(&state).unwrap_err().to_string();
        let (status, detail) = check(&state);
        assert_eq!(status, Status::Failed);
        assert_eq!(
            detail,
            format!(
                "{daemon}: the daemon cannot read the engine intent in {} and does not start. \
                 Make the directory and its inference-engine file owned by you and private \
                 (`chmod 700` on the directory, `chmod 600` on the file), and keep the file: it \
                 records whether `quip engine stop` stopped the engine.",
                state.display()
            )
        );
        assert!(!detail.contains("Remove"), "{detail}");
    }

    #[test]
    fn the_linux_host_check_shows_unmet_requirements_and_every_notice() {
        let check = |memory_total_kib| {
            candidate_host_detail(&Eligibility::llama(
                &linux_host(memory_total_kib),
                &DisplayGpu,
                EligibilityOptions::default(),
                &GpuChoice::All,
            ))
        };
        let notices = "The GPU is in Exclusive_Process compute mode, so Quip's llama.cpp worker \
                       must be its only compute process. The GPU drives a display, whose memory \
                       use varies and lowers the context Quip can hold.";
        assert_eq!(
            check(65_520_244),
            format!(
                "Managed CUDA inference is still being qualified. This machine meets the RTX \
                 4090 candidate's requirements. {notices}"
            )
        );
        assert_eq!(
            check(32 * 1024 * 1024),
            format!(
                "Managed CUDA inference is still being qualified. System RAM: need at least 60 \
                 GiB; found 32 GiB. {notices}"
            )
        );
    }

    fn goal_report(paused: u64) -> Vec<(Status, String)> {
        let daemon = LifecycleStatus {
            identity: quip_types::DaemonIdentity {
                instance_id: quip_types::CommandId::new(),
                pid: 42,
                state_dir: "/state".into(),
                config_dir: "/config".into(),
                executable: "/bin/quip".into(),
                service_id: None,
            },
            generation: 0,
            admission_open: true,
            operation: None,
            settings: None,
            goals_paused_at_startup: paused,
            update_busy: false,
        };
        let mut report = Report {
            version: "test",
            commit: "unknown",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        check_goals(&mut report, Some(&daemon));
        check_goals(&mut report, None);
        report
            .checks
            .into_iter()
            .inspect(|check| assert_eq!(check.name, "goals"))
            .map(|check| (check.status, check.detail))
            .collect()
    }

    #[test]
    fn doctor_names_the_goals_the_daemon_paused_at_startup() {
        let resume = " Resume any goal still paused with /goal resume in its chat or quip goal SESSION_ID resume.";
        let reports = [1, 3].map(goal_report);
        assert!(
            reports[0]
                == [(
                    Status::Notice,
                    format!(
                        "1 goal paused at startup because goals.resume_after_restart is false.{resume}"
                    )
                )]
        );
        assert!(
            reports[1]
                == [(
                    Status::Notice,
                    format!(
                        "3 goals paused at startup because goals.resume_after_restart is false.{resume}"
                    )
                )]
        );
        // A daemon that paused nothing, or none at all, adds no check.
        assert!(goal_report(0).is_empty());
    }
}
