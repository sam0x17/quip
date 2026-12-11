//! A user message that a `/skill:` command expanded, exported as Pi's export
//! shows it: the skill as a collapsed `[skill]` card, and the command's
//! arguments after it as the user's message. The tree names the skill and the
//! arguments instead of the block's raw text.

use super::*;
use quip_types::skill_block::{parse_skill_block, parse_skill_header};
use std::borrow::Cow;

/// What the tree shows for a skill block: the skill's name and the trimmed
/// arguments, if any.
pub(super) struct TreeSkill {
    pub(super) name: String,
    pub(super) args: Option<String>,
}

/// The text parts of `content` joined with `separator`, or `None` without
/// any.
fn joined<'a>(content: &'a [ContentBlock], separator: &str) -> Option<Cow<'a, str>> {
    let mut texts = content.iter().filter_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let first = texts.next()?;
    let Some(second) = texts.next() else {
        return Some(Cow::Borrowed(first));
    };
    let mut text = format!("{first}{separator}{second}");
    for next in texts {
        text.push_str(separator);
        text.push_str(next);
    }
    Some(Cow::Owned(text))
}

impl<W: Write> Renderer<'_, W> {
    /// The skill a user message's text expands, as the tree names it. Pi's
    /// tree joins the message's text parts with nothing between them. A
    /// message saved as a text blob is read back as its entry reads it, so
    /// the tree names a skill, with its arguments, only when the entry shows
    /// the skill card.
    pub(super) fn tree_skill(&self, message: &Message) -> Result<Option<TreeSkill>> {
        if message.role != Role::User {
            return Ok(None);
        }
        let text = match joined(&message.content, "") {
            Some(text) => text,
            None => match self.saved_text(&message.content)? {
                Some(text) => Cow::Owned(text),
                None => return Ok(None),
            },
        };
        Ok(parse_skill_block(&text).map(|block| TreeSkill {
            name: block.name.to_owned(),
            args: block.args.map(str::to_owned),
        }))
    }

    /// Render a user message whose text is a skill block, as Pi's export
    /// does, and return true; return false, writing nothing, for any other
    /// message. Pi's export joins the text parts with newlines. A message
    /// saved as a text blob is read back whole when its preview opens with a
    /// block and the blob is small enough for the page. The arguments take
    /// the place of the text the block came from, and the message's other
    /// parts, such as images and pasted text saved as blobs, follow in
    /// order, as the terminal shows them.
    pub(super) fn skill_invocation(
        &mut self,
        anchor: &str,
        created_at: TimestampMs,
        message: &Message,
        result: &impl Fn(u32) -> Option<u32>,
    ) -> Result<bool> {
        let Some((text, saved)) = self.user_text(&message.content)? else {
            return Ok(false);
        };
        let Some(block) = parse_skill_block(&text) else {
            return Ok(false);
        };
        self.page
            .raw(&format!("<div class=\"skill-user-entry\" id=\"{anchor}\">"))?;
        self.timestamp(created_at)?;
        self.page.raw(
            "<details class=\"skill-invocation\"><summary><span class=\"skill-invocation-label\">[skill]</span> ",
        )?;
        self.page.text(block.name)?;
        self.page
            .raw("</summary><div class=\"skill-invocation-content\">")?;
        self.page.markdown(block.content)?;
        self.page.raw("</div></details>")?;
        // The arguments take the place of the text the block came from: the
        // text parts, or the saved text that opens the message.
        let mut rest = Vec::new();
        let mut args = block.args.map(ContentBlock::text);
        for (index, content) in message.content.iter().enumerate() {
            let source = if saved {
                index == 0
            } else {
                matches!(content, ContentBlock::Text { .. })
            };
            if !source {
                rest.push(content.clone());
            } else if let Some(args) = args.take() {
                rest.push(args);
            }
        }
        if !rest.is_empty() {
            self.page.raw("<div class=\"user-message\">")?;
            self.content(&rest, result)?;
            self.page.raw("</div>")?;
        }
        self.page.raw("</div>\n")?;
        Ok(true)
    }

    /// A user message's text as Pi's export reads it, and whether it is the
    /// saved text that opens the message rather than its text parts, or
    /// `None` when it cannot be a skill block.
    fn user_text<'a>(&self, content: &'a [ContentBlock]) -> Result<Option<(Cow<'a, str>, bool)>> {
        if let Some(text) = joined(content, "\n") {
            return Ok(Some((text, false)));
        }
        Ok(self
            .saved_text(content)?
            .map(|text| (Cow::Owned(text), true)))
    }

    /// The whole text of a message without text parts that opens with text
    /// saved as a blob, when its preview opens with a skill block's first
    /// line and the blob is small enough for the page.
    fn saved_text(&self, content: &[ContentBlock]) -> Result<Option<String>> {
        let Some(ContentBlock::TextBlob {
            source,
            preview,
            kind: TextBlobKind::Text,
        }) = content.first()
        else {
            return Ok(None);
        };
        if source.byte_length > MAX_HTML_TEXT_BLOB_BYTES || parse_skill_header(preview).is_none() {
            return Ok(None);
        }
        let mut reader = match self.blobs.open_reader(source) {
            Ok(reader) => reader,
            Err(StoreError::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(MAX_HTML_TEXT_BLOB_BYTES)
            .read_to_end(&mut bytes)?;
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }
}
