//! Read-only display of live work. A poll starts from the partial indexes
//! on unfinished work, even when there are years of saved chats.

use super::*;

// Same conditions as agents::turns::standalone_timer, without hydrating
// the run or wait. A due timer remains visible until its wake is claimed.
// Keep the indexed predicate identical for a card and a dashboard poll.
macro_rules! standalone_timers {
    () => {
        " FROM agent_waits w INDEXED BY agent_live_timers
          CROSS JOIN sessions owner ON owner.id=w.session_id
          CROSS JOIN runs source ON source.id=w.run_id
          WHERE w.retired=0 AND json_extract(w.wait, '$.kind')='timer'
            AND w.goal_id IS NULL AND owner.parent_id IS NULL AND owner.archived=0
            AND owner.active_branch=source.branch_id
            AND NOT EXISTS (SELECT 1 FROM goal_heads g
                            WHERE g.session_id=w.session_id AND g.slot='active')
            AND NOT EXISTS (SELECT 1 FROM runs live
                            WHERE live.session_id=w.session_id AND live.state NOT IN ('completed','cancelled'))"
    };
}

macro_rules! running_job {
    () => {
        "EXISTS(SELECT 1 FROM tool_jobs WHERE session_id=?1 AND state='running')"
    };
}

macro_rules! waiting_timer {
    () => {
        concat!(
            "EXISTS(SELECT 1",
            standalone_timers!(),
            " AND w.session_id=?1)"
        )
    };
}

/// One cached read of the live indexes within the card's snapshot.
pub(super) fn background(c: &Connection, id: SessionId) -> Result<SessionBackground> {
    let version = schema::version(c)?;
    if version < schema::JOB_SCHEMA_VERSION {
        return Ok(SessionBackground::default());
    }
    let sql = if version >= schema::TIMER_SCHEMA_VERSION {
        concat!("SELECT ", running_job!(), ", ", waiting_timer!())
    } else {
        concat!("SELECT ", running_job!(), ", 0")
    };
    Ok(c.prepare_cached(sql)?.query_row([id.to_string()], |row| {
        Ok(SessionBackground {
            running_job: row.get(0)?,
            standalone_timer: row.get(1)?,
        })
    })?)
}

/// Most picker rows have no agent, goal or mail. Probe the indexes together
/// with the shell and job flags, then load details only where present. Both
/// steps must use the same card transaction, including the schema check.
pub(super) struct PickerPresence {
    pub running_shell: bool,
    pub background: SessionBackground,
    pub agent: bool,
    pub goal: bool,
    pub mail: bool,
}

macro_rules! picker_probes {
    ($timer:expr) => {
        concat!(
            "SELECT EXISTS(SELECT 1 FROM user_shells WHERE session_id=?1 AND state='running'),
                    ", running_job!(), ", ", $timer, ",
                    EXISTS(SELECT 1 FROM agents WHERE id=?1),
                    EXISTS(SELECT 1 FROM goal_heads WHERE session_id=?1),
                    EXISTS(SELECT 1 FROM mail WHERE recipient=?1)
                    OR EXISTS(SELECT 1 FROM agent_turns WHERE session_id=?1 AND mail_started=1)"
        )
    };
}

pub(super) fn picker_presence(
    snapshot: &rusqlite::Transaction<'_>,
    id: SessionId,
) -> Result<Option<PickerPresence>> {
    let version = schema::version(snapshot)?;
    // Before the current agent tables were activated, use the individual
    // readers. Even a read-only query must not reference a missing table.
    if version < schema::AGENT_OWED_TURN_SCHEMA_VERSION {
        return Ok(None);
    }
    let sql = if version >= schema::TIMER_SCHEMA_VERSION {
        picker_probes!(waiting_timer!())
    } else {
        picker_probes!("0")
    };
    let presence = snapshot
        .prepare_cached(sql)?
        .query_row([id.to_string()], |row| {
            Ok(PickerPresence {
                running_shell: row.get(0)?,
                background: SessionBackground {
                    running_job: row.get(1)?,
                    standalone_timer: row.get(2)?,
                },
                agent: row.get(3)?,
                goal: row.get(4)?,
                mail: row.get(5)?,
            })
        })?;
    Ok(Some(presence))
}

impl Store {
    /// One row per working chat, with each family's root first. A closed
    /// assignment stays in history even during a one-off answer run.
    pub fn list_activity(&self) -> Result<Vec<ChatActivity>> {
        let snapshot = self.connection.unchecked_transaction()?;
        let version = schema::version(&snapshot)?;
        let mut rows: Vec<ChatActivity> = page_records(
            &snapshot,
            &activity_sql(version),
            [MAX_ACTIVITY_ROWS as i64],
        )?;
        // The limit can fall between an idle root and its first child.
        if rows.last().is_some_and(|row| row.state == "Idle") {
            rows.pop();
        }
        for row in &mut rows {
            row.name.retain(|c| !c.is_control());
            row.model.retain(|c| !c.is_control());
            if let Some(effort) = &mut row.effort {
                effort.retain(|c| !c.is_control());
            }
            if let Some(name) = row.state.strip_prefix("Running ")
                && !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                row.state = "Running tool".into();
            }
        }
        Ok(rows)
    }
}

// Optional tables appear only when the corresponding feature is first
// used. All fragments are static. Bound each source before grouping so
// even the intermediate sort is independent of the number of saved chats.
fn activity_sql(version: u32) -> String {
    let mut sources = vec![
        "SELECT r.session_id, 1,
            CASE
              WHEN json_extract(r.record, '$.pause_requested') THEN 'Stopping'
              WHEN json_type(r.record, '$.model_retry') = 'object' THEN 'Retrying'
              ELSE coalesce((
                SELECT 'Running ' || substr(json_extract(t.record, '$.name'), 1, 48)
                FROM tools t INDEXED BY tools_run_state
                WHERE t.run_id=r.id AND t.state='started' LIMIT 1
              ), CASE r.state WHEN 'waiting' THEN 'Waiting' ELSE 'Thinking' END)
            END,
            json_extract(r.record, '$.attempt_started_at'), r.id
         FROM runs r INDEXED BY runs_executing_id
         WHERE r.state IN ('running','waiting')",
    ];
    if version >= schema::USER_SHELL_SCHEMA_VERSION {
        sources.push(
            "SELECT session_id, 2, 'Running shell', NULL, NULL
             FROM user_shells INDEXED BY user_shells_running WHERE state='running'",
        );
    }
    if version >= schema::GOAL_SCHEMA_VERSION {
        sources.push(
            "SELECT g.session_id, 3,
                    CASE g.status WHEN 'waiting' THEN 'Waiting' ELSE 'Goal' END,
                    e.recorded_at, NULL
             FROM goal_heads g INDEXED BY goal_one_active_session
             CROSS JOIN goal_revisions v ON v.goal_id=g.id AND v.revision=1
             CROSS JOIN events e ON e.sequence=v.event_sequence
             WHERE g.slot='active' AND g.status IN ('running','waiting')",
        );
    }
    if version >= schema::JOB_SCHEMA_VERSION {
        // A plain command can imitate a monitor label. Check the durable
        // invocation without exposing command text, arguments or job IDs.
        sources.push(concat!(
            "SELECT j.session_id, 4,
                    CASE WHEN count(monitor.id)=0 THEN 'Running bash'
                         WHEN count(monitor.id)=count(*) THEN 'Monitoring'
                         ELSE 'Monitor + bash' END, min(j.started_at), NULL
             FROM tool_jobs j INDEXED BY tool_jobs_running
             LEFT JOIN tools monitor ON monitor.id=j.tool_id AND monitor.run_id=j.run_id
                AND monitor.session_id=j.session_id
                AND ",
            agents::jobs::monitor_invocation!(),
            "
             WHERE j.state='running' GROUP BY j.session_id",
        ));
    }
    if version >= schema::TIMER_SCHEMA_VERSION {
        sources.push(concat!(
            "SELECT w.session_id, 6, 'Waiting on timer', w.registered_at, NULL",
            standalone_timers!()
        ));
    }
    let state = if version >= schema::WAKE_TIMER_SCHEMA_VERSION {
        // Walk each live index until the outer LIMIT has enough distinct
        // roots. Archived chats, held branches and multiple timers in one
        // chat must not use up the available rows.
        sources.push(
            "SELECT DISTINCT w.session_id, 7, NULL, NULL, NULL
             FROM wake_timers w INDEXED BY wake_timers_due
             CROSS JOIN sessions due_owner ON due_owner.id=w.session_id
                  AND due_owner.active_branch=w.branch_id
             WHERE w.due=1 AND due_owner.archived=0 AND due_owner.parent_id IS NULL
             ORDER BY w.session_id",
        );
        sources.push(
            "SELECT DISTINCT w.session_id, 7, NULL, NULL, NULL
             FROM wake_timers w INDEXED BY wake_timers_deadline
             CROSS JOIN sessions scheduled ON scheduled.id=w.session_id
                  AND scheduled.active_branch=w.branch_id
             WHERE w.due=0 AND scheduled.archived=0 AND scheduled.parent_id IS NULL
             ORDER BY w.next_at",
        );
        // A working child can bring a root into view beyond either limit.
        // Resolve each otherwise idle root from its own branch, including
        // due wakes that fell outside the first page of the due index.
        "coalesce(d.state, CASE (SELECT max(wake.due) FROM wake_timers wake
                                  WHERE wake.session_id=s.id AND wake.branch_id=s.active_branch)
                       WHEN 1 THEN 'Wake due' WHEN 0 THEN 'Wake scheduled' ELSE 'Idle' END)"
    } else {
        "coalesce(d.state, 'Idle')"
    };
    let mut excluded = "";
    if version >= schema::AGENT_SCHEMA_VERSION {
        sources.push(
            "SELECT id, 5,
                    CASE state WHEN 'pending' THEN 'Queued' WHEN 'waiting' THEN 'Waiting'
                               ELSE 'Working' END,
                    json_extract(record, '$.updated_at'), NULL
             FROM agents INDEXED BY agents_active_parent
             WHERE state NOT IN ('complete','failed','cancelled') AND state!='paused'",
        );
        excluded = "AND NOT EXISTS (SELECT 1 FROM agents closed WHERE closed.id=w.id
                                      AND closed.state IN ('complete','failed','cancelled'))";
    }
    let (models, joins) = if version >= schema::CHAT_MODELS_SCHEMA_VERSION {
        (
            chat_models::model_fields!(128),
            "LEFT JOIN agents a ON a.id=s.id
             LEFT JOIN chat_model_preferences p ON p.session_id=s.id",
        )
    } else {
        ("'model', '', 'effort', NULL", "")
    };
    let work = sources
        .into_iter()
        .map(|source| format!("SELECT * FROM ({source} LIMIT ?1)"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    // CROSS JOIN keeps the bounded work set on the outside of key lookups.
    // Only visible, genuinely active children contribute an idle root row.
    // Order families with live work before roots that only have schedules.
    format!(
        "WITH work(id, priority, state, started_at, run_id) AS ({work}),
         ranked AS (
           SELECT w.*, row_number() OVER (PARTITION BY id ORDER BY priority) AS position
           FROM work w
         ),
         active AS (
           SELECT w.id, s.root_id, w.state, w.started_at, w.run_id, w.priority
           FROM ranked w
           CROSS JOIN sessions s ON s.id=w.id
           CROSS JOIN sessions root ON root.id=s.root_id
           WHERE w.position=1 AND s.archived=0 AND root.archived=0 {excluded}
         ),
         display AS (
           SELECT id, state, started_at, run_id FROM active
           UNION ALL
           SELECT DISTINCT root_id, NULL, NULL, NULL FROM active
           WHERE id!=root_id AND root_id NOT IN (SELECT id FROM active)
         )
         SELECT json_object('id', s.id, 'root_id', s.root_id, 'parent_id', s.parent_id,
                   'name', substr(json_extract(s.record, '$.name'), 1, 128),
                   'state', {state}, 'started_at', d.started_at, 'run_id', d.run_id,
                   {models})
         FROM display d CROSS JOIN sessions s ON s.id=d.id {joins}
         ORDER BY s.root_id NOT IN (SELECT root_id FROM active WHERE priority<7),
                  s.root_id, s.id!=s.root_id, s.id LIMIT ?1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_probes_seek_by_session_across_lazy_schema_steps() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        let id = SessionId::new();
        assert!(picker_presence(&tx, id).unwrap().is_none());
        schema::activate_agents(&tx, None).unwrap();
        for timers in [false, true] {
            let sql = if timers {
                schema::activate_timers(&tx, None).unwrap();
                picker_probes!(waiting_timer!())
            } else {
                picker_probes!("0")
            };
            let flags = picker_presence(&tx, id).unwrap().unwrap();
            assert!(flags.background.is_empty());
            assert!(!flags.running_shell && !flags.agent && !flags.goal && !flags.mail);
            let plan = tx
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([id.to_string()], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            for table in [
                "user_shells",
                "tool_jobs",
                "agents",
                "goal_heads",
                "mail",
                "agent_turns",
            ] {
                assert!(
                    plan.iter()
                        .any(|step| step.starts_with(&format!("SEARCH {table} "))),
                    "{table}: {plan:?}"
                );
            }
            assert_eq!(plan.iter().any(|step| step.starts_with("SEARCH w ") && step.contains("agent_live_timers")), timers, "{plan:?}");
        }
    }

    fn seed_dashboard_wakes(tx: &rusqlite::Transaction<'_>) {
        schema::activate_wake_timers(tx, None).unwrap();
        // In either index, 32 timers on archived chats and 32 on
        // inactive branches precede three roots with two timers apiece.
        tx.execute_batch(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<35),
                  roots(id,n) AS (SELECT printf('00000000-0000-7000-8000-%012d',n),n FROM seq)
             INSERT INTO sessions(id,root_id,active_branch,metadata_revision,updated_at,archived,record)
             SELECT id,id,CASE WHEN n BETWEEN 17 AND 32 THEN 'other-'||id ELSE id END,
                    0,n,n<=16,json_object('name','chat-'||n) FROM roots;
             INSERT INTO branches(id,session_id,context_revision,record)
             SELECT id,id,0,'{}' FROM sessions
             UNION ALL SELECT active_branch,id,0,'{}' FROM sessions WHERE active_branch!=id;
             INSERT INTO runs(id,session_id,branch_id,epoch,state,record)
             SELECT id,id,id,1,'completed','{}' FROM sessions;
             INSERT INTO tools(id,run_id,session_id,call_id,state,record)
             SELECT id||suffix,id,id,suffix,'settled','{}' FROM sessions
             CROSS JOIN (SELECT 'a' AS suffix UNION ALL SELECT 'b');
             INSERT INTO wake_timers(session_id,branch_id,name,invocation_id,prompt,after_seconds,next_at)
             SELECT t.session_id,t.session_id,t.call_id,t.id,'private',1,s.updated_at
             FROM tools t JOIN sessions s ON t.session_id=s.id;",
        )
        .unwrap();
    }

    #[test]
    fn dashboard_limits_distinct_wake_roots_after_excluding_archived_and_held_timers() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        seed_dashboard_wakes(&tx);
        let sql = activity_sql(schema::version(&tx).unwrap());
        for (due, state) in [(0, "Wake scheduled"), (1, "Wake due")] {
            tx.execute("UPDATE wake_timers SET due=?1", [due]).unwrap();
            let rows: Vec<ChatActivity> = page_records(&tx, &sql, [2]).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].name, "chat-33");
            assert_eq!(rows[1].name, "chat-34");
            assert!(rows.iter().all(|row| row.state == state));
        }
    }

    #[test]
    fn dashboard_checks_parent_wakes_beyond_the_timer_limit_for_active_children() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        seed_dashboard_wakes(&tx);
        // The two earlier roots fill the timer page. Only the running
        // child brings chat-35 back into this two-row dashboard.
        tx.execute_batch(
            "INSERT INTO sessions(id,root_id,parent_id,active_branch,metadata_revision,updated_at,archived,record)
             SELECT '00000000-0000-7000-8000-000000000036',id,id,'child',0,36,0,json_object('name','child')
             FROM sessions WHERE updated_at=35;
             INSERT INTO branches(id,session_id,context_revision,record)
             SELECT active_branch,id,0,'{}' FROM sessions WHERE parent_id IS NOT NULL;
             INSERT INTO agents(id,parent_id,root_id,branch_id,depth,state,revision,record)
             SELECT id,parent_id,root_id,active_branch,1,'running',1,'{}' FROM sessions WHERE parent_id IS NOT NULL;",
        )
        .unwrap();
        let sql = activity_sql(schema::version(&tx).unwrap());
        let check = |state: &str| {
            let rows: Vec<ChatActivity> = page_records(&tx, &sql, [2]).unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].name, "chat-35");
            assert_eq!(rows[0].state, state);
            assert_eq!(rows[1].parent_id, Some(rows[0].id));
            assert_eq!(rows[1].state, "Working");
        };
        check("Wake scheduled");
        tx.execute("UPDATE wake_timers SET due=1", []).unwrap();
        check("Wake due");
        // A future wake on the page must not mask an earlier due wake.
        tx.execute(
            "UPDATE wake_timers SET due=0 WHERE next_at=35 AND name='b'",
            [],
        )
        .unwrap();
        check("Wake due");
        tx.execute_batch(
            "INSERT INTO branches(id,session_id,context_revision,record)
             SELECT 'new',id,0,'{}' FROM sessions WHERE updated_at=35;
             UPDATE sessions SET active_branch='new' WHERE updated_at=35;",
        )
        .unwrap();
        check("Idle");
    }

    #[test]
    fn activity_poll_uses_live_indexes_and_session_key_lookups() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        schema::activate_wake_timers(&tx, None).unwrap();
        let query = activity_sql(schema::version(&tx).unwrap());
        let plan = tx
            .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .unwrap()
            .query_map([MAX_ACTIVITY_ROWS as i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for index in [
            "runs_executing_id",
            "tools_run_state",
            "agents_active_parent",
            "goal_one_active_session",
            "user_shells_running",
            "tool_jobs_running",
            "agent_live_timers",
            "wake_timers_due",
            "wake_timers_deadline",
        ] {
            assert!(
                plan.iter().any(|step| step.contains(index)),
                "{index}: {plan:?}"
            );
        }
        for alias in [
            "s",
            "root",
            "closed",
            "a",
            "p",
            "e",
            "v",
            "owner",
            "source",
            "live",
            "monitor",
            "due_owner",
            "scheduled",
            "wake",
        ] {
            assert!(
                plan.iter()
                    .any(|step| step.starts_with(&format!("SEARCH {alias} "))),
                "{alias}: {plan:?}"
            );
        }
    }
}
