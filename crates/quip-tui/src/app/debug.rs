//! Upstream 1.8's debug log (`handleDebugCommand` in `interactive-mode.js`): the rendered screen with
//! each row's visible width, then the loaded messages as JSON lines. Quip adds a section of client
//! state. The exact submitted text `/debug` and Shift+Ctrl+D write it, as upstream does.

use super::{App, Screen};
use crate::{
    keymap::{KeyId, Platform},
    links::RowLinks,
    terminal::line_to_ansi,
    terminal_caps::TerminalCapabilities,
    transcript::safe_text,
};
use crossterm::event::KeyEvent;
use quip_types::{BranchId, ConversationNode, PROTOCOL_VERSION, RunId, RunState, SessionId};
use ratatui::text::Line;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use time::OffsetDateTime;

/// The log's name in `<state>/logs`. Upstream writes its debug log in its agent directory.
const FILE_NAME: &str = "quip-debug.log";
/// The status a failed write leaves, before the error.
const FAILED: &str = "Debug log failed: ";
/// The status `/debug` leaves when no chat is attached.
pub(super) const NO_CHAT: &str = "Open a chat before writing the debug log.";
/// A message whose JSON line is longer than this is recorded by its id and size.
const MAX_MESSAGE_LINE: usize = 1024 * 1024;
/// Messages stop, with a `<truncated>` line, before the log would pass this size.
const MAX_LOG_BYTES: usize = 64 * 1024 * 1024;
/// What an ephemeral chat's rows and messages are replaced by.
const OMITTED: &str = "<omitted: ephemeral chat>";

/// The upstream TUI's global debug key. Upstream hardcodes it rather than binding it as an action.
static KEY: LazyLock<KeyId> =
    LazyLock::new(|| KeyId::parse("shift+ctrl+d").expect("the debug key follows the key grammar"));

/// Whether a key press is Shift+Ctrl+D. Only terminals that report Shift with Ctrl can send it;
/// elsewhere it arrives as Ctrl+D, as upstream does.
pub(super) fn is_key(event: &KeyEvent, platform: &Platform) -> bool {
    KEY.matches(event, platform)
}

/// Whether a submitted draft is `/debug`: upstream compares the text trimmed of JavaScript whitespace,
/// so `/debug` with arguments stays ordinary input, such as a template named `debug`.
pub(super) fn is_command(text: &str) -> bool {
    text.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{0085}') || ch == '\u{feff}')
        == "/debug"
}

/// Everything a debug log records.
struct Report<'a> {
    /// When the log was written, in UTC.
    at: OffsetDateTime,
    /// The terminal's columns and rows.
    size: (u16, u16),
    /// Every composed row at the terminal's width: the transcript, then the editor and footer.
    /// The log cuts each one at that width, as drawing does.
    lines: &'a [Line<'static>],
    /// The links on the first of `lines`, which the log records as drawing writes them.
    links: &'a [RowLinks],
    /// The history page the client holds, oldest first.
    messages: &'a [ConversationNode],
    /// The attached chat is ephemeral, so its rows and messages are left out of the file.
    ephemeral: bool,
    /// The resume picker names an ephemeral chat, so the rows are left out though the attached
    /// chat is persistent. Its messages stay.
    lists_ephemeral: bool,
    client: Client,
}

/// Quip's client state, which follows the upstream sections.
struct Client {
    fullscreen: bool,
    term: Option<String>,
    term_program: Option<String>,
    /// What the terminal can show, as detected and overridden.
    capabilities: TerminalCapabilities,
    session: Option<SessionId>,
    branch: Option<BranchId>,
    run: Option<(RunId, RunState)>,
    /// The transcript's first visible row in fullscreen.
    scroll: usize,
    /// Why the last selection copy failed, if it did.
    copy_error: Option<String>,
}

/// Write the log: the upstream three parts byte for byte, then Quip's client state. The file ends with a
/// newline.
fn write(out: &mut impl Write, report: &Report<'_>) -> io::Result<()> {
    write_limited(out, report, MAX_LOG_BYTES)
}

fn write_limited(out: &mut impl Write, report: &Report<'_>, limit: usize) -> io::Result<()> {
    let mut out = Counted {
        inner: out,
        written: 0,
    };
    let (width, height) = report.size;
    writeln!(out, "Debug output at {}", timestamp(report.at))?;
    writeln!(out, "Terminal: {width}x{height}")?;
    writeln!(out, "Total lines: {}", report.lines.len())?;
    writeln!(out)?;
    writeln!(out, "=== All rendered lines with visible widths ===")?;
    let private_rows = report.ephemeral || report.lists_ephemeral;
    for (index, line) in report.lines.iter().enumerate() {
        // Rows are recorded as drawn, cut at the terminal's width, so none is wider than the
        // terminal, as the upstream rows never are.
        let links = report.links.get(index).and_then(Option::as_deref);
        let (text, columns) = line_to_ansi(line, width, links);
        let text: &str = if private_rows { OMITTED } else { &text };
        writeln!(out, "[{index}] (w={columns}) {}", json(text))?;
    }
    writeln!(out)?;
    writeln!(out, "=== Agent messages (JSONL) ===")?;
    if report.ephemeral {
        writeln!(out, "{OMITTED}")?;
    } else {
        for node in report.messages {
            let mut line = serde_json::to_string(node).map_err(io::Error::other)?;
            if line.len() > MAX_MESSAGE_LINE {
                line = serde_json::json!({
                    "id": node.id,
                    "omitted_bytes": line.len(),
                })
                .to_string();
            }
            if out.written + line.len() + 1 > limit {
                writeln!(out, "<truncated>")?;
                break;
            }
            writeln!(out, "{line}")?;
        }
    }
    writeln!(out)?;
    let client = &report.client;
    writeln!(out, "=== Quip client state ===")?;
    writeln!(
        out,
        "version: {}  protocol: {PROTOCOL_VERSION}  mode: {}",
        env!("CARGO_PKG_VERSION"),
        if client.fullscreen {
            "fullscreen"
        } else {
            "regular"
        },
    )?;
    writeln!(
        out,
        "term: TERM={} TERM_PROGRAM={}  capabilities: images={} hyperlinks={} truecolor={}",
        variable(client.term.as_deref()),
        variable(client.term_program.as_deref()),
        client.capabilities.images_name(),
        client.capabilities.hyperlinks,
        client.capabilities.true_color,
    )?;
    writeln!(
        out,
        "session: {}  branch: {}  run: {}  scroll: {}  ephemeral: {}",
        or_none(client.session),
        or_none(client.branch),
        client.run.map_or_else(
            || "none".into(),
            |(id, state)| format!("{id} {}", run_state(state))
        ),
        client.scroll,
        report.ephemeral,
    )?;
    if let Some(error) = &client.copy_error {
        writeln!(out, "last copy error: {}", json(error))?;
    }
    out.flush()
}

/// Write the log to `<state>/logs/quip-debug.log`, replacing the previous one, and return its
/// path. A missing `logs` directory is created private. The log is written to a private file
/// beside it and renamed into place, so a failed write leaves the previous log as it was.
fn save(state: &Path, report: &Report<'_>) -> io::Result<PathBuf> {
    let logs = state.join("logs");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&logs)?;
    let path = logs.join(FILE_NAME);
    let mut file = tempfile::Builder::new()
        .prefix(".quip-debug.")
        .suffix(".tmp")
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(&logs)?;
    {
        let mut writer = io::BufWriter::new(file.as_file_mut());
        write(&mut writer, report)?;
        writer.flush()?;
    }
    file.persist(&path).map_err(|error| error.error)?;
    Ok(path)
}

impl App {
    /// The upstream `handleDebugCommand`: record the screen as it is now, then add the notice. A failure
    /// shows in the status line and adds nothing.
    pub(super) fn write_debug_log(&mut self) {
        let Some(state) = self.paths.as_ref().map(|paths| paths.state.clone()) else {
            self.status = format!("{FAILED}the state directory is unknown");
            return;
        };
        let (width, height) = self
            .screen_size
            .or_else(|| crossterm::terminal::size().ok())
            .filter(|(width, _)| *width > 0)
            .unwrap_or((80, 24));
        let lines = self.composed_lines(width, height);
        let links = self.composed_links();
        let capabilities = self.capabilities();
        let report = Report {
            at: OffsetDateTime::now_utc(),
            size: (width, height),
            lines: &lines,
            links: &links,
            messages: &self.nodes,
            ephemeral: self.ephemeral,
            lists_ephemeral: self.picker_names_ephemeral(),
            client: Client {
                fullscreen: self.fullscreen,
                term: environment("TERM"),
                term_program: environment("TERM_PROGRAM"),
                capabilities,
                session: self.session.as_ref().map(|session| session.id),
                branch: self.branch.as_ref().map(|branch| branch.id),
                run: self.run.as_ref().map(|run| (run.id, run.state)),
                scroll: self.scroll.top(),
                copy_error: self.copying.last_error.clone(),
            },
        };
        match save(&state, &report) {
            Ok(path) => {
                if self.status.starts_with(FAILED) {
                    self.status.clear();
                }
                self.transcript.add_debug_log(&path.to_string_lossy());
            }
            Err(error) => self.status = safe_text(&format!("{FAILED}{error}")),
        }
    }

    /// Whether the resume picker on screen names an ephemeral chat: in a row (its name, first
    /// prompt or goal), in a row's rename or delete prompt, or in the header after deleting it.
    fn picker_names_ephemeral(&self) -> bool {
        self.screen == Screen::Picker
            && (self.rows.iter().any(|row| row.ephemeral)
                || self.live_flash().is_some_and(|flash| flash.ephemeral))
    }
}

/// Bytes written so far, for the messages' size limit.
struct Counted<'a, W> {
    inner: &'a mut W,
    written: usize,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// `JSON.stringify` of a string, which escapes it as serde_json does.
fn json(text: &str) -> String {
    serde_json::to_string(text).expect("a string always serializes")
}

/// `Date.prototype.toISOString`, for years 0 to 9999.
fn timestamp(at: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond(),
    )
}

fn environment(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// An environment value with control characters escaped. An unset one is empty.
fn variable(value: Option<&str>) -> String {
    value.map_or_else(String::new, |value| value.escape_debug().to_string())
}

fn or_none(id: Option<impl std::fmt::Display>) -> String {
    id.map_or_else(|| "none".into(), |id| id.to_string())
}

fn run_state(state: RunState) -> &'static str {
    match state {
        RunState::Running => "running",
        RunState::Waiting => "waiting",
        RunState::Paused => "paused",
        RunState::Blocked => "blocked",
        RunState::Interrupted => "interrupted",
        RunState::Completed => "completed",
        RunState::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests;
