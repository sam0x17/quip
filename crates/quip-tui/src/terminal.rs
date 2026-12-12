use crate::{TerminalMode, TuiError, app::render::truncate};
use base64::Engine;
use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Attribute, Print, SetAttribute, SetStyle},
    terminal::{
        BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, EnterAlternateScreen,
        LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend, prelude::IntoCrossterm, text::Line};
use std::io::{self, IsTerminal, Write};
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
pub(crate) mod model;

/// How a copy reached the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A desktop clipboard tool took the text.
    Clipboard,
    /// The text went to the terminal as OSC 52, which may or may not set the clipboard.
    Terminal,
}

pub(crate) async fn copy_to_clipboard(text: &str) -> io::Result<Delivery> {
    use std::{env, process::Stdio, time::Duration};
    use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

    let remote = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
    let commands: &[(&str, &[&str])] = if remote {
        &[]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-copy", &["--type", "text/plain"])]
    } else if env::var_os("DISPLAY").is_some() {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[]
    };
    for (program, args) in commands {
        let child = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        return timeout(Duration::from_secs(5), async {
            let mut stdin = child.stdin.take().expect("piped clipboard input");
            stdin.write_all(text.as_bytes()).await?;
            drop(stdin);
            let status = child.wait().await?;
            if status.success() {
                Ok(Delivery::Clipboard)
            } else {
                Err(io::Error::other(format!("{program} exited with {status}")))
            }
        })
        .await?;
    }
    if text.len() > 75_000 {
        return Err(io::Error::other(
            "message exceeds the terminal clipboard limit; a desktop clipboard is required",
        ));
    }
    let mut output = io::stdout().lock();
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    write!(output, "\x1b]52;c;{encoded}\x07")?;
    output.flush()?;
    Ok(Delivery::Terminal)
}

pub(crate) struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mode: TerminalMode,
    inline: Inline,
    keyboard: bool,
    active: bool,
}

/// How regular mode brings the terminal from the last document it printed to
/// the next one. The cursor rests at the start of the row after the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InlinePlan {
    /// The document and terminal size are unchanged.
    Unchanged,
    /// Same width and row count: repaint these rows where they stand, in
    /// one synchronized update.
    InPlace(Vec<usize>),
    /// Move up `rewind` rows, clear to the end of the screen and print the
    /// document from row `from`, in one synchronized update.
    From { rewind: usize, from: usize },
    /// The upstream full render: clear the screen and scrollback, then print the
    /// whole document from the top of the screen, in one synchronized
    /// update.
    Full,
}

/// The document regular mode last printed, the terminal size it printed it
/// at, and how many of its last rows are still on the screen above the
/// cursor.
#[derive(Default)]
pub(crate) struct Inline {
    previous: Vec<Line<'static>>,
    width: u16,
    height: u16,
    on_screen: usize,
}

impl Inline {
    /// The rows the cursor can rewind over on a terminal `height` rows tall:
    /// the document's last rows still on the screen. That is at most
    /// `height - 1`, and fewer after the document shrinks, because the rows
    /// above have already scrolled into scrollback.
    fn window(&self, height: u16) -> usize {
        self.on_screen.min(usize::from(height.saturating_sub(1)))
    }

    /// How many of the document's last rows are on the screen after the last
    /// update.
    pub(crate) fn on_screen(&self) -> usize {
        self.on_screen
    }

    /// The document as of the last update, which the next is planned
    /// against: what the headless client in `bench` shows.
    #[cfg(feature = "bench")]
    pub(crate) fn document(&self) -> &[Line<'static>] {
        &self.previous
    }

    /// How many of the document's last rows `plan` leaves on the screen.
    fn on_screen_after(&self, plan: &InlinePlan, height: u16, length: usize) -> usize {
        let fits = usize::from(height.saturating_sub(1));
        let window = self.window(height);
        match *plan {
            InlinePlan::Unchanged | InlinePlan::InPlace(_) => window,
            // The rows left above the cursor, then the printed rows, of which
            // the screen keeps at most `height - 1` above the cursor.
            InlinePlan::From { rewind, from } => (window - rewind + (length - from)).min(fits),
            InlinePlan::Full => length.min(fits),
        }
    }

    /// Plan the update to `lines` on a `width` x `height` terminal. Rows
    /// inside the window are rewritten where they stand. As upstream does's
    /// `doRender`, a change above the window, or a new terminal size, takes
    /// a full render, since rows in scrollback cannot be rewritten. Clearing
    /// to an empty document, as before suspending, only rewinds.
    pub(crate) fn plan(&self, width: u16, height: u16, lines: &[Line<'static>]) -> InlinePlan {
        let resized = !self.previous.is_empty() && (width != self.width || height != self.height);
        if !resized && lines == self.previous.as_slice() {
            return InlinePlan::Unchanged;
        }
        let prefix = if resized {
            0
        } else {
            self.previous
                .iter()
                .zip(lines)
                .take_while(|(old, new)| old == new)
                .count()
        };
        let window = self.window(height);
        if !self.previous.is_empty()
            && !lines.is_empty()
            && (resized || prefix < self.previous.len() - window)
        {
            return InlinePlan::Full;
        }
        if self.previous.len() == lines.len() {
            // For in-place changes (including header animation), repaint only
            // changed rows. Leave the shell cursor below the document.
            InlinePlan::InPlace(
                (prefix..lines.len())
                    .filter(|&index| self.previous[index] != lines[index])
                    .collect(),
            )
        } else {
            let rewind = (self.previous.len() - prefix).min(window);
            let from = (self.previous.len() - rewind).min(lines.len());
            InlinePlan::From { rewind, from }
        }
    }

    /// Plan and write the update to `lines`, then remember them.
    pub(crate) fn draw(
        &mut self,
        output: &mut impl Write,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> io::Result<InlinePlan> {
        let plan = self.plan(width, height, &lines);
        write_plan(output, &plan, width, &lines)?;
        self.on_screen = self.on_screen_after(&plan, height, lines.len());
        if plan != InlinePlan::Unchanged {
            self.previous = lines;
            self.width = width;
            self.height = height;
        }
        Ok(plan)
    }
}

fn write_plan(
    output: &mut impl Write,
    plan: &InlinePlan,
    width: u16,
    lines: &[Line<'static>],
) -> io::Result<()> {
    match plan {
        InlinePlan::Unchanged => Ok(()),
        InlinePlan::InPlace(rows) => {
            queue!(output, BeginSynchronizedUpdate)?;
            for &index in rows {
                let distance = (lines.len() - index) as u16;
                queue!(output, MoveUp(distance), MoveToColumn(0))?;
                write_row(output, width, &lines[index])?;
                queue!(output, MoveToColumn(0), MoveDown(distance))?;
            }
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
        &InlinePlan::From { rewind, from } => {
            queue!(output, BeginSynchronizedUpdate)?;
            if rewind > 0 {
                queue!(output, MoveUp(rewind as u16))?;
            }
            queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
            queue_rows(output, width, &lines[from..])?;
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
        InlinePlan::Full => {
            // The upstream order: clear the screen, home, then clear the scrollback.
            queue!(
                output,
                BeginSynchronizedUpdate,
                Clear(ClearType::All),
                MoveTo(0, 0),
                Clear(ClearType::Purge)
            )?;
            queue_rows(output, width, lines)?;
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
    }
}

impl TerminalGuard {
    pub fn enter(mode: TerminalMode) -> Result<Self, TuiError> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(TuiError::Message(
                "interactive mode requires a terminal; use print mode for piped input/output"
                    .into(),
            ));
        }
        enable_raw_mode()?;
        let mut keyboard = false;
        let setup = (|| -> io::Result<_> {
            let mut output = io::stdout();
            // Like the upstream alternate screen, fullscreen also reports focus
            // changes, so a drag the terminal loses ends there.
            if mode == TerminalMode::Fullscreen {
                execute!(
                    output,
                    EnterAlternateScreen,
                    Clear(ClearType::All),
                    MoveTo(0, 0),
                    EnableFocusChange
                )?;
                capture_mouse(&mut output)?;
            }
            enable_keyboard(&mut output)?;
            keyboard = true;
            execute!(output, EnableBracketedPaste, Hide)?;
            Terminal::new(CrosstermBackend::new(output))
        })();
        match setup {
            Ok(terminal) => Ok(Self {
                terminal,
                mode,
                inline: Inline::default(),
                keyboard,
                active: true,
            }),
            Err(error) => {
                let _ = restore(mode, &mut keyboard);
                Err(error.into())
            }
        }
    }

    pub fn activate_fullscreen(&mut self) -> Result<(), TuiError> {
        let size = self.terminal.size()?;
        self.draw_inline(size.width, size.height, Vec::new())?;
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Fullscreen;
        execute!(output, EnterAlternateScreen, EnableFocusChange, Hide)?;
        capture_mouse(&mut output)?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Leaves fullscreen for the regular layout, keeping raw mode. The main
    /// screen still holds the regular document drawn before fullscreen, if
    /// any, with the cursor below it, so the next inline draw repaints only
    /// what changed since, as the upstream main-screen renderer restores its render
    /// state.
    pub fn activate_regular(&mut self) -> Result<(), TuiError> {
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Regular;
        execute!(
            output,
            DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Hide
        )?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Switches a running chat's layout, as the upstream `switchTuiMode` does. Unlike
    /// [`TerminalGuard::activate_fullscreen`], entering fullscreen leaves the
    /// regular document on the main screen, where returning to the regular
    /// layout, or [`TerminalGuard::finish`], finds it.
    pub fn switch_layout(&mut self, mode: TerminalMode) -> Result<(), TuiError> {
        if mode == self.mode {
            return Ok(());
        }
        if mode == TerminalMode::Regular {
            return self.activate_regular();
        }
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Fullscreen;
        execute!(
            output,
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0),
            EnableFocusChange,
            Hide
        )?;
        capture_mouse(&mut output)?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Draw one fullscreen frame with `draw`, as one synchronized update.
    pub fn draw_synchronized<T>(
        &mut self,
        draw: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<T>,
    ) -> io::Result<T> {
        synchronized(&mut self.terminal, draw)
    }

    /// Draw `lines` in regular mode and return how many of their last rows
    /// are on the screen.
    pub fn draw_inline(
        &mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> Result<usize, TuiError> {
        self.inline
            .draw(&mut io::stdout().lock(), width, height, lines)?;
        Ok(self.inline.on_screen())
    }

    pub fn finish(
        mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> Result<(), TuiError> {
        // `switch_layout` kept a regular document on the main screen. The
        // exit lines replace it there, as the upstream `stopInteractiveTui` returns
        // to the regular layout and renders over its saved state.
        let kept = self.mode == TerminalMode::Fullscreen && !self.inline.previous.is_empty();
        if kept {
            self.activate_regular()?;
        }
        let lines = if self.mode == TerminalMode::Regular {
            if kept || !lines.is_empty() {
                self.draw_inline(width, height, lines)?;
            }
            Vec::new()
        } else {
            lines
        };
        let result = restore(self.mode, &mut self.keyboard);
        self.active = result.is_err();
        result?;
        write_rows(&mut io::stdout().lock(), width, &lines)?;
        Ok(())
    }

    pub fn suspend(&mut self) -> Result<(), TuiError> {
        if self.mode == TerminalMode::Regular {
            let size = self.terminal.size()?;
            self.draw_inline(size.width, size.height, Vec::new())?;
        }
        restore(self.mode, &mut self.keyboard)?;
        self.active = false;
        Ok(())
    }
}

/// The caller releases terminal input and restores the screen before stopping.
/// A background continuation must leave the tty available to the foreground job.
pub(crate) async fn stop_job() -> io::Result<()> {
    use rustix::process::{Signal, getpgrp, getpid, kill_current_process_group, kill_process};
    use tokio::signal::unix::{SignalKind, signal};
    let mut resumed = signal(SignalKind::from_raw(Signal::CONT.as_raw()))?;
    let group = getpgrp();
    let pid = getpid();
    loop {
        // With shell job control, the client leads the foreground job and its
        // external editor belongs to that job too. In embedded PTYs the caller
        // can share our group, so only stop ourselves in that case.
        if group == pid {
            kill_current_process_group(Signal::STOP)?;
        } else {
            kill_process(pid, Signal::STOP)?;
        }
        resumed.recv().await;
        match rustix::termios::tcgetpgrp(io::stdin()) {
            Ok(owner) if owner != group => continue,
            Err(error) if error != rustix::io::Errno::NOTTY => return Err(error.into()),
            _ => return Ok(()),
        }
    }
}

fn write_rows(output: &mut impl Write, width: u16, lines: &[Line<'_>]) -> io::Result<()> {
    queue_rows(output, width, lines)?;
    output.flush()
}

/// Queue `lines`, each followed by a line break, without flushing.
fn queue_rows(output: &mut impl Write, width: u16, lines: &[Line<'_>]) -> io::Result<()> {
    for line in lines {
        write_row(output, width, line)?;
        queue!(output, Print("\r\n"))?;
    }
    Ok(())
}

/// Draw one fullscreen frame with `draw` as one synchronized update
/// (`ESC[?2026h` ... `ESC[?2026l`), as the upstream alternate screen writes
/// each frame, so a terminal that supports it never shows a frame half
/// drawn; others ignore the brackets. The update ends also when `draw`
/// fails, so the terminal does not hold the screen waiting for it.
fn synchronized<W: Write, T>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    draw: impl FnOnce(&mut Terminal<CrosstermBackend<W>>) -> io::Result<T>,
) -> io::Result<T> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = draw(terminal);
    let ended = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    let value = drawn?;
    ended?;
    Ok(value)
}

fn write_row(output: &mut impl Write, width: u16, line: &Line<'_>) -> io::Result<()> {
    let remaining = write_spans(output, usize::from(width), line)?;
    if remaining > 0 {
        queue!(
            output,
            SetAttribute(Attribute::Reset),
            SetStyle(line.style.into_crossterm()),
            Clear(ClearType::UntilNewLine)
        )?;
    }
    queue!(output, SetAttribute(Attribute::Reset))
}

/// A line as the styled text [`write_row`] sends for it in a row of `width` columns, ending with a
/// reset but without the clear to the end of the row, and the columns that text covers. Like the
/// row, it is cut at `width`. `/debug` records rows this way.
pub(crate) fn line_to_ansi(line: &Line<'_>, width: u16) -> (String, usize) {
    let mut bytes = Vec::new();
    let remaining = write_spans(&mut bytes, usize::from(width), line)
        .and_then(|remaining| queue!(bytes, SetAttribute(Attribute::Reset)).map(|()| remaining))
        .expect("writing to memory cannot fail");
    let text = String::from_utf8(bytes).expect("styled text stays UTF-8");
    (text, usize::from(width) - remaining)
}

/// Write a line's spans, each after a reset and its SGR style, up to `width` columns. Returns
/// the columns left over.
fn write_spans(output: &mut impl Write, width: usize, line: &Line<'_>) -> io::Result<usize> {
    let mut remaining = width;
    for span in &line.spans {
        let text = truncate(&span.content, remaining, "");
        remaining -= text.width();
        queue!(
            output,
            SetAttribute(Attribute::Reset),
            SetStyle(line.style.patch(span.style).into_crossterm()),
            Print(text)
        )?;
        if remaining == 0 {
            break;
        }
    }
    Ok(remaining)
}

/// Ask the terminal to report the mouse in fullscreen, unless tmux says its own mouse support
/// is off, as Codex leaves the mouse alone there. Crossterm's capture asks for presses, drags
/// and moves in SGR form. A terminal without mouse reporting ignores the request and keeps its
/// own selection.
fn capture_mouse(output: &mut impl Write) -> io::Result<()> {
    let tmux = std::env::var_os("TMUX").filter(|value| !value.is_empty());
    if tmux_allows_mouse(tmux.is_some(), probe_tmux_mouse) {
        execute!(output, EnableMouseCapture)
    } else {
        Ok(())
    }
}

/// Whether to capture the mouse inside tmux, when `inside` it: only a probe that reports
/// `off` says no. A probe that fails or takes too long keeps capture on.
fn tmux_allows_mouse(inside: bool, probe: impl FnOnce() -> Option<String>) -> bool {
    !inside || probe().is_none_or(|mouse| mouse.trim() != "off")
}

/// The session's `mouse` option, read with `tmux display-message` within 100 ms.
fn probe_tmux_mouse() -> Option<String> {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let mut child = Command::new("tmux")
        .args(["display-message", "-p", "#{mouse}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut output = String::new();
    io::Read::read_to_string(&mut child.stdout.take()?, &mut output).ok()?;
    Some(output)
}

fn enable_keyboard(output: &mut impl Write) -> io::Result<()> {
    // Legacy terminals ignore this push. Terminals with CSI-u can report
    // Shift+Ctrl+P distinctly from Ctrl+P without a startup probe.
    execute!(
        output,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
}

fn restore(mode: TerminalMode, keyboard: &mut bool) -> io::Result<()> {
    let raw = disable_raw_mode();
    let mut output = io::stdout();
    let restored_keyboard = if *keyboard {
        execute!(output, PopKeyboardEnhancementFlags).map(|()| *keyboard = false)
    } else {
        Ok(())
    };
    let alternate = if mode == TerminalMode::Fullscreen {
        execute!(
            output,
            DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen
        )
    } else {
        Ok(())
    };
    let screen = execute!(
        output,
        DisableBracketedPaste,
        SetAttribute(Attribute::Reset),
        Show
    );
    raw.and(restored_keyboard).and(alternate).and(screen)
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = restore(self.mode, &mut self.keyboard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_with_its_mouse_off_keeps_the_terminal_selection() {
        let probed = |answer: Option<&str>| {
            let answer = answer.map(str::to_owned);
            move || answer
        };
        assert!(tmux_allows_mouse(false, || panic!("no probe outside tmux")));
        assert!(tmux_allows_mouse(true, probed(Some("on\n"))));
        assert!(!tmux_allows_mouse(true, probed(Some("off\n"))));
        // A probe that fails or times out keeps capture on.
        assert!(tmux_allows_mouse(true, probed(None)));
        assert!(tmux_allows_mouse(true, probed(Some(""))));
    }
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Span,
    };

    #[test]
    fn line_to_ansi_is_the_row_without_the_clear_to_its_end() {
        let line = Line::from(vec![
            Span::styled(
                "ab",
                Style::new()
                    .fg(Color::Indexed(4))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("界"),
        ])
        .style(Style::new().bg(Color::Indexed(1)));
        let (ansi, width) = line_to_ansi(&line, 4);
        assert_eq!(
            ansi,
            "\x1b[0m\x1b[48;5;1m\x1b[38;5;4m\x1b[1mab\x1b[0m\x1b[48;5;1m界\x1b[0m"
        );
        assert_eq!(width, 4);
        // A row exactly as wide as the line sends the same bytes.
        let mut row = Vec::new();
        write_row(&mut row, 4, &line).unwrap();
        assert_eq!(String::from_utf8(row).unwrap(), ansi);
        // A wider row also clears to its end in the line's style.
        assert_eq!(line_to_ansi(&line, 10), (ansi.clone(), 4));
        let mut row = Vec::new();
        write_row(&mut row, 10, &line).unwrap();
        let row = String::from_utf8(row).unwrap();
        assert!(row.starts_with(ansi.strip_suffix("\x1b[0m").unwrap()));
        assert!(row.ends_with("\x1b[0m\x1b[48;5;1m\x1b[K\x1b[0m"));
        // A narrower row is cut as the row is, here before the wide character that would not fit.
        let (cut, width) = line_to_ansi(&line, 3);
        assert_eq!(
            cut,
            "\x1b[0m\x1b[48;5;1m\x1b[38;5;4m\x1b[1mab\x1b[0m\x1b[48;5;1m\x1b[0m"
        );
        assert_eq!(width, 2);
        let mut row = Vec::new();
        write_row(&mut row, 3, &line).unwrap();
        let row = String::from_utf8(row).unwrap();
        assert!(row.starts_with(cut.strip_suffix("\x1b[0m").unwrap()));
        assert!(row.ends_with("\x1b[K\x1b[0m"));
    }

    /// Output kept in memory, which a test reads while the terminal holds it.
    #[derive(Clone, Default)]
    struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        /// What was written since the last call.
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.borrow_mut())).unwrap()
        }
    }

    /// A terminal of `width` x `height` that writes to `output`.
    fn in_memory(output: &Shared, width: u16, height: u16) -> Terminal<CrosstermBackend<Shared>> {
        use ratatui::{TerminalOptions, Viewport, layout::Rect};
        Terminal::with_options(
            CrosstermBackend::new(output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .unwrap()
    }

    #[test]
    fn a_fullscreen_frame_is_one_synchronized_update() {
        let output = Shared::default();
        let mut terminal = in_memory(&output, 12, 3);
        let draw = |text: &'static str| {
            move |terminal: &mut Terminal<CrosstermBackend<Shared>>| {
                terminal
                    .draw(|frame| {
                        frame.buffer_mut().set_string(
                            0,
                            1,
                            text,
                            Style::new().fg(Color::Indexed(2)),
                        );
                    })
                    .map(|_| ())
            }
        };
        let frames = ["frame one", "frame one", "frame two"];
        for (index, text) in frames.into_iter().enumerate() {
            synchronized(&mut terminal, draw(text)).unwrap();
            let sent = output.take();
            assert!(sent.starts_with("\x1b[?2026h"), "{index}: {sent:?}");
            assert!(sent.ends_with("\x1b[?2026l"), "{index}: {sent:?}");
            assert_eq!(sent.matches("\x1b[?2026h").count(), 1, "{sent:?}");
            assert_eq!(sent.matches("\x1b[?2026l").count(), 1, "{sent:?}");
            // The frame's cells are inside the brackets: the first frame's
            // text, nothing for the unchanged one, and the changed cells of
            // the third.
            match index {
                0 => assert!(sent.contains("frame one"), "{sent:?}"),
                1 => assert!(!sent.contains("frame"), "{sent:?}"),
                _ => assert!(sent.contains("two") && !sent.contains("one")),
            }
        }
        // A draw that fails still ends the update, and its error is returned.
        let error = synchronized(&mut terminal, |_| {
            Err::<(), _>(io::Error::other("the terminal went away"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "the terminal went away");
        assert_eq!(output.take(), "\x1b[?2026h\x1b[?2026l");
    }
}
