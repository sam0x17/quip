//! Terminal programs under a pseudo-terminal, with a screen model (feature
//! `pty`).
//!
//! [`Terminal::spawn`] opens a pseudo-terminal with rustix's safe
//! `openpt`, `grantpt`, `unlockpt` and `ptsname`, and starts the program
//! through the PTY trampoline ([`crate::pty_exec`]) with the secondary side
//! as its standard input, output and error, so the program leads its own
//! session with that terminal as its controlling terminal. The harness keeps
//! its own descriptor of the secondary side open until the program has
//! exited, so a read of the primary side never ends before the program has
//! opened its side, which Linux would report as `EIO`.
//!
//! Three threads serve each terminal:
//!
//! - a reader does blocking 64 KiB reads of the primary side, stamps each
//!   chunk with [`Instant::now`] as it arrives and sends it on, doing no
//!   parsing, so emulating the screen never slows the program's writes;
//! - a parser feeds each chunk to a [`vt100::Parser`], answers the queries a
//!   real terminal answers ([`Replies`]), counts synchronized-output frame
//!   ends (`CSI ? 2026 l`) and evaluates the [`Predicate`]s a test waits
//!   for. A predicate is satisfied at the arrival time of the first chunk
//!   after which it holds;
//! - a reaper blocks until the program exits, records when and how, and
//!   closes the harness's descriptor of the secondary side. Linux does not
//!   hang up a pseudo-terminal when its session leader exits, so without
//!   this a program that exits early would leave every wait running to its
//!   timeout. A wait that ends because the program exited reports its exit
//!   status.
//!
//! [`keys`] holds the byte encodings of the keys tests send.

pub mod keys;
mod replies;

pub use replies::Replies;
pub use vt100;

use replies::Responder;
use rustix::{
    fs::{Mode, OFlags, open},
    io::{Errno, FdFlags, fcntl_setfd},
    process::{Pid, WaitId, WaitIdOptions, waitid},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize},
};
use std::{
    ffi::OsString,
    fmt,
    fs::File,
    io::{self, Read, Write},
    num::NonZeroU16,
    os::fd::OwnedFd,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long [`Terminal`] waits for its threads to finish after the program
/// exits; a descendant that keeps the terminal open is left behind.
const THREAD_LIMIT: Duration = Duration::from_secs(2);

/// How long a wait goes on after the program has exited, or after its
/// output has ended while it seems to run, so the rest of the output and
/// the exit status can arrive. A descendant that keeps the terminal open
/// cannot hold a wait longer than this.
const END_GRACE: Duration = Duration::from_secs(2);

/// The size of one read of the primary side.
const READ_BYTES: usize = 64 * 1024;

/// A terminal size in character cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.cols, self.rows)
    }
}

/// What to start under the terminal: `<exec> [EXEC_ARGS...] <program>
/// [ARGS...]`, where `exec` runs the trampoline, such as `quip-pty-exec` or
/// `quip-perf` with `__pty-exec` as its argument.
#[derive(Clone, Debug)]
pub struct Spawn {
    exec: PathBuf,
    exec_args: Vec<OsString>,
    program: PathBuf,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
    size: Size,
    replies: Replies,
    scrollback: usize,
}

impl Spawn {
    /// `program` through the trampoline `exec`, at 120x40, with an empty
    /// environment, answering queries as a dark terminal does and with no
    /// scrollback.
    pub fn new(exec: impl Into<PathBuf>, program: impl Into<PathBuf>) -> Self {
        Self {
            exec: exec.into(),
            exec_args: Vec::new(),
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            size: Size::new(120, 40),
            replies: Replies::Dark,
            scrollback: 0,
        }
    }

    /// Arguments of the trampoline itself, before the program.
    pub fn exec_args(mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.exec_args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Adds a variable to the program's otherwise empty environment.
    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    pub fn replies(mut self, replies: Replies) -> Self {
        self.replies = replies;
        self
    }

    /// Rows of scrollback the screen model keeps, for programs that write
    /// inline rather than on the alternate screen.
    pub fn scrollback(mut self, rows: usize) -> Self {
        self.scrollback = rows;
        self
    }
}

/// A condition on the screen, with a name for reports.
#[derive(Clone)]
pub struct Predicate {
    name: Arc<str>,
    check: Arc<dyn Fn(&vt100::Screen) -> bool + Send + Sync>,
}

impl fmt::Debug for Predicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Predicate").field(&self.name).finish()
    }
}

impl Predicate {
    pub fn new(
        name: impl Into<String>,
        check: impl Fn(&vt100::Screen) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into().into(),
            check: Arc::new(check),
        }
    }

    /// Some row contains `text`.
    pub fn contains(text: impl Into<String>) -> Self {
        let text = text.into();
        Self::new(format!("contains {text:?}"), move |screen| {
            rows(screen).iter().any(|row| row.contains(&text))
        })
    }

    /// Some row reads `text`, ignoring trailing blanks.
    pub fn row(text: impl Into<String>) -> Self {
        let text = text.into();
        let wanted = text.trim_end().to_owned();
        Self::new(format!("row {text:?}"), move |screen| {
            rows(screen).iter().any(|row| row.trim_end() == wanted)
        })
    }

    /// Every predicate holds.
    pub fn all(predicates: impl IntoIterator<Item = Predicate>) -> Self {
        let predicates: Vec<Predicate> = predicates.into_iter().collect();
        let name = predicates
            .iter()
            .map(|predicate| predicate.name())
            .collect::<Vec<_>>()
            .join(" and ");
        Self::new(name, move |screen| {
            predicates.iter().all(|predicate| predicate.holds(screen))
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn holds(&self, screen: &vt100::Screen) -> bool {
        (self.check)(screen)
    }
}

/// `!predicate` holds when `predicate` does not.
impl std::ops::Not for Predicate {
    type Output = Predicate;

    fn not(self) -> Predicate {
        Predicate::new(format!("not ({})", self.name()), move |screen| {
            !self.holds(screen)
        })
    }
}

/// The text of every row on the screen, without trailing blanks.
pub fn rows(screen: &vt100::Screen) -> Vec<String> {
    let (_, cols) = screen.size();
    screen
        .rows(0, cols.get())
        .map(|row| row.trim_end().to_owned())
        .collect()
}

/// The text of `row` from column `start` for `width` columns, without
/// trailing blanks; empty for a row off the screen.
pub fn row_text(screen: &vt100::Screen, row: u16, start: u16, width: u16) -> String {
    screen
        .rows(start, width)
        .nth(usize::from(row))
        .map(|text| text.trim_end().to_owned())
        .unwrap_or_default()
}

/// Cells drawn in inverse video, as `(row, column)`, top to bottom and left
/// to right. Terminal programs that hide the hardware cursor draw theirs
/// this way.
pub fn inverse_cells(screen: &vt100::Screen) -> Vec<(u16, u16)> {
    let (rows, cols) = screen.size();
    let mut cells = Vec::new();
    for row in 0..rows.get() {
        for col in 0..cols.get() {
            if screen.cell(row, col).is_some_and(vt100::Cell::inverse) {
                cells.push((row, col));
            }
        }
    }
    cells
}

/// A predicate that did not hold in time, or before the program ended.
#[derive(Clone, Debug)]
pub struct Timeout {
    pub predicate: String,
    pub waited: Duration,
    /// Whether the program had closed the terminal.
    pub closed: bool,
    /// How the program exited, if it had.
    pub exit: Option<ExitStatus>,
    /// The screen when the wait ended.
    pub screen: String,
}

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} did not hold within {:?}",
            self.predicate, self.waited
        )?;
        match (self.exit, self.closed) {
            (Some(status), _) => write!(f, " (the program ended with {status})"),
            (None, true) => f.write_str(" (the program closed the terminal)"),
            (None, false) => Ok(()),
        }
    }
}

impl std::error::Error for Timeout {}

/// What the terminal has received so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    pub chunks: u64,
    pub bytes: u64,
    /// Also catches a control sequence that is undone within one read.
    pub saw_escape: bool,
    pub first_chunk: Option<Instant>,
    pub last_chunk: Option<Instant>,
    /// Synchronized-output frame ends (`CSI ? 2026 l`).
    pub frame_ends: u64,
    /// Queries the terminal answered.
    pub replies: u64,
}

/// How a terminal program ended.
#[derive(Debug)]
pub struct Finish {
    /// `None` when it did not exit in time and was killed.
    pub status: Option<ExitStatus>,
    /// When the harness saw it exit on its own; `None` when it was killed.
    pub exited_at: Option<Instant>,
    /// The terminal's local modes before the program started and after it
    /// ended; a program that leaves raw mode behind clears `ICANON` and
    /// `ECHO`.
    pub modes_before: LocalModes,
    pub modes_after: Option<LocalModes>,
    /// The screen when it ended.
    pub screen: String,
}

impl Finish {
    /// Whether line editing and echo are as they were before the program
    /// started.
    pub fn terminal_restored(&self) -> bool {
        let modes = LocalModes::ICANON | LocalModes::ECHO;
        self.modes_after
            .is_some_and(|after| after & modes == self.modes_before & modes)
    }
}

struct Watch {
    id: u64,
    predicate: Predicate,
    since: Instant,
    satisfied: Option<Instant>,
}

/// The program's exit as the reaper saw it.
#[derive(Clone, Copy, Debug)]
struct Exit {
    at: Instant,
    /// `None` only if the status could not be collected.
    status: Option<ExitStatus>,
    /// The terminal's local modes just after the exit.
    modes: Option<LocalModes>,
}

struct State {
    parser: vt100::Parser<Responder>,
    watches: Vec<Watch>,
    next_watch: u64,
    activity: Activity,
    /// When the output ended: every descriptor of the secondary side closed.
    closed: Option<Instant>,
    exit: Option<Exit>,
}

impl State {
    /// When a wait must end because the program has ended: once its output
    /// has ended and it has exited, or [`END_GRACE`] after either alone.
    fn ended_by(&self) -> Option<Instant> {
        match (self.closed, self.exit) {
            (Some(closed), Some(exit)) => Some(closed.max(exit.at)),
            (Some(closed), None) => Some(closed + END_GRACE),
            (None, Some(exit)) => Some(exit.at + END_GRACE),
            (None, None) => None,
        }
    }

    fn timeout(&self, predicate: String, waited: Duration) -> Timeout {
        Timeout {
            predicate,
            waited,
            closed: self.closed.is_some(),
            exit: self.exit.and_then(|exit| exit.status),
            screen: self.parser.screen().contents(),
        }
    }
}

/// The program and the harness's descriptor of its terminal. Only a holder
/// of this lock reaps the program, so while `status` is `None` its PID and
/// process group are still its own.
struct Process {
    child: Child,
    status: Option<ExitStatus>,
    secondary: Option<OwnedFd>,
}

impl Process {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_none() {
            self.status = self.child.try_wait()?;
        }
        Ok(self.status)
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    process: Mutex<Process>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn process(&self) -> MutexGuard<'_, Process> {
        self.process
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// A program running under a pseudo-terminal. Dropping it kills the program
/// and its process group.
pub struct Terminal {
    pid: u32,
    size: Size,
    spawned_at: Instant,
    writer: Arc<Mutex<File>>,
    modes_before: LocalModes,
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl fmt::Debug for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Terminal")
            .field("pid", &self.pid)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl Terminal {
    /// Opens a pseudo-terminal of `spawn.size` and starts the program on it.
    pub fn spawn(spawn: Spawn) -> io::Result<Self> {
        let (primary, secondary) = open_pair(spawn.size)?;
        let modes_before = tcgetattr(&secondary)?.local_modes;
        let rows = nonzero(spawn.size.rows)?;
        let cols = nonzero(spawn.size.cols)?;
        let parser = vt100::Parser::new_with_callbacks(
            rows,
            cols,
            spawn.scrollback,
            Responder::new(spawn.replies),
        );
        let writer = Arc::new(Mutex::new(File::from(primary.try_clone()?)));
        let reader = File::from(primary);

        let stdio = |fd: &OwnedFd| fd.try_clone().map(Stdio::from);
        let mut command = Command::new(&spawn.exec);
        command
            .args(&spawn.exec_args)
            .arg(&spawn.program)
            .args(&spawn.args)
            .env_clear()
            .envs(spawn.env.iter().map(|(name, value)| (name, value)))
            .stdin(stdio(&secondary)?)
            .stdout(stdio(&secondary)?)
            .stderr(stdio(&secondary)?);
        if let Some(cwd) = &spawn.cwd {
            command.current_dir(cwd);
        }
        let spawned_at = Instant::now();
        let child = command.spawn()?;
        let pid = child.id();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                parser,
                watches: Vec::new(),
                next_watch: 0,
                activity: Activity::default(),
                closed: None,
                exit: None,
            }),
            changed: Condvar::new(),
            process: Mutex::new(Process {
                child,
                status: None,
                secondary: Some(secondary),
            }),
        });
        // From here on dropping the terminal kills the program.
        let mut terminal = Self {
            pid,
            size: spawn.size,
            spawned_at,
            writer,
            modes_before,
            shared,
            threads: Vec::with_capacity(3),
        };

        let (chunks, received) = mpsc::channel::<(Instant, Vec<u8>)>();
        let read_thread = std::thread::Builder::new()
            .name(format!("pty-read-{pid}"))
            .spawn(move || read_chunks(reader, chunks))?;
        terminal.threads.push(read_thread);
        let parsing = terminal.shared.clone();
        let replying = terminal.writer.clone();
        let parse_thread = std::thread::Builder::new()
            .name(format!("pty-parse-{pid}"))
            .spawn(move || parse_chunks(received, &parsing, &replying))?;
        terminal.threads.push(parse_thread);
        let reaping = terminal.shared.clone();
        let reading = terminal.writer.clone();
        let reap_thread = std::thread::Builder::new()
            .name(format!("pty-reap-{pid}"))
            .spawn(move || reap(pid, &reaping, &reading))?;
        terminal.threads.push(reap_thread);
        Ok(terminal)
    }

    /// The program's process ID, which is also its session and process
    /// group ID.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn size(&self) -> Size {
        self.size
    }

    /// Just before the program was started.
    pub fn spawned_at(&self) -> Instant {
        self.spawned_at
    }

    /// Writes `bytes` to the program's input and returns the time just
    /// before the write.
    pub fn write(&self, bytes: &[u8]) -> io::Result<Instant> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let at = Instant::now();
        writer.write_all(bytes)?;
        Ok(at)
    }

    /// Starts watching for `predicate`. A chunk that arrives from now on and
    /// leaves it holding satisfies it at the chunk's arrival; if it already
    /// holds, it is satisfied now.
    pub fn expect(&self, predicate: Predicate) -> Expectation {
        let mut state = self.shared.lock();
        let id = state.next_watch;
        state.next_watch += 1;
        let since = Instant::now();
        let satisfied = predicate.holds(state.parser.screen()).then_some(since);
        state.watches.push(Watch {
            id,
            predicate,
            since,
            satisfied,
        });
        Expectation {
            id,
            shared: self.shared.clone(),
        }
    }

    /// [`expect`](Self::expect) and [`Expectation::wait`].
    pub fn wait_for(&self, predicate: Predicate, timeout: Duration) -> Result<Instant, Timeout> {
        self.expect(predicate).wait(timeout)
    }

    /// Waits until no output has arrived for `quiet`, and returns when the
    /// last output arrived (the spawn time if none has). Fails after
    /// `timeout`.
    pub fn quiet(&self, quiet: Duration, timeout: Duration) -> Result<Instant, Timeout> {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut state = self.shared.lock();
        loop {
            let last = state.activity.last_chunk.unwrap_or(self.spawned_at);
            let now = Instant::now();
            if now.saturating_duration_since(last) >= quiet {
                return Ok(last);
            }
            if now >= deadline {
                return Err(state.timeout(format!("no output for {quiet:?}"), now - started));
            }
            let wake = (last + quiet).min(deadline);
            state = self
                .shared
                .changed
                .wait_timeout(state, wake.saturating_duration_since(now))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }

    /// Runs `f` on the current screen.
    pub fn screen<T>(&self, f: impl FnOnce(&vt100::Screen) -> T) -> T {
        f(self.shared.lock().parser.screen())
    }

    /// The screen's text.
    pub fn contents(&self) -> String {
        self.screen(vt100::Screen::contents)
    }

    pub fn activity(&self) -> Activity {
        self.shared.lock().activity
    }

    /// Whether the program has exited; reaps it if so.
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.shared.process().try_wait()
    }

    /// Waits up to `timeout` for the program to exit, kills it (and its
    /// process group) if it does not, and reads the terminal's modes.
    /// Then closes the harness's side, so the threads drain the rest of the
    /// output and stop.
    pub fn finish(&mut self, timeout: Duration) -> io::Result<Finish> {
        let mut exit = self.wait_exit(timeout);
        // A reaper that could not wait leaves the exit to this poll.
        let exited = exit.is_some() || self.try_wait()?.is_some();
        if !exited {
            self.kill();
        }
        if exit.is_none() {
            exit = self.wait_exit(THREAD_LIMIT);
        }
        let status = if exited {
            self.shared.process().status
        } else {
            None
        };
        // Read through the primary side: on macOS the secondary side stops
        // answering once its session leader has exited, and on both systems
        // the primary side reports the secondary side's modes. The reaper
        // reads them just after the exit, before it closes the harness's
        // descriptor of the secondary side.
        let modes_after = exit.and_then(|exit| exit.modes).or_else(|| {
            let writer = self
                .writer
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            tcgetattr(&*writer).ok().map(|termios| termios.local_modes)
        });
        self.close();
        Ok(Finish {
            status,
            exited_at: exit.filter(|_| exited).map(|exit| exit.at),
            modes_before: self.modes_before,
            modes_after,
            screen: self.contents(),
        })
    }

    /// Waits up to `timeout` for the reaper to record the program's exit.
    fn wait_exit(&self, timeout: Duration) -> Option<Exit> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        loop {
            let now = Instant::now();
            if state.exit.is_some() || now >= deadline {
                return state.exit;
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }

    /// Kills the program and its process group and reaps it.
    pub fn kill(&mut self) {
        let mut process = self.shared.process();
        if process.status.is_some() {
            return;
        }
        // Not reaped, so the PID and the group the program leads are still
        // its own.
        if let Some(pid) = i32::try_from(self.pid).ok().and_then(Pid::from_raw) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = process.child.kill();
        process.status = process.child.wait().ok();
    }

    /// Closes the harness's descriptor of the secondary side, if the reaper
    /// has not, and waits briefly for the threads to stop.
    fn close(&mut self) {
        self.shared.process().secondary = None;
        let deadline = Instant::now() + THREAD_LIMIT;
        while self.threads.iter().any(|thread| !thread.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        for thread in std::mem::take(&mut self.threads) {
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.kill();
        self.close();
    }
}

/// A predicate being watched for; see [`Terminal::expect`].
pub struct Expectation {
    id: u64,
    shared: Arc<Shared>,
}

impl Expectation {
    /// Waits up to `timeout` and returns when the predicate was satisfied.
    /// The wait ends sooner when the program has ended (see [`Timeout`]).
    pub fn wait(self, timeout: Duration) -> Result<Instant, Timeout> {
        let started = Instant::now();
        let mut state = self.shared.lock();
        loop {
            let index = state
                .watches
                .iter()
                .position(|watch| watch.id == self.id)
                .expect("an expectation's watch stays until it is waited for");
            if let Some(at) = state.watches[index].satisfied {
                state.watches.remove(index);
                return Ok(at);
            }
            let deadline = state
                .ended_by()
                .map_or(started + timeout, |ended| ended.min(started + timeout));
            let now = Instant::now();
            if now >= deadline {
                let watch = state.watches.remove(index);
                return Err(state.timeout(watch.predicate.name().to_owned(), now - started));
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }
}

impl Drop for Expectation {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.watches.retain(|watch| watch.id != self.id);
    }
}

fn nonzero(value: u16) -> io::Result<NonZeroU16> {
    NonZeroU16::new(value)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a terminal needs a size"))
}

/// A new pseudo-terminal of `size`: the primary side and the harness's own
/// descriptor of the secondary side, both close-on-exec and neither the
/// caller's controlling terminal.
fn open_pair(size: Size) -> io::Result<(OwnedFd, OwnedFd)> {
    let primary = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    // openpt takes CLOEXEC only on Linux; the program must not hold the
    // primary side, or the reader would never see the end of its output.
    fcntl_setfd(&primary, FdFlags::CLOEXEC)?;
    grantpt(&primary)?;
    unlockpt(&primary)?;
    let name = ptsname(&primary, Vec::new())?;
    let secondary = open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    tcsetwinsize(
        &secondary,
        Winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok((primary, secondary))
}

/// Reads the primary side until every secondary descriptor has closed (EOF,
/// or `EIO` on Linux), stamping each chunk as it arrives.
fn read_chunks(mut reader: File, chunks: mpsc::Sender<(Instant, Vec<u8>)>) {
    let mut buffer = vec![0; READ_BYTES];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let at = Instant::now();
                if chunks.send((at, buffer[..read].to_vec())).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.raw_os_error() == Some(Errno::IO.raw_os_error()) => break,
            Err(_) => break,
        }
    }
}

/// Feeds chunks to the screen model, answers queries and settles watches.
fn parse_chunks(chunks: mpsc::Receiver<(Instant, Vec<u8>)>, shared: &Shared, writer: &Mutex<File>) {
    for (at, bytes) in chunks {
        let replies = {
            let mut state = shared.lock();
            state.parser.process(&bytes);
            let (frame_ends, replies, answered) = state.parser.callbacks_mut().take();
            let activity = &mut state.activity;
            activity.chunks += 1;
            activity.bytes += bytes.len() as u64;
            activity.saw_escape |= bytes.contains(&0x1b);
            activity.first_chunk.get_or_insert(at);
            activity.last_chunk = Some(at);
            activity.frame_ends += frame_ends;
            activity.replies += answered;
            let State {
                parser, watches, ..
            } = &mut *state;
            for watch in watches.iter_mut().filter(|watch| watch.satisfied.is_none()) {
                if watch.predicate.holds(parser.screen()) {
                    watch.satisfied = Some(at.max(watch.since));
                }
            }
            replies
        };
        shared.changed.notify_all();
        if !replies.is_empty() {
            let mut writer = writer.lock().unwrap_or_else(|error| error.into_inner());
            let _ = writer.write_all(&replies);
        }
    }
    shared.lock().closed = Some(Instant::now());
    shared.changed.notify_all();
}

/// Blocks until the program exits, then records the exit and closes the
/// harness's descriptor of the secondary side, so the reader sees the end of
/// the output once no descendant holds the terminal.
fn reap(pid: u32, shared: &Shared, writer: &Mutex<File>) {
    if !wait_for_exit(pid, shared) {
        return;
    }
    let at = Instant::now();
    let modes = {
        let writer = writer.lock().unwrap_or_else(|error| error.into_inner());
        tcgetattr(&*writer).ok().map(|termios| termios.local_modes)
    };
    let status = {
        let mut process = shared.process();
        let status = process.try_wait().ok().flatten();
        process.secondary = None;
        status
    };
    shared.lock().exit = Some(Exit { at, status, modes });
    shared.changed.notify_all();
}

/// Waits for the program to exit without reaping it; `false` if that cannot
/// be known.
fn wait_for_exit(pid: u32, shared: &Shared) -> bool {
    const POLL: Duration = Duration::from_millis(5);
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    // `NOWAIT` leaves the program to be reaped under the process lock, so
    // [`Terminal::kill`] never signals a PID that has been reaped. `CHILD`
    // means it was reaped there already.
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) | Err(Errno::CHILD) => return true,
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    // A system that refuses the wait: reaping under the lock is as safe.
    loop {
        match shared.process().try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => std::thread::sleep(POLL),
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(cols: u16, rows: u16, bytes: &[u8]) -> vt100::Parser {
        let mut parser = vt100::Parser::new(nonzero(rows).unwrap(), nonzero(cols).unwrap(), 0);
        parser.process(bytes);
        parser
    }

    #[test]
    fn predicates_read_rows_without_trailing_blanks() {
        let parser = screen(20, 4, b"first row\r\n  second   \x1b[4;1Hlast");
        let screen = parser.screen();
        assert_eq!(rows(screen), ["first row", "  second", "", "last"]);
        assert!(Predicate::contains("second").holds(screen));
        assert!(!Predicate::contains("third").holds(screen));
        assert!(Predicate::row("  second   ").holds(screen));
        assert!(!Predicate::row("second").holds(screen));
        let both = Predicate::all([Predicate::contains("first"), Predicate::row("last")]);
        assert!(both.holds(screen));
        assert_eq!(both.name(), "contains \"first\" and row \"last\"");
        let neither = !both;
        assert!(!neither.holds(screen));
        assert_eq!(neither.name(), "not (contains \"first\" and row \"last\")");
        assert_eq!(row_text(screen, 1, 2, 6), "second");
        assert_eq!(row_text(screen, 9, 0, 20), "");
    }

    #[test]
    fn inverse_cells_are_found_in_reading_order() {
        let parser = screen(10, 3, b"ab\x1b[7mc\x1b[0m\x1b[3;5H\x1b[7m \x1b[0m");
        assert_eq!(inverse_cells(parser.screen()), [(0, 2), (2, 4)]);
    }
}
