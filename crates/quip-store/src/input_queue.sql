CREATE TABLE queued_inputs (
    ordinal INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    branch_id TEXT NOT NULL REFERENCES branches(id),
    priority INTEGER NOT NULL CHECK (priority BETWEEN 0 AND 1),
    record TEXT NOT NULL
);
CREATE INDEX queued_inputs_branch_order ON queued_inputs (branch_id, priority, ordinal);
