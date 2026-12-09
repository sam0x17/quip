CREATE TABLE user_shells (
    ordinal INTEGER PRIMARY KEY,
    id TEXT UNIQUE NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    branch_id TEXT NOT NULL REFERENCES branches(id),
    state TEXT NOT NULL CHECK (state IN ('running', 'pending', 'published')),
    record TEXT NOT NULL,
    process TEXT
) STRICT;
CREATE UNIQUE INDEX user_shells_running ON user_shells(session_id) WHERE state = 'running';
CREATE INDEX user_shells_pending ON user_shells(branch_id, ordinal) WHERE state = 'pending';
