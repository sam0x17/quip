CREATE TABLE agents (
    id TEXT PRIMARY KEY REFERENCES sessions(id),
    parent_id TEXT NOT NULL REFERENCES sessions(id),
    root_id TEXT NOT NULL REFERENCES sessions(id),
    branch_id TEXT NOT NULL,
    parent_goal TEXT REFERENCES goal_heads(id),
    depth INTEGER NOT NULL CHECK(depth > 0),
    state TEXT NOT NULL CHECK(state IN ('pending','running','waiting','paused','complete','failed','cancelled')),
    revision INTEGER NOT NULL CHECK(revision > 0),
    record TEXT NOT NULL CHECK(json_valid(record)),
    FOREIGN KEY(branch_id, id) REFERENCES branches(id, session_id)
) STRICT;
CREATE INDEX agents_parent ON agents(parent_id, id);
CREATE INDEX agents_family ON agents(root_id, id);
CREATE INDEX agents_active_parent ON agents(parent_id)
    WHERE state NOT IN ('complete','failed','cancelled');

CREATE TABLE agent_mail (
    id TEXT PRIMARY KEY REFERENCES mail(id),
    correlation_id TEXT NOT NULL REFERENCES mail(id),
    first_event INTEGER NOT NULL REFERENCES events(sequence),
    last_event INTEGER NOT NULL REFERENCES events(sequence),
    record TEXT NOT NULL CHECK(json_valid(record)),
    CHECK(last_event >= first_event)
) STRICT;
CREATE TRIGGER agent_mail_no_update BEFORE UPDATE ON agent_mail
BEGIN SELECT RAISE(ABORT, 'agent mail context is immutable'); END;
CREATE TRIGGER agent_mail_no_delete BEFORE DELETE ON agent_mail
BEGIN SELECT RAISE(ABORT, 'agent mail context is append-only'); END;

CREATE TABLE agent_commands (
    id TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(json_valid(outcome))
) STRICT;
