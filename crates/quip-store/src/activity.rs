//! Read-only display of live work. A poll starts from the partial indexes
//! on unfinished work, even when there are years of saved chats.

use super::*;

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
        sources.push(
            "SELECT session_id, 4, 'Running bash', min(started_at), NULL
             FROM tool_jobs INDEXED BY tool_jobs_running
             WHERE state='running' GROUP BY session_id",
        );
    }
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
    format!(
        "WITH work(id, priority, state, started_at, run_id) AS ({work}),
         ranked AS (
           SELECT w.*, row_number() OVER (PARTITION BY id ORDER BY priority) AS position
           FROM work w
         ),
         active AS (
           SELECT w.id, s.root_id, w.state, w.started_at, w.run_id
           FROM ranked w
           CROSS JOIN sessions s ON s.id=w.id
           CROSS JOIN sessions root ON root.id=s.root_id
           WHERE w.position=1 AND s.archived=0 AND root.archived=0 {excluded}
         ),
         display AS (
           SELECT id, state, started_at, run_id FROM active
           UNION ALL
           SELECT DISTINCT root_id, 'Idle', NULL, NULL FROM active
           WHERE id!=root_id AND root_id NOT IN (SELECT id FROM active)
         )
         SELECT json_object('id', s.id, 'root_id', s.root_id, 'parent_id', s.parent_id,
                   'name', substr(json_extract(s.record, '$.name'), 1, 128),
                   'state', d.state, 'started_at', d.started_at, 'run_id', d.run_id,
                   {models})
         FROM display d CROSS JOIN sessions s ON s.id=d.id {joins}
         ORDER BY s.root_id, s.id!=s.root_id, s.id LIMIT ?1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_poll_uses_live_indexes_and_session_key_lookups() {
        let store = Store::in_memory().unwrap();
        let tx = store.connection.unchecked_transaction().unwrap();
        schema::activate_agents(&tx, None).unwrap();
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
        ] {
            assert!(
                plan.iter().any(|step| step.contains(index)),
                "{index}: {plan:?}"
            );
        }
        for alias in ["s", "root", "closed", "a", "p", "e", "v"] {
            assert!(
                plan.iter()
                    .any(|step| step.starts_with(&format!("SEARCH {alias} "))),
                "{alias}: {plan:?}"
            );
        }
    }
}
