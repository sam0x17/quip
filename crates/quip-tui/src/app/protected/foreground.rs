//! The raw terminal owns incomplete input across every select branch.
//! Notification carries no payload. Only the selected branch may deliver
//! an edit, using the App's current target before yielding again.
use super::*;
use std::{future::poll_fn, task::Poll};

impl Source {
    #[cfg(test)]
    pub(super) fn fixture_focus(&mut self, app: &mut App) {
        self.focus = crate::terminal::foreground::Focus::synthetic();
        app.protected.focused = true;
    }

    /// Called on the selected branch, never in the draw loop or a read
    /// that could be dropped. A failed check retires all bound state.
    pub(super) async fn check_focus(&mut self, app: &mut App) -> bool {
        let was_verified = self.focus.verified();
        let valid = !app.terminal_unfocused && self.focus.refresh_display(&self.input).await;
        app.protected.focused = valid;
        if !valid {
            self.focus.lost();
            if was_verified {
                self.unavailable(app);
            }
        }
        valid
    }

    // The final socket poll can outlive the prompt. A queued focus
    // report or a lost primary must disarm consent before execution.
    pub(super) async fn consent_ready(&mut self, app: &mut App) -> bool {
        if self.focus.verified() && !self.check_focus(app).await {
            return false;
        }
        if self.can_capture() && self.input.idle().unwrap_or(false) {
            return true;
        }
        self.focus.lost();
        app.protected.focused = false;
        self.unavailable(app);
        false
    }

    fn sensitive_delivery(&self, app: &App) -> bool {
        use crossterm::event::KeyCode;
        if !self.focus.verified() || !self.live.observes_focus() {
            return false;
        }
        match self.pending.as_ref().map(|(_, reading)| reading) {
            Some(Reading::Edit(_)) => true,
            Some(Reading::Redraw) => {
                self.can_capture()
                    && self.input.feedback().is_some()
                    && app.protected.feedback.is_none()
            }
            Some(Reading::Event(Event::Key(key))) => {
                matches!(key.code, KeyCode::F(5 | 6 | 8 | 10))
                    || (app.has_review_start() || self.commands_enabled())
                        && app.keymap.matches(KeyAction::TuiInputSubmit, key)
            }
            _ => false,
        }
    }

    pub(in crate::app) fn foreground(app: &mut App) -> io::Result<Self> {
        let source = Self::new(&io::stdin(), app)?;
        source.size()?;
        app.protected.reader = true;
        Ok(source)
    }

    pub(in crate::app) fn size(&self) -> io::Result<Option<(u16, u16)>> {
        self.input.display_size(&io::stdout())
    }

    pub(in crate::app) fn prepare(&mut self, app: &mut App) -> io::Result<bool> {
        let mut dirty = self.bind(app, false);
        dirty |= self.live.offer(app, &self.target);
        if !self.input.bind(
            self.generation,
            self.can_capture(),
            app.recipient().0,
            &app.keymap,
        )? {
            dirty |= self.refresh(app, Instant::now());
        }
        Ok(dirty)
    }

    pub(in crate::app) async fn wait(&mut self) -> io::Result<()> {
        Self::wait_for_input(&mut self.input).await
    }

    pub(super) async fn wait_for_input(input: &mut Input) -> io::Result<()> {
        if input.feedback().is_some_and(Feedback::blocked) {
            // A cancelled Escape may need a redraw with no new bytes.
            // The select loop polls once and then refreshes the recovery cue.
            input.wait_discard().await.map(|_| ())
        } else {
            input.wait().await
        }
    }

    pub(in crate::app) async fn dispatch_ready(
        &mut self,
        app: &mut App,
        actions: &mpsc::Sender<Action>,
        schedule: &mut Schedule,
    ) -> io::Result<(bool, bool)> {
        // Stop at the first pending read. The original owner retains
        // decoder state and any partially consumed paste. The next wait
        // listens for more bytes and the existing Escape deadline.
        let result = {
            let mut next = std::pin::pin!(self.next(app));
            poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx))).await
        };
        match result {
            Poll::Ready(receipt) => {
                let receipt = receipt?;
                if self.sensitive_delivery(app) && !self.check_focus(app).await {
                    return Ok((false, true));
                }
                let (exit, dirty) = self.dispatch(app, receipt, actions, schedule);
                Ok((exit, dirty || self.input.needs_redraw()))
            }
            Poll::Pending => Ok((
                false,
                self.refresh(app, Instant::now()) || self.input.needs_redraw(),
            )),
        }
    }

    pub(in crate::app) fn can_release(&mut self, app: &mut App) -> io::Result<bool> {
        if self.live.occupied()
            || self.pending.is_some()
            || self.capture_end.is_some()
            || app.protected.holding()
            || app.attachments.reading
            || app.attachments.paste.is_some()
        {
            return Ok(false);
        }
        self.prepare(app)?;
        Ok(!app.protected.holding() && self.input.idle()?)
    }

    pub(in crate::app) fn interrupt(&mut self, app: &mut App) -> io::Result<bool> {
        if self.can_release(app)? {
            return Ok(false);
        }
        self.live.disconnect(app);
        self.pending = None;
        self.capture_end = None;
        self.input.cancel();
        app.protected.field.invalidate();
        self.refresh(app, Instant::now());
        Ok(true)
    }

    pub(in crate::app) fn withdraw(&mut self, app: &mut App) -> io::Result<()> {
        self.focus.lost();
        self.live.disconnect(app);
        self.pending = None;
        self.capture_end = None;
        app.protected = Composer::default();
        if !self.input.idle()? {
            self.input.cancel();
        }
        Ok(())
    }

    // There is no longer a chat to dispatch into. Only the input owner's
    // fresh dismissal after a complete, drained frame can release the tty.
    pub(in crate::app) async fn drain(
        &mut self,
        app: &App,
        terminal: &mut crate::terminal::TerminalGuard,
        resize: &mut tokio::signal::unix::Signal,
    ) -> Result<(), crate::TuiError> {
        use crate::TerminalMode;
        if self.input.idle()? {
            return Ok(());
        }
        terminal.switch_layout(TerminalMode::Fullscreen)?;
        self.input.cancel();
        let editor = crate::editor::Editor::new();
        loop {
            let Some(size) = self.size()? else {
                self.input.cancel();
                if resize.recv().await.is_none() {
                    return Err(io::Error::other("Window notification channel closed").into());
                }
                continue;
            };
            let drained = self.input.discard_drained()?;
            let cue = if !drained {
                "Discarding pending input…"
            } else if size.0 >= 40 {
                "Pending input discarded. Ctrl+G to exit."
            } else if size.0 >= 6 {
                "Ctrl+G"
            } else {
                "^G"
            };
            terminal.draw_synchronized(|terminal| {
                terminal.draw(|frame| {
                    frame.render_widget(
                        ratatui::text::Line::styled(cue, Feedback::Blocked.border()),
                        frame.area(),
                    );
                })?;
                Ok(())
            })?;
            if self.size()? != Some(size) {
                self.input.cancel();
                continue;
            }
            if drained && size.0 >= 2 {
                self.input
                    .displayed(self.generation, false, &editor, &app.keymap)?;
            }
            tokio::select! {
                result = resize.recv() => {
                    if result.is_none() {
                        return Err(io::Error::other("Window notification channel closed").into());
                    }
                    self.input.cancel();
                    continue;
                }
                ready = self.input.wait_discard() => if !ready? { continue },
            }
            if self.size()? != Some(size) {
                self.input.cancel();
                continue;
            }
            let result = {
                let mut read =
                    std::pin::pin!(
                        self.input
                            .next(self.generation, false, &editor, &app.keymap)
                    );
                poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await
            };
            if let Poll::Ready(delivery) = result {
                if matches!(delivery?, Reading::Redraw) && self.input.idle()? {
                    return Ok(());
                }
                self.input.cancel();
            }
        }
    }
}
