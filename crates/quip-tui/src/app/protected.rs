//! Protected input belongs to a single local terminal. No second editor,
//! replay queue or trace of private keystrokes.
use super::{Action, App, Screen, input, schedule::Schedule};
use crate::{
    keymap::{Action as KeyAction, Hints},
    terminal::input::{Feedback, Field, Input, Reading, Syntax},
};
use crossterm::event::{Event, KeyEvent};
use quip_types::{AgentPermissions, BranchId, SessionId};
use std::{
    io,
    ops::Range,
    os::fd::AsFd,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[cfg(test)]
mod approval;
#[cfg(test)]
pub(crate) use approval::ConsentSurface;
mod foreground;
mod keys;
mod live;
pub(in crate::app) use live::{Endpoint, LaunchReview, Transition, Watch};
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::fixture_entry;

const LIFETIME: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Recovery {
    #[default]
    Draining,
    Dismiss,
    Unavailable,
}

#[derive(Default)]
pub(super) struct Composer {
    notice: live::Notice,
    start: Option<Box<live::Start>>,
    #[cfg(test)]
    family: Option<live::Family>,
    #[cfg(test)]
    removed: bool,
    #[cfg(test)]
    chosen: Option<crate::terminal::input::Candidate>,
    painted: bool,
    pub(super) reader: bool,
    // A protected launch never submits via an ordinary worker, including
    // after a rejected offer, a disconnect or a terminal suspension.
    pub(super) native: bool,
    pub(super) focused: bool,
    pub(super) review: Option<Vec<String>>,
    field: Field,
    pub(super) feedback: Option<Feedback>,
    pub(super) recovery: Recovery,
    partial_marker: bool,
    revision: u64,
}

impl Composer {
    pub(super) fn start_native(&mut self) {
        self.native = true;
        self.notice = live::Notice::Waiting;
    }

    pub(super) fn review(&self) -> Option<&[String]> {
        self.review.as_deref()
    }

    pub(super) fn feedback(&self) -> Option<Feedback> {
        self.feedback
    }

    #[cfg(test)]
    pub(super) fn spans(&self) -> Vec<Range<usize>> {
        self.field.spans()
    }

    pub(super) fn decorations(
        &self,
        editor: &crate::editor::Editor,
    ) -> Vec<(Range<usize>, Syntax)> {
        self.field.decorations(editor)
    }

    pub(super) fn reserved(&self) -> bool {
        self.review.is_some() || self.feedback.is_some() || self.field.live()
    }

    pub(super) fn holding(&self) -> bool {
        #[cfg(test)]
        if self.family.is_some() {
            return true;
        }
        self.reserved()
    }
}

impl App {
    fn protected_changed(&mut self, ok: bool) {
        if ok {
            self.protected.revision = self.editor.revision;
            self.input.menu.close();
        } else {
            self.status = "Edit rejected. Select the entire secret to replace it.".into();
        }
    }

    pub(super) fn protected_insert(&mut self, text: &str) -> bool {
        if !self.protected.field.live() {
            return false;
        }
        let ok = self.protected.field.insert(&mut self.editor, text).is_ok();
        self.protected_changed(ok);
        true
    }

    pub(super) fn protected_key(&mut self, key: KeyEvent, action: Option<KeyAction>) -> bool {
        use KeyAction::*;
        if !self.protected.field.live() {
            return false;
        }
        match action {
            None => {
                if let Some(ch) = input::printable(key) {
                    return self.protected_insert(ch.encode_utf8(&mut [0; 4]));
                }
                if input::raw_newline(key) {
                    return self.protected_insert("\n");
                }
                false
            }
            Some(TuiEditorDeleteCharBackward | TuiEditorDeleteCharForward) => {
                let ok = self
                    .protected
                    .field
                    .erase(
                        &mut self.editor,
                        action == Some(TuiEditorDeleteCharBackward),
                    )
                    .is_ok();
                self.protected_changed(ok);
                true
            }
            Some(TuiInputNewLine) => self.protected_insert("\n"),
            Some(TuiEditorUndo | TuiEditorHistoryPrevious | TuiEditorHistoryNext) => {
                self.protected.field.invalidate();
                self.status = "Secret removed. Restored text cannot use it.".into();
                false
            }
            Some(
                TuiEditorCursorLeft
                | TuiEditorCursorRight
                | TuiEditorCursorLineStart
                | TuiEditorCursorLineEnd
                | TuiEditorCursorWordLeft
                | TuiEditorCursorWordRight
                | TuiEditorCursorUp
                | TuiEditorCursorDown
                | TuiEditorPageUp
                | TuiEditorPageDown
                | TuiInputCopy
                | AppMessageCopy
                | AppInterrupt
                | AppClear,
            ) => false,
            Some(_) => {
                self.status = "Review or remove the secret first.".into();
                true
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Destination {
    recipient: &'static str,
    root: Option<(SessionId, BranchId)>,
    profile: Option<(PathBuf, PathBuf, bool)>,
    permissions: Option<AgentPermissions>,
    focused: bool,
    connected: bool,
    compatible: bool,
    chat: bool,
    search: bool,
    modal: bool,
    editable: bool,
}

impl Destination {
    fn at(app: &App, recipient: &'static str) -> Self {
        let root = app
            .session
            .as_ref()
            .zip(app.branch.as_ref())
            .and_then(|(s, b)| {
                (!app.ephemeral
                    && !app.anonymous.active()
                    && !s.archived
                    && s.id == s.root_id
                    && s.parent_id.is_none()
                    && s.id == b.session_id
                    && s.active_branch == b.id)
                    .then_some((s.id, b.id))
            });
        Self {
            recipient,
            root,
            profile: app
                .paths
                .as_ref()
                .map(|p| (p.config.clone(), p.state.clone(), p.is_remote())),
            permissions: app.agent_permissions(),
            focused: !app.terminal_unfocused,
            connected: app.connection.is_none(),
            compatible: !app.upgrade_required,
            chat: app.screen == Screen::Chat,
            search: app.search.is_some(),
            modal: app.dialog_open(),
            editable: app.focus.is_none()
                && app.agent_panel.focus.is_none()
                && !app.restoring_inputs
                && !app.switching
                && !app.attachments.reading
                && !app.input.closing
                && !app.input.suspend
                && !app.input.edit_external,
        }
    }

    fn available(&self) -> bool {
        self.recipient == "chat"
            && self.root.is_some()
            && !matches!(self.profile, Some((_, _, true)))
            && self.focused
            && self.connected
            && self.compatible
            && self.chat
            && !self.search
            && !self.modal
            && self.editable
    }
}

struct Target {
    destination: Destination,
    keys: Hints,
    editor: u64,
    revision: u64,
    cursor: usize,
    selection: Option<Range<usize>>,
}

impl Target {
    fn at(app: &App) -> Self {
        let (editor, recipient) = app.recipient();
        Self {
            destination: Destination::at(app, recipient),
            keys: app.keymap.hints.clone(),
            editor: editor.identity(),
            revision: editor.revision,
            cursor: editor.cursor(),
            selection: editor.selection(),
        }
    }
}

/// The select loop can hold a receipt but never an uncommitted edit.
/// Rebinding drops that edit before the next destination takes input.
struct Receipt(Arc<()>);

pub(super) struct Source {
    live: live::Flow,
    focus: crate::terminal::foreground::Focus,
    awaiting_chat: bool,
    input: Input,
    target: Target,
    generation: u64,
    capture_end: Option<Instant>,
    pending: Option<(Arc<()>, Reading)>,
}

impl Source {
    fn can_capture(&self) -> bool {
        self.focus.verified() && self.target.destination.available() && self.live.can_capture()
    }

    fn new(tty: &impl AsFd, app: &mut App) -> io::Result<Self> {
        app.protected = Composer {
            reader: true,
            native: app.protected.native,
            // Returning from suspension can never resume an old offer.
            notice: if app.protected.native {
                live::Notice::Unavailable
            } else {
                live::Notice::Off
            },
            ..Composer::default()
        };
        Ok(Self {
            live: live::Flow::default(),
            focus: Default::default(),
            awaiting_chat: false,
            input: Input::new(tty)?,
            target: Target::at(app),
            generation: 0,
            capture_end: None,
            pending: None,
        })
    }

    // Calling this after a delivery permits only that delivery's own
    // cursor change and recorded edit. No text comparison grants authority.
    fn bind(&mut self, app: &mut App, ordered: bool) -> bool {
        if app.terminal_unfocused {
            self.focus.lost();
        }
        app.protected.focused = self.focus.verified();
        // A refusal can also arrive from recovery while a terminal event
        // is pending. Only the raw owner can safely drain and dismiss it.
        if std::mem::take(&mut app.public_input.blocked) {
            self.pending = None;
            self.input.cancel();
            self.capture_end = None;
            app.protected.review = None;
            #[cfg(test)]
            {
                app.protected.chosen = None;
            }
            self.live.forget_view();
        }
        let next = Target::at(app);
        let owner_changed = self.target.destination != next.destination
            || app.review_start_stale(&next.destination)
            || (self.live.needs_fullscreen() && !app.fullscreen)
            || !self.target.keys.same_generation(&next.keys);
        let editor_changed = self.target.editor != next.editor;
        let edited = self.target.revision != next.revision;
        let replaced = (editor_changed && !edited)
            || edited
                && (!ordered
                    || (app.protected.field.live() && app.protected.revision != next.revision));
        let cursor_changed =
            self.target.cursor != next.cursor || self.target.selection != next.selection;
        let moved = !ordered && cursor_changed;
        if owner_changed || cursor_changed || editor_changed || edited {
            self.live.forget_view();
            #[cfg(test)]
            {
                app.protected.chosen = None;
            }
            app.protected.painted = false;
        }
        let changed = owner_changed || replaced || moved;
        if owner_changed {
            self.live.disconnect(app);
        }
        if changed {
            self.generation += 1;
            if self.pending.take().is_some() || self.input.feedback().is_some() {
                self.input.cancel();
            }
            if app.protected.field.live() && (owner_changed || replaced) {
                app.protected.field.invalidate();
                app.status = "Secret removed after the input destination changed.".into();
            }
        }
        self.target = next;
        self.refresh(app, Instant::now()) || changed
    }

    fn refresh(&mut self, app: &mut App, now: Instant) -> bool {
        let mut dirty = false;
        #[cfg(test)]
        {
            dirty |= self.live.expire_reserved(app, now);
        }
        if app.protected.review.is_some() && self.input.feedback().is_some() {
            app.protected.review = None;
            dirty = true;
        }
        if self.capture_end.is_some_and(|end| now >= end) {
            self.pending = None;
            self.input.cancel();
        }
        if app
            .protected
            .field
            .next_expiry()
            .is_some_and(|end| now >= end)
        {
            app.protected.field.expire(now);
            #[cfg(test)]
            {
                app.protected.chosen = None;
            }
            app.protected.painted = false;
            app.status = "Secret expired. Enter it again to use it.".into();
            dirty = true;
        }
        let feedback = self.input.feedback();
        if feedback != app.protected.feedback {
            app.protected.feedback = feedback;
            if feedback.is_some_and(|f| !f.blocked()) {
                self.capture_end.get_or_insert(now + LIFETIME);
            } else {
                self.capture_end = None;
            }
            if feedback.is_some() {
                app.input.menu.close();
                app.cancel_early_enter();
            }
            dirty = true;
        }
        if feedback.is_some_and(Feedback::blocked) {
            // The owner requires a drained, focused frame before it can
            // arm dismissal. Never promise an action while it is draining.
            let recovery = if !self.input.discard_drained().unwrap_or(false) {
                Recovery::Draining
            } else if self.can_capture() {
                Recovery::Dismiss
            } else {
                Recovery::Unavailable
            };
            dirty |= app.protected.recovery != recovery;
            app.protected.recovery = recovery;
        }
        dirty |= self.refresh_marker(app);
        dirty
    }

    pub(super) fn deadline(
        &mut self,
        app: &App,
        schedule: &mut Schedule,
        dirty: bool,
        ticking: bool,
    ) -> io::Result<Option<Instant>> {
        let frame =
            schedule.input_deadline(dirty, ticking, Instant::now(), || self.input.ready())?;
        Ok([
            frame,
            self.capture_end,
            app.protected.field.next_expiry(),
            #[cfg(test)]
            self.live.reservation_end(),
        ]
        .into_iter()
        .flatten()
        .min())
    }

    // Call only after successfully flushing this exact App view.
    pub(super) fn displayed(&mut self, app: &mut App, width: u16, height: u16) -> io::Result<bool> {
        self.clear_visible_choice();
        if std::mem::take(&mut self.awaiting_chat) && !self.input.idle()? {
            self.input.cancel();
        }
        if self.bind(app, false) {
            return Ok(true);
        }
        let visible_rows = height.saturating_sub(u16::from(!app.fullscreen));
        if app.terminal_unfocused || self.pending.is_some() || width < 2 || visible_rows == 0 {
            if self.input.feedback().is_some_and(Feedback::blocked) {
                self.input.cancel();
            }
            return Ok(false);
        }
        if app.protected.feedback.is_some_and(Feedback::blocked)
            && app.protected.recovery == Recovery::Draining
        {
            return Ok(false);
        }
        self.input.displayed(
            self.generation,
            self.can_capture(),
            app.recipient().0,
            &app.keymap,
        )?;
        self.mark_visible(app, width, height)?;
        Ok(self.refresh(app, Instant::now()))
    }

    async fn next(&mut self, app: &App) -> io::Result<Receipt> {
        if self.pending.take().is_some() {
            self.input.cancel();
            return Err(io::Error::other("Undelivered terminal input was discarded"));
        }
        let reading = self
            .input
            .next(
                self.generation,
                self.can_capture(),
                app.recipient().0,
                &app.keymap,
            )
            .await?;
        let receipt = Receipt(Arc::new(()));
        self.pending = Some((receipt.0.clone(), reading));
        Ok(receipt)
    }

    fn dispatch(
        &mut self,
        app: &mut App,
        receipt: Receipt,
        actions: &mpsc::Sender<Action>,
        schedule: &mut Schedule,
    ) -> (bool, bool) {
        let previous = app.editor.cursor();
        let now = Instant::now();
        let expired = self.capture_end.is_some_and(|end| now >= end);
        let stale = self.bind_before_delivery(app);
        let Some((_, reading)) = self
            .pending
            .take()
            .filter(|(id, _)| !expired && !stale && Arc::ptr_eq(id, &receipt.0))
        else {
            self.input.cancel();
            self.bind(app, false);
            return (false, true);
        };
        let mut result = (false, false);
        match reading {
            Reading::Redraw => {
                // A fresh dismissal can itself put the display back into
                // Draining before dispatch. Check capture availability here
                // so a space after losing the client cannot reopen the field.
                if !self.can_capture()
                    && self.target.destination.recipient == "chat"
                    && app.protected.feedback.is_some_and(Feedback::blocked)
                    && self.input.feedback().is_none()
                    && self.target.editor == app.editor.identity()
                    && app.editor.text() == "/secret"
                    && app.editor.cursor() == app.editor.text().len()
                    && app.editor.selection().is_none()
                {
                    app.editor.clear();
                    result.1 = true;
                }
            }
            Reading::Blocked => result.1 = true,
            Reading::Event(event) => {
                // Only a report from this reader counts. Replayed App
                // events and focus-like bytes in a paste cannot arm it.
                match &event {
                    Event::FocusLost => self.focus.lost(),
                    Event::FocusGained => self.focus.gained(),
                    _ => {}
                }
                schedule.receive(&event);
                if self.select_request(app, &event) {
                    result.1 = true;
                } else if matches!(event, Event::FocusLost | Event::FocusGained)
                    || self.input.feedback().is_none()
                {
                    result = app.event(event, actions);
                }
            }
            Reading::Insert(text) if self.target.destination.available() => {
                app.insert(&text);
                result.1 = true;
            }
            Reading::Edit(edit) if self.can_capture() => {
                if app
                    .protected
                    .field
                    .apply(&mut app.editor, edit, now + LIFETIME)
                    .is_ok()
                {
                    app.protected_changed(true);
                } else {
                    self.input.cancel();
                }
                result.1 = true;
            }
            Reading::Insert(_) | Reading::Edit(_) => self.input.cancel(),
        }
        if app.protected.field.live() {
            app.protected.field.snap(&mut app.editor, previous);
        }
        result.1 |= self.bind(app, true);
        result
    }

    fn bind_before_delivery(&self, app: &App) -> bool {
        let (editor, recipient) = app.recipient();
        app.public_input.blocked
            || self.target.editor != editor.identity()
            || self.target.revision != editor.revision
            || self.target.cursor != editor.cursor()
            || self.target.selection != editor.selection()
            || !self.target.keys.same_generation(&app.keymap.hints)
            || self.target.destination != Destination::at(app, recipient)
    }
}
