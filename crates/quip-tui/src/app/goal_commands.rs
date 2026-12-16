//! Commands are typed controls, never user text. Remember both the goal the
//! operator saw and the step that must finish before dispatching the command.
use super::{App, interrupt::GoalPause};
use crate::{
    goal::{Action as Command, Change},
    network::Action,
};
use quip_types::{BranchId, GoalId, RunLease, SessionId, TurnPhase};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Queue(std::collections::VecDeque<Entry>);

struct Entry {
    session: SessionId,
    branch: BranchId,
    command: Command,
    draft: String,
    wait: Option<RunLease>,
    starting: bool,
    implicit: bool,
    pausing: bool,
}

impl Queue {
    pub(super) fn after_tool(&mut self, lease: RunLease) {
        for entry in &mut self.0 {
            if entry.wait == Some(lease) {
                entry.wait = None;
            }
        }
    }

    pub(super) fn started(&mut self, session: SessionId, id: GoalId) {
        for entry in &mut self.0 {
            if entry.session == session
                && entry.starting
                && let Command::Change(target, _) = &mut entry.command
            {
                *target = Some(id);
                entry.starting = false;
            }
        }
    }

    pub(super) fn previews(&self) -> impl Iterator<Item = (&str, bool)> {
        self.0
            .iter()
            .map(|entry| (entry.draft.as_str(), entry.wait.is_some()))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl App {
    pub(super) fn goal_command(
        &mut self,
        actions: &mpsc::Sender<Action>,
        argument: &str,
        text: &str,
    ) -> bool {
        let mut command = match Command::parse(argument) {
            Ok(command) => command,
            Err(message) => {
                self.status = message.into();
                return false;
            }
        };
        if matches!(command, Command::Help) {
            self.status.clear();
            self.scroll.scroll_to_end();
            self.notice(crate::goal::HELP.into());
            return true;
        }
        let Some(session) = self.session.as_ref() else {
            self.status = "Open a chat before using /goal.".into();
            return false;
        };
        let Some(branch) = self.branch.as_ref() else {
            self.status = "Waiting for the chat to open. Draft preserved.".into();
            return false;
        };
        if self.switching {
            self.status = "Waiting for the selected chat to open. Draft preserved.".into();
            return false;
        }
        let implicit = matches!(command, Command::Change(None, _));
        let starting = implicit
            && self.pending
            && matches!(self.input.goal_pause, Some(GoalPause::Starting { .. }));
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
        // Starting more work while this goal runs means queueing it.
        // Waiting for the entire goal here would also trap a later stop.
        if self.active_goal()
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
        let read_only = matches!(command, Command::Status(_) | Command::List(_));
        let wait = self
            .preview
            .as_ref()
            .filter(|p| {
                !read_only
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
            session: session.id,
            branch: branch.id,
            command,
            draft: text.into(),
            wait,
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
        let priority = stop || read_only;
        if !self.pending
            && (self.input.goal_commands.is_empty() || priority)
            && entry.wait.is_none()
            && !self.wait_for_turn(&entry)
        {
            return self.dispatch_goal(actions, entry);
        }
        if self.input.goal_commands.0.len() >= 64 {
            self.status = "The command queue is full. Draft preserved.".into();
            return false;
        }
        self.status.clear();
        if priority {
            self.input.goal_commands.0.push_front(entry);
        } else {
            self.input.goal_commands.0.push_back(entry);
        }
        self.follow_goal_commands(actions);
        true
    }

    fn wait_for_turn(&self, entry: &Entry) -> bool {
        if !self.is_working() {
            return false;
        }
        match entry.command {
            Command::Queue(_) => self.live_goal().is_none(),
            Command::Create(_)
            | Command::CreateAfterChat { .. }
            | Command::Change(_, Change::Replace(_)) => true,
            Command::Change(_, Change::Resume(..) | Change::Reopen | Change::Edit(_)) => {
                !self.active_goal()
            }
            _ => false,
        }
    }

    pub(super) fn follow_goal_commands(&mut self, actions: &mpsc::Sender<Action>) {
        if self.pending || self.switching || self.input.closing {
            return;
        }
        while let Some(mut entry) = self.input.goal_commands.0.pop_front() {
            if self.session.as_ref().is_none_or(|s| s.id != entry.session)
                || self.branch.as_ref().is_none_or(|b| b.id != entry.branch)
            {
                continue;
            }
            if entry.wait.is_some_and(|lease| {
                self.is_working() && self.run.as_ref().is_some_and(|run| run.lease() == lease)
            }) {
                self.input.goal_commands.0.push_front(entry);
                return;
            }
            if entry.implicit && !self.goal_loaded && self.started_goal.is_none() && !entry.starting
            {
                self.input.goal_commands.0.push_front(entry);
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
            if self.wait_for_turn(&entry) {
                if let Command::Change(Some(id), Change::Replace(_)) = &entry.command
                    && !entry.pausing
                    && self.active_goal()
                    && Some(*id) == self.displayed_goal_id()
                {
                    entry.pausing = self.pause_goal(actions);
                }
                entry.wait = None;
                self.input.goal_commands.0.push_front(entry);
                return;
            }
            let draft = entry.draft.clone();
            if !self.dispatch_goal(actions, entry) {
                self.notice(format!("Could not send queued command: {draft}"));
            }
            return;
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
        self.pending = true;
        if starts {
            self.input.goal_pause = Some(GoalPause::Starting { pause: false });
        }
        self.status = "Contacting the goal controller…".into();
        true
    }
}
