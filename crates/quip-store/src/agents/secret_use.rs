//! Read-only journal facts for a proposed authenticated operation. No
//! credential, grant or user decision is stored here. A match is necessary
//! but insufficient without the live executor and terminal checks.

use super::*;
use quip_types::secret_use::{
    ASK, Actor, Call, Handoff, PROTECTED, REQUEST, RUN, SHARE, WAIT, WaitStage, requires_bash,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecretParticipant {
    pub session: SessionId,
    pub lease: RunLease,
}

pub struct SecretInvocation<'a> {
    pub caller: SecretParticipant,
    pub relative: Option<SecretParticipant>,
    pub invocation: ToolInvocationId,
    pub call_id: &'a str,
    pub call: &'a Call,
}

/// Capture before asking the model for a tool call. The filter retains the
/// exact settings and flag chain. A scope never grants permission to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretScope {
    caller: SecretParticipant,
    path: Vec<Level>,
    root_input: Option<NodeId>,
    filter: ToolFilter,
}

impl SecretScope {
    pub fn root(&self) -> SessionId {
        // Construction walks all the way to a validated root.
        self.path.last().expect("validated secret scope").session
    }

    /// Steering can append a second user message without changing
    /// the run lease. Retain its identity even in a descendant's scope.
    pub fn root_input(&self) -> Option<NodeId> {
        self.root_input
    }

    pub fn caller(&self) -> SecretParticipant {
        self.caller
    }

    /// The participant first, followed by each parent up to the root.
    pub fn ancestors(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.path.iter().map(|level| level.session)
    }

    pub fn actor(&self) -> Actor {
        Actor {
            session: self.caller.session,
            root: self.root(),
            parent: self.path.get(1).map(|level| level.session),
            branch: self.branch_id(),
            assignment: self.path[0].assignment.map_or(0, |(event, ..)| event),
            lease: self.caller.lease,
        }
    }

    pub fn branch_id(&self) -> BranchId {
        // The first level is always the validated participant.
        self.path[0].branch
    }

    pub fn allows(&self, name: &str) -> bool {
        PROTECTED.contains(&name)
            && (name != ASK || self.caller.session == self.root())
            && self.filter.enables(name)
            && (!requires_bash(name) || self.filter.enables("bash"))
    }
}

/// Compare a new read with the complete prior snapshot on claim. The
/// caller also tracks settings reloads and live cancellation separately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretFacts {
    pub root: SessionId,
    pub caller: SecretParticipant,
    pub relative: Option<SecretParticipant>,
    pub invocation: ToolInvocationId,
    call_id: String,
    call: Call,
    scope: SecretScope,
    relative_scope: Option<SecretScope>,
}

impl SecretFacts {
    pub fn actor(&self) -> Actor {
        self.scope.actor()
    }

    pub fn relative_actor(&self) -> Option<Actor> {
        self.relative_scope.as_ref().map(SecretScope::actor)
    }

    /// Watch every session that can change either side of a direct share.
    pub fn ancestors(&self) -> impl Iterator<Item = SessionId> + '_ {
        self.scope
            .ancestors()
            .chain(self.relative_scope.iter().flat_map(SecretScope::ancestors))
    }

    /// The assignment and policy must still match the original model step.
    /// The executor separately verifies the fresh append and invocation.
    pub fn matches_scope(&self, scope: &SecretScope) -> bool {
        self.caller == scope.caller()
            && self.root == scope.root()
            && &self.scope == scope
            && scope.allows(self.call.name())
    }

    /// Link a request to an earlier share, which may already have settled.
    /// Both endpoints must still hold the same assignments and leases. The
    /// terminal separately enforces original ownership, consent and expiry.
    pub fn matches_grant(&self, prior: &SecretFacts) -> bool {
        let (Call::Request(request), Call::Share(share)) = (&self.call, &prior.call) else {
            return false;
        };
        self.invocation != prior.invocation
            && self.root == prior.root
            && self.relative == Some(prior.caller)
            && prior.relative == Some(self.caller)
            && share.recipient == self.caller.session
            && prior.relative_scope.as_ref() == Some(&self.scope)
            && self.relative_scope.as_ref() == Some(&prior.scope)
            && request.reference.as_ref() == Some(&share.reference)
            && request.action == share.action
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Level {
    session: SessionId,
    branch: BranchId,
    metadata: Revision,
    environment: Revision,
    flags: ToolFlagRecord,
    assignment: Option<(EventSequence, Revision, Option<GoalId>)>,
}

impl Store {
    /// Snapshot live work before generation, without requiring a tool row.
    /// Expose only names allowed by the returned scope. Never reconstruct
    /// the original scope from a pending tool call after a restart.
    pub fn secret_scope(
        &self,
        caller: SecretParticipant,
        settings: &ToolSettings,
    ) -> Result<SecretScope> {
        let tx = self.connection.unchecked_transaction()?;
        let scope = self.participant(caller, settings)?;
        tx.commit()?;
        Ok(scope)
    }

    /// Require the exact started call and ordinary live work on every
    /// participating endpoint. Only the named direct edge is permitted.
    /// A public reference or a previous successful read conveys no access.
    pub fn secret_facts(
        &self,
        check: SecretInvocation<'_>,
        settings: &ToolSettings,
    ) -> Result<SecretFacts> {
        self.read_secret_facts(check, settings, false)
    }

    /// Revalidate after the command helper bound its process to this
    /// invocation. Never use this for initial admission or a retry.
    pub fn secret_process_facts(
        &self,
        check: SecretInvocation<'_>,
        settings: &ToolSettings,
    ) -> Result<SecretFacts> {
        if !requires_bash(check.call.name()) || check.relative.is_some() {
            return Err(refused());
        }
        self.read_secret_facts(check, settings, true)
    }

    fn read_secret_facts(
        &self,
        check: SecretInvocation<'_>,
        settings: &ToolSettings,
        bound: bool,
    ) -> Result<SecretFacts> {
        let tx = self.connection.unchecked_transaction()?;
        let invocation = tool(&tx, check.invocation)?;
        if invocation.id != check.invocation
            || invocation.session_id != check.caller.session
            || invocation.run_id != check.caller.lease.run_id
            || invocation.state != ToolState::Started
            || invocation.process.is_some() != bound
            || invocation.result_node_id.is_some()
            || invocation.outcome.is_some()
            || invocation.effect != EffectKind::Mutating
            || check.call_id.is_empty()
            || check.call_id.len() > 1024
            || invocation.call_id != check.call_id
            || invocation.name != check.call.name()
            || invocation.arguments != check.call.arguments()
            // A programmatically constructed reference must satisfy the
            // same canonical ID rules as a model-supplied reference.
            || Call::parse(&invocation.name, &invocation.arguments).as_ref() != Some(check.call)
        {
            return Err(refused());
        }
        let caller = self.participant(check.caller, settings)?;
        if !caller.allows(check.call.name())
            || matches!(check.call, Call::Wait(w) if w.peer == check.caller.session
            || !caller.allows(match w.stage {
                WaitStage::Selection | WaitStage::Released => SHARE,
                WaitStage::Offer => REQUEST,
            }))
        {
            return Err(refused());
        }
        // Waiting for a native handoff is an observation. Require the
        // eventual command and sharing policy even before the peer joins.
        // The runtime checks its exact pending assignment separately.
        if let Call::Handoff(handoff) = check.call
            && (handoff.peer() == check.caller.session
                || !caller.allows(RUN)
                || (matches!(handoff, Handoff::Send { .. }) && !caller.allows(SHARE)))
        {
            return Err(refused());
        }
        let relative_scope = if let Some(relative) = check.relative {
            let other_tool = match check.call {
                Call::Share(share) if share.recipient == relative.session => REQUEST,
                Call::Request(request) if request.reference.is_some() => SHARE,
                Call::Handoff(handoff) if handoff.peer() == relative.session => RUN,
                Call::Wait(w) if w.peer == relative.session => match w.stage {
                    WaitStage::Selection | WaitStage::Released => REQUEST,
                    WaitStage::Offer => SHARE,
                },
                _ => return Err(refused()),
            };
            let other = self.participant(relative, settings)?;
            if !other.allows(other_tool)
                || (matches!(check.call, Call::Handoff(Handoff::Receive { .. }))
                    && !other.allows(SHARE))
            {
                return Err(refused());
            }
            // Compare complete ancestry, including the assignment revisions
            // shared by the two paths. Siblings and copied chats cannot match.
            if caller.path[1..] != other.path && other.path[1..] != caller.path {
                return Err(refused());
            }
            Some(other)
        } else {
            if matches!(check.call, Call::Share(_)) {
                return Err(refused());
            }
            None
        };
        tx.commit()?;
        Ok(SecretFacts {
            root: caller.root(),
            caller: check.caller,
            relative: check.relative,
            invocation: check.invocation,
            call_id: invocation.call_id,
            call: check.call.clone(),
            scope: caller,
            relative_scope,
        })
    }

    fn participant(
        &self,
        actor: SecretParticipant,
        settings: &ToolSettings,
    ) -> Result<SecretScope> {
        if settings.validate().is_err() {
            return Err(refused());
        }
        let c = &self.connection;
        // executing_run checks the current epoch and selected branch.
        let running = commands::executing_run(c, actor.lease, false)?;
        if running.session_id != actor.session
            || running.lease() != actor.lease
            || running.pause_requested
            || running.final_response.is_some()
            || answer_record(c, running.id)?.is_some()
            || commands::session_has_unknown(c, actor.session)?
        {
            return Err(refused());
        }
        let mut path: Vec<Level> = Vec::new();
        let mut cursor = actor.session;
        let mut root = None;
        let mut expected_depth = None;
        loop {
            if path.len() >= chat_tools::MAX_CHAT_LEVELS || path.iter().any(|r| r.session == cursor)
            {
                return Err(refused());
            }
            let s = session(c, cursor)?;
            let active = branch(c, s.active_branch)?;
            if s.id != cursor
                || s.archived
                || goals::has_active_goal(c, cursor)?
                || *root.get_or_insert(s.root_id) != s.root_id
                || active.id != s.active_branch
                || active.session_id != s.id
            {
                return Err(refused());
            }
            // A scheduled wake, mail or resolved wait must not gain access
            // through a child. Initial child assignments also have a turn
            // record and are eligible for a separate terminal review.
            let run = if cursor == actor.session {
                Some(running.id)
            } else {
                commands::live_run(c, cursor)?.map(|r| r.id)
            };
            if let Some(id) = run
                && (supersede::goal_run(c, id)?.is_some()
                    || self.run_origin(id)?.is_some_and(|origin| {
                        s.parent_id.is_none()
                            || origin.kind != AgentTurnKind::Work
                            || origin.trigger != AgentTurnTrigger::Initial
                            || origin.mail_started
                            || origin.settled_at.is_some()
                    }))
            {
                return Err(refused());
            }
            let assignment = match (s.parent_id, find_agent(c, s.id)?) {
                (None, None) if s.root_id == s.id && expected_depth.unwrap_or(0) == 0 => None,
                (Some(parent), Some(agent))
                    if agent.id == s.id
                        && agent.parent_id == parent
                        && agent.root_id == s.root_id
                        && s.id != s.root_id
                        && agent.depth > 0
                        && expected_depth.unwrap_or(agent.depth) == agent.depth
                        && agent.branch_id == s.active_branch
                        && agent.state == AgentState::Running
                        && agent.permissions == AgentPermissions::FULL
                        && matches!(
                            agent.workspace,
                            AgentWorkspace::Shared | AgentWorkspace::Worktree { .. }
                        )
                        && agent.assignment_event != 0
                        && s.copied_from.is_none() =>
                {
                    if has_redirect(c, s.id, parent)? {
                        return Err(refused());
                    }
                    expected_depth = Some(agent.depth - 1);
                    Some((agent.assignment_event, agent.revision, agent.parent_goal))
                }
                _ => return Err(refused()),
            };
            let flags = self.chat_tool_flags(s.id)?;
            if flags.flags.validate().is_err() {
                return Err(refused());
            }
            path.push(Level {
                session: s.id,
                branch: s.active_branch,
                metadata: s.metadata_revision,
                environment: s.environment_revision(),
                flags,
                assignment,
            });
            let Some(parent) = s.parent_id else { break };
            cursor = parent;
        }
        // Traverse the general admission path only after excluding cycles.
        require_admission(c, actor.session)?;
        require_execution(c, actor.session, running.branch_id)?;
        let chain: Vec<_> = path
            .iter()
            .map(|level| (!level.flags.flags.is_default()).then(|| level.flags.flags.clone()))
            .collect();
        // Nodes are append-only. Walk the session index backwards from
        // the tail so old chats do not require a full history projection.
        let root_input: Option<String> = c
            .prepare_cached(
                "SELECT id FROM nodes
             WHERE session_id = ?1 AND branch_id = ?2 AND (
                 json_extract(record, '$.payload.type') = 'user_shell' OR
                 (json_extract(record, '$.payload.type') = 'message'
                  AND json_extract(record, '$.payload.data.role') = 'user'))
             ORDER BY ordinal DESC LIMIT 1",
            )?
            .query_row(
                params![
                    cursor.to_string(),
                    path.last().ok_or_else(refused)?.branch.to_string()
                ],
                |r| r.get(0),
            )
            .optional()?;
        let scope = SecretScope {
            caller: actor,
            root_input: root_input
                .map(|id| id.parse().map_err(|_| refused()))
                .transpose()?,
            path,
            filter: ToolFilter::resolve(settings, &chain),
        };
        // A wait by itself cannot authorize a handoff.
        if !PROTECTED
            .into_iter()
            .any(|name| name != WAIT && scope.allows(name))
        {
            return Err(refused());
        }
        Ok(scope)
    }
}

fn has_redirect(c: &Connection, child: SessionId, parent: SessionId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m
         WHERE m.recipient=?1 AND m.sender=?2
           AND m.sequence>coalesce((SELECT consumed FROM mailbox_cursors WHERE session_id=?1),0)
           AND json_extract(m.record,'$.mail.kind')='redirect')",
        params![child.to_string(), parent.to_string()],
        |r| r.get(0),
    )?)
}

fn refused() -> StoreError {
    StoreError::Conflict("Secret request no longer matches active work".into())
}
