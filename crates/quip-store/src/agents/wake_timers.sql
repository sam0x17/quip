-- Independent of agent_wait. A scheduled prompt can outlive any number
-- of turns and is eligible only on the branch where it was requested.
CREATE TABLE wake_timers (
    session_id TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    name TEXT NOT NULL,
    invocation_id TEXT NOT NULL UNIQUE REFERENCES tools(id),
    prompt TEXT NOT NULL,
    after_seconds INTEGER CHECK(after_seconds BETWEEN 1 AND 4294967295),
    every_seconds INTEGER CHECK(every_seconds BETWEEN 1 AND 4294967295),
    next_at INTEGER NOT NULL CHECK(next_at >= 0),
    due INTEGER NOT NULL DEFAULT 0 CHECK(due IN (0,1)),
    PRIMARY KEY(session_id, branch_id, name),
    FOREIGN KEY(branch_id, session_id) REFERENCES branches(id, session_id),
    CHECK((after_seconds IS NULL) <> (every_seconds IS NULL))
) STRICT;
CREATE INDEX wake_timers_deadline ON wake_timers(next_at) WHERE due = 0;
CREATE INDEX wake_timers_due ON wake_timers(session_id, branch_id) WHERE due = 1;

-- A timer can be replaced, cancelled or consumed before the result of
-- its tool call is journaled. Keep the committed reply independently.
CREATE TABLE wake_timer_receipts (
    invocation_id TEXT PRIMARY KEY REFERENCES tools(id),
    request_hash TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(json_valid(outcome))
) STRICT;
