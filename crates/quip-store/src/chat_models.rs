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

    /// Opt-in belongs to the parent chat alone. A missing record means off.
    pub fn observer_settings(&self, id: SessionId) -> Result<ObserverSettings> {
        observer_chat(&self.connection, id)?;
        checked_observer(stored(&self.connection, id)?.observer.unwrap_or_default())
    }

    /// Independent of the model revision. A running turn can pick up a
    /// change at its next boundary without invalidating its selected route.
    pub fn set_observer_settings(
        &mut self,
        id: SessionId,
        settings: ObserverSettings,
    ) -> Result<ObserverSettings> {
        let settings = checked_observer(settings)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if observer_chat(&tx, id)?.archived {
            return Err(StoreError::Invalid("chat is archived".into()));
        }
        let state = stored(&tx, id)?;
        if state.observer.unwrap_or_default() == settings {
            return Ok(settings);
        }
        schema::activate_chat_models(&tx, self.path.as_deref())?;
        write_record(
            &tx,
            id,
            &state.preferences,
            state.managed_window,
            (settings != ObserverSettings::default()).then_some(settings),
        )?;
        crate::txn::commit(tx, "chat_models.observer", self.path.as_deref())?;
        Ok(settings)
    }

    /// Read the routing preference and the previous managed automatic
    /// window in one snapshot. Manual choices already carry their own size.
    pub fn chat_model_preferences_with_window(
        &self,
        id: SessionId,
    ) -> Result<(ChatModelPreferences, Option<(String, u64)>)> {
        session(&self.connection, id)?;
        let state = stored(&self.connection, id)?;
        Ok((state.preferences, state.managed_window))
    }

    /// Remember the window of an automatic managed request. Caller skips
    /// this write for an unchanged size. A late assignment must never erase
    /// a user's newer choice or lower a larger window without confirmation.
    pub fn observe_chat_window(
        &mut self,
        id: SessionId,
        expected_revision: Revision,
        model: &str,
        tokens: u64,
    ) -> Result<Option<u64>> {
        validate_window(model, tokens)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = stored(&tx, id)?;
        if state.preferences.revision != expected_revision
            || state.preferences.context_tokens.is_some()
            || session(&tx, id)?.archived
        {
            return Ok(None);
        }
        if let Some((previous_model, previous)) = state.managed_window
            && previous_model == model
            && previous >= tokens
        {
            return Ok((previous > tokens).then_some(previous));
        }
        schema::activate_chat_models(&tx, self.path.as_deref())?;
        write_record(
            &tx,
            id,
            &state.preferences,
            Some((model.to_owned(), tokens)),
            state.observer,
        )?;
        crate::txn::commit(tx, "chat_models.observe", self.path.as_deref())?;
        Ok(None)
    }

    pub fn set_chat_model_preferences(
        &mut self,
        id: SessionId,
        preferences: ChatModelPreferences,
        now: TimestampMs,
    ) -> Result<ChatModelPreferences> {
        self.change_chat_preferences(id, preferences, now, None)
    }

    /// Even confirming today's automatic size can be a real decision if
    /// the chat previously ran with a larger automatic window.
    /// Keep the accepted size as the minimum until the next assignment.
    /// A second decrease between the edit and resume needs a new decision.
    pub fn set_automatic_chat_window(
        &mut self,
        id: SessionId,
        preferences: ChatModelPreferences,
        model: String,
        tokens: u64,
        now: TimestampMs,
    ) -> Result<ChatModelPreferences> {
        if preferences.context_tokens.is_some() {
            return Err(StoreError::Invalid(
                "expected an automatic context size".into(),
            ));
        }
        validate_window(&model, tokens)?;
        self.change_chat_preferences(id, preferences, now, Some((model, tokens)))
    }

    fn change_chat_preferences(
        &mut self,
        id: SessionId,
        preferences: ChatModelPreferences,
        now: TimestampMs,
        accepted: Option<(String, u64)>,
    ) -> Result<ChatModelPreferences> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = session(&tx, id)?;
        if session.archived {
            return Err(StoreError::Invalid("chat is archived".into()));
        }
        let Stored {
            preferences: previous,
            managed_window,
            observer,
        } = stored(&tx, id)?;
        if previous.revision != preferences.revision {
            return Err(StoreError::Conflict("chat model settings changed".into()));
        }
        if previous == preferences && (accepted.is_none() || accepted == managed_window) {
            return Ok(previous);
        }
        let keep = previous.context_tokens == preferences.context_tokens;
        let saved = save_with_window(
            &tx,
            self.path.as_deref(),
            id,
            preferences,
            now,
            accepted.or(managed_window.filter(|_| keep)),
            observer,
        )?;
        crate::txn::commit(tx, "chat_models.set", self.path.as_deref())?;
        Ok(saved)
    }
}

fn observer_chat(c: &Connection, id: SessionId) -> Result<Session> {
    let chat = session(c, id)?;
    if chat.parent_id.is_some() || chat.root_id != id {
        return Err(StoreError::Invalid(
            "observer settings require a parent chat".into(),
        ));
    }
    Ok(chat)
}

fn checked_observer(settings: ObserverSettings) -> Result<ObserverSettings> {
    if !(1..=50).contains(&settings.context_percent) {
        return Err(StoreError::Invalid(
            "observer context must be between 1% and 50%".into(),
        ));
    }
    Ok(settings)
}

fn validate_window(model: &str, tokens: u64) -> Result<()> {
    if model.is_empty()
        || model.len() > 128
        || tokens == 0
        || tokens > quip_types::FULL_CONTEXT_TOKENS
    {
        return Err(StoreError::Invalid(
            "invalid managed context size or model".into(),
        ));
    }
    Ok(())
}

/// Save an acknowledged change after checking the previous revision or
/// creating a chat at revision zero.
pub(super) fn save(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    id: SessionId,
    preferences: ChatModelPreferences,
    now: TimestampMs,
) -> Result<ChatModelPreferences> {
    save_with_window(tx, path, id, preferences, now, None, None)
}

fn save_with_window(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    id: SessionId,
    mut preferences: ChatModelPreferences,
    now: TimestampMs,
    window: Option<(String, u64)>,
    observer: Option<ObserverSettings>,
) -> Result<ChatModelPreferences> {
    schema::activate_chat_models(tx, path)?;
    preferences.revision = increment(preferences.revision)?;
    write_record(tx, id, &preferences, window, observer)?;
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
    Ok(stored(c, id)?.preferences)
}

// Preferences on the wire, exports, forks and children never inherit an
// automatic size or observer consent. Older readers ignore both fields.
#[derive(Default, serde::Deserialize)]
struct Stored {
    #[serde(flatten)]
    preferences: ChatModelPreferences,
    managed_window: Option<(String, u64)>,
    observer: Option<ObserverSettings>,
}

fn stored(c: &Connection, id: SessionId) -> Result<Stored> {
    if schema::version(c)? < schema::CHAT_MODELS_SCHEMA_VERSION {
        return Ok(Stored::default());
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
    write_record(c, id, preferences, None, None)
}

fn write_record(
    c: &Connection,
    id: SessionId,
    preferences: &ChatModelPreferences,
    managed_window: Option<(String, u64)>,
    observer: Option<ObserverSettings>,
) -> Result<()> {
    #[derive(serde::Serialize)]
    struct Record<'a> {
        #[serde(flatten)]
        preferences: &'a ChatModelPreferences,
        #[serde(skip_serializing_if = "Option::is_none")]
        managed_window: Option<(String, u64)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        observer: Option<ObserverSettings>,
    }
    c.execute(
        "INSERT INTO chat_model_preferences(session_id, record) VALUES (?1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET record = excluded.record",
        params![
            id.to_string(),
            json(&Record {
                preferences,
                managed_window,
                observer
            })?
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_changes_during_a_turn_preserve_the_model_and_automatic_window() {
        let mut store = Store::in_memory().unwrap();
        let id = SessionId::new();
        let branch_id = BranchId::new();
        for command in [
            Command::CreateSession {
                id,
                branch_id,
                parent_id: None,
                cwd: "/project".into(),
                name: "Observer".into(),
                environment: None,
                tools: None,
            },
            Command::BeginTurn {
                id: RunId::new(),
                session_id: id,
                branch_id,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "continue"),
                from_queue: None,
                supersede: None,
            },
        ] {
            store.execute(&CommandRequest::new(command), 1).unwrap();
        }
        let model = "qwen4-standard";
        store.observe_chat_window(id, 0, model, 32_768).unwrap();
        let (mut preferences, window) = store.chat_model_preferences_with_window(id).unwrap();
        let enabled = ObserverSettings {
            enabled: true,
            context_percent: 1,
        };
        store.set_observer_settings(id, enabled).unwrap();
        assert_eq!(
            store.chat_model_preferences_with_window(id).unwrap(),
            (preferences.clone(), window)
        );
        store.observe_chat_window(id, 0, model, 65_536).unwrap();
        assert_eq!(store.observer_settings(id).unwrap(), enabled);
        preferences.model = Some(model.into());
        let saved = store
            .set_chat_model_preferences(id, preferences, 2)
            .unwrap();
        assert_eq!(store.observer_settings(id).unwrap(), enabled);
        let disabled = ObserverSettings {
            enabled: false,
            ..enabled
        };
        store.set_observer_settings(id, disabled).unwrap();
        assert_eq!(store.observer_settings(id).unwrap(), disabled);
        assert_eq!(
            store.chat_model_preferences_with_window(id).unwrap(),
            (saved, Some((model.into(), 65_536)))
        );
    }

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
    fn automatic_windows_survive_unrelated_edits_and_reset_only_with_consent() {
        let mut store = Store::in_memory().unwrap();
        let id = SessionId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/project".into(),
                    name: "Automatic context".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let model = "qwen4-standard";
        let before = store.chat_model_preferences(id).unwrap();
        assert_eq!(
            store.observe_chat_window(id, 0, model, 262_144).unwrap(),
            None
        );
        assert_eq!(store.chat_model_preferences(id).unwrap(), before);
        let larger = 524_288;
        assert_eq!(
            store.observe_chat_window(id, 0, model, larger).unwrap(),
            None
        );
        let (mut edited, seen) = store.chat_model_preferences_with_window(id).unwrap();
        assert_eq!(seen, Some((model.into(), larger)));
        edited.encourage_side_agents = Some(false);
        let saved = store.set_chat_model_preferences(id, edited, 2).unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(
            store.observe_chat_window(id, 1, model, 131_072).unwrap(),
            Some(larger)
        );
        assert_eq!(
            store.chat_model_preferences_with_window(id).unwrap().1,
            seen
        );
        assert!(
            store
                .set_automatic_chat_window(id, before, model.into(), 131_072, 3)
                .is_err()
        );
        assert_eq!(
            store.chat_model_preferences_with_window(id).unwrap().1,
            seen
        );
        let reset = store
            .set_automatic_chat_window(id, saved, model.into(), 131_072, 4)
            .unwrap();
        assert_eq!(reset.revision, 2);
        assert_eq!(reset.context_tokens, None);
        store.observe_chat_window(id, 1, model, larger).unwrap();
        assert_eq!(
            store.chat_model_preferences_with_window(id).unwrap(),
            (reset, Some((model.into(), 131_072)))
        );
        assert_eq!(
            store.observe_chat_window(id, 2, model, 65_536).unwrap(),
            Some(131_072)
        );
        assert_eq!(
            store.observe_chat_window(id, 2, model, 131_072).unwrap(),
            None
        );
        assert_eq!(
            store
                .observe_chat_window(id, 2, "another-model", 65_536)
                .unwrap(),
            None
        );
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
            store.observer_settings(session_id).unwrap(),
            ObserverSettings::default()
        );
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
