-- One row per imported native export, keyed by the SHA-256 of the whole file.
-- Repeating an import returns the recorded chat instead of creating another.
CREATE TABLE session_imports (
    sha256 TEXT PRIMARY KEY CHECK(length(sha256) = 64),
    session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id),
    format_version INTEGER NOT NULL CHECK(format_version > 0),
    record TEXT NOT NULL CHECK(json_valid(record))
) STRICT;
CREATE TRIGGER session_imports_no_update BEFORE UPDATE ON session_imports
BEGIN SELECT RAISE(ABORT, 'session imports are immutable'); END;
CREATE TRIGGER session_imports_no_delete BEFORE DELETE ON session_imports
BEGIN SELECT RAISE(ABORT, 'session imports are append-only'); END;
