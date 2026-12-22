use crate::{
    Result, RuntimeError, RuntimePaths,
    binding::{
        self, BINDING_FILE, Binding, BoundPaths, InstallationName, NEWER_BINDING, shell_word,
    },
    service::{self, CommandRunner, ServicePlatform, SystemCommandRunner},
};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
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
    /// [`RebindOptions`] lets it remove that service and move those chats
    /// instead. `confirm` sees the change after every check passes and before
    /// anything is written, created or removed; declining leaves the binding
    /// unchanged and creates no config directory. It blocks on files, the
    /// journal and service commands, so async callers run it on a blocking
    /// thread.
    pub fn rebind(
        paths: &RuntimePaths,
        options: &RebindOptions,
        confirm: impl FnOnce(&RebindChange) -> io::Result<bool>,
    ) -> Result<RebindReport> {
        rebind_with(paths, options, &SystemCommandRunner, confirm, |_| Ok(()))
    }

    /// Take the state lock for work on the state directory while no daemon
    /// runs, such as an offline snapshot purge. Unlike [`Self::acquire`] it
    /// creates no directory and no binding: a state directory without a
    /// binding is refused, as is one bound to other directories or by a newer
    /// Quip. `busy` is the refusal while another process, such as the daemon,
    /// holds the lock.
    pub(crate) fn offline(paths: &RuntimePaths, busy: &str) -> Result<Self> {
        if !paths.state.join(BINDING_FILE).try_exists()? {
            return Err(no_binding());
        }
        check_private_directory(&paths.state)?;
        let planned = RuntimePaths::new(
            fs::canonicalize(&paths.state)?,
            planned_directory(&paths.config)?,
        )?;
        let LockedState { paths, lock, .. } = lock_canonical(planned, |_, error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                RuntimeError::State(busy.to_owned())
            } else {
                RuntimeError::State(format!("the state directory cannot be locked: {error}"))
            }
        })?;
        let binding_path = paths.state.join(BINDING_FILE);
        check_regular_if_present(&binding_path)?;
        let binding: Binding = match fs::read(&binding_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(no_binding()),
            Err(error) => return Err(error.into()),
        };
        if binding.installation().is_none() {
            return Err(RuntimeError::State(NEWER_BINDING.into()));
        }
        if let Some(mismatch) = binding.mismatch(&paths.state, &paths.config) {
            return Err(RuntimeError::BindingMismatch(Box::new(mismatch)));
        }
        Ok(Self { paths, _lock: lock })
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
    /// Unload and remove the previous binding's user service, and set aside
    /// the new config's service directory when that binding installed it,
    /// once each is verified as Quip's own for that binding.
    pub remove_stale_service: bool,
    /// Move the finished and deleted chats that work under a moved state
    /// directory, such as agents in its worktrees, to the same place in it.
    pub rewrite_worktrees: bool,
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
    /// Chats whose directories move, once confirmed, or moved to the new
    /// state directory.
    pub rewritten_sessions: u64,
    /// The previous binding's user service registration, unloaded and
    /// removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed_service: Option<PathBuf>,
    /// Where the new config's service directory, installed for the previous
    /// binding, was set aside.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_set_aside: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Commands to run once rebound: `git worktree repair` for each agent
    /// worktree under a moved state directory, then `quip daemon install`
    /// and `quip start` when the previous binding's service is gone. A rerun
    /// after an interrupted rebind lists them again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
}

/// What a rebind repairs on the way, once confirmed.
#[derive(Default)]
struct Repairs {
    /// The previous binding's registration and the contents verified.
    registration: Option<(Registration, Vec<u8>)>,
    /// The new config's service directory, installed for the previous binding.
    service_directory: Option<PathBuf>,
    /// The number of chats under the previous state directory to move.
    chats: usize,
    /// The previous binding's service was removed before this rebind.
    service_removed: bool,
}

fn rebind_with(
    paths: &RuntimePaths,
    options: &RebindOptions,
    runner: &dyn CommandRunner,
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
    let mut repairs = Repairs::default();
    refusals.extend(lost_settings(&previous, &paths, options)?);
    if state_changed {
        refusals.extend(stranded_chats(
            &previous.state,
            &paths,
            copy,
            options,
            &mut repairs,
        )?);
    }
    // A copy leaves the previous binding valid, so its service is not stranded.
    if !copy {
        refusals.extend(installed_service(
            name,
            &previous,
            &paths,
            options,
            &mut repairs,
        )?);
    }
    refusals.extend(service_directory(
        &paths,
        &previous,
        copy,
        options,
        &mut repairs,
    )?);
    refuse(refusals)?;
    repairs.service_removed = !copy && service_removed(name, &previous, &paths, &options.home)?;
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
    let set_aside = repairs
        .service_directory
        .as_ref()
        .map(|directory| directory.with_file_name(format!("service.rebound-{}", crate::now_ms())));
    let mut change = RebindChange {
        previous: previous.clone(),
        state: paths.state.clone(),
        config: paths.config.clone(),
        state_changed,
        rewritten_sessions: repairs.chats as u64,
        removed_service: repairs
            .registration
            .as_ref()
            .map(|(registration, _)| registration.file.clone()),
        service_set_aside: set_aside.clone(),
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
    // Each repair leaves the previous binding in place when it fails, and a
    // failure names the repairs already made and the steps they leave. The
    // chats move last, so a failed service step leaves them naming the
    // previous directory, where the user can still move the state directory
    // back.
    let quip = format!(
        "quip --state-dir {} --config-dir {}",
        shell_word(&paths.state),
        shell_word(&paths.config)
    );
    let mut done = Vec::new();
    let mut worktrees = Vec::new();
    let mut service_removed = repairs.service_removed;
    let next_steps = |worktrees: &[String], service_removed: bool| {
        let mut steps = worktrees.to_vec();
        if service_removed {
            steps.push(format!("{quip} daemon install"));
            steps.push(format!("{quip} start"));
        }
        steps
    };
    if let Some((registration, contents)) = &repairs.registration {
        registration.remove(runner, contents, &previous)?;
        done.push(format!(
            "removed the user service registration {}",
            registration.file.display()
        ));
        service_removed = true;
    }
    if let (Some(directory), Some(target)) = (&repairs.service_directory, &set_aside) {
        set_aside_service_directory(directory, target, &previous)
            .map_err(|error| unfinished(&done, &next_steps(&worktrees, service_removed), error))?;
        done.push(format!(
            "set {} aside as {}",
            directory.display(),
            target.display()
        ));
        service_removed = true;
    }
    if repairs.chats > 0 {
        let moved = move_chats(&paths, &previous.state)
            .map_err(|error| unfinished(&done, &next_steps(&worktrees, service_removed), error))?;
        done.push(format!(
            "moved {} to {}",
            match moved.sessions.len() {
                1 => "1 chat".to_owned(),
                count => format!("{count} chats"),
            },
            paths.state.display()
        ));
        change.rewritten_sessions = moved.sessions.len() as u64;
    }
    if state_changed {
        worktrees = worktree_repairs(&paths)
            .map_err(|error| unfinished(&done, &next_steps(&worktrees, service_removed), error))?;
    }
    change.next_steps = next_steps(&worktrees, service_removed);
    // Acquire removes temporaries only while no binding exists, so an
    // interrupted earlier rebind leaves its temporary for this one.
    remove_binding_temporaries(&paths.state)
        .map_err(|error| unfinished(&done, &change.next_steps, error))?;
    let rebound = Binding {
        application: binding.application,
        version: 1,
        state: paths.state.clone(),
        config: paths.config.clone(),
        rebound_from: Some(previous),
        rebound_at: Some(crate::now_ms()),
    };
    write_binding(&paths.state, &rebound, before_rename)
        .map_err(|error| unfinished(&done, &change.next_steps, error))?;
    Ok(RebindReport {
        rebound: true,
        change: Some(change),
    })
}

/// `error` from a rebind that stopped after the repairs in `done`, with the
/// commands they leave to run, which the rerun may no longer be able to
/// tell.
fn unfinished(done: &[String], steps: &[String], error: RuntimeError) -> RuntimeError {
    if done.is_empty() {
        return error;
    }
    let error = error.to_string();
    let end = if error.ends_with('.') { "" } else { "." };
    let mut text = format!(
        "{error}{end} Already done: {}. Rerun this command to finish",
        done.join("; ")
    );
    if steps.is_empty() {
        text.push('.');
    } else {
        text.push_str(", then run:");
        for step in steps {
            text.push_str("\n  ");
            text.push_str(step);
        }
    }
    RuntimeError::State(text)
}

/// Whether the previous binding's user service was removed before this
/// rebind, by hand or by an earlier rebind that stopped before writing the
/// binding, so the new binding needs one of its own: no registration is
/// installed for it, but a service directory installed for it is left in the
/// previous config, or set aside in this one, which only rebind does.
fn service_removed(
    name: InstallationName,
    previous: &BoundPaths,
    paths: &RuntimePaths,
    home: &Path,
) -> Result<bool> {
    if Registration::of(name, &previous.state, home).installed()? {
        return Ok(false);
    }
    let for_previous = |binding: service::ServiceResult<Option<(PathBuf, PathBuf)>>| {
        matches!(binding, Ok(Some((state, config)))
            if state == previous.state && config == previous.config)
    };
    if previous.config != paths.config && for_previous(service::manifest_binding(&previous.config))
    {
        return Ok(true);
    }
    let Ok(entries) = fs::read_dir(&paths.config) else {
        return Ok(false);
    };
    Ok(entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("service.rebound-"))
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && for_previous(service::directory_binding(&entry.path()))
    }))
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
    home: PathBuf,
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
            home: home.to_owned(),
            file,
        }
    }

    /// The registration's contents, when it is one Quip wrote for this
    /// service: its label is the service ID and its program lies in the
    /// `service/bin` directory of one of `configs`. Otherwise why not.
    fn verify(&self, configs: [&Path; 2]) -> std::result::Result<Vec<u8>, String> {
        let service = match service::registered_service(self.platform, &self.file) {
            Ok(Some(service)) => service,
            Ok(None) => return Err("it is no longer there".into()),
            Err(error) => return Err(format!("it cannot be read: {error}")),
        };
        if service.label != self.id {
            return Err(format!("its label is {:?}, not {}", service.label, self.id));
        }
        let bins = configs.map(|config| config.join("service").join("bin"));
        if service
            .program
            .components()
            .any(|component| component == Component::ParentDir)
            || !bins.iter().any(|bin| service.program.starts_with(bin))
        {
            return Err(format!(
                "its program {:?} is not in {} or {}",
                service.program,
                bins[0].display(),
                bins[1].display()
            ));
        }
        Ok(service.contents)
    }

    /// Unload and delete the registration verified as `contents`. A failure
    /// names the commands that remove it by hand.
    fn remove(
        &self,
        runner: &dyn CommandRunner,
        contents: &[u8],
        previous: &BoundPaths,
    ) -> Result<()> {
        let unchanged = matches!(
            service::registered_service(self.platform, &self.file),
            Ok(Some(service)) if service.contents == contents
        );
        let result = if unchanged {
            let outcome = on_own_thread(service::remove_stale_registration(
                runner,
                self.platform,
                self.uid,
                &self.home,
                &self.id,
                &self.file,
            ));
            // Do not suggest booting out a service that failed the identity check.
            if let Ok(Err(error @ service::ServiceError::Ownership(_))) = &outcome {
                return Err(RuntimeError::State(format!(
                    "{error}. The binding is unchanged. Check the registered path and program \
                     for {} against {} before retrying.",
                    self.id,
                    self.file.display()
                )));
            }
            outcome
                .and_then(|result| result.map_err(|error| io::Error::other(error.to_string())))
                .map_err(|error| error.to_string())
        } else {
            Err("the registration changed after it was checked".into())
        };
        result.map_err(|error| {
            RuntimeError::State(format!(
                "the user service for the previous binding ({}, {}) could not be removed: \
                 {error}. The binding is unchanged. Remove the service with these commands, \
                 then rerun this command:\n{}",
                previous.state.display(),
                previous.config.display(),
                self.removal_commands(),
            ))
        })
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
            ServicePlatform::Launchd => {
                // The plist records the session selected at installation. A
                // desktop login since then does not move a background job.
                let background = service::registered_service(self.platform, &self.file)
                    .ok()
                    .flatten()
                    .is_some_and(|service| {
                        std::str::from_utf8(&service.contents)
                            .is_ok_and(|plist| plist.contains(service::BACKGROUND))
                    });
                let domain = if background { "user" } else { "gui" };
                format!("launchctl bootout {domain}/{}/{}", self.uid, self.id)
            }
            ServicePlatform::Systemd => format!("systemctl --user stop {}.service", self.id),
        }
    }

    fn removal_commands(&self) -> String {
        let file = shell_word(&self.file);
        match self.platform {
            ServicePlatform::Launchd => format!("  {}\n  rm {file}", self.stop_command()),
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
/// With `--remove-stale-service`, a registration verified as Quip's own for
/// that binding is removed instead.
fn installed_service(
    name: InstallationName,
    previous: &BoundPaths,
    paths: &RuntimePaths,
    options: &RebindOptions,
    repairs: &mut Repairs,
) -> Result<Option<Refusal>> {
    let registration = Registration::of(name, &previous.state, &options.home);
    if !registration.installed()? {
        return Ok(None);
    }
    let (state, config, file, commands) = (
        previous.state.display(),
        previous.config.display(),
        registration.file.display(),
        registration.removal_commands(),
    );
    if !options.remove_stale_service {
        return Ok(Some(Refusal::ServiceStep(format!(
            "the user service for the previous binding ({state}, {config}) is still installed at \
             {file}. Rerun this command with --remove-stale-service, or remove it with these \
             commands and rerun this command:\n{commands}"
        ))));
    }
    match registration.verify([&previous.config, &paths.config]) {
        Ok(contents) => {
            repairs.registration = Some((registration, contents));
            Ok(None)
        }
        Err(reason) => Ok(Some(Refusal::ServiceStep(format!(
            "the user service for the previous binding ({state}, {config}) is installed at \
             {file}, but --remove-stale-service removes only a registration Quip installed for \
             that binding, and {reason}. Remove it with these commands, then rerun this \
             command:\n{commands}"
        )))),
    }
}

/// A service directory in the new config that another binding installed.
/// Setting it aside is safe only when that binding is no longer in use; a
/// directory that a valid installation still runs from stays, and this one
/// needs its own config directory. With `--remove-stale-service`, the
/// previous binding's directory is set aside instead.
fn service_directory(
    paths: &RuntimePaths,
    previous: &BoundPaths,
    copy: bool,
    options: &RebindOptions,
    repairs: &mut Repairs,
) -> Result<Option<Refusal>> {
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
    if owner == *previous {
        if options.remove_stale_service {
            repairs.service_directory = Some(directory);
            return Ok(None);
        }
        return Ok(Some(Refusal::ServiceStep(format!(
            "{} belongs to the previous binding ({}, {}). Rerun this command with \
             --remove-stale-service to set it aside, or rename it aside yourself; then run `quip \
             daemon install` after rebinding.",
            directory.display(),
            owner.state.display(),
            owner.config.display(),
        ))));
    }
    Ok(Some(Refusal::ServiceStep(format!(
        "{} belongs to the binding ({}, {}). Rename it aside, then run `quip daemon install` \
         after rebinding.{}",
        directory.display(),
        owner.state.display(),
        owner.config.display(),
        if options.remove_stale_service {
            " --remove-stale-service sets aside only the previous binding's service directory."
        } else {
            ""
        },
    ))))
}

/// Rename the new config's service directory, still installed for the
/// previous binding, to `target`, so its generations stay at hand for a
/// manual rollback and `quip daemon install` starts afresh.
fn set_aside_service_directory(
    directory: &Path,
    target: &Path,
    previous: &BoundPaths,
) -> Result<()> {
    let parent = directory.parent().unwrap_or(directory);
    let result = match service::manifest_binding(parent) {
        Ok(Some((state, config))) if state == previous.state && config == previous.config => {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                directory,
                rustix::fs::CWD,
                target,
                rustix::fs::RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)
            .and_then(|()| File::open(parent)?.sync_all())
            .map_err(|error| error.to_string())
        }
        _ => Err("its manifest changed after it was checked".into()),
    };
    result.map_err(|error| {
        RuntimeError::State(format!(
            "{} could not be set aside as {}: {error}. The binding is unchanged; rename it aside, \
             then rerun this command.",
            directory.display(),
            target.display(),
        ))
    })
}

/// Chats that work under the previous state directory, such as agents in
/// its worktrees, would be left pointing at it. With `--rewrite-worktrees`,
/// finished and deleted ones move with the directory instead.
fn stranded_chats(
    old: &Path,
    paths: &RuntimePaths,
    copy: bool,
    options: &RebindOptions,
    repairs: &mut Repairs,
) -> Result<Option<Refusal>> {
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
        // Nothing moved: the original still runs these worktrees, and Git
        // registers each worktree at one place, so the copy cannot take them.
        return Ok(Some(Refusal::Blocking(format!(
            "{} in directories under {old}: {}. As a separate installation the copy would keep \
             working in the agent worktrees of {old}, and --rewrite-worktrees moves only the \
             worktrees of a moved state directory, because Git registers each worktree at one \
             place; keep using {old} instead of the copy.",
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
    if options.rewrite_worktrees {
        repairs.chats = uses.len();
        return Ok(None);
    }
    Ok(Some(Refusal::Blocking(format!(
        "{} working directories under the previous state directory {}: {}. Rebinding would \
         leave them pointing there; rerun this command with --rewrite-worktrees to move them to \
         {}, or move the state directory back.",
        match uses.len() {
            1 => "1 finished or deleted chat has".to_owned(),
            count => format!("{count} finished or deleted chats have"),
        },
        old.display(),
        listed(uses.iter().map(|chat| chat.session_id)),
        paths.state.display(),
    ))))
}

/// Move the chats under the previous state directory, and their agents'
/// worktree assignments, to the same places in this one, after a journal
/// backup.
fn move_chats(paths: &RuntimePaths, old: &Path) -> Result<quip_store::DirectoryRewrite> {
    quip_store::Store::open(paths.database())
        .and_then(|mut store| store.rewrite_cwd_prefix(old, &paths.state, crate::now_ms()))
        .map_err(|error| {
            RuntimeError::State(format!(
                "the chats under {} could not be moved to {}: {error}. The binding is unchanged.",
                old.display(),
                paths.state.display(),
            ))
        })
}

/// The commands that let Git find the agent worktrees under this state
/// directory again, each from the checkout it was created from: run inside a
/// moved worktree, `git worktree repair` fails when Git linked it by relative
/// paths. Every daemon so far ran on the previous state directory, so a
/// worktree the journal places here was moved, in the journal by this rebind
/// or by an interrupted one before it, which is how a rerun still lists it.
/// A worktree that was cleaned up has nothing to repair.
fn worktree_repairs(paths: &RuntimePaths) -> Result<Vec<String>> {
    let worktrees =
        quip_store::worktrees_under(&paths.database(), &paths.state).map_err(|error| {
            RuntimeError::State(format!(
                "the journal cannot be read to list the agent worktrees under {}: {error}",
                paths.state.display()
            ))
        })?;
    Ok(worktrees
        .into_iter()
        .filter(|worktree| Path::new(&worktree.directory).is_dir())
        .map(|worktree| {
            let directory = shell_word(Path::new(&worktree.directory));
            match worktree.checkout {
                Some(checkout) => format!(
                    "git -C {} worktree repair {directory}",
                    shell_word(Path::new(&checkout))
                ),
                None => format!("git -C {directory} worktree repair"),
            }
        })
        .collect())
}

/// Drive `future` to completion on a runtime of its own, on a thread of its
/// own, so service commands run the same from any caller.
fn on_own_thread<T: Send>(future: impl Future<Output = T> + Send) -> io::Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                Ok(tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(future))
            })
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the service command panicked")))
    })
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
