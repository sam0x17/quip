//! Save a draft's first accepted prompt or goal, its new chat and its
//! settings under one command receipt.

use crate::*;
use std::io::Read;

// Trust decisions live in a separate file. Before a session grant
// becomes visible there, reserve only the destination ID. If cleanup
// fails, even a later import or fork cannot inherit the decision.
fn reservation(id: SessionId) -> String {
    format!("first_turn/{id}")
}

pub(crate) fn check_destination(c: &Connection, id: SessionId) -> Result<()> {
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM strapon_meta WHERE key = ?1)",
        [reservation(id)],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(StoreError::Conflict(
            "chat ID is reserved for a first prompt".into(),
        ));
    }
    Ok(())
}

fn release(c: &Connection, id: SessionId) -> Result<()> {
    c.execute("DELETE FROM strapon_meta WHERE key = ?1", [reservation(id)])?;
    Ok(())
}

impl Store {
    /// The sole journal writer calls this after verifying there is no
    /// session or existing grant. No message or trust data is stored here.
    pub fn reserve_first_id(&mut self, id: SessionId) -> Result<()> {
        commands::unused(&self.connection, "sessions", &id.to_string())?;
        self.connection.execute(
            "INSERT OR IGNORE INTO strapon_meta(key, value) VALUES (?1, 'pending')",
            [reservation(id)],
        )?;
        Ok(())
    }

    /// Only after the corresponding grant was durably removed.
    pub fn release_first_id(&mut self, id: SessionId) -> Result<()> {
        release(&self.connection, id)
    }

    /// Read a historical acceptance before checking the live draft or
    /// admitting new work. A receipt never authorizes another dispatch.
    pub fn replay_first_turn(&self, first: &FirstTurnRequest) -> Result<Option<CommandOutcome>> {
        command_receipt(&self.connection, first.turn.id, &request_hash(first)?)
    }

    /// The runtime validates the draft, model choices and trust decision.
    /// Only a freshly applied result authorizes starting the executor.
    pub fn start_first_turn(
        &mut self,
        first: &FirstTurnRequest,
        now: TimestampMs,
    ) -> Result<CommandExecution> {
        self.execute_guarded(CommandIntent::FirstTurn(first), now)
    }
}

pub(super) fn request_hash(first: &FirstTurnRequest) -> Result<String> {
    // Exhaustive on purpose. Only display timing can change on retry.
    let FirstTurnRequest {
        draft,
        creation,
        create,
        preferences,
        trust,
        turn:
            CommandRequest {
                id,
                command,
                step_ms: _,
            },
    } = first;
    intent_hash(&(
        "first_turn_v1",
        draft,
        creation,
        create,
        preferences,
        trust,
        id,
        command,
    ))
}

/// Defer optional schema steps until the prompt or goal passes validation.
pub(super) struct InitialSettings<'a> {
    id: SessionId,
    tools: Option<ToolFlags>,
    preferences: &'a ChatModelPreferences,
}

pub(super) fn initialize<'a>(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    first: &'a FirstTurnRequest,
    now: TimestampMs,
    blobs: Option<&BlobStore>,
) -> Result<InitialSettings<'a>> {
    let Command::BeginTurn {
        session_id,
        branch_id: branch,
        expected_revision: 0,
        from_queue: None,
        supersede: None,
        ref message,
        ..
    } = first.turn.command
    else {
        return Err(StoreError::Invalid(
            "expected a fresh user turn on an empty branch".into(),
        ));
    };
    verify_prompt(
        message,
        blobs.filter(|store| path.is_none() || !store.is_ephemeral()),
    )?;
    create_root(tx, path, first, now, session_id, Some(branch))
}

/// Create the new root inside the accepting transaction. A goal targets
/// the session only. An ordinary prompt also names its empty branch.
pub(super) fn create_root<'a, T>(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    first: &'a FirstTurnRequest<T>,
    now: TimestampMs,
    target: SessionId,
    branch: Option<BranchId>,
) -> Result<InitialSettings<'a>> {
    let mut create = first.create.clone();
    let Command::CreateSession {
        id,
        branch_id,
        parent_id: None,
        environment: Some(_),
        ref mut tools,
        ..
    } = create
    else {
        return Err(StoreError::Invalid(
            "the first turn requires a new root chat with an environment".into(),
        ));
    };
    if id == first.draft
        || target != id
        || branch.is_some_and(|b| b != branch_id)
        || first.preferences.agent_route.is_some()
    {
        return Err(StoreError::Invalid(
            "the first turn must target the new chat and its branch".into(),
        ));
    }
    let tools = tools.take();
    if let Some(flags) = &tools {
        flags.validate().map_err(StoreError::Invalid)?;
    }
    // A fresh first send is authorized against the current trust store.
    // Clearing here also handles a crash after reserving but before
    // publishing. Any rollback keeps the reservation in force.
    release(tx, id)?;
    commands::apply_request(tx, path, &create, now, Default::default(), None)?;
    Ok(InitialSettings {
        id,
        tools,
        preferences: &first.preferences,
    })
}

impl InitialSettings<'_> {
    pub(super) fn save(
        self,
        tx: &rusqlite::Transaction<'_>,
        path: Option<&Path>,
        now: TimestampMs,
    ) -> Result<()> {
        if let Some(flags) = self.tools {
            chat_tools::write_initial(tx, Some(schema::Steps::new(tx, path)), self.id, &flags)?;
        }
        // The draft's revision belongs to its own journal. The new chat
        // starts at defaults and takes a schema step only on a real change.
        let mut preferences = self.preferences.clone();
        preferences.revision = 0;
        if preferences != ChatModelPreferences::default() {
            chat_models::save(tx, path, self.id, preferences, now)?;
        }
        Ok(())
    }
}

/// Verify uploads in the destination journal's own blob store. A text
/// attachment can use its label as the preview, so check the actual bytes.
fn verify_prompt(message: &Message, blobs: Option<&BlobStore>) -> Result<()> {
    let invalid =
        || StoreError::Invalid("the first prompt has an invalid or missing upload".into());
    let mut has_content = false;
    let mut remaining = MAX_PROMPT_IMAGE_BYTES as u64;
    let mut files = MAX_PROMPT_IMAGES;
    for (index, block) in message.content.iter().enumerate() {
        let source = match block {
            ContentBlock::Text { text, .. } => {
                has_content |= !text.trim().is_empty();
                continue;
            }
            ContentBlock::Image { source }
            | ContentBlock::TextBlob { source, .. }
            | ContentBlock::Resource { source, .. } => source,
            _ => continue, // BeginTurn rejects non-user content.
        };
        // The prompt itself can be a large text blob before the attachments.
        if index != 0 || !matches!(block, ContentBlock::TextBlob { .. }) {
            files = files.checked_sub(1).ok_or_else(invalid)?;
            remaining = remaining
                .checked_sub(source.byte_length)
                .ok_or_else(invalid)?;
        }
        let limit = if matches!(block, ContentBlock::TextBlob { .. }) {
            MAX_STORED_TEXT_BYTES
        } else {
            MAX_UPLOAD_IMAGE_BYTES
        };
        if source.byte_length > limit as u64 {
            return Err(invalid());
        }
        let mut reader = blobs
            .ok_or_else(invalid)?
            .open_reader(source)
            .map_err(|_| invalid())?;
        match block {
            ContentBlock::TextBlob { .. } => {
                let mut text = String::new();
                reader
                    .take(source.byte_length + 1)
                    .read_to_string(&mut text)
                    .map_err(|_| invalid())?;
                if text.len() as u64 != source.byte_length {
                    return Err(invalid());
                }
                has_content |= !text.trim().is_empty();
            }
            ContentBlock::Image { .. } => {
                let mut header = [0; 12];
                let length = header.len().min(source.byte_length as usize);
                reader
                    .read_exact(&mut header[..length])
                    .map_err(|_| invalid())?;
                if image_media_type(&header[..length]) != Some(source.media_type.as_str()) {
                    return Err(invalid());
                }
                has_content = true;
            }
            _ => has_content |= source.byte_length > 0,
        }
    }
    if !has_content {
        return Err(StoreError::Invalid(
            "the first prompt needs text or an attachment".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
