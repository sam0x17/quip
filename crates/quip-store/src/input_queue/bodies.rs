//! Keep journal rows, receipts and previews compact. Restore complete text
//! inside the transaction before a take can commit. A lost reply can be
//! reproduced from its compact receipt without taking another message.

use super::*;
use std::io::Read;

// A take can return the entire queue. At most 4 MiB of restored bodies
// encoded as base64 plus <1 MiB of ordinary queue JSON fits an 8 MiB frame.
const RESTORE_BUDGET: u64 = MAX_STORED_TEXT_BYTES as u64;
const _: () = assert!(
    RESTORE_BUDGET.div_ceil(3) * 4 + MAX_RECORD_BYTES as u64 + 4096 < MAX_FRAME_BYTES as u64
);

fn invalid() -> StoreError {
    StoreError::Invalid(
        "The queued text could not be verified. Check the saved message and try again.".into(),
    )
}

pub(super) fn stored_bytes(input: &QueuedInput) -> u64 {
    std::iter::once(&input.text)
        .chain(&input.expanded)
        .filter_map(|body| match body {
            QueuedBody::Stored { source, .. } => Some(source.byte_length),
            _ => None,
        })
        .fold(0, u64::saturating_add)
}

pub(super) fn fits(c: &Connection, branch: BranchId, extra: u64) -> Result<bool> {
    if extra == 0 || !enabled(c)? {
        return Ok(extra <= RESTORE_BUDGET);
    }
    let used: u32 = c.query_row(
        "SELECT COALESCE(SUM(COALESCE(json_extract(record, '$.text.source.byte_length'), 0)
            + COALESCE(json_extract(record, '$.expanded.source.byte_length'), 0)), 0)
         FROM queued_inputs WHERE branch_id = ?1",
        [branch.to_string()],
        |row| row.get(0),
    )?;
    Ok(u64::from(used).saturating_add(extra) <= RESTORE_BUDGET)
}

/// Verify the display prefix against the whole uploaded text, including
/// whitespace and multibyte characters, before trusting any of its labels.
fn read(body: &QueuedBody, blobs: Option<&BlobStore>) -> Result<Option<String>> {
    match body {
        QueuedBody::Inline(text) => {
            if text.len() > MAX_STORED_TEXT_BYTES || text.trim().is_empty() || text.contains('\0') {
                return Err(StoreError::Invalid("queued input must contain text".into()));
            }
            Ok(None)
        }
        QueuedBody::Restored { .. } => Err(invalid()),
        QueuedBody::Stored { source, preview } => {
            if source.media_type != "text/plain"
                || !(1..=RESTORE_BUDGET).contains(&source.byte_length)
                || preview.len() > 256 * 4
            {
                return Err(invalid());
            }
            let mut text = String::new();
            blobs
                .ok_or_else(invalid)?
                .open_reader(source)
                .map_err(|_| invalid())?
                .take(source.byte_length + 1)
                .read_to_string(&mut text)
                .map_err(|_| invalid())?;
            if text.len() as u64 != source.byte_length
                || text.trim().is_empty()
                || text.contains('\0')
                || QueuedBody::preview(&text) != *preview
            {
                return Err(invalid());
            }
            Ok(Some(text))
        }
    }
}

pub(super) fn verify(input: &QueuedInput, blobs: Option<&BlobStore>) -> Result<()> {
    let draft = read(&input.text, blobs)?;
    let text = draft
        .as_deref()
        .or_else(|| input.text.complete())
        .ok_or_else(invalid)?;
    if let Some(expanded) = &input.expanded {
        let _ = read(expanded, blobs)?;
    }
    if input.attachments.len() > MAX_PROMPT_IMAGES
        || input
            .attachments
            .iter()
            .any(|item| item.label.is_empty() || item.label.len() > 4096 || !item.selected_by(text))
    {
        return Err(StoreError::Invalid("invalid queued attachment".into()));
    }
    Ok(())
}

pub(super) fn restore(inputs: &mut [QueuedInput], blobs: Option<&BlobStore>) -> Result<()> {
    if inputs.iter().map(stored_bytes).fold(0, u64::saturating_add) > RESTORE_BUDGET {
        return Err(invalid());
    }
    for input in inputs {
        for body in std::iter::once(&mut input.text).chain(&mut input.expanded) {
            if let Some(text_base64) = read(body, blobs)? {
                *body = QueuedBody::Restored { text_base64 };
            }
        }
    }
    Ok(())
}

pub(super) fn message(input: QueuedInput, blobs: Option<&BlobStore>) -> Result<Message> {
    verify(&input, blobs)?;
    let mut message = match input.expanded.unwrap_or(input.text) {
        QueuedBody::Inline(text) => Message::text(Role::User, text),
        QueuedBody::Stored { source, preview } => {
            let mut msg = Message::text(Role::User, "");
            msg.content = vec![ContentBlock::TextBlob {
                source: *source,
                preview,
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
            }];
            msg
        }
        QueuedBody::Restored { .. } => return Err(invalid()),
    };
    message
        .content
        .extend(input.attachments.iter().map(InputAttachment::block));
    Ok(message)
}

/// Check new commands before a schema step. Receipt replays are handled
/// separately so a later change to the queue cannot invalidate a retry.
pub(crate) fn validate_command(
    c: &Connection,
    command: &Command,
    blobs: Option<&BlobStore>,
) -> Result<()> {
    match command {
        Command::QueueInput { input, .. } | Command::QueueGoalInput { input, .. } => {
            verify(input, blobs)?
        }
        Command::BeginTurn {
            session_id,
            branch_id,
            from_queue: Some(draft),
            ..
        } => {
            if let Some(input) = editable(c, *session_id, *branch_id, *draft)? {
                verify(&input, blobs)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn restore_outcome(
    mut outcome: CommandOutcome,
    blobs: Option<&BlobStore>,
) -> Result<CommandOutcome> {
    if let CommandResult::TakenInputs(inputs) = &mut outcome.result {
        restore(inputs, blobs)?;
    }
    Ok(outcome)
}
