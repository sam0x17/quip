use crate::{Result, RuntimeError};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::InlineEnvironment;
use quip_types::{
    BranchId, ClientAction, Command, CommandRequest, EnvironmentId, EnvironmentProblem, SessionId,
    ToolFlags,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

const MAX_RAW_BYTES: usize = 4 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_VARIABLES: usize = 65_536;
type RawVariables = Vec<(Vec<u8>, Vec<u8>)>;

// No Debug implementation: values may contain credentials.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    #[serde(deserialize_with = "read_variables")]
    variables: RawVariables,
}

#[derive(Default)]
struct VariableLimits {
    keys: BTreeSet<Vec<u8>>,
    bytes: usize,
}

impl VariableLimits {
    fn accept(&mut self, key: &[u8], value: &[u8]) -> bool {
        self.bytes = self
            .bytes
            .saturating_add(key.len())
            .saturating_add(value.len());
        self.keys.len() < MAX_VARIABLES
            && self.bytes <= MAX_RAW_BYTES
            && !key.is_empty()
            && !key.contains(&b'=')
            && !key.contains(&0)
            && !value.contains(&0)
            && self.keys.insert(key.to_vec())
    }
}

fn invalid_environment() -> RuntimeError {
    RuntimeError::State("environment is invalid or exceeds the snapshot limit".into())
}

/// The performance trace's directory variable. It is defined here, where
/// every build takes snapshots, and `perf_trace::VARIABLE`, which only the
/// `client` feature builds, is this constant.
pub(crate) const PERF_TRACE_VARIABLE: &str = "QUIP_PERF_TRACE";

/// This process's environment as a snapshot records it. A test build's fault
/// plan variables stay out, so a plan for the daemon or a CLI never reaches the
/// tools, servers and extensions that the snapshot launches, and so does the
/// performance trace's directory, so a traced client's chat never traces them.
fn current_variables() -> impl Iterator<Item = (OsString, OsString)> {
    std::env::vars_os().filter(|(name, _)| {
        !quip_types::fault::reserved(name) && name.as_os_str() != PERF_TRACE_VARIABLE
    })
}

fn inline_environment(variables: RawVariables) -> InlineEnvironment {
    let mut bytes = Vec::new();
    for (key, value) in variables {
        bytes.extend(key);
        bytes.push(b'=');
        bytes.extend(value);
        bytes.push(0);
    }
    InlineEnvironment(STANDARD.encode(bytes))
}

#[cfg(any(feature = "server", test))]
pub(crate) fn decode_ephemeral_environment(
    snapshot: InlineEnvironment,
) -> Result<Vec<(OsString, OsString)>> {
    if snapshot.0.len() > (MAX_RAW_BYTES + 2 * MAX_VARIABLES).div_ceil(3) * 4 {
        return Err(invalid_environment());
    }
    let bytes = STANDARD
        .decode(snapshot.0)
        .map_err(|_| invalid_environment())?;
    if bytes.is_empty() {
        return Ok(vec![]);
    }
    let mut limits = VariableLimits::default();
    bytes
        .strip_suffix(&[0])
        .ok_or_else(invalid_environment)?
        .split(|&c| c == 0)
        .map(|entry| {
            let separator = entry
                .iter()
                .position(|&c| c == b'=')
                .ok_or_else(invalid_environment)?;
            let (key, rest) = entry.split_at(separator);
            let value = &rest[1..];
            if !limits.accept(key, value) {
                return Err(invalid_environment());
            }
            Ok((
                OsString::from_vec(key.to_vec()),
                OsString::from_vec(value.to_vec()),
            ))
        })
        .collect()
}

fn encode_variables(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<RawVariables> {
    let mut limits = VariableLimits::default();
    variables
        .into_iter()
        .map(|(key, value)| {
            let pair = (key.into_vec(), value.into_vec());
            if !limits.accept(&pair.0, &pair.1) {
                return Err(invalid_environment());
            }
            Ok(pair)
        })
        .collect()
}

fn read_variables<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<RawVariables, D::Error> {
    struct Variables;
    impl<'de> serde::de::Visitor<'de> for Variables {
        type Value = RawVariables;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded environment snapshot")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut output = Vec::new();
            let mut limits = VariableLimits::default();
            while let Some((key, value)) = sequence.next_element::<(Vec<u8>, Vec<u8>)>()? {
                if !limits.accept(&key, &value) {
                    return Err(serde::de::Error::custom("invalid environment snapshot"));
                }
                output.push((key, value));
            }
            Ok(output)
        }
    }
    deserializer.deserialize_seq(Variables)
}

pub struct EnvironmentStore {
    directory: PathBuf,
}

/// Choices for a new top-level chat made before it exists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionCreation {
    /// A chat ID reserved in advance, for a client that reports it before
    /// creating the chat. `None` picks a new one.
    pub id: Option<SessionId>,
    /// Applied in the same command that creates the chat. Empty for none.
    pub name: String,
    /// The tool selection the chat is created with, saved in the same
    /// command, so the chat never exists with wider tools. `None`, or
    /// default flags, for none.
    pub tools: Option<ToolFlags>,
}

impl EnvironmentStore {
    pub fn open(state_directory: impl AsRef<Path>) -> Result<Self> {
        let state = fs::canonicalize(state_directory)?;
        check_private(&state, true)?;
        let directory = state.join("environments");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&directory)?;
        check_private(&directory, true)?;
        // Persist a newly created environments directory before acknowledging a snapshot.
        File::open(&state)?.sync_all()?;
        Ok(Self { directory })
    }

    /// Build a new top-level chat request with the environment of this client.
    pub fn create_session(state: &Path, cwd: &Path, ephemeral: bool) -> Result<ClientAction> {
        Self::create_session_with(state, cwd, ephemeral, SessionCreation::default())
    }

    /// [`EnvironmentStore::create_session`] with a reserved ID, a name or a
    /// tool selection. The request is idempotent by its command ID, which the
    /// caller resends on a retry.
    pub fn create_session_with(
        state: &Path,
        cwd: &Path,
        ephemeral: bool,
        creation: SessionCreation,
    ) -> Result<ClientAction> {
        let cwd = fs::canonicalize(cwd)?;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RuntimeError::State("working directory must be UTF-8".into()))?
            .to_owned();
        let environment = if ephemeral {
            None
        } else {
            Some(Self::open(state)?.capture_current()?)
        };
        let request = Box::new(CommandRequest::new(Command::CreateSession {
            id: creation.id.unwrap_or_default(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd,
            name: creation.name,
            environment,
            // Default flags save nothing, so the request keeps the shape and
            // hash of one without them.
            tools: creation.tools.filter(|tools| !tools.is_default()),
        }));
        if ephemeral {
            Ok(ClientAction::OpenEphemeral {
                request,
                environment: inline_environment(encode_variables(current_variables())?),
            })
        } else {
            Ok(ClientAction::Execute(request))
        }
    }

    /// Start an anonymous chat with an inline environment. Pass the exact
    /// active branch only when the user chose to carry its history over.
    pub fn create_anonymous(
        state: &Path,
        cwd: &Path,
        creation: SessionCreation,
        source: Option<quip_types::Branch>,
    ) -> Result<ClientAction> {
        let ClientAction::OpenEphemeral {
            request,
            environment,
        } = Self::create_session_with(state, cwd, true, creation)?
        else {
            unreachable!("inline environment requested")
        };
        Ok(ClientAction::OpenAnonymous {
            request,
            environment,
            source,
        })
    }

    /// Drop the fresh, unbound snapshot after a definite refusal of a first
    /// create request. After any unanswered attempt it may already be bound.
    pub fn discard_refused_creation(
        state: &Path,
        action: &ClientAction,
        error: &quip_types::ProtocolError,
    ) {
        if error.code == quip_types::ErrorCode::Conflict
            && let ClientAction::Execute(request) = action
            && let Command::CreateSession {
                environment: Some(id),
                ..
            } = &request.command
            && let Ok(store) = Self::open(state)
        {
            let _ = store.discard(*id);
        }
    }

    /// Capture on the client that creates the session, never on its login daemon.
    pub fn capture_current(&self) -> Result<EnvironmentId> {
        self.save(current_variables())
    }

    /// This process's environment as [`Self::capture_current`] records it,
    /// to compare with a snapshot what a capture would save.
    pub fn current_variables() -> Vec<(OsString, OsString)> {
        current_variables().collect()
    }

    pub fn save(
        &self,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<EnvironmentId> {
        let snapshot = Snapshot {
            version: 1,
            variables: encode_variables(variables)?,
        };
        // Encoded whole, then written at once: the encoder writes each byte
        // of a value as its own number, so writing straight to the file made
        // a system call for every few characters, and a few kilobytes of
        // environment took seconds on a busy machine.
        let encoded = serde_json::to_vec(&snapshot)?;
        if encoded.len() as u64 > MAX_FILE_BYTES {
            return Err(RuntimeError::State(
                "encoded environment snapshot is too large".into(),
            ));
        }
        let id = EnvironmentId::new();
        let target = self.directory.join(format!("{id}.json"));
        let temporary = self.directory.join(format!("{id}.tmp"));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            if let Some(error) =
                quip_types::fault::io("environment.save.before_rename", None, Some(&target))
            {
                return Err(error.into());
            }
            fs::rename(&temporary, &target)?;
            File::open(&self.directory)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        Ok(id)
    }

    /// Removes a snapshot nothing was bound to, such as one captured for an
    /// import the user declined. A missing snapshot is not an error.
    pub fn discard(&self, id: EnvironmentId) -> Result<()> {
        match fs::remove_file(self.directory.join(format!("{id}.json"))) {
            Ok(()) => {
                File::open(&self.directory)?.sync_all()?;
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Values are for process launch only; never put them into logs or protocol results.
    pub fn load(&self, id: EnvironmentId) -> Result<Vec<(OsString, OsString)>> {
        let path = self.directory.join(format!("{id}.json"));
        check_private(&path, false)?;
        let mut bytes = Vec::new();
        File::open(&path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(RuntimeError::State(
                "environment snapshot is too large".into(),
            ));
        }
        let snapshot: Snapshot = serde_json::from_slice(&bytes)
            .map_err(|_| RuntimeError::State("environment snapshot is invalid".into()))?;
        if snapshot.version != 1 {
            return Err(RuntimeError::State(
                "environment snapshot version is unsupported".into(),
            ));
        }
        // The deserializer already validated the variables while reading.
        Ok(snapshot
            .variables
            .into_iter()
            .map(|(key, value)| (OsString::from_vec(key), OsString::from_vec(value)))
            .collect())
    }

    /// Check, without opening it, that a snapshot is a private regular file
    /// of this user, as [`Self::load`] requires.
    #[cfg(feature = "server")]
    pub(crate) fn check_file(state: &Path, id: EnvironmentId) -> Result<()> {
        check_private(&snapshot_path(state, id), false)
    }

    /// Whether snapshot `id` is gone from the store in `state`, by the
    /// file's metadata alone. A snapshot that exists but cannot be used is
    /// not missing; [`Self::load`] says why it cannot.
    pub fn is_missing(state: &Path, id: EnvironmentId) -> bool {
        matches!(
            fs::symlink_metadata(snapshot_path(state, id)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    }

    /// Compare snapshot `id` with `current`, such as this client's
    /// environment, by variable name. Values are compared here and dropped;
    /// the result holds names and counts only, for output this client shows
    /// its own user.
    pub fn diff_names(
        &self,
        id: EnvironmentId,
        current: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<NameDiff> {
        Ok(NameDiff::compare(self.load(id)?, current))
    }

    /// What kept a snapshot from loading, from the error [`Self::load`]
    /// returned. The store's messages never hold a value.
    pub fn problem(error: &RuntimeError) -> EnvironmentProblem {
        match error {
            RuntimeError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                EnvironmentProblem::Missing
            }
            RuntimeError::State(message) if message != NOT_PRIVATE => EnvironmentProblem::Invalid,
            _ => EnvironmentProblem::Unreadable,
        }
    }
}

/// How an environment differs from a snapshot, by variable name. It holds
/// no value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NameDiff {
    /// The number of variables in the snapshot.
    pub snapshot: usize,
    /// The number of variables in the compared environment.
    pub current: usize,
    /// Set in the compared environment but not in the snapshot.
    pub added: Vec<OsString>,
    /// Set in the snapshot but not in the compared environment.
    pub removed: Vec<OsString>,
    /// Set in both, to different values.
    pub changed: Vec<OsString>,
}

impl NameDiff {
    /// Each list is sorted by the names' bytes.
    pub fn compare(
        snapshot: impl IntoIterator<Item = (OsString, OsString)>,
        current: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Self {
        let mut before: BTreeMap<OsString, OsString> = snapshot.into_iter().collect();
        let mut diff = Self {
            snapshot: before.len(),
            ..Self::default()
        };
        let current: BTreeMap<OsString, OsString> = current.into_iter().collect();
        diff.current = current.len();
        for (name, value) in current {
            match before.remove(&name) {
                None => diff.added.push(name),
                Some(previous) if previous != value => diff.changed.push(name),
                Some(_) => {}
            }
        }
        diff.removed = before.into_keys().collect();
        diff
    }

    /// The number of names added, removed or changed.
    pub fn differing(&self) -> usize {
        self.added.len() + self.removed.len() + self.changed.len()
    }
}

/// The error for a snapshot file or directory that another user could read
/// or replace.
const NOT_PRIVATE: &str = "environment storage must be private and owned by this user";

/// Where the store in state directory `state` keeps snapshot `id`.
fn snapshot_path(state: &Path, id: EnvironmentId) -> PathBuf {
    state.join("environments").join(format!("{id}.json"))
}

fn check_private(path: &Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.permissions().mode() & 0o077 != 0
        || (directory && !meta.is_dir())
        || (!directory && !meta.is_file())
    {
        return Err(RuntimeError::State(NOT_PRIVATE.into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maximum_non_utf8_environment_fits_one_ephemeral_frame() {
        let key = b"TOKEN".to_vec();
        let value = vec![0xff; MAX_RAW_BYTES - key.len()];
        let wire = inline_environment(vec![(key.clone(), value.clone())]);
        assert!(wire.0.len() < quip_types::MAX_FRAME_BYTES - 65_536);
        assert_eq!(format!("{wire:?}"), "InlineEnvironment([redacted])");
        assert_eq!(
            decode_ephemeral_environment(wire).unwrap(),
            [(OsString::from_vec(key), OsString::from_vec(value))]
        );
        for invalid in [b"A".as_slice(), b"A=B", b"A=B\0A=dup\0", b"=x\0"] {
            assert!(
                decode_ephemeral_environment(InlineEnvironment(STANDARD.encode(invalid))).is_err()
            );
        }
    }

    #[test]
    fn environment_survives_reopen_with_non_utf8_values() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let expected = vec![
            (
                OsString::from("VIRTUAL_ENV"),
                OsString::from("/tmp/env with spaces"),
            ),
            (
                OsString::from("PRIVATE_TEST_VALUE"),
                OsString::from_vec(vec![0xff, b'x']),
            ),
        ];
        let id = EnvironmentStore::open(directory.path())
            .unwrap()
            .save(expected.clone())
            .unwrap();
        assert_eq!(
            EnvironmentStore::open(directory.path())
                .unwrap()
                .load(id)
                .unwrap(),
            expected
        );
        let mode = fs::metadata(
            directory
                .path()
                .join("environments")
                .join(format!("{id}.json")),
        )
        .unwrap()
        .permissions()
        .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn only_an_absent_snapshot_file_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path();
        // No store yet.
        assert!(EnvironmentStore::is_missing(state, EnvironmentId::new()));
        let store = EnvironmentStore::open(state).unwrap();
        let id = store
            .save([(OsString::from("KEY"), OsString::from("value"))])
            .unwrap();
        assert!(!EnvironmentStore::is_missing(state, id));
        // A file that cannot be used still exists; a turn reports it.
        let path = state.join("environments").join(format!("{id}.json"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!EnvironmentStore::is_missing(state, id));
        store.discard(id).unwrap();
        assert!(EnvironmentStore::is_missing(state, id));
    }

    #[test]
    fn private_values_do_not_appear_in_parse_errors() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        let id = store
            .save([(OsString::from("KEY"), OsString::from("secret-marker"))])
            .unwrap();
        let path = directory
            .path()
            .join("environments")
            .join(format!("{id}.json"));
        fs::write(path, b"{\"version\":\"secret-marker\"}").unwrap();
        assert!(
            !store
                .load(id)
                .unwrap_err()
                .to_string()
                .contains("secret-marker")
        );
    }

    const CAPTURE_STATE: &str = "QUIP_TEST_CAPTURE_STATE";
    const CAPTURE_CONTROL: &str = "QUIP_TEST_CAPTURE_CONTROL";

    // Started by snapshots_leave_out_fault_plan_variables: creates a
    // persistent and an ephemeral chat request from this process's
    // environment and writes the QUIP_ names each one captured, then those
    // of the environment a comparison with a snapshot uses. Any other run
    // passes over it.
    #[test]
    #[ignore = "subprocess helper for snapshots_leave_out_fault_plan_variables"]
    fn capture_helper() {
        let Some(state) = std::env::var_os(CAPTURE_STATE) else {
            return;
        };
        let state = PathBuf::from(state);
        let names = |variables: Vec<(OsString, OsString)>| {
            variables
                .into_iter()
                .map(|(name, _)| name.into_string().unwrap())
                .filter(|name| name.starts_with("QUIP_"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let persistent = match EnvironmentStore::create_session(&state, &state, false).unwrap() {
            ClientAction::Execute(request) => match request.command {
                Command::CreateSession {
                    environment: Some(id),
                    ..
                } => EnvironmentStore::open(&state).unwrap().load(id).unwrap(),
                _ => panic!("expected a session with an environment"),
            },
            _ => panic!("expected a persistent session request"),
        };
        let ephemeral = match EnvironmentStore::create_session(&state, &state, true).unwrap() {
            ClientAction::OpenEphemeral { environment, .. } => {
                decode_ephemeral_environment(environment).unwrap()
            }
            _ => panic!("expected an ephemeral session request"),
        };
        // What a refresh's dry run and `/env` compare with a snapshot.
        let compared = EnvironmentStore::current_variables();
        fs::write(
            state.join("captured"),
            format!(
                "{}\n{}\n{}\n",
                names(persistent),
                names(ephemeral),
                names(compared)
            ),
        )
        .unwrap();
    }

    #[test]
    fn snapshots_leave_out_fault_plan_variables() {
        // This crate's tests enable the feature; without it nothing is
        // reserved, and no plan is ever read to need filtering.
        const { assert!(quip_types::fault::ENABLED) };
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        // The helper's libtest name, without the crate.
        let (_, module) = module_path!().split_once("::").unwrap();
        let helper = format!("{module}::capture_helper");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &helper, "--ignored", "--nocapture"])
            .env("QUIP_FAULTS", "daemon:tool.dispatch.after_start=pause")
            .env("QUIP_FAULT_MARKERS", directory.path())
            .env(PERF_TRACE_VARIABLE, directory.path())
            .env(CAPTURE_CONTROL, "kept")
            .env(CAPTURE_STATE, directory.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let captured = fs::read_to_string(directory.path().join("captured")).unwrap();
        let lines: Vec<_> = captured.lines().collect();
        assert_eq!(lines.len(), 3, "{captured}");
        for line in lines {
            let names: Vec<_> = line.split(',').collect();
            assert!(names.contains(&CAPTURE_CONTROL), "{line}");
            assert!(names.contains(&CAPTURE_STATE), "{line}");
            assert!(!names.contains(&"QUIP_FAULTS"), "{line}");
            assert!(!names.contains(&"QUIP_FAULT_MARKERS"), "{line}");
            assert!(!names.contains(&PERF_TRACE_VARIABLE), "{line}");
        }
    }

    #[test]
    fn name_diffs_list_sorted_names_and_never_values() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        let pair = |key: &[u8], value: &[u8]| {
            (
                OsString::from_vec(key.to_vec()),
                OsString::from_vec(value.to_vec()),
            )
        };
        let id = store
            .save([
                pair(b"SAME", b"secret-same"),
                pair(b"PATH", b"/old"),
                pair(b"GONE", b"secret-gone"),
                pair(b"ALSO_GONE", b""),
                pair(&[0xff, b'X'], b"raw"),
            ])
            .unwrap();
        let diff = store
            .diff_names(
                id,
                [
                    pair(b"SAME", b"secret-same"),
                    pair(b"PATH", b"/new"),
                    pair(b"NEW", b"secret-new"),
                    pair(b"ANOTHER", b""),
                    pair(&[0xff, b'X'], b"changed"),
                ],
            )
            .unwrap();
        assert_eq!(
            diff,
            NameDiff {
                snapshot: 5,
                current: 5,
                added: vec!["ANOTHER".into(), "NEW".into()],
                removed: vec!["ALSO_GONE".into(), "GONE".into()],
                changed: vec!["PATH".into(), OsString::from_vec(vec![0xff, b'X'])],
            }
        );
        assert_eq!(diff.differing(), 6);
        assert!(!format!("{diff:?}").contains("secret"));
        assert_eq!(
            store.diff_names(id, store.load(id).unwrap()).unwrap(),
            NameDiff {
                snapshot: 5,
                current: 5,
                ..NameDiff::default()
            }
        );
    }

    #[test]
    fn load_failures_name_their_problem() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        let problem = |id| EnvironmentStore::problem(&store.load(id).unwrap_err());
        assert_eq!(problem(EnvironmentId::new()), EnvironmentProblem::Missing);
        let id = store.save([]).unwrap();
        let path = directory
            .path()
            .join("environments")
            .join(format!("{id}.json"));
        fs::write(&path, b"not json").unwrap();
        assert_eq!(problem(id), EnvironmentProblem::Invalid);
        assert!(store.diff_names(id, []).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(problem(id), EnvironmentProblem::Unreadable);
    }

    #[test]
    fn rejects_duplicate_variables_without_creating_a_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        assert!(
            store
                .save([
                    (OsString::from("KEY"), OsString::from("one")),
                    (OsString::from("KEY"), OsString::from("two"))
                ])
                .is_err()
        );
        assert_eq!(
            fs::read_dir(directory.path().join("environments"))
                .unwrap()
                .count(),
            0
        );
    }
}
