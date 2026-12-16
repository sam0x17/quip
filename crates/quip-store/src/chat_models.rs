use super::*;

/// The model selected now, including the level for its current route.
/// Older agents may have only the model recorded at spawn. Keep the live
/// panel's display bound separate from the full ID returned by agent_list.
macro_rules! model_fields {
    ($width:literal) => {
        concat!(
            "'model', substr(coalesce(json_extract(p.record, '$.model'),
                                      json_extract(a.record, '$.model'), ''), 1, ",
            $width,
            "),
             'effort', substr(CASE json_extract(p.record, '$.agent_route.kind')
                 WHEN 'external' THEN json_extract(p.record, '$.effort')
                 WHEN 'local' THEN json_extract(p.record, '$.thinking')
                 ELSE coalesce(json_extract(p.record, '$.effort'),
                               json_extract(p.record, '$.thinking'))
             END, 1, 32)"
        )
    };
}

pub(crate) use model_fields;

impl Store {
    /// A selected model cannot be removed while a chat is using it,
    /// including queued requests and work between two inference calls.
    /// Old journals without preferences have no explicit model choices.
    pub fn selected_model_has_work(&self, model: &str) -> Result<bool> {
        if schema::version(&self.connection)? < schema::CHAT_MODELS_SCHEMA_VERSION {
            return Ok(false);
        }
        Ok(self.connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM chat_model_preferences p
                 WHERE json_extract(p.record, '$.model') = ?1 AND (
                     EXISTS(SELECT 1 FROM runs r WHERE r.session_id = p.session_id
                            AND r.state IN ('running','waiting'))
                     OR EXISTS(SELECT 1 FROM agents a WHERE a.id = p.session_id
                               AND a.state IN ('pending','running','waiting'))
                     OR EXISTS(SELECT 1 FROM goal_heads g WHERE g.session_id = p.session_id
                               AND g.slot != 'history' AND g.status IN ('running','waiting'))
                     OR EXISTS(SELECT 1 FROM queued_inputs q JOIN branches b ON b.id = q.branch_id
                               WHERE b.session_id = p.session_id)
                 )
             )",
            [model],
            |row| row.get(0),
        )?)
    }

    pub fn chat_model_preferences(&self, id: SessionId) -> Result<ChatModelPreferences> {
        session(&self.connection, id)?;
        load(&self.connection, id)
    }

    pub fn set_chat_model_preferences(
        &mut self,
        id: SessionId,
        preferences: ChatModelPreferences,
        now: TimestampMs,
    ) -> Result<ChatModelPreferences> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = session(&tx, id)?;
        if session.archived {
            return Err(StoreError::Invalid("chat is archived".into()));
        }
        let previous = load(&tx, id)?;
        if previous.revision != preferences.revision {
            return Err(StoreError::Conflict("chat model settings changed".into()));
        }
        if previous == preferences {
            return Ok(previous);
        }
        let saved = save(&tx, self.path.as_deref(), id, preferences, now)?;
        crate::txn::commit(tx, "chat_models.set", self.path.as_deref())?;
        Ok(saved)
    }
}

/// Save an acknowledged change after checking the previous revision or
/// creating a chat at revision zero.
pub(super) fn save(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    id: SessionId,
    mut preferences: ChatModelPreferences,
    now: TimestampMs,
) -> Result<ChatModelPreferences> {
    schema::activate_chat_models(tx, path)?;
    preferences.revision = increment(preferences.revision)?;
    write(tx, id, &preferences)?;
    emit(
        tx,
        id,
        Event::ChatModelsChanged {
            preferences: preferences.clone(),
        },
        now,
    )?;
    Ok(preferences)
}

pub(super) fn copy(c: &Connection, source: SessionId, target: SessionId) -> Result<()> {
    let mut preferences = load(c, source)?;
    if preferences != ChatModelPreferences::default() {
        preferences.revision = 0;
        write(c, target, &preferences)?;
    }
    Ok(())
}

/// Initialize a child's selected route in its registration transaction.
pub(super) fn for_child(
    c: &Connection,
    child: SessionId,
    preferences: &ChatModelPreferences,
) -> Result<()> {
    if *preferences != ChatModelPreferences::default() {
        write(c, child, preferences)?;
    }
    Ok(())
}

pub(super) fn load(c: &Connection, id: SessionId) -> Result<ChatModelPreferences> {
    if schema::version(c)? < schema::CHAT_MODELS_SCHEMA_VERSION {
        return Ok(ChatModelPreferences::default());
    }
    let stored = c
        .query_row(
            "SELECT record FROM chat_model_preferences WHERE session_id = ?1",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(stored
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default())
}

fn write(c: &Connection, id: SessionId, preferences: &ChatModelPreferences) -> Result<()> {
    c.execute(
        "INSERT INTO chat_model_preferences(session_id, record) VALUES (?1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET record = excluded.record",
        params![id.to_string(), json(preferences)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selected_model_blocks_removal_only_when_its_chat_has_work() {
        let mut store = Store::in_memory().unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        assert!(!store.selected_model_has_work("chosen").unwrap());
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Selected model".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        store
            .set_chat_model_preferences(
                session_id,
                ChatModelPreferences {
                    model: Some("chosen".into()),
                    ..Default::default()
                },
                2,
            )
            .unwrap();
        assert!(!store.selected_model_has_work("chosen").unwrap());
        store
            .execute(
                &CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id,
                    branch_id,
                    expected_revision: 0,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, "again"),
                    from_queue: None,
                    supersede: None,
                }),
                3,
            )
            .unwrap();
        assert!(store.selected_model_has_work("chosen").unwrap());
        assert!(!store.selected_model_has_work("other").unwrap());
    }

    #[test]
    fn records_without_a_context_ceiling_load_and_round_trip() {
        let mut store = Store::in_memory().unwrap();
        let session_id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Older preferences".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        // The first write activates the table; then restore the record shape
        // written before per-chat context ceilings existed.
        store
            .set_chat_model_preferences(
                session_id,
                ChatModelPreferences {
                    model: Some("local-qwen4".into()),
                    ..ChatModelPreferences::default()
                },
                1,
            )
            .unwrap();
        store
            .connection
            .execute(
                "UPDATE chat_model_preferences SET record = ?2 WHERE session_id = ?1",
                params![
                    session_id.to_string(),
                    r#"{"revision":4,"model":"local-qwen4","thinking":"low","scoped_models":["local-qwen4"]}"#
                ],
            )
            .unwrap();
        let loaded = store.chat_model_preferences(session_id).unwrap();
        assert_eq!(
            loaded,
            ChatModelPreferences {
                revision: 4,
                model: Some("local-qwen4".into()),
                thinking: Some(ReasoningLevel::Low),
                context_tokens: None,
                scoped_models: vec!["local-qwen4".into()],
                ..ChatModelPreferences::default()
            }
        );
        let saved = store
            .set_chat_model_preferences(
                session_id,
                ChatModelPreferences {
                    context_tokens: Some(65_536),
                    ..loaded.clone()
                },
                2,
            )
            .unwrap();
        assert_eq!(saved.revision, 5);
        assert_eq!(store.chat_model_preferences(session_id).unwrap(), saved);
        let reset = store
            .set_chat_model_preferences(
                session_id,
                ChatModelPreferences {
                    context_tokens: None,
                    ..saved
                },
                3,
            )
            .unwrap();
        let record: String = store
            .connection
            .query_row(
                "SELECT record FROM chat_model_preferences WHERE session_id = ?1",
                [session_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!record.contains("context_tokens"), "{record}");
        assert_eq!(store.chat_model_preferences(session_id).unwrap(), reset);
    }
}
