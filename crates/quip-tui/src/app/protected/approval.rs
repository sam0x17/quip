//! Exclusive terminal confirmation. The same input owner retains every
//! partial key when an unrelated task wins a select iteration.
use super::{App, Source, Target};
use crate::terminal::input::{Consent, Prompt, Rejected, Review, ReviewView};
use crossterm::{
    cursor::{Hide, MoveTo},
    event::{KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags},
    execute,
    terminal::{Clear, ClearType},
};
use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};
use std::{fs::File, os::fd::OwnedFd};

pub(super) mod fullscreen;

struct Screen<'a> {
    app: &'a mut App,
    surface: ConsentSurface,
}

/// A short-lived full-screen display for a single consent decision. The
/// reader checks the foreground tty and dimensions before and after draw.
/// This object never takes ownership of the editor or its private values.
pub(crate) struct ConsentSurface {
    output: File,
    terminal: Option<Terminal<CrosstermBackend<File>>>,
    pushed: bool,
}

impl Screen<'_> {
    fn draw(&mut self, rows: &[String], width: u16, height: u16) -> Result<(), Rejected> {
        self.app.protected.review = Some(rows.to_vec());
        if !self.app.approval_visible(width, height) {
            return Err(Rejected);
        }
        self.surface
            .render(rows, width, height, |frame| self.app.draw(frame))
    }

    fn close(&mut self) -> Result<(), Rejected> {
        self.app.protected.review = None;
        self.surface.close()
    }
}

impl ConsentSurface {
    pub(crate) fn new(output: &OwnedFd) -> Result<Self, Rejected> {
        Ok(Self {
            output: File::from(output.try_clone().map_err(|_| Rejected)?),
            terminal: None,
            pushed: false,
        })
    }

    pub(crate) fn draw(
        &mut self,
        rows: &[String],
        width: u16,
        height: u16,
    ) -> Result<(), Rejected> {
        self.render(rows, width, height, |frame| {
            App::paint_approval(frame, rows)
        })
    }

    fn render(
        &mut self,
        rows: &[String],
        width: u16,
        height: u16,
        paint: impl FnOnce(&mut ratatui::Frame),
    ) -> Result<(), Rejected> {
        if self.pushed
            || !App::approval_fits(rows, width, height)
            || usize::from(width) * usize::from(height) > 1_048_576
        {
            return Err(Rejected);
        }
        let terminal = &mut self.output;
        execute!(
            terminal,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        )
        .map_err(|_| Rejected)?;
        self.pushed = true;
        execute!(terminal, Hide, Clear(ClearType::All), MoveTo(0, 0)).map_err(|_| Rejected)?;
        let mut surface = Terminal::with_options(
            CrosstermBackend::new(terminal.try_clone().map_err(|_| Rejected)?),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .map_err(|_| Rejected)?;
        let frame = surface.draw(paint).map_err(|_| Rejected)?;
        for (y, row) in rows.iter().enumerate() {
            if row
                .as_bytes()
                .iter()
                .enumerate()
                .any(|(x, b)| frame.buffer[(x as u16, y as u16)].symbol().as_bytes() != [*b])
            {
                return Err(Rejected);
            }
        }
        self.terminal = Some(surface);
        Ok(())
    }
}

impl Drop for Screen<'_> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Drop for ConsentSurface {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl ConsentSurface {
    pub(crate) fn close(&mut self) -> Result<(), Rejected> {
        self.terminal = None;
        if std::mem::take(&mut self.pushed) {
            execute!(
                &mut self.output,
                PopKeyboardEnhancementFlags,
                Clear(ClearType::All),
                MoveTo(0, 0),
                Hide
            )
            .map_err(|_| Rejected)?;
        }
        Ok(())
    }
}

pub(super) struct Approval<'a> {
    prompt: Prompt<'a>,
    screen: Screen<'a>,
    target: &'a Target,
}

impl Source {
    pub(super) async fn approve<'a>(
        &'a mut self,
        app: &'a mut App,
        output: &'a OwnedFd,
        review: Review,
        view: ReviewView,
    ) -> Result<Approval<'a>, Rejected> {
        if self.bind(app, false)
            || self.pending.is_some()
            || !app.fullscreen
            || app.protected.reserved()
            || !self.can_capture()
            || !self
                .target
                .destination
                .root
                .is_some_and(|(root, branch)| review.belongs_to(root, branch))
        {
            self.pending = None;
            self.input.cancel();
            return Err(Rejected);
        }
        let width = view.width.try_into().map_err(|_| Rejected)?;
        let height = view.height.try_into().map_err(|_| Rejected)?;
        let mut screen = Screen {
            app,
            surface: ConsentSurface::new(output)?,
        };
        let prompt = review
            .present(&mut self.input, output, &mut self.focus, view, |rows| {
                screen.draw(rows, width, height)
            })
            .await?;
        Ok(Approval {
            prompt,
            screen,
            target: &self.target,
        })
    }
}

impl Approval<'_> {
    pub(super) async fn advance(&mut self) -> Result<Option<Consent>, Rejected> {
        let current = Target::at(self.screen.app);
        if !self.screen.app.fullscreen
            || !self.screen.surface.pushed
            || current.destination != self.target.destination
            || !current.keys.same_generation(&self.target.keys)
            || current.editor != self.target.editor
            || current.revision != self.target.revision
            || current.cursor != self.target.cursor
            || current.selection != self.target.selection
        {
            self.prompt.cancel();
            return Err(Rejected);
        }
        let step = self.prompt.advance().await;
        if !matches!(step, Ok(None)) && self.screen.close().is_err() {
            self.prompt.cancel();
            return Err(Rejected);
        }
        step
    }
}
