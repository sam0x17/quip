//! Foreground execution and per-user service commands.

use clap::{Args, Subcommand};
use quip_runtime::{
    RebindChange, RebindOptions, RuntimePaths, ServeOptions, StateGuard,
    service::{ServiceManager, ServiceSpec, SystemCommandRunner, verify_managed_start},
    settings::{
        AuthReference, CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings,
        SettingsError, SettingsSnapshot, SettingsStore,
    },
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum DaemonAction {
    /// Run the daemon in this terminal, using saved settings plus explicit overrides.
    Run(DaemonRun),
    /// Install the owned per-user service registration.
    Install,
    /// Enable and start the installed service.
    Start,
    /// Stop the owned service; active work requires --force.
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// Restart the owned service; active work requires --force.
    Restart {
        #[arg(long)]
        force: bool,
    },
    /// Inspect the owned service registration and daemon lifecycle.
    Status,
    /// Restore the prior owned registration, or remove the first installation; stop it first.
    Rollback,
    /// Bind a moved state directory or another config home; no daemon may run.
    ///
    /// Records --state-dir and --config-dir as the state directory's binding, refusing
    /// while the change would strand settings, a service or agent worktrees, and prints
    /// a JSON report. --remove-stale-service and --rewrite-worktrees repair the service
    /// and the worktrees instead of refusing.
    Rebind(Rebind),
    /// Internal entry used by a verified per-user service registration.
    #[command(hide = true)]
    ServeManaged {
        #[arg(long)]
        service_id: String,
    },
}

#[derive(Args)]
pub struct Rebind {
    /// Required: rebind runs only while no daemon owns the state directory.
    #[arg(long)]
    pub offline: bool,
    /// Rebind without asking for confirmation.
    #[arg(long)]
    pub yes: bool,
    /// Bind a config directory without settings.toml although the previous one has it.
    #[arg(long)]
    pub allow_empty_config: bool,
    /// Make a copied state directory a separate installation.
    #[arg(long)]
    pub independent_copy: bool,
    /// Unload and remove the previous binding's user service, and set aside the service
    /// directory it left in the new config; run `quip daemon install` afterwards.
    #[arg(long)]
    pub remove_stale_service: bool,
    /// Move finished and deleted chats under a moved state directory, such as agents in
    /// its worktrees, along with it; the report lists the `git worktree repair` commands.
    #[arg(long)]
    pub rewrite_worktrees: bool,
}

#[derive(Args, Default)]
pub struct DaemonRun {
    /// Override the full chat-completions URL from settings.
    #[arg(long)]
    pub endpoint: Option<String>,
    /// Override the full tokenizer URL using the generation model's template.
    #[arg(long)]
    pub tokenizer_endpoint: Option<String>,
    /// Read model authentication from this foreground process's environment.
    #[arg(long, conflicts_with = "auth_file")]
    pub auth_env: Option<String>,
    /// Read model authentication from an owner-only credential file.
    #[arg(long, conflicts_with = "auth_env")]
    pub auth_file: Option<PathBuf>,
    /// Override the wire model name served by the configured endpoint.
    #[arg(long)]
    pub model: Option<String>,
    /// Override the context capacity supported by this endpoint and hardware.
    #[arg(long)]
    pub context_tokens: Option<u64>,
    /// Override maximum output tokens, including reasoning.
    #[arg(long)]
    pub output_tokens: Option<u32>,
}

impl DaemonRun {
    fn has_overrides(&self) -> bool {
        self.endpoint.is_some()
            || self.tokenizer_endpoint.is_some()
            || self.auth_env.is_some()
            || self.auth_file.is_some()
            || self.model.is_some()
            || self.context_tokens.is_some()
            || self.output_tokens.is_some()
    }
}

pub(crate) fn preflight_start(paths: &RuntimePaths) -> Result<()> {
    let (_, snapshot) = load_settings(paths)?;
    let settings = snapshot
        .map(|snapshot| snapshot.settings)
        .unwrap_or_default();
    prepare_execution(
        paths,
        &settings,
        std::env::current_exe()?,
        CredentialMode::Service,
    )?;
    Ok(())
}

/// Run only on a real launch, never for a diagnostic read. The model
/// locks and file hashes are blocking and may cover tens of gigabytes.
async fn recover_copied_models(paths: &RuntimePaths, settings: &Settings) -> Result<()> {
    if cfg!(target_os = "macos") && matches!(settings.execution, ExecutionSettings::ManagedOmlx(_))
    {
        let config = paths.config.clone();
        let settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            quip_runtime::engine::omlx::recover_migrated_models(&config, &settings)
        })
        .await??;
    }
    Ok(())
}

fn service_manager(paths: RuntimePaths) -> Result<ServiceManager> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is unset; per-user service commands need the user's home directory")?;
    let spec = ServiceSpec::for_current_user(paths, std::env::current_exe()?, home)?;
    let manager = ServiceManager::new(spec, Arc::new(SystemCommandRunner))?;
    Ok(manager)
}

pub async fn run(paths: RuntimePaths, action: DaemonAction) -> Result<()> {
    match action {
        DaemonAction::Run(options) => {
            foreground(paths, options, CredentialMode::Foreground, None).await
        }
        DaemonAction::Rebind(options) => rebind(paths, options).await,
        DaemonAction::ServeManaged { service_id } => {
            if cfg!(target_os = "linux") {
                service_manager(paths.clone())?
                    .recover_after_reboot(&service_id)
                    .await?;
            }
            let executable = std::env::current_exe()?;
            if !verify_managed_start(&paths, &service_id, &executable)? {
                return Ok(());
            }
            foreground(
                paths,
                DaemonRun::default(),
                CredentialMode::Service,
                Some(service_id),
            )
            .await
        }
        action => {
            // Validate persisted configuration and service-safe authentication
            // before install/start can change the service manager's state.
            if matches!(
                action,
                DaemonAction::Install | DaemonAction::Start | DaemonAction::Restart { .. }
            ) {
                if let (_, Some(saved)) = load_settings(&paths)? {
                    // Only a managed Mac login can be verifying a copy.
                    // For other routes, report configuration and authentication
                    // errors before requiring a home or a service manager.
                    if cfg!(target_os = "macos")
                        && matches!(action, DaemonAction::Start | DaemonAction::Restart { .. })
                        && matches!(saved.settings.execution, ExecutionSettings::ManagedOmlx(_))
                    {
                        service_manager(paths.clone())?
                            .wait_for_model_startup()
                            .await?;
                    }
                    recover_copied_models(&paths, &saved.settings).await?;
                }
                preflight_start(&paths)?;
            }
            // Settings this build reads may hold a table the build a
            // rollback restores refuses.
            let rollback_notice = matches!(action, DaemonAction::Rollback)
                .then(|| load_settings(&paths).ok()?.1)
                .flatten()
                .and_then(|snapshot| rollback_notice(&snapshot.settings));
            let manager = service_manager(paths)?;
            service_action(&manager, action).await?;
            if let Some(notice) = rollback_notice {
                eprintln!("quip: {notice}");
            }
            Ok(())
        }
    }
}

/// What a rollback should say about saved settings that a build from before
/// them refuses: a `[capacity]` table, which is written only when a value
/// differs from its default, with the commands that remove it. Builds from
/// before `capacity.gpus` also refuse that key alone.
fn rollback_notice(settings: &Settings) -> Option<String> {
    let capacity = &settings.capacity;
    let mut commands = Vec::new();
    if capacity.auto_probe != quip_types::AutoProbe::Off {
        commands.push("`quip settings set capacity.auto_probe off`");
    }
    if capacity.allow_partial_offload {
        commands.push("`quip settings set capacity.allow_partial_offload false`");
    }
    let gpus = !capacity.gpus.is_all();
    if gpus {
        commands.push("`quip settings set capacity.gpus all`");
    }
    if commands.is_empty() {
        return None;
    }
    Some(format!(
        "settings.toml has a [capacity] table{}, which builds from before the table{} refuse \
         to read. If the restored registration runs such a build, its daemon will not start \
         until the table is gone; running {} removes it.",
        if gpus { " with capacity.gpus" } else { "" },
        if gpus { " or that key" } else { "" },
        commands.join(" and ")
    ))
}

pub(crate) async fn service_action(manager: &ServiceManager, action: DaemonAction) -> Result<()> {
    let status = match action {
        DaemonAction::Install => {
            let (status, linger) = manager.install_with_linger().await?;
            if let Some(notice) = linger.and_then(quip_runtime::service::Linger::notice) {
                eprintln!("Notice: {notice}");
            }
            status
        }
        DaemonAction::Start => manager.start().await?,
        DaemonAction::Stop { force } => manager.stop(force).await?,
        DaemonAction::Restart { force } => manager.restart(force).await?,
        DaemonAction::Status => manager.status().await?,
        DaemonAction::Rollback => manager.rollback().await?,
        DaemonAction::Run(_) | DaemonAction::ServeManaged { .. } | DaemonAction::Rebind(_) => {
            return Err("foreground entries are not service-control operations".into());
        }
    };
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}

async fn rebind(paths: RuntimePaths, options: Rebind) -> Result<()> {
    if !options.offline {
        return Err(
            "Rebind runs only while no daemon owns this state directory; stop it and pass \
                    --offline."
                .into(),
        );
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or(
        "HOME is unset; rebind needs the user's home directory to check for the previous \
         binding's service",
    )?;
    let rebind = RebindOptions {
        home,
        allow_empty_config: options.allow_empty_config,
        independent_copy: options.independent_copy,
        remove_stale_service: options.remove_stale_service,
        rewrite_worktrees: options.rewrite_worktrees,
    };
    let yes = options.yes;
    let report = tokio::task::spawn_blocking(move || {
        StateGuard::rebind(&paths, &rebind, |change| confirm_rebind(change, yes))
    })
    .await??;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Ask on the terminal unless `--yes` was given. Without a terminal there is
/// no one to ask, so `--yes` is required.
fn confirm_rebind(change: &RebindChange, yes: bool) -> io::Result<bool> {
    if yes {
        return Ok(true);
    }
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(io::Error::other(
            "rebind asks for confirmation; pass --yes to rebind without a terminal",
        ));
    }
    let mut prompt = io::stderr().lock();
    let repairs = planned_repairs(change);
    if !repairs.is_empty() {
        writeln!(prompt, "Rebinding will also:")?;
        for repair in repairs {
            writeln!(prompt, "- {repair}")?;
        }
    }
    write!(
        prompt,
        "Rebind {} to {}? [y/N] ",
        change.state.display(),
        change.config.display()
    )?;
    prompt.flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// What a confirmed rebind removes or moves besides the binding.
fn planned_repairs(change: &RebindChange) -> Vec<String> {
    let mut repairs = Vec::new();
    if let Some(file) = &change.removed_service {
        repairs.push(format!(
            "unload and remove the user service registration {}",
            file.display()
        ));
    }
    if let Some(target) = &change.service_set_aside {
        repairs.push(format!(
            "set {} aside as {}",
            change.config.join("service").display(),
            target.display()
        ));
    }
    match change.rewritten_sessions {
        0 => {}
        count => repairs.push(format!(
            "move {} under {} to {}",
            if count == 1 {
                "1 chat".to_owned()
            } else {
                format!("{count} chats")
            },
            change.previous.state.display(),
            change.state.display()
        )),
    }
    repairs
}

fn load_settings(paths: &RuntimePaths) -> Result<(SettingsStore, Option<SettingsSnapshot>)> {
    let store = SettingsStore::open(&paths.config)?;
    let snapshot = match store.load() {
        Ok(snapshot) => Some(snapshot),
        Err(SettingsError::Missing) => None,
        Err(error) => return Err(error.into()),
    };
    Ok((store, snapshot))
}

pub(crate) fn prepare_execution(
    paths: &RuntimePaths,
    settings: &Settings,
    executable: PathBuf,
    mode: CredentialMode,
) -> quip_runtime::settings::SettingsResult<ServeOptions> {
    let managed_omlx = settings.managed_omlx_plan(&paths.config, executable.clone())?;
    let managed_llama =
        quip_runtime::engine::ManagedLlamaPlan::preflight(settings, paths, executable.clone())?;
    let execution = if managed_omlx.is_some() || managed_llama.is_some() {
        None
    } else {
        settings.execution_config(executable, mode)?
    };
    Ok(ServeOptions {
        guard_model_shells: true,
        media_installer: Some(crate::media::install),
        model_catalog: Some(|config| {
            crate::model_cli::inventory(config, &crate::model_cli::Host::current()).catalog()
        }),
        execution,
        managed_omlx,
        managed_llama,
        ..ServeOptions::default()
    })
}

fn merge(settings: &Settings, options: DaemonRun) -> Result<Settings> {
    let mut settings = settings.clone();
    if !options.has_overrides() {
        return Ok(settings);
    }
    if matches!(settings.execution, ExecutionSettings::JournalOnly) {
        if options.endpoint.is_none() {
            return Err("model overrides require a saved external endpoint or --endpoint".into());
        }
        settings.execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings::default());
    }
    let ExecutionSettings::ExternalQwen(external) = &mut settings.execution else {
        return Err("model overrides require an external endpoint".into());
    };
    if let Some(endpoint) = options.endpoint {
        external.endpoint = endpoint;
    }
    if let Some(endpoint) = options.tokenizer_endpoint {
        external.tokenizer_endpoint = Some(endpoint);
    }
    if let Some(model) = options.model {
        external.additional_models.retain(|id| id != &model);
        external.model = model;
    }
    if let Some(context) = options.context_tokens {
        external.context_tokens = context;
    }
    if let Some(output) = options.output_tokens {
        external.output_tokens = output;
    }
    if let Some(name) = options.auth_env {
        external.auth = Some(AuthReference::Environment { name });
    }
    if let Some(path) = options.auth_file {
        // Preserve symlinks for the strict credential reader to reject. Merely
        // resolving this path against cwd must not canonicalize away a link.
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        external.auth = Some(AuthReference::File { path });
    }
    Ok(settings)
}

async fn foreground(
    paths: RuntimePaths,
    options: DaemonRun,
    mode: CredentialMode,
    service_id: Option<String>,
) -> Result<()> {
    let (store, snapshot) = load_settings(&paths)?;
    let original = snapshot
        .as_ref()
        .map(|snapshot| snapshot.settings.clone())
        .unwrap_or_default();
    let effective = merge(&original, options)?;
    // Resolve credentials and validate the full profile before the daemon
    // acquires its state directory or starts accepting any work.
    let executable = std::env::current_exe()?;
    recover_copied_models(&paths, &effective).await?;
    let options = prepare_execution(&paths, &effective, executable.clone(), mode)?;
    if let Some(plan) = &options.managed_llama {
        for notice in plan.host_notices() {
            eprintln!("quip: {notice}");
        }
    }
    // A previous build may have populated the caches before it could
    // exclude them. Repair the marks on upgrade, before engine launch.
    #[cfg(target_os = "macos")]
    {
        crate::source_update::exclude_existing_target(&paths.config);
        quip_runtime::engine::omlx::exclude_existing_caches(&paths.state);
    }
    let baseline =
        quip_runtime::SettingsBaseline::new(store.clone(), snapshot.clone(), effective.clone());
    let state = paths.state.clone();
    let ready_paths = paths.clone();
    let ready_service_id = service_id.clone();
    let on_ready = Box::new(move |identity: &quip_types::DaemonIdentity| {
        if let Some(service_id) = &ready_service_id {
            let allowed = verify_managed_start(&ready_paths, service_id, &executable)
                .map_err(|error| quip_runtime::RuntimeError::State(error.to_string()))?;
            if !allowed {
                return Err(quip_runtime::RuntimeError::State(
                    "service startup was inhibited before readiness".into(),
                ));
            }
        }
        store
            .record_applied(
                &state,
                snapshot.as_ref(),
                &effective,
                identity,
                quip_runtime::now_ms(),
            )
            .map(|_| ())
            .map_err(|error| quip_runtime::RuntimeError::State(error.to_string()))?;
        if ready_service_id.is_some()
            && let Some(install) = quip_runtime::utilities::ripgrep_after_update(
                &ready_paths,
                &executable,
                crate::source_update::follows_main,
            )
        {
            tokio::spawn(async move {
                if install.await.is_err() {
                    eprintln!(
                        "quip: could not prepare ripgrep. Quip will retry on a later update check."
                    );
                }
            });
        }
        if cfg!(target_os = "linux")
            && ready_service_id.is_some()
            && let Err(error) = service_manager(ready_paths).and_then(|manager| {
                manager.finish_ready_launcher(crate::update_cli::publish)?;
                Ok(())
            })
        {
            eprintln!(
                "quip: could not finish the queued launcher update ({error}). Run `quip update --wait`."
            );
        }
        Ok(())
    });
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    quip_runtime::serve_with_options(
        paths,
        ServeOptions {
            service_id,
            on_ready: Some(on_ready),
            settings: Some(baseline),
            ..options
        },
        async move {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Arguments {
        #[command(subcommand)]
        command: DaemonAction,
    }

    #[test]
    fn absent_flags_do_not_override_persisted_profile() {
        let Arguments {
            command: DaemonAction::Run(options),
        } = Arguments::try_parse_from(["daemon", "run"]).unwrap()
        else {
            panic!("expected run");
        };
        assert!(!options.has_overrides());
        let external = ExternalQwenSettings {
            endpoint: "http://127.0.0.1:8421/v1/chat/completions".into(),
            model: "saved-model".into(),
            context_tokens: 65_536,
            output_tokens: 8_192,
            ..ExternalQwenSettings::default()
        };
        let settings = Settings {
            execution: ExecutionSettings::ExternalQwen(external),
            ..Settings::default()
        };
        let effective = merge(&settings, options).unwrap();
        let ExecutionSettings::ExternalQwen(external) = effective.execution else {
            panic!("saved backend lost");
        };
        assert_eq!(external.model, "saved-model");
        assert_eq!(external.context_tokens, 65_536);
        assert_eq!(external.output_tokens, 8_192);
    }

    /// A rollback names the `[capacity]` keys a build from before the table
    /// refuses, and the commands that remove the table; at the defaults
    /// the table is not written and nothing is said.
    #[test]
    fn a_rollback_names_the_capacity_table_older_builds_refuse() {
        let mut settings = Settings::default();
        assert_eq!(rollback_notice(&settings), None);
        settings.capacity.auto_probe = quip_types::AutoProbe::Idle;
        assert_eq!(
            rollback_notice(&settings).unwrap(),
            "settings.toml has a [capacity] table, which builds from before the table refuse \
             to read. If the restored registration runs such a build, its daemon will not \
             start until the table is gone; running `quip settings set capacity.auto_probe \
             off` removes it."
        );
        settings.capacity.allow_partial_offload = true;
        assert!(rollback_notice(&settings).unwrap().ends_with(
            "running `quip settings set capacity.auto_probe off` and `quip settings set \
             capacity.allow_partial_offload false` removes it."
        ));
        // A GPU choice alone is refused by builds from before that key too.
        let mut settings = Settings::default();
        settings.capacity.gpus = quip_runtime::capacity::host::GpuChoice::listed([
            "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591",
        ]);
        assert_eq!(
            rollback_notice(&settings).unwrap(),
            "settings.toml has a [capacity] table with capacity.gpus, which builds from before \
             the table or that key refuse to read. If the restored registration runs such a \
             build, its daemon will not start until the table is gone; running `quip settings \
             set capacity.gpus all` removes it."
        );
    }

    #[test]
    fn only_explicit_fields_override_saved_settings() {
        let Arguments {
            command: DaemonAction::Run(options),
        } = Arguments::try_parse_from([
            "daemon",
            "run",
            "--model",
            "override",
            "--output-tokens",
            "1024",
        ])
        .unwrap()
        else {
            panic!("expected run");
        };
        let external = ExternalQwenSettings {
            endpoint: "http://127.0.0.1:8421/v1/chat/completions".into(),
            context_tokens: 16_384,
            ..ExternalQwenSettings::default()
        };
        let settings = Settings {
            execution: ExecutionSettings::ExternalQwen(external),
            ..Settings::default()
        };
        let effective = merge(&settings, options).unwrap();
        let ExecutionSettings::ExternalQwen(external) = effective.execution else {
            panic!("saved backend lost");
        };
        assert_eq!(external.model, "override");
        assert_eq!(external.context_tokens, 16_384);
        assert_eq!(external.output_tokens, 1024);
    }

    #[test]
    fn journal_only_requires_endpoint_before_accepting_model_overrides() {
        let Arguments {
            command: DaemonAction::Run(options),
        } = Arguments::try_parse_from(["daemon", "run", "--model", "override"]).unwrap()
        else {
            panic!("expected run");
        };
        assert!(merge(&Settings::default(), options).is_err());
        let effective = merge(&Settings::default(), DaemonRun::default()).unwrap();
        assert!(matches!(
            effective.execution,
            ExecutionSettings::JournalOnly
        ));
        let Arguments {
            command: DaemonAction::Run(options),
        } = Arguments::try_parse_from([
            "daemon",
            "run",
            "--endpoint",
            "http://127.0.0.1:8421/v1/chat/completions",
        ])
        .unwrap()
        else {
            panic!("expected run");
        };
        assert!(matches!(
            merge(&Settings::default(), options).unwrap().execution,
            ExecutionSettings::ExternalQwen(_)
        ));
    }

    #[test]
    fn the_confirmation_names_what_a_rebind_removes_and_moves() {
        let Arguments {
            command: DaemonAction::Rebind(options),
        } = Arguments::try_parse_from([
            "daemon",
            "rebind",
            "--offline",
            "--remove-stale-service",
            "--rewrite-worktrees",
        ])
        .unwrap()
        else {
            panic!("expected rebind");
        };
        assert!(options.offline && options.remove_stale_service && options.rewrite_worktrees);
        assert!(!options.yes && !options.allow_empty_config && !options.independent_copy);

        let mut change = RebindChange {
            previous: quip_runtime::binding::BoundPaths {
                state: "/old/state".into(),
                config: "/config".into(),
            },
            state: "/new/state".into(),
            config: "/config".into(),
            state_changed: true,
            rewritten_sessions: 0,
            removed_service: None,
            service_set_aside: None,
            warnings: Vec::new(),
            next_steps: Vec::new(),
        };
        assert!(planned_repairs(&change).is_empty());
        change.removed_service = Some("/home/LaunchAgents/io.quip.daemon.x.plist".into());
        change.service_set_aside = Some("/config/service.rebound-7".into());
        change.rewritten_sessions = 2;
        assert_eq!(
            planned_repairs(&change),
            [
                "unload and remove the user service registration \
                 /home/LaunchAgents/io.quip.daemon.x.plist",
                "set /config/service aside as /config/service.rebound-7",
                "move 2 chats under /old/state to /new/state",
            ]
        );
    }

    #[test]
    fn authentication_overrides_are_mutually_exclusive() {
        assert!(
            Arguments::try_parse_from([
                "daemon",
                "run",
                "--auth-env",
                "TOKEN",
                "--auth-file",
                "/tmp/token"
            ])
            .is_err()
        );
    }
}
