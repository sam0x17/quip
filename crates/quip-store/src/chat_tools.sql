-- Each chat's tool flags (the reference CLI's --tools, --exclude-tools, --no-tools,
-- --no-builtin-tools and --no-mcp) with their revision. They cap the tools the
-- chat and its descendants may use, so a build before this step, which would
-- ignore them, must refuse the journal by its version. The first non-default
-- tool flags take this step, after the usual pre-migration backup.
CREATE TABLE chat_tool_flags (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    record TEXT NOT NULL CHECK(json_valid(record))
) WITHOUT ROWID;
