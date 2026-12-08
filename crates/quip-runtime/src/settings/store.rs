use super::{
    AppliedSettings, MAX_SETTINGS_BYTES, SETTINGS_SCHEMA_VERSION, Settings, SettingsError,
    SettingsResult, SettingsSnapshot, SettingsStamp, digest, filesystem::Directory, valid_digest,
};
use quip_types::DaemonIdentity;
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use toml_edit::{DocumentMut, Item};

const SETTINGS_FILE: &str = "settings.toml";
const SETTINGS_LOCK: &str = "settings.lock";
const APPLIED_FILE: &str = "applied-settings.json";
const APPLIED_LOCK: &str = "applied-settings.lock";

struct ModelDownloadLock(File);

impl Drop for ModelDownloadLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// A private configuration directory, pinned once it exists. Opening and
/// reading a store never create files or directories.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    requested: PathBuf,
    directory: Mutex<Option<Arc<Directory>>>,
}

impl SettingsStore {
    pub fn open(config_dir: impl AsRef<Path>) -> SettingsResult<Self> {
        let requested = absolute(config_dir.as_ref())?;
        let directory = Directory::open(&requested)?.map(Arc::new);
        Ok(Self {
            inner: Arc::new(StoreInner {
                requested,
                directory: Mutex::new(directory),
            }),
        })
    }

    pub fn load(&self) -> SettingsResult<SettingsSnapshot> {
        let directory = self.directory(false)?;
        snapshot(&directory)
    }

    /// Explicit initialization never replaces an existing settings file.
    pub fn initialize(&self, mut settings: Settings) -> SettingsResult<SettingsSnapshot> {
        settings.revision = 0;
        let document = settings.to_toml()?;
        let directory = self.directory(true)?;
        let _lock = directory.lock(SETTINGS_LOCK)?;
        let require_absent = || {
            if directory.read(SETTINGS_FILE, MAX_SETTINGS_BYTES)?.is_some() {
                return Err(SettingsError::AlreadyExists);
            }
            Ok(())
        };
        require_absent()?;
        directory.write(SETTINGS_FILE, document.as_bytes(), require_absent)?;
        snapshot_from_document(directory.path(), document)
    }

    /// Hold this guard through model selection and download, including an override write.
    pub fn lock_model_download(&self, model: &str) -> SettingsResult<impl Drop> {
        if quip_models::catalog::catalog_entry(model).is_none() {
            return Err(SettingsError::Invalid("unknown model in model storage"));
        }
        self.directory(true)?
            .try_lock(&format!("model-{model}.lock"))
            .map(ModelDownloadLock)
    }

    /// Updates only changed leaves in the original document, retaining comments
    /// and formatting on unchanged values and decorations on changed values.
    pub fn update(
        &self,
        expected: &SettingsStamp,
        settings: Settings,
    ) -> SettingsResult<SettingsSnapshot> {
        settings.validate()?;
        let directory = self.directory(false)?;
        let _lock = directory.lock(SETTINGS_LOCK)?;
        let current = snapshot(&directory)?;
        require_stamp(&current.stamp, expected)?;
        let mut settings = settings;
        settings.revision = next_revision(current.settings.revision)?;
        let before = parse_document(&current.settings.to_toml()?)?;
        let after = parse_document(&settings.to_toml()?)?;
        let mut document = parse_document(&current.toml)?;
        merge_changes(document.as_item_mut(), before.as_item(), after.as_item());
        self.persist_update(&directory, expected, document.to_string())
    }

    /// Editor updates retain the supplied TOML document and advance its revision.
    pub fn update_document(
        &self,
        expected: &SettingsStamp,
        document: &str,
    ) -> SettingsResult<SettingsSnapshot> {
        Settings::from_toml(document)?;
        let mut document = parse_document(document)?;
        let directory = self.directory(false)?;
        let _lock = directory.lock(SETTINGS_LOCK)?;
        let current = snapshot(&directory)?;
        require_stamp(&current.stamp, expected)?;
        let revision = next_revision(current.settings.revision)?;
        replace_item(&mut document["revision"], toml_edit::value(revision as i64));
        self.persist_update(&directory, expected, document.to_string())
    }

    fn persist_update(
        &self,
        directory: &Directory,
        expected: &SettingsStamp,
        document: String,
    ) -> SettingsResult<SettingsSnapshot> {
        let result = snapshot_from_document(directory.path(), document)?;
        // Advisory locking serializes cooperating writers. Rechecking the exact
        // bytes also detects manual edits made before the rename; filesystem
        // rename alone cannot serialize an editor that ignores this lock.
        directory.write(SETTINGS_FILE, result.toml.as_bytes(), || {
            require_stamp(&snapshot(directory)?.stamp, expected)
        })?;
        Ok(result)
    }

    /// Records the exact startup snapshot after a daemon has acquired its state
    /// directory. This is historical evidence of activation, not a liveness probe.
    pub fn record_applied(
        &self,
        state_dir: impl AsRef<Path>,
        captured: Option<&SettingsSnapshot>,
        effective: &Settings,
        identity: &DaemonIdentity,
        applied_at_ms: u64,
    ) -> SettingsResult<AppliedSettings> {
        let config = self.directory(false)?;
        let state = Directory::open(&absolute(state_dir.as_ref())?)?.ok_or(
            SettingsError::Invalid("applied settings require an existing state directory"),
        )?;
        if let Some(captured) = captured {
            let checked = snapshot_from_document(config.path(), captured.toml.clone())?;
            if captured.origin != config.path()
                || checked.settings != captured.settings
                || checked.stamp != captured.stamp
            {
                return Err(SettingsError::Invalid(
                    "captured settings snapshot is inconsistent",
                ));
            }
        }
        let effective_digest = digest(effective.to_toml()?.as_bytes());
        let record = AppliedSettings {
            application: "strapon".into(),
            schema_version: SETTINGS_SCHEMA_VERSION,
            state_dir: state.path().to_path_buf(),
            config_dir: config.path().to_path_buf(),
            daemon: identity.clone(),
            captured: captured.map(|snapshot| snapshot.stamp.clone()),
            effective_digest,
            has_overrides: captured.is_none_or(|snapshot| snapshot.settings != *effective),
            applied_at_ms,
        };
        validate_applied(&record, state.path(), config.path())?;
        let bytes = serde_json::to_vec_pretty(&record)
            .map_err(|_| SettingsError::Invalid("applied settings cannot be encoded"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::Invalid(
                "applied settings exceed the byte limit",
            ));
        }
        let _lock = state.lock(APPLIED_LOCK)?;
        // Existing records must belong to this state/config pair. Unknown files
        // are left intact for inspection rather than silently replaced.
        let previous = read_applied(&state, config.path())?;
        state.write(APPLIED_FILE, &bytes, || {
            if read_applied(&state, config.path())? != previous {
                return Err(SettingsError::Conflict);
            }
            Ok(())
        })?;
        Ok(record)
    }

    pub fn load_applied(
        &self,
        state_dir: impl AsRef<Path>,
    ) -> SettingsResult<Option<AppliedSettings>> {
        let Some(state) = Directory::open(&absolute(state_dir.as_ref())?)? else {
            return Ok(None);
        };
        if state.read(APPLIED_FILE, MAX_SETTINGS_BYTES)?.is_none() {
            return Ok(None);
        }
        read_applied(&state, self.directory(false)?.path())
    }

    fn directory(&self, create: bool) -> SettingsResult<Arc<Directory>> {
        let mut pinned = self
            .inner
            .directory
            .lock()
            .map_err(|_| SettingsError::Invalid("settings directory lock is unavailable"))?;
        if let Some(directory) = pinned.as_ref() {
            return Ok(Arc::clone(directory));
        }
        let directory = if create {
            Directory::create(&self.inner.requested)?
        } else {
            Directory::open(&self.inner.requested)?.ok_or(SettingsError::Missing)?
        };
        let directory = Arc::new(directory);
        *pinned = Some(Arc::clone(&directory));
        Ok(directory)
    }
}

fn absolute(path: &Path) -> SettingsResult<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(SettingsError::Invalid("directory path is empty"));
    }
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    })
}

fn snapshot(directory: &Directory) -> SettingsResult<SettingsSnapshot> {
    let bytes = directory
        .read(SETTINGS_FILE, MAX_SETTINGS_BYTES)?
        .ok_or(SettingsError::Missing)?;
    let document = String::from_utf8(bytes)
        .map_err(|_| SettingsError::Invalid("settings document must be UTF-8"))?;
    snapshot_from_document(directory.path(), document)
}

fn snapshot_from_document(origin: &Path, toml: String) -> SettingsResult<SettingsSnapshot> {
    let settings = Settings::from_toml(&toml)?;
    let stamp = SettingsStamp {
        revision: settings.revision,
        digest: digest(toml.as_bytes()),
    };
    Ok(SettingsSnapshot {
        settings,
        stamp,
        toml,
        origin: origin.to_path_buf(),
    })
}

fn parse_document(document: &str) -> SettingsResult<DocumentMut> {
    document
        .parse()
        .map_err(|_| SettingsError::Invalid("malformed TOML document"))
}

fn require_stamp(actual: &SettingsStamp, expected: &SettingsStamp) -> SettingsResult<()> {
    if actual != expected || !valid_digest(&expected.digest) {
        return Err(SettingsError::Conflict);
    }
    Ok(())
}

fn next_revision(revision: u64) -> SettingsResult<u64> {
    revision
        .checked_add(1)
        .filter(|revision| *revision <= i64::MAX as u64)
        .ok_or(SettingsError::Invalid("settings revision is exhausted"))
}

fn merge_changes(existing: &mut Item, before: &Item, after: &Item) {
    if same_values(before, after) {
        return;
    }
    if let (Some(existing), Some(before), Some(after)) = (
        existing.as_table_like_mut(),
        before.as_table_like(),
        after.as_table_like(),
    ) {
        for (name, _) in before.iter() {
            if !after.contains_key(name) {
                existing.remove(name);
            }
        }
        for (name, after_value) in after.iter() {
            match (existing.get_mut(name), before.get(name)) {
                (Some(existing), Some(before)) => merge_changes(existing, before, after_value),
                (Some(existing), None) => replace_item(existing, after_value.clone()),
                (None, Some(before)) if same_values(before, after_value) => {}
                _ => {
                    existing.insert(name, after_value.clone());
                }
            }
        }
    } else {
        replace_item(existing, after.clone());
    }
}

fn same_values(before: &Item, after: &Item) -> bool {
    match (before.as_table_like(), after.as_table_like()) {
        (Some(before), Some(after)) => {
            before.len() == after.len()
                && before
                    .iter()
                    .all(|(key, value)| after.get(key).is_some_and(|next| same_values(value, next)))
        }
        _ => before.to_string() == after.to_string(),
    }
}

fn replace_item(existing: &mut Item, mut replacement: Item) {
    if let (Some(old), Some(new)) = (existing.as_value(), replacement.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    *existing = replacement;
}

fn read_applied(state: &Directory, config: &Path) -> SettingsResult<Option<AppliedSettings>> {
    let Some(bytes) = state.read(APPLIED_FILE, MAX_SETTINGS_BYTES)? else {
        return Ok(None);
    };
    let record = serde_json::from_slice(&bytes)
        .map_err(|_| SettingsError::Invalid("invalid applied settings record"))?;
    validate_applied(&record, state.path(), config)?;
    Ok(Some(record))
}

fn validate_applied(record: &AppliedSettings, state: &Path, config: &Path) -> SettingsResult<()> {
    if record.application != "strapon"
        || record.schema_version != SETTINGS_SCHEMA_VERSION
        || record.state_dir != state
        || record.config_dir != config
        || record.daemon.state_dir != state
        || record.daemon.config_dir != config
        || record.daemon.pid == 0
        || !record.daemon.executable.is_absolute()
        || !valid_digest(&record.effective_digest)
        || record
            .captured
            .as_ref()
            .is_some_and(|stamp| !valid_digest(&stamp.digest) || stamp.revision > i64::MAX as u64)
        || record
            .daemon
            .service_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 1024 || id.chars().any(char::is_control))
        || (record.captured.is_none() && !record.has_overrides)
    {
        return Err(SettingsError::Invalid(
            "applied settings record has a different owner or invalid identity",
        ));
    }
    Ok(())
}
