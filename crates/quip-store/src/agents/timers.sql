-- A timer has a deadline until the scheduler marks it due. Old readers
-- cannot decode its wait, turn trigger or timeout notice.
CREATE INDEX agent_live_timers ON agent_waits(session_id)
    WHERE retired = 0 AND json_extract(wait, '$.kind') = 'timer';
