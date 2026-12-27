use super::{
    APPLIED_RECORD_VERSION, AppliedSettings, MAX_SETTINGS_BYTES, Settings, SettingsError,
    SettingsResult, SettingsSnapshot, SettingsStamp,
    apply::{SettingsChange, changes},
    digest,
    filesystem::{Directory, FileKey, Lock},
    valid_digest,
};
use quip_types::DaemonIdentity;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use toml_edit::{DocumentMut, Item, TableLike};

#[cfg(test)]
mod plan;

pub(super) const SETTINGS_FILE: &str = "settings.toml";
pub(super) const SETTINGS_LOCK: &str = "settings.lock";
const APPLIED_FILE: &str = "applied-settings.json";
const APPLIED_LOCK: &str = "applied-settings.lock";

/// The caller holds settings.lock. Recheck after waiting for publication,
/// including live edits that would otherwise merge into the new document.
pub(super) fn require_writable(directory: &Directory) -> SettingsResult<()> {
    match crate::service::settings_reserved(directory.path()) {
        Ok(false) => Ok(()),
        Ok(true) => Err(SettingsError::OfflineUpdate),
        Err(_) => Err(SettingsError::Invalid(
            "cannot verify the service update. Check the installation with `quip doctor` before saving settings",
        )),
    }
}

/// A private configuration directory, pinned once it exists. Opening and
/// reading a store never create files or directories.
#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    /// What the readers that run before each use last found.
    recent: Mutex<super::tables::Recent>,
    requested: PathBuf,
    directory: Mutex<Option<Arc<Directory>>>,
    cache: Mutex<SnapshotCache>,
    review_epoch: AtomicU64,
}

/// Git's "racy" rule: bytes read within this long of their modification time
/// could change again without a different size or timestamp, so they are
/// read again, and compared by digest, before the parse is reused.
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// The last parse of `settings.toml`, reused while the file's metadata is
/// unchanged.
#[derive(Default)]
struct SnapshotCache(Option<CachedSnapshot>);

struct CachedSnapshot {
    key: FileKey,
    snapshot: Arc<SettingsSnapshot>,
    /// Taken before the bytes were last read, by the clock that sets mtimes.
    verified_at: SystemTime,
}

impl SnapshotCache {
    fn reusable(&self, key: &FileKey) -> Option<Arc<SettingsSnapshot>> {
        let cached = self.0.as_ref()?;
        (cached.key == *key && !racy(key, cached.verified_at)).then(|| Arc::clone(&cached.snapshot))
    }

    /// Records bytes read at `key`. Equal bytes keep the earlier parse.
    fn fill(
        &mut self,
        origin: &Path,
        key: FileKey,
        bytes: Vec<u8>,
        verified_at: SystemTime,
    ) -> SettingsResult<Arc<SettingsSnapshot>> {
        let snapshot = match self.0.take() {
            Some(cached)
                if cached.snapshot.origin == origin
                    && cached.snapshot.stamp.digest == digest(&bytes) =>
            {
                cached.snapshot
            }
            _ => {
                let document = String::from_utf8(bytes)
                    .map_err(|_| SettingsError::Invalid("settings document must be UTF-8"))?;
                Arc::new(snapshot_from_document(origin, document)?)
            }
        };
        self.0 = Some(CachedSnapshot {
            key,
            snapshot: Arc::clone(&snapshot),
            verified_at,
        });
        Ok(snapshot)
    }
}

/// Whether bytes read at `verified_at` could differ from the file at `key`
/// although its metadata has not changed, so they must be read again.
pub(super) fn racy(key: &FileKey, verified_at: SystemTime) -> bool {
    let (seconds, nanos) = key.mtime;
    let modified = u64::try_from(seconds)
        .ok()
        .zip(u32::try_from(nanos).ok())
        .and_then(|(seconds, nanos)| UNIX_EPOCH.checked_add(Duration::new(seconds, nanos)))
        .and_then(|modified| modified.checked_add(RACY_WINDOW));
    modified.is_none_or(|stable| verified_at < stable)
}

impl SettingsStore {
    pub fn open(config_dir: impl AsRef<Path>) -> SettingsResult<Self> {
        let requested = absolute(config_dir.as_ref())?;
        let directory = Directory::open(&requested)?.map(Arc::new);
        Ok(Self {
            inner: Arc::new(StoreInner {
                recent: Mutex::default(),
                requested,
                directory: Mutex::new(directory),
                cache: Mutex::default(),
                review_epoch: AtomicU64::new(0),
            }),
        })
    }

    pub fn load(&self) -> SettingsResult<SettingsSnapshot> {
        self.directory(false)
            .and_then(|directory| snapshot(&directory))
            .inspect_err(|_| self.invalidate_reviews())
    }

    /// A reader that observed a failure must invalidate pending decisions
    /// even if the same file is readable again at the next check.
    pub(super) fn invalidate_reviews(&self) {
        self.inner.review_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn review_epoch(&self) -> u64 {
        self.inner.review_epoch.load(Ordering::Acquire)
    }

    /// `load` for readers that run on every use. While the file's device,
    /// inode, size and timestamps are unchanged it reuses the last parse, so
    /// a call costs an `fstat` and `lstat` that check the pinned directory,
    /// then one `openat` and `fstat`. A file modified less than two seconds
    /// earlier is read and hashed again, and a changed one is parsed again,
    /// up to `MAX_SETTINGS_BYTES`. It fails the same way `load` does.
    pub fn load_cached(&self) -> SettingsResult<Arc<SettingsSnapshot>> {
        self.load_with_key().map(|(_, snapshot)| snapshot)
    }

    pub(crate) fn load_with_key(&self) -> SettingsResult<(FileKey, Arc<SettingsSnapshot>)> {
        self.cached_snapshot()
            .inspect_err(|_| self.invalidate_reviews())
    }

    fn cached_snapshot(&self) -> SettingsResult<(FileKey, Arc<SettingsSnapshot>)> {
        let directory = self.directory(false)?;
        let mut cache = self
            .inner
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let verified_at = SystemTime::now();
        let read = directory.read_unless(SETTINGS_FILE, MAX_SETTINGS_BYTES, |key| {
            cache.reusable(key).is_some()
        });
        let result = match read {
            Ok(None) => Err(SettingsError::Missing),
            Ok(Some((key, None))) => cache
                .reusable(&key)
                .map(|snapshot| (key, snapshot))
                .ok_or(SettingsError::Conflict),
            Ok(Some((key, Some(bytes)))) => cache
                .fill(directory.path(), key, bytes, verified_at)
                .map(|snapshot| (key, snapshot)),
            Err(error) => Err(error),
        };
        if result.is_err() {
            cache.0 = None;
        }
        result
    }

    /// The settings file's device, inode, size and timestamps, which every
    /// save and hand edit changes, or `None` while it is absent or cannot
    /// be opened. It costs the directory checks, one `openat` and `fstat`,
    /// and reads nothing.
    pub(crate) fn file_key(&self) -> Option<FileKey> {
        let key = self
            .directory(false)
            .and_then(|directory| {
                directory.read_unless(SETTINGS_FILE, MAX_SETTINGS_BYTES, |_| true)
            })
            .ok()
            .flatten()
            .map(|(key, _)| key);
        if key.is_none() {
            self.invalidate_reviews();
        }
        key
    }

    /// Explicit initialization never replaces an existing settings file.
    pub fn initialize(&self, mut settings: Settings) -> SettingsResult<SettingsSnapshot> {
        settings.revision = 0;
        settings.capacity.validate_gpu_edit()?;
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
        require_writable(&directory)?;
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
    }

    /// Serialize setup commands while they prepare model and backend assets.
    pub fn lock_setup(&self) -> SettingsResult<impl Drop> {
        self.directory(true)?.try_lock("setup.lock")
    }

    pub(crate) fn lock_activation(&self) -> SettingsResult<SettingsActivation> {
        let directory = self.directory(false)?;
        let lock = directory.try_lock(SETTINGS_LOCK)?;
        Ok(SettingsActivation {
            directory,
            _lock: lock,
        })
    }

    /// Updates only changed leaves in the original document, retaining comments
    /// and formatting on unchanged values and decorations on changed values.
    /// Empty tables that the settings would not write are removed.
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

    /// Saves the changes `edited` makes to `baseline`, the settings an edit
    /// started from, onto the file as it is now. Changes saved since
    /// `baseline` to other settings are kept; one to a setting this save
    /// changes is a `Conflict`. So a save that waits while an activation
    /// holds the settings lock lands on the settings the activation leaves,
    /// applied or restored. A pending offline service update that needs
    /// those exact settings refuses the save until the operator finishes.
    pub fn update_live(
        &self,
        baseline: &Settings,
        edited: &Settings,
    ) -> SettingsResult<SettingsSnapshot> {
        let directory = self.directory(false)?;
        let _lock = directory.lock(SETTINGS_LOCK)?;
        let current = snapshot(&directory)?;
        let settings = current.settings.with_changes(baseline, edited, |_| true)?;
        self.persist_update(
            &directory,
            &current.stamp,
            merge_settings(&current, settings)?,
        )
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

    /// Sets one leaf of the saved document in place, or removes it when
    /// `value` is `None`. `path` is a dotted TOML key, such as `ui.tui_mode`
    /// or `thinking.models."qwen3.5"`. `value` is read as a TOML literal when
    /// the settings accept it that way, and otherwise as text. A default the
    /// serializer leaves out removes the key instead, as `None` does. A
    /// removal also removes the tables on the path it leaves empty, unless a
    /// table carries a comment, and the tables above the key that it leaves
    /// empty and that a whole-document save would not write. An unchanged
    /// document keeps its revision.
    pub fn set(
        &self,
        expected: &SettingsStamp,
        path: &str,
        value: Option<&str>,
    ) -> SettingsResult<SettingsSnapshot> {
        let current = self.load()?;
        require_stamp(&current.stamp, expected)?;
        let document = set_leaf(&current.toml, path, value)?;
        if document == current.toml {
            return Ok(current);
        }
        self.update_document(expected, &document)
    }

    fn persist_update(
        &self,
        directory: &Directory,
        expected: &SettingsStamp,
        document: String,
    ) -> SettingsResult<SettingsSnapshot> {
        require_writable(directory)?;
        let result = snapshot_from_document(directory.path(), document)?;
        result.settings.capacity.validate_gpu_edit()?;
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

    pub(super) fn directory(&self, create: bool) -> SettingsResult<Arc<Directory>> {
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

    pub(super) fn recent_state(&self) -> &Mutex<super::tables::Recent> {
        &self.inner.recent
    }

    /// `settings.toml`'s key and bytes, or `None` when it is absent. The
    /// bytes are `None` when `reuse` accepts the key, and are then not read.
    pub(super) fn read_settings_unless(
        &self,
        reuse: impl Fn(&FileKey) -> bool,
    ) -> SettingsResult<Option<(FileKey, Option<Vec<u8>>)>> {
        self.directory(false)?
            .read_unless(SETTINGS_FILE, MAX_SETTINGS_BYTES, reuse)
    }

    /// When a file in the settings directory was last created, removed or
    /// renamed.
    pub(super) fn directory_modified(&self) -> SettingsResult<std::time::SystemTime> {
        self.directory(false)?.modified()
    }

    /// The configuration directory as the store was opened with it.
    pub(crate) fn requested(&self) -> &Path {
        &self.inner.requested
    }
}

pub(crate) struct SettingsActivation {
    directory: Arc<Directory>,
    _lock: Lock,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetupSettings {
    before: Option<String>,
    desired: String,
}

impl SettingsActivation {
    /// Build a proposed edit without making it visible to any other launch.
    pub(crate) fn prepare_plan(
        &self,
        stamp: &SettingsStamp,
        planned: Settings,
    ) -> SettingsResult<SetupSettings> {
        require_writable(&self.directory)?;
        let edit = self.prepare(Some(stamp), planned.clone())?;
        let prepared = self.desired_snapshot(&edit)?;
        let mut expected = planned;
        expected.revision = prepared.stamp.revision;
        if prepared.settings != expected {
            return Err(SettingsError::Conflict);
        }
        Ok(edit)
    }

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
        self.desired_snapshot(setup).map(|snapshot| snapshot.stamp)
    }

    pub(crate) fn desired_snapshot(
        &self,
        setup: &SetupSettings,
    ) -> SettingsResult<SettingsSnapshot> {
        snapshot_from_document(self.directory.path(), setup.desired.clone())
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

    /// The stamp a daemon started after the rollback must have captured.
    /// A candidate's stamp is insufficient even if it uses the same binary.
    pub(crate) fn restored_stamp(
        &self,
        setup: &SetupSettings,
    ) -> SettingsResult<Option<SettingsStamp>> {
        let Some(restored) = self.current()? else {
            return Ok(None);
        };
        // Activation may have stopped before it published the edit.
        if setup.before.as_ref() != Some(&restored) && setup.restored()?.as_ref() != Some(&restored)
        {
            return Ok(None);
        }
        Ok(Some(
            snapshot_from_document(self.directory.path(), restored)?.stamp,
        ))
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
        // Restoring the original fields may need an extra revision digit.
        // Validate those bytes before draining and again during recovery.
        let restored = restored.to_string();
        Settings::from_toml(&restored)?;
        Ok(Some(restored))
    }
}

fn merge_settings(current: &SettingsSnapshot, mut settings: Settings) -> SettingsResult<String> {
    settings.revision = next_revision(current.settings.revision)?;
    let before = settings_for_merge(&current.settings)?;
    let after = settings_for_merge(&settings)?;
    let mut document = parse_document(&current.toml)?;
    let mut removed_comments = String::new();
    if !matches!(
        settings.capacity.gpus,
        crate::capacity::host::GpuChoice::Budgets(_)
    ) {
        remove_gpu_table(&mut document, &mut removed_comments);
    }
    merge_changes(
        document.as_item_mut(),
        before.as_item(),
        after.as_item(),
        &mut removed_comments,
    );
    keep_removed_comments(&mut document, removed_comments);
    // Neither side of the merge has an empty table that the settings leave
    // out, such as an `[agents.mail]` whose last key went, so it is removed
    // here rather than compared.
    without_empty_tables(document.to_string(), None)
}

/// Removes the empty tables that a whole-document save of `document`'s
/// settings would not write, such as `[agents.mail]` once its last key is
/// gone, and keeps their comments at the end. A build without such a table
/// refuses it even when it is empty. `along` limits this to the tables on
/// that key path. A table the merge keeps, such as `[agents]` or `[skills]`,
/// stays even when empty, and so does an empty `[tools]`, `[retry]`, `[reasoning]` or
/// `[ui.terminal]` with a comment on it; one without a comment goes, as a
/// build from before that table refuses it.
fn without_empty_tables(
    document: String,
    along: Option<&[toml_edit::Key]>,
) -> SettingsResult<String> {
    let settings = Settings::from_toml(&document)?;
    let mut written = settings_for_merge(&settings)?;
    let mut pruned = parse_document(&document)?;
    for (path, default) in [
        (&["tools"][..], settings.tools.is_default()),
        (&["retry"][..], settings.retry.is_default()),
        (&["reasoning"][..], settings.reasoning.is_default()),
        (&["ui", "terminal"][..], settings.ui.terminal.is_default()),
    ] {
        if default && !commented_table(pruned.as_table(), path) {
            remove_table(written.as_table_mut(), path);
        }
    }
    let mut comments = String::new();
    drop_empty_tables(
        pruned.as_table_mut(),
        Some(written.as_table()),
        along,
        &mut comments,
    );
    keep_removed_comments(&mut pruned, comments);
    let pruned = pruned.to_string();
    // An empty table that is not written holds a default, so removing it
    // changes no setting; if it ever did, the document stays as it was.
    Ok(
        if pruned != document && Settings::from_toml(&pruned).is_ok_and(|now| now == settings) {
            pruned
        } else {
            document
        },
    )
}

/// Removes, deepest first, each table under `existing` that is empty and that
/// `written` does not have, along `along` when it is given.
fn drop_empty_tables(
    existing: &mut dyn TableLike,
    written: Option<&dyn TableLike>,
    along: Option<&[toml_edit::Key]>,
    comments: &mut String,
) {
    let names: Vec<String> = match along {
        Some([]) => return,
        Some([next, ..]) => vec![next.get().to_owned()],
        None => existing.iter().map(|(name, _)| name.to_owned()).collect(),
    };
    for name in names {
        let written = written.and_then(|written| written.get(&name));
        let Some(table) = existing.get_mut(&name).and_then(Item::as_table_like_mut) else {
            continue;
        };
        drop_empty_tables(
            table,
            written.and_then(Item::as_table_like),
            along.map(|path| &path[1..]),
            comments,
        );
        if table.is_empty() && written.is_none() {
            if let Some((key, item)) = existing.get_key_value(&name) {
                keep_comments(key, item, comments);
            }
            existing.remove(&name);
        }
    }
}

/// Whether `document` has the table at `path` with a comment on its header.
fn commented_table(document: &dyn TableLike, path: &[&str]) -> bool {
    let Some((name, parents)) = path.split_last() else {
        return false;
    };
    let mut table = document;
    for parent in parents {
        match table.get(parent).and_then(Item::as_table_like) {
            Some(child) => table = child,
            None => return false,
        }
    }
    table.get_key_value(name).is_some_and(|(key, item)| {
        let mut comments = String::new();
        keep_comments(key, item, &mut comments);
        !comments.is_empty()
    })
}

/// Removes the table at `path` from `document`, if it is there.
fn remove_table(document: &mut dyn TableLike, path: &[&str]) {
    let Some((name, parents)) = path.split_last() else {
        return;
    };
    let mut table = document;
    for parent in parents {
        match table.get_mut(parent).and_then(Item::as_table_like_mut) {
            Some(child) => table = child,
            None => return,
        }
    }
    table.remove(name);
}

/// Collects the comments on an entry about to be removed.
fn keep_comments(key: &toml_edit::Key, item: &Item, comments: &mut String) {
    let decor = match item {
        Item::Value(value) => value.decor(),
        Item::Table(table) => table.decor(),
        _ => return,
    };
    for comment in [key.leaf_decor().prefix(), decor.prefix(), decor.suffix()]
        .into_iter()
        .flatten()
        .filter_map(|raw| raw.as_str())
        .map(str::trim)
        .filter(|text| text.starts_with('#'))
    {
        comments.push_str(comment);
        comments.push('\n');
    }
}

/// Puts the comments of removed entries at the end of the document.
fn keep_removed_comments(document: &mut DocumentMut, mut comments: String) {
    if !comments.is_empty() {
        comments.push_str(document.trailing().as_str().unwrap_or_default());
        document.set_trailing(comments);
    }
}

/// The serializer omits tables equal to their defaults and empty nested maps.
/// Comparing their effective values instead means that crossing that boundary
/// changes individual leaves in the user's TOML: a table is neither replaced
/// nor removed as a whole, so the comments in it survive.
pub(super) fn settings_for_merge(settings: &Settings) -> SettingsResult<DocumentMut> {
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
    insert_table(&mut document, &["tools"], &settings.tools)?;
    insert_table(&mut document, &["context"], &settings.context)?;
    insert_table(&mut document, &["thinking"], &settings.thinking)?;
    insert_table(&mut document, &["reasoning"], &settings.reasoning)?;
    insert_table(
        &mut document,
        &["thinking", "models"],
        &settings.thinking.models,
    )?;
    insert_table(&mut document, &["goals"], &settings.goals)?;
    insert_table(&mut document, &["ui"], &settings.ui)?;
    insert_table(&mut document, &["ui", "terminal"], &settings.ui.terminal)?;
    insert_table(&mut document, &["images"], &settings.images)?;
    insert_table(&mut document, &["retry"], &settings.retry)?;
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

/// A whole-document save can write a GPU choice as `[capacity.gpus]`.
/// Retain comments from that table and its UUID entries when replacing it
/// with a list, the default, or the CLI's inline table.
fn remove_gpu_table(document: &mut DocumentMut, comments: &mut String) {
    let Some(capacity) = document
        .get_mut("capacity")
        .and_then(Item::as_table_like_mut)
    else {
        return;
    };
    let Some((key, item)) = capacity.get_key_value("gpus") else {
        return;
    };
    let Some(limits) = item.as_table() else {
        return;
    };
    keep_comments(key, item, comments);
    for (name, _) in limits.iter() {
        if let Some((key, item)) = limits.get_key_value(name) {
            keep_comments(key, item, comments);
        }
    }
    capacity.remove("gpus");
}

/// Paths name keys, never values, in errors: a value can be a credential.
fn set_leaf(document: &str, path: &str, value: Option<&str>) -> SettingsResult<String> {
    let keys = toml_edit::Key::parse(path).map_err(|_| {
        SettingsError::Invalid("a settings path is a dotted TOML key, such as ui.tui_mode")
    })?;
    let (leaf, parents) = keys.split_last().ok_or(SettingsError::Invalid(
        "a settings path is a dotted TOML key, such as ui.tui_mode",
    ))?;
    if parents.is_empty() && matches!(leaf.get(), "schema_version" | "revision") {
        return Err(SettingsError::Invalid(
            "schema_version and revision are managed by Quip",
        ));
    }
    let edit = |item: Option<Item>| -> SettingsResult<String> {
        let mut document = parse_document(document)?;
        let mut removed_comments = String::new();
        if matches!(parents, [parent] if parent.get() == "capacity") && leaf.get() == "gpus" {
            remove_gpu_table(&mut document, &mut removed_comments);
        }
        let mut table: &mut dyn TableLike = document.as_table_mut();
        for key in parents {
            if !table.contains_key(key.get()) {
                let mut child = toml_edit::Table::new();
                child.set_implicit(true);
                table.insert(key.get(), Item::Table(child));
            }
            table = table
                .get_mut(key.get())
                .and_then(Item::as_table_like_mut)
                .ok_or(SettingsError::Invalid(
                    "a settings path continues past a value",
                ))?;
        }
        let unset = item.is_none();
        match (item, table.get_mut(leaf.get())) {
            (None, Some(existing)) if !existing.is_value() => {
                return Err(SettingsError::Invalid(
                    "a settings path names a table; unset one of its keys",
                ));
            }
            (None, _) => {
                table.remove(leaf.get());
            }
            (Some(item), Some(existing)) if existing.is_value() => replace_item(existing, item),
            (Some(_), Some(_)) => {
                return Err(SettingsError::Invalid(
                    "a settings path names a table; set one of its keys",
                ));
            }
            (Some(item), None) => {
                table.insert(leaf.get(), item);
            }
        }
        if unset {
            remove_emptied_tables(&mut document, parents);
        }
        keep_removed_comments(&mut document, removed_comments);
        let document = document.to_string();
        Settings::from_toml(&document)?;
        Ok(document)
    };
    let Some(value) = value else {
        let removed = edit(None)?;
        // An absent key is at its default already, unless no setting has
        // this path: a typo must not report success, even when the removal
        // changed the document by removing an empty table on the path.
        if omitted(document, &keys)?
            && let Err(SettingsError::UnknownSetting(_)) = edit(Some(toml_edit::value(false)))
        {
            return Err(SettingsError::Invalid(
                "the settings path names no setting this build knows",
            ));
        }
        return without_empty_tables(removed, Some(parents));
    };
    let text = || edit(Some(toml_edit::value(value)));
    let set = match value.parse::<toml_edit::Value>() {
        // `true` for a prompt is text; `false` for a switch is a literal.
        Ok(mut literal) => {
            literal.decor_mut().clear();
            edit(Some(Item::Value(literal))).or_else(|error| text().map_err(|_| error))
        }
        Err(_) => text(),
    }?;
    // A value the serializer leaves out is a default that an older build may
    // not know as a key, such as `skills.builtin = true`, so it is removed
    // rather than written, as a whole-document save would. So is a table that
    // this leaves empty, such as `[agents.mail]`.
    let settings = Settings::from_toml(&set)?;
    if omitted(&settings.to_toml()?, &keys)? {
        let removed = edit(None)?;
        if Settings::from_toml(&removed)? == settings {
            return without_empty_tables(removed, Some(parents));
        }
    }
    Ok(set)
}

/// Removes each table on `path` that an unset left empty, deepest first, so
/// clearing the last per-model level leaves no empty `[thinking.models]`
/// that a build from before the table refuses. A table that carries a
/// comment stays, since the comment is the user's.
fn remove_emptied_tables(document: &mut DocumentMut, path: &[toml_edit::Key]) {
    for depth in (1..=path.len()).rev() {
        let Some((name, parents)) = path[..depth].split_last() else {
            return;
        };
        let mut table: &mut dyn TableLike = document.as_table_mut();
        for key in parents {
            match table.get_mut(key.get()).and_then(Item::as_table_like_mut) {
                Some(child) => table = child,
                None => return,
            }
        }
        let emptied = table.get(name.get()).is_some_and(|item| {
            item.as_table_like().is_some_and(TableLike::is_empty) && !commented(item)
        });
        if !emptied {
            return;
        }
        table.remove(name.get());
    }
}

/// Whether a table carries a comment before its header or after it.
fn commented(item: &Item) -> bool {
    let decor = match item {
        Item::Table(table) => table.decor(),
        Item::Value(value) => value.decor(),
        _ => return false,
    };
    [decor.prefix(), decor.suffix()]
        .into_iter()
        .flatten()
        .any(|raw| raw.as_str().is_some_and(|text| text.contains('#')))
}

impl SettingsSnapshot {
    /// Preview the exact TOML edit `SettingsStore::set` would make, so the
    /// caller can verify any model it selects before committing the edit.
    pub fn preview_set(&self, path: &str, value: Option<&str>) -> SettingsResult<Settings> {
        Settings::from_toml(&set_leaf(&self.toml, path, value)?)
    }

    /// Whether the saved setting at `path` already holds `value`, read as
    /// [`SettingsStore::set`] reads it: setting `value` would change no
    /// setting. `None` asks whether removing the key would change none, so a
    /// key at its default holds `None` too. A client that last saw `value`
    /// checks this before it saves over the key, to find a change made
    /// elsewhere since.
    pub fn holds(&self, path: &str, value: Option<&str>) -> SettingsResult<bool> {
        Ok(self.preview_set(path, value)? == self.settings)
    }
}

/// Whether the serialized `document` leaves out the key at `path`.
fn omitted(document: &str, path: &[toml_edit::Key]) -> SettingsResult<bool> {
    let document = parse_document(document)?;
    let mut item = document.as_item();
    for key in path {
        match item.get(key.get()) {
            Some(child) => item = child,
            None => return Ok(true),
        }
    }
    Ok(false)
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

impl Settings {
    /// These settings with each change `edited` makes to `baseline` that
    /// `keep` selects, leaf by leaf as [`changes`] lists them. When these
    /// settings also changed the same setting since `baseline`, such as
    /// `[agents]` or `[execution]`, whose values depend on each other, the
    /// two edits conflict and the result is a `Conflict`. A change to another
    /// setting is kept.
    pub fn with_changes(
        &self,
        baseline: &Settings,
        edited: &Settings,
        keep: impl Fn(&SettingsChange) -> bool,
    ) -> SettingsResult<Settings> {
        let ours: Vec<SettingsChange> = changes(baseline, edited)?
            .into_iter()
            .filter(|change| keep(change))
            .collect();
        if ours.is_empty() {
            return Ok(self.clone());
        }
        let theirs = changes(baseline, self)?;
        if ours.iter().any(|ours| {
            theirs
                .iter()
                .any(|theirs| overlap(&ours.path, &theirs.path))
        }) {
            return Err(SettingsError::Conflict);
        }
        let before = settings_for_merge(baseline)?;
        let edited = settings_for_merge(edited)?;
        let mut after = before.clone();
        for change in &ours {
            let keys = toml_edit::Key::parse(&change.path)
                .map_err(|_| SettingsError::Invalid("unreadable settings path"))?;
            copy_leaf(after.as_item_mut(), edited.as_item(), &keys);
            // A plan is optional, but an empty plan is invalid. Drop its
            // table once the selected changes remove its final key.
            if change.path.starts_with("capacity.plan.")
                && let Some((_, parents)) = keys.split_last()
            {
                remove_emptied_tables(&mut after, parents);
            }
        }
        let mut document = settings_for_merge(self)?;
        merge_changes(
            document.as_item_mut(),
            before.as_item(),
            after.as_item(),
            &mut String::new(),
        );
        Settings::from_toml(&document.to_string())
    }
}

/// Whether two changed leaves belong to the same top-level setting.
fn overlap(first: &str, second: &str) -> bool {
    let setting = |path: &str| {
        toml_edit::Key::parse(path)
            .ok()
            .and_then(|keys| keys.first().map(|key| key.get().to_owned()))
    };
    setting(first).is_some_and(|first| Some(first) == setting(second))
}

/// Sets the leaf at `keys` in `target` to its value in `source`, or removes
/// it when `source` has none, adding the tables on its way.
fn copy_leaf(target: &mut Item, source: &Item, keys: &[toml_edit::Key]) {
    let Some((leaf, parents)) = keys.split_last() else {
        return;
    };
    let mut from = source.as_table_like();
    let Some(mut table) = target.as_table_like_mut() else {
        return;
    };
    for key in parents {
        from = from
            .and_then(|from| from.get(key.get()))
            .and_then(Item::as_table_like);
        if table.get(key.get()).is_none() {
            table.insert(key.get(), Item::Table(toml_edit::Table::new()));
        }
        let Some(child) = table.get_mut(key.get()).and_then(Item::as_table_like_mut) else {
            return;
        };
        table = child;
    }
    match from.and_then(|from| from.get(leaf.get())) {
        Some(item) => {
            table.insert(leaf.get(), item.clone());
        }
        None => {
            table.remove(leaf.get());
        }
    }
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
                    && value.is_value()
                {
                    keep_comments(key, value, removed_comments);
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
    use quip_types::{AgentFileAccess, AgentPermissions};

    /// A permission save waits while an activation holds the settings lock,
    /// then lands on the settings the activation leaves: the applied ones,
    /// the ones it restored after applying, and the untouched ones it
    /// restored after the daemon refused to stop.
    #[test]
    fn a_live_save_during_an_activation_lands_on_the_settings_it_leaves() {
        for (apply, restore, prompt) in [
            (true, false, "settings the activation applied"),
            (true, true, ""),
            (false, true, ""),
        ] {
            let root = tempfile::tempdir().unwrap();
            let store = SettingsStore::open(root.path().join("config")).unwrap();
            let mut initial = Settings::default();
            initial.agents.permissions = AgentPermissions::RESEARCH;
            let baseline = store.initialize(initial).unwrap();
            let activation = store.lock_activation().unwrap();
            let mut desired = baseline.settings.clone();
            desired.system_prompt = "settings the activation applied".into();
            let prepared = activation.prepare(Some(&baseline.stamp), desired).unwrap();

            let mut edited = baseline.settings.clone();
            edited.agents.permissions = AgentPermissions::FULL;
            let (writer, opened) = (store.clone(), baseline.settings.clone());
            let save = std::thread::spawn(move || writer.update_live(&opened, &edited));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!save.is_finished(), "the save waits for the activation");
            if apply {
                activation.apply(&prepared).unwrap();
            }
            if restore {
                activation.restore(&prepared).unwrap();
            }
            let left = store.load().unwrap();
            assert!(!save.is_finished());
            drop(activation);

            let saved = save.join().unwrap().unwrap();
            assert_eq!(saved.settings.agents.permissions, AgentPermissions::FULL);
            assert_eq!(saved.settings.system_prompt, prompt);
            assert_eq!(saved.settings.revision, left.settings.revision + 1);
            assert_eq!(store.load().unwrap().stamp, saved.stamp);
        }
    }

    /// Another writer's change to a different setting is kept, and one to a
    /// setting this save changes, such as `[agents]` or the backend,
    /// conflicts.
    #[test]
    fn a_live_save_keeps_changes_to_other_settings_and_conflicts_on_its_own() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let mut initial = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(
                crate::settings::ManagedOmlxSettings::new("/fixture/python".into()),
            ),
            ..Settings::default()
        };
        initial.agents.permissions = AgentPermissions::RESEARCH;
        let opened = store.initialize(initial).unwrap().settings;
        let elsewhere = |edit: fn(&mut Settings)| {
            let current = store.load().unwrap();
            let mut settings = current.settings.clone();
            edit(&mut settings);
            store.update(&current.stamp, settings).unwrap();
        };
        elsewhere(|settings| {
            settings.appearance.hide_thinking = false;
            settings.system_prompt = "Saved elsewhere.".into();
        });

        let mut edited = opened.clone();
        edited.agents.permissions.files = AgentFileAccess::ReadWrite;
        let saved = store.update_live(&opened, &edited).unwrap().settings;
        assert_eq!(saved.agents.permissions.files, AgentFileAccess::ReadWrite);
        assert!(!saved.appearance.hide_thinking);
        assert_eq!(saved.system_prompt, "Saved elsewhere.");

        // `[agents]`, changed elsewhere since the edit began.
        let mut spawn = opened.clone();
        spawn.agents.permissions.spawn = false;
        elsewhere(|settings| settings.agents.max_depth = 5u16.try_into().unwrap());
        let before = store.load().unwrap();
        assert!(matches!(
            store.update_live(&opened, &spawn),
            Err(SettingsError::Conflict)
        ));
        assert_eq!(store.load().unwrap().stamp, before.stamp);

        // A model change against an instance count changed elsewhere.
        elsewhere(|settings| {
            let crate::settings::ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution
            else {
                unreachable!()
            };
            managed.instances = std::num::NonZeroU32::new(2);
        });
        let mut model = opened.clone();
        let crate::settings::ExecutionSettings::ManagedOmlx(managed) = &mut model.execution else {
            unreachable!()
        };
        managed.model = "qwen4-standard".into();
        assert!(matches!(
            store.update_live(&opened, &model),
            Err(SettingsError::Conflict)
        ));
    }

    /// `with_changes` takes only the leaves `keep` selects, and a table that
    /// only the edit has is added.
    #[test]
    fn selected_changes_are_taken_alone() {
        let baseline = Settings::default();
        let mut edited = baseline.clone();
        edited.agents.permissions = AgentPermissions::RESEARCH;
        edited.system_prompt = "Edited.".into();
        edited
            .model_storage
            .locations
            .insert("qwen4-standard".into(), "/models/qwen".into());
        let live = baseline
            .with_changes(&baseline, &edited, |change| {
                change.class < crate::settings::ApplyClass::NextTurn
            })
            .unwrap();
        assert_eq!(live.agents.permissions, AgentPermissions::RESEARCH);
        assert_eq!(live.system_prompt, "");
        assert!(live.model_storage.locations.is_empty());
        let all = live.with_changes(&live, &edited, |_| true).unwrap();
        assert_eq!(all, edited);
    }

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

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::fs::File;

    fn key(ino: u64, size: u64, mtime: i64) -> FileKey {
        FileKey {
            dev: 1,
            ino,
            size,
            mtime: (mtime, 0),
            ctime: (mtime, 0),
        }
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn document(prompt: &str) -> Vec<u8> {
        Settings {
            system_prompt: prompt.into(),
            ..Settings::default()
        }
        .to_toml()
        .unwrap()
        .into_bytes()
    }

    #[test]
    fn unchanged_metadata_reuses_the_parse_and_a_new_inode_does_not() {
        let origin = Path::new("/config");
        let mut cache = SnapshotCache::default();
        let first = cache
            .fill(origin, key(1, 10, 100), document("one"), at(200))
            .unwrap();
        let reused = cache.reusable(&key(1, 10, 100)).unwrap();
        assert!(Arc::ptr_eq(&first, &reused));
        // An atomic replacement has a new inode even with equal size and mtime.
        assert!(cache.reusable(&key(2, 10, 100)).is_none());
        assert!(cache.reusable(&key(1, 11, 100)).is_none());
    }

    #[test]
    fn bytes_read_within_the_racy_window_are_read_again_and_compared_by_digest() {
        let origin = Path::new("/config");
        let mut cache = SnapshotCache::default();
        let recent = key(1, 10, 100);
        let first = cache
            .fill(origin, recent, document("one"), at(101))
            .unwrap();
        assert!(
            cache.reusable(&recent).is_none(),
            "verified 1 s after mtime"
        );
        // Equal bytes keep the parse and, verified later, become reusable.
        let again = cache
            .fill(origin, recent, document("one"), at(103))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert!(Arc::ptr_eq(&cache.reusable(&recent).unwrap(), &first));
        // A same-size edit in place inside the window is a different parse.
        let mut cache = SnapshotCache::default();
        cache
            .fill(origin, recent, document("one"), at(100))
            .unwrap();
        let edited = cache
            .fill(origin, recent, document("two"), at(101))
            .unwrap();
        assert_eq!(edited.settings.system_prompt, "two");
        assert!(cache.reusable(&recent).is_none());
        // Timestamps before the epoch are always racy.
        assert!(racy(&key(1, 10, -5), at(1_000)));
    }

    #[test]
    fn invalid_bytes_fail_closed_and_clear_the_cache() {
        let origin = Path::new("/config");
        let mut cache = SnapshotCache::default();
        cache
            .fill(origin, key(1, 10, 100), document("one"), at(200))
            .unwrap();
        assert!(
            cache
                .fill(
                    origin,
                    key(1, 12, 300),
                    b"schema_version = 1\n[x]\n".to_vec(),
                    at(400)
                )
                .is_err()
        );
        assert!(cache.reusable(&key(1, 10, 100)).is_none());
    }

    #[test]
    fn load_cached_follows_saves_and_manual_edits_through_the_store() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        assert!(matches!(store.load_cached(), Err(SettingsError::Missing)));
        let created = store.initialize(Settings::default()).unwrap();
        let path = created.origin.join(SETTINGS_FILE);
        // Age the file past the racy window so the next reads can reuse it.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        let first = store.load_cached().unwrap();
        assert!(Arc::ptr_eq(&first, &store.load_cached().unwrap()));
        assert_eq!(first.stamp, created.stamp);

        let mut settings = created.settings.clone();
        settings.system_prompt = "saved".into();
        let saved = store.update(&created.stamp, settings).unwrap();
        let reloaded = store.load_cached().unwrap();
        assert_eq!(reloaded.stamp, saved.stamp);
        assert_eq!(reloaded.settings.system_prompt, "saved");

        std::fs::write(&path, "schema_version = 1\nrevision = 3\n[unknown]\n").unwrap();
        assert!(matches!(
            store.load_cached(),
            Err(SettingsError::UnknownSetting(_))
        ));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(store.load_cached(), Err(SettingsError::Missing)));
    }

    #[test]
    fn gpu_budget_tables_can_be_replaced_and_removed_across_editors() {
        use crate::capacity::host::GpuChoice;
        const ID: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
        let budget = |percent| GpuChoice::budgets([(ID.to_owned(), percent)].into());
        let document = format!(
            r#"schema_version = 1
revision = 1
[execution]
mode = "journal_only"
[capacity]
allow_partial_offload = true
[capacity.gpus] # display cards
"{ID}" = 75 # leave room
"#
        );
        let inline = format!(r#"{{ "{ID}" = 55 }}"#);
        let list = format!(r#"["{ID}"]"#);
        for (value, expected) in [
            (Some(inline.as_str()), budget(55)),
            (Some(list.as_str()), GpuChoice::listed([ID])),
            (None, GpuChoice::All),
        ] {
            let edited = set_leaf(&document, "capacity.gpus", value).unwrap();
            let settings = Settings::from_toml(&edited).unwrap();
            assert_eq!(settings.capacity.gpus, expected);
            assert!(settings.capacity.allow_partial_offload);
            assert!(edited.contains("# display cards") && edited.contains("# leave room"));
        }
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let base = store.initialize(Settings::default()).unwrap();
        let mut edited = base.settings.clone();
        edited.capacity.gpus = budget(75);
        let staged = store.update_live(&base.settings, &edited).unwrap();
        let saved = store
            .set(&staged.stamp, "capacity.gpus", Some(&inline))
            .unwrap();
        assert_eq!(saved.settings.capacity.gpus, budget(55));
        let cleared = store.update_live(&saved.settings, &base.settings).unwrap();
        assert_eq!(cleared.settings.capacity.gpus, GpuChoice::All);
        assert!(!cleared.toml.contains(ID));
        assert!(!cleared.toml.contains("[capacity"));
    }

    #[test]
    fn default_reasoning_preserves_older_documents_and_partial_edits() {
        let base = Settings::default().to_toml().unwrap();
        assert!(!base.contains("[reasoning]"));
        let explicit = format!(
            "{base}\n[reasoning]\nbudget_percent = 75\nloop_guard = true\nloop_window_bytes = 8192\n"
        );
        assert_eq!(
            Settings::from_toml(&explicit).unwrap().to_toml().unwrap(),
            base
        );
        let changed = set_leaf(&base, "reasoning.loop_guard", Some("false")).unwrap();
        let partial = Settings::from_toml(&changed).unwrap();
        assert_eq!(
            partial.reasoning,
            quip_types::ReasoningSettings {
                budget_percent: 75,
                loop_guard: false,
                loop_window_bytes: 8192,
            }
        );
        assert!(!changed.contains("budget_percent"));
        assert!(!changed.contains("loop_window_bytes"));
        let reset = set_leaf(&changed, "reasoning.loop_guard", None).unwrap();
        assert!(!reset.contains("[reasoning]"));
        assert_eq!(
            Settings::from_toml(&reset).unwrap().to_toml().unwrap(),
            base
        );
    }

    #[test]
    fn set_edits_one_leaf_in_place_and_reads_values_as_literals_or_text() {
        let base = "# Keep this comment.\nschema_version = 1\nrevision = 2\nsystem_prompt = \"old\" # trailing\n\n[execution]\nmode = \"journal_only\"\n";
        let prompt = set_leaf(base, "system_prompt", Some("true")).unwrap();
        assert!(
            prompt.contains("system_prompt = \"true\" # trailing"),
            "{prompt}"
        );
        assert!(prompt.starts_with("# Keep this comment.\n"));
        let switch = set_leaf(base, "context.auto_compaction", Some("false")).unwrap();
        assert!(
            !Settings::from_toml(&switch)
                .unwrap()
                .context
                .auto_compaction
        );
        let mode = set_leaf(base, "ui.tui_mode", Some("regular")).unwrap();
        assert_eq!(
            Settings::from_toml(&mode).unwrap().ui.tui_mode,
            quip_types::TuiMode::Regular
        );
        let dotted = set_leaf(base, "thinking.models.\"qwen3.5\"", Some("low")).unwrap();
        assert_eq!(
            Settings::from_toml(&dotted).unwrap().thinking.models["qwen3.5"],
            "low"
        );
        assert!(
            dotted.contains("[thinking.models]\n\"qwen3.5\" = \"low\""),
            "{dotted}"
        );
        let unset = set_leaf(&dotted, "thinking.models.\"qwen3.5\"", None).unwrap();
        assert!(
            Settings::from_toml(&unset)
                .unwrap()
                .thinking
                .models
                .is_empty()
        );
        assert_eq!(
            set_leaf(base, "context.reserve_tokens", None).unwrap(),
            base
        );
    }

    /// `settings set` leaves out a default the serializer leaves out, so a
    /// switch turned back on does not add a key older builds refuse.
    #[test]
    fn set_removes_a_default_the_serializer_leaves_out() {
        let base = "schema_version = 1\nrevision = 2\nsystem_prompt = \"old\"\n\n[execution]\nmode = \"journal_only\"\n\n# Keep this comment.\n[skills]\nbuiltin = false\n";
        let on = set_leaf(base, "skills.builtin", Some("true")).unwrap();
        assert_eq!(
            on,
            "schema_version = 1\nrevision = 2\nsystem_prompt = \"old\"\n\n[execution]\nmode = \"journal_only\"\n\n# Keep this comment.\n[skills]\n"
        );
        assert!(Settings::from_toml(&on).unwrap().skills.builtin);
        assert_eq!(set_leaf(&on, "skills.builtin", Some("true")).unwrap(), on);
        let off = set_leaf(&on, "skills.builtin", Some("false")).unwrap();
        assert!(off.ends_with("[skills]\nbuiltin = false\n"), "{off}");
        // A default table is not created for a default value.
        assert_eq!(
            set_leaf(base, "context.auto_compaction", Some("true")).unwrap(),
            base
        );
        // Defaults the serializer writes are still written.
        let cleared = set_leaf(base, "system_prompt", Some("\"\"")).unwrap();
        assert!(cleared.contains("system_prompt = \"\"\n"), "{cleared}");
        let skills = set_leaf(base, "skills.codex", Some("true")).unwrap();
        assert!(skills.contains("codex = true"), "{skills}");
    }

    /// A table that `settings set` empties and that the settings leave out,
    /// such as `[agents.mail]`, goes with its last key, because a build
    /// without agent mail settings refuses it even when it is empty.
    #[test]
    fn set_removes_a_table_it_empties_that_the_settings_leave_out() {
        let base = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n";
        let on = set_leaf(base, "agents.mail.paused_root", Some("one_turn")).unwrap();
        assert!(
            on.ends_with("[agents.mail]\npaused_root = \"one_turn\"\n"),
            "{on}"
        );
        assert_eq!(
            set_leaf(&on, "agents.mail.paused_root", Some("hold")).unwrap(),
            base
        );
        assert_eq!(
            set_leaf(&on, "agents.mail.paused_root", None).unwrap(),
            base
        );

        // An empty table already in the file goes when a key of it is unset
        // or set to its default, and the comment on its header stays.
        let left = format!("{base}\n# Mail policy\n[agents.mail]\n");
        let unset = set_leaf(&left, "agents.mail.paused_root", None).unwrap();
        assert_eq!(unset, format!("{base}# Mail policy\n"));
        assert_eq!(
            set_leaf(&left, "agents.mail.paused_root", Some("hold")).unwrap(),
            unset
        );
        // A misspelled key is still refused, and the table is still not a
        // path to unset.
        assert!(matches!(
            set_leaf(&left, "agents.mail.paused_rot", None),
            Err(SettingsError::Invalid(message)) if message.contains("no setting")
        ));
        assert!(matches!(
            set_leaf(&left, "agents.mail", None),
            Err(SettingsError::Invalid(message)) if message.contains("names a table")
        ));

        // A table with other keys, or one a whole-document save keeps, stays.
        let limits = format!(
            "{base}\n# agent limits\n[agents]\nmax_depth = 3\n\n[agents.mail]\npaused_root = \"one_turn\"\n"
        );
        let held = set_leaf(&limits, "agents.mail.paused_root", Some("hold")).unwrap();
        assert_eq!(
            held,
            format!("{base}\n# agent limits\n[agents]\nmax_depth = 3\n")
        );
        let emptied = set_leaf(&held, "agents.max_depth", None).unwrap();
        assert!(emptied.ends_with("# agent limits\n[agents]\n"), "{emptied}");
    }

    /// A whole-document save removes an empty table that the settings leave
    /// out, which neither side of its merge has, and keeps its comments.
    #[test]
    fn update_removes_an_empty_table_the_settings_leave_out() {
        use quip_types::PausedRootMail;
        let has_mail = |document: &str| {
            parse_document(document)
                .unwrap()
                .get("agents")
                .and_then(|agents| agents.get("mail"))
                .is_some()
        };
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "{}\n# agent limits\n[agents]\nmax_depth = 3\n\n# Mail policy\n[agents.mail]\n",
            created.toml
        );
        // An editor save keeps the document it is given.
        let edited = store.update_document(&created.stamp, &document).unwrap();
        assert!(has_mail(&edited.toml));

        let mut settings = edited.settings.clone();
        settings.system_prompt = "local prompt".into();
        let saved = store.update(&edited.stamp, settings).unwrap();
        assert!(!has_mail(&saved.toml), "{}", saved.toml);
        assert!(
            saved
                .toml
                .contains("# agent limits\n[agents]\nmax_depth = 3\n"),
            "{}",
            saved.toml
        );
        assert!(saved.toml.ends_with("# Mail policy\n"), "{}", saved.toml);
        assert_eq!(saved.settings.agents, edited.settings.agents);
        assert_eq!(saved.settings.system_prompt, "local prompt");

        // One turn and back, by whole-document saves and by `set`.
        let mut settings = saved.settings.clone();
        settings.agents.mail.paused_root = PausedRootMail::OneTurn;
        let on = store.update(&saved.stamp, settings).unwrap();
        assert!(has_mail(&on.toml), "{}", on.toml);
        let off = store.update(&on.stamp, saved.settings.clone()).unwrap();
        assert!(!has_mail(&off.toml), "{}", off.toml);
        let on = store
            .set(&off.stamp, "agents.mail.paused_root", Some("one_turn"))
            .unwrap();
        assert_eq!(on.settings.agents.mail.paused_root, PausedRootMail::OneTurn);
        let off = store
            .set(&on.stamp, "agents.mail.paused_root", Some("hold"))
            .unwrap();
        assert!(!has_mail(&off.toml), "{}", off.toml);
        assert_eq!(off.settings.agents, saved.settings.agents);
    }

    #[test]
    fn set_refuses_managed_keys_bad_paths_and_values_without_quoting_them() {
        let base = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n";
        for (path, value) in [
            ("revision", Some("9")),
            ("schema_version", Some("2")),
            ("context..reserve_tokens", Some("1")),
            ("execution.mode.inner", Some("x")),
            ("execution", Some("x")),
            ("ui.theme", Some("dark")),
            ("context.reserve_tokens", Some("private-sentinel")),
            ("context.reserve_tokens", Some("0")),
        ] {
            let error = set_leaf(base, path, value).unwrap_err().to_string();
            assert!(!error.contains("private-sentinel"), "{error}");
        }
        assert!(matches!(
            set_leaf(base, "ui.theme", Some("dark")),
            Err(SettingsError::UnknownSetting(key)) if key == "theme"
        ));
        assert!(matches!(
            set_leaf(base, "execution", None),
            Err(SettingsError::Invalid(_))
        ));

        // Unsetting a table would drop every key and comment in it.
        let tables = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n\n# my servers\n[mcp.servers.tools]\ntransport = \"streamable_http\"\nurl = \"http://127.0.0.1:1/mcp\"\n\n# agent limits\n[agents]\nmax_depth = 5\n";
        for path in [
            "mcp",
            "mcp.servers",
            "mcp.servers.tools",
            "agents",
            "execution",
        ] {
            assert!(
                matches!(
                    set_leaf(tables, path, None),
                    Err(SettingsError::Invalid(message)) if message.contains("names a table")
                ),
                "{path}"
            );
        }
        let depth = set_leaf(tables, "agents.max_depth", None).unwrap();
        assert!(depth.contains("# agent limits\n[agents]"), "{depth}");
        assert!(depth.contains("# my servers"), "{depth}");
        // An absent key this build knows is a no-op; an unknown one is refused.
        assert_eq!(set_leaf(tables, "ui.tui_mode", None).unwrap(), tables);
        assert_eq!(
            set_leaf(tables, "thinking.models.\"qwen3.5\"", None).unwrap(),
            tables
        );
        for path in ["foo.bar", "ui.tui_mdoe", "nope", "agents.max_dpeth"] {
            assert!(
                matches!(
                    set_leaf(tables, path, None),
                    Err(SettingsError::Invalid(message)) if message.contains("no setting")
                ),
                "{path}"
            );
        }
    }

    /// Clearing the last per-model level leaves no empty table that a build
    /// from before `[thinking]` would refuse, and a commented table stays.
    #[test]
    fn unset_removes_the_tables_it_leaves_empty_unless_they_carry_a_comment() {
        let base = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n";
        let dotted = set_leaf(base, "thinking.models.\"qwen3.5\"", Some("low")).unwrap();
        let cleared = set_leaf(&dotted, "thinking.models.\"qwen3.5\"", None).unwrap();
        assert_eq!(cleared.trim_end(), base.trim_end(), "{cleared}");

        // A sibling key keeps its table; only the emptied map goes.
        let both = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n\n[thinking]\ndefault = \"high\"\n\n[thinking.models]\n\"qwen3.5\" = \"low\"\n";
        let kept = set_leaf(both, "thinking.models.\"qwen3.5\"", None).unwrap();
        assert!(kept.contains("[thinking]\ndefault = \"high\""), "{kept}");
        assert!(!kept.contains("models"), "{kept}");

        // A default the serializer leaves out empties its table too.
        let ui = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n\n[ui]\neditor_padding_x = 2\n";
        let padded = set_leaf(ui, "ui.editor_padding_x", Some("0")).unwrap();
        assert_eq!(padded.trim_end(), base.trim_end(), "{padded}");

        // The user's comment keeps an emptied table and its comment.
        let commented = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n\n# Agent levels\n[thinking.models]\n\"qwen3.5\" = \"low\"\n";
        let kept = set_leaf(commented, "thinking.models.\"qwen3.5\"", None).unwrap();
        assert!(
            kept.ends_with("# Agent levels\n[thinking.models]\n"),
            "{kept}"
        );
    }

    /// A misspelled key is refused even when its path runs through an empty
    /// table, which removing a known key there would also remove.
    #[test]
    fn unset_refuses_a_misspelled_key_under_an_empty_table() {
        let base = "schema_version = 1\nrevision = 2\n\n[execution]\nmode = \"journal_only\"\n";
        let empty = format!("{base}\n[ui]\n");
        assert!(matches!(
            set_leaf(&empty, "ui.tui_mdoe", None),
            Err(SettingsError::Invalid(message)) if message.contains("no setting")
        ));
        assert_eq!(
            set_leaf(&empty, "ui.tui_mode", None).unwrap().trim_end(),
            base.trim_end()
        );

        // The store keeps the file and its revision, and a snapshot gives
        // an error rather than an answer.
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        let saved = store
            .update_document(&created.stamp, &format!("{}\n[ui]\n", created.toml))
            .unwrap();
        assert!(saved.toml.ends_with("[ui]\n"), "{}", saved.toml);
        assert!(matches!(
            store.set(&saved.stamp, "ui.tui_mdoe", None),
            Err(SettingsError::Invalid(message)) if message.contains("no setting")
        ));
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
        assert!(saved.holds("ui.tui_mdoe", None).is_err());
        assert!(saved.holds("ui.tui_mode", None).unwrap());
    }

    #[test]
    fn a_snapshot_says_whether_a_setting_holds_a_value() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        // A default holds whether the file names it or not.
        assert!(created.holds("ui.editor_padding_x", Some("0")).unwrap());
        assert!(created.holds("ui.editor_padding_x", None).unwrap());
        assert!(!created.holds("ui.editor_padding_x", Some("2")).unwrap());
        assert!(
            created
                .holds("context.auto_compaction", Some("true"))
                .unwrap()
        );
        assert!(created.holds("thinking.models.\"qwen3.5\"", None).unwrap());
        let saved = store
            .set(&created.stamp, "thinking.models.\"qwen3.5\"", Some("low"))
            .unwrap();
        assert!(
            saved
                .holds("thinking.models.\"qwen3.5\"", Some("low"))
                .unwrap()
        );
        assert!(!saved.holds("thinking.models.\"qwen3.5\"", None).unwrap());
        assert!(
            !saved
                .holds("thinking.models.\"qwen3.5\"", Some("high"))
                .unwrap()
        );
        let quiet = store
            .set(&saved.stamp, "ui.quiet_startup", Some("header"))
            .unwrap();
        assert!(quiet.holds("ui.quiet_startup", Some("header")).unwrap());
        assert!(!quiet.holds("ui.quiet_startup", Some("true")).unwrap());
        // A path no setting has is an error, never an answer.
        assert!(quiet.holds("ui.tui_mdoe", None).is_err());
    }

    #[test]
    fn store_set_keeps_the_revision_when_nothing_changes() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let created = store.initialize(Settings::default()).unwrap();
        let same = store
            .set(&created.stamp, "goals.resume_after_restart", None)
            .unwrap();
        assert_eq!(same.stamp, created.stamp);
        let changed = store
            .set(&created.stamp, "goals.resume_after_restart", Some("false"))
            .unwrap();
        assert_eq!(changed.stamp.revision, created.stamp.revision + 1);
        assert!(!changed.settings.goals.resume_after_restart);
        assert!(matches!(
            store.set(&created.stamp, "goals.resume_after_restart", Some("true")),
            Err(SettingsError::Conflict)
        ));
    }
}

#[test]
fn limits_and_partial_offload_cannot_be_saved_together_in_either_order() {
    let cap = r#"{ "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591" = 90 }"#;
    let offload = ("capacity.allow_partial_offload", "true");
    let gpus = ("capacity.gpus", cap);
    for (first, second) in [(offload, gpus), (gpus, offload)] {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let original = store.initialize(Settings::default()).unwrap();
        let saved = store.set(&original.stamp, first.0, Some(first.1)).unwrap();
        let error = store
            .set(&saved.stamp, second.0, Some(second.1))
            .unwrap_err();
        assert!(error.to_string().contains("partial offload"), "{error}");
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
    }
}
