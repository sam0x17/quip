//! One foreground owner, one editor, one confirmation per native turn.
//! The network worker only checks its existing primary. It never receives
//! the draft, the confirmation or a retryable command.
use super::*;
use crate::{
    app::protected::keys::Keys,
    terminal::{
        TerminalGuard,
        input::{CommandDraft, ReviewView},
    },
};
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
};

mod ask;

impl Source {
    pub(in crate::app) fn commands_enabled(&self) -> bool {
        self.live.commands.is_some()
    }

    pub(super) fn commands_attached(&mut self, app: &mut App, client: Box<CommandClient>) {
        if !matches!(app.protected.notice, Notice::Connecting)
            || app.protected.start.is_none()
            || app.review_start_stale(&self.target.destination)
            || !self.input.idle().unwrap_or(false)
        {
            self.unavailable(app);
            return;
        }
        app.protected.start = None;
        self.live.capture = Capture::Attached;
        self.live.commands = Some(client);
        // Keep the loss and disconnect paths armed throughout idle time.
        self.live.flight = Some(Box::pin(std::future::pending()));
        app.protected.notice = Notice::Commands;
        self.live.forget_view();
        app.protected.painted = false;
    }

    pub(super) fn command_key(&mut self, app: &mut App, event: &Event) -> bool {
        let Event::Key(key) = event else { return false };
        if key.code == KeyCode::F(7) && key.modifiers.is_empty() && key.kind == KeyEventKind::Press
        {
            self.live.retire(app);
            app.protected.field.invalidate();
            app.status = "Closed secret access on this connection.".into();
            return true;
        }
        if !app.keymap.matches(KeyAction::TuiInputSubmit, key) || self.input.feedback().is_some() {
            return false;
        }
        // Never fall through to an ordinary send while access is armed.
        let shown = self.live.visible.take();
        // The terminal may encode a held key as fresh presses. A custom
        // submit binding must never open and accept the same offer.
        if matches!(key.code, KeyCode::Char('a' | 'A')) {
            app.status = "Use a submit key other than A to open secret review.".into();
            return true;
        }
        if key.kind == KeyEventKind::Press
            && let Some(shown) = shown
            && self.current_view(app, shown.size).as_ref() == Some(&shown)
            && self.size().ok().flatten() == Some(shown.size)
            && self.input.idle().unwrap_or(false)
            && !app.input.menu.open()
            && app.editor.selection().is_none()
            && !app.editor.text().trim().is_empty()
            && !app.editor.text().trim_start().starts_with(['/', '!'])
            && !crate::terminal::markers::marked(app.editor.text())
            && !app.protected.partial_marker
            && app.attachments.is_empty()
            // A generation request starts with no typed values. It still
            // needs the original command connection and a fresh approval.
            && self.live.commands.is_some()
        {
            self.live.requested = Some(shown);
        } else {
            app.status =
                "Review requires a fresh text prompt and a visible secret access notice.".into();
        }
        true
    }

    pub(in crate::app) fn command_requested(&self) -> bool {
        self.live.requested.is_some()
    }

    pub(in crate::app) async fn confirm_command(
        &mut self,
        app: &mut App,
        terminal: &mut TerminalGuard,
        actions: &mpsc::Sender<Action>,
        watch: Watch<'_>,
    ) {
        let submitting = AtomicBool::new(false);
        let result = self
            .review_command(app, terminal, actions, watch, &submitting)
            .await;
        self.awaiting_chat = true;
        self.live.forget_view();
        app.protected.painted = false;
        match result {
            Ok((peer, run)) => {
                self.live.commands = Some(Box::new(peer));
                app.editor.clear();
                app.protected_changed(true);
                app.scroll.scroll_to_end();
                app.update(Update::Run(Some(run)));
                self.bind(app, true);
            }
            Err(_) => {
                self.unavailable(app);
                app.status = if submitting.load(Ordering::Acquire) {
                    "Secret turn outcome unknown. Check the chat before retrying."
                } else {
                    "Secret turn cancelled. Enter the values again to use them."
                }
                .into();
            }
        }
    }

    async fn review_command(
        &mut self,
        app: &mut App,
        terminal: &mut TerminalGuard,
        actions: &mpsc::Sender<Action>,
        mut watch: Watch<'_>,
        submitting: &AtomicBool,
    ) -> Result<(CommandClient, quip_types::Run), Rejected> {
        let shown = self.live.requested.take().ok_or(Rejected)?;
        if !self.consent_ready(app).await
            || app.watch_permissions()
            || self.current_view(app, shown.size).as_ref() != Some(&shown)
            || self.size().map_err(|_| Rejected)? != Some(shown.size)
            || watch.held.is_some()
        {
            return Err(Rejected);
        }
        let branch = shown.offer.ok_or(Rejected)?.branch;
        let output = io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| Rejected)?;
        let (width, height) = shown.size;
        if usize::from(width) * usize::from(height) > 1_048_576 {
            return Err(Rejected);
        }
        let peer = self.live.commands.take().ok_or(Rejected)?;
        let _keys = Keys::push()?;
        app.hide_terminal_notice();
        app.release_images();
        let images = app.take_image_commands();
        // The exclusive reader owns the original editor until return. The
        // only updates applied here are status samples allowed by Watch.
        let editor = std::mem::take(&mut app.editor);
        let field = std::mem::take(&mut app.protected.field);
        let draft = CommandDraft {
            input: &mut self.input,
            focus: &mut self.focus,
            output: &output,
            view: ReviewView {
                width: width.into(),
                height: height.into(),
                changed: Default::default(),
            },
            branch: &branch,
            editor: &editor,
            field,
        };
        let result = {
            let mut turn = Box::pin(peer.confirm(
                actions,
                draft,
                approval_screen(terminal, images, width, height),
                submitting,
            ));
            loop {
                tokio::select! {
                    biased;
                    update = watch.next(app) => if update.is_err() {
                        break Err(Rejected)
                    },
                    result = &mut turn => break result,
                }
            }
        };
        app.editor = editor;
        result
    }
}

fn approval_screen(
    terminal: &mut TerminalGuard,
    mut images: String,
    width: u16,
    height: u16,
) -> impl FnMut(&[String]) -> Result<(), Rejected> {
    move |rows| {
        if !App::approval_fits(rows, width, height) {
            return Err(Rejected);
        }
        terminal
            .draw_synchronized(|terminal| {
                terminal
                    .backend_mut()
                    .write_all(std::mem::take(&mut images).as_bytes())?;
                // A fullscreen resize clears the display and back buffer.
                // clear() would compete with the protected reader for a cursor report.
                terminal.resize(ratatui::layout::Rect::new(0, 0, width, height))?;
                let frame = terminal.draw(|f| {
                    if (f.area().width, f.area().height) == (width, height) {
                        App::paint_approval(f, rows);
                    }
                })?;
                Ok((frame.area.width, frame.area.height) == (width, height)
                    && rows.iter().enumerate().all(|(y, row)| {
                        row.bytes().enumerate().all(|(x, b)| {
                            frame.buffer[(x as u16, y as u16)].symbol().as_bytes() == [b]
                        })
                    }))
            })
            .map_err(|_| Rejected)?
            .then_some(())
            .ok_or(Rejected)
    }
}
