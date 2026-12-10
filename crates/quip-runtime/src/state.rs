use crate::{
    Result, RuntimeError, RuntimePaths,
    binding::{
        self, BINDING_FILE, Binding, BoundPaths, InstallationName, NEWER_BINDING, shell_word,
    },
    service::{self, ServicePlatform},
};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const LOCK_OWNER: &[u8] = b"strapon state lock v1\n";
/// Chats listed by id in a worktree refusal; the rest are counted.
const LISTED_CHATS: usize = 5;

/// Holds the exclusive OS lock until all database workers have stopped.
pub struct StateGuard {
    pub paths: RuntimePaths,
    _lock: StateLock,
}

struct StateLock {
    file: File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // A forked child can retain the open file description until exec.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// The canonical directories, the held lock and the ownership marker read
/// from it, before the binding is examined.
struct LockedState {
    paths: RuntimePaths,
    lock: StateLock,
    marker: Vec<u8>,
}

/// Private-check and canonicalize both directories, creating them if needed,
/// then take the state lock and validate its ownership marker. `busy` words
/// the error when the lock cannot be taken.
fn lock_state(
    paths: &RuntimePaths,
    busy: impl FnOnce(&RuntimePaths, io::Error) -> RuntimeError,
) -> Result<LockedState> {
    private_directory(&paths.state)?;
    private_directory(&paths.config)?;
    let paths = RuntimePaths::new(
        fs::canonicalize(&paths.state)?,
        fs::canonicalize(&paths.config)?,
    )?;
    lock_canonical(paths, busy)
}

/// Take the state lock of a canonical, private state directory and validate
/// its ownership marker. `busy` sees the canonical paths.
fn lock_canonical(
    paths: RuntimePaths,
    busy: impl FnOnce(&RuntimePaths, io::Error) -> RuntimeError,
) -> Result<LockedState> {
    let lock_path = paths.state.join("daemon.lock");
    check_regular_if_present(&lock_path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
        return Err(busy(&paths, error));
    }
    let mut lock = StateLock { file };
    let mut marker = Vec::new();
    (&mut lock.file)
        .take(LOCK_OWNER.len() as u64 + 1)
        .read_to_end(&mut marker)?;
    // An interrupted marker write is recoverable only before creating any
    // binding temporary files, or once a valid binding already exists.
    if !LOCK_OWNER.starts_with(&marker) {
        return Err(RuntimeError::State(
            "state lock contains an unknown ownership marker".into(),
        ));
    }
    Ok(LockedState {
        paths,
        lock,
        marker,
    })
}

impl StateGuard {
    pub fn acquire(paths: &RuntimePaths) -> Result<Self> {
        let LockedState {
            paths,
            mut lock,
            marker,
        } = lock_state(paths, |_, error| {
            RuntimeError::State(format!(
                "another daemon owns this state directory, or it cannot be locked: {error}"
            ))
        })?;
        let binding_path = paths.state.join(BINDING_FILE);
        check_regular_if_present(&binding_path)?;
        let binding_exists = binding_path.try_exists()?;
        if binding_exists {
            let existing: Binding = serde_json::from_slice(&fs::read(&binding_path)?)?;
            if existing.installation().is_none() {
                return Err(RuntimeError::State(NEWER_BINDING.into()));
            }
            if let Some(mismatch) = existing.mismatch(&paths.state, &paths.config) {
                return Err(RuntimeError::BindingMismatch(Box::new(mismatch)));
            }
        } else {
            recover_binding_initialization(&paths.state, marker == LOCK_OWNER)?;
        }
        if !binding_exists || marker != LOCK_OWNER {
            persist_lock_owner(&mut lock.file, &paths.state, &marker, &mut File::sync_all)?;
        }
        if !binding_exists {
            let binding = Binding::new(
                InstallationName::Quip,
                paths.state.clone(),
                paths.config.clone(),
            );
            write_binding(&paths.state, &binding, |_| Ok(()))?;
        }
        Ok(Self { paths, _lock: lock })
    }

    /// Bind this state directory to `paths.config` at `paths.state` after it
    /// was moved or copied, or after choosing another config home. Runs only
    /// while no daemon holds the state lock. Refuses, naming the way out,
    /// whenever the change would strand the previous config's settings, the
    /// previous binding's user service, a service directory installed for
    /// another binding, or chats working under the previous state directory.
    /// `confirm` sees the change after every check passes and before
    /// anything is written or created; declining leaves the binding
    /// unchanged and creates no config directory.
    pub fn rebind(
        paths: &RuntimePaths,
        options: &RebindOptions,
        confirm: impl FnOnce(&RebindChange) -> io::Result<bool>,
    ) -> Result<RebindReport> {
        rebind_with(paths, options, confirm, |_| Ok(()))
    }
}

/// Choices for [`StateGuard::rebind`].
#[derive(Clone, Debug)]
pub struct RebindOptions {
    /// The user's home, where the previous binding's service registration
    /// would be installed.
    pub home: PathBuf,
    /// Bind a config directory without `settings.toml` although the
    /// previous config directory has one.
    pub allow_empty_config: bool,
    /// Make a copied state directory a separate installation.
    pub independent_copy: bool,
}

/// The outcome of a rebind. Only `rebound` is present when the binding
/// already named these directories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RebindReport {
    pub rebound: bool,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub change: Option<RebindChange>,
}

/// The binding before and after a rebind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RebindChange {
    pub previous: BoundPaths,
    pub state: PathBuf,
    pub config: PathBuf,
    /// The state directory moved or was copied; otherwise only the config
    /// directory changed.
    pub state_changed: bool,
    /// Chats whose directories were moved to the new state directory.
    pub rewritten_sessions: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
}

fn rebind_with(
    paths: &RuntimePaths,
    options: &RebindOptions,
    confirm: impl FnOnce(&RebindChange) -> io::Result<bool>,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<RebindReport> {
    // Never create a state directory, or a lock in one, that has no binding.
    if !paths.state.join(BINDING_FILE).try_exists()? {
        return Err(no_binding());
    }
    // A refused or declined rebind creates nothing, so a mistyped config
    // directory is created only once the change is confirmed.
    check_private_directory(&paths.state)?;
    let planned = RuntimePaths::new(
        fs::canonicalize(&paths.state)?,
        planned_directory(&paths.config)?,
    )?;
    let LockedState {
        paths,
        mut lock,
        marker,
    } = lock_canonical(planned, |paths, error| {
        busy_refusal(paths, error, &options.home)
    })?;
    let binding_path = paths.state.join(BINDING_FILE);
    check_regular_if_present(&binding_path)?;
    let bytes = match fs::read(&binding_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(no_binding()),
        Err(error) => return Err(error.into()),
    };
    let binding: Binding = serde_json::from_slice(&bytes)?;
    let Some(name) = binding.installation() else {
        return Err(RuntimeError::State(NEWER_BINDING.into()));
    };
    if binding.mismatch(&paths.state, &paths.config).is_none() {
        return Ok(RebindReport {
            rebound: false,
            change: None,
        });
    }
    let previous = BoundPaths {
        state: binding.state.clone(),
        config: binding.config.clone(),
    };
    let state_changed = previous.state != paths.state;
    let copy = state_changed && bound_to_itself(&previous.state, &paths.state);
    let mut refusals = Vec::new();
    if copy && !options.independent_copy {
        refusals.push(Refusal::Blocking(format!(
            "the previous state directory {old} still exists and is bound to itself, so {new} \
             is a copy of it. Pass --independent-copy to make the copy a separate \
             installation; it then shares the repositories' agent worktree registrations \
             and branch names with {old}.",
            old = previous.state.display(),
            new = paths.state.display(),
        )));
    }
    refusals.extend(lost_settings(&previous, &paths, options)?);
    if state_changed {
        refusals.extend(stranded_chats(&previous.state, &paths, copy)?);
    }
    // A copy leaves the previous binding valid, so its service is not stranded.
    if !copy {
        refusals.extend(installed_service(name, &previous, &options.home)?);
    }
    refusals.extend(service_directory(&paths, copy)?);
    refuse(refusals)?;
    let mut warnings = Vec::new();
    if copy {
        warnings.push(format!(
            "{} and {} are separate installations that share the repositories' agent worktree \
             registrations and branch names.",
            paths.state.display(),
            previous.state.display()
        ));
        if paths.config == previous.config {
            warnings.push(format!(
                "{} and {} share the config directory {}, so only one of them can install the \
                 user service there.",
                paths.state.display(),
                previous.state.display(),
                paths.config.display()
            ));
        }
    }
    let change = RebindChange {
        previous: previous.clone(),
        state: paths.state.clone(),
        config: paths.config.clone(),
        state_changed,
        rewritten_sessions: 0,
        warnings,
        next_steps: Vec::new(),
    };
    if !confirm(&change)? {
        return Err(RuntimeError::State(
            "rebind cancelled; the binding is unchanged".into(),
        ));
    }
    create_planned_directory(&paths.config)?;
    if marker != LOCK_OWNER {
        persist_lock_owner(&mut lock.file, &paths.state, &marker, &mut File::sync_all)?;
    }
    // Acquire removes temporaries only while no binding exists, so an
    // interrupted earlier rebind leaves its temporary for this one.
    remove_binding_temporaries(&paths.state)?;
    let rebound = Binding {
        application: binding.application,
        version: 1,
        state: paths.state.clone(),
        config: paths.config.clone(),
        rebound_from: Some(previous),
        rebound_at: Some(crate::now_ms()),
    };
    write_binding(&paths.state, &rebound, before_rename)?;
    Ok(RebindReport {
        rebound: true,
        change: Some(change),
    })
}

fn no_binding() -> RuntimeError {
    RuntimeError::State("this state directory has no binding yet; start the daemon normally".into())
}

/// Why a rebind cannot happen yet.
enum Refusal {
    /// The way out leaves every user service alone.
    Blocking(String),
    /// The way out removes or sets aside a user service.
    ServiceStep(String),
}

/// Report every refusal in one message. Service steps wait until nothing
/// else stands in the way, so no service is removed for a rebind that would
/// still be refused.
fn refuse(refusals: Vec<Refusal>) -> Result<()> {
    let (blocking, steps): (Vec<_>, Vec<_>) = refusals
        .into_iter()
        .partition(|refusal| matches!(refusal, Refusal::Blocking(_)));
    let shown: Vec<String> = if blocking.is_empty() { steps } else { blocking }
        .into_iter()
        .map(|refusal| match refusal {
            Refusal::Blocking(text) | Refusal::ServiceStep(text) => text,
        })
        .collect();
    match shown.as_slice() {
        [] => Ok(()),
        [only] => Err(RuntimeError::State(only.clone())),
        all => Err(RuntimeError::State(format!(
            "rebind refused:\n- {}",
            all.join("\n- ")
        ))),
    }
}

/// The state lock is held. A daemon starts only on the directories its
/// binding names, and the binding cannot change while the lock is held, so
/// the binding says which daemon to stop and how.
fn busy_refusal(paths: &RuntimePaths, error: io::Error, home: &Path) -> RuntimeError {
    if error.kind() != io::ErrorKind::WouldBlock {
        return RuntimeError::State(format!("the state directory cannot be locked: {error}"));
    }
    let Some((name, bound)) = binding::read(&paths.state)
        .ok()
        .flatten()
        .and_then(|binding| {
            let name = binding.installation()?;
            Some((
                name,
                BoundPaths {
                    state: binding.state,
                    config: binding.config,
                },
            ))
        })
    else {
        return RuntimeError::State(
            "another Quip process owns this state directory; stop it, then rerun this command."
                .into(),
        );
    };
    let registration = Registration::of(name, &bound.state, home);
    let text = if !registration.installed().unwrap_or(false) {
        format!(
            "another Quip process owns this state directory, such as a daemon started with \
             `quip daemon run` for ({}, {}). Stop it (Ctrl-C in its terminal), then rerun this \
             command.",
            bound.state.display(),
            bound.config.display(),
        )
    } else if still_bound(&bound) {
        format!(
            "the user service of ({state}, {config}) owns this state directory. Stop it with \
             this command, then rerun this one:\n  quip --state-dir {state_word} --config-dir \
             {config_word} stop",
            state = bound.state.display(),
            config = bound.config.display(),
            state_word = shell_word(&bound.state),
            config_word = shell_word(&bound.config),
        )
    } else {
        // `quip stop` cannot reach a service whose state directory moved.
        format!(
            "the user service installed for the previous binding ({}, {}) still owns this state \
             directory, and Quip's service commands cannot reach it. Stop it with this command, \
             then rerun this one:\n  {}",
            bound.state.display(),
            bound.config.display(),
            registration.stop_command(),
        )
    };
    RuntimeError::State(text)
}

/// The user service registration that a binding's state directory selects.
struct Registration {
    platform: ServicePlatform,
    uid: u32,
    id: String,
    file: PathBuf,
}

impl Registration {
    fn of(name: InstallationName, state: &Path, home: &Path) -> Self {
        let uid = rustix::process::geteuid().as_raw();
        let platform = ServicePlatform::current();
        let id = service::service_id(name, uid, state);
        let file =
            service::unit_directory(platform, home).join(service::registration_name(platform, &id));
        Self {
            platform,
            uid,
            id,
            file,
        }
    }

    fn installed(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.file) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn stop_command(&self) -> String {
        match self.platform {
            ServicePlatform::Launchd => format!("launchctl bootout gui/{}/{}", self.uid, self.id),
            ServicePlatform::Systemd => format!("systemctl --user stop {}.service", self.id),
        }
    }

    fn removal_commands(&self) -> String {
        let file = shell_word(&self.file);
        match self.platform {
            ServicePlatform::Launchd => {
                format!(
                    "  launchctl bootout gui/{}/{}\n  rm {file}",
                    self.uid, self.id
                )
            }
            ServicePlatform::Systemd => format!(
                "  systemctl --user disable --now {}.service\n  rm {file}\n  systemctl --user \
                 daemon-reload",
                self.id
            ),
        }
    }
}

/// Whether `old` is another directory whose own binding still names it.
/// Only a regular binding file is read; anything else is not a copy.
fn bound_to_itself(old: &Path, new: &Path) -> bool {
    if fs::canonicalize(old).is_ok_and(|old| old == new) {
        return false;
    }
    binding::read(old)
        .ok()
        .flatten()
        .is_some_and(|binding| binding.state == old)
}

/// Whether a binding is still in use: its state directory exists and its
/// own binding names it and the config directory, which exists.
fn still_bound(bound: &BoundPaths) -> bool {
    bound.config.is_dir()
        && binding::read(&bound.state)
            .ok()
            .flatten()
            .is_some_and(|binding| binding.state == bound.state && binding.config == bound.config)
}

fn lost_settings(
    previous: &BoundPaths,
    paths: &RuntimePaths,
    options: &RebindOptions,
) -> Result<Option<Refusal>> {
    if previous.config == paths.config
        || options.allow_empty_config
        || paths.config.join("settings.toml").try_exists()?
        || !previous.config.join("settings.toml").try_exists()?
    {
        return Ok(None);
    }
    Ok(Some(Refusal::Blocking(format!(
        "{new} has no settings.toml, but the previous config {old} does. Move or copy the config \
         directory first, or pass --allow-empty-config.",
        new = paths.config.display(),
        old = previous.config.display(),
    ))))
}

/// A registration left for the previous binding would start a daemon on
/// paths that no longer match. Quip's own service commands cannot reach it
/// once the binding changes, so the refusal prints the platform commands.
fn installed_service(
    name: InstallationName,
    previous: &BoundPaths,
    home: &Path,
) -> Result<Option<Refusal>> {
    let registration = Registration::of(name, &previous.state, home);
    if !registration.installed()? {
        return Ok(None);
    }
    Ok(Some(Refusal::ServiceStep(format!(
        "the user service for the previous binding ({}, {}) is still installed at {}. Remove it \
         with these commands, then rerun this command:\n{}",
        previous.state.display(),
        previous.config.display(),
        registration.file.display(),
        registration.removal_commands(),
    ))))
}

/// A service directory in the new config that another binding installed.
/// Setting it aside is safe only when that binding is no longer in use; a
/// directory that a valid installation still runs from stays, and this one
/// needs its own config directory.
fn service_directory(paths: &RuntimePaths, copy: bool) -> Result<Option<Refusal>> {
    let directory = paths.config.join("service");
    let recorded = match service::manifest_binding(&paths.config) {
        Ok(recorded) => recorded,
        Err(_) => {
            return Ok(Some(Refusal::ServiceStep(format!(
                "{} has a service manifest this build cannot read. Rename it aside, then run \
                 `quip daemon install` after rebinding.",
                directory.display()
            ))));
        }
    };
    let Some((state, config)) = recorded else {
        return Ok(None);
    };
    if state == paths.state && config == paths.config {
        return Ok(None);
    }
    let owner = BoundPaths { state, config };
    if owner.state != paths.state && still_bound(&owner) {
        let settings = paths.config.join("settings.toml");
        let copy_settings = if settings.try_exists()? {
            format!("\n  cp {} NEW_CONFIG/", shell_word(&settings))
        } else {
            String::new()
        };
        return Ok(Some(Refusal::Blocking(format!(
            "{} holds the user service of ({}, {}), which still runs from it, so {} needs a \
             config directory of its own. Create one and rebind to it:\n  mkdir -m 700 \
             NEW_CONFIG{copy_settings}\n  quip --state-dir {} --config-dir NEW_CONFIG daemon \
             rebind --offline{}",
            directory.display(),
            owner.state.display(),
            owner.config.display(),
            paths.state.display(),
            shell_word(&paths.state),
            if copy { " --independent-copy" } else { "" },
        ))));
    }
    Ok(Some(Refusal::ServiceStep(format!(
        "{} belongs to the binding ({}, {}). Rename it aside, then run `quip daemon install` \
         after rebinding.",
        directory.display(),
        owner.state.display(),
        owner.config.display(),
    ))))
}

/// Chats that work under the previous state directory, such as agents in
/// its worktrees, would be left pointing at it.
fn stranded_chats(old: &Path, paths: &RuntimePaths, copy: bool) -> Result<Option<Refusal>> {
    let uses = quip_store::sessions_under(&paths.database(), old).map_err(|error| {
        RuntimeError::State(format!(
            "the journal cannot be read to check for chats under {}: {error}",
            old.display()
        ))
    })?;
    if uses.is_empty() {
        return Ok(None);
    }
    if copy {
        // Nothing moved: the original still runs these worktrees.
        return Ok(Some(Refusal::Blocking(format!(
            "{} in directories under {old}: {}. As a separate installation the copy would keep \
             working in the agent worktrees of {old}, which rebind cannot move yet; keep using \
             {old} instead of the copy.",
            match uses.len() {
                1 => "1 chat in the copy works".to_owned(),
                count => format!("{count} chats in the copy work"),
            },
            listed(uses.iter().map(|chat| chat.session_id)),
            old = old.display(),
        ))));
    }
    let active: Vec<_> = uses.iter().filter(|chat| chat.active).collect();
    if !active.is_empty() {
        return Ok(Some(Refusal::Blocking(format!(
            "{} still running in directories under the previous state directory {}: {}. Finish \
             or cancel these agents from the old location first.",
            chats(active.len()),
            old.display(),
            listed(active.iter().map(|chat| chat.session_id)),
        ))));
    }
    Ok(Some(Refusal::Blocking(format!(
        "{} working directories under the previous state directory {}: {}. Rebinding would \
         leave them pointing there; move the state directory back to keep using them.",
        match uses.len() {
            1 => "1 finished or deleted chat has".to_owned(),
            count => format!("{count} finished or deleted chats have"),
        },
        old.display(),
        listed(uses.iter().map(|chat| chat.session_id)),
    ))))
}

fn chats(count: usize) -> String {
    match count {
        1 => "1 chat is".into(),
        count => format!("{count} chats are"),
    }
}

fn listed(ids: impl ExactSizeIterator<Item = quip_types::SessionId>) -> String {
    let count = ids.len();
    let mut text = ids
        .take(LISTED_CHATS)
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if count > LISTED_CHATS {
        text.push_str(&format!(" and {} more", count - LISTED_CHATS));
    }
    text
}

/// Write `binding.json` through a private temporary, fsynced and renamed into
/// place, then fsync the directory. A failure before the rename leaves any
/// previous binding as it was.
fn write_binding(
    state: &Path,
    binding: &Binding,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    let temporary = state.join(format!("binding.{}.tmp", quip_types::CommandId::new()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(binding)?)?;
        file.sync_all()?;
        before_rename(&temporary)?;
        fs::rename(&temporary, state.join(BINDING_FILE))?;
        File::open(state)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Remove `binding.<CommandId>.tmp` files left by an interrupted write.
/// Anything else with a similar name is left alone.
fn remove_binding_temporaries(state: &Path) -> Result<()> {
    let mut removed = false;
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let path = entry.path();
        if binding_temporary(&entry.file_name()) && check_regular_if_present(&path).is_ok() {
            fs::remove_file(path)?;
            removed = true;
        }
    }
    if removed {
        File::open(state)?.sync_all()?;
    }
    Ok(())
}

fn binding_temporary(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix("binding."))
        .and_then(|name| name.strip_suffix(".tmp"))
        .is_some_and(|id| {
            id.parse::<quip_types::CommandId>()
                .is_ok_and(|parsed| parsed.to_string() == id)
        })
}

fn persist_lock_owner(
    lock: &mut File,
    state: &Path,
    marker: &[u8],
    sync_file: &mut impl FnMut(&File) -> io::Result<()>,
) -> io::Result<()> {
    if marker != LOCK_OWNER {
        lock.seek(SeekFrom::Start(0))?;
        lock.write_all(LOCK_OWNER)?;
        lock.set_len(LOCK_OWNER.len() as u64)?;
    }
    // Complete bytes may have survived a process crash in the page cache before
    // either fsync. Retry both barriers before opening any binding temporary.
    sync_file(lock)?;
    sync_file(&File::open(state)?)?;
    Ok(())
}

fn recover_binding_initialization(state: &Path, owned: bool) -> Result<()> {
    let mut temporary_files = Vec::new();
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "daemon.lock" {
            continue;
        }
        if !owned || !binding_temporary(&name) {
            return Err(RuntimeError::State(
                "state directory contains unowned files; choose an empty Quip state directory"
                    .into(),
            ));
        }
        let path = entry.path();
        check_regular_if_present(&path)?;
        temporary_files.push(path);
    }
    // Validate the entire directory before deleting anything. A similarly named
    // unrelated file must leave every existing file available for inspection.
    if !temporary_files.is_empty() {
        for path in temporary_files {
            fs::remove_file(path)?;
        }
        File::open(state)?.sync_all()?;
    }
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    create_private_directories(path, &mut |parent| File::open(parent)?.sync_all())?;
    check_private_directory(path)
}

/// The canonical path a daemon would record for `path`, checked as a private
/// directory if it exists. Nothing is created.
fn planned_directory(path: &Path) -> Result<PathBuf> {
    match fs::metadata(path) {
        Ok(_) => {
            check_private_directory(path)?;
            Ok(fs::canonicalize(path)?)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let planned = binding::canonical_future(path);
            if planned
                .components()
                .any(|component| component == std::path::Component::ParentDir)
            {
                return Err(RuntimeError::State(format!(
                    "{} does not exist; name it without `..`",
                    path.display()
                )));
            }
            Ok(planned)
        }
        Err(error) => Err(error.into()),
    }
}

/// Create a directory chosen by [`planned_directory`], refusing if its
/// canonical path changed in the meantime.
fn create_planned_directory(planned: &Path) -> Result<()> {
    private_directory(planned)?;
    if fs::canonicalize(planned)? != planned {
        return Err(RuntimeError::State(format!(
            "{} changed while rebinding; the binding is unchanged",
            planned.display()
        )));
    }
    Ok(())
}

fn check_private_directory(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(RuntimeError::State(format!(
            "{} must be a directory owned by the current user with mode 0700",
            path.display()
        )));
    }
    Ok(())
}

fn create_private_directories(
    path: &Path,
    sync_directory: &mut impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match fs::metadata(existing) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "runtime directory path is occupied by another resource",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing);
                existing = directory_parent(existing).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }

    // The deepest existing ancestor may be a directory created just before an
    // interrupted startup. Persist its entry before creating anything below it.
    if let Some(parent) = directory_parent(existing) {
        sync_directory(parent)?;
    }
    for directory in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::metadata(directory)?.is_dir() => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = directory_parent(directory) {
            sync_directory(parent)?;
        }
    }
    Ok(())
}

fn directory_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

pub(crate) fn check_regular_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !metadata.is_file()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.permissions().mode() & 0o077 != 0 =>
        {
            Err(RuntimeError::State(format!(
                "{} is not a private regular file owned by this user",
                path.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
