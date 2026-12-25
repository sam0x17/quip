//! Resolve the displayed assignment on the attached root's connection.
//! Only publication at the daemon can check both live executors together.
use super::*;
use quip_types::{AgentPermissions, AgentRecord, AgentState, AgentWorkspace, Run, RunId, RunState};

struct Choice {
    parent: Actor,
    child: SessionId,
    assignment: u64,
    run: RunId,
}

impl Choice {
    fn validate(&self, root: SessionId) -> Result<(), Rejected> {
        if self.parent.session != root
            || self.parent.root != root
            || !self.parent.valid()
            || self.child == root
            || self.assignment == 0
            || self.run == self.parent.lease.run_id
        {
            return Err(Rejected);
        }
        Ok(())
    }

    fn select(
        &self,
        agent: &AgentRecord,
        parent: &Run,
        child: &Run,
        downward: bool,
    ) -> Result<Selection, Rejected> {
        let root = self.parent.root;
        if agent.id != self.child
            || agent.parent_id != root
            || agent.root_id != root
            || agent.depth != 1
            || agent.assignment_event != self.assignment
            || agent.state != AgentState::Running
            || agent.permissions != AgentPermissions::FULL
            || agent.parent_goal.is_some()
            || !matches!(
                agent.workspace,
                AgentWorkspace::Shared | AgentWorkspace::Worktree { .. }
            )
            || !running(parent, root, self.parent.branch)
            || parent.lease() != self.parent.lease
            || !running(child, self.child, agent.branch_id)
            || child.id != self.run
        {
            return Err(Rejected);
        }
        let child = Actor {
            session: self.child,
            root,
            parent: Some(root),
            branch: child.branch_id,
            assignment: self.assignment,
            lease: child.lease(),
        };
        let (owner, recipient) = if downward {
            (self.parent, child)
        } else {
            (child, self.parent)
        };
        let selection = Selection { owner, recipient };
        selection.valid(root).then_some(selection).ok_or(Rejected)
    }
}

fn running(run: &Run, session: SessionId, branch: BranchId) -> bool {
    run.session_id == session
        && run.branch_id == branch
        && run.state == RunState::Running
        && !run.pause_requested
        && run.final_response.is_none()
}

async fn active(socket: &mut Client, session_id: SessionId) -> Result<Run, Rejected> {
    match socket
        .request(ClientAction::GetActiveRun { session_id })
        .await
    {
        Ok(ServerResult::ActiveRun(Some(run))) => Ok(run),
        _ => Err(Rejected),
    }
}

impl Terminal {
    pub(in crate::terminal::input::edit::slots::access) async fn resolve_family(
        &mut self,
        parent: Actor,
        child: SessionId,
        assignment: u64,
        run: RunId,
        downward: bool,
    ) -> Result<Selection, Rejected> {
        self.owner.sweep(&mut self.slots)?;
        if self.socket.is_remote() || self.owner.pending.is_some() {
            return Err(Rejected);
        }
        let choice = Choice {
            parent,
            child,
            assignment,
            run,
        };
        choice.validate(self.owner.root)?;
        // Do not rebind to the child. Keep a single deadline across all
        // three reads and continue retiring slots while the peer is slow.
        let socket = &mut self.socket;
        let lookup = timeout(CLAIM_TIME, async {
            let Ok(ServerResult::Agent(agent)) = socket
                .request(ClientAction::GetAgent { agent_id: child })
                .await
            else {
                return Err(Rejected);
            };
            let child_run = active(socket, child).await?;
            let parent_run = active(socket, parent.session).await?;
            choice.select(&agent, &parent_run, &child_run, downward)
        });
        tokio::pin!(lookup);
        let result = loop {
            let Some(expiry) = self.slots.next_expiry() else {
                break lookup.await;
            };
            tokio::select! {
                result = &mut lookup => break result,
                () = tokio::time::sleep_until(expiry.into()) => self.owner.sweep(&mut self.slots)?,
            }
        };
        self.owner.sweep(&mut self.slots)?;
        result.map_err(|_| Rejected)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{GoalId, NodeId};

    struct Family {
        root: SessionId,
        choice: Choice,
        parent: Run,
        child: Run,
        agent: AgentRecord,
    }

    impl Family {
        fn new() -> Self {
            let root = SessionId::new();
            let parent = Run {
                id: RunId::new(),
                session_id: root,
                branch_id: BranchId::new(),
                epoch: 4,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            let child = Run {
                id: RunId::new(),
                session_id: SessionId::new(),
                branch_id: BranchId::new(),
                epoch: 7,
                ..parent.clone()
            };
            let agent = AgentRecord {
                context: None,
                model_approval_required: false,
                id: child.session_id,
                parent_id: root,
                root_id: root,
                branch_id: child.branch_id,
                parent_goal: None,
                depth: 1,
                objective: String::new(),
                model: String::new(),
                permissions: AgentPermissions::FULL,
                workspace: AgentWorkspace::Shared,
                state: AgentState::Running,
                reason: None,
                result: None,
                revision: 1,
                created_at: 1,
                updated_at: 1,
                assignment_event: 23,
                pause_cause: None,
            };
            let choice = Choice {
                parent: Actor {
                    session: root,
                    root,
                    parent: None,
                    branch: parent.branch_id,
                    assignment: 0,
                    lease: parent.lease(),
                },
                child: child.session_id,
                assignment: agent.assignment_event,
                run: child.id,
            };
            Self {
                root,
                choice,
                parent,
                child,
                agent,
            }
        }

        fn resolve(&self, downward: bool) -> Result<Selection, Rejected> {
            self.choice.validate(self.root)?;
            self.choice
                .select(&self.agent, &self.parent, &self.child, downward)
        }
    }

    #[test]
    fn direction_swaps_the_same_two_live_actors() {
        let mut family = Family::new();
        let down = family.resolve(true).unwrap();
        let up = family.resolve(false).unwrap();
        assert_eq!(down.owner, family.choice.parent);
        assert_eq!(up.recipient, down.owner);
        assert_eq!(up.owner, down.recipient);
        assert_eq!(up.owner.session, family.agent.id);
        assert_eq!(up.owner.assignment, family.agent.assignment_event);
        assert_eq!(up.owner.parent, Some(family.root));
        assert_eq!(up.owner.branch, family.agent.branch_id);
        assert_eq!(up.owner.lease, family.child.lease());
        // The row pins a child run ID. Publication pins the resolved
        // epoch too, so a subsequent resume cannot match this selection.
        family.child.epoch += 1;
        assert_ne!(family.resolve(false).unwrap(), up);
    }

    #[test]
    fn changed_relationship_or_assignment_cannot_substitute_an_actor() {
        for change in [
            (|f: &mut Family| f.root = SessionId::new()) as fn(&mut Family),
            |f| f.choice.parent.parent = Some(SessionId::new()),
            |f| f.choice.parent.assignment = 3,
            |f| f.choice.child = f.root,
            |f| f.choice.run = f.parent.id,
            |f| {
                f.choice.assignment = 0;
                f.agent.assignment_event = 0;
            },
            |f| f.agent.assignment_event += 1,
            |f| f.agent.id = SessionId::new(),
            |f| f.agent.parent_id = SessionId::new(),
            |f| f.agent.root_id = SessionId::new(),
            |f| f.agent.depth = 2,
            |f| f.agent.parent_goal = Some(GoalId::new()),
            |f| f.agent.permissions = AgentPermissions::RESEARCH,
            |f| f.agent.workspace = AgentWorkspace::Research,
            |f| f.agent.state = AgentState::Complete,
            |f| f.agent.state = AgentState::Waiting,
            |f| f.parent.epoch += 1,
            |f| f.child.epoch = 0,
        ] {
            let mut family = Family::new();
            change(&mut family);
            assert_eq!(family.resolve(true), Err(Rejected));
            assert_eq!(family.resolve(false), Err(Rejected));
        }
    }

    #[test]
    fn both_runs_must_still_be_executing_the_selected_assignment() {
        for change in [
            (|r: &mut Run| r.session_id = SessionId::new()) as fn(&mut Run),
            |r| r.id = RunId::new(),
            |r| r.branch_id = BranchId::new(),
            |r| r.state = RunState::Waiting,
            |r| r.state = RunState::Paused,
            |r| r.state = RunState::Completed,
            |r| r.pause_requested = true,
            |r| r.final_response = Some(NodeId::new()),
        ] {
            let mut family = Family::new();
            change(&mut family.parent);
            assert_eq!(family.resolve(true), Err(Rejected));
            let mut family = Family::new();
            change(&mut family.child);
            assert_eq!(family.resolve(false), Err(Rejected));
        }
    }
}
