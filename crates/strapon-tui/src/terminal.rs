use crate::TuiError;
use crossterm::{
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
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

pub(crate) struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<io::Stdout>>,
    active: bool,
}

impl TerminalGuard {
    pub fn enter() -> Result<Self, TuiError> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(TuiError::Message(
                "interactive mode requires a terminal; use print mode for piped input/output"
                    .into(),
            ));
        }
        enable_raw_mode()?;
        let setup = (|| -> io::Result<_> {
            let mut output = io::stdout();
            execute!(
                output,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture
            )?;
            Terminal::new(CrosstermBackend::new(output))
        })();
        match setup {
            Ok(terminal) => Ok(Self {
                terminal,
                active: true,
            }),
            Err(error) => {
                let _ = restore();
                Err(error.into())
            }
        }
    }

    pub fn finish(mut self, width: u16, lines: Vec<Line<'static>>) -> Result<(), TuiError> {
        let restored = restore();
        if restored.is_ok() {
            self.active = false;
        }
        restored?;
        if lines.is_empty() {
            return Ok(());
        }
        let mut output = io::stdout().lock();
        for line in lines {
            let mut remaining = usize::from(width);
            for span in line.spans {
                let text = crate::app::render::truncate(&span.content, remaining, "");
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
            queue!(
                output,
                SetAttribute(Attribute::Reset),
                SetStyle(line.style.into_crossterm()),
                Clear(ClearType::UntilNewLine),
                SetAttribute(Attribute::Reset),
                Print("\r\n")
            )?;
        }
        output.flush()?;
        Ok(())
    }
}

fn restore() -> io::Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(
        io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        SetAttribute(Attribute::Reset),
        crossterm::cursor::Show
    );
    raw.and(screen)
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = restore();
        }
    }
}
