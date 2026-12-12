//! Client halves of chat export and import. The client owns every file it
//! reads or writes; the daemon only sees bytes.

use crate::{Client, EnvironmentStore, Result, RuntimeError, RuntimePaths};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

/// A completed export on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedSession {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

/// Exports are named `<app>-session-<name>.html` in the current directory.
/// Path separators and control characters never reach the file name.
pub fn default_export_name(name: &str, format: SessionExportFormat) -> String {
    let safe: String = name
        .chars()
        .map(|character| {
            if character == '/' || character.is_control() {
                '-'
            } else {
                character
            }
        })
        .collect();
    format!(
        "quip-session-{}.{}",
        safe.trim_start_matches('.'),
        format.extension()
    )
}

/// The upstream `normalizePath` for command arguments: `~` and `~/...` name the home
/// directory and a `file://` URL names its local path. Anything else,
/// including a malformed URL, stays as written.
pub fn normalize_path(input: &str) -> PathBuf {
    if input == "~" || input.starts_with("~/") {
        if let Some(home) = std::env::home_dir() {
            return match input.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => home,
            };
        }
    } else if let Some(rest) = input.strip_prefix("file://")
        && let Some(path) = file_url_path(rest)
    {
        return path;
    }
    PathBuf::from(input)
}

/// The path of a `file://` URL whose host is empty or `localhost`, with
/// percent escapes decoded. An escaped `/` or a malformed escape is refused.
fn file_url_path(rest: &str) -> Option<PathBuf> {
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let encoded = &rest.as_bytes()[..end];
    if encoded.first() != Some(&b'/') {
        return None;
    }
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        if encoded[index] == b'%' {
            let hex = encoded.get(index + 1..index + 3)?;
            let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            if value == b'/' || value == 0 {
                return None;
            }
            decoded.push(value);
            index += 3;
        } else {
            decoded.push(encoded[index]);
            index += 1;
        }
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

fn state(message: impl Into<String>) -> RuntimeError {
    RuntimeError::State(message.into())
}

async fn transfer(
    client: &mut Client,
    action: SessionTransferAction,
) -> Result<SessionTransferResult> {
    match client
        .request(ClientAction::SessionTransfer(Box::new(action)))
        .await?
    {
        ServerResult::SessionTransfer(result) => Ok(*result),
        _ => Err(state("daemon returned an unexpected transfer response")),
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Removes a partial output unless the export completes.
struct PartialFile(Option<PathBuf>);

impl Drop for PartialFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Export a persistent chat to `destination`, replacing an existing file only
/// after every byte has arrived and matched the daemon's digest. The file is
/// private to the current user.
pub async fn export_session(
    client: &mut Client,
    session_id: SessionId,
    format: SessionExportFormat,
    destination: &Path,
) -> Result<ExportedSession> {
    let destination = std::path::absolute(destination)?;
    let directory = destination
        .parent()
        .ok_or_else(|| state("export destination has no parent directory"))?;
    // Missing directories are created for a JSONL export but not for HTML.
    if format == SessionExportFormat::Jsonl {
        fs::create_dir_all(directory)?;
    }
    let name = destination
        .file_name()
        .ok_or_else(|| state("export destination has no file name"))?;
    if destination.is_dir() {
        return Err(state(format!("{} is a directory", destination.display())));
    }
    let SessionTransferResult::Exported { length, sha256 } =
        transfer(client, SessionTransferAction::Export { session_id, format }).await?
    else {
        return Err(state("daemon returned an unexpected export response"));
    };
    let temporary = directory.join(format!(
        ".{}.{}.part",
        name.to_string_lossy(),
        CommandId::new()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let mut partial = PartialFile(Some(temporary.clone()));
    let mut hash = Sha256::new();
    let mut offset = 0u64;
    while offset < length {
        let request = (length - offset).min(SESSION_TRANSFER_CHUNK_BYTES as u64) as u32;
        let SessionTransferResult::Data {
            offset: received,
            base64,
        } = transfer(
            client,
            SessionTransferAction::Read {
                offset,
                length: request,
            },
        )
        .await?
        else {
            return Err(state("daemon returned an unexpected export chunk"));
        };
        let bytes = STANDARD
            .decode(base64)
            .map_err(|_| state("daemon returned invalid export data"))?;
        if received != offset || bytes.is_empty() || bytes.len() > request as usize {
            return Err(state("daemon returned an export chunk out of order"));
        }
        hash.update(&bytes);
        file.write_all(&bytes)?;
        offset += bytes.len() as u64;
    }
    if hex(&hash.finalize()) != sha256 {
        return Err(state(
            "the exported file does not match the daemon's digest",
        ));
    }
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, &destination)?;
    partial.0 = None;
    if let Ok(directory) = File::open(directory) {
        let _ = directory.sync_all();
    }
    let _ = transfer(client, SessionTransferAction::Close).await;
    Ok(ExportedSession {
        path: destination,
        bytes: length,
        sha256,
    })
}

/// Choose the directory an imported chat runs in: an explicit choice, else
/// the recorded directory when it exists here, else the current directory.
pub fn import_directory(explicit: Option<&Path>, recorded: Option<&str>) -> Result<PathBuf> {
    let candidate = match explicit {
        Some(path) => path.to_owned(),
        None => match recorded.map(Path::new) {
            Some(path) if path.is_absolute() && path.is_dir() => path.to_owned(),
            _ => std::env::current_dir()?,
        },
    };
    let directory = fs::canonicalize(&candidate)
        .map_err(|error| state(format!("{}: {error}", candidate.display())))?;
    if !directory.is_dir() || directory.to_str().is_none() {
        return Err(state(format!(
            "{} is not a UTF-8 directory",
            candidate.display()
        )));
    }
    Ok(directory)
}

/// Upload a Quip export or version 3 session, then create a chat bound to a new
/// environment snapshot captured from this process and a local directory.
/// Nothing in the file runs. Importing the same bytes again returns the
/// chat created the first time.
pub async fn import_session(
    client: &mut Client,
    paths: &RuntimePaths,
    source: &Path,
    cwd: Option<&Path>,
) -> Result<SessionImportReceipt> {
    let preview = stage_import(client, source).await?;
    let directory = match &preview.existing {
        Some(_) => None,
        None => Some(import_directory(cwd, preview.cwd.as_deref())?),
    };
    commit_import(client, paths, &preview, directory.as_deref()).await
}

/// Whether a file records a working directory that does not exist here, as
/// the user is asked before such a session is imported. A repeated import keeps its chat.
pub fn missing_import_directory(preview: &SessionImportPreview) -> Option<&str> {
    preview
        .cwd
        .as_deref()
        .filter(|cwd| preview.existing.is_none() && !cwd.is_empty() && !Path::new(cwd).is_dir())
}

/// Upload a file and have the daemon verify it. The staged file belongs to
/// this connection until [`commit_import`] or the connection closes. A
/// missing file is reported as `File not found: PATH`.
pub async fn stage_import(client: &mut Client, source: &Path) -> Result<SessionImportPreview> {
    let mut file = match File::open(source) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let resolved = std::path::absolute(source).unwrap_or_else(|_| source.to_owned());
            return Err(state(format!("File not found: {}", resolved.display())));
        }
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(state(format!("{} is not a regular file", source.display())));
    }
    let length = metadata.len();
    if length == 0 || length > MAX_SESSION_EXPORT_BYTES {
        return Err(state(format!(
            "an import file must be between 1 byte and {} MiB",
            MAX_SESSION_EXPORT_BYTES / (1024 * 1024)
        )));
    }
    transfer(client, SessionTransferAction::BeginImport { length }).await?;
    let mut buffer = vec![0u8; SESSION_TRANSFER_CHUNK_BYTES];
    let mut offset = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if offset + read as u64 > length {
            return Err(state(format!(
                "{} grew while it was read",
                source.display()
            )));
        }
        transfer(
            client,
            SessionTransferAction::Write {
                offset,
                base64: STANDARD.encode(&buffer[..read]),
            },
        )
        .await?;
        offset += read as u64;
    }
    if offset != length {
        return Err(state(format!(
            "{} changed while it was read",
            source.display()
        )));
    }
    let SessionTransferResult::Inspected(preview) =
        transfer(client, SessionTransferAction::Inspect).await?
    else {
        return Err(state("daemon returned an unexpected import preview"));
    };
    Ok(preview)
}

/// Create the chat for a staged file, bound to `directory` and to an
/// environment captured from this process. A repeated import needs neither
/// and returns the existing chat.
pub async fn commit_import(
    client: &mut Client,
    paths: &RuntimePaths,
    preview: &SessionImportPreview,
    directory: Option<&Path>,
) -> Result<SessionImportReceipt> {
    let (commit, snapshot) = match (&preview.existing, directory) {
        (Some(_), _) => (
            SessionTransferAction::Commit {
                environment: None,
                cwd: None,
            },
            None,
        ),
        (None, Some(directory)) => {
            let directory = import_directory(Some(directory), None)?;
            let snapshots = EnvironmentStore::open(&paths.state)?;
            let environment = snapshots.capture_current()?;
            (
                SessionTransferAction::Commit {
                    environment: Some(environment),
                    cwd: directory.to_str().map(str::to_owned),
                },
                Some((snapshots, environment)),
            )
        }
        (None, None) => return Err(state("a new import needs a working directory")),
    };
    let result = transfer(client, commit).await;
    // A refused commit made no chat, so its snapshot binds nothing. A daemon
    // that drains to stop refuses as busy but took nothing either; another
    // busy or internal failure may have made the chat after all.
    if let (Some((snapshots, environment)), Err(RuntimeError::Remote(error))) = (&snapshot, &result)
        && (!matches!(error.code, ErrorCode::Busy | ErrorCode::Internal)
            || quip_types::is_shutdown_refusal(error))
    {
        let _ = snapshots.discard(*environment);
    }
    let SessionTransferResult::Imported(receipt) = result? else {
        return Err(state("daemon returned an unexpected import result"));
    };
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_names_follow_the_app_name_and_stay_in_one_directory() {
        assert_eq!(
            default_export_name("2026-12-09_abc", SessionExportFormat::Html),
            "quip-session-2026-12-09_abc.html"
        );
        assert_eq!(
            default_export_name("../a b/c\n", SessionExportFormat::Jsonl),
            "quip-session--a b-c-.jsonl"
        );
    }

    #[test]
    fn paths_expand_home_and_file_urls() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(normalize_path("~"), home);
        assert_eq!(normalize_path("~/chat.html"), home.join("chat.html"));
        assert_eq!(normalize_path("~other/x"), PathBuf::from("~other/x"));
        assert_eq!(normalize_path("dir/~/x"), PathBuf::from("dir/~/x"));
        assert_eq!(
            normalize_path("file:///tmp/a%20b/c.jsonl?query#part"),
            PathBuf::from("/tmp/a b/c.jsonl")
        );
        assert_eq!(
            normalize_path("file://localhost/tmp/x.jsonl"),
            PathBuf::from("/tmp/x.jsonl")
        );
        assert_eq!(
            normalize_path("file:///tmp/%E2%9C%93"),
            PathBuf::from("/tmp/\u{2713}")
        );
        // Malformed URLs stay literal, as do other hosts and encoded separators.
        for literal in ["file://host/x", "file:///a%2Fb", "file:///a%zz", "file://"] {
            assert_eq!(normalize_path(literal), PathBuf::from(literal));
        }
        assert_eq!(
            normalize_path("relative.html"),
            PathBuf::from("relative.html")
        );
    }

    #[test]
    fn only_a_new_import_with_a_missing_directory_asks_first() {
        let temp = tempfile::tempdir().unwrap();
        let mut preview = SessionImportPreview {
            format: SessionImportFormat::Quip,
            sha256: "a".repeat(64),
            name: String::new(),
            cwd: Some("/definitely/missing/quip-test".into()),
            branches: 1,
            nodes: 1,
            existing: None,
            foreign: None,
        };
        assert_eq!(
            missing_import_directory(&preview),
            Some("/definitely/missing/quip-test")
        );
        preview.existing = Some(SessionId::new());
        assert_eq!(missing_import_directory(&preview), None);
        preview.existing = None;
        preview.cwd = temp.path().to_str().map(str::to_owned);
        assert_eq!(missing_import_directory(&preview), None);
        preview.cwd = Some(String::new());
        assert_eq!(missing_import_directory(&preview), None);
        preview.cwd = None;
        assert_eq!(missing_import_directory(&preview), None);
    }

    #[test]
    fn import_directory_prefers_explicit_then_recorded_then_current() {
        let temp = tempfile::tempdir().unwrap();
        let explicit = temp.path().join("explicit");
        let recorded = temp.path().join("recorded");
        fs::create_dir(&explicit).unwrap();
        fs::create_dir(&recorded).unwrap();
        assert_eq!(
            import_directory(Some(&explicit), recorded.to_str()).unwrap(),
            fs::canonicalize(&explicit).unwrap()
        );
        assert_eq!(
            import_directory(None, recorded.to_str()).unwrap(),
            fs::canonicalize(&recorded).unwrap()
        );
        assert_eq!(
            import_directory(None, Some("/definitely/missing/quip-test")).unwrap(),
            fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
        assert!(import_directory(Some(&temp.path().join("missing")), None).is_err());
    }
}
