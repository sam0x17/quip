//! Each chat's saved tool flags: the reference CLI's `--tools`, `--exclude-tools`,
//! `--no-tools`, `--no-builtin-tools` and `--no-mcp` intent, which caps the
//! tools the chat and its descendants may use.
//!
//! The table comes with a schema step that the first non-default flags take,
//! so a journal whose chats never saved any stays readable by older builds.
//! Below that step every chat reads default flags at revision 0.

use super::*;

/// The deepest chat ancestry, root included: an agent tree's 16 levels
/// below its root. Creating a chat deeper than this is refused, so a chain
/// read stays one bounded query and an ancestry past it is corrupt.
pub(super) const MAX_CHAT_LEVELS: usize = AgentSettings::MAX_DEPTH as usize + 1;

impl Store {
    /// A chat's saved tool flags and their revision. A chat that never saved
    /// any reads default flags at revision 0.
    pub fn chat_tool_flags(&self, id: SessionId) -> Result<ToolFlagRecord> {
        session(&self.connection, id)?;
        load(&self.connection, id)
    }

    /// The saved tool flags of a chat and of each of its ancestors, the chat
    /// first and its root last, as [`ToolFilter::resolve`] takes them. A
    /// level whose flags are default is `None`. Every level is listed, also
    /// on a journal below the tool flag step, because whether a chat is a
    /// child and which level is its root depend on its ancestry.
    pub fn tool_flag_chain(&self, id: SessionId) -> Result<Vec<Option<ToolFlags>>> {
        ancestry(&self.connection, id)?
            .iter()
            .map(Level::flags)
            .collect()
    }

    /// A chat's own tool flag record and its ancestors' flags, the parent
    /// first and the root last, read in one query. An archived chat is read
    /// too; only a change refuses it.
    pub fn chat_tools(&self, id: SessionId) -> Result<ChatToolsState> {
        let levels = ancestry(&self.connection, id)?;
        let (own, ancestors) = levels
            .split_first()
            .expect("an ancestry lists the chat itself");
        Ok(ChatToolsState {
            session_id: id,
            record: own
                .record
                .as_deref()
                .map(decode)
                .transpose()?
                .unwrap_or_default(),
            ancestors: ancestors.iter().map(Level::flags).collect::<Result<_>>()?,
        })
    }
}

/// Replace a chat's flags under its record's revision. An unchanged record
/// is returned without a write or an event. The first non-default flags take
/// the schema step, after every check has passed.
///
/// Default flags also replace a record this build cannot decode, whatever
/// revision is expected: such a record blocks every turn of the chat and of
/// each chat below it, and a client of this build cannot read its revision,
/// so clearing it is the way to recover.
pub(super) fn set(
    c: &Connection,
    steps: Option<schema::Steps<'_>>,
    id: SessionId,
    expected: Revision,
    flags: &ToolFlags,
    now: TimestampMs,
) -> Result<CommandResult> {
    if session(c, id)?.archived {
        return Err(StoreError::Invalid("chat is archived".into()));
    }
    flags.validate().map_err(StoreError::Invalid)?;
    let stored = stored(c, id)?;
    let revision = match stored.as_deref().map(decode).transpose() {
        Ok(current) => {
            let current = current.unwrap_or_default();
            if current.revision != expected {
                return Err(StoreError::Conflict("chat tool settings changed".into()));
            }
            if current.flags == *flags {
                return Ok(CommandResult::ChatTools(current));
            }
            current.revision
        }
        Err(_) if flags.is_default() => undecoded_revision(stored.as_deref().unwrap_or_default()),
        Err(error) => return Err(error),
    };
    // Clearing saved flags needs no step: saving them took it.
    if !flags.is_default() {
        commands::request_steps(steps)?.chat_tools()?;
    }
    // Default flags keep the row, so the revision never goes back and a
    // writer holding an older revision cannot succeed by coincidence.
    let record = ToolFlagRecord {
        revision: increment(revision)?,
        flags: flags.clone(),
    };
    write(c, id, &record)?;
    emit(
        c,
        id,
        Event::ChatToolsChanged {
            record: record.clone(),
        },
        now,
    )?;
    Ok(CommandResult::ChatTools(record))
}

/// Save a new chat's flags at revision 0 in the command that creates it.
/// Default flags save nothing and take no step.
pub(super) fn write_initial(
    c: &Connection,
    steps: Option<schema::Steps<'_>>,
    id: SessionId,
    flags: &ToolFlags,
) -> Result<()> {
    if flags.is_default() {
        return Ok(());
    }
    commands::request_steps(steps)?.chat_tools()?;
    write(
        c,
        id,
        &ToolFlagRecord {
            revision: 0,
            flags: flags.clone(),
        },
    )
}

/// Give a fork or clone the source chat's own flags at revision 0. An
/// ancestor's flags are not copied: the copy is a root chat.
pub(super) fn copy(c: &Connection, source: SessionId, target: SessionId) -> Result<()> {
    let record = load(c, source)?;
    if record.flags.is_default() {
        return Ok(());
    }
    // Non-default flags were saved after the step, so the table exists.
    write(
        c,
        target,
        &ToolFlagRecord {
            revision: 0,
            flags: record.flags,
        },
    )
}

/// Refuse a new child of `parent` whose ancestry would be deeper than
/// [`MAX_CHAT_LEVELS`].
pub(super) fn check_nesting(c: &Connection, parent: SessionId) -> Result<()> {
    if ancestry(c, parent)?.len() >= MAX_CHAT_LEVELS {
        return Err(StoreError::Invalid(format!(
            "chats nest at most {MAX_CHAT_LEVELS} levels deep, counting the root chat"
        )));
    }
    Ok(())
}

struct Level {
    parent: Option<String>,
    record: Option<String>,
}

impl Level {
    /// The level's saved flags, or `None` when they are default.
    fn flags(&self) -> Result<Option<ToolFlags>> {
        let flags = match &self.record {
            Some(record) => Some(decode(record)?.flags),
            None => None,
        };
        Ok(flags.filter(|flags| !flags.is_default()))
    }
}

/// The chat and its ancestors, the chat first, each with its saved record.
/// One recursive query reads at most one level beyond the limit, which is
/// then refused as a corrupt ancestry.
fn ancestry(c: &Connection, id: SessionId) -> Result<Vec<Level>> {
    let records = if schema::version(c)? >= schema::CHAT_TOOLS_SCHEMA_VERSION {
        "SELECT chain.parent_id, flags.record FROM chain
         LEFT JOIN chat_tool_flags flags ON flags.session_id = chain.id
         ORDER BY chain.depth"
    } else {
        "SELECT chain.parent_id, NULL FROM chain ORDER BY chain.depth"
    };
    let sql = format!(
        "WITH RECURSIVE chain(id, parent_id, depth) AS (
             SELECT id, parent_id, 0 FROM sessions WHERE id = ?1
             UNION ALL
             SELECT sessions.id, sessions.parent_id, chain.depth + 1
             FROM chain JOIN sessions ON sessions.id = chain.parent_id
             WHERE chain.depth < ?2
         )
         {records}"
    );
    let levels = c
        .prepare(&sql)?
        .query_map(params![id.to_string(), MAX_CHAT_LEVELS as i64], |row| {
            Ok(Level {
                parent: row.get(0)?,
                record: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let Some(last) = levels.last() else {
        return Err(StoreError::NotFound {
            kind: "session",
            id: id.to_string(),
        });
    };
    if levels.len() > MAX_CHAT_LEVELS {
        return Err(StoreError::Corrupt(format!(
            "chat {id} has more than {MAX_CHAT_LEVELS} levels of ancestry"
        )));
    }
    if let Some(parent) = &last.parent {
        return Err(StoreError::NotFound {
            kind: "session",
            id: parent.clone(),
        });
    }
    Ok(levels)
}

fn load(c: &Connection, id: SessionId) -> Result<ToolFlagRecord> {
    Ok(stored(c, id)?
        .as_deref()
        .map(decode)
        .transpose()?
        .unwrap_or_default())
}

/// The chat's saved record as stored, or `None` below the tool flag step or
/// without a row.
fn stored(c: &Connection, id: SessionId) -> Result<Option<String>> {
    if schema::version(c)? < schema::CHAT_TOOLS_SCHEMA_VERSION {
        return Ok(None);
    }
    Ok(c.query_row(
        "SELECT record FROM chat_tool_flags WHERE session_id = ?1",
        [id.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()?)
}

/// The revision a record that does not decode as a [`ToolFlagRecord`]
/// still names, as one written by a later build with a field this one does
/// not know would, so that clearing it moves the revision past it. A record
/// that names none, or one too large to read or to count on from, counts
/// from 0.
fn undecoded_revision(record: &str) -> Revision {
    #[derive(serde::Deserialize)]
    struct Revisioned {
        revision: Revision,
    }
    if record.len() > MAX_RECORD_BYTES {
        return 0;
    }
    serde_json::from_str::<Revisioned>(record)
        .map(|record| record.revision)
        .ok()
        .filter(|revision| *revision < i64::MAX as Revision)
        .unwrap_or(0)
}

fn decode(record: &str) -> Result<ToolFlagRecord> {
    check_record(record)?;
    Ok(serde_json::from_str(record)?)
}

fn write(c: &Connection, id: SessionId, record: &ToolFlagRecord) -> Result<()> {
    c.execute(
        "INSERT INTO chat_tool_flags(session_id, record) VALUES (?1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET record = excluded.record",
        params![id.to_string(), json(record)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(store: &mut Store, parent_id: Option<SessionId>) -> SessionId {
        let id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id,
                    cwd: "/project".into(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        id
    }

    fn set(
        store: &mut Store,
        id: SessionId,
        expected: Revision,
        flags: ToolFlags,
    ) -> Result<ToolFlagRecord> {
        let receipt = store.execute(
            &CommandRequest::new(Command::SetChatTools {
                session_id: id,
                expected_revision: expected,
                flags,
            }),
            2,
        )?;
        match receipt.result {
            CommandResult::ChatTools(record) => Ok(record),
            other => panic!("expected a tool flag record, got {other:?}"),
        }
    }

    fn overwrite(store: &Store, id: SessionId, record: &str) {
        store
            .connection
            .execute(
                "UPDATE chat_tool_flags SET record = ?2 WHERE session_id = ?1",
                params![id.to_string(), record],
            )
            .unwrap();
    }

    fn reparent(store: &Store, id: SessionId, parent: &str) {
        store
            .connection
            .execute(
                "UPDATE sessions SET parent_id = ?2 WHERE id = ?1",
                params![id.to_string(), parent],
            )
            .unwrap();
    }

    /// One query reads at most one level past the limit, and an ancestry
    /// past it or with a missing parent is refused rather than cut short.
    #[test]
    fn an_ancestry_past_the_limit_or_with_a_missing_parent_is_refused() {
        let mut store = Store::in_memory().unwrap();
        let mut leaf = create(&mut store, None);
        for _ in 1..MAX_CHAT_LEVELS {
            leaf = create(&mut store, Some(leaf));
        }
        assert_eq!(MAX_CHAT_LEVELS, 17);
        assert_eq!(
            store.tool_flag_chain(leaf).unwrap(),
            vec![None; MAX_CHAT_LEVELS]
        );

        let deeper = create(&mut store, None);
        reparent(&store, deeper, &leaf.to_string());
        assert!(matches!(
            store.tool_flag_chain(deeper),
            Err(StoreError::Corrupt(message)) if message.contains("more than 17 levels")
        ));

        let orphan = create(&mut store, None);
        let missing = SessionId::new();
        store
            .connection
            .pragma_update(None, "foreign_keys", false)
            .unwrap();
        reparent(&store, orphan, &missing.to_string());
        store
            .connection
            .pragma_update(None, "foreign_keys", true)
            .unwrap();
        assert!(matches!(
            store.tool_flag_chain(orphan),
            Err(StoreError::NotFound { kind: "session", id }) if id == missing.to_string()
        ));
    }

    /// A record this build cannot decode, as a later build or a hand edit
    /// can leave, blocks reading the chat and each chat below it. Default
    /// flags clear it whatever revision is expected, moving the revision
    /// past the one it names; other flags, and a chat whose own record
    /// decodes, still go through the revision check.
    #[test]
    fn default_flags_clear_a_record_this_build_cannot_decode() {
        let mut store = Store::in_memory().unwrap();
        let root = create(&mut store, None);
        let child = create(&mut store, Some(root));
        let read = ToolFlags {
            tools: Some(vec!["read".into()]),
            ..ToolFlags::default()
        };
        assert_eq!(set(&mut store, root, 0, read.clone()).unwrap().revision, 1);
        overwrite(
            &store,
            root,
            r#"{"revision":7,"flags":{"tools":["read"],"allow_net":true}}"#,
        );
        for chat in [root, child] {
            assert!(matches!(
                store.chat_tools(chat),
                Err(StoreError::Serialization(_))
            ));
            assert!(matches!(
                store.tool_flag_chain(chat),
                Err(StoreError::Serialization(_))
            ));
        }
        assert!(matches!(
            set(&mut store, root, 7, read.clone()),
            Err(StoreError::Serialization(_))
        ));
        // The child's own record decodes, so its revision is checked.
        assert!(matches!(
            set(&mut store, child, Revision::MAX, ToolFlags::default()),
            Err(StoreError::Conflict(_))
        ));

        let cleared = ToolFlagRecord {
            revision: 8,
            flags: ToolFlags::default(),
        };
        assert_eq!(
            set(&mut store, root, Revision::MAX, ToolFlags::default()).unwrap(),
            cleared
        );
        assert_eq!(store.chat_tool_flags(root).unwrap(), cleared);
        assert_eq!(store.tool_flag_chain(child).unwrap(), vec![None, None]);
        assert_eq!(
            store
                .read_session_events(root, 0, 100)
                .unwrap()
                .last()
                .map(|event| &event.event),
            Some(&Event::ChatToolsChanged { record: cleared })
        );
        // Cleared, the record decodes, so its revision is checked again.
        assert!(matches!(
            set(&mut store, root, 7, read.clone()),
            Err(StoreError::Conflict(_))
        ));

        // A record that names no revision a build could count on from,
        // or is too large to read, is cleared at revision 1.
        for record in [
            r#""a later record""#.to_owned(),
            r#"{"flags":{}}"#.to_owned(),
            format!(r#"{{"revision":{},"flags":{{"later":1}}}}"#, i64::MAX),
            format!(
                r#"{{"revision":1,"flags":{{"later":"{}"}}}}"#,
                "x".repeat(MAX_RECORD_BYTES)
            ),
        ] {
            assert_eq!(set(&mut store, root, 8, read.clone()).unwrap().revision, 9);
            overwrite(&store, root, &record);
            assert!(store.chat_tool_flags(root).is_err());
            assert_eq!(
                set(&mut store, root, 0, ToolFlags::default()).unwrap(),
                ToolFlagRecord {
                    revision: 1,
                    flags: ToolFlags::default(),
                }
            );
            overwrite(
                &store,
                root,
                &json(&ToolFlagRecord {
                    revision: 8,
                    flags: ToolFlags::default(),
                })
                .unwrap(),
            );
        }

        // A deleted chat is refused before its record is read.
        assert_eq!(set(&mut store, root, 8, read).unwrap().revision, 9);
        store
            .execute(
                &CommandRequest::new(Command::ArchiveSession {
                    session_id: root,
                    expected_revision: store.get_session(root).unwrap().metadata_revision,
                }),
                3,
            )
            .unwrap();
        overwrite(&store, root, r#"{"revision":9}"#);
        assert!(matches!(
            set(&mut store, root, Revision::MAX, ToolFlags::default()),
            Err(StoreError::Invalid(message)) if message == "chat is archived"
        ));
    }
}
