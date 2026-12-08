use crate::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use strapon_types::EnvironmentId;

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
            let mut keys = BTreeSet::new();
            let mut size = 0usize;
            while let Some((key, value)) = sequence.next_element::<(Vec<u8>, Vec<u8>)>()? {
                size = size.saturating_add(key.len()).saturating_add(value.len());
                if output.len() >= MAX_VARIABLES
                    || size > MAX_RAW_BYTES
                    || key.is_empty()
                    || key.contains(&b'=')
                    || key.contains(&0)
                    || value.contains(&0)
                    || !keys.insert(key.clone())
                {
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

    /// Capture on the client that creates the session, never on its login daemon.
    pub fn capture_current(&self) -> Result<EnvironmentId> {
        self.save(std::env::vars_os())
    }

    pub fn save(
        &self,
        variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<EnvironmentId> {
        let mut snapshot = Snapshot {
            version: 1,
            variables: Vec::new(),
        };
        let mut size = 0usize;
        let mut keys = BTreeSet::new();
        for (key, value) in variables {
            let (key, value) = (key.as_bytes(), value.as_bytes());
            size = size.saturating_add(key.len()).saturating_add(value.len());
            if snapshot.variables.len() >= MAX_VARIABLES
                || size > MAX_RAW_BYTES
                || key.is_empty()
                || key.contains(&b'=')
                || key.contains(&0)
                || value.contains(&0)
                || !keys.insert(key.to_vec())
            {
                return Err(RuntimeError::State(
                    "environment is invalid or exceeds the snapshot limit".into(),
                ));
            }
            snapshot.variables.push((key.to_vec(), value.to_vec()));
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
            serde_json::to_writer(&mut file, &snapshot)?;
            file.flush()?;
            if file.metadata()?.len() > MAX_FILE_BYTES {
                return Err(RuntimeError::State(
                    "encoded environment snapshot is too large".into(),
                ));
            }
            file.sync_all()?;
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
        let mut size = 0usize;
        let mut output = Vec::new();
        for (key, value) in snapshot.variables {
            size = size.saturating_add(key.len()).saturating_add(value.len());
            if size > MAX_RAW_BYTES
                || key.is_empty()
                || key.contains(&b'=')
                || key.contains(&0)
                || value.contains(&0)
            {
                return Err(RuntimeError::State(
                    "environment snapshot contains invalid variables".into(),
                ));
            }
            output.push((OsString::from_vec(key), OsString::from_vec(value)));
        }
        Ok(output)
    }
}

fn check_private(path: &Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.permissions().mode() & 0o077 != 0
        || (directory && !meta.is_dir())
        || (!directory && !meta.is_file())
    {
        return Err(RuntimeError::State(
            "environment storage must be private and owned by this user".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
