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
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend, prelude::IntoCrossterm, text::Line};
use std::io::{self, IsTerminal, Write};
use unicode_width::UnicodeWidthStr;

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
    previous_inline: Vec<Line<'static>>,
    inline_width: u16,
    keyboard: bool,
    active: bool,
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
            // Like Pi's alternate screen, fullscreen also reports focus
            // changes, so a drag the terminal loses ends there.
            if mode == TerminalMode::Fullscreen {
                execute!(
                    output,
                    EnterAlternateScreen,
                    Clear(ClearType::All),
                    MoveTo(0, 0),
                    EnableMouseCapture,
                    EnableFocusChange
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
                previous_inline: Vec::new(),
                inline_width: 0,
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
        execute!(
            output,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableFocusChange,
            Hide
        )?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    pub fn draw_inline(
        &mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> Result<(), TuiError> {
        let same_width = width == self.inline_width;
        if same_width && lines == self.previous_inline {
            return Ok(());
        }
        let prefix = if same_width {
            self.previous_inline
                .iter()
                .zip(&lines)
                .take_while(|(old, new)| old == new)
                .count()
        } else {
            0
        };
        let maximum_rewind = usize::from(height.saturating_sub(1));
        // For in-place changes (including header animation), repaint only
        // changed visible rows. Leave the shell cursor below the document.
        if same_width && self.previous_inline.len() == lines.len() {
            let mut output = io::stdout().lock();
            let start = prefix.max(lines.len().saturating_sub(maximum_rewind));
            for (index, line) in lines.iter().enumerate().skip(start) {
                if self.previous_inline[index] != *line {
                    let distance = (lines.len() - index) as u16;
                    queue!(output, MoveUp(distance), MoveToColumn(0))?;
                    write_row(&mut output, width, line)?;
                    queue!(output, MoveToColumn(0), MoveDown(distance))?;
                }
            }
            output.flush()?;
            self.previous_inline = lines;
            return Ok(());
        }
        let rewind = (self.previous_inline.len() - prefix).min(maximum_rewind);
        let from = (self.previous_inline.len() - rewind).min(lines.len());
        let mut output = io::stdout().lock();
        if rewind > 0 {
            queue!(output, MoveUp(rewind as u16))?;
        }
        queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
        write_rows(&mut output, width, &lines[from..])?;
        self.previous_inline = lines;
        self.inline_width = width;
        Ok(())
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
}
