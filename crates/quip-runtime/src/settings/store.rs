use super::{
    APPLIED_RECORD_VERSION, AppliedSettings, MAX_SETTINGS_BYTES, Settings, SettingsError,
    SettingsResult, SettingsSnapshot, SettingsStamp, digest, filesystem::Directory, valid_digest,
};
use quip_types::DaemonIdentity;
use serde::{Deserialize, Serialize};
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

struct SettingsLock(File);

impl Drop for SettingsLock {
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
    pub fn lock_model_download(&self, model: &str) -> SettingsResult<impl Drop + use<>> {
        if quip_models::catalog::catalog_entry(model).is_none() {
            return Err(SettingsError::Invalid("unknown model in model storage"));
        }
        self.directory(true)?
            .try_lock(&format!("model-{model}.lock"))
            .map(SettingsLock)
    }

    /// Serialize setup commands while they prepare model and backend assets.
    pub fn lock_setup(&self) -> SettingsResult<impl Drop> {
        self.directory(true)?
            .try_lock("setup.lock")
            .map(SettingsLock)
    }

    pub(crate) fn lock_activation(&self) -> SettingsResult<SettingsActivation> {
        let directory = self.directory(false)?;
        let lock = SettingsLock(directory.try_lock(SETTINGS_LOCK)?);
        Ok(SettingsActivation {
            directory,
            _lock: lock,
        })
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
        self.persist_update(&directory, expected, merge_settings(&current, settings)?)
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
            schema_version: APPLIED_RECORD_VERSION,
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

pub(crate) struct SettingsActivation {
    directory: Arc<Directory>,
    _lock: SettingsLock,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetupSettings {
    before: Option<String>,
    desired: String,
}

impl SettingsActivation {
    pub(crate) fn prepare(
        &self,
        expected: Option<&SettingsStamp>,
        mut settings: Settings,
    ) -> SettingsResult<SetupSettings> {
        let before = self.current()?;
        let current = before
            .as_ref()
            .map(|before| snapshot_from_document(self.directory.path(), before.clone()))
            .transpose()?;
        if current.as_ref().map(|snapshot| &snapshot.stamp) != expected {
            return Err(SettingsError::Conflict);
        }
        let desired = match &current {
            Some(current) if current.settings == settings => current.toml.clone(),
            Some(current) => merge_settings(current, settings)?,
            None => {
                settings.revision = 0;
                settings.to_toml()?
            }
        };
        let prepared = SetupSettings { before, desired };
        // Verify the rollback revision can be stored before disturbing service.
        prepared.restored()?;
        Ok(prepared)
    }

    pub(crate) fn current(&self) -> SettingsResult<Option<String>> {
        self.directory
            .read(SETTINGS_FILE, MAX_SETTINGS_BYTES)?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| SettingsError::Invalid("settings document must be UTF-8"))
            })
            .transpose()
    }

    pub(crate) fn desired_stamp(&self, setup: &SetupSettings) -> SettingsResult<SettingsStamp> {
        snapshot_from_document(self.directory.path(), setup.desired.clone())
            .map(|snapshot| snapshot.stamp)
    }

    pub(crate) fn applied(&self, setup: &SetupSettings) -> SettingsResult<bool> {
        Ok(self.current()?.as_deref() == Some(setup.desired.as_str()))
    }

    pub(crate) fn apply(&self, setup: &SetupSettings) -> SettingsResult<()> {
        self.desired_stamp(setup)?;
        if setup.before.as_deref() == Some(setup.desired.as_str()) && self.applied(setup)? {
            return Ok(());
        }
        self.replace(setup.before.as_deref(), Some(&setup.desired))
    }

    pub(crate) fn verify_recoverable(&self, setup: &SetupSettings) -> SettingsResult<()> {
        let current = self.current()?;
        if current != setup.before
            && current.as_deref() != Some(&setup.desired)
            && current != setup.restored()?
        {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    }

    pub(crate) fn restore(&self, setup: &SetupSettings) -> SettingsResult<()> {
        let current = self.current()?;
        if current == setup.before {
            return Ok(());
        }
        let restored = setup.restored()?;
        if current == restored {
            return Ok(());
        }
        self.replace(Some(&setup.desired), restored.as_deref())
    }

    fn replace(&self, expected: Option<&str>, next: Option<&str>) -> SettingsResult<()> {
        let enforce = || {
            if self.current()?.as_deref() != expected {
                return Err(SettingsError::Conflict);
            }
            Ok(())
        };
        enforce()?;
        match next {
            Some(next) => self
                .directory
                .write(SETTINGS_FILE, next.as_bytes(), enforce),
            None => self.directory.remove(SETTINGS_FILE, enforce),
        }
    }
}

impl SetupSettings {
    fn restored(&self) -> SettingsResult<Option<String>> {
        let Some(before) = self.before.as_deref() else {
            return Ok(None);
        };
        if before == self.desired {
            return Ok(Some(before.to_owned()));
        }
        let revision = next_revision(Settings::from_toml(&self.desired)?.revision)?;
        let mut restored = parse_document(before)?;
        replace_item(&mut restored["revision"], toml_edit::value(revision as i64));
        Ok(Some(restored.to_string()))
    }
}

fn merge_settings(current: &SettingsSnapshot, mut settings: Settings) -> SettingsResult<String> {
    settings.revision = next_revision(current.settings.revision)?;
    let before = settings_for_merge(&current.settings)?;
    let after = settings_for_merge(&settings)?;
    let mut document = parse_document(&current.toml)?;
    let mut removed_comments = String::new();
    merge_changes(
        document.as_item_mut(),
        before.as_item(),
        after.as_item(),
        &mut removed_comments,
    );
    if !removed_comments.is_empty() {
        removed_comments.push_str(document.trailing().as_str().unwrap_or_default());
        document.set_trailing(removed_comments);
    }
    Ok(document.to_string())
}

/// The serializer omits tables equal to their defaults and empty nested maps.
/// Comparing their effective values instead means that crossing that boundary
/// changes individual leaves in the user's TOML: a table is neither replaced
/// nor removed as a whole, so the comments in it survive.
fn settings_for_merge(settings: &Settings) -> SettingsResult<DocumentMut> {
    let mut document = parse_document(&settings.to_toml()?)?;
    insert_table(&mut document, &["appearance"], &settings.appearance)?;
    insert_table(&mut document, &["agents"], &settings.agents)?;
    insert_table(&mut document, &["model_storage"], &settings.model_storage)?;
    insert_table(
        &mut document,
        &["model_storage", "locations"],
        &settings.model_storage.locations,
    )?;
    insert_table(&mut document, &["mcp"], &settings.mcp)?;
    insert_table(&mut document, &["extensions"], &settings.extensions)?;
    insert_table(&mut document, &["context"], &settings.context)?;
    insert_table(&mut document, &["thinking"], &settings.thinking)?;
    insert_table(
        &mut document,
        &["thinking", "models"],
        &settings.thinking.models,
    )?;
    insert_table(&mut document, &["goals"], &settings.goals)?;
    insert_table(&mut document, &["ui"], &settings.ui)?;
    insert_table(&mut document, &["images"], &settings.images)?;
    Ok(document)
}

/// Insert `value` as the table at `path` unless the document already has it.
/// Parents are inserted first, by earlier calls.
fn insert_table(
    document: &mut DocumentMut,
    path: &[&str],
    value: &impl Serialize,
) -> SettingsResult<()> {
    let (name, parents) = path.split_last().expect("a table path names its table");
    let mut table = document.as_table_mut();
    for parent in parents {
        match table.get_mut(parent).and_then(Item::as_table_mut) {
            Some(child) => table = child,
            None => return Ok(()),
        }
    }
    if !table.contains_key(name) {
        let encoded = toml_edit::ser::to_string_pretty(value)
            .map_err(|_| SettingsError::Invalid("settings cannot be encoded"))?;
        table.insert(name, parse_document(&encoded)?.into_item());
    }
    Ok(())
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

fn merge_changes(existing: &mut Item, before: &Item, after: &Item, removed_comments: &mut String) {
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
                // Returning a scalar to its default can omit its key. Keep any
                // user comments attached to that entry in the document.
                if let Some((key, value)) = existing.get_key_value(name)
                    && let Some(value) = value.as_value()
                {
                    for comment in [key.leaf_decor().prefix(), value.decor().suffix()]
                        .into_iter()
                        .flatten()
                        .filter_map(|raw| raw.as_str())
                        .map(str::trim)
                        .filter(|text| text.starts_with('#'))
                    {
                        removed_comments.push_str(comment);
                        removed_comments.push('\n');
                    }
                }
                existing.remove(name);
            }
        }
        for (name, after_value) in after.iter() {
            match (existing.get_mut(name), before.get(name)) {
                (Some(existing), Some(before)) => {
                    merge_changes(existing, before, after_value, removed_comments);
                }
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
        || record.schema_version != APPLIED_RECORD_VERSION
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

#[cfg(test)]
mod setup_tests {
    use super::*;

    #[test]
    fn rollback_restores_the_original_document_at_a_new_revision() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        let baseline = store
            .update_document(
                &created.stamp,
                &format!("# keep this comment\n{}", created.toml),
            )
            .unwrap();
        let activation = store.lock_activation().unwrap();
        let mut desired = baseline.settings.clone();
        desired.system_prompt = "temporary setup settings".into();
        let prepared = activation
            .prepare(Some(&baseline.stamp), desired.clone())
            .unwrap();
        activation.apply(&prepared).unwrap();
        assert_eq!(
            store.load().unwrap().settings.system_prompt,
            desired.system_prompt
        );
        activation.restore(&prepared).unwrap();
        activation.restore(&prepared).unwrap();
        let restored = store.load().unwrap();
        assert_eq!(
            restored.settings.system_prompt,
            baseline.settings.system_prompt
        );
        assert!(restored.toml.starts_with("# keep this comment\n"));
        assert_eq!(restored.settings.revision, baseline.settings.revision + 2);
    }

    #[test]
    fn fresh_rollback_removes_only_the_prepared_settings_file() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let _setup = store.lock_setup().unwrap();
        let activation = store.lock_activation().unwrap();
        let prepared = activation.prepare(None, Settings::default()).unwrap();
        activation.apply(&prepared).unwrap();
        activation.restore(&prepared).unwrap();
        assert!(matches!(store.load(), Err(SettingsError::Missing)));
    }
}
