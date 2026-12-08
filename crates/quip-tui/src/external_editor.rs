//! Private text-file handoff to the user's foreground editor.

use std::{
    env,
    fs::OpenOptions,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::ExitStatus,
};
use tokio::{io::AsyncReadExt, process::Command};

pub const MAX_COMMAND_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} must contain UTF-8")]
    InvalidEnvironment(&'static str),
    #[error("editor command exceeds {MAX_COMMAND_BYTES} bytes")]
    CommandTooLong,
    #[error("editor command has invalid quoting")]
    InvalidCommand,
    #[error("editor command is empty")]
    EmptyCommand,
    #[error("expected a filename within the editor's private temporary directory")]
    InvalidFilename,
    #[error("editor exited with {0}")]
    Exit(ExitStatus),
    #[error("edited text exceeds {0} bytes")]
    TextTooLong(usize),
    #[error("edited text must contain UTF-8")]
    InvalidText,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub struct Edit {
    command: Command,
    file: PathBuf,
    _directory: tempfile::TempDir,
}

impl Edit {
    /// Prepare a private draft file and a direct argv invocation, without a shell.
    pub fn prepare(
        text: &str,
        filename: &str,
        command: Option<&str>,
        fallback: &str,
    ) -> Result<Self, Error> {
        let filename = Path::new(filename);
        if filename.file_name() != Some(filename.as_os_str()) {
            return Err(Error::InvalidFilename);
        }
        let command = match command {
            Some(command) => command.to_owned(),
            None => match editor_environment("VISUAL")? {
                Some(command) => command,
                None => editor_environment("EDITOR")?.unwrap_or_else(|| fallback.to_owned()),
            },
        };
        if command.len() > MAX_COMMAND_BYTES {
            return Err(Error::CommandTooLong);
        }
        let arguments = shell_words::split(&command).map_err(|_| Error::InvalidCommand)?;
        let (program, arguments) = arguments
            .split_first()
            .filter(|(program, _)| !program.is_empty())
            .ok_or(Error::EmptyCommand)?;
        let directory = tempfile::Builder::new()
            .prefix("quip-editor-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let file = directory.path().join(filename);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?
            .write_all(text.as_bytes())?;
        let mut command = Command::new(program);
        command.args(arguments).arg(&file).kill_on_drop(true);
        Ok(Self {
            command,
            file,
            _directory: directory,
        })
    }

    pub fn program(&self) -> &std::ffi::OsStr {
        self.command.as_std().get_program()
    }

    /// Hand over stdio and accept only a successful, bounded UTF-8 result.
    pub async fn run(mut self, limit: usize) -> Result<String, Error> {
        let status = self.command.status().await?;
        if !status.success() {
            return Err(Error::Exit(status));
        }
        let file = tokio::fs::File::open(&self.file).await?;
        let mut bytes = Vec::new();
        file.take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > limit {
            return Err(Error::TextTooLong(limit));
        }
        String::from_utf8(bytes).map_err(|_| Error::InvalidText)
    }
}

fn editor_environment(name: &'static str) -> Result<Option<String>, Error> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(Error::InvalidEnvironment(name)),
    }
}
