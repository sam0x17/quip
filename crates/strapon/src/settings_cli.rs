use clap::{Args, Subcommand};
use std::{
    io::{IsTerminal, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};
use strapon_runtime::{
    MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES, RuntimePaths, Settings, SettingsSnapshot,
    SettingsStamp, SettingsStore,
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
            receipt(store.initialize(settings)?)?;
        }
        SettingsAction::Show { json } => {
            let snapshot = store.load()?;
            if json {
                let applied = store.load_applied(&paths.state)?;
                write_json(serde_json::json!({
                    "desired_stamp": snapshot.stamp,
                    "settings": snapshot.settings,
                    "applied_record": applied,
                    "apply_mode": "on_daemon_start",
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
                let mut settings = current.settings;
                settings.system_prompt =
                    read_text(tokio::io::stdin(), MAX_SYSTEM_PROMPT_BYTES, "system prompt").await?;
                store.update(&expected, settings)?
            } else {
                let document = read_document(options.file).await?;
                store.update_document(&expected, &document)?
            };
            receipt(updated)?;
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
            receipt(store.update_document(&expected, &document)?)?;
        }
    }
    Ok(())
}

fn receipt(snapshot: SettingsSnapshot) -> Result<()> {
    write_json(serde_json::json!({
        "desired_stamp": snapshot.stamp,
        "activation": "next_daemon_start",
    }))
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
    let editor = match editor {
        Some(editor) => editor,
        None => match editor_variable("VISUAL")? {
            Some(editor) => editor,
            None => editor_variable("EDITOR")?.unwrap_or_else(|| "vi".into()),
        },
    };
    if editor.len() > 4096 {
        return Err("editor command exceeds its size limit".into());
    }
    let arguments =
        shell_words::split(&editor).map_err(|_| "editor command has invalid quoting")?;
    let (program, arguments) = arguments.split_first().ok_or("editor command is empty")?;
    if program.is_empty() {
        return Err("editor program is empty".into());
    }
    let directory = tempfile::Builder::new()
        .prefix("strapon-settings-")
        .tempdir()?;
    let path = directory.path().join("settings.toml");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(document.as_bytes())?;
    file.sync_all()?;
    drop(file);
    let status = tokio::process::Command::new(program)
        .args(arguments)
        .arg(&path)
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        return Err("editor exited unsuccessfully; settings were not changed".into());
    }
    read_document(Some(path)).await
}

fn editor_variable(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must be UTF-8").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
