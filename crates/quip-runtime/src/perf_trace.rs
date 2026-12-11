//! Opt-in performance trace (performance design 4.11).
//!
//! A process traces only when it starts with `QUIP_PERF_TRACE` naming an
//! absolute directory that belongs to the user, is not a symbolic link and
//! is not writable by every user. Each traced process creates
//! `<dir>/<role>-<pid>-<8 random hex>.jsonl` with mode 0600 and writes one
//! JSON record per line: a `start` record, then what its hooks saw, then an
//! `end` record with the number of records it dropped. Records reach a
//! writer thread through a bounded channel of [`CAPACITY`] records; a full
//! channel drops the record and counts it, so tracing never blocks the work
//! it measures. A trace without its `end` record, or with drops, is
//! incomplete, and the performance harness rejects it.
//!
//! Records carry sizes, durations, counts and fixed names only: the
//! request's action tag, a frame's cause, a mark's name. They never carry
//! content, paths, environment values, session names or IDs.
//! `t_us` is the system's monotonic clock in microseconds ([`now_us`]),
//! which every process on the host reads alike, so the harness can place
//! the records of several processes in one timeline. It is the clock
//! [`Instant`](std::time::Instant) reads, so a time measured with `Instant`
//! keeps its place and length on it however long ago it was taken.
//!
//! Without the variable, a hook costs one [`OnceLock`] load and a branch.
//! The harness sets the variable only in its traced pass; the gated
//! latency scenarios run untraced.

#[cfg(feature = "server")]
pub(crate) mod daemon;

use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    hash::BuildHasher,
    io::{self, BufWriter, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    thread::JoinHandle,
    time::Duration,
};

/// The environment variable that names the trace directory. Environment
/// snapshots leave it out under the same name.
pub const VARIABLE: &str = crate::environment::PERF_TRACE_VARIABLE;
/// Records the writer's channel holds before new records are dropped.
pub const CAPACITY: usize = 4096;
/// The action of a request whose frame names none that can be read.
pub const UNDECODABLE: &str = "undecodable";
/// The action of an action tag that is not a plain snake_case name.
pub const UNKNOWN: &str = "unknown";
/// The action of journal work no client request is waiting for.
pub const EXECUTOR: &str = "executor";

static GLOBAL: OnceLock<Option<Trace>> = OnceLock::new();

/// This process's trace, once [`start`] opened one.
#[inline]
pub fn get() -> Option<&'static Trace> {
    GLOBAL.get().and_then(Option::as_ref)
}

/// Starts this process's trace as `role` (`daemon`, `tui`) when
/// `QUIP_PERF_TRACE` is set. Dropping the returned guard writes the `end`
/// record and waits for the writer. Only the first call in a process opens
/// a trace; later calls return a guard that owns nothing.
pub fn start(role: &'static str) -> Started {
    start_from(std::env::var_os(VARIABLE), role)
}

fn start_from(directory: Option<std::ffi::OsString>, role: &'static str) -> Started {
    let Some(directory) = directory else {
        return Started::default();
    };
    let mut started = Started::default();
    GLOBAL.get_or_init(|| match Trace::open(Path::new(&directory), role) {
        Ok(trace) => {
            started.owned = true;
            Some(trace)
        }
        Err(error) => {
            started.error = Some(error);
            None
        }
    });
    // The daemon's executor reports its spans to this trace.
    #[cfg(feature = "server")]
    if started.owned && role == "daemon" {
        daemon::install_spans();
    }
    started
}

/// Records a mark, such as the terminal client's `attach_done`, when this
/// process traces.
pub fn mark(name: &'static str) {
    if let Some(trace) = get() {
        trace.mark(name);
    }
}

/// Microseconds on the system's monotonic clock that [`std::time::Instant`]
/// reads, which all processes on the host share: `CLOCK_UPTIME_RAW` on Apple
/// systems and `CLOCK_MONOTONIC` elsewhere.
///
/// macOS's `CLOCK_MONOTONIC` is another clock: the calendar clock less the
/// boot time, which counts time asleep and runs at the rate time
/// synchronization slews the calendar clock to. On a freshly booted hosted
/// runner it gained about 165 µs a second on `Instant`, so a span measured
/// with `Instant` and placed on it seconds later moved by milliseconds.
pub fn now_us() -> u64 {
    instant_clock_us()
}

/// `CLOCK_UPTIME_RAW`, which `rustix` does not name. `Instant::now` panics
/// alike when it cannot be read.
#[cfg(target_vendor = "apple")]
fn instant_clock_us() -> u64 {
    use nix::time::{ClockId, clock_gettime};
    let now = clock_gettime(ClockId::from_raw(nix::libc::CLOCK_UPTIME_RAW))
        .expect("CLOCK_UPTIME_RAW can be read");
    timestamp(now.tv_sec(), now.tv_nsec())
}

#[cfg(not(target_vendor = "apple"))]
fn instant_clock_us() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    timestamp(now.tv_sec, now.tv_nsec)
}

/// Whole microseconds of a clock's seconds and nanoseconds.
fn timestamp(seconds: impl TryInto<u64>, nanos: impl TryInto<u64>) -> u64 {
    let seconds = seconds.try_into().unwrap_or(0);
    let nanos = nanos.try_into().unwrap_or(0);
    seconds
        .saturating_mul(1_000_000)
        .saturating_add(nanos / 1_000)
}

/// Whole microseconds of `duration`.
pub fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// The action tag of a request frame (`{"action":{"type":"get_session",
/// ..}}`), read without decoding the action, so a client and a daemon name
/// every action the same way, including actions they cannot decode. A tag
/// that is not a snake_case name of at most 64 bytes is [`UNKNOWN`]: a tag
/// is a fixed name, never content.
pub fn action_of(frame: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow, default)]
        action: Option<Tag<'a>>,
    }
    #[derive(Deserialize)]
    struct Tag<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }
    let Some(tag) = serde_json::from_slice::<Envelope<'_>>(frame)
        .ok()
        .and_then(|envelope| envelope.action)
    else {
        return UNDECODABLE.into();
    };
    let plain = !tag.kind.is_empty()
        && tag.kind.len() <= 64
        && tag
            .kind
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if plain {
        tag.kind.into_owned()
    } else {
        UNKNOWN.into()
    }
}

/// One line of a trace file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    /// The first line: which process wrote the file and when it opened it.
    Start {
        role: Cow<'static, str>,
        pid: u32,
        t_us: u64,
    },
    /// One request: a client's round trip, or the daemon's handling of it.
    Ipc(Ipc),
    /// One job on a journal thread.
    Journal(JournalJob),
    /// One frame the terminal client drew.
    Frame(Frame),
    /// A point in the process's work, such as `attach_done`.
    Mark { t_us: u64, name: Cow<'static, str> },
    /// A span of the daemon's executor work (`quip_agent::perf`).
    Span(Span),
    /// The last line: the records the process dropped. A file without it is
    /// incomplete.
    End { dropped: u64 },
}

/// A request, as the client or the daemon saw it. A client's record has
/// `rtt_us` and `req_bytes`; the daemon's has the decode, handle and encode
/// times and the record bytes its journal jobs read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ipc {
    /// When the client wrote the request, or the daemon had read it.
    pub t_us: u64,
    /// The action tag ([`action_of`]).
    pub action: String,
    /// Request written to response read (client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_us: Option<u64>,
    /// The request frame without its newline (client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req_bytes: Option<u64>,
    /// Decoding the request (daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_us: Option<u64>,
    /// Decoded request to response ready (daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_us: Option<u64>,
    /// Encoding the response (daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_us: Option<u64>,
    /// The response frame without its newline.
    pub resp_bytes: u64,
    /// Bytes of stored records the request's journal jobs read (daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_bytes: Option<u64>,
    /// The request's journal jobs (daemon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<u64>,
}

/// A job on a journal thread: its wait in the queue, its run and the bytes
/// of stored records it read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JournalJob {
    /// When the job started to run.
    pub t_us: u64,
    /// The action of the request that queued it, or [`EXECUTOR`].
    pub action: String,
    pub queue_us: u64,
    pub run_us: u64,
    pub record_bytes: u64,
}

/// A frame of the terminal client. `event_us` runs from the receipt of the
/// earliest event that made the frame due to the frame's start, `build_us`
/// covers building the frame and `draw_us` writing it to the terminal.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// When the frame started.
    pub t_us: u64,
    /// `key`, `mouse`, `paste`, `resize`, `update`, `tick`, `palette`,
    /// `logo`, `flash` or `settings`.
    pub cause: Cow<'static, str>,
    pub event_us: u64,
    pub build_us: u64,
    pub draw_us: u64,
    /// The transcript rows the frame's document holds.
    pub rows_total: u64,
    /// Times the transcript rebuilt its row cache for this frame, grouping
    /// again and drawing only the pieces that changed.
    pub transcript_rerenders: u64,
    /// Whether the Q logo was on screen.
    pub logo_visible: bool,
}

/// A span of the daemon's executor work, recorded when it ends. Spans of
/// one run share `run` and are numbered by their starts; `parent` is the
/// span that was open when this one began. The run's root span (`run`,
/// or `branch_summary` and `compaction` for a summary outside a run) has
/// none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Span {
    /// When the span started.
    pub t_us: u64,
    /// The span's kind (`quip_agent::perf::Kind::name`), such as
    /// `generate`.
    pub name: Cow<'static, str>,
    /// The run's number in the daemon, counting from 1; 0 outside a run.
    pub run: u64,
    /// The span's number in its run, in start order; 0 outside a run.
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    pub dur_us: u64,
    /// The span's work did not succeed: it returned an error, was cancelled
    /// or was dropped before it finished.
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
    /// A count, per kind: projected messages, stream events, polls.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub items: u64,
    /// A size in bytes, per kind: a stream's text, reasoning and arguments.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes: u64,
    /// From the start to the stream's opening (`generate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_us: Option<u64>,
    /// From the start to the stream's first event (`generate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_us: Option<u64>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

enum Message {
    Record(Record),
    End,
}

/// An open trace file and its writer thread.
pub struct Trace {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
    closed: AtomicBool,
    writer: Mutex<Option<JoinHandle<()>>>,
    path: PathBuf,
}

impl Trace {
    /// Opens a new trace file for `role` in `directory`, after checking the
    /// directory as [`start`] does.
    pub fn open(directory: &Path, role: &'static str) -> io::Result<Self> {
        Self::open_paused(directory, role, CAPACITY, None)
    }

    /// [`open`](Self::open) with a channel of `capacity`, whose writer
    /// waits for `resume` before it reads the channel (tests).
    fn open_paused(
        directory: &Path,
        role: &'static str,
        capacity: usize,
        resume: Option<Receiver<()>>,
    ) -> io::Result<Self> {
        check_directory(directory)?;
        if role.is_empty() || !role.bytes().all(|byte| byte.is_ascii_lowercase()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a trace role is a lowercase word",
            ));
        }
        let pid = std::process::id();
        let (path, file) = create_file(directory, role, pid)?;
        let mut output = BufWriter::new(file);
        write_record(
            &mut output,
            &Record::Start {
                role: role.into(),
                pid,
                t_us: now_us(),
            },
        )?;
        output.flush()?;
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let counted = dropped.clone();
        let writer = std::thread::Builder::new()
            .name("quip-perf-trace".into())
            .spawn(move || {
                if let Some(resume) = resume {
                    let _ = resume.recv();
                }
                let _ = write_records(&receiver, &mut output, &counted);
            })?;
        Ok(Self {
            sender,
            dropped,
            closed: AtomicBool::new(false),
            writer: Mutex::new(Some(writer)),
            path,
        })
    }

    /// The trace file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Queues `record` for the writer, or counts it as dropped when the
    /// channel is full. Records after [`finish`](Self::finish) are ignored.
    pub fn record(&self, record: Record) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        match self.sender.try_send(Message::Record(record)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records the mark `name` now.
    pub fn mark(&self, name: &'static str) {
        self.record(Record::Mark {
            t_us: now_us(),
            name: name.into(),
        });
    }

    /// Records a client's round trip: `request` is the frame it wrote,
    /// newline included, and `response_bytes` the frame it read.
    pub fn client_ipc(&self, t_us: u64, request: &[u8], rtt: Duration, response_bytes: usize) {
        let request_bytes = request.strip_suffix(b"\n").unwrap_or(request).len();
        self.record(Record::Ipc(Ipc {
            t_us,
            action: action_of(request),
            rtt_us: Some(micros(rtt)),
            req_bytes: Some(request_bytes as u64),
            resp_bytes: response_bytes as u64,
            ..Ipc::default()
        }));
    }

    /// Records dropped so far.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Stops taking records, writes the queued ones and the `end` record,
    /// and waits for the writer. Later calls do nothing.
    pub fn finish(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // A writer that stopped on an error has dropped its receiver, so
        // this cannot block; the file then has no end record.
        let _ = self.sender.send(Message::End);
        if let Some(writer) = writer {
            let _ = writer.join();
        }
    }
}

/// Ends the process's trace when dropped; see [`start`].
#[derive(Debug, Default)]
pub struct Started {
    owned: bool,
    error: Option<io::Error>,
}

impl Started {
    /// Whether this guard opened the process's trace.
    pub fn is_tracing(&self) -> bool {
        self.owned
    }

    /// Why `QUIP_PERF_TRACE` was set but no trace opened. The process then
    /// runs untraced.
    pub fn error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if self.owned
            && let Some(trace) = get()
        {
            trace.finish();
        }
    }
}

fn refused(directory: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{VARIABLE} {} {reason}; tracing is off",
            directory.display()
        ),
    )
}

/// The directory rules of [`start`].
fn check_directory(directory: &Path) -> io::Result<()> {
    if !directory.is_absolute() {
        return Err(refused(directory, "is not an absolute path"));
    }
    let metadata = std::fs::symlink_metadata(directory)
        .map_err(|error| refused(directory, &format!("cannot be read ({error})")))?;
    if metadata.file_type().is_symlink() {
        return Err(refused(directory, "is a symbolic link"));
    }
    if !metadata.is_dir() {
        return Err(refused(directory, "is not a directory"));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(refused(directory, "belongs to another user"));
    }
    if metadata.mode() & 0o002 != 0 {
        return Err(refused(directory, "is writable by every user"));
    }
    Ok(())
}

/// Creates `<role>-<pid>-<8 random hex>.jsonl`, never an existing file or
/// link, trying another suffix if one is taken.
fn create_file(directory: &Path, role: &str, pid: u32) -> io::Result<(PathBuf, File)> {
    let hasher = std::collections::hash_map::RandomState::new();
    let mut attempt = 0_u32;
    loop {
        let suffix = hasher.hash_one((pid, now_us(), attempt)) as u32;
        let path = directory.join(format!("{role}-{pid}-{suffix:08x}.jsonl"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempt < 16 => {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

fn write_record(output: &mut impl Write, record: &Record) -> io::Result<()> {
    serde_json::to_writer(&mut *output, record)?;
    output.write_all(b"\n")
}

/// The writer thread: records in order, a flush whenever the channel is
/// empty, and the `end` record with the drop count once asked to stop.
fn write_records(
    receiver: &Receiver<Message>,
    output: &mut BufWriter<File>,
    dropped: &AtomicU64,
) -> io::Result<()> {
    loop {
        let message = match receiver.try_recv() {
            Ok(message) => message,
            Err(TryRecvError::Empty) => {
                output.flush()?;
                match receiver.recv() {
                    Ok(message) => message,
                    Err(_) => return output.flush(),
                }
            }
            Err(TryRecvError::Disconnected) => return output.flush(),
        };
        match message {
            Message::Record(record) => write_record(output, &record)?,
            Message::End => {
                write_record(
                    output,
                    &Record::End {
                        dropped: dropped.load(Ordering::Relaxed),
                    },
                )?;
                return output.flush();
            }
        }
    }
}

/// Every record of a trace file, in order. Lines that do not parse, such as
/// a last line cut short, are returned as errors in place.
pub fn read_file(path: &Path) -> io::Result<Vec<Result<Record, String>>> {
    let text = std::fs::read_to_string(path)?;
    Ok(text
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|error| error.to_string()))
        .collect())
}

#[cfg(test)]
mod tests;
