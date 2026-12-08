CREATE TABLE pi_import_sources (
    identity TEXT PRIMARY KEY,
    original_session_id TEXT NOT NULL,
    session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id),
    latest_revision INTEGER NOT NULL CHECK(latest_revision > 0)
) STRICT;

CREATE TABLE pi_import_revisions (
    identity TEXT NOT NULL REFERENCES pi_import_sources(identity),
    revision INTEGER NOT NULL CHECK(revision > 0),
    source_sha256 TEXT NOT NULL,
    format_version INTEGER NOT NULL CHECK(format_version > 0),
    read_only INTEGER NOT NULL CHECK(read_only IN (0,1)),
    record TEXT NOT NULL CHECK(json_valid(record)),
    PRIMARY KEY(identity, revision),
    UNIQUE(identity, source_sha256, format_version)
) STRICT;
CREATE INDEX pi_import_read_only ON pi_import_revisions(identity) WHERE read_only = 1;
CREATE TRIGGER pi_import_revisions_no_update BEFORE UPDATE ON pi_import_revisions
BEGIN SELECT RAISE(ABORT, 'Pi import revisions are immutable'); END;
CREATE TRIGGER pi_import_revisions_no_delete BEFORE DELETE ON pi_import_revisions
BEGIN SELECT RAISE(ABORT, 'Pi import revisions are append-only'); END;

CREATE TABLE pi_import_entries (
    identity TEXT NOT NULL,
    revision INTEGER NOT NULL,
    source_id TEXT NOT NULL,
    source_parent_id TEXT,
    source_line INTEGER NOT NULL CHECK(source_line > 1),
    source_sha256 TEXT NOT NULL,
    node_id TEXT NOT NULL REFERENCES nodes(id),
    PRIMARY KEY(identity, revision, source_id),
    UNIQUE(identity, revision, source_line),
    UNIQUE(identity, revision, node_id),
    FOREIGN KEY(identity, revision) REFERENCES pi_import_revisions(identity, revision),
    FOREIGN KEY(identity, revision, source_parent_id)
        REFERENCES pi_import_entries(identity, revision, source_id)
) STRICT;
CREATE INDEX pi_import_entries_node_id ON pi_import_entries(node_id);
CREATE TRIGGER pi_import_entries_no_update BEFORE UPDATE ON pi_import_entries
BEGIN SELECT RAISE(ABORT, 'Pi import entry provenance is immutable'); END;
CREATE TRIGGER pi_import_entries_no_delete BEFORE DELETE ON pi_import_entries
BEGIN SELECT RAISE(ABORT, 'Pi import entry provenance is append-only'); END;

CREATE TABLE pi_import_branches (
    identity TEXT NOT NULL,
    revision INTEGER NOT NULL,
    branch_id TEXT NOT NULL UNIQUE REFERENCES branches(id),
    imported_head TEXT REFERENCES nodes(id),
    position INTEGER NOT NULL CHECK(position >= 0),
    PRIMARY KEY(identity, revision, position),
    FOREIGN KEY(identity, revision) REFERENCES pi_import_revisions(identity, revision)
) STRICT;
CREATE TRIGGER pi_import_branches_no_update BEFORE UPDATE ON pi_import_branches
BEGIN SELECT RAISE(ABORT, 'Pi import branch provenance is immutable'); END;
CREATE TRIGGER pi_import_branches_no_delete BEFORE DELETE ON pi_import_branches
BEGIN SELECT RAISE(ABORT, 'Pi import branch provenance is append-only'); END;

CREATE TABLE pi_import_receipts (
    id TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    identity TEXT NOT NULL,
    revision INTEGER NOT NULL,
    FOREIGN KEY(identity, revision) REFERENCES pi_import_revisions(identity, revision)
) STRICT;
