use super::*;

impl Store {
    pub fn chat_model_preferences(&self, id: SessionId) -> Result<ChatModelPreferences> {
        session(&self.connection, id)?;
        load(&self.connection, id)
    }

    pub fn set_chat_model_preferences(
        &mut self,
        id: SessionId,
        mut preferences: ChatModelPreferences,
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
        schema::activate_chat_models(&tx, self.path.as_deref())?;
        preferences.revision = increment(previous.revision)?;
        write(&tx, id, &preferences)?;
        emit(
            &tx,
            id,
            Event::ChatModelsChanged {
                preferences: preferences.clone(),
            },
            now,
        )?;
        tx.commit()?;
        Ok(preferences)
    }
}

pub(super) fn copy(c: &Connection, source: SessionId, target: SessionId) -> Result<()> {
    let mut preferences = load(c, source)?;
    if preferences != ChatModelPreferences::default() {
        preferences.revision = 0;
        write(c, target, &preferences)?;
    }
    Ok(())
}

fn load(c: &Connection, id: SessionId) -> Result<ChatModelPreferences> {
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
