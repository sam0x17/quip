use crate::provider_cli;
use quip_runtime::{
    AppliedSettings, AppliedState, Client, CredentialMode, ExecutionSettings, RuntimeError,
    RuntimePaths, Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore,
    applied_state,
    capacity::{CapacityTarget, grouped},
    engine::omlx::{OmlxError, provision},
    goals_paused_notice, lifecycle_status,
    service::{
        CommandRunner, ManagerState, ServiceError, ServiceManager, ServiceSpec, ServiceStatus,
        SystemCommandRunner,
    },
    settings::AgentsRead,
};
use quip_runtime::{
    providers::ProcessSpawner,
    settings::{ProviderEnabled, ProvidersSettings},
};
use quip_types::{ClientAction, ErrorCode, LifecycleStatus, ProviderState, ServerResult};
use serde::Serialize;
use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

mod environments;

#[derive(Debug)]
pub(crate) struct ChecksFailed;

impl std::fmt::Display for ChecksFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("one or more local checks failed")
    }
}

impl std::error::Error for ChecksFailed {}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    Notice,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Notice => "notice",
            Self::Failed => "failed",
        }
    }
}

#[derive(Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    detail: String,
}

#[derive(Serialize)]
struct Report {
    version: &'static str,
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
    let mut report = Report {
        version: env!("CARGO_PKG_VERSION"),
        os: env::consts::OS,
        architecture: env::consts::ARCH,
        checks: Vec::new(),
    };
    check_host(&mut report);
    check_tools(&mut report, &executable);
    let (daemon, service) = tokio::join!(
        inspect_daemon(paths),
        inspect_service(paths, executable.clone())
    );
    let live_context = daemon
        .as_ref()
        .ok()
        .and_then(|daemon| daemon.as_ref()?.context_tokens);
    let status = report_daemon(
        &mut report,
        daemon.map(|daemon| daemon.map(|live| live.status)),
    );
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
        live_context,
    );
    check_goals(&mut report, status.as_ref());
    check_providers(&mut report, paths).await;
    environments::check(&mut report, paths).await;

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

fn check_host(report: &mut Report) {
    let (status, detail) = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        match provision::probe_host() {
            Ok(host) => (
                Status::Ok,
                format!(
                    "macOS {} and {} GiB of unified memory meet oMLX setup requirements.",
                    host.macos_major,
                    host.memory_bytes >> 30
                ),
            ),
            Err(error) => (Status::Notice, error.to_string()),
        }
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let module = if Path::new("/sys/module/nvidia").is_dir()
            || Path::new("/proc/driver/nvidia/version").is_file()
        {
            "NVIDIA kernel module detected."
        } else {
            "NVIDIA kernel module absent."
        };
        (
            Status::Notice,
            format!("Managed CUDA inference is still being qualified. {module}"),
        )
    } else {
        (
            Status::Notice,
            "Managed oMLX requires native Apple Silicon macOS.".into(),
        )
    };
    report.record("managed_backend_host", status, detail);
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

/// The running daemon's lifecycle status and, when it executes turns, the
/// daemon-wide context ceiling it applied at startup.
struct LiveDaemon {
    status: LifecycleStatus,
    context_tokens: Option<u64>,
}

async fn inspect_daemon(paths: &RuntimePaths) -> Result<Option<LiveDaemon>, &'static str> {
    tokio::time::timeout(Duration::from_secs(4), async {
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
        Ok(Some(LiveDaemon {
            status,
            context_tokens,
        }))
    })
    .await
    .map_err(|_| "The daemon status request timed out.")?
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
        ManagerState::Unloaded => "unloaded",
    };
    let (status, detail) = if service.pending.is_some() {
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
    check_claude(report, paths, &settings, &spawner).await;
    check_codex(report, paths, &settings, &spawner).await;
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

/// Local ids under a provider's reserved prefix are hidden while it is
/// enabled (EP §6.1, §15 Q11).
fn reserved_ids(
    report: &mut Report,
    paths: &RuntimePaths,
    check: &'static str,
    prefix: &str,
    name: &str,
) {
    let Ok(catalog) = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .and_then(|snapshot| snapshot.settings.chat_model_catalog(&paths.state))
    else {
        return;
    };
    for model in catalog
        .models
        .iter()
        .filter(|model| model.id.starts_with(prefix))
    {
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

async fn check_claude(
    report: &mut Report,
    paths: &RuntimePaths,
    settings: &ProvidersSettings,
    spawner: &ProcessSpawner,
) {
    if settings.claude.enabled == ProviderEnabled::Off {
        report.record(
            "providers.claude",
            Status::Notice,
            "Claude models are disabled in settings ([providers.claude] enabled = \"off\").",
        );
        return;
    }
    let mut claude = match provider_cli::resolve(settings, None) {
        Ok(claude) => claude,
        Err(error) => {
            report.record("providers.claude", Status::Notice, error.to_string());
            return;
        }
    };
    let (checks, _) =
        provider_cli::claude_checks(&mut claude, spawner, provider_cli::Mode::Doctor).await;
    record_checks(
        report,
        checks,
        settings.claude.enabled == ProviderEnabled::On,
    );
    if claude.state() != ProviderState::Disabled {
        reserved_ids(report, paths, "providers.claude.ids", "claude/", "Claude");
    }
}

async fn check_codex(
    report: &mut Report,
    paths: &RuntimePaths,
    settings: &ProvidersSettings,
    spawner: &ProcessSpawner,
) {
    if settings.codex.enabled == ProviderEnabled::Off {
        report.record(
            "providers.codex",
            Status::Notice,
            "Codex models are disabled in settings ([providers.codex] enabled = \"off\").",
        );
        return;
    }
    let mut codex = match provider_cli::resolve_codex(settings, None, spawner) {
        Ok(codex) => codex,
        Err(error) => {
            report.record("providers.codex", Status::Notice, error.to_string());
            return;
        }
    };
    let (checks, _) =
        provider_cli::codex_checks(&mut codex, spawner, provider_cli::Mode::Doctor).await;
    record_checks(
        report,
        checks,
        settings.codex.enabled == ProviderEnabled::On,
    );
    if codex.state() != ProviderState::Disabled {
        reserved_ids(report, paths, "providers.codex.ids", "codex/", "Codex");
    }
}

fn check_settings(
    report: &mut Report,
    paths: &RuntimePaths,
    executable: &Path,
    daemon: Option<&LifecycleStatus>,
    credential_mode: CredentialMode,
    live_context: Option<u64>,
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
    match store.load_applied(&paths.state) {
        Ok(record) => check_applied(
            report,
            snapshot.as_ref().map(|snapshot| &snapshot.stamp),
            record.as_ref(),
            daemon,
        ),
        Err(error) => report.record("applied_settings", Status::Failed, error.to_string()),
    }

    if let Some(snapshot) = snapshot {
        check_backend(
            report,
            &snapshot.settings,
            paths,
            executable,
            credential_mode,
        );
        check_context(report, &snapshot.settings, paths, live_context);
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
}

/// Report the requested and effective context ceilings and why they differ.
/// The daemon resolves its ceiling when it starts, so a running daemon can
/// still use an older value than the saved settings and receipts produce.
fn check_context(
    report: &mut Report,
    settings: &Settings,
    paths: &RuntimePaths,
    live_context: Option<u64>,
) {
    let Some(target) = CapacityTarget::for_settings(settings) else {
        return;
    };
    let capacity = target.resolve(&paths.state);
    let mut status = if capacity.ignored.is_some() {
        Status::Notice
    } else {
        Status::Ok
    };
    let applies = if live_context == Some(capacity.limit) {
        "the running daemon uses"
    } else {
        "the next daemon start uses"
    };
    let mut detail = format!(
        "Requested {} tokens; {applies} an effective ceiling of {} tokens ({}).",
        grouped(capacity.configured),
        grouped(capacity.limit),
        capacity.cause()
    );
    if let Some(live) = live_context.filter(|live| *live != capacity.limit) {
        status = Status::Notice;
        detail.push_str(&format!(
            " The running daemon uses {} tokens; it reads settings and capacity receipts when it starts.",
            grouped(live)
        ));
    }
    detail.push_str(" Chats can choose a lower ceiling in /model.");
    report.record("context", status, detail);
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
                        "Managed oMLX preflight passed for {} ({} instances). Weights match the local verification receipt.",
                        managed.model, managed.instances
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
    use quip_runtime::service::{CommandFuture, CommandOutput, ManagerCommand};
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
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let store = SettingsStore::open(&config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let file = config.join("settings.toml");
        std::fs::write(&file, text).unwrap();
        let error = store.load().unwrap_err();
        let mut report = Report {
            version: "test",
            os: "linux",
            architecture: "x86_64",
            checks: Vec::new(),
        };
        check_agent_settings(&mut report, &store, &error);
        report
            .checks
            .iter()
            .find(|check| check.name == "agent_settings")
            .map(|check| (check.status, check.detail.clone()))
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
        };
        let mut report = Report {
            version: "test",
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
