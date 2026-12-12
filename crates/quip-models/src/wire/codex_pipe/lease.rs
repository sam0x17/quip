//! Leases (CP §14.2): a file per live thread in the user's Codex daemon, so
//! that a Quip that crashed, or lost its connection, while a thread was
//! loaded can release it later.
//!
//! A lease is `$QUIP_STATE/codex-pipe/leases/<thread-id>.json`, mode 0600 in
//! a 0700 directory, written after `thread/start` answers and before
//! anything is injected, rewritten when a turn starts or ends, and deleted
//! once the thread is released. It records the thread, its open turn (an
//! ephemeral thread can't list its turns, so the sweep needs the id to
//! interrupt it), the `CODEX_HOME` it belongs to, its owner and the
//! connection it was started on.
//!
//! **Owners.** Each pipe holds an exclusive advisory lock on
//! `leases/owners/<owner>.lock` for as long as it lives; the kernel drops it
//! when the process dies. A lease whose owner's lock can be taken, or whose
//! owner file is gone, belongs to nobody. The lock file is locked under a
//! temporary name and then renamed into place, so a file under an owner's
//! name is locked whenever its owner lives. This replaces CP §14.2's process
//! id and start time, which needs a different process-table read on each
//! platform and can't tell a reused id apart; the lease still records both,
//! for doctor.

use super::catalog::create_private_dir;
use crate::external::http::codex_home_key;
use quip_codex_pipe::{ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// The leases' directory under the pipe's state directory.
pub const LEASE_DIR: &str = "leases";

/// The owners' lock files, under [`LEASE_DIR`].
const OWNER_DIR: &str = "owners";

/// The lease format this Quip writes. A lease from a later Quip is still
/// swept, by the fields this one knows.
const LEASE_VERSION: u32 = 1;

/// One lease, as stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRecord {
    #[serde(default)]
    pub version: u32,
    /// The key of the `CODEX_HOME` whose daemon holds the thread: the first
    /// 16 hex characters of the SHA-256 of its real path.
    pub codex_home_key: String,
    /// The real path of the daemon's socket.
    pub socket: PathBuf,
    pub thread_id: String,
    /// The thread's open turn, if any.
    pub turn_id: Option<String>,
    /// The pipe that holds the thread: the name of its lock file.
    pub owner: String,
    pub quip_pid: u32,
    /// When the process first used the pipe, RFC 3339.
    pub quip_started_at: String,
    /// The pipe's connection the thread was started on, counting from 1.
    pub connection_epoch: u64,
    pub created_at: String,
}

/// A lease no live pipe holds: its owner is gone, or it is the caller's own
/// from an earlier connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub record: LeaseRecord,
}

/// One pipe's leases: the directory, and the owner lock it holds while it
/// lives.
#[derive(Debug)]
pub(crate) struct Leases {
    dir: PathBuf,
    home_key: String,
    owner: String,
    /// Held, never read: the lock lives as long as the file is open.
    _lock: fs::File,
}

impl Leases {
    /// Creates the directories, owner-only, and takes a new owner's lock.
    pub(crate) fn open(state_dir: &Path, codex_home: &Path) -> io::Result<Self> {
        let dir = state_dir.join(LEASE_DIR);
        let owners = dir.join(OWNER_DIR);
        create_private_dir(&dir)?;
        create_private_dir(&owners)?;
        let owner = new_owner();
        let temporary = owners.join(format!(".{owner}.tmp"));
        let locked = (|| -> io::Result<fs::File> {
            let lock = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            fs2::FileExt::try_lock_exclusive(&lock)?;
            fs::rename(&temporary, owners.join(format!("{owner}.lock")))?;
            Ok(lock)
        })();
        let lock = locked.inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })?;
        Ok(Self {
            dir,
            home_key: codex_home_key(codex_home),
            owner,
            _lock: lock,
        })
    }

    #[cfg(test)]
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    /// Writes the lease of a thread just started on connection `epoch`.
    pub(crate) fn write(&self, socket: &Path, thread: &ThreadId, epoch: u64) -> io::Result<Lease> {
        let now = rfc3339(SystemTime::now());
        let record = LeaseRecord {
            version: LEASE_VERSION,
            codex_home_key: self.home_key.clone(),
            socket: fs::canonicalize(socket).unwrap_or_else(|_| socket.to_owned()),
            thread_id: thread.as_str().to_owned(),
            turn_id: None,
            owner: self.owner.clone(),
            quip_pid: std::process::id(),
            quip_started_at: process_started_at().to_owned(),
            connection_epoch: epoch,
            created_at: now,
        };
        let lease = Lease {
            path: self.dir.join(file_name(thread.as_str())),
            record,
        };
        lease.store()?;
        Ok(lease)
    }

    /// This home's leases that no live pipe holds: another owner's whose
    /// lock is free or whose lock file is gone, and this pipe's own from a
    /// connection before `epoch`. Leases that don't parse are left alone,
    /// and so are other homes'. Lock files of owners that are gone are
    /// removed.
    pub(crate) fn leftovers(&self, epoch: u64) -> Vec<Leftover> {
        let leftovers = scan(&self.dir, &self.home_key, Some((&self.owner, epoch)));
        remove_dead_owners(&self.dir, &self.owner);
        leftovers
    }
}

/// Whether `state_dir` holds leases of `codex_home` whose owners are gone,
/// without creating anything: whether starting the pipe would release
/// threads Quip left in the user's daemon (CP §14.2's sweep at start).
pub fn has_leftovers(state_dir: &Path, codex_home: &Path) -> bool {
    !scan(
        &state_dir.join(LEASE_DIR),
        &codex_home_key(codex_home),
        None,
    )
    .is_empty()
}

/// The lease of one live thread.
#[derive(Debug)]
pub(crate) struct Lease {
    path: PathBuf,
    record: LeaseRecord,
}

impl Lease {
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Records the thread's open turn, or that none is open. Nothing is
    /// written when that doesn't change.
    pub(crate) fn set_turn(&mut self, turn: Option<&TurnId>) -> io::Result<()> {
        let turn = turn.map(|turn| turn.as_str().to_owned());
        if self.record.turn_id == turn {
            return Ok(());
        }
        self.record.turn_id = turn;
        self.store()
    }

    /// Deletes the lease; one already gone is fine.
    pub(crate) fn remove(self) {
        remove(&self.path);
    }

    /// Writes the lease atomically: a temporary file in the same directory,
    /// mode 0600, renamed over the lease.
    fn store(&self) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let bytes = serde_json::to_vec(&self.record).map_err(io::Error::other)?;
        let directory = self.path.parent().unwrap_or(Path::new("."));
        let temporary = directory.join(format!(
            ".{}.{}.tmp",
            self.record.owner,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }
}

/// Deletes a lease file; one already gone is fine.
pub(crate) fn remove(path: &Path) {
    let _ = fs::remove_file(path);
}

/// The leases of `home_key` in `dir` that no live owner holds. `own` is the
/// caller's owner and connection epoch: its leases from earlier connections
/// count, and its others don't.
fn scan(dir: &Path, home_key: &str, own: Option<(&str, u64)>) -> Vec<Leftover> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let owners = dir.join(OWNER_DIR);
    let mut alive: HashMap<String, bool> = HashMap::new();
    let mut leftovers = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(record) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LeaseRecord>(&bytes).ok())
        else {
            continue;
        };
        if record.codex_home_key != home_key {
            continue;
        }
        let held = match own {
            Some((owner, epoch)) if record.owner == owner => record.connection_epoch >= epoch,
            _ => *alive
                .entry(record.owner.clone())
                .or_insert_with(|| owner_alive(&owners, &record.owner)),
        };
        if !held {
            leftovers.push(Leftover { path, record });
        }
    }
    leftovers.sort_by(|a, b| a.path.cmp(&b.path));
    leftovers
}

/// Whether `owner`'s lock is held. A name that can't be an owner's, or a
/// lock file that is gone, is a dead owner; a lock file that can't be
/// opened for another reason counts as alive, so nothing is released on a
/// doubt.
fn owner_alive(owners: &Path, owner: &str) -> bool {
    if !plain_owner(owner) {
        return false;
    }
    match fs::File::open(owners.join(format!("{owner}.lock"))) {
        Ok(lock) => match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&lock);
                false
            }
            Err(_) => true,
        },
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Removes the lock files of owners that are gone, and the temporary files
/// they left, except `mine`'s.
fn remove_dead_owners(dir: &Path, mine: &str) {
    let owners = dir.join(OWNER_DIR);
    if let Ok(entries) = fs::read_dir(&owners) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(owner) = name.to_str().and_then(|name| name.strip_suffix(".lock")) else {
                continue;
            };
            if owner != mine && !owner_alive(&owners, owner) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    // A lease's temporary file is `.<owner>.<n>.tmp`.
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(owner) = name
                .to_str()
                .and_then(|name| name.strip_prefix('.'))
                .and_then(|name| name.strip_suffix(".tmp"))
                .and_then(|name| name.rsplit_once('.'))
                .map(|(owner, _)| owner)
            else {
                continue;
            };
            if owner != mine && !owner_alive(&owners, owner) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// A new owner's name: the process id, when the process first used the
/// pipe, and a counter, so two pipes in one process differ.
fn new_owner() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let started = started_ms();
    format!(
        "{}-{started}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn plain_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 64
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
}

/// A lease's file name: the thread id when it is a plain identifier, as
/// Codex's are, else `t-` and the first 16 hex characters of its SHA-256.
fn file_name(thread: &str) -> String {
    let plain = !thread.is_empty()
        && thread.len() <= 128
        && thread
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if plain {
        return format!("{thread}.json");
    }
    let digest = Sha256::digest(thread.as_bytes());
    let mut name = String::from("t-");
    for byte in &digest[..8] {
        name.push_str(&format!("{byte:02x}"));
    }
    name.push_str(".json");
    name
}

/// Milliseconds since the epoch at the process's first use of the pipe.
fn started_ms() -> u64 {
    static STARTED: OnceLock<u64> = OnceLock::new();
    *STARTED.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
    })
}

fn process_started_at() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| rfc3339(UNIX_EPOCH + std::time::Duration::from_millis(started_ms())))
}

/// `time` as an RFC 3339 UTC timestamp with milliseconds.
fn rfc3339(time: SystemTime) -> String {
    let ms = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        let at = |ms: u64| rfc3339(UNIX_EPOCH + std::time::Duration::from_millis(ms));
        assert_eq!(at(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(at(1_796_860_799_999), "2026-12-09T23:59:59.999Z");
    }

    #[test]
    fn a_lease_is_owner_only_and_records_the_thread_and_its_turn() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let leases = Leases::open(&directory.path().join("state"), &home).unwrap();
        let dir = directory.path().join("state").join(LEASE_DIR);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(OWNER_DIR)), 0o700);
        let mut lease = leases
            .write(Path::new("/nonexistent.sock"), &ThreadId::new("thr-1"), 3)
            .unwrap();
        assert_eq!(lease.path(), dir.join("thr-1.json"));
        assert_eq!(mode(lease.path()), 0o600);
        let read = |path: &Path| -> LeaseRecord {
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        };
        let record = read(lease.path());
        assert_eq!(record.thread_id, "thr-1");
        assert_eq!(record.turn_id, None);
        assert_eq!(record.connection_epoch, 3);
        assert_eq!(record.codex_home_key, codex_home_key(&home));
        assert_eq!(record.quip_pid, std::process::id());
        assert_eq!(record.owner, leases.owner());
        lease.set_turn(Some(&TurnId::new("turn-9"))).unwrap();
        assert_eq!(read(lease.path()).turn_id.as_deref(), Some("turn-9"));
        assert_eq!(mode(lease.path()), 0o600);
        lease.set_turn(None).unwrap();
        assert_eq!(read(lease.path()).turn_id, None);
        let path = lease.path().to_owned();
        lease.remove();
        assert!(!path.exists());
        // No temporary file is left behind.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [OWNER_DIR]);
    }

    #[test]
    fn odd_thread_ids_get_hashed_names() {
        assert_eq!(file_name("019a-thr_1"), "019a-thr_1.json");
        for odd in ["../escape", "a/b", "", &"x".repeat(129)] {
            let name = file_name(odd);
            assert!(name.starts_with("t-") && name.len() == 23, "{name}");
        }
    }

    /// Another pipe's leases count only once its owner lock is gone, and a
    /// pipe's own only from an earlier connection. Another home's never.
    #[test]
    fn leftovers_are_leases_no_live_pipe_holds() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let home = directory.path().join("home");
        let other_home = directory.path().join("other");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&other_home).unwrap();
        let socket = Path::new("/nonexistent.sock");

        let mine = Leases::open(&state, &home).unwrap();
        let _old = mine.write(socket, &ThreadId::new("thr-old"), 1).unwrap();
        let _new = mine.write(socket, &ThreadId::new("thr-new"), 2).unwrap();
        let other = Leases::open(&state, &home).unwrap();
        let _theirs = other
            .write(socket, &ThreadId::new("thr-theirs"), 1)
            .unwrap();
        let elsewhere = Leases::open(&state, &other_home).unwrap();
        let _foreign = elsewhere
            .write(socket, &ThreadId::new("thr-foreign"), 1)
            .unwrap();

        let threads = |leftovers: Vec<Leftover>| -> Vec<String> {
            leftovers
                .into_iter()
                .map(|leftover| leftover.record.thread_id)
                .collect()
        };
        assert_eq!(threads(mine.leftovers(2)), ["thr-old"]);
        assert!(!has_leftovers(&state, &home), "every owner lives");

        // The other pipe goes away, as its process would at a crash: its
        // lock goes with it, and its lock file is cleaned up.
        let their_owner = other.owner().to_owned();
        drop(other);
        assert_eq!(threads(mine.leftovers(2)), ["thr-old", "thr-theirs"]);
        assert!(
            !state
                .join(LEASE_DIR)
                .join(OWNER_DIR)
                .join(format!("{their_owner}.lock"))
                .exists()
        );
        // Still a leftover with its lock file gone.
        assert_eq!(threads(mine.leftovers(2)), ["thr-old", "thr-theirs"]);
        assert!(has_leftovers(&state, &home));
        // The other home's lease stays its own pipe's business.
        drop(elsewhere);
        assert!(
            !threads(mine.leftovers(2)).contains(&"thr-foreign".to_owned()),
            "another home's lease"
        );
        assert!(has_leftovers(&state, &other_home));
    }

    #[test]
    fn a_lease_that_does_not_parse_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let leases = Leases::open(&state, directory.path()).unwrap();
        let junk = state.join(LEASE_DIR).join("junk.json");
        fs::write(&junk, b"{not json").unwrap();
        assert!(leases.leftovers(1).is_empty());
        assert!(junk.exists());
    }

    /// The lock is taken before the file gets the owner's name, so a scan
    /// can never see a live owner's file unlocked.
    #[test]
    fn an_owner_lock_is_held_from_the_moment_it_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let leases = Leases::open(directory.path(), directory.path()).unwrap();
        let owners = directory.path().join(LEASE_DIR).join(OWNER_DIR);
        assert!(owner_alive(&owners, leases.owner()));
        assert!(!owner_alive(&owners, "1-2-3"));
        assert!(!owner_alive(&owners, "../x"));
        let names: Vec<_> = fs::read_dir(&owners)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [format!("{}.lock", leases.owner())]);
    }
}
