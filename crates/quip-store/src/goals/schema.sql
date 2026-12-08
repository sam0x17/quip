CREATE TABLE goal_heads (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    revision INTEGER NOT NULL CHECK(revision > 0),
    slot TEXT NOT NULL CHECK(slot IN ('active', 'queued', 'history')),
    status TEXT NOT NULL CHECK(status IN ('running', 'waiting', 'paused', 'blocked', 'complete', 'cancelled')),
    queue_order INTEGER REFERENCES events(sequence),
    wake_at INTEGER CHECK(wake_at >= 0),
    attempt_run_id TEXT,
    attempt_epoch INTEGER CHECK(attempt_epoch > 0),
    UNIQUE(id, session_id),
    CHECK((slot = 'queued') = (queue_order IS NOT NULL)),
    CHECK((attempt_run_id IS NULL) = (attempt_epoch IS NULL)),
    CHECK(attempt_run_id IS NULL OR slot = 'active'),
    CHECK((slot = 'history') = (status IN ('complete', 'cancelled') AND attempt_run_id IS NULL)),
    CHECK(wake_at IS NULL OR (slot = 'active' AND status IN ('running', 'waiting') AND attempt_run_id IS NULL)),
    FOREIGN KEY(id, revision) REFERENCES goal_revisions(goal_id, revision) DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY(id, attempt_run_id, attempt_epoch)
        REFERENCES goal_attempts(goal_id, run_id, epoch) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE UNIQUE INDEX goal_one_active_session ON goal_heads(session_id) WHERE slot = 'active';
CREATE UNIQUE INDEX goal_queue ON goal_heads(session_id, queue_order) WHERE slot = 'queued';
CREATE INDEX goal_session ON goal_heads(session_id, id);
CREATE INDEX goal_ready ON goal_heads(wake_at, id) WHERE wake_at IS NOT NULL;
CREATE INDEX goal_recovery ON goal_heads(id) WHERE attempt_run_id IS NOT NULL;

CREATE TABLE goal_revisions (
    goal_id TEXT NOT NULL REFERENCES goal_heads(id),
    revision INTEGER NOT NULL CHECK(revision > 0),
    event_sequence INTEGER NOT NULL UNIQUE REFERENCES events(sequence),
    record TEXT NOT NULL CHECK(json_valid(record)),
    PRIMARY KEY(goal_id, revision)
) STRICT;
CREATE TRIGGER goal_revisions_no_update BEFORE UPDATE ON goal_revisions
BEGIN SELECT RAISE(ABORT, 'goal revisions are immutable'); END;
CREATE TRIGGER goal_revisions_no_delete BEFORE DELETE ON goal_revisions
BEGIN SELECT RAISE(ABORT, 'goal revisions are append-only'); END;

CREATE TABLE goal_attempts (
    goal_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK(epoch > 0),
    item INTEGER NOT NULL CHECK(item > 0),
    started_revision INTEGER NOT NULL,
    settled_revision INTEGER CHECK(settled_revision > started_revision),
    PRIMARY KEY(run_id, epoch),
    UNIQUE(goal_id, run_id, epoch),
    FOREIGN KEY(goal_id, session_id) REFERENCES goal_heads(id, session_id),
    FOREIGN KEY(run_id, session_id) REFERENCES runs(id, session_id),
    FOREIGN KEY(goal_id, started_revision) REFERENCES goal_revisions(goal_id, revision) DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY(goal_id, settled_revision) REFERENCES goal_revisions(goal_id, revision) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE UNIQUE INDEX goal_one_unsettled_attempt ON goal_attempts(goal_id) WHERE settled_revision IS NULL;

CREATE TABLE goal_operation_receipts (
    id TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    first_event INTEGER NOT NULL REFERENCES events(sequence),
    last_event INTEGER NOT NULL REFERENCES events(sequence),
    CHECK(last_event >= first_event)
) STRICT;
