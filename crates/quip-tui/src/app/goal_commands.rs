//! Commands are typed controls, never user text. Remember both the goal the
//! operator saw and the step that must finish before dispatching the command.
use super::{App, interrupt::GoalPause};
use crate::{
    goal::{Action as Command, Change},
    network::Action,
};
use quip_types::{Branch, BranchId, GoalId, RunLease, SessionId, TurnPhase};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Queue {
    entries: std::collections::VecDeque<Entry>,
    waiting_for_space: bool,
    waiting_for_settings: bool,
    // The worker owns the command until its receipt. Keep only the kind
    // needed to warn on disconnect, never a second copy of the objective.
    pub(super) in_flight: Option<Mutation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mutation {
    Cancel,
    Other,
}

fn mutation(command: &Command) -> Option<Mutation> {
    match command {
        Command::Help | Command::Status(_) | Command::List(_) => None,
        Command::Change(_, Change::Cancel | Change::StopAfterTool { cancel: true, .. }) => {
            Some(Mutation::Cancel)
        }
        _ => Some(Mutation::Other),
    }
}

struct Entry {
    root: SessionId,
    session: SessionId,
    branch: BranchId,
    command: Command,
    draft: String,
    wait: Option<RunLease>,
    settled_at_entry: Option<u64>,
    starting: bool,
    implicit: bool,
    pausing: bool,
}

impl Entry {
    // Reads and owned stops need not wait for a tool or another edit.
    // A stop for a held goal can itself be waiting on an ordinary turn.
    fn priority(&self) -> u8 {
        match self.command {
            Command::List(_) | Command::Status(_) => 0,
            Command::Change(_, Change::Pause | Change::Cancel | Change::StopAfterTool { .. }) => {
                u8::from(self.wait.is_some())
            }
            _ => 2,
        }
    }

    fn saves_chat(&self) -> bool {
        matches!(self.command, Command::Create(_) | Command::Queue(_))
    }

    fn belongs_to(&self, branch: &Branch) -> bool {
        self.session == branch.session_id && self.branch == branch.id
    }
}

impl Queue {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn has_unsent(&self, kind: Mutation) -> bool {
        self.entries
            .iter()
            .any(|entry| mutation(&entry.command) == Some(kind))
    }

    // Keep a single bound across chats. Taking a command from the
    // displayed branch leaves other chats' pending commands intact.
    fn first_for(&self, branch: &Branch) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.belongs_to(branch))
    }

    fn remove_unsent_goals(&mut self, branch: &Branch) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| {
            !entry.belongs_to(branch)
                || !matches!(
                    entry.command,
                    Command::Create(_) | Command::Queue(_) | Command::CreateAfterChat { .. }
                )
        });
        if self.entries.is_empty() {
            self.waiting_for_space = false;
            self.waiting_for_settings = false;
        }
        before - self.entries.len()
    }

    pub(super) fn forget(&mut self, session: SessionId) {
        self.entries
            .retain(|entry| entry.session != session && entry.root != session);
    }

    // Only older daemons require inference from overlapping history pages.
    // A page can lag a preview and include a result from before Enter.
    pub(super) fn after_tool(&mut self, lease: RunLease) {
        self.advance(lease, None);
    }

    pub(super) fn advance(&mut self, lease: RunLease, count: Option<u64>) {
        for entry in &mut self.entries {
            let reached = match (entry.settled_at_entry, count) {
                (Some(before), Some(now)) => now > before,
                (None, None) => true,
                _ => false,
            };
            if entry.wait == Some(lease) && reached {
                entry.wait = None;
            }
        }
    }

    // Clear pressed during submission belongs to this exact receipt,
    // even if the goal is still waiting for the chat when it arrives.
    pub(super) fn queued(&mut self, branch: &Branch, id: GoalId) {
        for entry in &mut self.entries {
            if entry.belongs_to(branch)
                && entry.starting
                && let Command::Change(target, Change::Cancel) = &mut entry.command
            {
                *target = Some(id);
                entry.implicit = false;
                entry.starting = false;
                entry.wait = None;
            }
        }
    }

    pub(super) fn started(&mut self, branch: &Branch, id: GoalId) {
        for entry in &mut self.entries {
            if entry.belongs_to(branch)
                && entry.starting
                && let Command::Change(target, _) = &mut entry.command
            {
                *target = Some(id);
                entry.starting = false;
            }
        }
    }
}

impl App {
    fn goal_command_branch(&self) -> Option<&Branch> {
        let session = self.session.as_ref()?;
        // A branch switch can report new session metadata before its history.
        self.branch.as_ref().filter(|branch| {
            !session.archived
                && !self.anonymous.lost
                && session.id == branch.session_id
                && session.active_branch == branch.id
        })
    }

    pub(super) fn queued_goal_previews(&self) -> impl Iterator<Item = (&str, bool)> {
        let shown = self.goal_command_branch();
        self.input
            .goal_commands
            .entries
            .iter()
            .filter(move |entry| shown.is_some_and(|branch| entry.belongs_to(branch)))
            .map(|entry| (entry.draft.as_str(), entry.wait.is_some()))
    }

    fn goal_start_pending(&self) -> bool {
        self.pending && matches!(self.input.goal_pause, Some(GoalPause::Starting { .. }))
    }

    pub(super) fn goal_command(
        &mut self,
        actions: &mpsc::Sender<Action>,
        argument: &str,
        text: &str,
    ) -> bool {
        let command = match Command::parse(argument) {
            Ok(command) => command,
            Err(message) => {
                self.status = message.into();
                return false;
            }
        };
        let waiting = self.mailbox.as_ref().and_then(|m| m.waiting_goal);
        // A local start has no daemon ID. Withdraw it before checking a
        // historical card or waiting for a fresh chat's settings to save.
        if matches!(command, Command::Change(None, Change::Cancel))
            && !self.switching
            && self.started_goal.is_none()
            && self.live_goal().is_none()
            && !self.goal_start_pending()
            && let Some(branch) = self.goal_command_branch().cloned()
            && let removed @ 1.. = self.input.goal_commands.remove_unsent_goals(&branch)
        {
            self.status.clear();
            self.notice(if removed == 1 {
                "Removed the unsent goal.".into()
            } else {
                format!("Removed {removed} unsent goals.")
            });
            if waiting.is_none() {
                self.finish_command_input(false);
                return true;
            }
        }
        // A saved chat can show a historical cancellation before its first
        // mailbox read. Keep an unbound clear editable until the user can
        // see the target. Never replay it against a later arrival.
        if matches!(command, Command::Change(None, Change::Cancel))
            && !self.ephemeral
            && !self.switching
            && self.goal_command_branch().is_some()
            && self.displayed_goal_id().is_none()
            && !self.goal_start_pending()
            && self.mailbox.is_none()
        {
            self.status =
                "Checking the goal queue. Draft preserved. Press Enter again when ready.".into();
            return false;
        }
        // The daemon can already have accepted this goal while the
        // current ordinary turn still owns the session. Bind the clear
        // to the displayed ID, never to whichever goal starts next.
        let command = if matches!(command, Command::Change(None, Change::Cancel))
            && self.displayed_goal_id().is_none()
            && let Some(id) = waiting
        {
            Command::Change(Some(id), Change::Cancel)
        } else {
            command
        };
        // A previously cleared goal can be the first card on reconnect.
        // Repeating clear has no receipt and must not target the next goal.
        if let Command::Change(target, Change::Cancel) = &command
            && !self.pending
            && !self.switching
            && self.goal_command_branch().is_some()
            && self.started_goal.is_none()
            && self.goal_loaded
            && let Some(card) = &self.goal
            && card.status == quip_types::GoalStatusKind::Cancelled
            && (target.is_none() || *target == card.id)
        {
            self.status.clear();
            self.notice("Goal already cleared.".into());
            self.finish_command_input(false);
            return true;
        }
        let read_only = mutation(&command).is_none();
        if matches!(command, Command::Help) {
            self.status.clear();
            self.scroll.scroll_to_end();
            self.notice(crate::goal::HELP.into());
        } else if !self.enqueue_goal_command(actions, command, text, read_only) {
            return false;
        }
        self.finish_command_input(!read_only);
        true
    }

    fn enqueue_goal_command(
        &mut self,
        actions: &mpsc::Sender<Action>,
        mut command: Command,
        text: &str,
        read_only: bool,
    ) -> bool {
        // Saving the first goal replaces the temporary chat and branch.
        // Leave later commands editable until the saved chat is ready.
        if !read_only && self.defer_for_first_goal() {
            return false;
        }
        let Some(session) = self.session.as_ref() else {
            self.status = "Open a chat before using /goal.".into();
            return false;
        };
        let Some(branch) = self.goal_command_branch() else {
            self.status = "Waiting for the chat to open. Draft preserved.".into();
            return false;
        };
        if self.switching {
            self.status = "Waiting for the selected chat to open. Draft preserved.".into();
            return false;
        }
        let implicit = matches!(command, Command::Change(None, _));
        let starting = implicit && self.goal_start_pending();
        if let Command::Change(target @ None, _) = &mut command {
            *target = self.displayed_goal_id();
            if target.is_none() && !starting {
                self.status = if self.goal_loaded {
                    "No active goal. Use /goal list to see earlier goals."
                } else {
                    "Waiting for the goal to load. Draft preserved."
                }
                .into();
                return false;
            }
        }
        if let Command::Change(_, Change::Resume(_, seen)) = &mut command {
            *seen = self
                .run
                .as_ref()
                .filter(|r| !r.state.is_terminal())
                .map(quip_types::Run::lease);
        }
        // Ordinary chat steering can keep a turn alive for hours. Hand
        // the objective to the daemon now so it can start at a boundary
        // even if the terminal disconnects or misses the idle transition.
        let busy_chat =
            self.is_working() && self.live_goal().is_none() && self.can_chat(session, branch);
        // Starting more work while this goal runs means queueing it.
        // Waiting for the entire goal here would also trap a later stop.
        if (self.active_goal() || busy_chat)
            && let Command::Create(spec) = command
        {
            command = Command::Queue(spec);
        }
        // Bind this request before it can wait behind another command. Only
        // the daemon can tell whether this pause followed an automatic wake.
        if let Some(run) = &self.run
            && run.state == quip_types::RunState::Paused
            && self.live_goal().is_none()
            && self.can_chat(session, branch)
            && let Command::Create(spec) = command
        {
            command = Command::CreateAfterChat {
                spec,
                lease: run.lease(),
            };
        }
        let send_now = busy_chat && matches!(command, Command::Queue(_))
            // The receipt will bind the clear to the new goal. The
            // previous chat's preview can outlive that handoff.
            || (starting && matches!(command, Command::Change(_, Change::Cancel)))
            || matches!(command, Command::Change(Some(id), Change::Cancel)
                if self.displayed_goal_id() != Some(id));
        let wait = self
            .preview
            .as_ref()
            .filter(|p| {
                !read_only
                    && !send_now
                    && self.is_working()
                    && self.run.as_ref().is_some_and(|run| run.lease() == p.lease)
                    && matches!(
                        p.phase,
                        TurnPhase::Generating
                            | TurnPhase::ExecutingTool
                            | TurnPhase::CountingTokens
                            | TurnPhase::Compacting
                    )
            })
            .map(|p| p.lease);
        let stop = matches!(command, Command::Change(_, Change::Pause | Change::Cancel));
        let mut entry = Entry {
            root: session.root_id,
            session: session.id,
            branch: branch.id,
            command,
            draft: text.into(),
            wait,
            settled_at_entry: self.preview.as_ref().and_then(|p| p.settled_tools),
            starting,
            implicit,
            pausing: false,
        };
        // Submit owned stops to the daemon before the tool returns. A
        // transcript refresh can come too late to prevent a sibling call.
        let owned_stop = stop
            && self.active_goal()
            && matches!(&entry.command,Command::Change(id,_) if *id == self.displayed_goal_id());
        if owned_stop
            && let Some(lease) = wait
            && let Command::Change(_, change) = &mut entry.command
        {
            *change = Change::StopAfterTool {
                lease,
                cancel: matches!(change, Change::Cancel),
            };
            entry.wait = None;
        }
        // Preserve arrival order within each priority, even when several
        // commands arrive while the previous one is awaiting its receipt.
        let queue = &self.input.goal_commands;
        let index = queue
            .entries
            .iter()
            .position(|other| other.belongs_to(branch) && other.priority() > entry.priority())
            .unwrap_or(queue.entries.len());
        if !self.pending
            && queue.first_for(branch).is_none_or(|first| index <= first)
            && entry.wait.is_none()
            && !self.wait_for_turn(&entry)
        {
            return self.dispatch_goal(actions, entry);
        }
        if self.input.goal_commands.entries.len() >= 64 {
            self.status = "The command queue is full. Draft preserved.".into();
            return false;
        }
        self.status.clear();
        self.input.goal_commands.entries.insert(index, entry);
        self.follow_goal_commands(actions);
        true
    }

    fn wait_for_turn(&self, entry: &Entry) -> bool {
        if !self.is_working() {
            return false;
        }
        match entry.command {
            Command::Queue(_) => false,
            Command::Create(_)
            | Command::CreateAfterChat { .. }
            | Command::Change(_, Change::Replace(_)) => true,
            Command::Change(_, Change::Resume(..) | Change::Reopen | Change::Edit(_)) => {
                !self.active_goal()
            }
            _ => false,
        }
    }

    /// Only one command can own the change from a temporary ID to a
    /// saved chat. The dispatcher takes that entry out before sending it.
    pub(super) fn defer_for_first_goal(&mut self) -> bool {
        if self.fresh.id.is_some_and(|id| {
            self.input
                .goal_commands
                .entries
                .iter()
                .any(|entry| entry.session == id && entry.saves_chat())
        }) {
            self.status =
                "Saving the first goal. Draft preserved. Press Enter again when ready.".into();
            return true;
        }
        false
    }

    pub(super) fn goal_commands_need_tick(&self) -> bool {
        let queue = &self.input.goal_commands;
        queue.waiting_for_space
            || (queue.waiting_for_settings && !self.chat_settings_pending())
            || (!self.pending && !self.switching && self.pause_ready_to_retry())
    }

    fn pause_ready_to_retry(&self) -> bool {
        match self.input.goal_pause {
            Some(GoalPause::AfterReceipt(..)) => true,
            Some(GoalPause::BeforeCard(_)) => self.goal_loaded,
            _ => false,
        }
    }

    pub(super) fn retry_goal_commands(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.goal_commands_need_tick() || (actions.capacity() == 0 && !actions.is_closed()) {
            return false;
        }
        if self.pause_ready_to_retry() {
            self.follow_pause(actions);
        }
        self.follow_goal_commands(actions);
        true
    }

    pub(super) fn follow_goal_commands(&mut self, actions: &mpsc::Sender<Action>) {
        self.input.goal_commands.waiting_for_space = false;
        self.input.goal_commands.waiting_for_settings = false;
        if self.pending
            || self.switching
            || self.input.closing
            || matches!(self.input.goal_pause, Some(GoalPause::AfterReceipt(..)))
        {
            return;
        }
        while let Some(index) = self
            .goal_command_branch()
            .and_then(|branch| self.input.goal_commands.first_for(branch))
            && let Some(mut entry) = self.input.goal_commands.entries.remove(index)
        {
            if entry.wait.is_some_and(|lease| {
                self.is_working() && self.run.as_ref().is_some_and(|run| run.lease() == lease)
            }) {
                self.input.goal_commands.entries.insert(index, entry);
                return;
            }
            if entry.implicit && !self.goal_loaded && self.started_goal.is_none() && !entry.starting
            {
                self.input.goal_commands.entries.insert(index, entry);
                return;
            }
            if entry.starting
                || (entry.implicit
                    && matches!(entry.command, Command::Change(target,_) if target.is_none() || target!=self.displayed_goal_id()))
            {
                self.notice(
                    "The selected goal is no longer active. Skipped its queued command.".into(),
                );
                continue;
            }
            // A first save carries over acknowledged preferences only.
            // Keep the accepted objective separate from any newer draft.
            if self.fresh.id == Some(entry.session)
                && entry.saves_chat()
                && self.chat_settings_pending()
            {
                self.input.goal_commands.waiting_for_settings = true;
                self.input.goal_commands.entries.insert(index, entry);
                return;
            }
            // The app is the only producer. If the worker is busy, leave
            // the command in its chat and recheck its target on a draw tick.
            // Once sent, only the worker may resolve the receipt.
            if actions.capacity() == 0 && !actions.is_closed() {
                self.input.goal_commands.waiting_for_space = true;
                self.input.goal_commands.entries.insert(index, entry);
                return;
            }
            // Enter may precede the first run update while a normal
            // prompt is still being acknowledged.
            if self.is_working()
                && self.live_goal().is_none()
                && let (Some(session), Some(branch)) = (&self.session, self.goal_command_branch())
                && self.can_chat(session, branch)
                && let Command::Create(spec) = entry.command
            {
                entry.command = Command::Queue(spec);
            }
            if self.wait_for_turn(&entry) {
                if let Command::Change(Some(id), Change::Replace(_)) = &entry.command
                    && !entry.pausing
                    && self.active_goal()
                    && Some(*id) == self.displayed_goal_id()
                {
                    entry.pausing = self.pause_goal(actions);
                }
                entry.wait = None;
                self.input.goal_commands.entries.insert(index, entry);
                return;
            }
            let draft = entry.draft.clone();
            if !self.dispatch_goal(actions, entry) {
                self.notice(format!("Could not send queued command: {draft}"));
                return;
            }
            // A redundant resume was handled locally. It has no receipt
            // that could otherwise release the next command.
            if self.pending {
                return;
            }
        }
    }

    fn dispatch_goal(&mut self, actions: &mpsc::Sender<Action>, entry: Entry) -> bool {
        if self.active_goal()
            && matches!(&entry.command, Command::Change(target, Change::Resume(..)) if *target == self.displayed_goal_id())
        {
            self.notice("This goal is already running.".into());
            return true;
        }
        let starts = matches!(
            entry.command,
            Command::Create(_)
                | Command::CreateAfterChat { .. }
                | Command::Change(_, Change::Resume(..) | Change::Replace(_) | Change::Reopen)
        ) || (matches!(entry.command, Command::Queue(_))
            && self.live_goal().is_none()
            && self.started_goal.is_none());
        let change = mutation(&entry.command);
        if !self.send(
            actions,
            Action::Goal {
                session_id: entry.session,
                action: entry.command,
                draft: entry.draft,
            },
        ) {
            return false;
        }
        self.input.goal_commands.in_flight = change;
        self.pending = true;
        if starts {
            self.input.goal_pause = Some(GoalPause::Starting { pause: false });
        }
        self.status = "Contacting the goal controller…".into();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        Update,
        tests::{attached, key, running},
    };
    use crossterm::event::{KeyCode, KeyModifiers};
    use quip_types::{
        ActiveAgent, AgentState, GoalCard, GoalStatusKind, MailboxSummary, Run, Session,
        TurnPreview,
    };

    fn attach(session: Session, branch: Branch, run: Option<Run>) -> Update {
        Update::Attached {
            ephemeral: false,
            session: Box::new(session),
            branch,
            nodes: Vec::new(),
            run,
            summaries: Vec::new(),
            names: Default::default(),
        }
    }

    fn card(session_id: SessionId, id: GoalId) -> Update {
        Update::GoalCard {
            session_id,
            goal: Some(GoalCard {
                id: Some(id),
                objective: "First objective".into(),
                status: GoalStatusKind::Running,
                blocked_on: None,
            }),
        }
    }

    fn generating(app: &mut App, tx: &mpsc::Sender<Action>) {
        let run = running(app);
        let lease = run.lease();
        app.update(Update::Run(Some(run)));
        app.update(card(app.session.as_ref().unwrap().id, GoalId::new()));
        app.update(Update::Preview(TurnPreview {
            steerable: true,
            settled_tools: Some(3),
            cache_apart: None,
            lease,
            stream_id: "live".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: String::new(),
            thinking: "working".into(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }));
        app.editor.set_text("/goal edit revise").unwrap();
        assert!(!app.command("/goal edit revise", tx));
        assert!(app.editor.is_empty());
        assert_eq!(
            app.queued_goal_previews().next(),
            Some(("/goal edit revise", true))
        );
    }

    #[test]
    fn a_busy_chat_submits_the_objective_and_can_clear_it_before_or_after_acknowledgement() {
        for timing in [
            "before",
            "during",
            "after",
            "successor",
            "unsent",
            "promoted",
        ] {
            let mut app = attached();
            crate::app::tests::prime_patch_subscription(&mut app);
            let (tx, mut rx) = mpsc::channel(4);
            let session = app.session.as_ref().unwrap().id;
            let run = running(&app);
            let lease = run.lease();
            app.update(Update::Run(Some(run)));
            app.update(Update::GoalCard {
                session_id: session,
                goal: None,
            });
            app.update(Update::Preview(TurnPreview {
                steerable: true,
                settled_tools: Some(0),
                cache_apart: None,
                lease,
                stream_id: "busy".into(),
                revision: 1,
                phase: TurnPhase::ExecutingTool,
                text: String::new(),
                thinking: String::new(),
                tools: vec![],
                usage: Default::default(),
                truncated: false,
                notices: vec![],
                text_offset: 0,
                thinking_offset: 0,
                settings_keys: None,
                summarized_bytes: None,
                prefill: None,
                wait: None,
            }));
            assert!(app.goal_command(&tx, "start the next check", "/goal start the next check"));
            assert!(
                matches!(rx.try_recv(),Ok(Action::Goal{action:Command::Queue(spec), ..}) if spec.objective=="the next check")
            );
            assert!(app.queued_goal_previews().next().is_none());
            if matches!(timing, "before" | "promoted") {
                assert!(app.goal_command(&tx, "clear", "/goal clear"));
                assert!(rx.try_recv().is_err());
            }
            let id = GoalId::new();
            if timing == "promoted" {
                app.worker_update(card(session, id), &tx);
                app.worker_update(Update::GoalStarted(session, id), &tx);
                assert!(rx.try_recv().is_err());
                app.worker_update(Update::GoalNotice("Started".into()), &tx);
                assert!(matches!(rx.try_recv(),
                    Ok(Action::Goal { action: Command::Change(Some(target), Change::Cancel), .. }) if target == id
                ));
                assert!(rx.try_recv().is_err());
                assert!(app.queued_goal_previews().next().is_none());
                continue;
            }
            app.update(Update::MailboxSummary {
                session_id: session,
                summary: Some(Box::new(MailboxSummary {
                    waiting_goal: Some(id),
                    ..Default::default()
                })),
            });
            if timing == "during" {
                assert!(app.goal_command(&tx, "clear", "/goal clear"));
                assert!(rx.try_recv().is_err());
            }
            app.worker_update(Update::GoalQueued(session, id, "Queued".into()), &tx);
            match timing {
                "after" => assert!(app.goal_command(&tx, "cancel", "/goal cancel")),
                "successor" => {
                    assert!(app.goal_command(&tx, "later", "/goal later"));
                    assert!(matches!(
                        rx.try_recv(),
                        Ok(Action::Goal {
                            action: Command::Queue(_),
                            ..
                        })
                    ));
                    assert!(app.goal_command(&tx, "clear", "/goal clear"));
                    app.worker_update(
                        Update::GoalQueued(session, GoalId::new(), "Queued".into()),
                        &tx,
                    );
                }
                "unsent" => {
                    app.pending = true;
                    assert!(app.goal_command(&tx, "later", "/goal later"));
                    assert!(app.goal_command(&tx, "clear", "/goal clear"));
                    app.worker_update(Update::GoalNotice("Ready".into()), &tx);
                }
                _ => {}
            }
            assert!(
                matches!(rx.try_recv(),Ok(Action::Goal{action:Command::Change(Some(target),Change::Cancel),..}) if target==id)
            );
            assert!(rx.try_recv().is_err());
            assert!(app.queued_goal_previews().next().is_none());
            assert!(app.is_working());
        }
    }

    #[test]
    fn detach_distinguishes_a_local_clear_from_one_awaiting_its_receipt() {
        let mut app = attached();
        crate::app::tests::prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(4);
        let session_id = app.session.as_ref().unwrap().id;
        app.update(Update::Run(Some(running(&app))));
        app.update(Update::GoalCard {
            session_id,
            goal: None,
        });
        assert!(app.goal_command(
            &tx,
            "queue private-objective",
            "/goal queue private-objective"
        ));
        assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
        assert!(app.goal_command(&tx, "clear", "/goal clear"));
        assert!(app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx));
        assert!(rx.try_recv().is_err());
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("Goal change unconfirmed"));
        assert!(warning.contains("goal cancellation was not sent"));
        assert!(!warning.contains("private-objective"));
        for fullscreen in [false, true] {
            app.fullscreen = fullscreen;
            let lines = app.exit_document(100, 32);
            assert_eq!(
                lines.last().unwrap().to_string(),
                format!("quip resume {session_id}")
            );
            assert!(lines.iter().all(|line| {
                let text = line.to_string();
                !text.contains("/goal clear") && !text.contains("private-objective")
            }));
        }

        let id = GoalId::new();
        app.worker_update(Update::GoalQueued(session_id, id, "Queued".into()), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal { action: Command::Change(Some(target), Change::Cancel), .. }) if target == id
        ));
        app.worker_update(Update::Status("Reconnecting…".into()), &tx);
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("Goal cancellation unconfirmed"));
        assert!(!warning.contains("not sent") && !warning.contains("Goal change unconfirmed"));
        app.worker_update(Update::GoalNotice("Cancelled".into()), &tx);
        assert!(app.exit_warning().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn local_goal_warnings_preserve_stop_and_message_feedback_without_drafts() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session_id = app.session.as_ref().unwrap().id;
        app.pending = true;
        app.prompt_in_transit = Some((session_id, "private-message".into()));
        app.accept_steering(
            app.branch.as_ref().unwrap().id,
            quip_types::NodeId::new(),
            "confirmed-message".into(),
            Vec::new(),
            false,
        );
        assert!(app.goal_command(&tx, "private-goal", "/goal private-goal"));
        app.editor.set_text("private-draft").unwrap();
        app.input.closing = true;
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("Stop and message delivery unconfirmed"));
        assert!(warning.contains("goal changes were not sent"));
        assert!(warning.contains("local draft was discarded"));
        assert!(!warning.contains("private-"));
        for fullscreen in [false, true] {
            app.fullscreen = fullscreen;
            let lines = app.exit_document(100, 32);
            assert!(
                lines
                    .iter()
                    .all(|line| !line.to_string().contains("private-"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.to_string().contains("confirmed-message"))
            );
            assert_eq!(app.editor.text(), "private-draft");
            assert_eq!(app.queued_goal_previews().count(), 1);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn read_only_and_refused_goal_commands_leave_no_exit_warning() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        for arg in ["help", "list", "status"] {
            assert!(app.goal_command(&tx, arg, &format!("/goal {arg}")));
            assert!(app.exit_warning().is_none());
        }
        assert_eq!(app.queued_goal_previews().count(), 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: Command::List(_),
                ..
            })
        ));
        app.update(Update::GoalNotice("No goals".into()));
        app.follow_goal_commands(&tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: Command::Status(_),
                ..
            })
        ));
        app.update(Update::GoalNotice("No active goal".into()));
        assert!(app.goal_command(&tx, "start task", "/goal start task"));
        assert!(app.exit_warning().is_some());
        app.update(Update::Error {
            message: "Refused".into(),
            draft: Some("/goal start task".into()),
        });
        assert!(app.exit_warning().is_none());
        drop(rx);
        assert!(!app.goal_command(&tx, "start task", "/goal start task"));
        assert!(app.exit_warning().is_none());
    }

    #[test]
    fn a_first_goal_is_unsent_until_the_first_turn_checks_finish() {
        let mut app = crate::app::fresh::tests::blank();
        let (tx, mut rx) = mpsc::channel(4);
        assert!(app.goal_command(&tx, "start task", "/goal start task"));
        let Ok(Action::PrepareFirstTurn { target, .. }) = rx.try_recv() else {
            panic!("expected a first-turn check");
        };
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("goal changes were not sent") && !warning.contains("unconfirmed"));
        app.fresh.submitting = true;
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("Goal change unconfirmed") && !warning.contains("message"));
        app.update(Update::FirstTurnRefused {
            target,
            message: "Refused".into(),
        });
        assert!(app.exit_warning().is_none());
    }

    #[test]
    fn clear_only_withdraws_unsent_goals_for_the_displayed_branch() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        let mut fork = branch.clone();
        fork.id = BranchId::new();
        let mut other = session.clone();
        other.active_branch = fork.id;
        let chat = attached();
        for (shown, current, arg) in [
            (
                chat.session.unwrap(),
                chat.branch.unwrap(),
                "different chat",
            ),
            (other, fork, "other branch"),
        ] {
            app.update(attach(shown, current, None));
            app.pending = true;
            assert!(app.goal_command(&tx, arg, &format!("/goal {arg}")));
        }

        app.update(attach(session, branch.clone(), None));
        app.update(Update::Run(Some(running(&app))));
        app.pending = true;
        app.accept_steering(
            branch.id,
            quip_types::NodeId::new(),
            "keep".into(),
            Vec::new(),
            false,
        );
        let messages = app.input_queue.clone();
        for arg in ["stop the current task", "list", "queue next"] {
            assert!(app.goal_command(&tx, arg, &format!("/goal {arg}")));
        }
        app.editor.set_text("/goal clear").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.editor.is_empty() && app.pending);
        assert_eq!(app.input_queue, messages);
        assert_eq!(
            app.input
                .goal_commands
                .entries
                .iter()
                .map(|entry| entry.draft.as_str())
                .collect::<Vec<_>>(),
            ["/goal different chat", "/goal other branch", "/goal list"]
        );
        assert!(rx.try_recv().is_err());
        app.update(Update::GoalNotice("Accepted".into()));
        app.follow_goal_commands(&tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: Command::List(_),
                ..
            })
        ));
        assert!(app.queued_goal_previews().next().is_none());
    }

    #[test]
    fn cancel_releases_the_first_goal_while_settings_are_saving() {
        use crate::app::tests::{chat_model_update, model_state, sent_change};
        let mut app = crate::app::fresh::tests::blank();
        let (tx, mut rx) = mpsc::channel(4);
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        app.pending = true;
        assert!(app.goal_command(&tx, "queue first", "/goal queue first"));
        app.command("/effort low", &tx);
        let change = sent_change(&mut rx);
        app.update(Update::GoalNotice("No goals".into()));
        app.follow_goal_commands(&tx);
        assert!(app.input.goal_commands.waiting_for_settings);
        assert!(app.goal_command(&tx, "cancel", "/goal cancel"));
        assert!(app.chat_settings_pending());
        assert!(!app.defer_for_first_goal() && !app.input.goal_commands.waiting_for_settings);
        state.preferences.revision += 1;
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, Some(change));
        app.follow_goal_commands(&tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clearing_an_unsent_goal_checks_focus_and_ignores_a_cancelled_card() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session = app.session.as_ref().unwrap().id;
        let id = GoalId::new();
        app.update(card(session, id));
        app.goal.as_mut().unwrap().status = GoalStatusKind::Cancelled;
        let mut run = running(&app);
        run.state = quip_types::RunState::Paused;
        app.update(Update::Run(Some(run)));
        app.pending = true;
        assert!(app.goal_command(&tx, "first", "/goal first"));
        app.pending = false;
        assert!(app.goal_command(&tx, &format!("clear {id}"), &format!("/goal clear {id}")));
        app.switching = true;
        assert!(!app.goal_command(&tx, "clear", "/goal clear"));
        app.switching = false;
        app.session.as_mut().unwrap().active_branch = BranchId::new();
        assert!(!app.goal_command(&tx, "clear", "/goal clear"));
        app.session.as_mut().unwrap().active_branch = app.branch.as_ref().unwrap().id;
        assert_eq!(app.queued_goal_previews().count(), 1);
        assert!(app.goal_command(&tx, "clear", "/goal clear"));
        assert!(app.input.goal_commands.is_empty());
        app.follow_goal_commands(&tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clear_targets_a_starting_or_live_goal_before_unsent_work() {
        for stage in ["starting", "started", "paused"] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(4);
            let session = app.session.as_ref().unwrap().id;
            let id = GoalId::new();
            assert!(app.goal_command(&tx, "first", "/goal first"));
            assert!(matches!(rx.try_recv(), Ok(Action::Goal { .. })));
            if stage != "starting" {
                app.update(Update::GoalStarted(session, id));
            }
            if stage == "paused" {
                app.update(card(session, id));
                app.goal.as_mut().unwrap().status = GoalStatusKind::Paused;
            }
            assert!(app.goal_command(&tx, "queue next", "/goal queue next"));
            assert!(app.goal_command(&tx, "clear", "/goal clear"));
            assert_eq!(
                app.queued_goal_previews().collect::<Vec<_>>(),
                [("/goal clear", false), ("/goal queue next", false)],
                "{stage}"
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn clear_preserves_the_draft_until_the_first_saved_queue_arrives() {
        for cancelled in [false, true] {
            let mut app = attached();
            crate::app::tests::prime_patch_subscription(&mut app);
            let (tx, mut rx) = mpsc::channel(4);
            let session_id = app.session.as_ref().unwrap().id;
            let waiting = GoalId::new();
            app.update(Update::Run(Some(running(&app))));
            app.update(Update::GoalCard {
                session_id,
                goal: cancelled.then(|| GoalCard {
                    id: Some(GoalId::new()),
                    objective: "Previous goal".into(),
                    status: GoalStatusKind::Cancelled,
                    blocked_on: None,
                }),
            });
            app.editor.set_text("/goal clear").unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(app.status.contains("Checking the goal queue"));
            assert!(!app.editor.is_empty());
            assert!(!app.pending && app.queued_goal_previews().next().is_none());
            app.worker_update(
                Update::MailboxSummary {
                    session_id,
                    summary: Some(Box::new(MailboxSummary {
                        waiting_goal: Some(waiting),
                        ..Default::default()
                    })),
                },
                &tx,
            );
            assert!(rx.try_recv().is_err());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(app.editor.is_empty());
            assert!(matches!(rx.try_recv(),
                Ok(Action::Goal { action: Command::Change(Some(id), Change::Cancel), .. }) if id == waiting
            ));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn repeating_clear_on_a_saved_cancellation_leaves_the_next_goal_alone() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session_id = app.session.as_ref().unwrap().id;
        let id = GoalId::new();
        let Update::GoalCard { mut goal, .. } = card(session_id, id) else {
            unreachable!();
        };
        goal.as_mut().unwrap().status = GoalStatusKind::Cancelled;
        app.update(Update::GoalCard { session_id, goal });
        app.update(Update::MailboxSummary {
            session_id,
            summary: Some(Box::default()),
        });
        for command in ["/goal clear".into(), format!("/goal clear {id}")] {
            app.editor.set_text(&command).unwrap();
            app.command(&command, &tx);
            assert!(app.editor.is_empty() && app.status.is_empty());
            assert!(!app.pending && app.queued_goal_previews().next().is_none());
        }
        app.update(card(session_id, GoalId::new()));
        app.follow_goal_commands(&tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn history_of_goal_controls_queued_while_thinking_does_not_requeue_them() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        generating(&mut app, &tx);
        app.pending = true;
        let controls = ["/goal pause", "/goal resume", "/goal clear"];
        for text in controls {
            app.editor.set_text(text).unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(app.editor.is_empty());
        }
        let queued = app.queued_goal_previews().count();
        assert_eq!(queued, 4);
        for expected in controls.into_iter().rev().chain(["/goal edit revise"]) {
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), expected);
            assert!(app.editor.queued.is_none());
        }
        assert_eq!(app.queued_goal_previews().count(), queued);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn priority_commands_pass_a_waiting_edit_in_submission_order() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        generating(&mut app, &tx);
        app.pending = true;
        for arg in ["status", "clear", "list"] {
            assert!(app.goal_command(&tx, arg, &format!("/goal {arg}")));
        }
        let goal = app.displayed_goal_id();
        let current = app.run.as_ref().unwrap().lease();
        assert!(rx.try_recv().is_err());
        for arg in ["status", "clear", "list"] {
            app.update(Update::GoalNotice("Accepted".into()));
            app.follow_goal_commands(&tx);
            let Ok(Action::Goal { draft, action, .. }) = rx.try_recv() else {
                panic!("expected {arg}");
            };
            assert_eq!(draft, format!("/goal {arg}"));
            if arg == "clear" {
                assert!(matches!(action, Command::Change(id, Change::StopAfterTool {
                    lease, cancel: true
                }) if id == goal && lease == current));
            }
            assert!(rx.try_recv().is_err());
        }
        assert_eq!(
            app.queued_goal_previews().collect::<Vec<_>>(),
            [("/goal edit revise", true)]
        );
    }

    #[test]
    fn a_full_worker_queue_retries_a_released_goal_command_once() {
        use crate::app::frame_trace::Frames;
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        let tick = |app: &mut App| {
            app.draw_tick(&tx, &mut Frames::new(None), false, |_, _, _| Ok(()))
                .unwrap();
        };
        generating(&mut app, &tx);
        app.editor.set_text("draft").unwrap();
        assert!(tx.try_send(Action::CapacityCheck).is_ok());
        let mut next = app.preview.clone().unwrap();
        next.settled_tools = Some(4);
        next.revision += 1;
        app.worker_update(Update::Preview(next), &tx);
        tick(&mut app);
        assert_eq!(
            app.queued_goal_previews().next(),
            Some(("/goal edit revise", false))
        );
        assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
        tick(&mut app);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
            action: Command::Change(_, Change::Edit(spec)), ..
        }) if spec.objective == "revise"));
        assert!(app.queued_goal_previews().next().is_none());
        app.update(Update::GoalNotice("Edited".into()));
        tick(&mut app);
        assert!(!matches!(rx.try_recv(), Ok(Action::Goal { .. })));
        assert_eq!(app.editor.text(), "draft");
    }

    #[test]
    fn idle_chat_retries_after_a_silent_worker_drain() {
        use crate::app::{
            frame_trace::Frames,
            schedule::{Schedule, WORK_INTERVAL},
            tests::prime_patch_subscription,
        };
        use std::time::Instant;
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        prime_patch_subscription(&mut app);
        app.pending = true;
        assert!(app.goal_command(&tx, "list", "/goal list"));
        assert!(tx.try_send(Action::CapacityCheck).is_ok());
        app.worker_update(Update::Accepted, &tx);
        let now = Instant::now();
        let mut schedule = Schedule::default();
        schedule.drew(now);
        assert_eq!(
            schedule.deadline(false, app.ticking(), now, || false),
            Some(now + WORK_INTERVAL)
        );
        assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
        app.draw_tick(&tx, &mut Frames::new(None), false, |_, _, _| Ok(()))
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: Command::List(_),
                ..
            })
        ));
        assert!(!app.ticking());
    }

    #[test]
    fn late_agent_delivery_cannot_release_a_new_goals_clear() {
        use crate::app::tests::prime_patch_subscription;
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        prime_patch_subscription(&mut app);
        let session = app.session.as_ref().unwrap().id;
        app.pending = true;
        assert!(app.goal_command(&tx, "first", "/goal first"));
        app.worker_update(Update::Accepted, &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: Command::Create(_),
                ..
            })
        ));
        assert!(app.goal_command(&tx, "clear", "/goal clear"));
        let status = app.status.clone();
        app.worker_update(Update::MailDelivery("Sent to Hume.".into()), &tx);
        assert!(app.pending);
        assert_eq!(app.status, status);
        assert_eq!(
            app.queued_goal_previews().next(),
            Some(("/goal clear", false))
        );
        let id = GoalId::new();
        app.worker_update(Update::GoalStarted(session, id), &tx);
        let warning = app.exit_warning().unwrap();
        assert!(warning.contains("goal cancellation was not sent"));
        assert!(!warning.contains("unconfirmed"));
        assert!(rx.try_recv().is_err());
        app.worker_update(Update::GoalNotice("Started".into()), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Goal{action: Command::Change(Some(target), Change::Cancel), ..}) if target == id)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_redundant_resume_does_not_strand_the_next_ready_command() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let session = app.session.as_ref().unwrap().id;
        app.update(card(session, GoalId::new()));
        app.pending = true;
        for arg in ["resume", "queue next"] {
            assert!(app.goal_command(&tx, arg, &format!("/goal {arg}")));
        }
        app.update(Update::GoalNotice("Accepted".into()));
        app.follow_goal_commands(&tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
            action: Command::Queue(spec), ..
        }) if spec.objective == "next"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn opening_a_live_child_preserves_the_parents_goal_commands_in_order() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        generating(&mut app, &tx);
        assert!(app.goal_command(&tx, "queue later", "/goal queue later"));
        let parent = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        let parent_run = app.run.clone();
        let mut next = app.preview.clone().unwrap();
        let goal = app.displayed_goal_id().unwrap();
        let mut child = attached();
        let session = child.session.as_mut().unwrap();
        session.parent_id = Some(parent.id);
        session.root_id = parent.id;
        let id = session.id;
        app.update(Update::MailboxSummary {
            session_id: parent.id,
            summary: Some(Box::new(MailboxSummary {
                active_agents: vec![ActiveAgent {
                    agent_id: id,
                    assignment_event: Some(1),
                    name: "Kant".into(),
                    model: None,
                    effort: None,
                    context_tokens: None,
                    run_id: None,
                    started_at_ms: 1,
                    model_wait_started_at_ms: None,
                    phase: None,
                    state: AgentState::Running,
                }],
                ..Default::default()
            })),
        });
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        app.toggle_agents();
        assert!(app.agent_key(enter, &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(target)) if target == id));
        app.worker_update(
            attach(child.session.unwrap(), child.branch.unwrap(), None),
            &tx,
        );
        assert!(matches!(rx.try_recv(), Ok(Action::ToolPatches { .. })));
        assert!(app.queued_goal_previews().next().is_none());
        assert!(app.goal_command(&tx, "queue separate", "/goal queue separate"));
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                session_id, action: Command::Queue(spec), ..
            }) if session_id == id && spec.objective == "separate"));
        app.worker_update(Update::GoalNotice("Accepted".into()), &tx);
        assert!(app.agent_key(enter, &tx));
        assert!(matches!(rx.try_recv(), Ok(Action::AttachAgent(target)) if target == parent.id));
        app.worker_update(attach(parent.clone(), branch, parent_run), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::ToolPatches { .. })));
        app.worker_update(card(parent.id, goal), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.queued_goal_previews().count(), 2);
        // The tool settled in the parent while the user viewed the child.
        // There is no overlapping page from which to infer a new result.
        next.revision += 4;
        next.stream_id = "next".into();
        next.settled_tools = Some(4);
        app.worker_update(Update::Preview(next), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                session_id, action: Command::Change(Some(target), Change::Edit(spec)), ..
            }) if session_id == parent.id && target == goal && spec.objective == "revise"));
        assert!(rx.try_recv().is_err());
        app.worker_update(Update::GoalNotice("Edited".into()), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                session_id, action: Command::Queue(spec), ..
            }) if session_id == parent.id && spec.objective == "later"));
        app.worker_update(Update::GoalNotice("Queued".into()), &tx);
        assert!(rx.try_recv().is_err());
        assert!(app.queued_goal_previews().next().is_none());
    }

    #[test]
    fn returning_to_a_branch_checks_the_goal_again_before_sending_a_queued_edit() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        generating(&mut app, &tx);
        let original = app.session.clone().unwrap();
        let current_goal = app.displayed_goal_id().unwrap();
        let branch = app.branch.clone().unwrap();
        let mut other = original.clone();
        let mut fork = branch.clone();
        fork.id = BranchId::new();
        other.active_branch = fork.id;
        app.worker_update(attach(other, fork, None), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::ToolPatches { .. })));
        app.worker_update(card(original.id, current_goal), &tx);
        assert!(app.queued_goal_previews().next().is_none());
        app.worker_update(attach(original.clone(), branch, None), &tx);
        assert_eq!(app.queued_goal_previews().count(), 1);
        assert!(rx.try_recv().is_err());
        app.worker_update(card(original.id, GoalId::new()), &tx);
        assert!(app.queued_goal_previews().next().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn deletion_and_private_disconnect_remove_unsent_goal_commands() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut app = attached();
        let root = app.session.clone().unwrap();
        generating(&mut app, &tx);
        let child = attached();
        let mut session = child.session.unwrap();
        session.parent_id = Some(root.id);
        session.root_id = root.id;
        app.update(attach(session, child.branch.unwrap(), None));
        generating(&mut app, &tx);
        assert_eq!(app.input.goal_commands.entries.len(), 2);
        app.update(Update::Deleted(root));
        assert!(app.input.goal_commands.entries.is_empty());

        let mut private = attached();
        let id = private.session.as_ref().unwrap().id;
        private.update(Update::AnonymousOpened(id));
        generating(&mut private, &tx);
        private.update(Update::AnonymousLost);
        assert!(private.input.goal_commands.entries.is_empty());
        assert!(rx.try_recv().is_err());
    }
}
