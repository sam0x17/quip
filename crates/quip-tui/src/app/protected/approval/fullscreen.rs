//! Use the running client's exclusive foreground reader and renderer.
//! The dashboard, transcript and shortcuts stay out of the approval.
use super::*;
use crate::terminal::TerminalGuard;
use quip_types::secret_use::Review as Request;
use std::{
    io::{self, Write},
    os::fd::AsFd,
};

use crate::app::protected::keys::Keys;

fn draw(
    app: &mut App,
    terminal: &mut TerminalGuard,
    size: (u16, u16),
    lines: &[String],
    progress: usize,
) -> Result<(), Rejected> {
    let mut rows = lines.to_vec();
    rows.push(format!("Keys {progress}/6"));
    app.protected.review = Some(rows);
    if !app.approval_visible(size.0, size.1) {
        return Err(Rejected);
    }
    terminal
        .draw_synchronized(|terminal| {
            terminal
                .backend_mut()
                .write_all(app.take_image_commands().as_bytes())?;
            let frame = terminal.draw(|frame| app.draw(frame))?;
            if (frame.area.width, frame.area.height) != size {
                return Ok(false);
            }
            Ok(app.protected.review().is_some_and(|rows| {
                rows.iter().enumerate().all(|(y, row)| {
                    row.bytes()
                        .enumerate()
                        .all(|(x, b)| frame.buffer[(x as u16, y as u16)].symbol().as_bytes() == [b])
                })
            }))
        })
        .map_err(|_| Rejected)?
        .then_some(())
        .ok_or(Rejected)
}

impl Source {
    pub(in crate::app::protected) async fn confirm(
        &mut self,
        app: &mut App,
        terminal: &mut TerminalGuard,
        review: Review,
        request: &Request,
        mut watch: crate::app::protected::Watch<'_>,
    ) -> Result<Consent, Rejected> {
        if !app.fullscreen
            || self.bind_before_delivery(app)
            || self.pending.is_some()
            || !self.can_capture()
            || app.protected.review.is_some()
            || app.protected.feedback.is_some()
            || (app.protected.field.live() && app.protected.revision != app.editor.revision)
            || !app.requester(request)
            || !self
                .target
                .destination
                .root
                .is_some_and(|(s, b)| review.belongs_to(s, b))
        {
            return Err(Rejected);
        }
        let size = self.size().map_err(|_| Rejected)?.ok_or(Rejected)?;
        if usize::from(size.0) * usize::from(size.1) > 1_048_576 {
            return Err(Rejected);
        }
        let output = io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| Rejected)?;
        let _keys = Keys::push()?;
        app.hide_terminal_notice();
        app.release_images();
        let mut lines = Vec::new();
        let view = ReviewView {
            width: size.0.into(),
            height: size.1.into(),
            changed: Default::default(),
        };
        let mut prompt = review
            .present(&mut self.input, &output, &mut self.focus, view, |rows| {
                lines = rows.to_vec();
                draw(app, terminal, size, rows, 0)
            })
            .await?;
        for count in 1..=7 {
            let decision = loop {
                tokio::select! {
                    biased;
                    update = watch.next(app) => update?,
                    key = prompt.advance() => break key?,
                }
            };
            let current = Target::at(app);
            if app.watch_permissions()
                || !app.requester(request)
                || !app.fullscreen
                || current.destination != self.target.destination
                || !current.keys.same_generation(&self.target.keys)
                || current.editor != self.target.editor
                || current.revision != self.target.revision
                || current.cursor != self.target.cursor
                || current.selection != self.target.selection
            {
                return Err(Rejected);
            }
            if let Some(consent) = decision {
                return Ok(consent);
            }
            draw(app, terminal, size, &lines, count)?;
            prompt.drained()?;
        }
        Err(Rejected)
    }
}
