//! The private connection, selection and service operation share one
//! lifetime with the foreground reader. The loop never copies a slot or
//! derives a selection from transcript text.
use super::*;
use crate::network::{ReviewBinding, Update};
#[cfg(test)]
use crate::terminal::input::{Candidate, Reservation, ReviewClient, ReviewWaitError, TurnSender};
use crate::terminal::input::{CommandClient, Rejected};
use crossterm::event::{KeyCode, KeyEventKind};
#[cfg(test)]
use quip_types::secret_use::{Review as Request, ReviewPurpose as Purpose, Selection, Status};
use quip_types::{AgentState, RunState, secret_use::Actor};
use tokio_util::sync::CancellationToken;
mod command;
#[cfg(test)]
mod family;
mod start;
#[cfg(test)]
pub(super) use family::Family;
pub(super) use start::Start;
use std::pin::Pin;
#[cfg(test)]
use tokio::io::DuplexStream;
use tokio::signal::unix::Signal;
use tokio::sync::oneshot;

const FINISH_MARKER: &str = "Finish the partial marker or type a space to continue.";

pub(in crate::app) struct Watch<'a> {
    pub(in crate::app) interrupts: &'a mut Signal,
    pub(in crate::app) suspends: &'a mut Signal,
    pub(in crate::app) resize: &'a mut Signal,
    pub(in crate::app) updates: &'a mut mpsc::Receiver<Update>,
    pub(in crate::app) held: &'a mut Option<Option<Update>>,
    pub(in crate::app) settings: &'a mut tokio::time::Interval,
}

impl Watch<'_> {
    // Status samples can arrive more frequently than a person types.
    // Preserve the prompt across those and return any other change to
    // the client loop before accepting another key.
    pub(super) async fn next(&mut self, app: &mut App) -> Result<(), Rejected> {
        if self.held.is_some() {
            return Err(Rejected);
        }
        tokio::select! {
            biased;
            _ = self.interrupts.recv() => Err(Rejected),
            _ = self.suspends.recv() => Err(Rejected),
            _ = self.resize.recv() => Err(Rejected),
            _ = self.settings.tick() => if app.watch_permissions() { Err(Rejected) } else { Ok(()) },
            change = self.updates.recv() => during_review(app, self.held, change),
        }
    }
}

// A poll can sample the session before the last answer commits, then
// read the new head and paint it. The next poll catches up to the same
// node's timestamp. Any change beyond that exact update ends the review.
fn displayed_activity(app: &App, next: &quip_types::Session) -> bool {
    let (Some(current), Some(branch), Some(head)) = (&app.session, &app.branch, app.nodes.last())
    else {
        return false;
    };
    if current.archived
        || current.id != branch.session_id
        || current.active_branch != branch.id
        || head.session_id != current.id
        || head.branch_id != branch.id
        || Some(head.id) != branch.head
        || head.created_at <= current.updated_at
    {
        return false;
    }
    let mut expected = current.clone();
    expected.updated_at = head.created_at;
    *next == expected
}

pub(super) fn during_review(
    app: &mut App,
    held: &mut Option<Option<Update>>,
    change: Option<Update>,
) -> Result<(), Rejected> {
    match change {
        // An obsolete marker from a previous turn carries no state.
        Some(Update::ReviewBoundary(_)) => Ok(()),
        Some(Update::Session(row)) if displayed_activity(app, &row) => {
            app.update_session_metadata(row);
            Ok(())
        }
        Some(update) if app.unchanged_run_trust(&update) => Ok(()),
        Some(update) if app.unchanged_mcp_view(&update) => Ok(()),
        Some(update) if app.mailbox_activity_only(&update) => {
            app.update(update);
            Ok(())
        }
        Some(sample @ Update::ModelLoad { .. }) => {
            app.update(sample);
            Ok(())
        }
        other => {
            *held = Some(other);
            Err(Rejected)
        }
    }
}

impl App {
    pub(super) fn mailbox_activity_only(&self, update: &Update) -> bool {
        let Update::MailboxSummary {
            session_id,
            summary,
        } = update
        else {
            return false;
        };
        if self.session.as_ref().map(|s| s.id) != Some(*session_id) {
            return false;
        }
        let (Some(before), Some(after)) = (&self.mailbox, summary) else {
            return &self.mailbox == summary;
        };
        let mut expected = before.clone();
        for (row, new) in expected.active_agents.iter_mut().zip(&after.active_agents) {
            if row.state == AgentState::Running
                && !matches!(
                    new.phase,
                    Some(
                        quip_types::TurnPhase::Blocked
                            | quip_types::TurnPhase::Paused
                            | quip_types::TurnPhase::Completed
                    )
                )
            {
                row.phase = new.phase;
                row.model_wait_started_at_ms = new.model_wait_started_at_ms;
            }
        }
        &expected == after
    }

    pub(super) fn parent_actor(&self) -> Option<Actor> {
        let session = self.session.as_ref()?;
        let run = self.run.as_ref()?;
        let actor = Actor {
            session: session.id,
            root: session.root_id,
            parent: session.parent_id,
            assignment: 0,
            branch: session.active_branch,
            lease: run.lease(),
        };
        (actor.valid()
            && actor.root == actor.session
            && !session.archived
            && run.session_id == actor.session
            && run.branch_id == actor.branch
            && run.state == RunState::Running
            && !run.pause_requested
            && run.final_response.is_none())
        .then_some(actor)
    }
}

pub(in crate::app) enum Endpoint {
    #[cfg(test)]
    Workflow(DuplexStream),
    Commands,
}

pub(in crate::app) struct LaunchReview {
    pub(in crate::app) root: SessionId,
    pub(in crate::app) branch: BranchId,
    pub(in crate::app) target: Endpoint,
}

#[derive(Default)]
pub(super) enum Notice {
    #[default]
    Off,
    Waiting,
    Commands,
    OptIn(&'static str),
    Connecting,
    Unavailable,
    #[cfg(test)]
    Finished(Status),
    #[cfg(test)]
    Ready,
    #[cfg(test)]
    Asked(Box<Request>),
    #[cfg(test)]
    Selecting,
    #[cfg(test)]
    Checking,
}

#[cfg(test)]
fn result_label(status: Status) -> &'static str {
    match status {
        Status::Passed => "The workflow passed.",
        Status::Failed => "The workflow failed.",
        Status::Running => "The workflow is running.",
        Status::NoRuns => "No workflow runs found.",
        Status::Refused => "The service refused the request.",
        Status::Unavailable => "The service is unavailable.",
        Status::Uncertain => "Outcome unknown. No automatic retry.",
        Status::Offered => "Offer approved. Use requires separate approval.",
    }
}

#[derive(PartialEq, Eq)]
struct Visible {
    offer: Option<start::Offer>,
    revision: u64,
    generation: u64,
    cursor: usize,
    size: (u16, u16),
    #[cfg(test)]
    choices: Choices,
    #[cfg(test)]
    family: Option<family::Action>,
}

#[cfg(test)]
#[derive(PartialEq, Eq)]
struct Choices {
    values: Vec<Candidate>,
    selected: Option<usize>,
}

#[cfg(test)]
impl Choices {
    fn chosen(&self) -> Option<&Candidate> {
        self.values.get(self.selected?)
    }

    fn next(&self) -> Option<Candidate> {
        let index = self.selected.map_or(0, |i| i + 1);
        self.values
            .get(index)
            .or_else(|| self.values.first())
            .cloned()
    }

    fn action(&self) -> String {
        match (self.values.len(), self.selected) {
            (0, _) => "Use /secret".into(),
            (1, Some(index)) => format!("{}   F6 review", self.values[index].label()),
            (_, None) => "F5 choose".into(),
            (count, Some(index)) => format!(
                "Value {}/{count} {}   F5 next   F6 review",
                index + 1,
                self.values[index].label(),
            ),
        }
    }
}

impl Composer {
    pub(in crate::app) fn reset_notice(&mut self) {
        self.painted = false;
    }
}

impl App {
    #[cfg(test)]
    fn review_choices(&self) -> Choices {
        let values = self.protected.field.choices(&self.editor);
        // Only a single reference occupying the entire editor has a
        // direct review shortcut. Otherwise require an explicit pick.
        let selected = if matches!(values.as_slice(), [v] if v.label().len() == self.editor.text().len())
        {
            Some(0)
        } else {
            self.protected
                .chosen
                .as_ref()
                .and_then(|chosen| values.iter().position(|v| v == chosen))
        };
        Choices { values, selected }
    }

    pub(in crate::app) fn review_banner(&self) -> Option<String> {
        match &self.protected.notice {
            Notice::Off => None,
            Notice::Waiting => Some(match self.review_submit_key() {
                Err(reason) if self.protected.native => reason,
                _ if !self.protected.focused => {
                    "Refocus this terminal to verify focus. Wait before entering a secret."
                }
                _ => "Secret review needs an idle saved chat and full permissions. Wait for the offer.",
            }.into()),
            Notice::Commands if self.protected.partial_marker => {
                Some(format!("{FINISH_MARKER}   F7 forget secrets"))
            }
            Notice::Commands => Some(match self.review_submit_key() {
                Ok(key) => {
                    let key = crate::keymap::key::format_key_text(
                        key.raw(), self.keymap.platform().darwin, true,
                    );
                    format!("{key} to review command access.   F7 forget secrets")
                }
                Err(reason) => reason.into(),
            }),
            Notice::OptIn(message) => Some((*message).into()),
            Notice::Connecting => Some(
                "Connecting to secret review. Wait before entering a secret.   F7 cancel".into(),
            ),
            Notice::Unavailable => {
                Some("Secret review unavailable. Reopen the chat to reconnect.".into())
            }
            #[cfg(test)]
            Notice::Finished(status) => Some(format!(
                "Secret review finished. {} Reopen the chat for another use.",
                result_label(*status)
            )),
            #[cfg(test)]
            Notice::Ready if self.protected.partial_marker => {
                let cancel = if self.protected.family.is_some() {
                    "   F7 forget"
                } else {
                    ""
                };
                Some(format!("{FINISH_MARKER}{cancel}"))
            }
            #[cfg(test)]
            Notice::Ready => Some(self.family_banner()),
            #[cfg(test)]
            Notice::Selecting => Some("Checking secret request…   F7 decline".into()),
            #[cfg(test)]
            Notice::Checking => Some("Checking secret request…".into()),
            #[cfg(test)]
            Notice::Asked(r) if self.requester(r) => {
                if self.protected.partial_marker {
                    return Some(format!("{FINISH_MARKER}   F7 decline"));
                }
                if r.purpose != Purpose::Entry {
                    return self.shared_banner(r);
                }
                let action = self.review_choices().action();
                Some(format!(
                    "Secret requested for GitHub Actions {}/{}   {action}   F7 decline",
                    r.repository.owner(),
                    r.repository.name()
                ))
            }
            #[cfg(test)]
            Notice::Asked(_) => None,
        }
    }

    // Require a complete, unclipped banner in the dock. Text in a tool
    // result or the transcript cannot arm a choice.
    pub(in crate::app) fn check_review_banner(
        &mut self,
        buffer: &ratatui::buffer::Buffer,
        start: u16,
    ) {
        match self.protected.notice {
            Notice::OptIn(_) | Notice::Commands => {}
            #[cfg(test)]
            Notice::Asked(_) | Notice::Ready => {}
            _ => return,
        }
        let (Some(banner), Some(editor)) = (self.review_banner(), &self.view.composer) else {
            return;
        };
        // Match the exact padded, wrapped rows immediately above the
        // editor rule. Another copy elsewhere cannot stand in for them.
        let rows = crate::transcript::text_rows(&banner, buffer.area.width, Default::default());
        let Some(top) = editor.area.y.checked_sub(1 + rows.len() as u16) else {
            return;
        };
        self.protected.painted = top >= start
            && !rows.is_empty()
            && rows.iter().enumerate().all(|(i, row)| {
                let text = row.to_string();
                text.len() <= usize::from(buffer.area.width)
                    && text.bytes().enumerate().all(|(x, b)| {
                        buffer[(buffer.area.x + x as u16, top + i as u16)]
                            .symbol()
                            .as_bytes()
                            == [b]
                    })
            });
    }
}

pub(in crate::app) enum Transition {
    CheckFocus,
    #[cfg(test)]
    Expired,
    #[cfg(test)]
    Attached(ReviewClient),
    Commands(Box<CommandClient>),
    #[cfg(test)]
    Ready(ReviewClient),
    #[cfg(test)]
    Finished(ReviewClient, Status),
    #[cfg(test)]
    Awake(ReviewClient),
    #[cfg(test)]
    Resolved(ReviewClient, Box<Selection>),
    #[cfg(test)]
    Published(ReviewClient, Box<Selection>),
    #[cfg(test)]
    Request(ReviewClient, Box<Request>),
    #[cfg(test)]
    Selected(ReviewClient, Box<Request>),
}

type Flight = Pin<Box<dyn Future<Output = Result<Transition, Rejected>> + Send>>;

/// The local chat connection alone never authorizes capture. Only the
/// isolated parser fixture can exercise input without a review attachment.
#[derive(Default)]
enum Capture {
    #[default]
    Disabled,
    #[cfg(test)]
    Fixture,
    Attached,
    #[cfg(test)]
    Sending,
}

// One local FIFO marker per outstanding inspection. A marker creates no
// authority and expires with the attachment.
#[derive(Default, PartialEq, Eq)]
enum Boundary {
    #[default]
    Idle,
    Waiting(quip_types::CommandId),
    Ready,
}

#[derive(Default)]
pub(super) struct Flow {
    capture: Capture,
    commands: Option<Box<CommandClient>>,
    boundary: Boundary,
    requested: Option<Visible>,
    startup: Option<LaunchReview>,
    primary: Option<oneshot::Receiver<ReviewBinding>>,
    bound: Option<Box<ReviewBinding>>,
    lost: Option<CancellationToken>,
    flight: Option<Flight>,
    #[cfg(test)]
    choice: Option<oneshot::Sender<bool>>,
    #[cfg(test)]
    wake: Option<oneshot::Sender<()>>,
    #[cfg(test)]
    reservation: Option<Reservation>,
    visible: Option<Visible>,
    #[cfg(test)]
    selected: Option<Visible>,
    #[cfg(test)]
    using: bool,
}

impl Flow {
    pub(super) fn observes_focus(&self) -> bool {
        self.startup.is_some() || self.lost.is_some() || self.can_capture()
    }

    pub(super) fn can_capture(&self) -> bool {
        #[cfg(test)]
        {
            matches!(self.capture, Capture::Fixture | Capture::Attached)
                && !self
                    .lost
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
        }
        #[cfg(not(test))]
        {
            matches!(self.capture, Capture::Attached)
                && self.commands.is_some()
                && self
                    .lost
                    .as_ref()
                    .is_some_and(|owner| !owner.is_cancelled())
        }
    }

    pub(super) fn needs_fullscreen(&self) -> bool {
        self.flight.is_some()
    }

    pub(super) fn forget_view(&mut self) {
        self.visible = None;
        #[cfg(test)]
        {
            self.selected = None;
        }
    }

    pub(super) fn occupied(&self) -> bool {
        #[cfg(test)]
        if self.choice.is_some()
            || self.using
            || self.selected.is_some()
            || self.reservation.is_some()
        {
            return true;
        }
        self.requested.is_some()
    }

    pub(super) fn disconnect(&mut self, app: &mut App) {
        if self.flight.is_some() {
            self.retire(app);
        }
    }

    fn retire(&mut self, app: &mut App) {
        #[cfg(not(test))]
        {
            app.protected.notice = Notice::Unavailable;
        }
        #[cfg(test)]
        if !matches!(app.protected.notice, Notice::Finished(_)) {
            app.protected.notice = if matches!(self.capture, Capture::Sending) {
                Notice::Finished(Status::Uncertain)
            } else {
                Notice::Unavailable
            };
        }
        *self = Self::default();
        app.protected.start = None;
        #[cfg(test)]
        {
            app.protected.family = None;
            app.protected.chosen = None;
        }
        app.protected.painted = false;
    }

    #[cfg(test)]
    pub(super) fn finish(&mut self, app: &mut App, status: Status) {
        app.protected.notice = Notice::Finished(status);
        self.retire(app);
    }

    #[cfg(test)]
    fn listen(&mut self, app: &mut App, client: ReviewClient) {
        self.capture = Capture::Attached;
        self.sync_family(app, &client);
        let (wake, receive) = oneshot::channel();
        self.wake = Some(wake);
        self.choice = None;
        self.visible = None;
        self.using = false;
        self.selected = None;
        app.protected.notice = Notice::Ready;
        app.protected.chosen = None;
        app.protected.painted = false;
        self.flight = Some(Box::pin(async move {
            let (client, request) = client
                .wait(async {
                    let _ = receive.await;
                })
                .await?;
            Ok(match request {
                Some(request) => Transition::Request(client, Box::new(request)),
                None => Transition::Awake(client),
            })
        }));
    }

    #[cfg(test)]
    fn ask(&mut self, app: &mut App, client: ReviewClient, request: Box<Request>) {
        self.wake = None;
        self.selected = None;
        self.sync_family(app, &client);
        if request.purpose == Purpose::Entry && app.protected.family.is_some() {
            // A concurrent root request cannot appropriate the reserved
            // slot, discard the choice or replace either approval.
            self.using = true;
            self.visible = None;
            app.protected.notice = Notice::Checking;
            self.flight = Some(Box::pin(async move {
                Ok(Transition::Ready(client.decline(&request).await?))
            }));
            return;
        }
        let (send, receive) = oneshot::channel();
        self.choice = Some(send);
        self.visible = None;
        app.protected.painted = false;
        app.protected.notice = Notice::Asked(request.clone());
        app.protected.chosen = None;
        self.flight = Some(Box::pin(async move {
            match client.choose(*request, receive).await {
                Ok((client, Some(request))) => Ok(Transition::Selected(client, Box::new(request))),
                Ok((client, None)) => Ok(Transition::Ready(client)),
                Err(ReviewWaitError::Expired) => Ok(Transition::Expired),
                Err(ReviewWaitError::Rejected) => Err(Rejected),
            }
        }));
    }
}

impl Source {
    #[cfg(test)]
    pub(in crate::app) fn capture_fixture(&mut self) {
        self.live.capture = Capture::Fixture;
        self.focus.request();
    }

    pub(in crate::app) fn launch(&mut self, start: LaunchReview) {
        self.live.startup = Some(start);
        self.focus.request();
    }

    pub(in crate::app) fn expect_binding(&mut self, primary: oneshot::Receiver<ReviewBinding>) {
        self.live.primary = Some(primary);
    }

    pub(in crate::app) async fn activity(
        &mut self,
    ) -> io::Result<Option<Box<Result<Transition, Rejected>>>> {
        // Until the first chat repaint, keys still belong to the
        // approval screen. The flush check discards any late input.
        if self.awaiting_chat {
            return std::future::pending().await;
        }
        let deadline = self.focus.deadline().filter(|_| self.live.observes_focus());
        if let Some(at) = deadline {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(at) => return Ok(Some(Box::new(Ok(Transition::CheckFocus)))),
                ready = self.input_or_review() => return ready,
            }
        }
        self.input_or_review().await
    }

    async fn input_or_review(&mut self) -> io::Result<Option<Box<Result<Transition, Rejected>>>> {
        let Some(flight) = &mut self.live.flight else {
            return self.wait().await.map(|()| None);
        };
        let lost = &self.live.lost;
        tokio::select! {
            biased;
            () = async {
                match lost {
                    Some(lost) => lost.cancelled().await,
                    None => std::future::pending().await,
                }
            } => Ok(Some(Box::new(Err(Rejected)))),
            change = flight => Ok(Some(Box::new(change))),
            event = Self::wait_for_input(&mut self.input) => event.map(|()|None),
        }
    }

    pub(super) fn refresh_marker(&mut self, app: &mut App) -> bool {
        // A public suffix can be the start of the next introducer. In
        // that state declining is safe but transferring the reader isn't.
        let needs_idle =
            matches!(app.protected.notice, Notice::Commands) || app.protected.field.live();
        #[cfg(test)]
        let needs_idle = needs_idle || app.protected.family.is_some();
        let partial = if app.protected.feedback.is_some() || !needs_idle {
            false
        } else if self.input.can_decline().unwrap_or(false) {
            !self.input.idle().unwrap_or(false)
        } else {
            return false;
        };
        if app.protected.partial_marker == partial {
            return false;
        }
        app.protected.partial_marker = partial;
        app.protected.painted = false;
        self.live.visible = None;
        true
    }

    fn current_view(&self, app: &App, size: (u16, u16)) -> Option<Visible> {
        let offer = match &app.protected.notice {
            Notice::Commands
                if self.can_capture()
                    && !app.protected.partial_marker
                    && self.live.commands.is_some()
                    && app.can_start_review(&self.target.destination) =>
            {
                Some(app.review_offer()?)
            }
            Notice::OptIn(message)
                if self.live.can_offer(app, &self.target)
                    && self.live.offer_text() == Some(message) =>
            {
                Some(app.review_offer()?)
            }
            #[cfg(test)]
            Notice::Ready if self.can_capture() && app.family_action().is_some() => None,
            #[cfg(test)]
            Notice::Asked(request) if self.can_capture() && app.requester(request) => None,
            _ => return None,
        };
        if !app.protected.painted
            || !app.fullscreen
            || self.bind_before_delivery(app)
            || self.pending.is_some()
            || self.capture_end.is_some()
            || app.protected.feedback.is_some()
        {
            return None;
        }
        Some(Visible {
            offer,
            revision: app.editor.revision,
            generation: self.generation,
            cursor: app.editor.cursor(),
            size,
            #[cfg(test)]
            choices: app.review_choices(),
            #[cfg(test)]
            family: app.family_action(),
        })
    }

    pub(super) fn mark_visible(&mut self, app: &App, width: u16, height: u16) -> io::Result<()> {
        let drained = if matches!(app.protected.notice, Notice::OptIn(_) | Notice::Commands) {
            self.input.idle()?
        } else {
            #[cfg(test)]
            {
                (self.live.choice.is_some() || self.live.wake.is_some())
                    && self.input.can_decline()?
            }
            #[cfg(not(test))]
            false
        };
        if drained {
            self.live.visible = self.current_view(app, (width, height));
        }
        Ok(())
    }

    pub(super) fn select_request(&mut self, app: &mut App, event: &Event) -> bool {
        if self.commands_enabled() {
            return self.command_key(app, event);
        }
        if matches!(app.protected.notice, Notice::OptIn(_)) {
            return self.opt_in(app, event);
        }
        let Event::Key(key) = event else { return false };
        #[cfg(test)]
        {
            self.cancel_start(app, key) || self.workflow_key(app, key)
        }
        #[cfg(not(test))]
        self.cancel_start(app, key)
    }

    #[cfg(test)]
    fn workflow_key(&mut self, app: &mut App, key: &KeyEvent) -> bool {
        if self.family_key(app, key) {
            return true;
        }
        // The final poll owns the socket even if the user changes their
        // mind. Disarm the choice now, then drain the reply normally.
        if self.live.selected.is_some()
            && key.kind == KeyEventKind::Press
            && (matches!(key.code, KeyCode::F(7) | KeyCode::Esc)
                || app.keymap.matches(KeyAction::AppInterrupt, key))
        {
            self.live.forget_view();
            app.protected.chosen = None;
            app.protected.notice = Notice::Checking;
            app.status = "Secret request declined.".into();
            return true;
        }
        if self.live.choice.is_none() || !matches!(key.code, KeyCode::F(5..=7)) {
            return false;
        }
        let allow = key.code == KeyCode::F(6);
        if key.kind == KeyEventKind::Press
            && key.modifiers.is_empty()
            && let Some(shown) = self.live.visible.take()
            && (!allow || shown.choices.chosen().is_some() || app.shared_request())
            && self.current_view(app, shown.size).as_ref() == Some(&shown)
            && self.size().ok().flatten() == Some(shown.size)
            && self.input.can_decline().unwrap_or(false)
        {
            if (app.protected.partial_marker && key.code != KeyCode::F(7))
                || (allow && !self.input.idle().unwrap_or(false))
            {
                app.status = FINISH_MARKER.into();
                return true;
            }
            if key.code == KeyCode::F(5) {
                if app.shared_request() {
                    return true;
                }
                app.protected.chosen = shown.choices.next();
                app.protected.painted = false;
                return true;
            }
            let Some(sender) = self.live.choice.take() else {
                return true;
            };
            self.live.selected = allow.then_some(shown);
            self.live.using = true;
            app.protected.notice = if allow {
                Notice::Selecting
            } else {
                app.status = "Secret request declined.".into();
                Notice::Checking
            };
            let _ = sender.send(allow);
        }
        true
    }

    pub(in crate::app) async fn transition(
        &mut self,
        change: Result<Transition, Rejected>,
        app: &mut App,
        screen: &mut crate::terminal::TerminalGuard,
        watch: Watch<'_>,
    ) {
        #[cfg(not(test))]
        let _ = (screen, watch);
        if matches!(change, Ok(Transition::CheckFocus)) {
            self.check_focus(app).await;
            return;
        }
        if !self.target.destination.available() || self.bind_before_delivery(app) || !app.fullscreen
        {
            self.live.disconnect(app);
            self.bind(app, false);
            return;
        }
        // A socket reply can arrive long after the user pressed the
        // shortcut. Recheck the original attachment before acting on it.
        let verify = matches!(change, Ok(Transition::Commands(_)));
        #[cfg(test)]
        let verify = verify
            || matches!(
                change,
                Ok(Transition::Attached(_)
                    | Transition::Ready(_)
                    | Transition::Request(..)
                    | Transition::Awake(_)
                    | Transition::Resolved(..)
                    | Transition::Published(..)
                    | Transition::Selected(..))
            );
        if verify {
            if !self.focus.verified() {
                self.unavailable(app);
                return;
            }
            if !self.check_focus(app).await {
                return;
            }
        }
        match change {
            Ok(Transition::CheckFocus) => unreachable!(),
            #[cfg(test)]
            Ok(Transition::Expired) => self.review_expired(app),
            #[cfg(test)]
            Ok(Transition::Attached(client)) => self.attached(app, client),
            Ok(Transition::Commands(client)) => self.commands_attached(app, client),
            #[cfg(test)]
            Ok(Transition::Finished(mut client, status)) => {
                self.live.finish(app, status);
                // The service is spent. Keep the review connection only
                // to reject later requests, including repeated references.
                self.live.flight = Some(Box::pin(async move {
                    loop {
                        let (returned, request) = client.listen().await?;
                        client = returned.decline(&request).await?;
                    }
                }));
            }
            #[cfg(test)]
            Ok(Transition::Awake(client)) => self.awake(app, client),
            #[cfg(test)]
            Ok(Transition::Resolved(client, actors)) => self.resolved(app, client, *actors),
            #[cfg(test)]
            Ok(Transition::Published(client, actors)) => self.published(app, client, *actors),
            #[cfg(test)]
            Ok(Transition::Ready(client)) => self.live.listen(app, client),
            #[cfg(test)]
            Ok(Transition::Request(client, request)) => self.live.ask(app, client, request),
            #[cfg(test)]
            Ok(Transition::Selected(mut client, request)) => {
                app.protected.notice = Notice::Checking;
                if self.live.selected.is_none() {
                    self.live.flight = Some(Box::pin(async move {
                        Ok(Transition::Ready(client.decline(&request).await?))
                    }));
                    return;
                }
                let review = self.take_selection(app, &mut client, &request);
                let decision = match review {
                    Ok(review) => {
                        let mut siblings = std::mem::take(&mut app.protected.field);
                        let answer = self.confirm(app, screen, review, &request, watch);
                        let (outcome, expired) =
                            while_reviewing(&mut siblings, client.until_change(&request, answer))
                                .await;
                        app.protected.field = siblings;
                        if !self.focus.verified() {
                            app.protected.review = None;
                            self.unavailable(app);
                            return;
                        }
                        if expired {
                            app.status = "An unused secret expired during review.".into();
                        }
                        app.protected.review = None;
                        match outcome {
                            Ok((returned, Some(decision))) => {
                                client = returned;
                                decision
                            }
                            Ok((returned, None)) => {
                                self.input.cancel();
                                self.refresh(app, Instant::now());
                                self.live.listen(app, returned);
                                app.status = "Secret request withdrawn.".into();
                                return;
                            }
                            Err(ReviewWaitError::Expired) => {
                                self.review_expired(app);
                                return;
                            }
                            Err(ReviewWaitError::Rejected) => {
                                self.unavailable(app);
                                return;
                            }
                        }
                    }
                    Err(_) => Err(Rejected),
                };
                if decision.is_err() {
                    self.input.cancel();
                    self.refresh(app, Instant::now());
                } else {
                    if !self.consent_ready(app).await {
                        return;
                    }
                    self.awaiting_chat = true;
                    if !matches!(request.purpose, Purpose::Offer(_)) {
                        // A use consumes the one service stream. Only an
                        // offer can return to the same review attachment.
                        self.live.capture = Capture::Sending;
                    }
                }
                self.live.flight = Some(Box::pin(async move {
                    match decision {
                        Ok(consent) => {
                            let (client, status) = client.execute_with_status(consent).await?;
                            if status == Status::Offered {
                                Ok(Transition::Ready(client))
                            } else {
                                Ok(Transition::Finished(client, status))
                            }
                        }
                        Err(_) => Ok(Transition::Ready(client.decline(&request).await?)),
                    }
                }));
            }
            Err(_) => self.unavailable(app),
        }
    }

    // A timed-out poll consumed the attachment. Discard any partial
    // input, but leave unrelated sealed drafts on their own deadlines.
    #[cfg(test)]
    pub(super) fn review_expired(&mut self, app: &mut App) {
        self.live.retire(app);
        self.pending = None;
        self.input.cancel();
        self.refresh(app, Instant::now());
        app.status = "Secret request expired. Reopen the chat to reconnect.".into();
    }

    pub(super) fn unavailable(&mut self, app: &mut App) {
        let discard = self.live.occupied()
            || self.pending.is_some()
            || self.input.feedback().is_some()
            || !self.input.can_decline().unwrap_or(false);
        self.live.retire(app);
        self.pending = None;
        app.protected.field.invalidate();
        if discard {
            self.input.cancel();
        }
        self.refresh(app, Instant::now());
        #[cfg(test)]
        if let Notice::Finished(status) = app.protected.notice {
            app.status = result_label(status).into();
            return;
        }
        app.status = "Secret review is unavailable. No automatic retry.".into();
    }

    #[cfg(test)]
    fn take_selection(
        &mut self,
        app: &mut App,
        client: &mut ReviewClient,
        request: &Request,
    ) -> Result<crate::terminal::input::Review, Rejected> {
        let view = self.live.selected.take().ok_or(Rejected)?;
        if self.size().map_err(|_| Rejected)? != Some(view.size)
            || !app.requester(request)
            || app.family_action() != view.family
            || app.review_choices() != view.choices
            || app.editor.revision != view.revision
            || self.generation != view.generation
            || app.editor.cursor() != view.cursor
            || self.pending.is_some()
            || self.capture_end.is_some()
            || !self.input.idle().map_err(|_| Rejected)?
        {
            return Err(Rejected);
        }
        if request.purpose != Purpose::Entry {
            return client.prepare_shared(request);
        }
        let choice = view.choices.chosen().ok_or(Rejected)?;
        let review = client.prepare(request, &mut app.protected.field, &mut app.editor, choice);
        // A transferred field is consumed even if the adapter cannot
        // accept its format. Keep the remaining draft synchronized.
        if app.editor.revision != view.revision {
            app.protected_changed(true);
            if review.is_err() {
                app.status = "Could not use this secret. GitHub needs a single-line token.".into();
            }
        }
        app.protected.chosen = None;
        self.bind(app, true);
        review
    }
}

// The foreground prompt and the socket can each wait for the other.
// Keep the draft's deadline outside both so even a stalled poll cannot
// extend the lifetime of any unused value.
#[cfg(test)]
pub(super) async fn while_reviewing<T>(
    field: &mut Field,
    operation: impl Future<Output = T>,
) -> (T, bool) {
    tokio::pin!(operation);
    let mut expired = false;
    loop {
        tokio::select! {
            biased;
            () = crate::app::schedule::until(field.next_expiry()) => {
                field.expire(Instant::now());
                expired = true;
            }
            result = &mut operation => return (result, expired),
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn returning_to_a_focused_fullscreen_chat_requires_a_fresh_attachment() {
    for focus_lost in [false, true] {
        let (_writer, tty) = crate::terminal::input::pair().unwrap();
        let mut app = crate::app::tests::attached();
        app.fullscreen = true;
        let mut source = Source::new(&tty, &mut app).unwrap();
        source.fixture_focus(&mut app);
        source.live.capture = Capture::Attached;
        source.live.flight = Some(Box::pin(std::future::pending()));
        assert!(source.can_capture());
        app.terminal_unfocused = focus_lost;
        app.fullscreen = focus_lost;
        assert!(source.bind(&mut app, false));
        app.terminal_unfocused = false;
        app.fullscreen = true;
        source.bind(&mut app, false);
        assert!(!source.can_capture());
        assert!(matches!(app.protected.notice, Notice::Unavailable));
        assert!(source.live.flight.is_none());
    }
}

#[cfg(test)]
#[tokio::test]
async fn losing_the_socket_during_use_never_claims_a_known_outcome() {
    let (_writer, tty) = crate::terminal::input::pair().unwrap();
    let mut app = crate::app::tests::attached();
    let mut source = Source::new(&tty, &mut app).unwrap();
    source.live.capture = Capture::Sending;
    assert!(!source.can_capture());
    source.unavailable(&mut app);
    assert!(!source.can_capture());
    assert!(app.review_banner().unwrap().contains("Outcome unknown"));
    assert!(app.status.contains("No automatic retry"));
}

#[cfg(test)]
#[tokio::test]
async fn decline_or_escape_disarms_a_choice_before_the_final_poll_returns() {
    use crate::terminal::input::pair;
    let (_writer, tty) = pair().unwrap();
    let mut app = crate::app::tests::attached();
    let mut source = Source::new(&tty, &mut app).unwrap();
    for key in [KeyCode::F(7), KeyCode::Esc] {
        source.live.using = true;
        source.live.selected = Some(Visible {
            offer: None,
            revision: app.editor.revision,
            generation: source.generation,
            cursor: app.editor.cursor(),
            size: (100, 20),
            choices: app.review_choices(),
            family: None,
        });
        app.protected.notice = Notice::Selecting;
        assert!(source.select_request(&mut app, &Event::Key(key.into())));
        assert!(source.live.selected.is_none());
        assert!(source.live.occupied());
        assert!(matches!(app.protected.notice, Notice::Checking));
        assert!(app.status.contains("declined"));
    }
}
