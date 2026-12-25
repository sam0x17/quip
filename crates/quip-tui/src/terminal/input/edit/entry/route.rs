//! Decide where a terminal event belongs before shortcut handling or
//! replay. Protected input never produces ordinary key or paste events.

use super::{Edit, Entry, Indicator, Rejected, ReturnKey, State};
use crate::{
    editor::{Editor, MAX_INPUT_BYTES},
    keymap::{Action, Keymap},
    terminal::input::{
        decode::{Decoded, Decoder},
        edit::{Part, Pending, Prefix},
    },
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use zeroize::{Zeroize, Zeroizing};

mod owner;
pub(in crate::terminal::input::edit) use owner::Owner;

/// A new generation is required when the insertion target changes. It
/// covers the connection, session, branch, focus, editor and selection.
/// Applying one ordered input to its own editor keeps the generation.
#[derive(Clone, Copy)]
pub(in crate::terminal::input::edit) struct Target<'a> {
    pub(in crate::terminal::input::edit) generation: u64,
    pub(in crate::terminal::input::edit) available: bool,
    pub(in crate::terminal::input::edit) editor: &'a Editor,
    pub(in crate::terminal::input::edit) keys: &'a Keymap,
}

impl<'a> Target<'a> {
    fn sides(self) -> (&'a str, &'a str) {
        let cursor = self.editor.cursor();
        let range = self.editor.selection().unwrap_or(cursor..cursor);
        let draft = self.editor.text();
        (&draft[..range.start], &draft[range.end..])
    }
}

pub(in crate::terminal::input::edit) enum Delivery {
    /// An ordinary event after inspecting it at its actual target.
    Event(Event),
    /// Plain typeahead for the same field. No shortcut or paste handler.
    Insert(String),
    /// A complete edit. Only its public projection may reach the composer.
    Edit(Edit),
    /// The client must redraw the protected field or prompt.
    Redraw,
    /// Do not route to an editor until the owner has discarded any
    /// remaining bytes and received a separate dismissal.
    Blocked,
}

struct Active {
    entry: Entry,
    generation: u64,
    available: bool,
}

struct Router {
    decoder: Decoder,
    active: Option<Active>,
    blocked: bool,
    pending: Pending,
    awaiting_redraw: bool,
}

impl Router {
    fn new() -> Self {
        Self {
            decoder: Decoder::new(),
            active: None,
            blocked: false,
            pending: Pending::default(),
            awaiting_redraw: false,
        }
    }

    fn busy(&self) -> bool {
        self.blocked || self.active.is_some() || self.decoder.pending()
    }

    fn can_retarget(&self) -> bool {
        !self.blocked
            && self.active.is_none()
            && !self.awaiting_redraw
            && self.decoder.can_retarget()
    }

    /// Called by the owner only after presenting the updated field and
    /// finding no input waiting, including in the terminal's read queue.
    fn redrawn_and_drained(&mut self) {
        if !self.blocked
            && !self.decoder.pending()
            && !self
                .active
                .as_ref()
                .is_some_and(|a| a.entry.paste.is_some())
        {
            self.awaiting_redraw = false;
        }
    }

    fn cancel(&mut self) -> Delivery {
        self.decoder.cancel();
        self.blocked = true;
        if let Some(active) = &mut self.active {
            active.entry.cancel();
            if active.entry.paste.is_none() {
                self.active = None;
            }
        }
        Delivery::Blocked
    }

    /// Process at most one event. The caller must advance the reader by
    /// exactly the returned count before committing an edit or redrawing.
    fn take(&mut self, target: Target<'_>, bytes: &mut [u8]) -> (usize, Option<Delivery>) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.generation != target.generation || a.available != target.available)
        {
            self.cancel();
        }
        if let Some(active) = &mut self.active
            && active.entry.paste.is_some()
        {
            let total = bytes.len();
            let tail = active.entry.pasted(bytes);
            let used = total - tail.len();
            if active.entry.paste.is_some() {
                return (used, None);
            }
            let tx = &active.entry.insertion;
            self.awaiting_redraw |= tx.count != 0 || tx.prefix.command_started();
            if let Ok(delivery) = self.settle(target) {
                return (used, Some(delivery));
            }
            tail.zeroize();
            return (total, Some(self.cancel()));
        }
        if !self.blocked
            && let Ok((count, decoded)) = self.decoder.take(bytes)
        {
            let Some(input) = decoded else {
                return (count, None);
            };
            if let Ok(delivery) = self.route(target, input) {
                return (count, delivery);
            }
        }
        bytes.zeroize();
        (bytes.len(), Some(self.cancel()))
    }

    fn expire_escape(&mut self, target: Target<'_>) -> Option<Delivery> {
        let input = self.decoder.expire_escape()?;
        self.route(target, input)
            .unwrap_or_else(|_| Some(self.cancel()))
    }

    fn start(&mut self, target: Target<'_>) -> &mut Entry {
        let capture = self.active.get_or_insert_with(|| {
            let mut entry = Entry::new(target.sides().0, target.available);
            entry.insertion.pending = std::mem::take(&mut self.pending);
            Active {
                generation: target.generation,
                available: target.available,
                entry,
            }
        });
        &mut capture.entry
    }

    fn route(&mut self, target: Target<'_>, input: Decoded) -> Result<Option<Delivery>, Rejected> {
        let Decoded::Event(event) = input else {
            self.start(target).begin(MAX_INPUT_BYTES);
            return Ok(Some(Delivery::Redraw));
        };
        let Event::Key(key) = event else {
            if matches!(event, Event::FocusLost) && (self.active.is_some() || self.awaiting_redraw)
            {
                // Wipe the entry before allowing the app to clear its
                // selection and other focus-dependent state.
                self.cancel();
            } else if self.active.is_some() && !matches!(event, Event::FocusGained) {
                return Ok(None);
            }
            return Ok(Some(Delivery::Event(event)));
        };
        if key.kind == KeyEventKind::Release {
            return Ok(None);
        }
        if self.awaiting_redraw
            && key.code == KeyCode::Enter
            && match &self.active {
                Some(a) => a.entry.insertion.return_key() == ReturnKey::SealField,
                None => !Prefix::at_cursor(target.sides().0).command() && !self.pending.opens(' '),
            }
        {
            // A pasted value may be followed by a Return in the same
            // read or in a later one. Neither can seal or send the draft.
            return Ok(Some(Delivery::Redraw));
        }
        if self.active.is_none() && !self.starts_entry(target, &key)? {
            return Ok(Some(Delivery::Event(event)));
        }
        let entry = self.start(target);
        let plain = key.modifiers.is_empty();
        match key.code {
            KeyCode::Char(ch) if (key.modifiers - KeyModifiers::SHIFT).is_empty() => {
                let mut scratch = Zeroizing::new([0; 4]);
                let len = ch.encode_utf8(&mut scratch[..]).len();
                entry.typed(&mut scratch[..len]);
            }
            KeyCode::Backspace if plain && entry.backspace() => {}
            KeyCode::Enter if plain && key.kind == KeyEventKind::Press => {
                if entry.enter()? == ReturnKey::Ordinary {
                    return Err(Rejected);
                }
            }
            _ => return Err(Rejected),
        }
        Ok(Some(self.settle(target)?))
    }

    fn settle(&mut self, target: Target<'_>) -> Result<Delivery, Rejected> {
        let active = self.active.as_ref().ok_or(Rejected)?;
        match active.entry.state() {
            State::Blocked | State::Editing(Indicator::Rejected) => Err(Rejected),
            State::Pasting | State::Editing(Indicator::Secret) => Ok(Delivery::Redraw),
            State::Editing(Indicator::Ordinary) => {
                let mut active = self.active.take().ok_or(Rejected)?;
                let tx = &mut active.entry.insertion;
                self.pending = std::mem::take(&mut tx.pending);
                self.pending.observe(tx.prefix);
                let mut edit = active.entry.finish(target.sides().1)?;
                if edit.parts.is_empty() {
                    return Ok(Delivery::Event(Event::Paste(String::new())));
                }
                if let [Part::Text(s)] = edit.parts.as_mut_slice() {
                    return Ok(Delivery::Event(Event::Paste(std::mem::take(s))));
                }
                self.awaiting_redraw = true;
                Ok(Delivery::Edit(edit))
            }
        }
    }

    fn starts_entry(&mut self, target: Target<'_>, key: &KeyEvent) -> Result<bool, Rejected> {
        let (before, after) = target.sides();
        let mut cursor = Prefix::at_cursor(before);
        // A raw LF is Ctrl+J. A user can also bind submit and newline
        // to printable keys. Never let dispatch remove a bare command
        // from the insertion point and expose subsequent private input.
        if (cursor.command() || self.pending.opens(' '))
            && key.code != KeyCode::Enter
            && (key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL)
                || [
                    Action::TuiInputNewLine,
                    Action::TuiInputSubmit,
                    Action::TuiInputTab,
                    Action::TuiSelectConfirm,
                    Action::AppMessageFollowUp,
                ]
                .into_iter()
                .any(|action| target.keys.matches(action, key)))
        {
            return Err(Rejected);
        }
        let ch = match key.code {
            KeyCode::Char(ch) => ch,
            KeyCode::Enter | KeyCode::Tab => ' ',
            _ => return Ok(false),
        };
        if ch == '`' && self.pending.opens(' ') {
            return Err(Rejected);
        }
        if cursor.opens_literal(ch) || (cursor.command() && ch.is_whitespace()) {
            return Ok(true);
        }
        if self.pending.opens(ch) {
            return Err(Rejected);
        }
        if matches!(key.code, KeyCode::Char(_)) && (key.modifiers - KeyModifiers::SHIFT).is_empty()
        {
            self.pending.ordinary(ch)?;
            cursor.ordinary(ch);
            if cursor != Prefix::default() {
                cursor.check_join(after)?;
            }
            self.pending.observe(cursor);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
