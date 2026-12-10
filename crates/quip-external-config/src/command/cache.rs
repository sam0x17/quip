//! The credential cache (EP §3.1, §4.2.5, §4.3.4, §4.4).
//!
//! A [`CredentialCache`] keeps one entry per [`CommandKey`], so every chat
//! and slot whose command is the same (the same program, arguments, working
//! folder and environment) shares one value and one process at a time. A
//! [`CommandCredential`] is a handle on one entry:
//!
//! - [`CommandCredential::current`] returns the value while it is fresh: not
//!   older than the spec's refresh interval, not past its JWT `exp` for the
//!   kinds that honour it, and not rejected. Otherwise it runs the command,
//!   up to [`CommandKind::attempts`] times in a row. Concurrent callers wait
//!   for that one run and share its value or its failure.
//! - [`CommandCredential::reject`] marks the value an endpoint answered 401
//!   (or 403 for a helper) to, so the next call runs the command again.
//!
//! Values live in the entry until the daemon prunes it: an entry no handle
//! holds goes once its value is stale. The last few values are kept for the
//! chat's redactor.

use super::{CommandKey, CommandKind, CommandSpec, run::CommandFailure, run::jwt_expiry};
use crate::Secret;
use quip_secrets::Credentials;
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Instant, SystemTime},
};

/// How many past values an entry keeps for redaction.
const RECENT_VALUES: usize = 4;
/// How many entries a cache keeps before it drops the stale ones early.
const MAX_ENTRIES: usize = 64;

/// The clocks the cache reads: a monotonic one for refresh intervals and
/// the wall clock for JWT expiry. Tests replace both.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn wall(&self) -> SystemTime;
}

/// The system's clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Runs one command; [`super::run`] outside tests.
pub type Runner = dyn Fn(&CommandSpec) -> Result<Secret, CommandFailure> + Send + Sync;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The daemon's credential commands and their values.
pub struct CredentialCache {
    entries: Mutex<HashMap<CommandKey, Arc<Entry>>>,
    clock: Arc<dyn Clock>,
    runner: Arc<Runner>,
}

impl Default for CredentialCache {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CredentialCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialCache")
            .field("entries", &lock(&self.entries).len())
            .finish()
    }
}

impl CredentialCache {
    /// A cache on the system clocks that runs real commands.
    pub fn new() -> Self {
        Self::with(Arc::new(SystemClock), Arc::new(super::run))
    }

    /// A cache with its own clocks and runner, for tests.
    pub fn with(clock: Arc<dyn Clock>, runner: Arc<Runner>) -> Self {
        Self {
            entries: Mutex::default(),
            clock,
            runner,
        }
    }

    /// The handle on `spec`'s shared entry.
    pub fn credential(&self, spec: Arc<CommandSpec>) -> CommandCredential {
        let mut entries = lock(&self.entries);
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(&spec.key()) {
            self.prune_locked(&mut entries);
        }
        let entry = Arc::clone(entries.entry(spec.key()).or_insert_with(|| {
            Arc::new(Entry::new(
                Arc::clone(&self.clock),
                Arc::clone(&self.runner),
            ))
        }));
        CommandCredential { spec, entry }
    }

    /// The same credential on this cache's shared entry: a resolver makes a
    /// standalone handle, and the daemon moves it here.
    pub fn share(&self, credential: &CommandCredential) -> CommandCredential {
        self.credential(Arc::clone(&credential.spec))
    }

    /// Drops the entries no handle holds whose value is stale or missing,
    /// with the values they hold.
    pub fn prune(&self) {
        self.prune_locked(&mut lock(&self.entries));
    }

    fn prune_locked(&self, entries: &mut HashMap<CommandKey, Arc<Entry>>) {
        entries.retain(|_, entry| Arc::strong_count(entry) > 1 || entry.holds_fresh());
        if entries.len() >= MAX_ENTRIES {
            // Values without a refresh interval never go stale; past the
            // cap the ones nothing holds go anyway and run again when used.
            entries.retain(|_, entry| Arc::strong_count(entry) > 1);
        }
    }

    /// How many entries the cache holds.
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.entries).is_empty()
    }
}

/// A value the command printed, with its generation, which
/// [`CommandCredential::reject`] names.
#[derive(Clone)]
pub struct Fresh {
    pub secret: Arc<Secret>,
    pub generation: u64,
}

impl fmt::Debug for Fresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fresh")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

struct Cached {
    secret: Arc<Secret>,
    at: Instant,
    expires: Option<SystemTime>,
    generation: u64,
    rejected: bool,
}

#[derive(Default)]
struct State {
    value: Option<Cached>,
    /// Refreshes finished so far, successful or not.
    refreshes: u64,
    /// Why the last refresh failed, when it did.
    failure: Option<CommandFailure>,
    generations: u64,
    recent: VecDeque<Arc<Secret>>,
    /// When the value goes stale, for pruning: the end of its refresh
    /// interval or its JWT `exp`, whichever comes first, when there is one.
    stale_after: Option<Instant>,
}

struct Entry {
    /// Held through a refresh, so one process runs at a time.
    refresh: Mutex<()>,
    state: Mutex<State>,
    clock: Arc<dyn Clock>,
    runner: Arc<Runner>,
}

impl Entry {
    fn new(clock: Arc<dyn Clock>, runner: Arc<Runner>) -> Self {
        Self {
            refresh: Mutex::default(),
            state: Mutex::default(),
            clock,
            runner,
        }
    }

    fn holds_fresh(&self) -> bool {
        let state = lock(&self.state);
        state.value.as_ref().is_some_and(|value| !value.rejected)
            && state.stale_after.is_none_or(|at| self.clock.now() < at)
    }
}

impl State {
    fn usable(&self, spec: &CommandSpec, clock: &dyn Clock) -> Option<Fresh> {
        let value = self.value.as_ref()?;
        if value.rejected {
            return None;
        }
        if let Some(refresh) = spec.refresh()
            && clock.now().saturating_duration_since(value.at) >= refresh
        {
            return None;
        }
        if spec.kind().honours_jwt_expiry()
            && value.expires.is_some_and(|expires| clock.wall() >= expires)
        {
            return None;
        }
        Some(Fresh {
            secret: Arc::clone(&value.secret),
            generation: value.generation,
        })
    }
}

/// One command's shared value. Cloning shares the entry.
#[derive(Clone)]
pub struct CommandCredential {
    spec: Arc<CommandSpec>,
    entry: Arc<Entry>,
}

impl fmt::Debug for CommandCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandCredential")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl CommandCredential {
    /// A handle on its own entry, shared only with its clones: what a
    /// resolver makes, and what one-off commands such as `quip provider
    /// check` use.
    pub fn standalone(spec: CommandSpec) -> Self {
        Self {
            spec: Arc::new(spec),
            entry: Arc::new(Entry::new(Arc::new(SystemClock), Arc::new(super::run))),
        }
    }

    pub fn spec(&self) -> &CommandSpec {
        &self.spec
    }

    pub fn kind(&self) -> CommandKind {
        self.spec.kind()
    }

    /// `apiKeyHelper in user settings`.
    pub fn label(&self) -> &str {
        self.spec.label()
    }

    /// Whether two handles share one entry.
    pub fn same_entry(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.entry, &other.entry)
    }

    /// The value while it is fresh, else the command's new value. Blocks
    /// while the command runs, up to [`CommandKind::attempts`] times its
    /// timeout; a caller on an async runtime calls it off the worker.
    pub fn current(&self) -> Result<Fresh, CommandFailure> {
        let entry = &*self.entry;
        let clock = &*entry.clock;
        let seen = {
            let state = lock(&entry.state);
            if let Some(fresh) = state.usable(&self.spec, clock) {
                return Ok(fresh);
            }
            state.refreshes
        };
        let _refresh = lock(&entry.refresh);
        {
            let state = lock(&entry.state);
            if state.refreshes != seen {
                // A refresh finished while this call waited: share its
                // outcome, even a value that is already due again.
                if let Some(failure) = &state.failure {
                    return Err(failure.clone());
                }
                if let Some(value) = state.value.as_ref().filter(|value| !value.rejected) {
                    return Ok(Fresh {
                        secret: Arc::clone(&value.secret),
                        generation: value.generation,
                    });
                }
            } else if let Some(fresh) = state.usable(&self.spec, clock) {
                return Ok(fresh);
            }
        }
        let attempts = self.spec.kind().attempts().max(1);
        let mut failure = None;
        for attempt in 1..=attempts {
            match (entry.runner)(&self.spec) {
                Ok(secret) => {
                    let secret = Arc::new(secret);
                    let mut state = lock(&entry.state);
                    state.generations += 1;
                    let generation = state.generations;
                    let at = clock.now();
                    let expires = jwt_expiry(secret.value());
                    let mut stale_after = self.spec.refresh().map(|refresh| at + refresh);
                    if self.spec.kind().honours_jwt_expiry()
                        && let Some(expires) = expires
                    {
                        let left = expires.duration_since(clock.wall()).unwrap_or_default();
                        stale_after = Some(stale_after.map_or(at + left, |end| end.min(at + left)));
                    }
                    state.value = Some(Cached {
                        expires,
                        secret: Arc::clone(&secret),
                        at,
                        generation,
                        rejected: false,
                    });
                    state.stale_after = stale_after;
                    state.failure = None;
                    state.refreshes += 1;
                    if !state
                        .recent
                        .iter()
                        .any(|known| known.value() == secret.value())
                    {
                        if state.recent.len() == RECENT_VALUES {
                            state.recent.pop_front();
                        }
                        state.recent.push_back(Arc::clone(&secret));
                    }
                    return Ok(Fresh { secret, generation });
                }
                Err(mut error) => {
                    error.attempts = attempt;
                    let stopped = error.kind == super::FailureKind::Stopped;
                    failure = Some(error);
                    if stopped {
                        // The process is exiting: no attempt would run.
                        break;
                    }
                }
            }
        }
        let failure = failure.expect("at least one attempt ran");
        let mut state = lock(&entry.state);
        state.failure = Some(failure.clone());
        state.refreshes += 1;
        Err(failure)
    }

    /// Marks the value of `generation` rejected by an endpoint, so the next
    /// [`Self::current`] runs the command again. A newer value is kept.
    pub fn reject(&self, generation: u64) {
        let mut state = lock(&self.entry.state);
        if let Some(value) = state.value.as_mut()
            && value.generation == generation
        {
            value.rejected = true;
        }
    }

    /// The values the command printed lately, newest last, for scrubbing
    /// error text.
    pub fn recent(&self) -> Vec<Arc<Secret>> {
        lock(&self.entry.state).recent.iter().cloned().collect()
    }

    /// The values the command printed lately, named for the chat's
    /// redactor, in a set that gives none back.
    pub fn redaction_credentials(&self) -> Credentials {
        let mut credentials = Credentials::new();
        for value in lock(&self.entry.state).recent.iter() {
            credentials.add(self.spec.kind().redaction_name(), value.value());
        }
        credentials
    }
}
