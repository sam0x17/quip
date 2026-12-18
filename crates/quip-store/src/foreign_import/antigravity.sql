-- SQLite cannot widen the format check in place. Rename the four
-- linked tables together, keeping foreign keys enabled throughout.
-- Copy parents first and drop the old tables in reverse order.
DROP INDEX foreign_import_sources_identity;
DROP INDEX foreign_import_sources_session;
DROP TRIGGER foreign_import_sources_fixed;
DROP TRIGGER foreign_import_sources_forward;
DROP TRIGGER foreign_import_sources_no_delete;
DROP INDEX foreign_import_revisions_digest;
DROP TRIGGER foreign_import_revisions_no_update;
DROP TRIGGER foreign_import_revisions_no_delete;
DROP INDEX foreign_import_entries_node;
DROP TRIGGER foreign_import_entries_no_update;
DROP TRIGGER foreign_import_entries_no_delete;
DROP TRIGGER foreign_import_receipts_no_update;
DROP TRIGGER foreign_import_receipts_no_delete;
ALTER TABLE foreign_import_sources RENAME TO foreign_import_sources_v22;
ALTER TABLE foreign_import_revisions RENAME TO foreign_import_revisions_v22;
ALTER TABLE foreign_import_entries RENAME TO foreign_import_entries_v22;
ALTER TABLE foreign_import_receipts RENAME TO foreign_import_receipts_v22;

CREATE TABLE foreign_import_sources (
    id TEXT PRIMARY KEY,
    format TEXT NOT NULL CHECK(format IN ('claude_code','codex','antigravity')),
    external_session_id TEXT NOT NULL,
    source_path_sha256 TEXT NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    created_at INTEGER NOT NULL CHECK(created_at >= 0),
    latest_revision INTEGER NOT NULL CHECK(latest_revision > 0)
) STRICT;
CREATE INDEX foreign_import_sources_identity
    ON foreign_import_sources(format, external_session_id, source_path_sha256);
CREATE INDEX foreign_import_sources_session ON foreign_import_sources(session_id);
CREATE TRIGGER foreign_import_sources_fixed
BEFORE UPDATE OF id, format, external_session_id, source_path_sha256, session_id, created_at
ON foreign_import_sources
BEGIN SELECT RAISE(ABORT, 'foreign import source identity is immutable'); END;
CREATE TRIGGER foreign_import_sources_forward BEFORE UPDATE OF latest_revision ON foreign_import_sources
WHEN NEW.latest_revision <= OLD.latest_revision
BEGIN SELECT RAISE(ABORT, 'foreign import revisions only advance'); END;
CREATE TRIGGER foreign_import_sources_no_delete BEFORE DELETE ON foreign_import_sources
BEGIN SELECT RAISE(ABORT, 'foreign import sources are append-only'); END;

CREATE TABLE foreign_import_revisions (
    source_id TEXT NOT NULL REFERENCES foreign_import_sources(id),
    revision INTEGER NOT NULL CHECK(revision > 0),
    consumed_sha256 TEXT NOT NULL,
    consumed_bytes INTEGER NOT NULL CHECK(consumed_bytes >= 0),
    stored_blob TEXT NOT NULL CHECK(json_valid(stored_blob)),
    stored_sha256 TEXT NOT NULL,
    converter_version INTEGER NOT NULL CHECK(converter_version > 0),
    materialized_from_turn INTEGER NOT NULL CHECK(materialized_from_turn >= 1),
    read_only INTEGER NOT NULL CHECK(read_only IN (0,1)),
    record TEXT NOT NULL CHECK(json_valid(record)),
    created_at INTEGER NOT NULL CHECK(created_at >= 0),
    PRIMARY KEY(source_id, revision),
    UNIQUE(source_id, consumed_sha256, converter_version)
) STRICT;
CREATE INDEX foreign_import_revisions_digest
    ON foreign_import_revisions(consumed_sha256, converter_version);
CREATE TRIGGER foreign_import_revisions_no_update BEFORE UPDATE ON foreign_import_revisions
BEGIN SELECT RAISE(ABORT, 'foreign import revisions are immutable'); END;
CREATE TRIGGER foreign_import_revisions_no_delete BEFORE DELETE ON foreign_import_revisions
BEGIN SELECT RAISE(ABORT, 'foreign import revisions are append-only'); END;

CREATE TABLE foreign_import_entries (
    source_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    source_key TEXT NOT NULL,
    source_parent_key TEXT,
    source_ordinal INTEGER NOT NULL CHECK(source_ordinal >= 0),
    source_sha256 TEXT NOT NULL,
    node_id TEXT NOT NULL REFERENCES nodes(id),
    role TEXT NOT NULL CHECK(role IN
        ('message','merged','tool_result','checkpoint','metadata','synthetic','notice')),
    provenance TEXT CHECK(provenance IS NULL OR json_valid(provenance)),
    PRIMARY KEY(source_id, revision, source_key),
    FOREIGN KEY(source_id, revision) REFERENCES foreign_import_revisions(source_id, revision)
) STRICT;
CREATE INDEX foreign_import_entries_node ON foreign_import_entries(node_id);
CREATE TRIGGER foreign_import_entries_no_update BEFORE UPDATE ON foreign_import_entries
BEGIN SELECT RAISE(ABORT, 'foreign import entry provenance is immutable'); END;
CREATE TRIGGER foreign_import_entries_no_delete BEFORE DELETE ON foreign_import_entries
BEGIN SELECT RAISE(ABORT, 'foreign import entry provenance is append-only'); END;

CREATE TABLE foreign_import_receipts (
    id TEXT PRIMARY KEY,
    request_hash TEXT NOT NULL,
    source_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    result TEXT NOT NULL CHECK(json_valid(result)),
    FOREIGN KEY(source_id, revision) REFERENCES foreign_import_revisions(source_id, revision)
) STRICT;
CREATE TRIGGER foreign_import_receipts_no_update BEFORE UPDATE ON foreign_import_receipts
BEGIN SELECT RAISE(ABORT, 'foreign import receipts are immutable'); END;
CREATE TRIGGER foreign_import_receipts_no_delete BEFORE DELETE ON foreign_import_receipts
BEGIN SELECT RAISE(ABORT, 'foreign import receipts are append-only'); END;

-- Preserve the ledger's tie breaker for imports with the same timestamp.
INSERT INTO foreign_import_sources (
    rowid, id, format, external_session_id, source_path_sha256,
    session_id, created_at, latest_revision
) SELECT rowid, * FROM foreign_import_sources_v22;
INSERT INTO foreign_import_revisions SELECT * FROM foreign_import_revisions_v22;
INSERT INTO foreign_import_entries SELECT * FROM foreign_import_entries_v22;
INSERT INTO foreign_import_receipts SELECT * FROM foreign_import_receipts_v22;
DROP TABLE foreign_import_receipts_v22;
DROP TABLE foreign_import_entries_v22;
DROP TABLE foreign_import_revisions_v22;
DROP TABLE foreign_import_sources_v22;
