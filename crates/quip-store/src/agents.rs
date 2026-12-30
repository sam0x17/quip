//! Durable delegated session identities, policy snapshots, and lifecycle.

// SQL conditions on a question `q` (a `mail` row) and its context row `qa`
// (`agent_mail`). They are macros so that queries stay compile-time literals.

/// `q` is a question that its sender's own turn asked.
macro_rules! agent_question {
    () => {
        "json_extract(q.record, '$.mail.kind') = 'question'
         AND json_extract(qa.record, '$.origin') = 'agent'"
    };
}

/// No answer names `q`.
macro_rules! unanswered {
    () => {
        "NOT EXISTS(SELECT 1 FROM mail qanswer WHERE qanswer.reply_to = q.id
                    AND json_extract(qanswer.record, '$.mail.kind') = 'answer')"
    };
}

/// The asker has read no later message from the question's recipient other
/// than another question. A reply in any other form, such as guidance typed
/// into the asker's chat or an update, has been seen by the asker. Quip's
/// status mail about the recipient is not a reply.
macro_rules! unreplied {
    () => {
        "NOT EXISTS(SELECT 1 FROM mail qreply
                        JOIN agent_mail qreplya ON qreplya.id = qreply.id
                        JOIN mailbox_cursors qread ON qread.session_id = qreply.recipient
                    WHERE qreply.sender = q.recipient AND qreply.recipient = q.sender
                      AND qreply.sequence <= qread.consumed
                      AND qreplya.first_event > qa.first_event
                      AND json_extract(qreply.record, '$.mail.kind') NOT IN ('question','status'))"
    };
}

/// The asker of `q` stopped waiting for its answer: an answer wait it
/// registered on `q` timed out, as the notice that ended it records, at or
/// after the SQL time `$since`. The question stays open and its answer still
/// reaches the asker, but the asker no longer waits for it unless it
/// registers another wait.
macro_rules! wait_timed_out {
    ($since:literal) => {
        concat!(
            "EXISTS(SELECT 1 FROM mail qt JOIN agent_mail qta ON qta.id = qt.id
                WHERE qt.sender = q.sender AND qt.recipient = q.sender
                  AND json_extract(qta.record, '$.event.kind') = 'wait_timed_out'
                  AND json_extract(qta.record, '$.event.wait.correlation_id') = q.id
                  AND qta.accepted_at >= ",
            $since,
            ")"
        )
    };
}

/// The question's recipient can still answer: its chat is not deleted and it
/// is not cancelled. A finished assignment can only answer a question
/// explicitly opened against that same assignment. A redirect cannot
/// bring back a question retired by an earlier assignment. Check for a
/// terminal state between the question and the current assignment, since
/// fresh questions can arrive before the child reads the redirect.
/// Use the committed state change even if a full mailbox dropped its notice.
macro_rules! answerable {
    () => {
        "NOT EXISTS(SELECT 1 FROM sessions qs WHERE qs.id = q.recipient AND qs.archived = 1)
         AND NOT EXISTS(SELECT 1 FROM agents qr WHERE qr.id = q.recipient
                        AND (qr.state = 'cancelled' OR
                            (qr.state IN ('complete','failed') AND json_extract(qa.record, '$.reopened_assignment')
                             IS NOT coalesce(json_extract(qr.record, '$.assignment_event'), 0))
                         OR (qa.first_event <= json_extract(qr.record, '$.assignment_event')
                             AND EXISTS(SELECT 1 FROM events done
                                         WHERE done.session_id = qr.parent_id
                                           AND done.sequence > qa.first_event
                                           AND done.sequence <= json_extract(qr.record, '$.assignment_event')
                                           AND json_extract(done.event, '$.type') = 'agent_changed'
                                           AND json_extract(done.event, '$.data.id') = qr.id
                                           AND json_extract(done.event, '$.data.state') IN ('complete','failed')))))"
    };
}

/// The asking agent still waits for an answer to `q`. The wait ends with an
/// answer, with a reply in another form that the asker has read, when the
/// recipient can no longer answer, or when an answer wait on `q` timed out.
/// `agent_wait {kind: answer}` stays strict.
macro_rules! awaited {
    () => {
        concat!(agent_question!(), " AND ", reply_outstanding!())
    };
}

/// Conditions shared by a waiting agent and a direct parent follow-up.
/// The caller checks the question kind and who sent it.
macro_rules! reply_outstanding {
    () => {
        concat!(
            answerable!(),
            " AND ",
            unanswered!(),
            " AND ",
            unreplied!(),
            " AND NOT ",
            wait_timed_out!("0")
        )
    };
}

/// The asker of `q` waits for its answer: through a registered answer wait,
/// which a goal's wait also registers, until it times out, or as an agent
/// waiting for an answer to `q` that has read no reply in another form and
/// gave up no wait on `q`.
macro_rules! asker_waiting {
    () => {
        concat!(
            "(EXISTS(SELECT 1 FROM agent_waits qw WHERE qw.session_id = q.sender
                     AND qw.retired = 0 AND json_extract(qw.wait, '$.kind') = 'answer'
                     AND json_extract(qw.wait, '$.correlation_id') = q.id
                     AND NOT (qw.timeout_at IS NOT NULL AND ",
            wait_timed_out!("qw.timeout_at"),
            "))
              OR (EXISTS(SELECT 1 FROM agents qx WHERE qx.id = q.sender
                         AND qx.state = 'waiting'
                         AND json_extract(qx.record, '$.reason') = 'awaiting answer')
                  AND ",
            agent_question!(),
            " AND ",
            unreplied!(),
            " AND NOT ",
            wait_timed_out!("0"),
            "))"
        )
    };
}

/// Mail `m` (with context `a`) replies to a question its recipient sent the
/// sender earlier and still waits on.
macro_rules! replies_to_awaited {
    () => {
        concat!(
            "EXISTS(SELECT 1 FROM mail q JOIN agent_mail qa ON qa.id = q.id
                    WHERE q.sender = m.recipient AND q.recipient = m.sender
                      AND qa.first_event < a.first_event AND ",
            awaited!(),
            ")"
        )
    };
}

/// Mail `m` (with context `a`) counts toward update-only exchanges on its
/// edge: an update, or a status that reports neither an outcome nor a stop,
/// that neither the user nor a sender outside Quip wrote. A child's
/// completion, failure or cancellation, a pause by Quip (after an unknown
/// outcome, or because its chat could not run), mail that will not be read,
/// a wait that timed out, a question nobody would answer, a reminder of one
/// and monitor output or job notices need their recipient's attention. See
/// `delivery::chatter_kind`, which must agree.
macro_rules! chatter_mail {
    () => {
        "json_extract(a.record, '$.origin') NOT IN ('user','external')
         AND (json_extract(m.record, '$.mail.kind') = 'update'
              OR (json_extract(m.record, '$.mail.kind') = 'status'
                  AND coalesce(json_extract(a.record, '$.event.kind'), '')
                      NOT IN ('completed','failed','cancelled','undelivered','held',
                              'wait_timed_out','cycle','reminder','monitor','job_running','job_exited','job_lost')
                  AND NOT (coalesce(json_extract(a.record, '$.event.kind'), '') = 'paused'
                           AND coalesce(json_extract(a.record, '$.event.cause'), '')
                               IN ('system','environment'))))"
    };
}

/// Mail `m` (with context `a`) starts or continues its recipient's turn by
/// itself: any kind that is not quiet, except mail that counts toward
/// update-only exchanges on an edge whose exchanges reached the limit given
/// by the SQL parameter `$limit`. Such mail waits for the next turn that
/// starts for another reason. Once a child finishes, ordinary updates
/// and status notices no longer wake it, even if the final report reset
/// the edge counter. A reminder still belongs to an open question.
///
/// Mail accepted before waking mail existed has no acceptance time and keeps
/// the rule it was accepted under: only a question, answer, redirect or
/// result, or a reply to a question its recipient still waits on, wakes it.
/// An upgrade then starts no turn for old updates in chats left idle.
macro_rules! wakes {
    ($limit:literal) => {
        concat!(
            "coalesce(json_extract(a.record, '$.quiet'), 0) = 0
             AND NOT EXISTS(SELECT 1 FROM agents done
                  WHERE done.id = m.recipient AND done.state IN ('complete','failed')
                    AND json_extract(a.record, '$.reopened_assignment') IS NOT coalesce(json_extract(done.record, '$.assignment_event'), 0)
                    AND NOT (coalesce(json_extract(a.record, '$.event.kind'), '') = 'reminder'
                      AND EXISTS(SELECT 1 FROM mail q JOIN agent_mail qa ON qa.id = q.id
                                 WHERE q.id = json_extract(a.record, '$.event.question')
                                   AND q.recipient = m.recipient
                                   AND json_extract(qa.record, '$.reopened_assignment') = coalesce(json_extract(done.record, '$.assignment_event'), 0)
                                   AND ",
            unanswered!(),
            " AND ",
            asker_waiting!(),
            ")))
             AND (a.accepted_at IS NOT NULL
                  OR json_extract(m.record, '$.mail.kind') IN ('question','answer','redirect','result')
                  OR ",
            replies_to_awaited!(),
            ")
             AND NOT (",
            chatter_mail!(),
            "
                      AND EXISTS(SELECT 1 FROM agent_edges e
                                 WHERE ((e.parent_id = m.sender AND e.child_id = m.recipient)
                                        OR (e.parent_id = m.recipient AND e.child_id = m.sender))
                                   AND e.chatter >= ",
            $limit,
            "))"
        )
    };
}

/// Mail `m`, in its recipient's mailbox `b`, is still to be answered: it is
/// not consumed yet, or a turn staged it and stopped before its model
/// replied. Staged mail that an answer run the user stopped already showed
/// waits for new mail or the user's resume, so Escape ends that answer run.
macro_rules! answer_wanted {
    () => {
        "m.sequence > b.read
         AND (m.sequence > b.consumed
              OR NOT EXISTS(SELECT 1 FROM agent_turns st
                            WHERE st.session_id = m.recipient AND st.mail_started = 1
                              AND st.kind = 'answer' AND st.settled = 1 AND st.responded = 1
                              AND st.started_at = (SELECT max(sn.started_at) FROM agent_turns sn
                                                   WHERE sn.session_id = m.recipient
                                                     AND sn.mail_started = 1)))"
    };
}

// The same assignments fill the terminal's activity list and consume
// child slots. A pause request takes effect at the executor's boundary.
macro_rules! active_assignment {
    () => {
        "a.state NOT IN ('complete','cancelled','failed')
         AND (r.id IS NOT NULL OR a.state IN ('pending','running','waiting'))"
    };
}

mod answers;
mod child_model;
pub use child_model::ChildFollowUp;
pub(super) mod delivery;
mod environment;
mod external;
pub(crate) mod jobs;
mod listing;
mod mail;
mod notices;
mod obligations;
pub(super) mod recovery;
pub(super) mod secret_use;
mod surfaces;
pub(super) mod wake_timers;
pub use external::{external_mail_id, external_reply_node_id};
pub use jobs::{JobAdmission, JobEnding, JobLimits, NewJob};
pub use obligations::FinalReply;
pub use surfaces::{AgentListEntry, InboxQuery, MailView};
pub(super) mod turns;
pub(super) use mail::{consumed as mail_consumed, validate_context as validate_mail_context};

pub use answers::RunFence;
pub(crate) use answers::{
    answer_keeps_queue, answer_record, count_answer_request, end_answer, request_boundary_pause,
    run_resumed, settle_unrun,
};
pub use environment::BindingProblem;

use crate::*;
use delivery::MailLimits;
use quip_types::ContextRequest;
use std::num::NonZeroU16;

const MAX_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;
/// The default limit on a session's unread messages, which status mail sent
/// outside an agent command measures its headroom against.
const DEFAULT_PENDING_MAIL: u16 = 256;

/// The runtime derives this from the authenticated entry point. It is not a
/// field the model or client may select in an AgentRequest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum AgentActor {
    User,
    Session { id: SessionId, lease: RunLease },
    Controller,
}

/// The local windows available to an agent at registration. These are
/// policy inputs, not part of the caller's command or its replay hash.
#[derive(Clone, Debug)]
pub enum ContextGrantTable {
    Ready {
        fallback: bool,
        offered: Vec<u64>,
        default: u64,
        full: u64,
        minimum: u64,
        model_limit: u64,
    },
    Stopped {
        model_limit: u64,
    },
}

impl ContextGrantTable {
    fn resolve(&self, requested: ContextRequest) -> Result<(ContextGrant, Option<u64>)> {
        use ContextRequest::{Default, Full, Tokens};
        let (window_tokens, preference) = match self {
            Self::Stopped { model_limit } if *model_limit > 0 => match requested {
                Default => (None, None),
                Full => (None, Some(*model_limit)),
                Tokens(count) => {
                    return Err(StoreError::Invalid(format!(
                        "Not started: the local engine is stopped, so Quip cannot size a {count}-token window now. Use default or full, or start the engine. Nothing was changed."
                    )));
                }
            },
            Self::Ready {
                offered,
                default,
                full,
                minimum,
                model_limit,
                ..
            } if *minimum > 0 && minimum <= full && default <= full && full <= model_limit => {
                match requested {
                    Default if default < minimum => {
                        return Err(StoreError::Invalid(format!(
                            "Auto is too small for the saved prompt. Choose a child window of at least {minimum} tokens."
                        )));
                    }
                    Default => (Some(*default), None),
                    // Save a larger ordinary grant when following Auto would
                    // shrink it. Never turn Full into a dedicated 1M request.
                    Full if full > default => (Some(*full), Some(*full)),
                    Full => (Some(*full), Some(*model_limit)),
                    Tokens(count) if count < *minimum => {
                        return Err(StoreError::Invalid(format!(
                            "context {count} is below the smallest usable window, {minimum}"
                        )));
                    }
                    Tokens(count) => {
                        let limit = count.min(*full);
                        let window = offered
                            .iter()
                            .copied()
                            .filter(|value| (*minimum..=limit).contains(value))
                            .max()
                            .ok_or_else(|| {
                                StoreError::Invalid(
                                    "no available child window fits the requested context".into(),
                                )
                            })?;
                        (Some(window), Some(window))
                    }
                }
            }
            _ => {
                return Err(StoreError::Invalid(
                    "the local engine has no usable child context window".into(),
                ));
            }
        };
        Ok((
            ContextGrant {
                fallback: requested == Full && matches!(self, Self::Ready { fallback: true, .. }),
                requested,
                window_tokens,
            },
            // The grant records the requested size. Only an explicit
            // chat preference may trigger an exclusive 1M reload. At
            // that ceiling the child follows the ordinary plan until
            // the user chooses a window, even after a relaunch.
            preference.filter(|tokens| *tokens != FULL_CONTEXT_TOKENS),
        ))
    }
}

/// A single resolved spawn request from the runtime's model catalog. This
/// never comes from the caller and is absent from the command replay hash.
#[derive(Clone, Debug)]
pub struct ChildModelSelection {
    pub parent_revision: u64,
    pub parent_model: String,
    pub preferences: ChatModelPreferences,
    pub external: bool,
    /// Authorization for this spawn from a trusted user decision.
    pub approved: bool,
}

#[derive(Clone, Debug)]
pub struct AgentPolicy {
    /// Pick a display name only after matching any existing spawn receipt.
    pub automatic_name: bool,
    /// Report status changes of this approved memory reviewer without
    /// starting an unsolicited model turn in the parent.
    pub quiet_review: Option<SessionId>,
    pub child_model: Option<ChildModelSelection>,
    /// One model-issued request to an existing child, checked by the runtime.
    pub follow_up: Option<Box<ChildFollowUp>>,
    /// For a child using the daemon's current default model.
    pub context_grants: Option<ContextGrantTable>,
    /// An inherited selection can point to a different local model or
    /// an external provider. Never size it against the default.
    pub context_by_model: std::collections::BTreeMap<String, ContextGrantTable>,
    pub max_fan_out: NonZeroU16,
    /// The runtime supplies the resolved bound. Callers without a plan
    /// use the same fan-out at every depth.
    pub root_fan_out: Option<NonZeroU16>,
    pub root_descendants: NonZeroU16,
    pub max_depth: NonZeroU16,
    pub max_pending_mail: NonZeroU16,
    /// The settings ceiling, which the runtime applies to every agent live.
    /// It only decides whether a child may be started at all: a child's
    /// stored permissions are bounded by its parent's, or by full access
    /// under a root chat, so a later widening reaches it.
    pub root_permissions: AgentPermissions,
    pub model: String,
    /// The local engine can admit new turns.
    pub engine_available: bool,
    /// The daemon has an executor for chats that use an external provider.
    pub provider_wakes: bool,
    /// What child mail does to a root chat the user paused.
    pub paused_root: PausedRootMail,
}

enum ChildCapacity {
    Available(u16),
    Full(String),
}

impl AgentPolicy {
    pub fn new(model: String) -> Self {
        Self {
            automatic_name: false,
            quiet_review: None,
            child_model: None,
            follow_up: None,
            context_grants: None,
            context_by_model: Default::default(),
            max_fan_out: NonZeroU16::new(4).unwrap(),
            root_fan_out: None,
            root_descendants: quip_types::AgentSettings::root_descendants(1),
            max_depth: NonZeroU16::new(2).unwrap(),
            max_pending_mail: NonZeroU16::new(DEFAULT_PENDING_MAIL).unwrap(),
            root_permissions: AgentPermissions::FULL,
            model,
            engine_available: true,
            provider_wakes: false,
            paused_root: PausedRootMail::Hold,
        }
    }

    pub fn mail_view(&self) -> MailView {
        MailView {
            engine_available: self.engine_available,
            provider_wakes: self.provider_wakes,
            paused_root: self.paused_root,
        }
    }

    fn can_add_depth(&self, parent_depth: u16) -> bool {
        parent_depth < self.max_depth.get()
    }

    /// A parked assignment releases both slots. When resuming during a
    /// one-turn answer, count the other assignments only: the child may
    /// already be visible as an active agent while it answers.
    fn child_capacity(
        &self,
        agent_db: Option<&Connection>,
        parent: SessionId,
        root: SessionId,
        resuming: Option<AgentId>,
    ) -> Result<ChildCapacity> {
        let limit = if parent == root {
            self.root_fan_out.unwrap_or(self.max_fan_out)
        } else {
            self.max_fan_out
        };
        let (siblings, descendants): (i64, i64) = match agent_db {
            Some(db) => db
                .prepare_cached(concat!(
                    "SELECT count(*) FILTER (WHERE a.parent_id = ?1), count(*)
                     FROM agents a LEFT JOIN runs r ON r.session_id=a.id AND r.branch_id=a.branch_id
                       AND r.state NOT IN ('completed','cancelled') AND r.state IN ('running','waiting')
                     WHERE a.root_id = ?2 AND (?3 IS NULL OR a.id != ?3) AND ",
                    active_assignment!()
                ))?
                .query_row(
                    params![parent.to_string(), root.to_string(), resuming.map(|id| id.to_string())],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?,
            None => (0, 0),
        };
        let direct = i64::from(limit.get()) - siblings;
        let family = i64::from(self.root_descendants.get()) - descendants;
        Ok(if direct <= 0 {
            ChildCapacity::Full(active_agents(siblings, limit.get()))
        } else if family <= 0 {
            ChildCapacity::Full(format!(
                "this chat already has {descendants} active descendants (limit {})",
                self.root_descendants
            ))
        } else {
            ChildCapacity::Available(u16::try_from(direct.min(family)).expect("bounded by fan-out"))
        })
    }

    fn require_resume_room(&self, c: &Connection, child: &AgentRecord) -> Result<()> {
        if let ChildCapacity::Full(reason) =
            self.child_capacity(Some(c), child.parent_id, child.root_id, Some(child.id))?
        {
            return Err(StoreError::Busy(format!("Not resumed: {reason}.")));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentExecution {
    pub outcome: AgentOutcome,
    pub disposition: CommandDisposition,
}

impl Store {
    /// Remaining direct children under the current admission and tree limits.
    /// This reserves nothing. A specific child's permissions, workspace and
    /// model still need to be checked when it starts.
    pub fn agent_spawn_room(&self, parent: SessionId, policy: &AgentPolicy) -> Result<u16> {
        let tx = self.connection.unchecked_transaction()?;
        let chat = session(&tx, parent)?;
        if !policy.root_permissions.spawn {
            return Ok(0);
        }
        let root = chat.root_id;
        let delegated = chat.parent_id.is_some();
        let active_schema = schema_available(&tx)?;
        // Check the entire chain before inspecting permissions. Finished
        // assignments can have large results that this query never needs.
        let admission = check_admission(&tx, chat, |id| {
            if !active_schema || id == root {
                return Ok(None);
            }
            let row: Option<String> = tx
                .prepare_cached(
                    "SELECT json_array(state, parent_id, parent_goal) FROM agents WHERE id = ?1",
                )?
                .query_row([id.to_string()], |row| row.get(0))
                .optional()?;
            row.as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(Into::into)
        });
        match admission {
            Err(StoreError::Busy(_) | StoreError::Conflict(_)) => return Ok(0),
            other => other?,
        }
        if delegated {
            if !active_schema {
                return Ok(0);
            }
            let depth: Option<u16> = tx
                .prepare_cached(
                    "SELECT depth FROM agents WHERE id = ?1
                     AND json_extract(record, '$.permissions.spawn') = 1",
                )?
                .query_row([parent.to_string()], |row| row.get(0))
                .optional()?;
            if depth.is_none_or(|depth| !policy.can_add_depth(depth)) {
                return Ok(0);
            }
        }
        Ok(
            match policy.child_capacity(active_schema.then_some(&tx), parent, root, None)? {
                ChildCapacity::Available(room) => room,
                ChildCapacity::Full(_) => 0,
            },
        )
    }

    /// Commit a child or mail operation under the same write reservation as
    /// ordinary session creation, event publication, and the success receipt.
    /// A replay never recreates a branch or accepts another mailbox position.
    pub fn execute_agent(
        &mut self,
        request: &AgentRequest,
        actor: AgentActor,
        policy: &AgentPolicy,
        blobs: &BlobStore,
        now: TimestampMs,
    ) -> Result<AgentExecution> {
        let hash = intent_hash(&(actor, &request.command))?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(outcome) = receipt(&tx, request.id, &hash)? {
            return Ok(AgentExecution {
                outcome,
                disposition: CommandDisposition::Replayed,
            });
        }
        sql_integer(now)?;
        if policy.root_permissions != AgentPermissions::FULL
            && let Some(target) = child_model::follow_up(&tx, actor, request)?
            && policy.follow_up.as_deref() != Some(&target)
        {
            return Err(StoreError::Conflict(
                "The assignment or model changed. Request fresh approval for this follow-up".into(),
            ));
        }
        let before = last_sequence(&tx)?;
        let result = match &request.command {
            AgentCommand::Spawn(spec) => AgentCommandResult::Agent(Box::new(spawn(
                &tx,
                self.path.as_deref(),
                actor,
                policy,
                spec,
                now,
            )?)),
            AgentCommand::Update {
                id,
                expected_revision,
                state,
                reason,
                result,
            } => AgentCommandResult::Agent(Box::new(update(
                &tx,
                &limits,
                policy,
                actor,
                *id,
                *expected_revision,
                Changes {
                    state: *state,
                    reason: reason.clone(),
                    result: result.as_deref().cloned(),
                },
                blobs,
                now,
            )?)),
            AgentCommand::Wake { id } => {
                AgentCommandResult::Agent(Box::new(wake(&tx, actor, *id, now)?))
            }
            AgentCommand::FollowUp { id, mail } => {
                let (result, accepted) = answers::follow_up(
                    &tx,
                    &limits,
                    actor,
                    policy,
                    blobs,
                    *id,
                    mail.as_deref(),
                    now,
                )?;
                if let Some(accepted) = accepted
                    && accepted.disposition == CommandDisposition::Replayed
                {
                    let outcome = AgentOutcome {
                        command_id: request.id,
                        first_event: accepted.first_event,
                        last_event: accepted.last_event,
                        result,
                    };
                    write_receipt(&tx, &hash, &outcome)?;
                    crate::txn::commit(tx, "agent.command", self.path.as_deref())?;
                    return Ok(AgentExecution {
                        outcome,
                        disposition: CommandDisposition::Replayed,
                    });
                }
                result
            }
            AgentCommand::SendMail(item) => {
                let accepted = mail::send(&tx, &limits, actor, policy, blobs, item, now, false)?;
                let outcome = AgentOutcome {
                    command_id: request.id,
                    first_event: accepted.first_event,
                    last_event: accepted.last_event,
                    result: AgentCommandResult::Mail(Box::new(accepted.envelope)),
                };
                write_receipt(&tx, &hash, &outcome)?;
                crate::txn::commit(tx, "agent.send_mail", self.path.as_deref())?;
                return Ok(AgentExecution {
                    outcome,
                    disposition: accepted.disposition,
                });
            }
        };
        let outcome = AgentOutcome {
            command_id: request.id,
            first_event: increment(before)?,
            last_event: last_sequence(&tx)?,
            result,
        };
        write_receipt(&tx, &hash, &outcome)?;
        crate::txn::commit(tx, "agent.command", self.path.as_deref())?;
        Ok(AgentExecution {
            outcome,
            disposition: CommandDisposition::Applied,
        })
    }

    pub fn preflight_agent_spawn(
        &self,
        actor: AgentActor,
        policy: &AgentPolicy,
        spec: &SpawnAgent,
    ) -> Result<()> {
        check_spawn(&self.connection, actor, policy, spec)?;
        Ok(())
    }

    pub fn replay_agent(
        &self,
        id: CommandId,
        command: &AgentCommand,
        actor: AgentActor,
    ) -> Result<Option<AgentOutcome>> {
        receipt(&self.connection, id, &intent_hash(&(actor, command))?)
    }

    /// Set the rate limits on turns that agent mail starts. The runtime sets
    /// them once when it opens the journal.
    pub fn set_mail_limits(&mut self, limits: MailLimits) {
        self.limits = limits;
    }

    pub fn mail_limits(&self) -> MailLimits {
        self.limits
    }

    /// Record Quip's own status mail from `from` to `to`, unless the same
    /// report under `key` was already sent. Returns its ID, or `None` when
    /// the recipient cannot receive it.
    pub fn send_status(
        &mut self,
        from: SessionId,
        to: SessionId,
        event: MailEvent,
        key: &str,
        now: TimestampMs,
    ) -> Result<Option<MailId>> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !schema_available(&tx)? {
            return Ok(None);
        }
        let id = notices::send_status(
            &tx,
            &limits,
            DEFAULT_PENDING_MAIL,
            (from, to),
            event,
            key,
            now,
        )?;
        crate::txn::commit(tx, "agent.send_status", self.path.as_deref())?;
        Ok(id)
    }

    /// Where a message that replies to `reply_to` and names no recipient
    /// goes: the other participant of the message it replies to.
    pub fn reply_recipient(&self, sender: SessionId, reply_to: MailId) -> Result<SessionId> {
        mail::reply_recipient(&self.connection, sender, reply_to)
    }

    /// The envelope of the mail batch `id` is about to read at
    /// `now`, or `None` where agent mail does not exist.
    pub fn mail_envelope(
        &self,
        id: SessionId,
        items: &[AgentInboxItem],
        now: TimestampMs,
    ) -> Result<Option<MailEnvelope>> {
        obligations::envelope(&self.connection, id, items, now)
    }

    /// What a compaction checkpoint of `id` restates after the model's
    /// summary: the questions it owes and awaits, its child agents, and how
    /// much of the mail it sent is held. `None` when there is nothing to say.
    pub fn checkpoint_notes(&self, id: SessionId) -> Result<Option<String>> {
        let snapshot = self.connection.unchecked_transaction()?;
        obligations::checkpoint_notes(&snapshot, id)
    }

    /// The whole messages `mail`, for `agent_mail_read`: each one `id` sent,
    /// or received and has already been shown. Anything else is refused,
    /// naming it, and nothing is read.
    pub fn read_agent_mail(&self, id: SessionId, mail: &[MailId]) -> Result<Vec<AgentInboxItem>> {
        mail::read_whole(&self.connection, id, mail)
    }

    /// Mark elapsed timers ready and send the notices due at `now`. A
    /// delegation timeout wakes its waiter. The idle recipient of a
    /// question whose asker waits gets cycle notices when each waits for the
    /// other, and reminders otherwise. Returns when the next notice is due,
    /// for the scheduler's timer. A retry sends nothing twice.
    pub fn send_due_agent_notices(&mut self, now: TimestampMs) -> Result<Option<TimestampMs>> {
        self.send_due_agent_notices_with_jobs(now, 0)
    }

    /// Also schedule reminders for detached shell commands. Zero disables
    /// these reminders without affecting wake timers or job completion mail.
    pub fn send_due_agent_notices_with_jobs(
        &mut self,
        now: TimestampMs,
        minutes: u16,
    ) -> Result<Option<TimestampMs>> {
        sql_integer(now)?;
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut next = obligations::send_due(&tx, &limits, now)?;
        if let Some(due) = jobs::remind(&tx, &limits, now, minutes)? {
            next = Some(next.map_or(due, |other| other.min(due)));
        }
        crate::txn::commit(tx, "agent.send_notices", self.path.as_deref())?;
        Ok(next)
    }

    /// Send the final response that ended `run_id` to a waiting asker or
    /// the parent that requested this reply. The segment must have read
    /// the question or a notice about it and sent the asker nothing.
    /// Returns the answer's ID. A retry sends nothing twice.
    pub fn capture_reply(
        &mut self,
        run_id: RunId,
        reply: &FinalReply,
        policy: &AgentPolicy,
        now: TimestampMs,
    ) -> Result<Option<MailId>> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = run(&tx, run_id)?.session_id;
        let id = obligations::capture(&tx, &limits, policy, (session, run_id), reply, now)?;
        crate::txn::commit(tx, "agent.capture_reply", self.path.as_deref())?;
        Ok(id)
    }

    /// Where an answer from `sender` that names neither a recipient nor a
    /// question goes, and the question it answers: the only open question
    /// anyone asked `sender`. A retry of the answer already accepted as
    /// `mail` gets what it was bound to.
    pub fn implicit_answer(&self, sender: SessionId, mail: MailId) -> Result<(SessionId, MailId)> {
        mail::implicit_answer(&self.connection, sender, mail)
    }

    pub fn get_agent(&self, id: AgentId) -> Result<AgentRecord> {
        find_agent(&self.connection, id)?.ok_or_else(|| missing_agent(id))
    }

    pub fn agent_card(&self, id: AgentId) -> Result<Option<AgentCard>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let result = self
            .connection
            .prepare_cached(
                "SELECT substr(json_extract(a.record, '$.objective'), 1, 512), a.state,
                        substr(coalesce(json_extract(p.record, '$.model'),
                                        json_extract(a.record, '$.model')), 1, 256),
                        json_extract(a.record, '$.updated_at')
                 FROM agents a LEFT JOIN chat_model_preferences p ON p.session_id = a.id
                 WHERE a.id = ?1",
            )?
            .query_row([id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    read_u64(row, 3)?,
                ))
            })
            .optional()?;
        result
            .map(|(objective, state, model, updated_at)| {
                Ok(AgentCard {
                    objective,
                    state: serde_json::from_value(serde_json::Value::String(state))?,
                    model,
                    updated_at,
                })
            })
            .transpose()
    }

    pub fn goal_child_states(&self, id: GoalId) -> Result<Vec<(AgentId, AgentState)>> {
        goal_child_states(&self.connection, id)
    }

    /// Stop the direct assignments shown by the terminal and their subtrees.
    /// A state change may advance the revision while the key is in flight.
    /// A new assignment, even on the same child, invalidates the whole stop.
    /// The count covers newly cancelled direct assignments only.
    pub fn cancel_active_agents(
        &mut self,
        session_id: SessionId,
        assignments: &[(AgentId, EventSequence)],
        now: TimestampMs,
    ) -> Result<u32> {
        if assignments.is_empty() || assignments.len() > usize::from(AgentSettings::MAX_FAN_OUT) {
            return Err(StoreError::Invalid(
                "Invalid number of agents to stop.".into(),
            ));
        }
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        commands::writable_session(&tx, session_id)?;
        let mut seen = std::collections::BTreeSet::new();
        let mut cancelled = 0;
        for &(id, assignment) in assignments {
            if !seen.insert(id) {
                return Err(StoreError::Invalid(
                    "Duplicate agent in stop request.".into(),
                ));
            }
            let mut child = find_agent(&tx, id)?.ok_or_else(|| missing_agent(id))?;
            if child.parent_id != session_id || child.assignment_event != assignment {
                return Err(StoreError::Conflict(
                    "The agent assignments changed. Review /agents before stopping them.".into(),
                ));
            }
            if child.state.is_terminal() {
                continue;
            }
            // The keyboard stop itself tells the user. Sending cancellation
            // mail or resolving a wait on this child would restart the chat.
            retire_child_wait(&tx, &child)?;
            child.state = AgentState::Cancelled;
            child.pause_cause = None;
            child.reason = Some("Stopped by the user".into());
            put_agent(&tx, &mut child, now)?;
            cancel_children(&tx, Some(id), None, now)?;
            cancelled += 1;
        }
        crate::txn::commit(tx, "agent.cancel_active", self.path.as_deref())?;
        Ok(cancelled)
    }

    pub fn agent_turn_permitted(&self, id: SessionId, branch: BranchId) -> Result<bool> {
        let Some(agent) = find_agent(&self.connection, id)? else {
            return Ok(true);
        };
        Ok(agent.branch_id == branch && agent.state == AgentState::Running)
    }

    /// What the scheduler does to an executing run: let it run, pause it at
    /// its next boundary, or stop it.
    pub fn run_fence(&self, run_id: RunId) -> Result<RunFence> {
        let run = run(&self.connection, run_id)?;
        if !matches!(run.state, RunState::Running | RunState::Waiting) {
            return Ok(RunFence::None);
        }
        answers::fence(&self.connection, &run)
    }

    /// The answer run executing in `run_id`, while its turn is unsettled.
    pub fn answer_run(&self, run_id: RunId) -> Result<Option<AnswerRun>> {
        answer_record(&self.connection, run_id)
    }

    /// The text that opens the mail of the answer run in `run_id`.
    pub fn answer_framing(&self, run_id: RunId) -> Result<Option<String>> {
        let Some(record) = answer_record(&self.connection, run_id)? else {
            return Ok(None);
        };
        let session_id = run(&self.connection, run_id)?.session_id;
        let agent = find_agent(&self.connection, session_id)?;
        answers::framing(&self.connection, session_id, agent.as_ref(), &record).map(Some)
    }

    /// Let the answer run in `run_id` use only the agent read and mail
    /// tools, because the agent's worktree is gone.
    pub fn answer_with_mail_only(&mut self, run_id: RunId) -> Result<()> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(mut record) = answer_record(&tx, run_id)? {
            record.tools = AnswerTools::MailOnly;
            tx.execute(
                "UPDATE agent_turns SET wake = ?2 WHERE run_id = ?1",
                params![run_id.to_string(), json(&record)?],
            )?;
        }
        crate::txn::commit(tx, "agent.answer_with_mail_only", self.path.as_deref())?;
        Ok(())
    }

    /// Whether the answer run in `run_id` already ended, as its executor's
    /// end records: the run it resumed is restored, or the run it began is
    /// complete, and only its turn is left to settle.
    pub fn answer_run_ended(&self, run_id: RunId) -> Result<bool> {
        answers::ended(&self.connection, run_id)
    }

    /// End the answer run in the stopped run `run_id`, as its executor
    /// would have: restore the run it resumed, or complete the run it began.
    pub fn end_stopped_answer_run(&mut self, run_id: RunId, now: TimestampMs) -> Result<Run> {
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = run(&tx, run_id)?;
        let run = if matches!(run.state, RunState::Running | RunState::Waiting) {
            run
        } else {
            end_answer(&tx, run, now)?
        };
        crate::txn::commit(tx, "agent.end_stopped_answer_run", self.path.as_deref())?;
        Ok(run)
    }

    /// Tell the agents whose mail to the session of `run_id` is unread that
    /// it is held, if the run left the session in a state that holds mail.
    /// `paused_root` says whether a root the user paused holds its mail.
    pub fn notify_held_senders(
        &mut self,
        run_id: RunId,
        engine_available: bool,
        paused_root: PausedRootMail,
        now: TimestampMs,
    ) -> Result<()> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        answers::notify_held(&tx, &limits, run_id, engine_available, paused_root, now)?;
        crate::txn::commit(tx, "agent.notify_held_senders", self.path.as_deref())?;
        Ok(())
    }

    pub fn agent_parent_ready(&self, agent: &AgentRecord) -> Result<bool> {
        match require_agent_parent(&self.connection, agent) {
            Ok(()) => Ok(true),
            Err(StoreError::Busy(_) | StoreError::Conflict(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn has_pending_agent_children(&self, id: AgentId) -> Result<bool> {
        has_pending_children(&self.connection, id)
    }

    /// List the parent's direct delegated sessions, including finished ones.
    pub fn list_agents(
        &self,
        parent: SessionId,
        after: Option<AgentId>,
        limit: u32,
    ) -> Result<Vec<AgentRecord>> {
        query_limit(limit)?;
        session(&self.connection, parent)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            "SELECT record FROM agents WHERE parent_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
            params![
                parent.to_string(),
                after.map(|id| id.to_string()).unwrap_or_default(),
                limit
            ],
        )
    }
}

fn has_pending_children(connection: &Connection, id: AgentId) -> Result<bool> {
    if !schema_available(connection)? {
        return Ok(false);
    }
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE parent_id = ?1 AND state NOT IN ('complete','failed','cancelled'))",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

/// Registration is serialized with session creation. Keep names unique
/// within a family even when two branches start children concurrently.
fn automatic_name(tx: &Connection, root: SessionId, active_schema: bool) -> Result<String> {
    const NAMES: &[&str] = &[
        "Aristotle",
        "Beauvoir",
        "Boltzmann",
        "Boole",
        "Camus",
        "Chalmers",
        "Churchland",
        "Clark",
        "Confucius",
        "Dennett",
        "Descartes",
        "Dijkstra",
        "Diogenes",
        "Gödel",
        "Hegel",
        "Hinton",
        "Hume",
        "Kant",
        "Kierkegaard",
        "Knuth",
        "Korsgaard",
        "Lamport",
        "Laozi",
        "LeCun",
        "Leibniz",
        "Locke",
        "Lovelace",
        "Merleau-Ponty",
        "Metzinger",
        "Nagel",
        "Nakamoto",
        "Nietzsche",
        "Parfit",
        "Plato",
        "Popper",
        "Putnam",
        "Rawls",
        "Rousseau",
        "Russell",
        "Sartre",
        "Searle",
        "Socrates",
        "Spinoza",
        "Turing",
        "Wittgenstein",
    ];
    // The first event is SessionCreated. Renaming a child reserves its
    // current name without putting the original back into the draw.
    let mut used = std::collections::HashSet::new();
    if active_schema {
        let mut query = tx.prepare_cached(
            "SELECT json_extract(s.record, '$.name'),
                    CASE WHEN s.metadata_revision > 0 THEN
                        (SELECT json_extract(event, '$.data.name') FROM events
                         WHERE session_id=a.id ORDER BY sequence LIMIT 1)
                    END
             FROM agents a JOIN sessions s ON a.id=s.id WHERE a.root_id=?1",
        )?;
        let mut rows = query.query([root.to_string()])?;
        while let Some(row) = rows.next()? {
            used.insert(row.get::<_, String>(0)?.to_lowercase());
            if let Some(original) = row.get::<_, Option<String>>(1)? {
                used.insert(original.to_lowercase());
            }
        }
    }
    // Draw without replacement in each round, including across restarts.
    // Keep earlier agents distinguishable when the pool wraps.
    for round in 1..=1 + used.len() / NAMES.len() {
        let available: Vec<_> = NAMES
            .iter()
            .map(|&name| {
                if round == 1 {
                    name.to_owned()
                } else {
                    format!("{name} {round}")
                }
            })
            .filter(|name| !used.contains(&name.to_lowercase()))
            .collect();
        if !available.is_empty() {
            return Ok(tx.query_row(
                "SELECT value FROM json_each(?1) ORDER BY random() LIMIT 1",
                [json(&available)?],
                |row| row.get(0),
            )?);
        }
    }
    unreachable!("a finite family cannot exhaust every round")
}

fn spawn(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    actor: AgentActor,
    policy: &AgentPolicy,
    spec: &SpawnAgent,
    now: TimestampMs,
) -> Result<AgentRecord> {
    let SpawnAdmission {
        parent,
        parent_goal,
        depth,
        route,
        active_schema,
    } = check_spawn(tx, actor, policy, spec)?;
    let cwd = workspace(&parent, spec)?;
    commands::apply(
        tx,
        &Command::CreateSession {
            id: spec.id,
            branch_id: spec.branch_id,
            parent_id: Some(parent.id),
            cwd,
            name: if policy.automatic_name {
                automatic_name(tx, parent.root_id, active_schema)?
            } else {
                spec.name.clone()
            },
            environment: parent.environment,
            tools: None,
        },
        now,
    )?;
    // Activating agents includes chat preferences. Do it once, so
    // a new journal needs only one migration backup inside this write.
    if !active_schema {
        schema::activate_agents(tx, path)?;
    }
    chat_models::for_child(tx, spec.id, &route.preferences)?;
    // A child working in its parent's directory also runs where the parent
    // does; a worktree child has a directory of its own.
    if matches!(
        spec.workspace,
        AgentWorkspace::Research | AgentWorkspace::Shared
    ) && let Some(cwd_override) = parent
        .binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.as_deref())
    {
        environment_binding::inherit_override(tx, path, spec.id, parent.id, cwd_override, now)?;
    }
    let agent = AgentRecord {
        context: route.context,
        id: spec.id,
        parent_id: parent.id,
        root_id: parent.root_id,
        branch_id: spec.branch_id,
        parent_goal,
        depth,
        objective: spec.objective.clone(),
        model: route.model,
        model_approval_required: route.approval_required,
        permissions: spec.permissions,
        workspace: spec.workspace.clone(),
        state: AgentState::Pending,
        reason: None,
        result: None,
        revision: 1,
        created_at: now,
        updated_at: now,
        assignment_event: last_sequence(tx)?,
        pause_cause: None,
    };
    tx.execute(
        "INSERT INTO agents(id, parent_id, root_id, branch_id, parent_goal, depth, state, revision, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', 1, ?7)",
        params![
            agent.id.to_string(), agent.parent_id.to_string(), agent.root_id.to_string(),
            agent.branch_id.to_string(), agent.parent_goal.map(|id| id.to_string()),
            agent.depth, json(&agent)?,
        ],
    )?;
    emit(
        tx,
        parent.id,
        Event::AgentChanged(Box::new(agent.clone())),
        now,
    )?;
    Ok(agent)
}

struct SpawnAdmission {
    parent: Session,
    parent_goal: Option<GoalId>,
    depth: u16,
    route: child_model::SpawnModel,
    active_schema: bool,
}

fn check_spawn(
    tx: &Connection,
    actor: AgentActor,
    policy: &AgentPolicy,
    spec: &SpawnAgent,
) -> Result<SpawnAdmission> {
    require_sender(tx, actor, spec.parent_id, Purpose::Work)?;
    validate_text(&spec.objective, 65_536, "agent objective")?;
    let parent = session(tx, spec.parent_id)?;
    let parent_goal = match actor {
        AgentActor::Session { lease, .. } => {
            let running_goal = goals::goal_for_executor(tx, parent.id, lease)?;
            if spec.parent_goal.is_some() && spec.parent_goal != running_goal {
                return Err(StoreError::Invalid(
                    "the parent goal must own the delegating executor".into(),
                ));
            }
            running_goal
        }
        _ => spec.parent_goal,
    };
    if let Some(goal) = parent_goal {
        require_parent_goal(tx, parent.id, goal)?;
    }
    let registered_parent = find_agent(tx, parent.id)?;
    let (parent_depth, inherited) = match registered_parent.as_ref() {
        Some(agent) => (agent.depth, agent.permissions),
        None if parent.parent_id.is_none() => (0, AgentPermissions::FULL),
        None => {
            return Err(StoreError::Invalid(
                "delegation requires a registered parent or a root chat".into(),
            ));
        }
    };
    let depth = parent_depth
        .checked_add(1)
        .ok_or_else(|| StoreError::Invalid("agent depth exhausted".into()))?;
    if !policy.can_add_depth(parent_depth) {
        return Err(StoreError::Busy(format!(
            "Not started: agents at depth {parent_depth} cannot start children (depth limit {}).",
            policy.max_depth.get()
        )));
    }
    // The child's cap is bounded by its parent's, never by the settings,
    // which limit every agent live; they only decide whether one may start.
    if !inherited.spawn || !inherited.allows(spec.permissions) {
        return Err(StoreError::Invalid(
            "child permissions must be within the parent's".into(),
        ));
    }
    if !policy.root_permissions.spawn {
        return Err(StoreError::Invalid(
            "sub-agents are turned off in the agent permissions".into(),
        ));
    }
    if spec.permissions.shell && spec.permissions.files != AgentFileAccess::ReadWrite {
        return Err(StoreError::Invalid(
            "a shell cannot be granted with restricted file access".into(),
        ));
    }
    require_admission(tx, parent.id)?;
    let route = child_model::resolve(tx, policy, spec, registered_parent.as_ref())?;
    let active_schema = schema_available(tx)?;
    if let ChildCapacity::Full(reason) =
        policy.child_capacity(active_schema.then_some(tx), parent.id, parent.root_id, None)?
    {
        return Err(StoreError::Busy(format!("Not started: {reason}.")));
    }
    if session_exists(tx, spec.id)? {
        return Err(StoreError::Conflict(
            "agent identity is already used by a session".into(),
        ));
    }
    Ok(SpawnAdmission {
        parent,
        parent_goal,
        depth,
        route,
        active_schema,
    })
}

fn session_exists(connection: &Connection, id: SessionId) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
        [id.to_string()],
        |row| row.get(0),
    )?)
}

struct Changes {
    state: AgentState,
    reason: Option<String>,
    result: Option<AgentResult>,
}

/// The caller already knows the outcome. Retire only a wait for this
/// assignment or its answer, without scheduling another turn.
fn retire_child_wait(c: &Connection, child: &AgentRecord) -> Result<()> {
    c.execute(
        "UPDATE agent_waits SET retired=1
         WHERE session_id=?1 AND dependency_id=?2 AND retired=0",
        params![child.parent_id.to_string(), child.id.to_string()],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update(
    connection: &Connection,
    limits: &MailLimits,
    policy: &AgentPolicy,
    actor: AgentActor,
    id: AgentId,
    expected_revision: Revision,
    changes: Changes,
    blobs: &BlobStore,
    now: TimestampMs,
) -> Result<AgentRecord> {
    let cap = policy.max_pending_mail.get();
    let mut child = find_agent(connection, id)?.ok_or_else(|| missing_agent(id))?;
    if child.revision != expected_revision {
        return Err(StoreError::Conflict("the agent revision changed".into()));
    }
    let Changes {
        mut state,
        reason,
        result,
    } = changes;
    let paused_again = child.state == AgentState::Paused && state == AgentState::Paused;
    if (child.state == state && !paused_again) || child.state.is_terminal() {
        return Err(StoreError::Conflict(
            "agent state is unchanged or terminal".into(),
        ));
    }
    // The cause a pause claims, and whether it replaces a stronger one: only
    // the user's resume under a paused ancestor lowers a cause.
    let mut cause = None;
    let mut lowers = false;
    match actor {
        AgentActor::Controller if state == AgentState::Paused => {
            cause = Some(answers::stopped_cause(connection, child.id)?);
        }
        AgentActor::Controller if child.state == AgentState::Paused && !state.is_terminal() => {
            return Err(StoreError::Conflict(
                "a paused agent needs explicit user resume".into(),
            ));
        }
        AgentActor::Controller if state == AgentState::Running => {
            require_agent_parent(connection, &child)?;
            require_executor_stopped(connection, child.id, false)?;
        }
        AgentActor::Controller if state == AgentState::Pending => {
            return Err(StoreError::Invalid(
                "only an explicit user resume can requeue an agent".into(),
            ));
        }
        AgentActor::Controller => {}
        AgentActor::User if state == AgentState::Paused => cause = Some(PauseCause::User),
        AgentActor::User if state == AgentState::Cancelled => {}
        AgentActor::User if state == AgentState::Pending && child.state == AgentState::Paused => {
            require_executor_stopped(connection, child.id, true)?;
            if commands::session_has_unknown(connection, child.id)? {
                return Err(StoreError::Conflict(
                    "reconcile unknown tool outcomes before resuming the agent".into(),
                ));
            }
            if let Some(ancestor) = answers::paused_ancestor(connection, child.id)? {
                if child.paused_by() == Some(PauseCause::Ancestor) {
                    return Err(StoreError::Conflict(format!(
                        "{} stays paused while {} is paused; it resumes with it.",
                        session_label(connection, child.id)?,
                        session_label(connection, ancestor)?
                    )));
                }
                // The user's resume leaves only the ancestor's pause.
                state = AgentState::Paused;
                cause = Some(PauseCause::Ancestor);
                lowers = true;
            } else {
                require_agent_parent(connection, &child)?;
                policy.require_resume_room(connection, &child)?;
            }
        }
        AgentActor::Session { .. } if state == AgentState::Paused => {
            require_sender(connection, actor, child.parent_id, Purpose::Work)?;
            cause = Some(PauseCause::Parent);
        }
        AgentActor::Session { .. } if state == AgentState::Cancelled => {
            require_sender(connection, actor, child.parent_id, Purpose::Work)?;
        }
        _ => {
            return Err(StoreError::Invalid(
                "agent state change is not authorized".into(),
            ));
        }
    }
    let cause = cause.map(|cause| match child.paused_by() {
        Some(existing) if !lowers => existing.max(cause),
        _ => cause,
    });
    if paused_again && cause == child.paused_by() {
        // The user's pause of an agent the user paused changes nothing and
        // succeeds, so that a stop can still end the turn the first pause
        // let run to its boundary.
        if actor == AgentActor::User {
            emit(
                connection,
                child.parent_id,
                Event::AgentChanged(Box::new(child.clone())),
                now,
            )?;
            return Ok(child);
        }
        return Err(StoreError::Conflict(
            "agent state is unchanged or terminal".into(),
        ));
    }
    if let Some(text) = &reason {
        validate_text(text, AGENT_REASON_BYTES, "agent status reason")?;
    }
    if let Some(result) = &result {
        if actor != AgentActor::Controller || !state.is_terminal() {
            return Err(StoreError::Invalid(
                "only terminal controller updates can include a result".into(),
            ));
        }
        validate_result(result, blobs)?;
    }
    let was_paused = child.state == AgentState::Paused;
    child.state = state;
    if !(paused_again && reason.is_none()) {
        child.reason = reason;
    }
    child.result = result;
    child.pause_cause = if state == AgentState::Paused {
        cause
    } else {
        None
    };
    put_agent(connection, &mut child, now)?;
    // A pause asked of an agent whose turn is executing stops that turn at
    // its next boundary. An answer run finishes its one turn.
    if state == AgentState::Paused
        && let Some(run) = commands::live_run(connection, child.id)?
        && matches!(run.state, RunState::Running | RunState::Waiting)
        && answer_record(connection, run.id)?.is_none()
        && let Some(cause) = cause
    {
        request_boundary_pause(connection, run.lease(), cause, now)?;
    }
    if child.state == AgentState::Cancelled {
        cancel_children(connection, Some(child.id), None, now)?;
        // A parent that cancelled its own child knows, and its descendants'
        // correspondents are cancelled with them.
        if matches!(actor, AgentActor::Session { .. }) {
            retire_child_wait(connection, &child)?;
        } else {
            notices::cancelled(
                connection,
                limits,
                cap,
                &child,
                policy.quiet_review == Some(child.id),
                now,
            )?;
        }
    } else if !(was_paused && child.state == AgentState::Paused && lowers) {
        let quiet = policy.quiet_review == Some(child.id);
        notices::transition(connection, limits, cap, actor, &child, quiet, now)?;
    }
    Ok(child)
}

/// Let updates and status mail about pauses and resumes on the edge between
/// `id` and its parent start turns again after an exchange of update-only
/// turns stopped them.
fn wake(c: &Connection, actor: AgentActor, id: AgentId, now: TimestampMs) -> Result<AgentRecord> {
    if actor != AgentActor::User {
        return Err(StoreError::Invalid(
            "only the user can wake an agent exchange".into(),
        ));
    }
    let agent = find_agent(c, id)?.ok_or_else(|| missing_agent(id))?;
    delivery::reset_chatter(c, agent.parent_id, agent.id)?;
    // The user asks mail to try the agent again after a turn it could not
    // take, or an answer run the user stopped.
    c.execute(
        "UPDATE agent_turns SET responded = NULL
         WHERE session_id = ?1 AND settled = 1
           AND (responded = 0 OR (kind = 'answer' AND responded = 1))",
        [agent.id.to_string()],
    )?;
    emit(
        c,
        agent.parent_id,
        Event::AgentChanged(Box::new(agent.clone())),
        now,
    )?;
    Ok(agent)
}

pub(super) fn unresolved_goal_children(
    connection: &Connection,
    id: GoalId,
) -> Result<Vec<AgentId>> {
    if !schema_available(connection)? {
        return Ok(Vec::new());
    }
    let mut query = connection.prepare(
        "SELECT id FROM agents WHERE parent_goal = ?1
         AND state NOT IN ('complete','failed','cancelled') ORDER BY id",
    )?;
    query
        .query_map([id.to_string()], |row| row.get::<_, String>(0))?
        .map(|row| {
            row?.parse()
                .map_err(|_| StoreError::Corrupt("invalid agent ID".into()))
        })
        .collect()
}

pub(super) fn goal_child_states(
    connection: &Connection,
    id: GoalId,
) -> Result<Vec<(AgentId, AgentState)>> {
    if !schema_available(connection)? {
        return Ok(Vec::new());
    }
    page_records(
        connection,
        "SELECT json_array(id, state) FROM agents WHERE parent_goal = ?1 ORDER BY id DESC LIMIT 64",
        [id.to_string()],
    )
}

pub(super) fn cancel_children(
    connection: &Connection,
    parent: Option<AgentId>,
    goal: Option<GoalId>,
    now: TimestampMs,
) -> Result<()> {
    cancel_family(connection, parent, goal, "ancestor cancelled", now)
}

/// Cancel every unfinished agent below a chat that is being deleted.
pub(super) fn cancel_descendants(
    connection: &Connection,
    parent: SessionId,
    reason: &str,
    now: TimestampMs,
) -> Result<()> {
    cancel_family(connection, Some(parent), None, reason, now)
}

fn cancel_family(
    connection: &Connection,
    parent: Option<AgentId>,
    goal: Option<GoalId>,
    reason: &str,
    now: TimestampMs,
) -> Result<()> {
    if !schema_available(connection)? {
        return Ok(());
    }
    loop {
        let agents = page_records::<AgentRecord>(connection,
            "WITH RECURSIVE family(id) AS (
                 SELECT id FROM agents WHERE parent_id = ?1 OR parent_goal = ?2
                 UNION ALL SELECT child.id FROM agents child JOIN family ON child.parent_id = family.id
             ) SELECT record FROM agents WHERE id IN family
               AND state NOT IN ('complete','failed','cancelled') ORDER BY depth, id LIMIT 32",
            params![parent.map(|id| id.to_string()), goal.map(|id| id.to_string())])?;
        if agents.is_empty() {
            return Ok(());
        }
        for mut agent in agents {
            agent.state = AgentState::Cancelled;
            agent.pause_cause = None;
            agent.reason = Some(reason.into());
            put_agent(connection, &mut agent, now)?;
        }
    }
}

pub(super) fn put_agent(
    connection: &Connection,
    child: &mut AgentRecord,
    now: TimestampMs,
) -> Result<()> {
    child.revision = increment(child.revision)?;
    child.updated_at = child.updated_at.max(now);
    connection.execute(
        "UPDATE agents SET state = ?1, revision = ?2, record = ?3 WHERE id = ?4",
        params![
            agent_state(child.state),
            sql_integer(child.revision)?,
            json(child)?,
            child.id.to_string()
        ],
    )?;
    if child.state == AgentState::Paused || child.state.is_terminal() {
        turns::retire_timer(connection, child.id)?;
    }
    // A work turn owed after a busy answer run is owed only while the agent
    // waits for it: its next turn takes it, and a pause or end drops it.
    if !matches!(child.state, AgentState::Pending | AgentState::Waiting) {
        turns::clear_owed_turn(connection, child.id)?;
    }
    emit(
        connection,
        child.parent_id,
        Event::AgentChanged(Box::new(child.clone())),
        now,
    )?;
    Ok(())
}

fn workspace(parent: &Session, spec: &SpawnAgent) -> Result<String> {
    match &spec.workspace {
        AgentWorkspace::Research => {
            if spec.permissions.shell || spec.permissions.files == AgentFileAccess::ReadWrite {
                return Err(StoreError::Invalid(
                    "research agents cannot modify the shared workspace".into(),
                ));
            }
            Ok(parent.cwd.clone())
        }
        AgentWorkspace::Shared => Ok(parent.cwd.clone()),
        AgentWorkspace::Worktree {
            directory,
            branch,
            base_commit,
        } => {
            validate_text(directory, 16_384, "worktree directory")?;
            validate_text(branch, 1_024, "worktree branch")?;
            if !Path::new(directory).is_absolute()
                || directory == &parent.cwd
                || !git_oid(base_commit)
            {
                return Err(StoreError::Invalid(
                    "invalid prepared worktree assignment".into(),
                ));
            }
            Ok(directory.clone())
        }
    }
}

fn validate_result(result: &AgentResult, blobs: &BlobStore) -> Result<()> {
    validate_text(&result.summary, 64 * 1024, "agent result summary")?;
    if result.commit.as_ref().is_some_and(|id| !git_oid(id)) {
        return Err(StoreError::Invalid(
            "agent result commit is not a full Git object ID".into(),
        ));
    }
    if result.checks.len() > 128
        || result.changed_paths.len() > 1_024
        || result.unresolved.len() > 128
    {
        return Err(StoreError::Invalid(
            "agent result contains too many details".into(),
        ));
    }
    for check in &result.checks {
        validate_text(&check.command, 16_384, "agent check command")?;
    }
    for path in &result.changed_paths {
        validate_text(path, 4_096, "agent result path")?;
    }
    for issue in &result.unresolved {
        validate_text(issue, 4_096, "agent unresolved issue")?;
    }
    validate_record_size(result)?;
    if let Some(diff) = &result.diff {
        if diff.byte_length > MAX_ATTACHMENT_BYTES {
            return Err(StoreError::Invalid(
                "agent result diff exceeds 64MiB".into(),
            ));
        }
        blobs.open_reader(diff)?;
    }
    Ok(())
}

fn git_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn require_admission(c: &Connection, id: SessionId) -> Result<()> {
    check_admission(c, session(c, id)?, |id| {
        Ok(find_agent(c, id)?.map(|agent| (agent.state, agent.parent_id, agent.parent_goal)))
    })
}

fn check_admission(
    c: &Connection,
    mut chat: Session,
    agent: impl Fn(SessionId) -> Result<Option<(AgentState, SessionId, Option<GoalId>)>>,
) -> Result<()> {
    loop {
        let session_id = chat.id;
        let paused = commands::live_run(c, session_id)?
            .is_some_and(|run| run.pause_requested || run.state == RunState::Paused);
        if chat.archived || paused || goals::blocks_coordination(c, session_id)? {
            return Err(StoreError::Busy(
                "a parent chat is paused, terminal, or archived".into(),
            ));
        }
        if let Some((state, parent_id, goal)) = agent(session_id)? {
            if state == AgentState::Paused || state.is_terminal() {
                return Err(StoreError::Busy(
                    "a parent agent is paused or terminal".into(),
                ));
            }
            if let Some(goal) = goal {
                require_parent_goal(c, parent_id, goal)?;
            }
        }
        let Some(id) = chat.parent_id else {
            return Ok(());
        };
        chat = session(c, id)?;
    }
}

fn require_agent_parent(c: &Connection, child: &AgentRecord) -> Result<()> {
    if let Some(goal) = child.parent_goal {
        require_parent_goal(c, child.parent_id, goal)?;
    }
    require_admission(c, child.parent_id)
}

/// The agent's run must not be executing, except, when `answering` allows
/// it, an answer run: work follows when it ends.
fn require_executor_stopped(c: &Connection, id: SessionId, answering: bool) -> Result<()> {
    if let Some(run) = commands::live_run(c, id)?
        && matches!(run.state, RunState::Running | RunState::Waiting)
        && !(answering && answer_record(c, run.id)?.is_some())
    {
        return Err(StoreError::Busy(
            "the agent's executor must settle first".into(),
        ));
    }
    Ok(())
}

fn require_parent_goal(c: &Connection, parent: SessionId, goal: GoalId) -> Result<()> {
    let record = goals::parent_goal(c, goal)?;
    if record.session_id != parent
        || record.slot != GoalSlot::Active
        || record.checkpoint.status.is_terminal()
    {
        return Err(StoreError::Conflict(
            "delegation needs an active goal owned by its parent".into(),
        ));
    }
    Ok(())
}

pub(super) fn require_execution(c: &Connection, id: SessionId, branch: BranchId) -> Result<()> {
    if let Some(child) = find_agent(c, id)? {
        if child.state != AgentState::Running || child.branch_id != branch {
            return Err(StoreError::Conflict(
                "a coordinated agent needs a running assignment on its pinned branch".into(),
            ));
        }
        require_agent_parent(c, &child)?;
    }
    Ok(())
}

/// The run `run` may execute: an agent's work on its running assignment
/// with nothing above it paused, a chat's own turn, or an answer run in a
/// chat that is neither deleted nor cancelled.
pub(super) fn may_execute(c: &Connection, run: &Run) -> Result<()> {
    if answer_record(c, run.id)?.is_some() {
        if session(c, run.session_id)?.archived
            || find_agent(c, run.session_id)?
                .is_some_and(|agent| agent.state == AgentState::Cancelled)
        {
            return Err(StoreError::Conflict(
                "the answering agent was cancelled or its chat deleted".into(),
            ));
        }
        return Ok(());
    }
    require_execution(c, run.session_id, run.branch_id)
}

/// Tell the session whose tool call the user reconciled, quietly: it reads
/// the outcome at its next model request. Reconciling resumes nothing.
pub(super) fn reconciled(c: &Connection, tool: &ToolInvocation, now: TimestampMs) -> Result<()> {
    if !schema_available(c)? {
        return Ok(());
    }
    notices::send_status(
        c,
        &MailLimits::default(),
        DEFAULT_PENDING_MAIL,
        (tool.session_id, tool.session_id),
        MailEvent::Reconciled {
            tool: tool.id,
            name: tool.name.clone(),
            succeeded: tool
                .outcome
                .as_ref()
                .is_some_and(|outcome| !outcome.is_error),
        },
        &format!("reconciled:{}", tool.id),
        now,
    )?;
    Ok(())
}

/// What a session actor does with its authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// Send mail. A turn may send while a chat above it is paused, and a
    /// started send finishes after a pause is requested.
    Send,
    /// Change agents: spawn, pause, cancel, resume or wait.
    Work,
}

fn require_sender(
    c: &Connection,
    actor: AgentActor,
    sender: SessionId,
    purpose: Purpose,
) -> Result<()> {
    match actor {
        AgentActor::User => Ok(()),
        AgentActor::Session { id, lease } if id == sender => {
            let run = commands::executing_run(c, lease, true)?;
            if run.session_id != sender || (purpose == Purpose::Work && run.pause_requested) {
                return Err(StoreError::Conflict(
                    "agent sender does not own its live executor".into(),
                ));
            }
            match purpose {
                Purpose::Work => require_execution(c, sender, run.branch_id),
                Purpose::Send if answer_record(c, run.id)?.is_some() => may_execute(c, &run),
                // A paused agent's turn runs to its boundary, and may send
                // until it stops there.
                Purpose::Send => match find_agent(c, sender)? {
                    Some(agent)
                        if !(agent.state == AgentState::Running
                            || (agent.state == AgentState::Paused && run.pause_requested))
                            || agent.branch_id != run.branch_id =>
                    {
                        Err(StoreError::Conflict(
                            "a coordinated agent needs a running assignment on its pinned branch"
                                .into(),
                        ))
                    }
                    _ => Ok(()),
                },
            }
        }
        _ => Err(StoreError::Invalid("agent sender is not authorized".into())),
    }
}

fn validate_text(value: &str, max: usize, field: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > max || value.contains('\0') {
        return Err(StoreError::Invalid(format!(
            "{field} is empty, too long, or contains NUL"
        )));
    }
    Ok(())
}

/// The name a refusal gives a session: its chat name, or its ID when unnamed.
fn session_label(c: &Connection, id: SessionId) -> Result<String> {
    let name: Option<String> = c
        .query_row(
            "SELECT json_extract(record, '$.name') FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| id.to_string()))
}

/// How `viewer` sees `peer` in a refusal: its own parent is "your parent".
fn peer_label(c: &Connection, viewer: SessionId, peer: SessionId) -> Result<String> {
    if find_agent(c, viewer)?.is_some_and(|agent| agent.parent_id == peer) {
        return Ok("your parent".into());
    }
    session_label(c, peer)
}

/// The last eight characters of an ID, for prose that also names it in full
/// or that echoes an ID the reader supplied. IDs are UUIDv7s, whose first
/// eight characters are the time they were made and are shared by every ID
/// made within about a minute; the last eight are random. The terminal shows
/// the same eight.
fn short_id(id: impl std::fmt::Display) -> String {
    let id = id.to_string();
    let skip = id.chars().count().saturating_sub(8);
    id.chars().skip(skip).collect()
}

/// The first `chars` characters of `text` on one line, marked when cut.
fn preview(text: &str, chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= chars {
        return line;
    }
    let mut cut = line.chars().take(chars).collect::<String>();
    cut.push_str("...");
    cut
}

fn active_agents(active: i64, limit: u16) -> String {
    let plural = if active == 1 { "" } else { "s" };
    format!("you already have {active} active agent{plural} (limit {limit})")
}

fn missing_agent(id: AgentId) -> StoreError {
    StoreError::NotFound {
        kind: "agent",
        id: id.to_string(),
    }
}

pub(super) fn find_agent(c: &Connection, id: AgentId) -> Result<Option<AgentRecord>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let row: Option<String> = c
        .prepare_cached("SELECT record FROM agents WHERE id = ?1")?
        .query_row([id.to_string()], |row| row.get(0))
        .optional()?;
    row.map(|value| {
        check_record(&value)?;
        Ok(serde_json::from_str(&value)?)
    })
    .transpose()
}

/// Agents exist only in journals that have taken the waking-mail, wait
/// timeout, jobs and owed-turn steps. A journal at an earlier version that had
/// agents takes them when it is opened; one that has agent tables but no
/// agents yet takes them with its first spawn or detached job.
fn schema_available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::AGENT_OWED_TURN_SCHEMA_VERSION)
}

fn receipt(c: &Connection, id: CommandId, hash: &str) -> Result<Option<AgentOutcome>> {
    if !schema_available(c)? {
        return Ok(None);
    }
    let row: Option<(String, String)> = c
        .query_row(
            "SELECT request_hash, outcome FROM agent_commands WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(saved, outcome)| {
        if saved != hash {
            return Err(StoreError::Conflict(
                "agent command identifier already used with another request".into(),
            ));
        }
        check_record(&outcome)?;
        Ok(serde_json::from_str(&outcome)?)
    })
    .transpose()
}

fn write_receipt(c: &Connection, hash: &str, outcome: &AgentOutcome) -> Result<()> {
    c.execute(
        "INSERT INTO agent_commands(id, request_hash, outcome) VALUES (?1, ?2, ?3)",
        params![outcome.command_id.to_string(), hash, json(outcome)?],
    )?;
    Ok(())
}

fn agent_state(state: AgentState) -> &'static str {
    match state {
        AgentState::Pending => "pending",
        AgentState::Running => "running",
        AgentState::Waiting => "waiting",
        AgentState::Paused => "paused",
        AgentState::Complete => "complete",
        AgentState::Failed => "failed",
        AgentState::Cancelled => "cancelled",
    }
}

pub(super) use mail::typed_mail_required;
