//! Safe handoff to Gent. No editable field, command text, tool result or
//! reconstructed history can launch the helper or receive the value.
use super::{Action, App, network};
use crate::{palette::role, terminal::gent, transcript::text_rows};
use crossterm::event::{Event, KeyCode, KeyEventKind};
use quip_types::{CommandId, GentSecretDecision, GentSecretReview, SessionId};
use ratatui::text::Line;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

pub(super) enum Check {
    Offer(CommandId),
    Open(CommandId),
}

struct Checked {
    id: CommandId,
    // A failed probe leaves the manual instructions in place and does
    // not repeatedly launch tmux on each animation frame.
    target: Option<Box<gent::Target>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Display {
    Hint,
    Review { open: bool },
}

#[derive(Default)]
pub(super) struct Panel {
    /// Commit the review ID and its available keys only after a
    /// successful, complete frame, even for the small-screen hint.
    pub(super) drawn: Option<(CommandId, Display)>,
    visible: Option<(CommandId, Display)>,
    checked: Option<Checked>,
    requested: Option<CommandId>,
    decided: Option<CommandId>,
    opening: Option<CommandId>,
    interrupted: bool,
    focus_reported: bool,
    // Keep only verified public metadata while Open is in flight. A
    // successful spawn consumes the fallback even if Gent later fails.
    fallback: Option<(SessionId, Box<GentSecretReview>)>,
    probe_failed: bool,
    // Even if a private paste was interrupted halfway through, do not
    // automatically give subsequent input to the editor.
    resume: Option<Resume>,
    // Only a successful terminal handoff has established that the
    // decoder can round-trip a cursor report. A refusal may lack one.
    handed_off: bool,
    confirming: Option<CommandId>,
}

// Independent of the display throttle. A held key or an interrupted
// paste can outlive several redraws on either side of the resume key.
const INPUT_QUIET: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resume {
    // A manual decision can return without an extra key only after
    // the decoder has proved idle and the next frame is visible.
    Closing(Instant),
    AwaitNext,
    Quiet(Instant),
    AwaitFrame,
    Visible,
    Drain(Instant),
    Detach(Instant),
    AwaitEditor,
}

impl Panel {
    pub(super) fn invalidate(&mut self) {
        self.visible = None;
        self.checked = None;
        self.requested = None;
        self.interrupted = true;
        self.confirming = None;
        if self.resume.is_some() {
            self.require_resume();
        }
    }

    pub(super) fn checked_for_focus(&self) -> bool {
        self.checked.is_some()
    }

    pub(super) fn lost_terminal(&mut self) {
        self.focus_reported = false;
        self.invalidate();
    }

    // Neither OS signal may hand private input to a shell, or stop the
    // user's chat instead of cancelling the handoff.
    pub(super) fn intercept_signal(&mut self) -> bool {
        if !self.busy() {
            return false;
        }
        self.invalidate();
        true
    }

    pub(super) fn busy(&self) -> bool {
        self.requested.is_some() || self.opening.is_some() || self.resume.is_some()
    }

    fn target(&self, id: CommandId) -> Option<&gent::Target> {
        self.checked
            .as_ref()
            .filter(|c| c.id == id)?
            .target
            .as_deref()
    }

    pub(super) fn take_target(&mut self, id: CommandId) -> Option<Box<gent::Target>> {
        self.checked.take().filter(|c| c.id == id)?.target
    }

    pub(super) fn reader_paused(&self) -> bool {
        (self.opening.is_some() && self.resume.is_none())
            || matches!(self.resume, Some(Resume::Drain(_) | Resume::Detach(_)))
    }

    pub(super) fn needs_probe(&self) -> bool {
        // A manual review can run on a terminal without cursor replies.
        // After a failed check it needs a separate, freshly decoded Esc.
        // Once the helper had the tty, require positive proof every time.
        matches!(self.resume, Some(Resume::Closing(_)))
            || matches!(self.resume, Some(Resume::Drain(_)))
                && (self.handed_off || !self.probe_failed)
    }

    pub(super) fn handed_off(&mut self, spawned: bool) {
        self.handed_off = true;
        if spawned {
            self.fallback = None;
        }
    }

    pub(super) fn require_resume(&mut self) {
        let at = Instant::now() + INPUT_QUIET;
        self.resume = Some(match self.resume {
            Some(Resume::Closing(_) | Resume::AwaitNext) => Resume::Closing(at),
            _ => Resume::Quiet(at),
        });
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.resume {
            Some(
                Resume::Closing(at) | Resume::Quiet(at) | Resume::Drain(at) | Resume::Detach(at),
            ) if self.opening.is_none() => Some(at),
            _ => None,
        }
    }

    /// The event loop checks the decoder at the *end* of the quiet
    /// interval. A pending event invalidates Esc, even after a redraw.
    /// Return true only for an explicit detach after a failed probe.
    pub(super) fn check_idle(&mut self, now: Instant, idle: bool) -> bool {
        if self.deadline().is_none_or(|at| now < at) {
            return false;
        }
        if !idle {
            if self.needs_probe() {
                self.probe_failed = true;
                self.resume = None;
            }
            self.require_resume();
            return false;
        }
        self.resume = match self.resume {
            Some(Resume::Closing(_)) => Some(Resume::AwaitNext),
            Some(Resume::Quiet(_)) => Some(Resume::AwaitFrame),
            Some(Resume::Drain(_)) => Some(Resume::AwaitEditor),
            Some(Resume::Detach(_)) => return true,
            other => other,
        };
        false
    }

    pub(super) fn frame(&mut self, visible: bool, panel_visible: bool) {
        self.visible = self.drawn.filter(|_| panel_visible);
        if !matches!(self.visible, Some((id, Display::Review { .. })) if self.confirming == Some(id))
        {
            self.confirming = None;
        }
        if let Some(resume) = self.resume {
            self.resume = match resume {
                Resume::Closing(_) | Resume::Quiet(_) | Resume::Drain(_) | Resume::Detach(_) => {
                    Some(resume)
                }
                Resume::AwaitNext | Resume::AwaitEditor if visible => {
                    self.handed_off = false;
                    self.fallback = None;
                    self.probe_failed = false;
                    None
                }
                Resume::AwaitNext | Resume::AwaitEditor => Some(resume),
                _ if panel_visible && self.opening.is_none() => Some(Resume::Visible),
                _ => Some(Resume::AwaitFrame),
            };
        }
    }
}

// A remote daemon can supply the manual instructions. Only interpolate
// canonical public IDs, never a shell fragment or a multi-line label.
fn valid_review(review: &GentSecretReview, now: u64) -> bool {
    let canonical = |s: &str| {
        s.parse::<SessionId>()
            .ok()
            .filter(|id| !id.0.is_nil() && id.to_string() == s)
    };
    let printable = |s: &str| {
        !s.trim().is_empty()
            && !s.chars().any(|c| {
                c.is_control()
                    || matches!(c,
        '\u{061c}'|'\u{200e}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
    };
    canonical(&review.request_id).is_some_and(|id| {
        id.0.get_version_num() == 7
            && id.0.as_bytes()[8] >> 6 == 2
            && id
                .0
                .get_timestamp()
                .is_some_and(|time| time.to_unix().0 + 300 == review.expires_at)
    }) && (1..=360).contains(&review.expires_at.saturating_sub(now))
        && canonical(&review.node_id).is_some()
        && canonical(&review.chat_id).is_some()
        && (1..=(1 << 53) - 1).contains(&review.registration_generation)
        && (1..=48).contains(&review.purpose.len())
        && review
            .purpose
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._/-".contains(&b))
        && review.node_name.len() <= 128
        && printable(&review.node_name)
        && match (&review.recipient, review.authorize) {
            (Some(id), true) => canonical(id).is_some() && *id != review.chat_id,
            (Some(label), false) => label.len() <= 320 && printable(label),
            (None, authorize) => !authorize,
        }
}

impl App {
    fn gent_available(&self) -> Option<&GentSecretReview> {
        let session = self.session.as_ref()?;
        let review = self.mailbox.as_ref()?.gent_secret.as_deref()?;
        (session.parent_id.is_none()
            && !session.archived
            && !self.ephemeral
            && !self.anonymous.active()
            && self.run.as_ref().is_some_and(|run| {
                run.session_id == session.id
                    && run.branch_id == session.active_branch
                    && !run.pause_requested
                    && run.state == quip_types::RunState::Running
            })
            && self.branch.as_ref().is_some_and(|branch| {
                branch.session_id == session.id && branch.id == session.active_branch
            })
            && self.can_open_delayed_dialog()
            && !self.reduction_open()
            && self.agent_panel.focus.is_none()
            && self.focus.is_none()
            && !self.upgrade_required
            && self.connection.is_none()
            && !self.pending
            && self.prompt_in_transit.is_none()
            && !self.restoring_inputs
            && self.pause_restore.is_none()
            && !self.input.edit_external
            && !self.input.suspend
            && !self.attachments.pending_input()
            && !self.settings_pending()
            && !self.chat_settings_pending()
            && !self.fresh.has_first_turn()
            && valid_review(review, self.clock.now_ms() / 1000))
        .then_some(review)
    }

    pub(super) fn gent_uncovered(&self) -> bool {
        self.search.is_none() && self.flashes.is_empty() && !self.copying.in_progress()
    }

    fn local_gent(&self) -> bool {
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reader || self.protected.reserved() {
            return false;
        }
        self.paths.as_ref().is_some_and(|paths| !paths.is_remote())
            && !self.terminal_unfocused
            && self.editor.queued.is_none()
            && self
                .input_queue
                .as_ref()
                .is_none_or(|(_, items)| items.is_empty())
    }

    fn focused_target(&self, id: CommandId) -> bool {
        self.gent
            .target(id)
            .is_some_and(|target| self.gent.focus_reported || target.focused_client())
    }

    /// Inspect the terminal only for a visible local offer and on F10.
    /// The render path itself never starts a subprocess.
    pub(super) fn gent_check(&mut self) -> Option<Check> {
        let requested = self.gent.requested.take();
        let (id, Display::Review { open }) = self.gent.visible? else {
            return None;
        };
        let review = self.gent_available()?;
        if review.id != id || review.authorize || !self.local_gent() || !self.gent_uncovered() {
            return None;
        }
        if open && requested == Some(id) {
            Some(Check::Open(id))
        } else if self.gent.checked.as_ref().is_none_or(|c| c.id != id) {
            Some(Check::Offer(id))
        } else {
            None
        }
    }

    pub(super) fn gent_checked(
        &mut self,
        check: Check,
        target: Option<gent::Target>,
        actions: &mpsc::Sender<Action>,
    ) {
        match check {
            Check::Offer(id) => {
                self.gent.checked = Some(Checked {
                    id,
                    target: target.map(Box::new),
                });
            }
            Check::Open(id) => {
                if self.gent.visible == Some((id, Display::Review { open: true }))
                    && self.focused_target(id)
                    && self.gent.target(id) == target.as_ref()
                    && self
                        .gent_available()
                        .is_some_and(|review| review.id == id && !review.authorize)
                    && self.local_gent()
                    && self.gent_uncovered()
                {
                    self.gent_decide(id, GentSecretDecision::Open, actions);
                    return;
                }
                // Never consume the daemon's one-shot Open on a failed
                // check. The host and manual command remain available.
                self.gent.checked = Some(Checked { id, target: None });
                self.gent.visible = None;
            }
        }
    }

    /// These states own the keyboard even if a different dialog has
    /// arrived. The next ordinary frame can show the deferred dialog.
    pub(super) fn gent_transition(&self, width: u16) -> Option<Vec<Line<'static>>> {
        if self.gent.opening.is_some() {
            return Some(text_rows(
                "Opening Gent… Wait for Gent’s masked prompt before typing.",
                width,
                role("warning"),
            ));
        }
        if matches!(self.gent.resume, Some(Resume::Closing(_))) {
            return Some(text_rows(
                "Waiting for input to stop…",
                width,
                role("accent"),
            ));
        }
        if matches!(
            self.gent.resume,
            Some(Resume::Quiet(_) | Resume::Drain(_) | Resume::Detach(_))
        ) {
            return Some(text_rows(
                "Gent entry ended. Waiting for input to stop…",
                width,
                role("accent"),
            ));
        }
        if matches!(self.gent.resume, Some(Resume::AwaitFrame | Resume::Visible)) {
            let mut rows = Vec::new();
            if let Some((session, review)) = &self.gent.fallback
                && self.session.as_ref().is_some_and(|s| s.id == *session)
                && self.gent.decided == Some(review.id)
                && valid_review(review, self.clock.now_ms() / 1000)
            {
                let manual = format!(
                    "Gent did not open here. If the request is still pending, run this in a separate terminal on {}:\ngent secret enter {}",
                    review.node_name, review.request_id,
                );
                rows.extend(text_rows(&manual, width, role("warning")));
            }
            let hint = if self.gent.probe_failed && self.gent.handed_off {
                "Could not confirm the terminal is ready. Esc to retry · Ctrl+D to detach and discard the draft."
            } else if self.gent.probe_failed {
                "Gent review closed. Esc to resume typing · Ctrl+D to detach and discard the draft."
            } else {
                "Gent entry ended. Check the result in chat. Esc to resume typing."
            };
            rows.extend(text_rows(hint, width, role("accent")));
            return Some(rows);
        }
        None
    }

    pub(super) fn gent_panel(
        &mut self,
        width: u16,
        height: u16,
        start: usize,
    ) -> Option<Vec<Line<'static>>> {
        let request = self.gent_available()?;
        if self.gent.decided == Some(request.id) {
            return None;
        }
        let show_open = !request.authorize && self.local_gent() && self.focused_target(request.id);
        let rule = || Line::styled("─".repeat(usize::from(width)), role("border"));
        let mut lines = vec![rule()];
        let mut line = |text: &str, style| lines.extend(text_rows(text, width, role(style)));
        let host = &request.node_name;
        let chat = &request.chat_id;
        line(&format!("Gent Secrets · {}", request.purpose), "accent");
        line(&format!("Chat {chat} on {host}"), "text");
        if let Some(target) = &request.recipient {
            line(&format!("Send to {target}"), "text");
        }
        line(
            "Gent saves a private file. Tools running as that user can read it.",
            "warning",
        );
        if request.authorize {
            line(
                "Allow this chat to request a secret for that recipient?",
                "text",
            );
            if self.gent.confirming == Some(request.id) {
                line("Enter to confirm this recipient · Esc decline", "accent");
            } else {
                line("F6 authorize request · Esc decline", "accent");
            }
        } else {
            line(&format!("Use another terminal on {host} to run"), "text");
            line(&format!("gent secret enter {}", request.request_id), "text");
            line("Enter the value only at Gent’s masked prompt.", "warning");
            if show_open {
                line("F10 open Gent here · F8 done · Esc skip", "accent");
            } else {
                line("F8 done · Esc skip", "accent");
            }
        }
        lines.push(rule());
        let available = usize::from(height).saturating_sub(usize::from(!self.fullscreen));
        let display = if lines.len() > available || width < 20 {
            lines = text_rows(
                "Enlarge the terminal to review Gent Secrets. Esc to skip.",
                width,
                role("warning"),
            );
            Display::Hint
        } else {
            Display::Review { open: show_open }
        };
        if lines.len() <= available {
            self.gent.drawn = Some((request.id, display));
            self.view.gent_start = Some(start);
        }
        Some(lines)
    }

    pub(super) fn gent_input(&mut self, event: &Event, actions: &mpsc::Sender<Action>) -> bool {
        match event {
            Event::FocusLost => self.gent.lost_terminal(),
            Event::Resize(..) => self.gent.invalidate(),
            Event::FocusGained => self.gent.focus_reported = true,
            _ => return self.gent_action(event, actions),
        }
        false
    }

    fn gent_action(&mut self, event: &Event, actions: &mpsc::Sender<Action>) -> bool {
        use GentSecretDecision::*;
        if self.gent.requested.is_some() {
            if !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release) {
                self.gent.invalidate();
            }
            return true;
        }
        if self.gent.opening.is_some() {
            if !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release) {
                self.gent.interrupted = true;
            }
            return true;
        }
        if let Some(resume) = self.gent.resume {
            if resume == Resume::Visible
                && !self.terminal_unfocused
                && self.gent_uncovered()
                && let Event::Key(key) = event
                && key.kind == KeyEventKind::Press
            {
                use crossterm::event::KeyModifiers;
                let at = Instant::now() + INPUT_QUIET;
                match (key.code, key.modifiers) {
                    (KeyCode::Esc, KeyModifiers::NONE) => {
                        self.gent.resume = Some(Resume::Drain(at))
                    }
                    (KeyCode::Char('d'), KeyModifiers::CONTROL) if self.gent.probe_failed => {
                        self.gent.resume = Some(Resume::Detach(at));
                    }
                    _ => self.gent.require_resume(),
                }
            } else if matches!(event, Event::Paste(_) | Event::Key(_))
                && !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release)
            {
                self.gent.require_resume();
            }
            return true;
        }
        let Some(review) = self.gent_available() else {
            // A revocation can arrive between two frames. Never send keys
            // meant for the old review to the underlying editor.
            return self.gent.visible.is_some();
        };
        if self.gent.decided == Some(review.id) {
            return false;
        }
        let Event::Key(key) = event else {
            return true;
        };
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() || self.terminal_unfocused {
            return true;
        }
        let id = review.id;
        let Some((shown, display)) = self.gent.visible else {
            return true;
        };
        if shown != id || !self.gent_uncovered() {
            return true;
        }
        let decision = match key.code {
            KeyCode::Esc => Skip,
            _ if display == Display::Hint => return true,
            // Some terminals encode held keys as repeated presses. Require
            // a different key following a full frame for this destination.
            KeyCode::F(6) if review.authorize && review.recipient.is_some() => {
                if self.gent.confirming != Some(id) {
                    self.gent.confirming = Some(id);
                    self.gent.visible = None;
                }
                return true;
            }
            KeyCode::Enter if review.authorize && self.gent.confirming == Some(id) => Allow,
            KeyCode::F(8) if !review.authorize => Done,
            KeyCode::F(10)
                if !review.authorize
                    && matches!(display, Display::Review { open: true })
                    && self.focused_target(id)
                    && self.local_gent() =>
            {
                self.gent.requested = Some(id);
                return true;
            }
            _ => return true,
        };
        self.gent_decide(id, decision, actions);
        true
    }

    fn gent_decide(
        &mut self,
        id: CommandId,
        decision: GentSecretDecision,
        actions: &mpsc::Sender<Action>,
    ) {
        let session_id = self.session.as_ref().expect("displayed chat").id;
        if actions
            .try_send(Action::GentDecision {
                session_id,
                review: id,
                decision,
            })
            .is_ok()
        {
            if decision == GentSecretDecision::Open {
                self.gent.fallback = self
                    .gent_available()
                    .filter(|review| review.id == id && !review.authorize)
                    .map(|review| (session_id, Box::new(review.clone())));
            }
            self.gent.decided = Some(id);
            self.gent.visible = None;
            self.gent.interrupted = false;
            self.gent.opening = (decision == GentSecretDecision::Open).then_some(id);
            if self.gent.opening.is_none() {
                // A held Esc or a buffered paste still belongs to this
                // review, even when the next offer arrives immediately.
                self.gent.resume = Some(Resume::Closing(Instant::now() + INPUT_QUIET));
            }
        }
    }

    pub(super) fn gent_can_launch(&self, entry: &network::GentEntry) -> bool {
        let review = &entry.review;
        self.gent.opening == Some(review.id)
            && self.gent_uncovered()
            && !self.gent.interrupted
            && !entry.finished.is_closed()
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.id == entry.session_id)
            && self.gent_available() == Some(review)
            && entry.matches_review()
            && self.local_gent()
            && self.focused_target(review.id)
            && quip_runtime::trusted_gent_launch(&entry.launch).is_some()
    }

    pub(super) fn gent_finished(
        &mut self,
        session_id: SessionId,
        review: CommandId,
        acknowledged: bool,
    ) {
        if self.gent.opening == Some(review) {
            self.gent.opening = None;
            // A refused Open has no GentEntry event. It still needs the
            // same fresh frame and explicit return to the editor.
            self.gent.require_resume();
        }
        if !acknowledged
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.id == session_id)
        {
            self.status =
                "Gent decision unconfirmed. Check the request status before continuing.".into();
        }
    }
}

pub(super) async fn handoff(
    entry: &mut network::GentEntry,
    target: &gent::Target,
    interrupts: &mut super::Signal,
    suspends: &mut super::Signal,
    spawned: &mut bool,
) {
    let Some(verified) = quip_runtime::trusted_gent_launch(&entry.launch) else {
        return;
    };
    // Cancelling the helper future kills and reaps its child before the
    // terminal guard restores the editor. Never turn Ctrl-C into a pause
    // of the running chat or display the helper's output in the timeline.
    tokio::select! {
        biased;
        _ = entry.finished.closed() => {}
        _ = interrupts.recv() => {}
        _ = suspends.recv() => {}
        _ = gent::enter(verified.launch(), target, spawned) => {}
    }
}
