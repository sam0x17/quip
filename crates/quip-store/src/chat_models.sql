CREATE TABLE chat_model_preferences (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    record TEXT NOT NULL
) WITHOUT ROWID;
