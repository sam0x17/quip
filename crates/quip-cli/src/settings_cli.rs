use crate::exit::{CliExit, ExitCode};
use clap::{Args, Subcommand};
use quip_runtime::{
    AppliedState, ApplyClass, Client, MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES, RuntimePaths,
    Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore, applied_state,
    lifecycle_status,
    settings::apply::{APPLY_CLASSES, activation, changes},
};
use quip_types::{AgentPermissions, LifecycleStatus};
use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::io::AsyncReadExt;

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
    /// Set one setting by its dotted path, such as `ui.tui_mode regular`.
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
    let store = SettingsStore::open(&paths.config)?;
    match action {
        SettingsAction::Init(options) => {
            let settings = if options.stdin || options.file.is_some() {
                Settings::from_toml(&read_document(options.file).await?)?
            } else {
                Settings::default()
            };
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
                let classes: Vec<_> = APPLY_CLASSES
                    .iter()
                    .map(|(path, class)| serde_json::json!({"path": path, "class": class}))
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
                settings.system_prompt =
                    read_text(tokio::io::stdin(), MAX_SYSTEM_PROMPT_BYTES, "system prompt").await?;
                store.update(&expected, settings)?
            } else {
                let document = read_document(options.file).await?;
                store.update_document(&expected, &document)?
            };
            receipt(&paths, &current.settings, &updated).await?;
        }
        SettingsAction::Set(options) => {
            let current = store.load()?;
            let expected = options.expected.check(&current.stamp)?;
            let value = (!options.unset)
                .then_some(options.value.as_deref())
                .flatten();
            let updated = store.set(&expected, &options.path, value)?;
            receipt(&paths, &current.settings, &updated).await?;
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
            receipt(
                &paths,
                &current.settings,
                &store.update_document(&expected, &document)?,
            )
            .await?;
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
/// receipt asks the daemon before it says `next_turn`.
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
    Ok(serde_json::json!({
        "desired_stamp": snapshot.stamp,
        "activation": activation,
        "changes": changes,
    }))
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
        AppliedState::Overrides => "the daemon runs with command-line overrides; restart it without them to apply the saved settings".into(),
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
        return match crate::settings_tui::saved_agent_permissions(paths) {
            Some(permissions) => Ok(format!("Agent permissions: {}", name(permissions))),
            None => Err(CliExit::new(
                ExitCode::Blocked,
                "the agent permissions cannot be shown while settings.toml cannot be read whole; quip doctor shows the problem, and quip settings permissions <preset> still sets them",
            )
            .into()),
        };
    };
    let permissions = AgentPermissions::preset(preset).ok_or_else(|| {
        format!("unknown permission preset {preset:?}; use full, no-shell or read-only")
    })?;
    let written = store
        .set_agent_permissions(permissions)
        .map_err(|error| CliExit::new(ExitCode::Blocked, error.to_string()))?;
    let mut line = format!("Agent permissions: {preset}.");
    let notes = if written.changed {
        line.push_str(" They apply at the next tool call.");
        permissions.change_notes(written.previous)
    } else {
        line.push_str(" They were already set.");
        String::new()
    };
    let unread = written
        .unread
        .and_then(|problem| permissions.unread_note(written.previous, &problem));
    for note in [Some(notes), unread].into_iter().flatten() {
        if !note.is_empty() {
            line.push(' ');
            line.push_str(&note);
        }
    }
    Ok(line)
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
    use std::os::unix::fs::PermissionsExt;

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
        let agents = store.update(&prompt.stamp, settings).unwrap();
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
        // Such a daemon already reads next_use settings on each use.
        let receipt = receipt_json(&paths, &prompt.settings, &agents)
            .await
            .unwrap();
        assert_eq!(receipt["activation"], "next_use");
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
        assert!(blocked(None).contains("quip settings permissions <preset> still sets them"));
        assert_eq!(
            line(Some("read-only")),
            "Agent permissions: read-only. They apply at the next tool call. Commands already \
             running are not stopped."
        );
        assert_eq!(
            line(Some("full")),
            "Agent permissions: full. They apply at the next tool call. Until settings.toml is \
             fixed (future_switch is unknown; quip doctor shows where), Quip allows no more than \
             the last valid file did."
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("future_switch = true\n"), "{text}");

        std::fs::write(&file, saved.replace("browser = true", "browser = false")).unwrap();
        assert_eq!(
            line(None),
            "Agent permissions: custom (no shell commands, no browser tools)"
        );
        std::fs::write(&file, "schema_version = 1\n[agents\n").unwrap();
        assert_eq!(
            blocked(Some("full")),
            "settings.toml has a syntax error; fix it first (quip doctor shows where)."
        );
    }

    #[tokio::test]
    async fn editor_arguments_keep_spaced_paths_and_failed_exit_rejects_edits() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("fake editor");
        std::fs::write(
            &executable,
            "#!/bin/sh\n[ \"$1\" = --sentinel ] || exit 3\n[ \"$#\" = 2 ] || exit 4\nprintf '# edited\\n' > \"$2\"\n",
        ).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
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
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf '# partial\\n' > \"$2\"\nexit 7\n",
        )
        .unwrap();
        assert!(edit_document("# original\n", Some(command)).await.is_err());
    }
}
