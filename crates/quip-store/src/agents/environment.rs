//! Agents whose chat cannot run because its working directory is missing or
//! its environment snapshot cannot be used. Quip pauses such an agent rather
//! than failing it or leaving it waiting unseen, tells its parent how to fix
//! it, and resumes it once its chat can run again.

use super::*;

/// What keeps an agent's chat from running, as a typed refusal of its
/// execution names it. It holds a path or a problem kind, never a variable
/// or value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingProblem {
    /// The directory the chat would run in, its override when it has one,
    /// does not exist.
    MissingDirectory { path: String },
    /// The chat's environment snapshot cannot be used.
    Environment(EnvironmentProblem),
}

impl BindingProblem {
    /// The problem a refusal's detail names, if it names one.
    pub fn from_detail(detail: &ErrorDetail) -> Option<Self> {
        match detail {
            ErrorDetail::MissingWorkingDirectory {
                cwd, cwd_override, ..
            } => Some(Self::MissingDirectory {
                path: cwd_override.clone().unwrap_or_else(|| cwd.clone()),
            }),
            ErrorDetail::EnvironmentUnavailable { problem, .. } => {
                Some(Self::Environment(*problem))
            }
            ErrorDetail::StorageFull { .. }
            | ErrorDetail::GoalOnHold { .. }
            | ErrorDetail::WorkspaceBusy
            | ErrorDetail::Unknown => None,
        }
    }

    /// The kind of problem, without its path, as a log line names it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MissingDirectory { .. } => "working directory missing",
            Self::Environment(problem) => match problem {
                EnvironmentProblem::NotBound => "environment snapshot not bound",
                EnvironmentProblem::Missing => "environment snapshot missing",
                EnvironmentProblem::Unreadable => "environment snapshot unreadable",
                EnvironmentProblem::Invalid => "environment snapshot invalid",
                EnvironmentProblem::InvalidShell => "environment snapshot SHELL invalid",
                EnvironmentProblem::Unknown => "environment snapshot unavailable",
            },
        }
    }

    /// The reason a paused agent's record keeps: the kind, and the path of a
    /// missing directory, cut to the longest reason a record keeps.
    pub fn reason(&self) -> String {
        let reason = match self {
            Self::MissingDirectory { path } => format!("{}: {path}", self.kind()),
            Self::Environment(_) => self.kind().to_owned(),
        };
        if reason.len() <= AGENT_REASON_BYTES {
            return reason;
        }
        let mut end = AGENT_REASON_BYTES;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason[..end].to_owned()
    }
}

/// The agents paused because their chat could not run, by ID, skipping
/// deleted chats.
const ENVIRONMENT_PAUSED: &str = "SELECT json_quote(a.id) FROM agents a
     WHERE a.state = 'paused' AND json_extract(a.record, '$.pause_cause') = 'environment'
       AND a.id > ?1
       AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id = a.id AND s.archived = 1)
     ORDER BY a.id LIMIT ?2";

impl Store {
    /// Pause the agent `id` because its chat cannot run: `problem`. A
    /// pending, waiting or running agent whose turn is not executing pauses
    /// with [`PauseCause::Environment`], which never lowers a pause by the
    /// user or its parent, and so does one paused only because a chat above
    /// it was paused, once that chat's pause has ended. Its parent gets
    /// status mail that names the problem, its fix, and that the agent
    /// resumes on its own after it. An agent already paused for this reason
    /// takes a problem that changed, with a new notice; the same problem
    /// again changes nothing. Returns the agent when it changed, and `None`
    /// when nothing applied: it changed since it was read at
    /// `expected_revision`, it is paused for another reason, or with a chat
    /// above it that is still paused, or finished, or its turn executes.
    pub fn pause_agent_for_environment(
        &mut self,
        id: AgentId,
        expected_revision: Revision,
        problem: &BindingProblem,
        now: TimestampMs,
    ) -> Result<Option<AgentRecord>> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let paused = pause(&tx, &limits, id, expected_revision, problem, now)?;
        crate::txn::commit(tx, "agent.pause_for_environment", self.path.as_deref())?;
        Ok(paused)
    }

    /// Resume the agent `id` if it is paused because its chat could not run,
    /// once the caller found that it can. It is pending again and reads at
    /// its next turn that its pause ended. While a chat above it is paused it
    /// stays paused with that chat and resumes when the chat does. Returns
    /// the agent when it changed.
    pub fn resume_agent_after_environment(
        &mut self,
        id: AgentId,
        now: TimestampMs,
    ) -> Result<Option<AgentRecord>> {
        self.resume_agent_after_environment_with_policy(id, &AgentPolicy::new(String::new()), now)
    }

    /// Retry a repaired assignment under the current child limits. A busy
    /// result leaves the pause in place for the next environment check.
    pub fn resume_agent_after_environment_with_policy(
        &mut self,
        id: AgentId,
        policy: &AgentPolicy,
        now: TimestampMs,
    ) -> Result<Option<AgentRecord>> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let resumed = resume(&tx, &limits, policy, id, now)?;
        crate::txn::commit(tx, "agent.resume_after_environment", self.path.as_deref())?;
        Ok(resumed)
    }

    /// The agents paused because their chat could not run, after `after`, by
    /// ID.
    pub fn environment_paused_agents(
        &self,
        after: Option<AgentId>,
        limit: u32,
    ) -> Result<Vec<AgentId>> {
        query_limit(limit)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            ENVIRONMENT_PAUSED,
            params![after.map(|id| id.to_string()).unwrap_or_default(), limit],
        )
    }
}

/// Whether `id` has a turn whose executor is still running.
fn executing(c: &Connection, id: AgentId) -> Result<bool> {
    Ok(commands::live_run(c, id)?
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting)))
}

fn pause(
    c: &Connection,
    limits: &MailLimits,
    id: AgentId,
    expected_revision: Revision,
    problem: &BindingProblem,
    now: TimestampMs,
) -> Result<Option<AgentRecord>> {
    let mut agent = find_agent(c, id)?.ok_or_else(|| missing_agent(id))?;
    let reason = problem.reason();
    let pausable = match agent.paused_by() {
        Some(PauseCause::Environment) => agent.reason.as_deref() != Some(reason.as_str()),
        // Paused only for a chat above it whose pause has ended, it waits
        // for its next claim like a pending agent.
        Some(PauseCause::Ancestor) => answers::paused_ancestor(c, id)?.is_none(),
        Some(_) => false,
        None => matches!(
            agent.state,
            AgentState::Pending | AgentState::Waiting | AgentState::Running
        ),
    };
    if agent.revision != expected_revision
        || !pausable
        || session(c, id)?.archived
        || executing(c, id)?
    {
        return Ok(None);
    }
    agent.state = AgentState::Paused;
    agent.reason = Some(reason);
    agent.pause_cause = Some(PauseCause::Environment);
    put_agent(c, &mut agent, now)?;
    notices::environment_paused(c, limits, DEFAULT_PENDING_MAIL, &agent, problem, now)?;
    Ok(Some(agent))
}

fn resume(
    c: &Connection,
    limits: &MailLimits,
    policy: &AgentPolicy,
    id: AgentId,
    now: TimestampMs,
) -> Result<Option<AgentRecord>> {
    let Some(mut agent) = find_agent(c, id)? else {
        return Ok(None);
    };
    if agent.paused_by() != Some(PauseCause::Environment) || executing(c, id)? {
        return Ok(None);
    }
    agent.reason = None;
    if answers::paused_ancestor(c, id)?.is_some() {
        // Only the pause of the chat above it is left.
        agent.pause_cause = Some(PauseCause::Ancestor);
        put_agent(c, &mut agent, now)?;
        return Ok(Some(agent));
    }
    policy.require_resume_room(c, &agent)?;
    agent.state = AgentState::Pending;
    agent.pause_cause = None;
    put_agent(c, &mut agent, now)?;
    notices::resumed(
        c,
        limits,
        DEFAULT_PENDING_MAIL,
        &agent,
        notices::Resumer::Environment,
        now,
    )?;
    Ok(Some(agent))
}
