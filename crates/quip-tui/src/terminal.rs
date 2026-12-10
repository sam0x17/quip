use crate::{TerminalMode, TuiError, app::render::truncate};
use base64::Engine;
use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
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

pub(crate) async fn copy_to_clipboard(text: &str) -> io::Result<()> {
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
                Ok(())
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
    output.flush()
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
    /// Same width and row count: repaint these rows where they stand.
    InPlace(Vec<usize>),
    /// Move up `rewind` rows, clear to the end of the screen and print the
    /// document from row `from`.
    From { rewind: usize, from: usize },
    /// Pi's full render: clear the screen and scrollback, then print the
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
    /// inside the window are rewritten where they stand. As in Pi's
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
            for &index in rows {
                let distance = (lines.len() - index) as u16;
                queue!(output, MoveUp(distance), MoveToColumn(0))?;
                write_row(output, width, &lines[index])?;
                queue!(output, MoveToColumn(0), MoveDown(distance))?;
            }
            output.flush()
        }
        &InlinePlan::From { rewind, from } => {
            if rewind > 0 {
                queue!(output, MoveUp(rewind as u16))?;
            }
            queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
            write_rows(output, width, &lines[from..])
        }
        InlinePlan::Full => {
            // Pi's order: clear the screen, home, then clear the scrollback.
            queue!(
                output,
                BeginSynchronizedUpdate,
                Clear(ClearType::All),
                MoveTo(0, 0),
                Clear(ClearType::Purge)
            )?;
            for line in lines {
                write_row(output, width, line)?;
                queue!(output, Print("\r\n"))?;
            }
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
            if mode == TerminalMode::Fullscreen {
                execute!(
                    output,
                    EnterAlternateScreen,
                    Clear(ClearType::All),
                    MoveTo(0, 0),
                    EnableMouseCapture
                )?;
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
        execute!(output, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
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
        let lines = if self.mode == TerminalMode::Regular {
            if !lines.is_empty() {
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
    for line in lines {
        write_row(output, width, line)?;
        queue!(output, Print("\r\n"))?;
    }
    output.flush()
}

fn write_row(output: &mut impl Write, width: u16, line: &Line<'_>) -> io::Result<()> {
    let mut remaining = usize::from(width);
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

/// Pi 1.8.0 swaps several fullscreen bindings on Windows and WSL, where
/// terminals intercept Ctrl+Shift+F and Ctrl+Shift+Up/Down. WSL shells set
/// one of these variables; services and some terminals only reveal the
/// kernel name, as in Pi's `isWSL`.
pub(crate) fn windows_keybindings() -> bool {
    static WINDOWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WINDOWS.get_or_init(|| {
        cfg!(target_os = "linux")
            && (["WSL_DISTRO_NAME", "WSL_INTEROP", "WSLENV"]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
                || std::fs::read_to_string("/proc/version").is_ok_and(|release| {
                    let release = release.to_ascii_lowercase();
                    release.contains("microsoft") || release.contains("wsl")
                }))
    })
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
        execute!(output, DisableMouseCapture, LeaveAlternateScreen)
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
