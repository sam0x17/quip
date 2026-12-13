//! The chat `quip continue` opens: the newest root chat stored in a
//! directory, in one read of the session list (performance design R-P14).

use crate::*;

impl Store {
    /// The most recently updated chat stored in `cwd` that is neither
    /// archived nor a sub-agent's, in the session list's order of descending
    /// `(updated_at, id)`. Directories are compared by their components, as
    /// [`Path`] equality compares them, so `/a/b/` and `/a/./b` match `/a/b`;
    /// symbolic links are not resolved, so callers pass a canonical path, as
    /// chats store one. Only the matching chat's record is decoded; each
    /// newer chat costs a read of its stored directory.
    pub fn latest_session_at(&self, cwd: &str) -> Result<Option<Session>> {
        let wanted = Path::new(cwd);
        let mut statement = self.connection.prepare(
            "SELECT rowid, json_extract(record, '$.cwd') FROM sessions INDEXED BY sessions_recent
             WHERE archived = 0 AND parent_id IS NULL
             ORDER BY updated_at DESC, id DESC",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let stored: Option<String> = row.get(1)?;
            if stored.is_none_or(|stored| Path::new(&stored) != wanted) {
                continue;
            }
            let record: String = self.connection.query_row(
                "SELECT record FROM sessions WHERE rowid = ?1",
                [row.get::<_, i64>(0)?],
                |row| row.get(0),
            )?;
            check_record(&record)?;
            return Ok(Some(serde_json::from_str(&record)?));
        }
        Ok(None)
    }
}
