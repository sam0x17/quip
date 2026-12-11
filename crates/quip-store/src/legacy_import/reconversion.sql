-- Reprocessing an immutable source with a newer converter publishes another
-- revision. The original branches, node mappings and receipts still reference
-- their original (identity, revision). Defer those references while replacing
-- the old three-column uniqueness constraint in this transaction.
PRAGMA defer_foreign_keys = ON;
CREATE TEMP TABLE quip_saved_import_revisions AS SELECT * FROM pi_import_revisions;
DROP TABLE pi_import_revisions;
CREATE TABLE pi_import_revisions (
    identity TEXT NOT NULL REFERENCES pi_import_sources(identity),
    revision INTEGER NOT NULL CHECK(revision > 0),
    source_sha256 TEXT NOT NULL,
    format_version INTEGER NOT NULL CHECK(format_version > 0),
    read_only INTEGER NOT NULL CHECK(read_only IN (0,1)),
    record TEXT NOT NULL CHECK(json_valid(record)),
    PRIMARY KEY(identity, revision)
) STRICT;
CREATE UNIQUE INDEX pi_import_converter_revision ON pi_import_revisions(
    identity, source_sha256, format_version, json_extract(record, '$.converter_version')
);
INSERT INTO pi_import_revisions SELECT * FROM temp.quip_saved_import_revisions;
DROP TABLE temp.quip_saved_import_revisions;
CREATE INDEX pi_import_read_only ON pi_import_revisions(identity) WHERE read_only = 1;
CREATE TRIGGER pi_import_revisions_no_update BEFORE UPDATE ON pi_import_revisions
BEGIN SELECT RAISE(ABORT, 'Pi import revisions are immutable'); END;
CREATE TRIGGER pi_import_revisions_no_delete BEFORE DELETE ON pi_import_revisions
BEGIN SELECT RAISE(ABORT, 'Pi import revisions are append-only'); END;
