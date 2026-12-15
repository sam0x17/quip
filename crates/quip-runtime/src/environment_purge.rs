//! Listing environment snapshots, and deleting those that no chat names.
//!
//! Only a chat's `environment` names a snapshot. Runs, tools, goals and agent
//! records hold no snapshot ID and resolve through their chat, so the chats a
//! journal keeps, deleted and agent chats included, are every reference
//! there is. Clients write a snapshot before they send the command that names
//! it, so a file modified within the grace period may be about to be named
//! and is kept. An older file that no chat names cannot be named again:
//! forks and agents copy the ID their source already holds. The references
//! are therefore read in one journal call and the files deleted after it,
//! each checked again just before it goes; one that cannot be deleted is
//! counted as failed while the others still go. A running turn loaded its
//! snapshot when it started and never reads the file again, so a file a
//! refresh left behind can go while that turn runs.
//!
//! A listing reads the same references and each snapshot file's metadata,
//! and names the chats to refresh for a snapshot whose file is gone or is
//! not a private regular file of this user.
//!
//! Snapshot files are never opened here, and reports hold snapshot and chat
//! IDs, sizes, times and counts only; other names in the directory are
//! counted or left out, never shown.

use crate::{
    RuntimeError, RuntimePaths, StateGuard,
    binding::{self, BindingCheck},
    execution::{protocol, store_error},
    journal::JournalHandle,
    lifecycle::Activity,
};
use quip_store::EnvironmentReferences;
use quip_types::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File, Metadata},
    io,
    ops::Bound,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Answer `ClientAction::Environments` for the persistent store. The
/// references are read from the journal worker and the files are examined on
/// the blocking pool; `activity` keeps a shutdown waiting until a purge that
/// deletes has finished.
pub(crate) async fn serve(
    journal: &JournalHandle,
    state: &Path,
    action: EnvironmentAction,
    activity: Option<Activity>,
) -> Result<ServerResult, ProtocolError> {
    match action {
        EnvironmentAction::Purge { grace_ms, dry_run } => {
            if let Some(problem) = grace_problem(grace_ms) {
                return Err(protocol(ErrorCode::InvalidRequest, problem));
            }
            let references = journal
                .call(|store| store.environment_references())
                .await
                .map_err(store_error)?;
            let state = state.to_owned();
            tokio::task::spawn_blocking(move || {
                let _activity = activity;
                purge(&state, &references, grace_ms, dry_run, SystemTime::now())
                    .map(ServerResult::EnvironmentPurge)
                    .map_err(|error| protocol(ErrorCode::Internal, error.to_string()))
            })
            .await
            .map_err(|_| protocol(ErrorCode::Internal, "daemon worker stopped"))?
        }
        EnvironmentAction::List { after, limit } => {
            if let Some(problem) = page_problem(limit) {
                return Err(protocol(ErrorCode::InvalidRequest, problem));
            }
            let references = journal
                .call(|store| store.environment_references())
                .await
                .map_err(store_error)?;
            let state = state.to_owned();
            let listing = tokio::task::spawn_blocking(move || {
                list(&state, &references, after, usize::from(limit))
            })
            .await
            .map_err(|_| protocol(ErrorCode::Internal, "daemon worker stopped"))?
            .map_err(|error| protocol(ErrorCode::Internal, error.to_string()))?;
            let unloadable = listing.unloadable();
            let holders = if unloadable.is_empty() {
                Vec::new()
            } else {
                journal
                    .call(move |store| store.environment_holders(&unloadable))
                    .await
                    .map_err(store_error)?
            };
            Ok(ServerResult::EnvironmentList(listing.finish(holders)))
        }
    }
}

/// List the snapshots as the daemon does, without it, as `quip env list
/// --offline` does. The journal is read read-only, with no schema step and
/// no lock, so no journal data is written and this works while a daemon
/// runs too. Refused for a state directory without a binding or bound to
/// other directories, and when its journal is missing or empty, since which
/// snapshots its chats name is then unknown.
pub fn list_offline(
    paths: &RuntimePaths,
    after: Option<EnvironmentId>,
    limit: u16,
) -> crate::Result<EnvironmentPage> {
    if let Some(problem) = page_problem(limit) {
        return Err(RuntimeError::State(problem.into()));
    }
    list_journal(paths, after, usize::from(limit))
}

/// Every snapshot at once, as `quip doctor` reads them: [`list_offline`]
/// without pages, so the directory and the journal are each read once
/// however many snapshots there are. It works, and is refused, as
/// `list_offline` does, whether or not a daemon runs.
pub fn survey_offline(paths: &RuntimePaths) -> crate::Result<SnapshotSurvey> {
    let page = list_journal(paths, None, usize::MAX)?;
    let roots = quip_store::read_environment_roots(&paths.database()).map_err(journal_error)?;
    Ok(SnapshotSurvey { page, roots })
}

/// What [`survey_offline`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotSurvey {
    /// Every snapshot, as one page with no next one.
    pub page: EnvironmentPage,
    /// The live root chats that name each snapshot, in chat ID order: the
    /// chats that connect to MCP servers.
    pub roots: BTreeMap<EnvironmentId, Vec<SessionId>>,
}

/// [`list_offline`] of up to `limit` snapshots.
fn list_journal(
    paths: &RuntimePaths,
    after: Option<EnvironmentId>,
    limit: usize,
) -> crate::Result<EnvironmentPage> {
    match binding::check(paths) {
        BindingCheck::Bound => {}
        BindingCheck::Absent => return Err(RuntimeError::State(NO_BINDING.into())),
        BindingCheck::Mismatch(mismatch) => return Err(RuntimeError::BindingMismatch(mismatch)),
        BindingCheck::Unusable(problem) => return Err(RuntimeError::State(problem)),
    }
    let database = paths.database();
    let references = quip_store::read_environment_references(&database)
        .map_err(journal_error)?
        .ok_or_else(|| RuntimeError::State(NO_JOURNAL_LIST.into()))?;
    let listing = list(&paths.state, &references, after, limit)?;
    let holders = quip_store::read_environment_holders(&database, &listing.unloadable())
        .map_err(journal_error)?;
    Ok(listing.finish(holders))
}

fn journal_error(error: quip_store::StoreError) -> RuntimeError {
    RuntimeError::State(format!("cannot read the journal: {error}"))
}

/// Why a listing cannot use `limit`.
fn page_problem(limit: u16) -> Option<&'static str> {
    (limit == 0 || limit > MAX_ENVIRONMENT_PAGE)
        .then_some("a snapshot page lists between 1 and 500 snapshots")
}

/// The refusal of an offline listing of a state directory no daemon bound.
const NO_BINDING: &str = "this state directory has no binding yet; start the daemon normally";

/// The refusal of an offline listing of a bound state directory whose
/// journal is missing or empty.
const NO_JOURNAL_LIST: &str = "this state directory has a binding but no journal, so the \
     snapshots its chats name are unknown; restore journal.sqlite3 before listing them";

/// A page of [`EnvironmentAction::List`] before the chats that name the
/// snapshots they cannot load are read.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    items: Vec<EnvironmentSummary>,
    next: Option<EnvironmentId>,
    /// The snapshots on the page that chats name but whose file is gone.
    missing: Vec<EnvironmentId>,
    /// The snapshots on the page that chats name whose entry is not a
    /// private regular file of this user, in ID order.
    unreadable: Vec<EnvironmentId>,
}

impl Listing {
    /// The snapshots whose holders the page names, in ID order.
    fn unloadable(&self) -> Vec<EnvironmentId> {
        let mut ids: Vec<_> = self
            .missing
            .iter()
            .chain(&self.unreadable)
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The page, with `holders` from `environment_holders` of
    /// [`Self::unloadable`].
    fn finish(self, holders: Vec<(EnvironmentId, SessionId)>) -> EnvironmentPage {
        let (unreadable, missing) = holders
            .into_iter()
            .map(|(environment, session_id)| SnapshotHolder {
                environment,
                session_id,
            })
            .partition(|holder| self.unreadable.binary_search(&holder.environment).is_ok());
        EnvironmentPage {
            items: self.items,
            next: self.next,
            missing,
            unreadable,
        }
    }
}

/// List `<state>/environments` after `after`: the snapshot files, which are
/// private regular files of this user named `<id>.json` as the store names
/// them, with their size and time from their metadata and the counts of
/// `references`, and the snapshots that chats that are not deleted name but
/// whose file is gone or whose entry is something else, such as a link. Up
/// to `limit` snapshots, in ID order. Such an entry that no live chat names
/// is left out, and so are other names. A missing directory holds no file;
/// one that is not private to this user is refused.
fn list(
    state: &Path,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    after: Option<EnvironmentId>,
    limit: usize,
) -> crate::Result<Listing> {
    list_with(state, references, after, limit, |path| {
        fs::symlink_metadata(path)
    })
}

/// [`list`], reading an entry's metadata with `stat`. The directory is read
/// for names alone, and only the entries of the snapshots on the page and of
/// the next one are examined, so a page costs one pass over the names
/// however many files the directory holds.
fn list_with(
    state: &Path,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    after: Option<EnvironmentId>,
    limit: usize,
    mut stat: impl FnMut(&Path) -> io::Result<Metadata>,
) -> crate::Result<Listing> {
    let directory = state.join("environments");
    let files = snapshot_names(&directory)?;
    let range = (
        after.map_or(Bound::Unbounded, Bound::Excluded),
        Bound::Unbounded,
    );
    let named = references
        .range(range)
        .filter(|(_, counts)| counts.sessions > 0)
        .map(|(id, _)| *id);
    let mut listing = Listing::default();
    let mut last = None;
    for id in merged(files.range(range).copied(), named) {
        let counts = references.get(&id).copied().unwrap_or_default();
        let file = if files.contains(&id) {
            match stat(&directory.join(format!("{id}.json"))) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let found = match file {
            Some(metadata) if metadata.is_file() && private(&metadata) => {
                Found::Item(EnvironmentSummary {
                    id,
                    bytes: metadata.len(),
                    modified_at: metadata.modified().map_or(0, millis),
                    sessions: counts.sessions,
                    root_sessions: counts.roots,
                    archived_sessions: counts.archived_sessions,
                })
            }
            // An entry with a snapshot's name that is not a snapshot file,
            // which the chats naming it cannot load.
            Some(_) if counts.sessions > 0 => Found::Unreadable,
            None if counts.sessions > 0 => Found::Missing,
            // Not a snapshot file, or gone since the directory was read, and
            // named by no live chat.
            Some(_) | None => continue,
        };
        if listing.items.len() + listing.missing.len() + listing.unreadable.len() == limit {
            // Another snapshot follows the page.
            listing.next = last;
            break;
        }
        match found {
            Found::Item(item) => listing.items.push(item),
            Found::Missing => listing.missing.push(id),
            Found::Unreadable => listing.unreadable.push(id),
        }
        last = Some(id);
    }
    Ok(listing)
}

/// What a listing found for one snapshot on its page.
enum Found {
    Item(EnvironmentSummary),
    Missing,
    Unreadable,
}

/// The snapshots in `directory` by the names of its entries, `<id>.json` as
/// the store names them, without examining the entries. A missing directory
/// has none; one that is not private to this user is refused.
fn snapshot_names(directory: &Path) -> crate::Result<BTreeSet<EnvironmentId>> {
    let mut names = BTreeSet::new();
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() && private(&metadata) => {
            for entry in fs::read_dir(directory)? {
                if let Some(Stale::Snapshot(id)) = entry?.file_name().to_str().and_then(parse_name)
                {
                    names.insert(id);
                }
            }
            Ok(names)
        }
        Ok(_) => Err(RuntimeError::State(
            "environment storage must be private and owned by this user".into(),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(names),
        Err(error) => Err(error.into()),
    }
}

/// The IDs of two ascending iterators in ascending order, each once.
fn merged(
    left: impl Iterator<Item = EnvironmentId>,
    right: impl Iterator<Item = EnvironmentId>,
) -> impl Iterator<Item = EnvironmentId> {
    let (mut left, mut right) = (left.peekable(), right.peekable());
    std::iter::from_fn(move || match (left.peek(), right.peek()) {
        (Some(a), Some(b)) if a == b => {
            right.next();
            left.next()
        }
        (Some(a), Some(b)) if a < b => left.next(),
        (Some(_), Some(_)) | (None, Some(_)) => right.next(),
        (Some(_), None) => left.next(),
        (None, None) => None,
    })
}

/// Milliseconds since the Unix epoch, 0 for a time before it.
fn millis(time: SystemTime) -> TimestampMs {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Called under the state lock before creating a journal. An empty
/// replacement would turn every saved snapshot into a purge candidate,
/// even if the user intended to put the original journal back.
pub(crate) fn check_journal_start(paths: &RuntimePaths) -> crate::Result<()> {
    match fs::metadata(paths.database()) {
        Ok(meta) if meta.len() > 0 => return Ok(()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    if !snapshot_names(&paths.state.join("environments"))?.is_empty() {
        return Err(RuntimeError::State(
            "saved environment snapshots remain but the journal is missing or empty. \
             To protect those snapshots, restore journal.sqlite3 before starting the daemon."
                .into(),
        ));
    }
    Ok(())
}

/// The refusal of an offline purge of a bound state directory whose journal
/// is missing or empty.
const NO_JOURNAL: &str = "this state directory has a binding but no journal, so the snapshots \
     its chats name are unknown; restore journal.sqlite3 before purging";

/// The refusal of an offline purge while the state lock is held.
const OFFLINE_BUSY: &str = "another Quip process, such as its daemon, owns this state directory; \
     while the daemon runs, purge without --offline";

/// Purge while no daemon runs, as `quip env purge --offline` does. The state
/// lock is held throughout, so no daemon starts meanwhile, and the journal is
/// read read-only, so no schema step is taken and nothing is written to it.
/// Refused while another process holds the lock, for a state directory
/// without a binding or bound to other directories, and when its journal is
/// missing or empty. The daemon creates its journal as soon as it has bound
/// the directory, so such a journal was most likely moved aside or only
/// partly restored, and which snapshots its chats name is unknown.
pub fn purge_offline(
    paths: &RuntimePaths,
    grace_ms: u64,
    dry_run: bool,
) -> crate::Result<PurgeReport> {
    if let Some(problem) = grace_problem(grace_ms) {
        return Err(RuntimeError::State(problem.into()));
    }
    let guard = StateGuard::offline(paths, OFFLINE_BUSY)?;
    let references = quip_store::read_environment_references(&guard.paths.database())
        .map_err(|error| RuntimeError::State(format!("cannot read the journal: {error}")))?
        .ok_or_else(|| RuntimeError::State(NO_JOURNAL.into()))?;
    purge(
        &guard.paths.state,
        &references,
        grace_ms,
        dry_run,
        SystemTime::now(),
    )
}

/// Why a purge cannot use `grace_ms`.
fn grace_problem(grace_ms: u64) -> Option<&'static str> {
    (grace_ms < MIN_PURGE_GRACE_MS)
        .then_some("a purge keeps snapshots modified within the last 5 minutes at least")
}

/// What one directory entry is to a purge.
#[derive(Debug, PartialEq, Eq)]
enum Entry {
    /// A snapshot a chat names.
    Referenced,
    /// A snapshot or temporary file modified within the grace period.
    Recent,
    /// Anything else that a purge never deletes or names.
    Skipped,
    /// The entry disappeared meanwhile.
    Gone,
    /// A file to delete.
    Stale(Stale),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stale {
    Snapshot(EnvironmentId),
    /// The temporary file of an interrupted capture.
    Temporary(EnvironmentId),
}

impl Stale {
    fn file_name(&self) -> String {
        match self {
            Self::Snapshot(id) => format!("{id}.json"),
            Self::Temporary(id) => format!("{id}.tmp"),
        }
    }
}

/// Purge `<state>/environments`: delete the snapshots `references` does
/// not hold and the temporary files, once modified at least `grace_ms`
/// before `now`. With `dry_run`, report what would go and delete nothing.
/// A missing directory holds nothing to purge; one that is not private to
/// this user is refused untouched.
pub(crate) fn purge(
    state: &Path,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    grace_ms: u64,
    dry_run: bool,
    now: SystemTime,
) -> crate::Result<PurgeReport> {
    apply(
        plan(state, references, grace_ms, dry_run, now)?,
        references,
        |path| fs::remove_file(path),
    )
}

/// What a purge found when it listed the directory, before it deleted
/// anything.
#[derive(Debug)]
struct Plan {
    directory: PathBuf,
    cutoff: Option<SystemTime>,
    /// What is kept or skipped so far.
    report: PurgeReport,
    /// The files to delete, in order.
    stale: Vec<Stale>,
}

/// List and classify `<state>/environments`, as [`purge`] does first.
fn plan(
    state: &Path,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    grace_ms: u64,
    dry_run: bool,
    now: SystemTime,
) -> crate::Result<Plan> {
    let mut plan = Plan {
        directory: state.join("environments"),
        cutoff: now.checked_sub(Duration::from_millis(grace_ms)),
        report: PurgeReport {
            dry_run,
            ..PurgeReport::default()
        },
        stale: Vec::new(),
    };
    match fs::symlink_metadata(&plan.directory) {
        Ok(metadata) if metadata.is_dir() && private(&metadata) => {}
        Ok(_) => {
            return Err(RuntimeError::State(
                "environment storage must be private and owned by this user".into(),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(plan),
        Err(error) => return Err(error.into()),
    }
    for entry in fs::read_dir(&plan.directory)? {
        let name = entry?.file_name();
        match classify(&plan.directory, &name, references, plan.cutoff)? {
            Entry::Stale(file) => plan.stale.push(file),
            other => count(&mut plan.report, other),
        }
    }
    plan.stale.sort();
    Ok(plan)
}

/// Delete what `plan` found stale with `remove`, or with `dry_run` only
/// report it. A file that cannot be checked again or deleted is counted as
/// failed and the others still go, so the report names every snapshot
/// deleted, and the directory is synced once anything went.
fn apply(
    plan: Plan,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> crate::Result<PurgeReport> {
    let Plan {
        directory,
        cutoff,
        mut report,
        stale,
    } = plan;
    let mut removed = false;
    for file in stale {
        if !report.dry_run {
            // Another process of this user may have replaced or touched the
            // file since it was read, so it is checked again first.
            match classify(
                &directory,
                OsStr::new(&file.file_name()),
                references,
                cutoff,
            ) {
                Ok(Entry::Stale(again)) if again == file => {}
                Ok(other) => {
                    count(&mut report, other);
                    continue;
                }
                Err(_) => {
                    report.failed = report.failed.saturating_add(1);
                    continue;
                }
            }
            match remove(&directory.join(file.file_name())) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    report.failed = report.failed.saturating_add(1);
                    continue;
                }
            }
        }
        match file {
            Stale::Snapshot(id) => report.deleted.push(id),
            Stale::Temporary(_) => {
                report.temporaries_removed = report.temporaries_removed.saturating_add(1);
            }
        }
    }
    if removed {
        File::open(&directory)?.sync_all()?;
    }
    Ok(report)
}

fn count(report: &mut PurgeReport, entry: Entry) {
    let counter = match entry {
        Entry::Referenced => &mut report.kept_referenced,
        Entry::Recent => &mut report.kept_recent,
        Entry::Skipped => &mut report.skipped,
        Entry::Gone | Entry::Stale(_) => return,
    };
    *counter = counter.saturating_add(1);
}

/// Classify `name` in `directory`. Only a snapshot's or temporary file's
/// exact name, `<id>.json` or `<id>.tmp` with the ID as the store writes
/// it, can be deleted, and only when it is a private regular file of this
/// user whose modification time is not after `cutoff`. A file dated in the
/// future counts as recent. `None` for `cutoff` keeps every file.
fn classify(
    directory: &Path,
    name: &OsStr,
    references: &BTreeMap<EnvironmentId, EnvironmentReferences>,
    cutoff: Option<SystemTime>,
) -> crate::Result<Entry> {
    let Some(file) = name.to_str().and_then(parse_name) else {
        return Ok(Entry::Skipped);
    };
    if let Stale::Snapshot(id) = &file
        && references.contains_key(id)
    {
        return Ok(Entry::Referenced);
    }
    let metadata = match fs::symlink_metadata(directory.join(name)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Entry::Gone),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || !private(&metadata) {
        return Ok(Entry::Skipped);
    }
    let old = match (metadata.modified(), cutoff) {
        (Ok(modified), Some(cutoff)) => modified <= cutoff,
        _ => false,
    };
    Ok(if old {
        Entry::Stale(file)
    } else {
        Entry::Recent
    })
}

/// A snapshot or temporary file name, exactly as the store writes it.
fn parse_name(name: &str) -> Option<Stale> {
    let (stem, extension) = name.rsplit_once('.')?;
    let id: EnvironmentId = stem.parse().ok()?;
    if id.to_string() != stem {
        return None;
    }
    match extension {
        "json" => Some(Stale::Snapshot(id)),
        "tmp" => Some(Stale::Temporary(id)),
        _ => None,
    }
}

/// Owned by this user and closed to everyone else.
fn private(metadata: &Metadata) -> bool {
    metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.permissions().mode() & 0o077 == 0
}

#[cfg(test)]
#[path = "environment_purge_tests.rs"]
mod tests;
