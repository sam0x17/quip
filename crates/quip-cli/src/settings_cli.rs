use crate::exit::{CliExit, ExitCode};
use clap::{Args, Subcommand};
use quip_runtime::{
    AppliedState, ApplyClass, Client, MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES, RuntimePaths,
    Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore, applied_state,
    capacity::host::HostFacts,
    lifecycle_status,
    settings::{
        PromptTooLarge,
        apply::{APPLY_CLASSES, activation, changes},
    },
};
use quip_tui::settings::PermissionsProblem;
use quip_types::{AgentPermissions, LifecycleStatus};
use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::io::AsyncReadExt;

mod gpus;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum SettingsAction {
    /// Create settings without replacing an existing file; defaults to journal-only mode.
    Init(Initialize),
    /// Print exact TOML, or JSON with desired and last-applied metadata.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Edit a private copy, then validate and commit if the original has not changed.
    Edit(Edit),
    /// Replace a TOML document or update the custom system prompt.
    Update(Update),
    /// Set one setting by its dotted path, such as `ui.tui_mode regular`,
    /// `capacity.gpus 0,1`, `capacity.gpus 0:75%,1:100%` or `capacity.gpus all`.
    ///
    /// `execution.os_reserve_percent 30` leaves 30% of unified memory on macOS
    /// or 30% of each selected GPU’s VRAM on Linux for the OS and other apps.
    /// Enter 0 to 99, or use --unset for the default (macOS 25%, Linux 0%).
    Set(SetSetting),
    /// Report whether the running daemon has applied the saved settings.
    Apply,
    /// Print the agent permissions, or set them: full, no-shell or read-only.
    Permissions(SetPermissions),
}

#[derive(Args)]
pub struct SetPermissions {
    /// The preset to set. Without one, print the permissions in force.
    #[arg(value_parser = ["full", "no-shell", "read-only"])]
    preset: Option<String>,
}

#[derive(Args)]
pub struct SetSetting {
    /// A dotted TOML key. Quote a key that contains a dot: 'thinking.models."qwen3.5"'.
    path: String,
    /// A TOML literal, such as false, 5 or "text"; anything else is text.
    #[arg(required_unless_present = "unset", allow_hyphen_values = true)]
    value: Option<String>,
    /// Remove the setting, which returns it to its default.
    #[arg(long, conflicts_with = "value")]
    unset: bool,
    #[command(flatten)]
    expected: Expected,
}

fn boolean(key: &str, value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{key} is true or false, not {value:?}").into()),
    }
}

/// What `quip settings set` refuses before it writes `value` at `path`,
/// with a reason the settings alone cannot give: a value the key does not
/// take, or a key that changes nothing for the configured backend. Other
/// paths are left to the settings.
fn check_set(settings: &Settings, path: &str, value: Option<&str>) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    match path {
        "capacity.auto_probe" => {
            quip_types::AutoProbe::parse(value)
                .ok_or_else(|| format!("{path} is prompt, idle or off, not {value:?}"))?;
        }
        "capacity.allow_partial_offload" => {
            if boolean(path, value)?
                && !matches!(
                    settings.execution,
                    quip_runtime::ExecutionSettings::ManagedLlamaCpp(_)
                )
            {
                return Err(format!(
                    "{path} applies to managed llama.cpp, which can put part of the model on \
                     the CPU; it changes nothing for this backend"
                )
                .into());
            }
        }
        "execution.os_reserve_percent" if settings.execution.managed_model().is_none() => {
            return Err(format!("{path} applies only to a managed model").into());
        }
        "execution.qwen4_ple_ssd_offload" => {
            boolean(path, value)?;
            match &settings.execution {
                quip_runtime::ExecutionSettings::ManagedOmlx(_) => {}
                quip_runtime::ExecutionSettings::ManagedLlamaCpp(managed)
                    if quip_models::catalog::catalog_entry(&managed.model).is_some_and(
                        |entry| entry.family == quip_models::catalog::QWEN4_FAMILY,
                    ) =>
                {
                    return Err(format!(
                        "{path} applies to managed oMLX. Managed llama.cpp maps Qwen4's \
                         embeddings from the GGUF file (SSD-backed embeddings are always on)"
                    )
                    .into());
                }
                _ => return Err(format!("{path} applies to managed oMLX only").into()),
            }
        }
        _ => {}
    }
    Ok(())
}

/// Reject a reserve that would make the next daemon launch impossible.
/// A settings file for another platform still has its static validation.
pub(crate) fn check_mac_reserve(
    percent: u8,
    instances: Option<std::num::NonZeroU32>,
) -> std::result::Result<(), String> {
    check_mac_reserve_on(HostFacts::detect, percent, instances)
}

fn check_mac_reserve_on(
    read_host: fn() -> HostFacts,
    percent: u8,
    instances: Option<std::num::NonZeroU32>,
) -> std::result::Result<(), String> {
    if let Some(bytes) = read_host().mac().and_then(|mac| mac.memory_bytes) {
        check_mac_limit(
            bytes,
            percent,
            instances.map_or(1, std::num::NonZeroU32::get),
        )?;
    }
    Ok(())
}

fn check_mac_limit(bytes: u64, percent: u8, copies: u32) -> std::result::Result<(), String> {
    use quip_runtime::engine::omlx::maximum_instances_for_reserve;
    let limit = maximum_instances_for_reserve(bytes, percent);
    // A machine too small at *any* reserve can't run managed oMLX locally.
    if copies > limit && maximum_instances_for_reserve(bytes, 0) > 0 {
        if limit == 0 {
            return Err(format!(
                "Reserving {percent}% leaves too little RAM for one model. Choose a lower percentage."
            ));
        }
        return Err(format!(
            "Reserving {percent}% leaves room for at most {limit} model copies. Lower the instance count or the reserve."
        ));
    }
    Ok(())
}

fn check_reserve_change(
    before: &Settings,
    after: &Settings,
    read_host: fn() -> HostFacts,
) -> Result<()> {
    use quip_runtime::ExecutionSettings::ManagedOmlx;
    let ManagedOmlx(new) = &after.execution else {
        return Ok(());
    };
    // A migrated pin may no longer fit. Keep unrelated edits possible,
    // but check the combined limit on entry and with either setting order.
    if let ManagedOmlx(old) = &before.execution
        && old.os_reserve_percent == new.os_reserve_percent
        && old.instances == new.instances
    {
        return Ok(());
    }
    check_mac_reserve_on(read_host, new.os_reserve_percent, new.instances)?;
    Ok(())
}

/// Check a live default against the proposed storage location. Keep the
/// download lock until the write finishes so removal cannot race the save.
fn check_default_model<F: FnOnce() -> crate::model_cli::Host>(
    config: &std::path::Path,
    before: &Settings,
    after: &Settings,
    host: F,
) -> Result<Option<impl Drop + use<F>>> {
    use crate::model_cli::Platform;
    let Some(id) = after.execution.managed_model() else {
        return Ok(None);
    };
    if before.execution.mode() != after.execution.mode()
        || before.execution.managed_model() == Some(id)
    {
        return Ok(None);
    }
    let host = host();
    let Some(platform) = host
        .platform
        .filter(|platform| Some(*platform) == Platform::managed(&after.execution))
    else {
        return Ok(None);
    };
    let store = SettingsStore::open(config)?;
    let guard = store.lock_model_download(id).map_err(|error| match error {
        SettingsError::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            "Wait for the running setup or model download, then retry.".to_owned()
        }
        other => other.to_string(),
    })?;
    let location = after.model_storage.destination(config, id)?;
    crate::model_cli::check_model_destination(after, config, id, &location)?;
    if platform.verified(config, id, &location).is_none() {
        let entry = quip_models::catalog::catalog_entry(id).ok_or("unknown default model")?;
        let inventory = crate::model_cli::inventory(config, &host);
        let remedy = if before.model_storage.destination(config, id)? != location {
            "Save the storage change first, then install it"
        } else {
            "Install it"
        };
        return Err(format!(
            "{id} is not installed, so the engine cannot serve it. {remedy} with `{}`, then \
             save the change again. The settings were not changed.",
            inventory.download_command(entry)
        )
        .into());
    }
    Ok(Some(guard))
}

fn update_document(
    paths: &RuntimePaths,
    store: &SettingsStore,
    before: &Settings,
    expected: &SettingsStamp,
    document: &str,
    read_host: fn() -> HostFacts,
) -> Result<SettingsSnapshot> {
    let after = Settings::from_toml(document)?;
    check_reserve_change(before, &after, read_host)?;
    let _guard = check_default_model(&paths.config, before, &after, model_host)?;
    Ok(store.update_document(expected, document)?)
}

/// The host a new default model is checked on: this build's platform. The
/// earlier install does not count, since `/model` installs from it too.
fn model_host() -> crate::model_cli::Host {
    crate::model_cli::Host {
        platform: crate::model_cli::Platform::current(),
        legacy: None,
        defaults: RuntimePaths::from_environment().ok(),
    }
}

#[derive(Args)]
pub struct Initialize {
    /// Read the initial TOML document from stdin.
    #[arg(long, conflicts_with = "file")]
    stdin: bool,
    /// Read the initial TOML document from this file; '-' means stdin.
    #[arg(long)]
    file: Option<PathBuf>,
}

#[derive(Args, Default)]
pub struct Expected {
    /// Reject changes since this revision. Use the matching digest from show --json.
    #[arg(long, alias = "revision", requires = "expected_digest")]
    expected_revision: Option<u64>,
    #[arg(long, alias = "digest", requires = "expected_revision")]
    expected_digest: Option<String>,
}

impl Expected {
    fn check(&self, current: &SettingsStamp) -> Result<SettingsStamp> {
        let expected = match (self.expected_revision, self.expected_digest.as_ref()) {
            (None, None) => current.clone(),
            (Some(revision), Some(digest)) => SettingsStamp {
                revision,
                digest: digest.clone(),
            },
            _ => return Err("both --expected-revision and --expected-digest are required".into()),
        };
        if expected.revision != current.revision || expected.digest != current.digest {
            return Err("settings changed since the expected revision and digest; inspect settings show --json before retrying".into());
        }
        Ok(expected)
    }
}

#[derive(Args)]
pub struct Edit {
    /// Read edited TOML from stdin instead of opening an editor.
    #[arg(long, conflicts_with = "editor")]
    stdin: bool,
    /// Editor command and arguments. Defaults to VISUAL, EDITOR, then vi.
    #[arg(long)]
    editor: Option<String>,
    #[command(flatten)]
    expected: Expected,
}

#[derive(Args)]
#[group(required = true, multiple = false, args = ["stdin", "file", "system_prompt_stdin"])]
pub struct Update {
    /// Read the complete replacement TOML document from stdin.
    #[arg(long)]
    stdin: bool,
    /// Read replacement TOML from this file; '-' means stdin.
    #[arg(long)]
    file: Option<PathBuf>,
    /// Read only the appended custom system prompt from stdin, preserving other settings.
    #[arg(long)]
    system_prompt_stdin: bool,
    #[command(flatten)]
    expected: Expected,
}

pub async fn run(paths: RuntimePaths, action: SettingsAction) -> Result<()> {
    run_with(paths, action, HostFacts::detect, gpus::HostGpus::system).await
}

/// [`run`], with `host_gpus` reading this host's GPUs for `quip settings
/// set capacity.gpus`.
async fn run_with(
    paths: RuntimePaths,
    action: SettingsAction,
    read_host: fn() -> HostFacts,
    host_gpus: fn(&RuntimePaths, &Settings, &HostFacts) -> gpus::HostGpus,
) -> Result<()> {
    let store = SettingsStore::open(&paths.config)?;
    match action {
        SettingsAction::Init(options) => {
            let settings = if options.stdin || options.file.is_some() {
                Settings::from_toml(&read_document(options.file).await?)?
            } else {
                Settings::default()
            };
            check_reserve_change(&Settings::default(), &settings, read_host)?;
            receipt(&paths, &Settings::default(), &store.initialize(settings)?).await?;
        }
        SettingsAction::Show { json } => {
            let snapshot = store.load()?;
            if json {
                let applied = store.load_applied(&paths.state)?;
                let live = inspect(&paths).await.map(|status| {
                    serde_json::json!({
                        "applied": applied_state(Some(&snapshot.stamp), applied.as_ref(), &status),
                        "settings": status.settings,
                    })
                });
                // A row for one execution mode names it.
                use quip_runtime::settings::apply::MODE_CLASSES;
                let classes: Vec<_> = APPLY_CLASSES
                    .iter()
                    .map(|(path, class)| serde_json::json!({"path": path, "class": class}))
                    .chain(MODE_CLASSES.iter().map(|(mode, path, class)| {
                        serde_json::json!({"path": path, "class": class, "mode": mode})
                    }))
                    .collect();
                write_json(serde_json::json!({
                    "desired_stamp": snapshot.stamp,
                    "settings": snapshot.settings,
                    "applied_record": applied,
                    "apply_classes": classes,
                    "live": live,
                }))?;
            } else {
                std::io::stdout().write_all(snapshot.toml.as_bytes())?;
                std::io::stdout().flush()?;
            }
        }
        SettingsAction::Update(options) => {
            let current = store.load()?;
            let expected = options.expected.check(&current.stamp)?;
            let updated = if options.system_prompt_stdin {
                let mut settings = current.settings.clone();
                settings.system_prompt = read_prompt(tokio::io::stdin()).await?;
                store.update(&expected, settings)?
            } else {
                let document = read_document(options.file).await?;
                update_document(
                    &paths,
                    &store,
                    &current.settings,
                    &expected,
                    &document,
                    read_host,
                )?
            };
            receipt(&paths, &current.settings, &updated).await?;
        }
        SettingsAction::Set(options) => {
            let current = store.load()?;
            let expected = options.expected.check(&current.stamp)?;
            let value = (!options.unset)
                .then_some(options.value.as_deref())
                .flatten();
            let host = std::cell::LazyCell::new(read_host);
            let prepared = if options.path == "capacity.gpus" {
                gpus::prepare(&current.settings, value, || {
                    host_gpus(&paths, &current.settings, &host)
                })?
            } else {
                check_set(&current.settings, &options.path, value)?;
                gpus::Prepared {
                    value: value.map(str::to_owned),
                    ..gpus::Prepared::default()
                }
            };
            let value = prepared.value.as_deref();
            let updated = {
                let after = current.preview_set(&options.path, value)?;
                check_reserve_change(&current.settings, &after, read_host)?;
                let _guard =
                    check_default_model(&paths.config, &current.settings, &after, model_host)?;
                store.set(&expected, &options.path, value)?
            };
            let mut receipt = receipt_json(&paths, &current.settings, &updated).await?;
            let mut notes: Vec<String> = prepared
                .engine
                .iter()
                .map(|engine| gpus::engine_note(&paths, &updated.settings, engine, &host))
                .collect();
            notes.extend(prepared.notes);
            if !notes.is_empty() {
                match receipt["notes"].as_array_mut() {
                    Some(existing) => existing.extend(notes.into_iter().map(Into::into)),
                    None => receipt["notes"] = notes.into(),
                }
            }
            // A memory mode the last probe validated applies its ceiling
            // once the daemon runs the new settings, without a new probe.
            if let Some((run_id, mode, tokens)) =
                crate::settings_tui::measured_alternative(&paths, &updated.settings)
            {
                receipt["measured_candidate"] = serde_json::json!({
                    "run_id": run_id,
                    "memory": mode,
                    "context_tokens": tokens,
                    "apply": format!("quip probe --apply {run_id}"),
                });
            }
            write_json(receipt)?;
        }
        SettingsAction::Apply => apply(&paths, &store).await?,
        SettingsAction::Permissions(options) => {
            println!(
                "{}",
                permissions(&paths, &store, options.preset.as_deref())?
            );
        }
        SettingsAction::Edit(options) => {
            if !options.stdin
                && (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal())
            {
                return Err("settings edit requires a terminal; use --stdin or settings update --file PATH when redirected".into());
            }
            let current = store.load()?;
            let expected = options.expected.check(&current.stamp)?;
            let document = if options.stdin {
                read_document(None).await?
            } else {
                edit_document(&current.toml, options.editor).await?
            };
            let updated = update_document(
                &paths,
                &store,
                &current.settings,
                &expected,
                &document,
                read_host,
            )?;
            receipt(&paths, &current.settings, &updated).await?;
        }
    }
    Ok(())
}

async fn receipt(
    paths: &RuntimePaths,
    before: &Settings,
    snapshot: &SettingsSnapshot,
) -> Result<()> {
    write_json(receipt_json(paths, before, snapshot).await?)
}

/// `changes` gives each changed key's class in this build, and `activation`
/// when the slowest change applies, or `none`. A running daemon from before
/// live settings reads `next_turn` settings only when it starts, so the
/// receipt asks the daemon before it says `next_turn`. `notes`, present only
/// when it has any, says what a change needs before it can take effect.
async fn receipt_json(
    paths: &RuntimePaths,
    before: &Settings,
    snapshot: &SettingsSnapshot,
) -> Result<serde_json::Value> {
    let changes = changes(before, &snapshot.settings)?;
    let mut activation = activation(&changes);
    if activation == ApplyClass::NextTurn.label()
        && inspect(paths)
            .await
            .is_some_and(|status| status.settings.is_none())
    {
        activation = ApplyClass::DaemonStart.label();
    }
    let mut receipt = serde_json::json!({
        "desired_stamp": snapshot.stamp,
        "activation": activation,
        "changes": changes,
    });
    let notes = receipt_notes(before, &snapshot.settings);
    if !notes.is_empty() {
        receipt["notes"] = notes.into();
    }
    Ok(receipt)
}

/// The daemon starts a browser only from `lightpanda_executable`, so the
/// Lightpanda switch has no tools to turn on without one. `/settings`
/// refuses to turn it on then; a receipt says so when a save turns it on,
/// or removes the executable while it is on.
const LIGHTPANDA_WITHOUT_EXECUTABLE: &str = "Lightpanda is on, but no lightpanda_executable is set, so the daemon offers no browser tools. Run quip setup, which installs Lightpanda while the switch is on, or set lightpanda_executable; either takes effect when the daemon next starts.";

fn receipt_notes(before: &Settings, after: &Settings) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if after.lightpanda
        && after.lightpanda_executable.is_none()
        && (!before.lightpanda || before.lightpanda_executable.is_some())
    {
        notes.push(LIGHTPANDA_WITHOUT_EXECUTABLE);
    }
    notes
}

/// The running daemon's lifecycle status, or `None` when no daemon answers
/// within two seconds.
async fn inspect(paths: &RuntimePaths) -> Option<LifecycleStatus> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = Client::connect(paths).await.ok()?;
        lifecycle_status(&mut client).await.ok()
    })
    .await
    .ok()
    .flatten()
}

/// The saved settings, `None` without a file, or the error that keeps this
/// build from reading them.
fn load_saved(
    store: &SettingsStore,
) -> std::result::Result<Option<SettingsSnapshot>, SettingsError> {
    match store.load() {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(SettingsError::Missing) => Ok(None),
        Err(error) => Err(error),
    }
}

/// An inspection makes the daemon read the saved file, so settings that do
/// not need a restart are in effect when this reports them applied. A saved
/// file this build cannot read needs a fix, whether or not a daemon answers.
async fn apply(paths: &RuntimePaths, store: &SettingsStore) -> Result<()> {
    let mut saved = load_saved(store);
    let Some(mut status) = inspect(paths).await else {
        return Err(match saved {
            Err(error) => CliExit::new(
                ExitCode::Blocked,
                format!("the saved settings cannot be read, so the next daemon start fails: {error}"),
            ),
            Ok(_) => CliExit::new(
                ExitCode::Unreachable,
                "no daemon answered at the selected state directory; it reads the saved settings when it starts",
            ),
        }
        .into());
    };
    let state_of = |saved: &std::result::Result<Option<SettingsSnapshot>, SettingsError>,
                    status: &LifecycleStatus| {
        let desired = saved.as_ref().ok().and_then(Option::as_ref);
        Ok::<_, SettingsError>(applied_state(
            desired.map(|snapshot| &snapshot.stamp),
            store.load_applied(&paths.state)?.as_ref(),
            status,
        ))
    };
    let mut state = state_of(&saved, &status)?;
    // The file can change between reading it and the inspection. Compare
    // once more with what the daemon read.
    if state == AppliedState::Pending && status.settings.is_some() && saved.is_ok() {
        saved = load_saved(store);
        status = inspect(paths).await.unwrap_or(status);
        state = state_of(&saved, &status)?;
    }
    let desired = saved.as_ref().ok().and_then(Option::as_ref);
    write_json(serde_json::json!({
        "desired_stamp": desired.map(|snapshot| &snapshot.stamp),
        "applied": state,
        "live": status.settings,
    }))?;
    if let Err(error) = saved {
        return Err(CliExit::new(
            ExitCode::Blocked,
            format!("the saved settings cannot be read, and the daemon keeps the settings it last read: {error}"),
        )
        .into());
    }
    let message = match &state {
        AppliedState::Started | AppliedState::AppliedLive => return Ok(()),
        AppliedState::RestartRequired { paths } => format!(
            "saved changes to {} take effect at the next daemon start; run `quip daemon restart` or restart the foreground daemon",
            paths.join(", ")
        ),
        AppliedState::Overrides {
            changes_applied: true,
        } => "the daemon runs with command-line overrides of [execution], and every change saved since it started is in effect; restart it without the overrides to use the saved execution settings".into(),
        AppliedState::Overrides {
            changes_applied: false,
        } => "the daemon runs with command-line overrides; restart it without them to apply the saved settings".into(),
        AppliedState::Invalid { error } => format!(
            "the daemon cannot read the saved settings and keeps its last valid ones: {error}"
        ),
        AppliedState::Pending | AppliedState::Unrecorded => "the daemon has not applied the saved settings; restart it to apply them".into(),
    };
    Err(CliExit::new(ExitCode::Blocked, message).into())
}

/// `quip settings permissions`: the line that reports the agent permissions
/// in force, or that sets the preset `preset`. It writes only
/// `[agents.permissions]`, as `/permissions` does, so it works while other
/// settings keep a whole save from working.
fn permissions(
    paths: &RuntimePaths,
    store: &SettingsStore,
    preset: Option<&str>,
) -> Result<String> {
    let name = |permissions: AgentPermissions| match permissions.preset_name() {
        Some(name) => name.to_owned(),
        None => format!("custom ({})", permissions.summary()),
    };
    let Some(preset) = preset else {
        let problem = match crate::settings_tui::saved_agent_permissions(paths) {
            Ok(permissions) => return Ok(format!("Agent permissions: {}", name(permissions))),
            Err(problem) => problem,
        };
        // Say that a preset still works only when the writer takes the file.
        let message = match store.agent_permissions_refusal() {
            Some(refusal) => format!("the agent permissions cannot be shown: {refusal}"),
            None => format!(
                "the agent permissions cannot be shown while settings.toml cannot be read whole{}; quip doctor shows where, and quip settings permissions <preset> still sets them",
                problem
                    .map(|problem| format!(" ({})", problem.reason()))
                    .unwrap_or_default()
            ),
        };
        return Err(CliExit::new(ExitCode::Blocked, message).into());
    };
    let permissions = AgentPermissions::preset(preset).ok_or_else(|| {
        format!("unknown permission preset {preset:?}; use full, no-shell or read-only")
    })?;
    let written = store
        .set_agent_permissions(permissions)
        .map_err(|error| CliExit::new(ExitCode::Blocked, error.to_string()))?;
    // The daemon holding, or a file it reads in part, decides whether the
    // permissions apply as written; a client cannot see more than that.
    let problem = written
        .held
        .map(PermissionsProblem::Held)
        .or(written.unread.map(PermissionsProblem::Unread));
    let mut notes = vec![match (&problem, written.changed) {
        (_, false) => "They were already set.".to_owned(),
        (None, true) => "They apply at the next tool call.".to_owned(),
        (Some(problem), true) => problem.note(),
    }];
    if written.changed {
        notes.push(permissions.change_notes(written.previous));
    } else if let Some(problem) = &problem {
        notes.push(problem.note());
    }
    notes.retain(|note| !note.is_empty());
    Ok(format!("Agent permissions: {preset}. {}", notes.join(" ")))
}

fn write_json(value: serde_json::Value) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

async fn read_document(path: Option<PathBuf>) -> Result<String> {
    match path {
        Some(path) if path.as_os_str() != "-" => {
            let file = tokio::fs::File::open(path).await?;
            read_text(file, MAX_SETTINGS_BYTES, "settings document").await
        }
        _ => read_text(tokio::io::stdin(), MAX_SETTINGS_BYTES, "settings document").await,
    }
}

/// Reads a custom prompt. One over [`MAX_SYSTEM_PROMPT_BYTES`] is refused
/// by its size, counted up to the settings document's own limit, beyond
/// which no prompt could be saved anyway.
async fn read_prompt(reader: impl tokio::io::AsyncRead + Unpin) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_SYSTEM_PROMPT_BYTES {
        return Err(PromptTooLarge {
            bytes: bytes.len().min(MAX_SETTINGS_BYTES),
            more: bytes.len() > MAX_SETTINGS_BYTES,
        }
        .into());
    }
    String::from_utf8(bytes)
        .map_err(|_| "system prompt must be UTF-8; settings were not changed".into())
}

async fn read_text(
    reader: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
    label: &str,
) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(
            format!("{label} exceeds its {limit}-byte limit; settings were not changed").into(),
        );
    }
    String::from_utf8(bytes)
        .map_err(|_| format!("{label} must be UTF-8; settings were not changed").into())
}

async fn edit_document(document: &str, editor: Option<String>) -> Result<String> {
    let edit = quip_tui::external_editor::Edit::prepare(
        document,
        "settings.toml",
        editor.as_deref(),
        "vi",
    )?;
    edit.run(MAX_SETTINGS_BYTES)
        .await
        .map_err(|error| error.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes an executable script through a child `sh`, so this process
    /// never holds it open for writing. A descriptor opened here would be
    /// copied into any process another test thread is starting at that
    /// moment, and Linux refuses to execute a file that is open for writing
    /// anywhere ("Text file busy").
    fn write_executable(path: &std::path::Path, script: &str) {
        use std::io::Write;
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());
    }

    #[test]
    fn a_changed_reserve_must_leave_space_for_the_pinned_copy_count() {
        assert!(check_mac_limit(256 << 30, 25, 3).is_ok());
        assert!(
            check_mac_limit(256 << 30, 26, 3)
                .unwrap_err()
                .contains("at most 2")
        );
        assert!(
            check_mac_limit(96 << 30, 50, 1)
                .unwrap_err()
                .contains("one model")
        );
    }

    fn studio() -> HostFacts {
        use quip_runtime::capacity::host::{MacFacts, PlatformFacts};
        HostFacts {
            os: "macos".into(),
            arch: "aarch64".into(),
            platform: PlatformFacts::Mac(MacFacts {
                memory_bytes: Some(256 << 30),
                ..MacFacts::default()
            }),
        }
    }

    #[tokio::test]
    async fn reserve_checks_both_edit_orders_and_preserves_migrated_pins() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut model = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        model.os_reserve_percent = 30;
        model.instances = std::num::NonZeroU32::new(4);
        store
            .initialize(Settings {
                execution: quip_runtime::ExecutionSettings::ManagedOmlx(model),
                ..Settings::default()
            })
            .unwrap();
        let set = |path: &str, value: &str| {
            let action = SettingsAction::Set(SetSetting {
                path: path.into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            });
            run_with(paths.clone(), action, studio, gpus::HostGpus::system)
        };
        set("execution.idle_timeout_seconds", "240").await.unwrap();
        set("execution.instances", "2").await.unwrap();
        let initial = store.load().unwrap().stamp;
        let error = set(r#"execution."instances""#, "3").await.unwrap_err();
        assert!(error.to_string().contains("at most 2"), "{error}");
        assert_eq!(store.load().unwrap().stamp, initial);
        set("execution.os_reserve_percent", "25").await.unwrap();
        set("execution.instances", "3").await.unwrap();
        let initial = store.load().unwrap().stamp;
        let error = set("execution.os_reserve_percent", "30").await.unwrap_err();
        assert!(error.to_string().contains("at most 2"), "{error}");
        assert_eq!(store.load().unwrap().stamp, initial);
    }

    #[tokio::test]
    async fn restoring_the_mac_reserve_default_checks_the_existing_count() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut model = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        model.os_reserve_percent = 0;
        model.instances = std::num::NonZeroU32::new(4);
        let initial = store
            .initialize(Settings {
                execution: quip_runtime::ExecutionSettings::ManagedOmlx(model),
                ..Settings::default()
            })
            .unwrap();
        let unset = SettingsAction::Set(SetSetting {
            path: "execution.os_reserve_percent".into(),
            value: None,
            unset: true,
            expected: Expected::default(),
        });
        let error = run_with(paths, unset, studio, gpus::HostGpus::system)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("at most 3"), "{error}");
        assert_eq!(store.load().unwrap().stamp, initial.stamp);
    }

    #[tokio::test]
    async fn reserve_checks_initial_and_replacement_managed_profiles_before_saving() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut model = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        model.os_reserve_percent = 99;
        let doc = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedOmlx(model),
            ..Settings::default()
        }
        .to_toml()
        .unwrap();
        let file = paths.state.join("new.toml");
        std::fs::write(&file, doc).unwrap();
        let init = SettingsAction::Init(Initialize {
            stdin: false,
            file: Some(file.clone()),
        });
        let error = run_with(paths.clone(), init, studio, gpus::HostGpus::system)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("one model"), "{error}");
        let initial = store.initialize(Settings::default()).unwrap();
        let update = SettingsAction::Update(Update {
            stdin: false,
            file: Some(file),
            system_prompt_stdin: false,
            expected: Expected::default(),
        });
        let error = run_with(paths, update, studio, gpus::HostGpus::system)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("one model"), "{error}");
        assert_eq!(store.load().unwrap().stamp, initial.stamp);
    }

    #[tokio::test]
    async fn linux_os_reserve_is_optional_and_zero_restores_the_default() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        store
            .initialize(Settings {
                execution: quip_runtime::ExecutionSettings::ManagedLlamaCpp(Default::default()),
                ..Settings::default()
            })
            .unwrap();
        let set = |value: &str| {
            SettingsAction::Set(SetSetting {
                path: "execution.os_reserve_percent".into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            })
        };
        run(paths.clone(), set("17")).await.unwrap();
        assert!(
            store
                .load()
                .unwrap()
                .toml
                .contains("os_reserve_percent = 17")
        );
        run(paths, set("0")).await.unwrap();
        assert!(!store.load().unwrap().toml.contains("os_reserve_percent"));
    }

    #[tokio::test]
    async fn macos_reserve_defaults_to_a_quarter_and_resets_without_writing_a_new_key() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let path = "execution.os_reserve_percent";
        let managed = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        let original = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedOmlx(managed),
            ..Settings::default()
        };
        let initial = store.initialize(original).unwrap();
        let set = |value: Option<&str>| {
            SettingsAction::Set(SetSetting {
                path: path.into(),
                value: value.map(str::to_owned),
                unset: value.is_none(),
                expected: Expected::default(),
            })
        };
        run(paths.clone(), set(Some("20"))).await.unwrap();
        let saved = store.load().unwrap();
        assert!(saved.toml.contains("os_reserve_percent = 20"));
        let diff = changes(&initial.settings, &saved.settings).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].path, path);
        assert_eq!(diff[0].class, ApplyClass::DaemonStart);
        run(paths.clone(), set(Some("100"))).await.unwrap_err();
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
        run(paths, set(None)).await.unwrap();
        let reset = store.load().unwrap();
        assert!(!reset.toml.contains("os_reserve_percent"));
        let quip_runtime::ExecutionSettings::ManagedOmlx(mac) = reset.settings.execution else {
            panic!("managed oMLX");
        };
        assert_eq!(mac.os_reserve_percent, 25);
        assert!(check_set(&Settings::default(), path, Some("20")).is_err());
    }

    /// `quip settings set execution.qwen4_ple_ssd_offload` is the CLI
    /// equivalent of the Model memory row: it changes only that value, for
    /// managed oMLX, and refuses another value or backend by name.
    #[tokio::test]
    async fn settings_set_switches_the_memory_mode_and_keeps_the_rest() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut managed = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
        managed.idle_timeout_seconds = 123;
        let original = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedOmlx(managed),
            system_prompt: "keep me".into(),
            ..Settings::default()
        };
        store.initialize(original).unwrap();
        let set_offload = |value: &str| {
            SettingsAction::Set(SetSetting {
                path: "execution.qwen4_ple_ssd_offload".into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            })
        };
        run(paths.clone(), set_offload("true")).await.unwrap();
        let saved = store.load().unwrap();
        let quip_runtime::ExecutionSettings::ManagedOmlx(managed) = &saved.settings.execution
        else {
            panic!("managed oMLX");
        };
        assert!(managed.qwen4_ple_ssd_offload);
        assert_eq!(managed.idle_timeout_seconds, 123);
        assert_eq!(saved.settings.system_prompt, "keep me");
        assert!(
            saved.toml.contains("qwen4_ple_ssd_offload = true"),
            "{}",
            saved.toml
        );
        run(paths.clone(), set_offload("false")).await.unwrap();
        let saved = store.load().unwrap();
        // The default is not written, so older builds read the file too.
        assert!(
            !saved.toml.contains("qwen4_ple_ssd_offload"),
            "{}",
            saved.toml
        );

        let refused = run(paths.clone(), set_offload("yes")).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "execution.qwen4_ple_ssd_offload is true or false, not \"yes\""
        );
        let linux = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        let refused =
            check_set(&linux, "execution.qwen4_ple_ssd_offload", Some("true")).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("SSD-backed embeddings are always on"),
            "{refused}"
        );
    }

    /// The `[capacity]` keys change only their value, the table disappears
    /// again at the defaults, and partial offload is refused where nothing
    /// can be offloaded in part.
    #[tokio::test]
    async fn settings_set_changes_the_capacity_table() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        store
            .initialize(Settings {
                execution: quip_runtime::ExecutionSettings::ManagedLlamaCpp(Default::default()),
                system_prompt: "keep me".into(),
                ..Settings::default()
            })
            .unwrap();
        let profile = |settings: &Settings| {
            quip_runtime::capacity::CapacityTarget::for_settings(settings, &paths.state)
                .unwrap()
                .profile
        };
        let measured = profile(&store.load().unwrap().settings);
        let set_key = |key: &str, value: &str| {
            SettingsAction::Set(SetSetting {
                path: key.into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            })
        };
        run(paths.clone(), set_key("capacity.auto_probe", "idle"))
            .await
            .unwrap();
        run(
            paths.clone(),
            set_key("capacity.allow_partial_offload", "true"),
        )
        .await
        .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(
            saved.settings.capacity.auto_probe,
            quip_types::AutoProbe::Idle
        );
        assert!(saved.settings.capacity.allow_partial_offload);
        assert_eq!(saved.settings.system_prompt, "keep me");
        assert!(saved.toml.contains("[capacity]"), "{}", saved.toml);
        // Neither key changes the profile a receipt is measured for, so the
        // receipt still applies.
        assert_eq!(profile(&saved.settings), measured);

        let refused = run(paths.clone(), set_key("capacity.auto_probe", "always"))
            .await
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "capacity.auto_probe is prompt, idle or off, not \"always\""
        );
        run(paths.clone(), set_key("capacity.auto_probe", "off"))
            .await
            .unwrap();
        run(
            paths.clone(),
            set_key("capacity.allow_partial_offload", "false"),
        )
        .await
        .unwrap();
        let saved = store.load().unwrap();
        assert!(!saved.toml.contains("[capacity]"), "{}", saved.toml);

        let mac = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedOmlx(
                quip_runtime::ManagedOmlxSettings::new("/fixture/python".into()),
            ),
            ..Settings::default()
        };
        let refused = check_set(&mac, "capacity.allow_partial_offload", Some("true")).unwrap_err();
        assert!(
            refused.to_string().contains("applies to managed llama.cpp"),
            "{refused}"
        );
        assert!(check_set(&mac, "capacity.allow_partial_offload", Some("false")).is_ok());
        assert!(check_set(&mac, "capacity.allow_partial_offload", None).is_ok());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn a_linux_default_requires_verified_weights_at_the_selected_location() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(Settings {
                execution: quip_runtime::ExecutionSettings::ManagedLlamaCpp(Default::default()),
                ..Settings::default()
            })
            .unwrap();
        let id = "qwen4-standard";
        let set = |path: &str, value: &str| {
            SettingsAction::Set(SetSetting {
                path: path.into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            })
        };
        let quoted = || set(r#"execution."model""#, r#""qwen4-standard""#);
        let dir = initial
            .settings
            .model_storage
            .destination(&paths.config, id)
            .unwrap();
        for action in [set("execution.model", id), quoted()] {
            let error = run(paths.clone(), action).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("quip model download qwen4-standard"),
                "{error}"
            );
            assert_eq!(store.load().unwrap().stamp, initial.stamp);
            // A directory without a verification receipt is still unavailable.
            std::fs::create_dir_all(&dir).unwrap();
        }

        crate::model_cli::platform_weights::sparse_verified_fixture(&paths.config, id, &dir);
        let lock = store.lock_model_download(id).unwrap();
        let error = run(paths.clone(), set("execution.model", id))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("model download"), "{error}");
        drop(lock);

        // A document can change the model and its storage at the same time.
        let mut after = initial.preview_set("execution.model", Some(id)).unwrap();
        after
            .model_storage
            .locations
            .insert(id.into(), paths.config.join("moved"));
        let error = update_document(
            &paths,
            &store,
            &initial.settings,
            &initial.stamp,
            &after.to_toml().unwrap(),
            HostFacts::detect,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("Save the storage change first"),
            "{error}"
        );
        assert_eq!(store.load().unwrap().stamp, initial.stamp);

        run(paths.clone(), quoted()).await.unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.settings.execution.managed_model(), Some(id));
        assert_eq!(saved.settings.revision, initial.settings.revision + 1);
        let _released = store.lock_model_download(id).unwrap();
    }

    /// On managed oMLX a new default model must be installed: the check
    /// refuses another one with the command that installs it, and leaves an
    /// unchanged model, another engine and another platform alone.
    #[test]
    fn a_new_default_model_on_managed_omlx_must_be_installed() {
        use crate::model_cli::{Host, Platform};
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        let omlx = |model: &str| {
            let mut managed = quip_runtime::ManagedOmlxSettings::new("/fixture/python".into());
            managed.model = model.into();
            Settings {
                execution: quip_runtime::ExecutionSettings::ManagedOmlx(managed),
                ..Settings::default()
            }
        };
        let before = omlx("qwen4-abliterated");
        SettingsStore::open(&config)
            .unwrap()
            .initialize(before.clone())
            .unwrap();
        let after = omlx("qwen4-standard");
        let host = |platform, default_config: Option<&std::path::Path>| Host {
            platform: Some(platform),
            legacy: None,
            defaults: default_config.map(|path| RuntimePaths::new(root.path(), path).unwrap()),
        };

        let refused = check_default_model(&config, &before, &after, || {
            host(Platform::MacMlx, Some(&config))
        })
        .err()
        .unwrap();
        assert_eq!(
            refused.to_string(),
            "qwen4-standard is not installed, so the engine cannot serve it. Install it with \
             `quip model download qwen4-standard`, then save the change again. The settings \
             were not changed."
        );
        // A config directory other than a bare `quip`'s is named.
        let refused =
            check_default_model(&config, &before, &after, || host(Platform::MacMlx, None))
                .err()
                .unwrap();
        let named = format!(
            "`quip model download qwen4-standard --config-dir {}`",
            config.display()
        );
        assert!(refused.to_string().contains(&named), "{refused}");

        check_default_model(&config, &before, &before, || unreachable!()).unwrap();
        let llama = Settings {
            execution: quip_runtime::ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Settings::default()
        };
        check_default_model(&config, &llama, &after, || unreachable!()).unwrap();
        check_default_model(&config, &before, &after, || {
            host(Platform::LinuxGguf, Some(&config))
        })
        .unwrap();

        quip_runtime::engine::omlx::sparse_verified_fixture(
            &config,
            "qwen4-standard",
            &config.join("models").join("qwen4-standard"),
        );
        check_default_model(&config, &before, &after, || {
            host(Platform::MacMlx, Some(&config))
        })
        .unwrap();
    }

    #[tokio::test]
    async fn a_prompt_receipt_waits_for_a_restart_with_a_daemon_from_before_live_settings() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let before = store.initialize(Settings::default()).unwrap();
        let mut settings = before.settings.clone();
        settings.system_prompt = "Use the project style.".into();
        let prompt = store.update(&before.stamp, settings.clone()).unwrap();
        settings.agents.max_depth = 5u16.try_into().unwrap();
        let agents = store.update(&prompt.stamp, settings.clone()).unwrap();
        settings.agents.permissions.shell = false;
        let permissions = store.update(&agents.stamp, settings).unwrap();
        // With no daemon, the next one reads the prompt when it starts.
        let receipt = receipt_json(&paths, &before.settings, &prompt)
            .await
            .unwrap();
        assert_eq!(receipt["activation"], "next_turn");

        // A daemon without a settings baseline reports no live settings.
        let (ready, listening) = tokio::sync::oneshot::channel();
        let (stop, shutdown) = tokio::sync::oneshot::channel::<()>();
        let daemon = tokio::spawn(quip_runtime::serve_with_options(
            paths.clone(),
            quip_runtime::ServeOptions {
                on_ready: Some(Box::new(move |_| {
                    let _ = ready.send(());
                    Ok(())
                })),
                ..quip_runtime::ServeOptions::default()
            },
            async move {
                let _ = shutdown.await;
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), listening)
            .await
            .unwrap()
            .unwrap();
        let receipt = receipt_json(&paths, &before.settings, &prompt)
            .await
            .unwrap();
        assert_eq!(receipt["activation"], "next_daemon_start");
        assert_eq!(
            receipt["changes"],
            serde_json::json!([{"path": "system_prompt", "class": "next_turn"}])
        );
        // Such a daemon already reads next_use settings on each use, and
        // the agent permissions at each check.
        let receipt = receipt_json(&paths, &prompt.settings, &agents)
            .await
            .unwrap();
        assert_eq!(receipt["activation"], "next_use");
        let receipt = receipt_json(&paths, &agents.settings, &permissions)
            .await
            .unwrap();
        assert_eq!(receipt["activation"], "immediate");
        assert_eq!(
            receipt["changes"],
            serde_json::json!([{"path": "agents.permissions.shell", "class": "immediate"}])
        );
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// `quip settings permissions` prints the permissions in force and sets
    /// a preset through the writer of `[agents.permissions]`, also while a
    /// key this build does not know keeps a whole save from working.
    #[test]
    fn permissions_print_and_set_presets_while_other_settings_cannot_be_saved() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let line = |preset| permissions(&paths, &store, preset).unwrap();
        let blocked = |preset| {
            let error = permissions(&paths, &store, preset).unwrap_err();
            let exit = error.downcast_ref::<CliExit>().unwrap();
            assert_eq!(exit.code(), ExitCode::Blocked);
            exit.to_string()
        };
        assert_eq!(line(None), "Agent permissions: full");
        assert_eq!(
            line(Some("full")),
            "Agent permissions: full. They were already set."
        );
        let file = paths.config.join("settings.toml");
        assert!(!file.exists(), "the defaults need no file");
        assert_eq!(
            line(Some("no-shell")),
            "Agent permissions: no-shell. They apply at the next tool call. Commands already \
             running are not stopped. Goals that change files need shell commands to verify them."
        );
        assert_eq!(line(None), "Agent permissions: no-shell");

        let saved = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("future_switch = true\n{saved}")).unwrap();
        assert!(matches!(
            store.load(),
            Err(SettingsError::UnknownSetting(_))
        ));
        assert_eq!(
            blocked(None),
            "the agent permissions cannot be shown while settings.toml cannot be read whole \
             (future_switch is unknown); quip doctor shows where, and quip settings permissions \
             <preset> still sets them"
        );
        // The daemon allows no more than the last file it read whole, which
        // the writer cannot see, so every change names what to fix.
        let waiting = "Until settings.toml is fixed (future_switch is unknown; quip doctor shows \
                       where), Quip allows no more than the last valid file did.";
        assert_eq!(
            line(Some("read-only")),
            format!(
                "Agent permissions: read-only. {waiting} Commands already running are not stopped."
            )
        );
        assert_eq!(
            line(Some("full")),
            format!("Agent permissions: full. {waiting}")
        );
        assert_eq!(
            line(Some("full")),
            format!("Agent permissions: full. They were already set. {waiting}")
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("future_switch = true\n"), "{text}");

        std::fs::write(&file, saved.replace("browser = true", "browser = false")).unwrap();
        assert_eq!(
            line(None),
            "Agent permissions: custom (no shell commands, no browser tools)"
        );
        // A file the writer refuses is named, without offering a preset.
        for (text, message) in [
            (
                "schema_version = 1\n[agents\n",
                "settings.toml has a syntax error; fix it first (quip doctor shows where).",
            ),
            (
                "schema_version = 9\n",
                "settings.toml was written by another Quip version; use that version to change it.",
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(blocked(Some("full")), message);
            assert_eq!(
                blocked(None),
                format!("the agent permissions cannot be shown: {message}")
            );
        }
    }

    /// A daemon that last read the file whole under read-only lets a file it
    /// reads only in part allow no more. Setting no-shell after full
    /// narrows what the file held, but not what the daemon allows, so it
    /// still says what keeps it waiting.
    #[test]
    fn permissions_name_the_problem_whatever_the_file_held_before() {
        use quip_runtime::settings::AgentsRead;
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        // The daemon's store, which reads the file before each check.
        let store = SettingsStore::open(&paths.config).unwrap();
        let in_force = || match store.load_agents() {
            AgentsRead::Ready { tables, .. } => tables.agents.permissions,
            read => panic!("unexpected read {read:?}"),
        };
        let line = |preset| permissions(&paths, &store, Some(preset)).unwrap();
        line("read-only");
        assert_eq!(in_force(), AgentPermissions::RESEARCH);
        let file = paths.config.join("settings.toml");
        let saved = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("future_switch = true\n{saved}")).unwrap();
        let waiting = "Until settings.toml is fixed (future_switch is unknown; quip doctor shows \
                       where), Quip allows no more than the last valid file did.";
        assert_eq!(line("full"), format!("Agent permissions: full. {waiting}"));
        assert_eq!(in_force(), AgentPermissions::RESEARCH);
        assert_eq!(
            line("no-shell"),
            format!(
                "Agent permissions: no-shell. {waiting} Commands already running are not \
                 stopped. Goals that change files need shell commands to verify them."
            )
        );
        assert_eq!(in_force(), AgentPermissions::RESEARCH);

        // Another `[agents]` key the daemon cannot read holds agent work;
        // the change is saved, and the line says what to fix.
        let held = saved.replace("max_depth = 2", "max_depth = 0");
        assert_ne!(held, saved);
        std::fs::write(&file, held).unwrap();
        assert!(matches!(store.load_agents(), AgentsRead::Held(_)));
        assert_eq!(
            line("full"),
            "Agent permissions: full. Agent work waits until settings.toml is fixed \
             (agents.max_depth is invalid; quip doctor shows where)."
        );
        let error = permissions(&paths, &store, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the agent permissions cannot be shown while settings.toml cannot be read whole \
             (agents.max_depth is invalid); quip doctor shows where, and quip settings \
             permissions <preset> still sets them"
        );
    }

    #[tokio::test]
    async fn editor_arguments_keep_spaced_paths_and_failed_exit_rejects_edits() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("fake editor");
        write_executable(
            &executable,
            "#!/bin/sh\n[ \"$1\" = --sentinel ] || exit 3\n[ \"$#\" = 2 ] || exit 4\nprintf '# edited\\n' > \"$2\"\n",
        );
        let command = format!(
            "{} --sentinel",
            shell_words::quote(executable.to_str().unwrap())
        );
        assert_eq!(
            edit_document("# original\n", Some(command.clone()))
                .await
                .unwrap(),
            "# edited\n"
        );
        write_executable(
            &executable,
            "#!/bin/sh\nprintf '# partial\\n' > \"$2\"\nexit 7\n",
        );
        assert!(edit_document("# original\n", Some(command)).await.is_err());
    }

    /// `quip settings set system_prompt` saves a prompt of exactly the limit
    /// and refuses one byte more by its size, leaving the file as it was. No
    /// operating system passes an argument this long to a new process, so
    /// the command runs in this one.
    #[tokio::test]
    async fn settings_set_takes_a_prompt_of_the_limit_and_refuses_one_byte_more() {
        let (_root, paths) = crate::fake_daemon::paths();
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let set = |value: &str| {
            SettingsAction::Set(SetSetting {
                path: "system_prompt".into(),
                value: Some(value.into()),
                unset: false,
                expected: Expected::default(),
            })
        };
        let rule = "Keep each change small. ";
        let mut prompt = rule.repeat(MAX_SYSTEM_PROMPT_BYTES / rule.len());
        prompt.push_str(&"x".repeat(MAX_SYSTEM_PROMPT_BYTES - prompt.len()));
        run(paths.clone(), set(&prompt)).await.unwrap();
        let saved = store.load().unwrap();
        assert!(saved.settings.system_prompt == prompt);

        prompt.push('x');
        let refused = run(paths.clone(), set(&prompt)).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "The custom prompt is 1,048,577 bytes; the limit is 1,048,576 bytes (1 MiB)."
        );
        let unchanged = store.load().unwrap();
        assert_eq!(unchanged.stamp, saved.stamp);
        assert!(unchanged.toml == saved.toml);
    }
}
