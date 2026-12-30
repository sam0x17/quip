//! Detached shell jobs: the record a long `bash` call leaves when its command
//! keeps running in the background, and the status mail its end sends to the
//! call's chat.

use super::*;

/// The durable tool record distinguishes monitors from other shell jobs.
/// Use the same check for recovery, delivery and the activity dashboard.
macro_rules! monitor_invocation {
    () => {
        "json_extract(monitor.record, '$.name') = 'bash'
         AND json_type(monitor.record, '$.arguments.monitor') = 'text'
         AND length(trim(json_extract(monitor.record, '$.arguments.monitor'))) > 0"
    };
}

pub(crate) use monitor_invocation;

/// A job to record as its call detaches.
#[derive(Clone, Debug)]
pub struct NewJob {
    pub id: JobId,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub tool_id: ToolInvocationId,
    pub command: String,
    pub process: ProcessIdentity,
    /// When its call started the command.
    pub started_at: TimestampMs,
    pub timeout_at: TimestampMs,
}

/// How a running job ended.
#[derive(Clone, Debug, PartialEq)]
pub enum JobEnding {
    /// The command ended: by itself, at its timeout, or killed.
    Exited {
        /// `None` when it could not be observed, as after a restart.
        exit_code: Option<i32>,
        timed_out: bool,
        killed: bool,
        /// Whether the user asked for the kill.
        by_user: bool,
        tail: String,
        output: Option<BlobRef>,
        /// What its stop could not verify or keep.
        notes: Vec<String>,
    },
    /// A restarted daemon could not find it running.
    Lost { reason: String },
}

/// How many jobs one session, and one root chat with all its agents, may
/// run at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobLimits {
    pub per_session: u16,
    pub per_root: u16,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            per_session: 4,
            per_root: 16,
        }
    }
}

/// Only a full job table can authorize another handoff attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobAdmission {
    Recorded,
    Full,
    Refused,
}

/// The most of a command a job's notice quotes, in characters.
const COMMAND_CHARS: usize = 120;
/// The most running jobs one listing returns.
const LISTED: u32 = 256;

const COLUMNS: &str = "job_id, session_id, run_id, tool_id, command, pid, process_group,
     start_identity, boot_identity, started_at, timeout_at, state, exit_code, output_blob,
     ended_at";

impl Store {
    /// Record a job as its call detaches, subject to the run's pause state
    /// and the session and root job limits. A refused job stays under the
    /// foreground call's control.
    pub fn record_job(
        &mut self,
        job: &NewJob,
        limits: JobLimits,
        now: TimestampMs,
    ) -> Result<bool> {
        Ok(self.try_record_job(job, limits, now)? == JobAdmission::Recorded)
    }

    /// As for [Self::record_job], distinguishing a capacity refusal before
    /// any insert from a pause, archived chat or uncertain outcome.
    pub fn try_record_job(
        &mut self,
        job: &NewJob,
        limits: JobLimits,
        now: TimestampMs,
    ) -> Result<JobAdmission> {
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let chat = session(&tx, job.session_id)?;
        if chat.archived {
            return Ok(JobAdmission::Refused);
        }
        let running = tool(&tx, job.tool_id)?;
        if running.state != ToolState::Started
            || running.run_id != job.run_id
            || running.session_id != job.session_id
        {
            return Err(StoreError::Conflict(
                "only a started tool call of the job's run can detach".into(),
            ));
        }
        // A pause may commit after the shell checked cancellation but before
        // this transaction. Once detached, the job would outlive that pause.
        if run(&tx, job.run_id)?.pause_requested {
            return Ok(JobAdmission::Refused);
        }
        schema::activate_jobs(&tx, self.path.as_deref())?;
        let (in_session, in_root): (u32, u32) = tx.query_row(
            "SELECT count(*) FILTER (WHERE session_id = ?1), count(*) FROM tool_jobs
             WHERE root_id = ?2 AND state = 'running'",
            params![job.session_id.to_string(), chat.root_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if in_session >= u32::from(limits.per_session) || in_root >= u32::from(limits.per_root) {
            return Ok(JobAdmission::Full);
        }
        tx.execute(
            "INSERT INTO tool_jobs(job_id, session_id, root_id, run_id, tool_id, command, pid,
                 process_group, start_identity, boot_identity, started_at, timeout_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'running')",
            params![
                job.id.to_string(),
                job.session_id.to_string(),
                chat.root_id.to_string(),
                job.run_id.to_string(),
                job.tool_id.to_string(),
                job.command,
                job.process.pid,
                job.process.process_group,
                job.process.start_identity,
                job.process.boot_identity,
                sql_integer(job.started_at.min(now))?,
                sql_integer(job.timeout_at.max(now))?,
            ],
        )?;
        crate::txn::commit(tx, "agent.record_job", self.path.as_deref())?;
        Ok(JobAdmission::Recorded)
    }

    pub fn get_job(&self, id: JobId) -> Result<Option<JobRecord>> {
        get_job(&self.connection, id)
    }

    /// Only a live monitor has the output filter needed to forward lines.
    /// Identify one on recovery by its durable invocation, even if the chat
    /// has since switched branches.
    pub fn is_monitor_job(&self, job: &JobRecord) -> Result<bool> {
        Ok(monitor_for_session(&self.connection, job)?.is_some())
    }

    /// Deliver a filtered observation while its command runs in this chat.
    /// Like other job mail it follows the session across branch changes. The spool's exclusive end offset is the retry key.
    /// A true result includes an earlier delivery of that same offset.
    pub fn monitor_event(
        &mut self,
        id: JobId,
        offset: u64,
        label: &str,
        text: &str,
        now: TimestampMs,
    ) -> Result<bool> {
        self.record_monitor_event(id, offset, label, text, now, false)
    }

    /// Save an observation for the terminal and the next natural model
    /// request without starting a turn or releasing a wait.
    pub fn quiet_monitor_event(
        &mut self,
        id: JobId,
        offset: u64,
        label: &str,
        text: &str,
        now: TimestampMs,
    ) -> Result<bool> {
        self.record_monitor_event(id, offset, label, text, now, true)
    }

    fn record_monitor_event(
        &mut self,
        id: JobId,
        offset: u64,
        label: &str,
        text: &str,
        now: TimestampMs,
        quiet: bool,
    ) -> Result<bool> {
        if offset == 0
            || label.len() > 120
            || label.trim().is_empty()
            || label
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            || text.len() > 4096
            || text.trim().is_empty()
            || text
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Ok(false);
        }
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(job) = get_job(&tx, id)? else {
            return Ok(false);
        };
        if job.state != JobState::Running || monitor_for_session(&tx, &job)? != Some(true) {
            return Ok(false);
        }
        // Leave system headroom for cancellation and the final notice,
        // even when a verbose command fills the ordinary mailbox.
        let limits = MailLimits {
            system_headroom: 0,
            ..self.limits
        };
        let send = if quiet {
            notices::send_quiet_notice
        } else {
            notices::send_notice
        };
        let sent = send(
            &tx,
            &limits,
            DEFAULT_PENDING_MAIL,
            (job.session_id, job.session_id),
            MailEvent::Monitor { job: id, offset },
            &format!("monitor:{id}:{offset}"),
            format!("Monitor event: {text} · {label}"),
            now,
        )?;
        crate::txn::commit(tx, "agent.monitor_event", self.path.as_deref())?;
        Ok(sent.is_some())
    }

    /// Whether any chat has a running job, without loading commands or process details.
    pub fn has_running_jobs(&self) -> Result<bool> {
        if !available(&self.connection)? {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_jobs WHERE state = 'running')",
            [],
            |row| row.get(0),
        )?)
    }

    /// Includes descendants and jobs awaiting recovery, without reading
    /// commands or limiting the query to the first page of running jobs.
    pub fn has_running_jobs_for_root(&self, root: SessionId) -> Result<bool> {
        if !available(&self.connection)? {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM tool_jobs WHERE root_id = ?1 AND state = 'running')",
            [root.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Up to 256 running jobs, oldest first, in one session or across sessions.
    pub fn running_jobs(&self, session_id: Option<SessionId>) -> Result<Vec<JobRecord>> {
        running_jobs(&self.connection, session_id)
    }

    /// Every running job, including those beyond the listing limit. The
    /// monitor uses this set to decide which output spools it must keep.
    pub fn running_jobs_for_recovery(&self) -> Result<Vec<JobRecord>> {
        query_running_jobs(&self.connection, None, None)
    }

    /// A job of the session that is still running, if any.
    pub fn running_job(&self, session_id: SessionId) -> Result<Option<JobId>> {
        running_job(&self.connection, session_id)
    }

    /// A local scheduler sent an unread wake to a live turn. Only a wake
    /// admitted for the next model request can move a shell aside now.
    pub fn has_scheduled_wake(&self, session_id: SessionId, run: RunId) -> Result<bool> {
        if !schema_available(&self.connection)? {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM mail m JOIN agent_mail a ON a.id = m.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND m.sequence > b.consumed AND m.sender = m.recipient
               AND json_extract(a.record, '$.origin') = 'external'
               AND json_type(a.record, '$.scheduled_wake') = 'true'
               AND json_extract(a.record, '$.external_run') = ?2
               AND coalesce(json_extract(a.record, '$.quiet'), 0) = 0
               AND json_extract(a.delivery, '$.decision.kind') = 'boundary')",
            [session_id.to_string(), run.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Whether mail that needs a reply waits unread for the session: a
    /// question, a redirect, or anything the user sent, other than a quiet
    /// note. It makes a long `bash` call of the session detach. A remote
    /// sender asking for a reply cannot push commands into the background.
    pub fn reply_needed_mail(&self, session_id: SessionId) -> Result<bool> {
        if !schema_available(&self.connection)? {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM mail m JOIN agent_mail a ON a.id = m.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND m.sequence > b.consumed AND m.sender != m.recipient
               AND coalesce(json_extract(a.record, '$.quiet'), 0) = 0
               AND (json_extract(m.record, '$.mail.kind') IN ('question','redirect')
                    OR json_extract(a.record, '$.origin') = 'user'))",
            [session_id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Running jobs whose chat was deleted or whose agent was cancelled.
    /// Their process groups are to be killed.
    pub fn orphaned_jobs(&self) -> Result<Vec<JobId>> {
        if !available(&self.connection)? {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare(
            "SELECT j.job_id FROM tool_jobs j JOIN sessions s ON s.id = j.session_id
             WHERE j.state = 'running'
               AND (s.archived = 1
                    OR EXISTS(SELECT 1 FROM agents a WHERE a.id = j.session_id
                              AND a.state = 'cancelled'))
             ORDER BY j.job_id LIMIT ?1",
        )?;
        statement
            .query_map([LISTED], |row| row.get::<_, String>(0))?
            .map(|id| parse_job_id(&id?))
            .collect()
    }

    /// End a running job and tell its chat how, in one transaction. A job
    /// that already ended is returned unchanged and sends nothing more.
    pub fn end_job(
        &mut self,
        id: JobId,
        ending: &JobEnding,
        now: TimestampMs,
    ) -> Result<Option<JobRecord>> {
        self.record_ending(id, ending, None, now)
    }

    /// Preserve a surviving capture even when a reboot lost the process.
    /// The attachment is evidence only. Its presence says nothing about
    /// the command's exit status or how much output it produced.
    pub fn end_lost_job_with_output(
        &mut self,
        id: JobId,
        reason: String,
        output: BlobRef,
        now: TimestampMs,
    ) -> Result<Option<JobRecord>> {
        self.record_ending(id, &JobEnding::Lost { reason }, Some(output), now)
    }

    fn record_ending(
        &mut self,
        id: JobId,
        ending: &JobEnding,
        recovered: Option<BlobRef>,
        now: TimestampMs,
    ) -> Result<Option<JobRecord>> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut job) = get_job(&tx, id)? else {
            return Ok(None);
        };
        if job.state != JobState::Running {
            return Ok(Some(job));
        }
        let monitor = monitor_for_session(&tx, &job)?;
        let (event, mut body, attachments) = match ending {
            JobEnding::Exited {
                exit_code,
                timed_out,
                killed,
                by_user,
                tail,
                output,
                notes,
            } => {
                job.state = if *timed_out {
                    JobState::TimedOut
                } else if *killed {
                    JobState::Killed
                } else {
                    JobState::Exited
                };
                job.exit_code = *exit_code;
                job.output = output.clone();
                // Monitor lines already reached the chat individually.
                // Keep the actual stop and capture on the job for inspection.
                let tail = if monitor.is_some() { "" } else { tail.as_str() };
                let event = MailEvent::JobExited {
                    job: id,
                    exit_code: *exit_code,
                    timed_out: *timed_out,
                    killed_by_user: *killed && *by_user,
                    tail: tail.to_owned(),
                    output: output.clone(),
                };
                let body = exit_text(&job, *by_user, tail, notes, monitor.is_some());
                (event, body, output.iter().cloned().collect())
            }
            JobEnding::Lost { reason } => {
                job.state = JobState::Lost;
                job.output = recovered;
                let mut body = format!(
                    "Your background command {} (job {id}) was lost when Quip restarted: {reason}, so its outcome is unknown. Check what it changed before you rely on it.",
                    quoted(&job.command)
                );
                if job.output.is_some() {
                    body.push_str(" Recovered output is attached and may be incomplete.");
                }
                (
                    MailEvent::JobLost { job: id },
                    body,
                    job.output.iter().cloned().collect(),
                )
            }
        };
        job.ended_at = Some(now.max(job.started_at));
        tx.execute(
            "UPDATE tool_jobs SET state = ?2, exit_code = ?3, output_blob = ?4, ended_at = ?5
             WHERE job_id = ?1",
            params![
                id.to_string(),
                job.state.as_str(),
                job.exit_code,
                job.output.as_ref().map(json).transpose()?,
                sql_integer(job.ended_at.unwrap_or(now))?,
            ],
        )?;
        // The provider recognizes this fixed prefix on system job endings
        // only. Keep the summary instruction out of the saved output.
        if monitor == Some(true) && !body.starts_with("Monitor ") {
            body.insert_str(0, "Monitor stopped. ");
        }
        if monitor != Some(false) {
            notices::send_job_notice(
                &tx,
                &limits,
                DEFAULT_PENDING_MAIL,
                job.session_id,
                event,
                &format!("job:{id}"),
                body,
                attachments,
                now,
            )?;
        }
        crate::txn::commit(tx, "agent.end_job", self.path.as_deref())?;
        Ok(Some(job))
    }
}

pub(super) fn reminder_key(id: JobId) -> String {
    format!("job-running:{id}")
}

/// Run inside the same write transaction that checks waits and timers.
/// Job endings cannot race this check. Never load command text or output.
pub(super) fn remind(
    c: &Connection,
    limits: &MailLimits,
    now: TimestampMs,
    minutes: u16,
) -> Result<Option<TimestampMs>> {
    if minutes == 0 || !available(c)? {
        return Ok(None);
    }
    let period = u64::from(minutes) * 60_000;
    let mut jobs = c.prepare(concat!(
        "SELECT j.job_id, j.session_id, j.started_at, j.timeout_at
         FROM tool_jobs j JOIN sessions s ON s.id = j.session_id
         JOIN tools monitor ON monitor.id = j.tool_id
            AND monitor.session_id = j.session_id AND monitor.run_id = j.run_id
         WHERE j.state = 'running' AND j.timeout_at > ?1
           AND j.timeout_at - j.started_at > ?2 AND s.archived = 0
           AND (s.parent_id IS NULL OR EXISTS (
                SELECT 1 FROM agents a WHERE a.id = s.id AND a.branch_id = s.active_branch
                   AND a.state IN ('pending', 'running', 'waiting')))
           AND json_extract(monitor.record, '$.name') = 'bash'
           AND NOT coalesce(",
        monitor_invocation!(),
        ", 0)
         ORDER BY j.started_at, j.job_id"
    ))?;
    let active = jobs
        .query_map(params![sql_integer(now)?, sql_integer(period)?], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                crate::read_u64(row, 2)?,
                crate::read_u64(row, 3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut next: Option<TimestampMs> = None;
    for (job, owner, start, timeout) in active {
        let id = parse_job_id(&job)?;
        let session: SessionId = owner
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid job session".into()))?;
        let mut due = start.saturating_add(period);
        if due <= now {
            let key = reminder_key(id);
            let first = notices::derived_id(session, session, &key);
            let last = c
                .query_row(
                    "SELECT a.accepted_at, m.sequence > b.read
                 FROM agent_mail a JOIN mail m ON m.id = a.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
                 WHERE a.correlation_id = ?1 AND m.recipient = ?2 AND m.sender = ?2
                   AND json_extract(a.record, '$.origin') = 'system'
                   AND json_extract(a.record, '$.event.kind') = 'job_running'
                   AND json_extract(a.record, '$.event.job') = ?3
                 ORDER BY a.rowid DESC LIMIT 1",
                    params![first.to_string(), owner, job],
                    |row| Ok((crate::read_u64(row, 0)?, row.get::<_, bool>(1)?)),
                )
                .optional()?;
            if let Some((sent, pending)) = last {
                due = sent.saturating_add(period);
                if pending && due <= now {
                    // A model response advances the read cursor and causes
                    // another scheduler pass. Leave just one reminder queued.
                    continue;
                }
            }
            if due <= now {
                if answers::root_user_paused(c, session)?
                    || answers::paused_ancestor(c, session)?.is_some()
                    || answers::hold_reason(c, session, true, PausedRootMail::Hold)?.is_some()
                {
                    continue;
                }
                let key = if last.is_some() {
                    format!("{key}:{now}")
                } else {
                    key
                };
                let elapsed_minutes = (now - start) / 60_000;
                // Reserve system headroom for the eventual exit notification.
                notices::send_notice(
                    c,
                    &MailLimits {
                        system_headroom: 0,
                        ..*limits
                    },
                    DEFAULT_PENDING_MAIL,
                    (session, session),
                    MailEvent::JobRunning {
                        job: id,
                        elapsed_minutes,
                    },
                    &key,
                    format!(
                        "Background job {id} was still running after {elapsed_minutes} min. Check whether you still need it. Use background_jobs if available. Its exit arrives automatically."
                    ),
                    now,
                )?;
                // On a late tick, send one current observation and resume
                // the cadence from now. Never replay missed intervals.
                due = now.saturating_add(period);
            }
        }
        if due < timeout {
            next = Some(next.map_or(due, |other| other.min(due)));
        }
    }
    Ok(next)
}

/// None for an ordinary job. Check the recorded invocation, never a
/// command prefix, output or a label supplied by the caller.
fn monitor_for_session(c: &Connection, job: &JobRecord) -> Result<Option<bool>> {
    Ok(c.query_row(
        concat!(
            "SELECT s.archived = 0
                AND NOT EXISTS(SELECT 1 FROM agents WHERE id = s.id AND state = 'cancelled')
           FROM tools monitor JOIN runs r ON r.id = monitor.run_id AND r.session_id = monitor.session_id
           JOIN sessions s ON s.id = r.session_id
          WHERE monitor.id = ?1 AND r.id = ?2 AND s.id = ?3 AND ",
            monitor_invocation!()
        ),
        params![
            job.tool_id.to_string(),
            job.run_id.to_string(),
            job.session_id.to_string()
        ],
        |row| row.get(0),
    )
    .optional()?)
}

/// Whether the journal has taken the jobs step.
pub(crate) fn available(c: &Connection) -> Result<bool> {
    Ok(schema::version(c)? >= schema::JOB_SCHEMA_VERSION)
}

pub(crate) fn running_job(c: &Connection, session_id: SessionId) -> Result<Option<JobId>> {
    if !available(c)? {
        return Ok(None);
    }
    c.query_row(
        "SELECT job_id FROM tool_jobs WHERE session_id = ?1 AND state = 'running'
         ORDER BY job_id LIMIT 1",
        [session_id.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|id| parse_job_id(&id))
    .transpose()
}

/// The job a tool call detached into, if any.
pub(crate) fn job_of_tool(c: &Connection, tool_id: ToolInvocationId) -> Result<Option<JobRecord>> {
    if !available(c)? {
        return Ok(None);
    }
    c.query_row(
        &format!("SELECT {COLUMNS} FROM tool_jobs WHERE tool_id = ?1"),
        [tool_id.to_string()],
        record,
    )
    .optional()?
    .transpose()
}

fn get_job(c: &Connection, id: JobId) -> Result<Option<JobRecord>> {
    if !available(c)? {
        return Ok(None);
    }
    c.query_row(
        &format!("SELECT {COLUMNS} FROM tool_jobs WHERE job_id = ?1"),
        [id.to_string()],
        record,
    )
    .optional()?
    .transpose()
}

pub(crate) fn running_jobs(
    c: &Connection,
    session_id: Option<SessionId>,
) -> Result<Vec<JobRecord>> {
    query_running_jobs(c, session_id, Some(LISTED))
}

fn query_running_jobs(
    c: &Connection,
    session_id: Option<SessionId>,
    limit: Option<u32>,
) -> Result<Vec<JobRecord>> {
    if !available(c)? {
        return Ok(Vec::new());
    }
    // A negative SQLite LIMIT returns every matching row.
    let limit = limit.map_or(-1, i64::from);
    let mut statement = c.prepare(&format!(
        "SELECT {COLUMNS} FROM tool_jobs
         WHERE state = 'running' AND (?1 IS NULL OR session_id = ?1)
         ORDER BY started_at, job_id LIMIT ?2"
    ))?;
    statement
        .query_map(params![session_id.map(|id| id.to_string()), limit], record)?
        .map(|row| row?)
        .collect()
}

fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<JobRecord>> {
    let id: String = row.get(0)?;
    let session_id: String = row.get(1)?;
    let run_id: String = row.get(2)?;
    let tool_id: String = row.get(3)?;
    let state: String = row.get(11)?;
    let output: Option<String> = row.get(13)?;
    let started_at: i64 = row.get(9)?;
    let timeout_at: i64 = row.get(10)?;
    let ended_at: Option<i64> = row.get(14)?;
    let process = ProcessIdentity {
        pid: row.get(5)?,
        start_identity: row.get(7)?,
        boot_identity: row.get(8)?,
        process_group: row.get(6)?,
    };
    let command: String = row.get(4)?;
    let exit_code: Option<i32> = row.get(12)?;
    Ok((|| {
        Ok(JobRecord {
            id: parse_job_id(&id)?,
            session_id: session_id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid job session".into()))?,
            run_id: run_id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid job run".into()))?,
            tool_id: tool_id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid job tool".into()))?,
            command,
            process,
            started_at: started_at.max(0) as u64,
            timeout_at: timeout_at.max(0) as u64,
            state: serde_json::from_value(serde_json::Value::String(state))?,
            exit_code,
            output: output
                .map(|output| serde_json::from_str(&output))
                .transpose()?,
            ended_at: ended_at.map(|at| at.max(0) as u64),
        })
    })())
}

fn parse_job_id(raw: &str) -> Result<JobId> {
    raw.parse()
        .map_err(|_| StoreError::Corrupt("invalid job ID".into()))
}

/// A job's end notice as one line, outcome first, at most `chars`
/// characters: what a summary line shows of it. `None` for other mail.
pub(crate) fn notice_preview(
    c: &Connection,
    event: &MailEvent,
    chars: usize,
) -> Result<Option<String>> {
    let (id, outcome) = match event {
        MailEvent::JobExited {
            job,
            exit_code,
            timed_out,
            killed_by_user,
            ..
        } => {
            let record = get_job(c, *job)?;
            if let Some(record) = &record
                && matches!(
                    (record.state, record.exit_code),
                    (JobState::TimedOut, _) | (JobState::Exited, Some(0))
                )
                && monitor_for_session(c, record)?.is_some()
            {
                return Ok(Some(preview(
                    &format!("Monitor ended (job {})", short_id(*job)),
                    chars,
                )));
            }
            let killed = record.is_some_and(|job| job.state == JobState::Killed);
            let outcome = match exit_code {
                _ if *timed_out => "timed out".to_owned(),
                _ if *killed_by_user => "was killed by you".to_owned(),
                _ if killed => "was stopped".to_owned(),
                Some(0) => "finished".to_owned(),
                Some(code) => format!("failed with exit code {code}"),
                None => "ended, exit code unknown".to_owned(),
            };
            (*job, outcome)
        }
        MailEvent::JobLost { job } => (*job, "was lost when Quip restarted".to_owned()),
        _ => return Ok(None),
    };
    let command = get_job(c, id)?.map(|job| job.command).unwrap_or_default();
    Ok(Some(preview(
        &format!("Background job {} {outcome}: {command}", short_id(id)),
        chars,
    )))
}

fn quoted(command: &str) -> String {
    format!("`{}`", preview(command, COMMAND_CHARS))
}

/// The notice for a job that ended: how, what the stop could not verify,
/// the end of its output, and whether all of it is attached.
fn exit_text(
    job: &JobRecord,
    by_user: bool,
    tail: &str,
    notes: &[String],
    monitor: bool,
) -> String {
    let name = format!(
        "background command {} (job {})",
        quoted(&job.command),
        job.id
    );
    let seconds = job.timeout_at.saturating_sub(job.started_at).div_ceil(1000);
    let mut text = match (job.state, job.exit_code) {
        (JobState::TimedOut, _) if monitor => {
            let unit = if seconds == 1 { "second" } else { "seconds" };
            format!("Monitor ended after {seconds} {unit} (job {}).", job.id)
        }
        (JobState::Exited, Some(0)) if monitor => format!("Monitor ended (job {}).", job.id),
        (JobState::TimedOut, _) => format!(
            "Your {name} reached its timeout and was stopped, a failure. Its call's {seconds}-second limit still applied after it moved to the background. Changes it made before the stop remain."
        ),
        (JobState::Killed, _) if by_user => format!("The user killed your {name}."),
        (JobState::Killed, _) => format!("Your {name} was stopped."),
        (_, Some(0)) if !notes.is_empty() => {
            format!("Your {name} exited with code 0 but needs verification.")
        }
        (_, Some(0)) => {
            let mut result = format!("Your {name} finished (shell exit code 0).");
            if job.command.contains('|') {
                result.push_str(" A pipeline can hide earlier failures. Check the output or run the check without a pipe.");
            }
            result
        }
        (_, Some(code)) => format!("Your {name} failed with exit code {code}."),
        (_, None) => format!(
            "Your {name} ended. Its exit code is unknown: Quip restarted while it ran. Check its effects before you rely on them."
        ),
    };
    for note in notes {
        text.push(' ');
        text.push_str(note);
    }
    if tail.trim().is_empty() {
        if !monitor && notes.is_empty() && job.output.is_none() && job.exit_code.is_some() {
            text.push_str("\nIt printed nothing.");
        }
    } else {
        text.push_str("\nCaptured output:\n");
        text.push_str(tail.trim_end_matches('\n'));
    }
    if job.output.is_some() {
        text.push_str("\nIts captured output is attached.");
    }
    text
}
