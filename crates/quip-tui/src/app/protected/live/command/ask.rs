use super::*;
use quip_types::{
    AgentState, ContentBlock, NodePayload, Role, ToolInvocationId, ToolState, TurnPhase,
    secret_use::{ASK, Actor, Call, NativeUse, RUN},
};

impl App {
    // A transcript is never authority. Only the latest, single assistant
    // call with its corresponding started invocation may trigger a check
    // on the private peer. Never use preview text or a displayed label.
    fn started_tool(
        &self,
        expected: &str,
    ) -> Option<(Actor, ToolInvocationId, &serde_json::Value)> {
        let actor = self.parent_actor()?;
        let head = self.nodes.last()?;
        let branch = self.branch.as_ref()?;
        if self.older
            || branch.head != Some(head.id)
            || head.session_id != actor.session
            || head.branch_id != actor.branch
            || branch.id != actor.branch
            || branch.session_id != actor.session
        {
            return None;
        }
        let NodePayload::Message(message) = &head.payload else {
            return None;
        };
        if message.role != Role::Assistant || message.tool_call_id.is_some() {
            return None;
        }
        let mut calls = message
            .content
            .iter()
            .filter(|part| matches!(part, ContentBlock::ToolCall { .. }));
        let ContentBlock::ToolCall {
            call_id,
            name,
            arguments,
            ..
        } = calls.next()?
        else {
            return None;
        };
        let summary = self.tool_summaries.get(call_id)?;
        (calls.next().is_none()
            && !call_id.is_empty()
            && *call_id == summary.call_id
            && name == expected
            && summary.run_id == Some(actor.lease.run_id)
            && summary.name == expected
            && summary.state == ToolState::Started
            && !summary.uncertain
            && summary.is_error.is_none())
        .then_some((actor, summary.tool_id, arguments))
    }

    fn started_ask(&self) -> Option<(Actor, ToolInvocationId)> {
        let (actor, tool, args) = self.started_tool(ASK)?;
        args.as_object()?.is_empty().then_some((actor, tool))
    }

    pub(in crate::app) fn has_running_secret_tool(&self) -> bool {
        let Some(parent) = self.parent_actor() else {
            return false;
        };
        let parent_call = self.started_tool(RUN).is_some();
        self.active_agents().iter().any(|agent| {
            agent.state == AgentState::Running
                && agent.agent_id != parent.session
                && agent.run_id.is_some_and(|id| id != parent.lease.run_id)
                && agent.assignment_event.is_some_and(|seq| seq != 0)
                && (parent_call || agent.phase == Some(TurnPhase::ExecutingTool))
        })
    }

    // The active sibling that prompted inspection need not be the one
    // named in the offer. Missing mailbox/history data can catch up, but
    // a conflicting identity or ambiguous assignment cannot authorize it.
    fn command_ready(&self, review: &NativeUse) -> Result<bool, Rejected> {
        if !review.valid() || self.parent_actor() != Some(review.parent()) {
            return Err(Rejected);
        }
        let child = review.child();
        let mut matches = self
            .active_agents()
            .iter()
            .filter(|agent| agent.agent_id == child.session);
        let Some(agent) = matches.next() else {
            return Ok(false);
        };
        if matches.next().is_some()
            || agent.run_id.is_some_and(|id| id != child.lease.run_id)
            || agent
                .assignment_event
                .is_some_and(|id| id != child.assignment)
            || matches!(
                agent.phase,
                Some(TurnPhase::Blocked | TurnPhase::Paused | TurnPhase::Completed)
            )
        {
            return Err(Rejected);
        }
        if agent.state == AgentState::Pending {
            return Ok(false);
        }
        if agent.state != AgentState::Running
            || agent.run_id.is_none()
            || agent.assignment_event.is_none()
        {
            return Err(Rejected);
        }
        if review.selection.recipient == child {
            return Ok(agent.phase == Some(TurnPhase::ExecutingTool));
        }
        // A history refresh can follow the mailbox. Only the exact new
        // recipient call can advance to primary validation and display.
        let Some((actor, invocation, args)) = self.started_tool(RUN) else {
            return Ok(false);
        };
        if invocation != review.invocation {
            return Ok(false);
        }
        if actor != review.selection.recipient
            || args != &Call::Run(review.operation.clone()).arguments()
        {
            return Err(Rejected);
        }
        Ok(true)
    }

    fn related(&self, review: &NativeUse) -> bool {
        matches!(self.command_ready(review), Ok(true))
    }
}

impl Boundary {
    fn schedule(
        &mut self,
        app: &App,
        actions: &mpsc::Sender<Action>,
        changed: bool,
    ) -> Result<(), Rejected> {
        // Coalesce updates before the marker. Any later state update
        // invalidates it if the terminal has not handed off the reader.
        if !changed && *self == Self::Idle {
            return Ok(());
        }
        if app.started_ask().is_none() && !app.has_running_secret_tool() {
            *self = Self::Idle;
            return Ok(());
        }
        if matches!(self, Self::Waiting(_)) {
            return Ok(());
        }
        *self = Self::Idle;
        let id = quip_types::CommandId::new();
        actions
            .try_send(Action::ReviewBoundary(id))
            .map_err(|_| Rejected)?;
        *self = Self::Waiting(id);
        Ok(())
    }

    fn receive(&mut self, id: quip_types::CommandId) -> bool {
        if *self != Self::Waiting(id) {
            return false;
        }
        *self = Self::Ready;
        true
    }
}

impl Source {
    pub(in crate::app) fn schedule_review(
        &mut self,
        app: &mut App,
        actions: &mpsc::Sender<Action>,
        changed: bool,
    ) -> bool {
        if self.commands_enabled() && self.live.boundary.schedule(app, actions, changed).is_err() {
            self.unavailable(app);
            return true;
        }
        false
    }

    pub(in crate::app) fn review_boundary(&mut self, id: quip_types::CommandId) -> bool {
        self.commands_enabled() && self.live.boundary.receive(id)
    }

    pub(in crate::app) fn review_due(&self) -> bool {
        self.commands_enabled() && self.live.boundary == Boundary::Ready
    }

    pub(in crate::app) async fn review_ask(
        &mut self,
        app: &mut App,
        terminal: &mut TerminalGuard,
        actions: &mpsc::Sender<Action>,
        mut watch: Watch<'_>,
    ) -> bool {
        if !self.review_due() {
            return false;
        }
        self.live.boundary = Boundary::Idle;
        let Some(peer) = self.live.commands.as_mut() else {
            return false;
        };
        let (expected, pending) = if let Some(expected) = app.started_ask() {
            if !peer.may_answer(expected.0, expected.1) {
                return false;
            }
            (expected, None)
        } else {
            let Some(actor) = app.parent_actor().filter(|_| app.has_running_secret_tool()) else {
                return false;
            };
            match peer
                .pending_use(actor, |review| app.command_ready(review))
                .await
            {
                Ok(None) => return false,
                Ok(Some((review, expires))) => {
                    ((actor, review.invocation), Some((review, expires)))
                }
                Err(_) => {
                    self.unavailable(app);
                    return true;
                }
            }
        };
        let command = pending.as_ref().map(|(review, expires)| (review, *expires));
        let result = self
            .prompt_for_ask(app, terminal, actions, &mut watch, expected, command)
            .await;
        self.awaiting_chat = true;
        self.live.forget_view();
        app.protected.painted = false;
        match result {
            Ok((peer, approved)) => {
                self.live.commands = Some(Box::new(peer));
                app.status = match (command.is_some(), approved) {
                    (false, true) => "Secret provided to the current turn.",
                    (false, false) => "Secret request declined.",
                    (true, true) => "Allowed one private command. Check the chat for its result.",
                    (true, false) => "Private command declined.",
                }
                .into();
                self.bind(app, false);
            }
            Err(_) => {
                self.unavailable(app);
                app.status = "Secret request closed. Check the chat before retrying.".into();
            }
        }
        true
    }

    async fn prompt_for_ask(
        &mut self,
        app: &mut App,
        terminal: &mut TerminalGuard,
        actions: &mpsc::Sender<Action>,
        watch: &mut Watch<'_>,
        expected: (Actor, ToolInvocationId),
        command: Option<(&NativeUse, Instant)>,
    ) -> Result<(CommandClient, bool), Rejected> {
        if !matches!(app.protected.notice, Notice::Commands)
            || !app.protected.painted
            || !self.consent_ready(app).await
            || app.watch_permissions()
            || !app.review_available(&self.target.destination)
            || self.bind_before_delivery(app)
            || app.protected.holding()
            || app.protected.partial_marker
            || self.pending.is_some()
            || self.live.requested.is_some()
            || self.capture_end.is_some()
            || !app.editor.is_empty()
            || app.editor.selection().is_some()
            || !app.attachments.is_empty()
            || app.input.menu.open()
            || watch.held.is_some()
        {
            return Err(Rejected);
        }
        let (width, height) = self.size().map_err(|_| Rejected)?.ok_or(Rejected)?;
        if usize::from(width) * usize::from(height) > 1_048_576 {
            return Err(Rejected);
        }
        let branch = app.branch.clone().ok_or(Rejected)?;
        let output = io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| Rejected)?;
        let peer = self.live.commands.take().ok_or(Rejected)?;
        let _keys = Keys::push()?;
        app.hide_terminal_notice();
        app.release_images();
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
            let paint = approval_screen(terminal, app.take_image_commands(), width, height);
            let mut prompt = Box::pin(peer.answer(actions, draft, expected, command, paint));
            loop {
                tokio::select! {
                    biased;
                    update = watch.next(app) => if command.is_some_and(|(review, _)| !app.related(review)) {
                        break Err(Rejected)
                    } else if update.is_err() {
                        // Preview can trail its history even within one
                        // worker refresh. Accept only execution progress
                        // on this still-running lease.
                        if matches!(watch.held.as_ref(), Some(Some(Update::Preview(preview)))
                            if preview.lease == expected.0.lease
                                && preview.phase == quip_types::TurnPhase::ExecutingTool)
                            && let Some(Some(preview)) = watch.held.take()
                        {
                            app.update(preview);
                        } else {
                            break Err(Rejected)
                        }
                    },
                    result = &mut prompt => break result,
                }
            }
        };
        app.editor = editor;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{attached, running};
    use quip_types::{ConversationNode, Message, NodeId, RunId, ToolSummary};

    fn started() -> App {
        let mut app = attached();
        let mut run = running(&app);
        run.epoch = 1;
        let head = NodeId::new();
        let mut message = Message::text(Role::Assistant, "Request a synthetic value.");
        message.content.push(ContentBlock::ToolCall {
            name: ASK.into(),
            call_id: "call".into(),
            arguments: serde_json::json!({}),
            item: None,
        });
        app.nodes.push(ConversationNode {
            id: head,
            parent: None,
            session_id: run.session_id,
            branch_id: run.branch_id,
            payload: NodePayload::Message(message),
            step_ms: None,
            created_at: 3,
        });
        app.branch.as_mut().unwrap().head = Some(head);
        app.tool_summaries.insert(
            "call".into(),
            ToolSummary {
                call_id: "call".into(),
                name: ASK.into(),
                run_id: Some(run.id),
                tool_id: ToolInvocationId::new(),
                state: ToolState::Started,
                is_error: None,
                uncertain: false,
                exit_code: None,
                wall_ms: None,
                lines: None,
                diff: None,
                created: None,
                has_patch: false,
                job: None,
            },
        );
        app.run = Some(run);
        app
    }

    #[test]
    fn only_a_current_unanswered_assistant_call_can_request_inspection() {
        assert!(started().started_ask().is_some());
        for change in [
            "user",
            "arguments",
            "multiple",
            "head",
            "stale",
            "paused",
            "missing",
            "prepared",
            "settled",
        ] {
            let mut app = started();
            let NodePayload::Message(message) = &mut app.nodes[0].payload else {
                unreachable!()
            };
            match change {
                "user" => message.role = Role::User,
                "arguments" => {
                    let ContentBlock::ToolCall { arguments, .. } = &mut message.content[1] else {
                        unreachable!()
                    };
                    *arguments = serde_json::json!({"prompt":"untrusted"});
                }
                "multiple" => message.content.push(message.content[1].clone()),
                "head" => app.branch.as_mut().unwrap().head = Some(NodeId::new()),
                "stale" => app.run.as_mut().unwrap().id = RunId::new(),
                "paused" => app.run.as_mut().unwrap().pause_requested = true,
                "missing" => app.tool_summaries.clear(),
                "prepared" => {
                    app.tool_summaries.get_mut("call").unwrap().state = ToolState::Prepared
                }
                "settled" => app.tool_summaries.get_mut("call").unwrap().state = ToolState::Settled,
                _ => unreachable!(),
            }
            assert!(app.started_ask().is_none(), "{change}");
        }
    }

    fn family() -> (App, NativeUse) {
        use quip_types::{
            ActiveAgent, BranchId, CommandId, MailboxSummary, RunLease,
            secret_use::{Reference, Run},
        };
        let mut app = started();
        let parent = app.parent_actor().unwrap();
        let child = Actor {
            session: SessionId::new(),
            root: parent.root,
            parent: Some(parent.session),
            assignment: 7,
            branch: BranchId::new(),
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
        };
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let review = NativeUse {
            attachment: CommandId::new(),
            snapshot: CommandId::new(),
            invocation: ToolInvocationId::new(),
            selection: Selection {
                owner: parent,
                recipient: child,
            },
            operation: Run {
                command: "synthetic-check".into(),
                stdin: reference.label().into(),
            },
            borrowed: vec![reference],
        };
        assert!(!app.has_running_secret_tool() && !app.related(&review));
        let agent = ActiveAgent {
            agent_id: child.session,
            assignment_event: Some(child.assignment),
            name: "Worker".into(),
            model: None,
            effort: None,
            context_tokens: None,
            run_id: Some(child.lease.run_id),
            started_at_ms: 1,
            model_wait_started_at_ms: None,
            phase: Some(TurnPhase::Generating),
            state: AgentState::Running,
        };
        app.mailbox = Some(Box::new(MailboxSummary {
            active_agents: vec![agent],
            ..Default::default()
        }));
        (app, review)
    }

    #[test]
    fn native_command_defers_when_a_sibling_runs_before_the_mailbox_catches_up() {
        let (mut app, mut review) = family();
        app.tool_summaries.clear();
        let mut sibling = app.active_agents()[0].clone();
        sibling.agent_id = SessionId::new();
        sibling.run_id = Some(RunId::new());
        sibling.phase = Some(TurnPhase::ExecutingTool);
        let recipient =
            std::mem::replace(&mut app.mailbox.as_mut().unwrap().active_agents[0], sibling);
        assert!(app.has_running_secret_tool());
        assert_eq!(app.command_ready(&review), Ok(false));
        app.mailbox.as_mut().unwrap().active_agents.push(recipient);
        assert_eq!(app.command_ready(&review), Ok(false));
        let mut refreshed = app.mailbox.clone().unwrap();
        refreshed.active_agents[1].phase = Some(TurnPhase::ExecutingTool);
        app.update(Update::MailboxSummary {
            session_id: review.parent().session,
            summary: Some(refreshed),
        });
        assert_eq!(app.command_ready(&review), Ok(true));
        review.selection.recipient.assignment += 1;
        assert!(app.command_ready(&review).is_err());
    }

    fn parent_call(app: &mut App, review: &mut NativeUse) {
        let summary = app.tool_summaries.get_mut("call").unwrap();
        summary.name = RUN.into();
        review.invocation = summary.tool_id;
        let NodePayload::Message(message) = &mut app.nodes[0].payload else {
            unreachable!()
        };
        let ContentBlock::ToolCall {
            name, arguments, ..
        } = &mut message.content[1]
        else {
            unreachable!()
        };
        *name = RUN.into();
        *arguments = Call::Run(review.operation.clone()).arguments();
        app.mailbox.as_mut().unwrap().active_agents[0].phase = Some(TurnPhase::Generating);
    }

    #[test]
    fn upward_review_waits_for_delayed_mail_even_when_history_already_matches() {
        let (mut app, mut review) = family();
        review.selection = Selection {
            owner: review.child(),
            recipient: review.parent(),
        };
        parent_call(&mut app, &mut review);
        let history = Update::History {
            branch: app.branch.clone().unwrap(),
            nodes: std::mem::take(&mut app.nodes),
            summaries: std::mem::take(&mut app.tool_summaries)
                .into_values()
                .collect(),
            older: false,
            names: Default::default(),
        };
        let (actions, mut reader) = mpsc::channel(1);
        let mut boundary = Boundary::default();
        app.update(history);
        assert!(app.related(&review));
        boundary.schedule(&app, &actions, true).unwrap();
        let Action::ReviewBoundary(id) = reader.try_recv().unwrap() else {
            panic!("missing refresh marker")
        };

        // The history was painted with the previous poll's mailbox. The
        // channel can be empty for a frame or even a settings tick.
        boundary.schedule(&app, &actions, true).unwrap();
        assert!(reader.is_empty() && boundary != Boundary::Ready);
        let mut refreshed = app.mailbox.clone().unwrap();
        refreshed.cursor.consumed = 1;
        let mail = Update::MailboxSummary {
            session_id: review.parent().session,
            summary: Some(refreshed),
        };
        assert!(!app.mailbox_activity_only(&mail));
        app.update(mail);
        boundary.schedule(&app, &actions, true).unwrap();
        assert!(reader.is_empty() && boundary != Boundary::Ready);
        assert!(boundary.receive(id));
        assert!(boundary == Boundary::Ready && app.related(&review));

        // A second batch overtook the paint. Its first update must
        // invalidate the old marker even before its tool rows arrive.
        boundary.schedule(&app, &actions, false).unwrap();
        assert!(boundary != Boundary::Ready && !boundary.receive(id));
        let Action::ReviewBoundary(next) = reader.try_recv().unwrap() else {
            panic!("missing replacement marker")
        };
        assert!(boundary.receive(next));
        assert!(!boundary.receive(next));
        app.run.as_mut().unwrap().pause_requested = true;
        boundary.schedule(&app, &actions, false).unwrap();
        assert!(boundary == Boundary::Idle && reader.is_empty());
    }

    #[test]
    fn an_ended_turn_discards_its_in_flight_refresh_marker() {
        let mut app = started();
        let (actions, mut reader) = mpsc::channel(1);
        let mut boundary = Boundary::default();
        boundary.schedule(&app, &actions, true).unwrap();
        let Action::ReviewBoundary(id) = reader.try_recv().unwrap() else {
            panic!("missing refresh marker")
        };
        app.update(Update::Run(None));
        boundary.schedule(&app, &actions, true).unwrap();
        assert!(!boundary.receive(id) && boundary == Boundary::Idle);
    }

    #[test]
    fn native_command_requires_current_assignment_and_matching_recipient_call() {
        let (mut app, mut review) = family();
        let parent = review.parent();
        let child = review.child();
        let agent = app.active_agents()[0].clone();
        assert!(!app.has_running_secret_tool() && !app.related(&review));
        app.mailbox.as_mut().unwrap().active_agents[0].phase = Some(TurnPhase::ExecutingTool);
        assert!(app.has_running_secret_tool() && app.related(&review));
        app.mailbox.as_mut().unwrap().active_agents.push(agent);
        assert!(app.command_ready(&review).is_err());
        app.mailbox.as_mut().unwrap().active_agents.pop();
        app.mailbox.as_mut().unwrap().active_agents[0].assignment_event = Some(8);
        assert!(!app.related(&review));
        app.mailbox.as_mut().unwrap().active_agents[0].assignment_event = Some(child.assignment);
        review.selection = Selection {
            owner: child,
            recipient: parent,
        };
        assert!(!app.related(&review));
        assert_eq!(app.command_ready(&review), Ok(false));
        parent_call(&mut app, &mut review);
        assert!(app.has_running_secret_tool() && app.related(&review));
        review.operation.stdin.push(' ');
        assert!(app.command_ready(&review).is_err());
        review.operation.stdin.pop();
        review.invocation = ToolInvocationId::new();
        assert!(!app.related(&review));
        app.run.as_mut().unwrap().pause_requested = true;
        assert!(!app.has_running_secret_tool());
    }
}
