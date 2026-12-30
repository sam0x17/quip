//! What the terminal and the CLI show about a chat's agent mail: where each
//! message stands, the bounded summary a chat's pending area polls, and the
//! badges `quip resume` shows. Nothing here writes to the journal.

use super::*;
use std::collections::HashSet;

/// Mail `m` (with context `a`, if any) is not a quiet note its recipient
/// wrote to itself. A session's notes to itself wait for its next turn and
/// are not shown as unread or held, but those that wake it, such as a
/// background job's end or a wait's timeout, are: they need its attention
/// as mail from others does.
macro_rules! not_a_quiet_note {
    () => {
        "(m.sender != m.recipient
          OR (a.id IS NOT NULL AND coalesce(json_extract(a.record, '$.quiet'), 0) = 0))"
    };
}

/// What reads of agent mail need from the daemon: whether the engine admits
/// turns, and what child mail does to a root chat the user paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailView {
    pub engine_available: bool,
    pub provider_wakes: bool,
    pub paused_root: PausedRootMail,
}

impl MailView {
    /// A daemon with no executor starts no turns, so idle mail waits.
    pub const STOPPED: Self = Self {
        engine_available: false,
        provider_wakes: false,
        paused_root: PausedRootMail::Hold,
    };

    pub const fn running(paused_root: PausedRootMail) -> Self {
        Self {
            engine_available: true,
            provider_wakes: true,
            paused_root,
        }
    }

    pub(super) fn admits(self, c: &Connection, id: SessionId) -> Result<bool> {
        if self.engine_available || !self.provider_wakes {
            return Ok(self.engine_available);
        }
        // No model selected means a local default. For new children the
        // route is authoritative, even if a local id has a provider prefix.
        // Root chats and older children have just the saved model id.
        let preferences = chat_models::load(c, id)?;
        let Some(provider) = preferences
            .model
            .as_deref()
            .and_then(ExternalProviderId::of_model)
        else {
            return Ok(false);
        };
        Ok(match preferences.agent_route.as_deref() {
            Some(AgentModelRoute::Local { .. }) => false,
            Some(AgentModelRoute::External { provider_id, .. }) => *provider_id == provider,
            None => true,
        })
    }
}

/// A page of one mailbox: mail after `after` and before `before`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InboxQuery {
    pub after: MailSequence,
    pub before: Option<MailSequence>,
    pub limit: u32,
    /// Only mail its recipient's model has not answered after reading, and
    /// the questions it still owes answers to, read or not.
    pub unread_only: bool,
    pub newest_first: bool,
}

/// How long a sent message stays visible when it no longer needs attention.
const SENT_WINDOW_MS: u64 = 5 * 60 * 1_000;
/// The most unread messages whose state one read classifies by waking rule.
const UNREAD_SCAN: u32 = 512;

/// A direct assignment as listed to its parent, including closed assignments.
#[derive(Debug, serde::Deserialize)]
pub struct AgentListEntry {
    pub id: AgentId,
    pub state: AgentState,
    pub objective: String,
    pub workspace: AgentWorkspace,
    pub permissions: AgentPermissions,
    pub model: String,
    pub effort: Option<String>,
}

impl Store {
    /// Read the assignment and model preferences together. Keep the original
    /// selection on the records returned by `list_agents` and command replay.
    pub fn agent_list_page(
        &self,
        parent: SessionId,
        after: Option<AgentId>,
        limit: u32,
    ) -> Result<Vec<AgentListEntry>> {
        query_limit(limit)?;
        session(&self.connection, parent)?;
        if !schema_available(&self.connection)? {
            return Ok(Vec::new());
        }
        page_records(
            &self.connection,
            concat!(
                "SELECT json_object(
                    'id', a.id, 'state', a.state,
                    'objective', substr(json_extract(a.record, '$.objective'), 1, 512),
                    'workspace', json_extract(a.record, '$.workspace'),
                    'permissions', json_extract(a.record, '$.permissions'), ",
                chat_models::model_fields!(1024),
                ")
                 FROM agents a LEFT JOIN chat_model_preferences p ON p.session_id=a.id
                 WHERE a.parent_id=?1 AND a.id>?2 ORDER BY a.id LIMIT ?3"
            ),
            params![
                parent.to_string(),
                after.map(|id| id.to_string()).unwrap_or_default(),
                limit
            ],
        )
    }

    /// A page of the mailbox with each message's acceptance time and state.
    pub fn agent_inbox_page(
        &self,
        id: SessionId,
        query: InboxQuery,
        view: MailView,
        now: TimestampMs,
    ) -> Result<Vec<AgentInboxItem>> {
        query_limit(query.limit)?;
        let snapshot = self.connection.unchecked_transaction()?;
        session(&snapshot, id)?;
        if !schema_available(&snapshot)? {
            return self.read_agent_inbox(id, query.after, query.limit);
        }
        let cursor = mailbox(&snapshot, id)?;
        // Unread mail, and the questions the chat owes answers to however
        // long ago it read them. A chat that ended owes none.
        let (read, owed) = if query.unread_only {
            (cursor.read, ended(&snapshot, id)?.is_none())
        } else {
            (0, false)
        };
        let before = query.before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64);
        // A one-turn answer run may have read external mail whose reply is
        // still owed. Merge its sequences before the item and byte limits.
        // Appending an older message to a short page would skip the messages
        // between that page and the appended one on the next cursor.
        let external = if query.unread_only && read > query.after {
            let sequences: Vec<_> = external::owed_replies(&snapshot, id)?
                .into_iter()
                .map(|reply| reply.sequence)
                .filter(|&sequence| sequence <= read && sequence > query.after && sequence < before)
                .collect();
            Some(serde_json::to_string(&sequences)?)
        } else {
            None
        };
        let mut items: Vec<AgentInboxItem> = page_records(
            &snapshot,
            if query.newest_first {
                INBOX_NEWEST
            } else {
                INBOX_OLDEST
            },
            params![
                id.to_string(),
                sql_integer(query.after)?,
                sql_integer(before)?,
                query.limit,
                sql_integer(read)?,
                owed,
                external
            ],
        )?;
        let unread = Unread::new(&snapshot, id, view, &self.limits, now)?;
        for item in &mut items {
            item.state = Some(unread.state(&snapshot, &cursor, item)?);
        }
        Ok(items)
    }

    /// The summary of `id`'s agent mail that its pending area shows.
    pub fn mailbox_summary(
        &self,
        id: SessionId,
        view: MailView,
        now: TimestampMs,
    ) -> Result<MailboxSummary> {
        let snapshot = self.connection.unchecked_transaction()?;
        let cursor = mailbox(&snapshot, id)?;
        if !schema_available(&snapshot)? {
            return Ok(MailboxSummary {
                cursor,
                waiting_goal: goals::waiting_for_chat(&snapshot, id)?,
                ..MailboxSummary::default()
            });
        }
        let c = &snapshot;
        let lines = MailboxSummary::LINES as u32;
        let mut sent = Vec::new();
        for mail in ids(
            c,
            SENT_LINES,
            params![
                id.to_string(),
                sql_integer(now.saturating_sub(SENT_WINDOW_MS))?,
                lines
            ],
        )? {
            sent.extend(line(c, mail)?);
        }
        let jobs = jobs::running_jobs(c, Some(id))?;
        let mut summary = MailboxSummary {
            // A terminal assignment stays in history even during a one-off
            // reply. An explicit new objective returns it to pending.
            active_agents: page_records(
                c,
                concat!(
                    "SELECT json_object(
                    'agent_id', a.id, 'name', substr(json_extract(s.record, '$.name'), 1, 80), ",
                    chat_models::model_fields!(128),
                    // Prefer an observed automatic window for the selected local model.
                    // At registration the assigned window is authoritative, even when
                    // Full saved the model limit or the engine deferred sizing.
                    // Later ceilings can narrow that grant, never prove a larger one.
                    ",
                    'context_tokens', nullif(CASE
                        WHEN json_extract(p.record, '$.agent_route.kind') IS NOT 'external'
                         AND json_extract(p.record, '$.context_tokens') IS NULL
                         AND json_extract(p.record, '$.managed_window[0]') =
                             coalesce(json_extract(p.record, '$.model'), json_extract(a.record, '$.model'))
                        THEN json_extract(p.record, '$.managed_window[1]')
                        WHEN coalesce(json_extract(p.record, '$.revision'), 0) = 0
                        THEN json_extract(a.record, '$.context.window_tokens')
                        WHEN json_extract(p.record, '$.model') IS NOT json_extract(a.record, '$.model')
                        THEN NULL
                        WHEN json_extract(p.record, '$.agent_route.kind') = 'external'
                        THEN (SELECT min(w.value, json_extract(a.record, '$.context.window_tokens'))
                              FROM json_each(p.record, '$.context_by_model') w
                              WHERE w.key = json_extract(p.record, '$.model'))
                        ELSE min(json_extract(p.record, '$.context_tokens'),
                                 json_extract(a.record, '$.context.window_tokens'))
                    END, 0),
                    'assignment_event', coalesce(json_extract(a.record, '$.assignment_event'), 0),
                    'state', coalesce(r.state, a.state), 'run_id', r.id,
                    'started_at_ms', coalesce(json_extract(r.record, '$.attempt_started_at'),
                                              json_extract(a.record, '$.updated_at')))
                 FROM agents a JOIN sessions s ON s.id=a.id
                 LEFT JOIN chat_model_preferences p ON p.session_id=a.id
                 LEFT JOIN runs r ON r.session_id=a.id AND r.branch_id=a.branch_id
                    AND r.state NOT IN ('completed','cancelled') AND r.state IN ('running','waiting')
                 WHERE a.parent_id=?1 AND ",
                    active_assignment!(),
                    " ORDER BY r.id IS NULL, a.id LIMIT ?2"
                ),
                params![id.to_string(), AgentSettings::MAX_FAN_OUT],
            )?,
            monitor: monitor_progress(c, id, &jobs, cursor.accepted)?,
            monitor_readings: monitor_readings(c, id, &cursor)?,
            cursor,
            sent,
            timer: turns::standalone_timer(c, id)?,
            wake_timers: wake_timers::list(c, id)?,
            waiting_goal: goals::waiting_for_chat(c, id)?,
            running_jobs: u32::try_from(jobs.len()).unwrap_or(u32::MAX),
            jobs: jobs
                .into_iter()
                .take(usize::from(JobLimits::default().per_session))
                .map(|job| BackgroundJob {
                    id: job.id,
                    label: preview(&job.command, 48),
                    started_at: job.started_at,
                    last_line: None,
                    recent_lines: Vec::new(),
                })
                .collect(),
            ..MailboxSummary::default()
        };
        // An empty inbox does not imply an idle chat. The user may
        // have sent mail, spawned agents, started jobs or set a timer.
        // Read those above in the same snapshot as the cursor.
        if summary.cursor.accepted == 0 {
            return Ok(summary);
        }
        let owed = owed(c, id)?;
        let mut questions = Vec::new();
        for question in owed.iter().take(MailboxSummary::LINES) {
            if let Some(mut line) = line(c, question.id)? {
                line.waiting = question.waiting;
                questions.push(line);
            }
        }
        let mut unread = Vec::new();
        for mail in ids(
            c,
            UNREAD_LINES,
            params![id.to_string(), sql_integer(summary.cursor.read)?, lines],
        )? {
            unread.extend(line(c, mail)?);
        }
        // External mail whose reply is owed at the next full turn is still
        // unread, though a one-turn answer run read it. While that run's
        // model request is open, the mail is past the read cursor and so
        // listed and counted above already; once its model answered, it is
        // older than anything unread above.
        let owed_replies = external::owed_replies(c, id)?;
        for owed in owed_replies.iter().rev() {
            if unread.len() >= MailboxSummary::LINES {
                break;
            }
            if unread.iter().any(|line| line.id == owed.mail) {
                continue;
            }
            unread.extend(line(c, owed.mail)?);
        }
        let read_but_owed = owed_replies
            .iter()
            .filter(|owed| owed.sequence <= summary.cursor.read)
            .count();
        let unread_count: u32 = c.query_row(
            concat!(
                "SELECT count(*) FROM mail m LEFT JOIN agent_mail a ON a.id = m.id
                 WHERE m.recipient = ?1 AND m.sequence > ?2 AND ",
                not_a_quiet_note!()
            ),
            params![id.to_string(), sql_integer(summary.cursor.read)?],
            |row| row.get(0),
        )?;
        let unread_count =
            unread_count.saturating_add(u32::try_from(read_but_owed).unwrap_or(u32::MAX));
        let state = Unread::new(c, id, view, &self.limits, now)?;
        summary.questions = questions;
        summary.open_questions = u32::try_from(owed.len()).unwrap_or(u32::MAX);
        summary.unread = unread;
        summary.unread_count = unread_count;
        summary.held = state.hold(c, id)?;
        summary.deferred = state.deferral(c, id)?;
        Ok(summary)
    }

    /// What `quip resume` shows beside `id` about its agent mail, if
    /// anything.
    pub fn mail_badges(
        &self,
        id: SessionId,
        view: MailView,
        now: TimestampMs,
    ) -> Result<Option<MailBadges>> {
        let snapshot = self.connection.unchecked_transaction()?;
        self.mail_badges_in_snapshot(&snapshot, id, view, now, false)
    }

    pub(crate) fn mail_badges_in_snapshot(
        &self,
        c: &rusqlite::Transaction<'_>,
        id: SessionId,
        view: MailView,
        now: TimestampMs,
        session_checked: bool,
    ) -> Result<Option<MailBadges>> {
        if !schema_available(c)? {
            return Ok(None);
        }
        // Most cards have neither incoming mail nor mail-started turns.
        // Probe both indexes in this card's snapshot. Each job still
        // yields to new mail and turns between cards.
        let key = id.to_string();
        let (has_mail, has_turns): (bool, bool) = c
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM mail WHERE recipient = ?1),
                        EXISTS(SELECT 1 FROM agent_turns
                                WHERE session_id = ?1 AND mail_started = 1)",
            )?
            .query_row([&key], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut badges = MailBadges::default();
        if has_mail {
            let state = Unread::new(c, id, view, &self.limits, now)?;
            badges.held = state.hold(c, id)?.map_or(0, |hold| hold.messages);
            if state.ended.is_none() {
                let owed = obligations::owed_questions(c, id, MAX_QUERY_ITEMS)?;
                badges.open_questions = u32::try_from(owed.len()).unwrap_or(u32::MAX);
            }
            if state.deferred.is_some() {
                badges.deferred =
                    u32::try_from(state.waking_from_agents().len()).unwrap_or(u32::MAX);
            }
        } else if !session_checked {
            // The picker summary already decoded this session in the same
            // snapshot. Standalone reads must still catch missing or corrupt rows.
            session(c, id)?;
        }
        if has_turns {
            // Read the timestamp as an integer before comparing it. SQLite
            // sorts text above numbers, so a damaged timestamp would otherwise
            // silently hide every mail-started turn.
            let since: Option<i64> = c
                .prepare_cached(
                    "SELECT max(json_extract(record, '$.created_at')) FROM nodes
                     WHERE session_id = ?1 AND json_extract(record, '$.payload.type') = 'message'
                       AND json_extract(record, '$.payload.data.role') = 'user'",
                )?
                .query_row([&key], |row| row.get(0))?;
            badges.mail_turns = c
                .prepare_cached(
                    "SELECT count(*) FROM agent_turns
                     WHERE session_id = ?1 AND mail_started = 1 AND started_at > ?2",
                )?
                .query_row(params![key, since.unwrap_or(-1)], |row| row.get(0))?;
        }
        Ok((!badges.is_empty()).then_some(badges))
    }
}

// Look up only the bounded list of live jobs. A matching invocation
// with no interval is a stream. An ordinary command returns no row.
const MONITOR_CADENCE: &str = concat!(
    "SELECT CASE WHEN json_type(monitor.record, '$.arguments.every_seconds') = 'integer'
            AND json_extract(monitor.record, '$.arguments.every_seconds') BETWEEN 1 AND 1800
            THEN json_extract(monitor.record, '$.arguments.every_seconds') END
     FROM tools monitor WHERE monitor.id = ?1 AND monitor.run_id = ?2
       AND monitor.session_id = ?3 AND ",
    jobs::monitor_invocation!()
);

// Seek backward by recipient and sequence. Unary + keeps SQLite from
// picking the sender index for self-mail. The typed system event gates
// access to the body even if another message looks like a reading.
macro_rules! monitor_mail {
    () => {
        " FROM mail m CROSS JOIN agent_mail a ON a.id = m.id
          WHERE m.recipient = ?1 AND m.sequence > ?2 AND m.sequence <= ?3
            AND +m.sender = m.recipient AND a.accepted_at IS NOT NULL
            AND json_extract(a.record, '$.origin') = 'system'
            AND json_extract(a.record, '$.event.kind') = 'monitor'"
    };
}

const PENDING_READINGS: &str = concat!(
    "SELECT json_object('id', m.id, 'accepted_at', a.accepted_at,
                        'job', json_extract(a.record, '$.event.job'),
                        'offset', json_extract(a.record, '$.event.offset'),
                        'body', json_extract(m.record, '$.mail.body'))",
    monitor_mail!(),
    " ORDER BY m.sequence DESC LIMIT 120"
);

fn monitor_readings(
    c: &Connection,
    id: SessionId,
    cursor: &MailboxCursor,
) -> Result<Vec<MonitorReading>> {
    if cursor.consumed == cursor.accepted {
        return Ok(Vec::new());
    }
    let after = cursor.accepted.saturating_sub(u64::from(UNREAD_SCAN));
    let mut readings = page_records(
        c,
        PENDING_READINGS,
        params![
            id.to_string(),
            sql_integer(cursor.consumed.max(after))?,
            sql_integer(cursor.accepted)?
        ],
    )?;
    readings.reverse();
    Ok(readings)
}

// Include already consumed observations in the clock. Match by job
// even when several monitors have the same label.
const LAST_READING: &str = concat!(
    "SELECT a.accepted_at",
    monitor_mail!(),
    " AND json_extract(a.record, '$.event.job') = ?4 ORDER BY m.sequence DESC LIMIT 1"
);

fn monitor_progress(
    c: &Connection,
    id: SessionId,
    jobs: &[JobRecord],
    accepted: MailSequence,
) -> Result<Option<MonitorProgress>> {
    if jobs.is_empty() {
        return Ok(None);
    }
    let key = id.to_string();
    let mut cadence = c.prepare_cached(MONITOR_CADENCE)?;
    let mut count = 0;
    let mut selected: Option<(&JobRecord, Option<u32>)> = None;
    for job in jobs {
        let Some(interval) = cadence
            .query_row(
                params![job.tool_id.to_string(), job.run_id.to_string(), key],
                |row| row.get::<_, Option<u32>>(0),
            )
            .optional()?
        else {
            continue;
        };
        count += 1;
        // Jobs arrive oldest first. Prefer a countdown over a stream.
        if selected.is_none_or(|(_, current)| current.is_none() && interval.is_some()) {
            selected = Some((job, interval));
        }
    }
    let Some((job, every_seconds)) = selected else {
        return Ok(None);
    };
    let last_reading_at = if accepted == 0 {
        None
    } else {
        c.prepare_cached(LAST_READING)?
            .query_row(
                params![
                    key,
                    sql_integer(accepted.saturating_sub(u64::from(UNREAD_SCAN)))?,
                    sql_integer(accepted)?,
                    job.id.to_string()
                ],
                |row| crate::read_u64(row, 0),
            )
            .optional()?
    };
    Ok(Some(MonitorProgress {
        job: job.id,
        count,
        started_at: job.started_at,
        timeout_at: job.timeout_at,
        every_seconds,
        last_reading_at,
    }))
}

/// Mail to `?1` after `?2` and before `?3`, at most `?4` messages: those
/// after `?5`, and with `?6` also the questions it owes answers to whose
/// asker can still read one. `?7` adds external mail still owed a reply.
macro_rules! inbox_page {
    ($order:literal) => {
        concat!(
            "SELECT json_object('item', json(m.record), 'context', json(qa.record),
                                'accepted_at', qa.accepted_at)
             FROM mail m LEFT JOIN agent_mail qa ON qa.id = m.id
             WHERE m.recipient = ?1 AND m.sequence > ?2 AND m.sequence < ?3
               AND (m.sequence > ?5
                    OR m.sequence IN (SELECT value FROM json_each(?7) AS owed_external)
                    OR (?6 AND qa.id IS NOT NULL AND EXISTS(
                        SELECT 1 FROM mail q WHERE q.id = m.id
                          AND json_extract(q.record, '$.mail.kind') = 'question' AND ",
            answerable!(),
            " AND ",
            unanswered!(),
            " AND NOT EXISTS(SELECT 1 FROM sessions qs WHERE qs.id = q.sender AND qs.archived = 1)
              AND NOT EXISTS(SELECT 1 FROM agents qr WHERE qr.id = q.sender
                                                      AND qr.state = 'cancelled'))))
             ORDER BY m.sequence ",
            $order,
            " LIMIT ?4"
        )
    };
}

const INBOX_OLDEST: &str = inbox_page!("ASC");

pub(super) const INBOX_NEWEST: &str = inbox_page!("DESC");

/// Unread mail to `?1` after `?2`, other than questions, what the user
/// wrote and quiet notes to itself, newest first.
const UNREAD_LINES: &str = concat!(
    "SELECT m.id FROM mail m JOIN agent_mail a ON a.id = m.id
     WHERE m.recipient = ?1 AND m.sequence > ?2 AND ",
    not_a_quiet_note!(),
    " AND json_extract(m.record, '$.mail.kind') != 'question'
       AND json_extract(a.record, '$.origin') != 'user'
     ORDER BY m.sequence DESC LIMIT ?3"
);

/// What the user wrote on `?1`'s edges since `?2`, or that is still unread,
/// newest first. Cancelled or deleted recipients get a final notice. Once
/// an assignment ends, only an explicit question for that assignment can
/// still wake it. Other notes stay in the inbox without pinning a preview.
const SENT_LINES: &str = "SELECT m.id FROM mail m JOIN agent_mail a ON a.id = m.id
         LEFT JOIN mailbox_cursors b ON b.session_id = m.recipient
         JOIN sessions s ON s.id = m.recipient
         LEFT JOIN agents g ON g.id = m.recipient
     WHERE (m.sender = ?1 OR m.recipient = ?1) AND m.sender != m.recipient
       AND json_extract(a.record, '$.origin') = 'user'
       AND (coalesce(a.accepted_at, 0) >= ?2
            OR (m.sequence > coalesce(b.read, 0)
                AND CASE WHEN s.archived = 1 OR g.state = 'cancelled'
                         THEN max(s.updated_at,
                                  coalesce(json_extract(g.record, '$.updated_at'), 0)) >= ?2
                         WHEN g.state IN ('complete','failed')
                         THEN json_extract(a.record, '$.reopened_assignment')
                              IS coalesce(json_extract(g.record, '$.assignment_event'), 0)
                         ELSE 1 END))
     ORDER BY a.first_event DESC LIMIT ?3";

/// Unconsumed mail to `?1` that starts a turn by itself, with whether a
/// user wrote it, in mailbox order.
const WAKING_MAIL: &str = concat!(
    "SELECT m.id, m.sender, json_extract(a.record, '$.origin') = 'user'
     FROM mail m JOIN agent_mail a ON a.id = m.id
         JOIN mailbox_cursors b ON b.session_id = m.recipient
     WHERE m.recipient = ?1 AND m.sequence > b.consumed AND ",
    wakes!("?2"),
    " ORDER BY m.sequence LIMIT ?3"
);

fn ids(c: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<MailId>> {
    let mut statement = c.prepare_cached(sql)?;
    let rows = statement.query_map(params, |row| row.get::<_, String>(0))?;
    rows.map(|row| {
        row?.parse()
            .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))
    })
    .collect()
}

/// One message as a summary line, with its parties named. External mail
/// names its sender by the label it gave.
fn line(c: &Connection, id: MailId) -> Result<Option<MailLine>> {
    type Row = (
        String,
        Option<String>,
        Option<i64>,
        bool,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = c
        .query_row(
            "SELECT m.record, json_extract(a.record, '$.origin'), a.accepted_at,
                    m.sequence <= coalesce(b.read, 0), json_extract(a.record, '$.event'),
                    json_extract(a.record, '$.external')
             FROM mail m LEFT JOIN agent_mail a ON a.id = m.id
                 LEFT JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((record, origin, accepted_at, read, event, external)) = row else {
        return Ok(None);
    };
    check_record(&record)?;
    let mail = serde_json::from_str::<MailItem>(&record)?.mail;
    // A job's end leads with its command; its line leads with the outcome.
    let job_line = match event {
        Some(event) if mail.from == mail.to => {
            let event = serde_json::from_str::<MailEvent>(&event)?;
            jobs::notice_preview(c, &event, MailboxSummary::PREVIEW)?
        }
        _ => None,
    };
    let origin = origin
        .map(|origin| serde_json::from_value(serde_json::Value::String(origin)))
        .transpose()?
        .unwrap_or(AgentMailOrigin::Unknown);
    let external = external
        .map(|external| serde_json::from_str::<ExternalMail>(&external))
        .transpose()?
        .filter(|_| origin == AgentMailOrigin::External);
    let from_name = match &external {
        Some(sender) => sender.label.clone(),
        None => session_label(c, mail.from)?,
    };
    Ok(Some(MailLine {
        id: mail.id,
        kind: mail.kind,
        origin,
        from: mail.from,
        from_name,
        to: mail.to,
        to_name: session_label(c, mail.to)?,
        preview: job_line.unwrap_or_else(|| preview(&mail.body, MailboxSummary::PREVIEW)),
        accepted_at: accepted_at.map(|at| at.max(0) as u64),
        read,
        undelivered: if read { None } else { ended(c, mail.to)? },
        waiting: false,
        external,
    }))
}

/// Why mail to `id` that it has not read never will be: it is a cancelled
/// agent, or its chat was deleted.
fn ended(c: &Connection, id: SessionId) -> Result<Option<UndeliveredCause>> {
    if session(c, id)?.archived {
        return Ok(Some(UndeliveredCause::Deleted));
    }
    Ok(find_agent(c, id)?
        .filter(|agent| agent.state == AgentState::Cancelled)
        .map(|_| UndeliveredCause::Cancelled))
}

/// The questions `id` owes answers to. A cancelled or deleted chat can no
/// longer answer any.
fn owed(c: &Connection, id: SessionId) -> Result<Vec<obligations::OpenQuestion>> {
    if ended(c, id)?.is_some() {
        return Ok(Vec::new());
    }
    obligations::owed_questions(c, id, MAX_QUERY_ITEMS)
}

/// Where mail `mail` to `id` stands now, as its inbox shows it; `None` for
/// mail the journal does not hold.
pub(in crate::agents) fn mail_state(
    c: &Connection,
    id: SessionId,
    mail: MailId,
    view: MailView,
    limits: &MailLimits,
    now: TimestampMs,
) -> Result<Option<MailState>> {
    let Some(saved) = mail::lookup(c, mail)? else {
        return Ok(None);
    };
    let item = AgentInboxItem::new(saved.envelope.item, Some(saved.envelope.context));
    let cursor = mailbox(c, id)?;
    Unread::new(c, id, view, limits, now)?
        .state(c, &cursor, &item)
        .map(Some)
}

/// Why unread mail to one session waits, as of one read.
struct Unread {
    session: SessionId,
    /// The session was cancelled or deleted, so it reads nothing more.
    ended: Option<UndeliveredCause>,
    /// A live turn reads it before its next model request.
    live: bool,
    hold: Option<HoldReason>,
    /// Why mail from outside Quip waits where other mail would start a
    /// one-turn answer run (see `answers::external_hold`).
    external_hold: Option<HoldReason>,
    /// Mail starts no turn in the session: it was imported, so only a turn
    /// the user starts reads its mail.
    imported: bool,
    /// When a rate limit lets mail that wakes the session start its turn.
    deferred: Option<TimestampMs>,
    /// Unconsumed mail that starts a turn by itself, with its sender and
    /// whether the user wrote it.
    waking: Vec<(MailId, SessionId, bool)>,
}

impl Unread {
    fn new(
        c: &Connection,
        id: SessionId,
        view: MailView,
        limits: &MailLimits,
        now: TimestampMs,
    ) -> Result<Self> {
        let ended = ended(c, id)?;
        if ended.is_some() {
            return Ok(Self {
                session: id,
                ended,
                live: false,
                hold: None,
                external_hold: None,
                imported: false,
                deferred: None,
                waking: Vec::new(),
            });
        }
        let run = commands::live_run(c, id)?;
        let live = run.as_ref().is_some_and(|run| {
            matches!(run.state, RunState::Running | RunState::Waiting) && !run.pause_requested
        });
        let hold = if live {
            None
        } else {
            answers::hold_reason(c, id, view.admits(c, id)?, view.paused_root)?
        };
        let external_hold = if live || hold.is_some() {
            None
        } else {
            let agent = find_agent(c, id)?;
            answers::external_hold(c, id, agent.as_ref(), run.as_ref(), view.paused_root)?
        };
        let imported = crate::legacy_import::is_imported_session(c, id)?;
        let waking = {
            let mut statement = c.prepare_cached(WAKING_MAIL)?;
            let rows = statement.query_map(
                params![id.to_string(), limits.chatter_limit, UNREAD_SCAN],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )?;
            let mut waking = Vec::new();
            for row in rows {
                let (mail, sender, user) = row?;
                waking.push((
                    mail.parse()
                        .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?,
                    sender
                        .parse()
                        .map_err(|_| StoreError::Corrupt("invalid mail sender".into()))?,
                    user,
                ));
            }
            waking
        };
        let deferred = if live || hold.is_some() || waking.iter().all(|(_, _, user)| *user) {
            None
        } else {
            delivery::deferral(c, limits, id, now)?
        };
        Ok(Self {
            session: id,
            ended,
            live,
            hold,
            external_hold,
            imported,
            deferred,
            waking,
        })
    }

    fn state(
        &self,
        c: &Connection,
        cursor: &MailboxCursor,
        item: &AgentInboxItem,
    ) -> Result<MailState> {
        let mail = &item.item.mail;
        if mail.kind == MailKind::Question {
            let answer: Option<String> = c
                .query_row(
                    "SELECT id FROM mail WHERE reply_to = ?1
                       AND json_extract(record, '$.mail.kind') = 'answer'
                     ORDER BY rowid LIMIT 1",
                    [mail.id.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(answer) = answer {
                return Ok(MailState::Answered {
                    answer: answer
                        .parse()
                        .map_err(|_| StoreError::Corrupt("invalid mail ID".into()))?,
                });
            }
        }
        let sequence = item.item.sequence;
        // gent-host: external mail that a one-turn answer run read, but
        // could not reply to, waits for the chat's next full turn as mail
        // that was never read does.
        let owed = sequence <= cursor.consumed
            && item
                .context
                .as_ref()
                .and_then(|context| context.external.as_ref())
                .is_some_and(|external| external.expects_reply)
            && external::reply_owed(c, self.session, mail.id)?;
        if sequence <= cursor.read && !owed {
            return Ok(MailState::Read);
        }
        if let Some(cause) = self.ended {
            return Ok(MailState::Undelivered { cause });
        }
        if sequence <= cursor.consumed && !owed {
            return Ok(MailState::Staged);
        }
        if self.live {
            return Ok(MailState::Pending);
        }
        if let Some(reason) = &self.hold {
            return Ok(MailState::Held {
                reason: reason.clone(),
            });
        }
        if chain_limited(c, mail.id)? {
            return Ok(MailState::Held {
                reason: HoldReason::ChainLimit,
            });
        }
        if item
            .context
            .as_ref()
            .is_some_and(|context| context.origin == AgentMailOrigin::External)
        {
            if let Some(reason) = &self.external_hold {
                return Ok(MailState::Held {
                    reason: reason.clone(),
                });
            }
            if self.imported {
                return Ok(MailState::Queued);
            }
        }
        let Some((_, _, user)) = self.waking.iter().find(|(id, _, _)| *id == mail.id) else {
            return Ok(MailState::Queued);
        };
        Ok(match self.deferred {
            Some(until) if !user => MailState::Deferred { until },
            _ => MailState::Pending,
        })
    }

    /// The hold on `id`'s unconsumed mail, other than quiet notes to itself,
    /// with what would release it.
    fn hold(&self, c: &Connection, id: SessionId) -> Result<Option<MailHold>> {
        if self.live || self.ended.is_some() {
            return Ok(None);
        }
        let (reason, messages): (HoldReason, u32) = match &self.hold {
            Some(reason) => (
                reason.clone(),
                c.query_row(
                    concat!(
                        "SELECT count(*) FROM mail m LEFT JOIN agent_mail a ON a.id = m.id
                             JOIN mailbox_cursors b ON b.session_id = m.recipient
                         WHERE m.recipient = ?1 AND m.sequence > b.consumed AND ",
                        not_a_quiet_note!()
                    ),
                    [id.to_string()],
                    |row| row.get(0),
                )?,
            ),
            None => (
                HoldReason::ChainLimit,
                c.query_row(
                    "SELECT count(*) FROM mail m JOIN agent_mail a ON a.id = m.id
                         JOIN mailbox_cursors b ON b.session_id = m.recipient
                     WHERE m.recipient = ?1 AND m.sequence > b.consumed
                       AND json_extract(a.delivery, '$.decision.reason.kind') = 'chain_limit'",
                    [id.to_string()],
                    |row| row.get(0),
                )?,
            ),
        };
        if messages == 0 {
            return Ok(None);
        }
        let detail = if reason == HoldReason::UnknownEffect {
            unknown_call(c, id)?
        } else {
            None
        };
        Ok(Some(MailHold {
            reason,
            messages,
            detail,
        }))
    }

    /// The rate limit on `id`'s waking mail from agents and Quip, with who
    /// sent it.
    fn deferral(&self, c: &Connection, id: SessionId) -> Result<Option<MailDeferral>> {
        let Some(until) = self.deferred else {
            return Ok(None);
        };
        let mut senders = Vec::new();
        for (mail, sender) in self.waking_from_agents() {
            // A chat's notes to itself name no sender; external mail names
            // the one outside Quip.
            let name = if sender == id {
                match external_label(c, mail)? {
                    Some(label) => label,
                    None => continue,
                }
            } else {
                session_label(c, sender)?
            };
            if !senders.contains(&name) && senders.len() < MailboxSummary::LINES {
                senders.push(name);
            }
        }
        Ok(Some(MailDeferral { until, senders }))
    }

    /// The waking mail the user did not write, with its senders.
    fn waking_from_agents(&self) -> Vec<(MailId, SessionId)> {
        let mut seen = HashSet::new();
        self.waking
            .iter()
            .filter(|(mail, _, user)| !user && seen.insert(*mail))
            .map(|(mail, sender, _)| (*mail, *sender))
            .collect()
    }
}

/// The label of external mail `mail`'s sender, or `None` for other mail.
fn external_label(c: &Connection, mail: MailId) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT json_extract(record, '$.external.label') FROM agent_mail
         WHERE id = ?1 AND json_extract(record, '$.origin') = 'external'",
        [mail.to_string()],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()?
    .flatten())
}

/// Whether acceptance held `mail` because the chain of answer runs that
/// sent it reached its limit.
fn chain_limited(c: &Connection, mail: MailId) -> Result<bool> {
    Ok(c.query_row(
        "SELECT json_extract(delivery, '$.decision.reason.kind') = 'chain_limit'
             FROM agent_mail WHERE id = ?1",
        [mail.to_string()],
        |row| row.get::<_, Option<bool>>(0),
    )
    .optional()?
    .flatten()
    .unwrap_or(false))
}

/// The oldest tool call of `id` whose outcome is unknown: its tool and the
/// start of its command.
fn unknown_call(c: &Connection, id: SessionId) -> Result<Option<String>> {
    let row: Option<(String, Option<String>)> = c
        .query_row(
            "SELECT json_extract(record, '$.name'),
                    json_extract(record, '$.arguments.command')
             FROM tools WHERE session_id = ?1 AND state = 'outcome_unknown'
             ORDER BY rowid LIMIT 1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(name, command)| match command {
        Some(command) => format!("{name} `{}`", preview(&command, 48)),
        None => name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_summary_seeks_by_mailbox_sequence_and_event_id() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        schema::activate_jobs(&tx, None).unwrap();
        for sql in [PENDING_READINGS, LAST_READING] {
            let mut statement = tx.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let bindings = vec![0; statement.parameter_count()];
            let plan = statement
                .query_map(rusqlite::params_from_iter(bindings), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(
                plan.iter().any(|step| {
                    step.starts_with("SEARCH m ") && step.contains("recipient=? AND sequence>")
                }),
                "{plan:?}"
            );
            assert!(
                plan.iter().any(|step| step.starts_with("SEARCH a ")),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                "{plan:?}"
            );
        }
    }
}
