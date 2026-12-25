//! Track public edits and deferred pastes across terminal events.
pub(super) use quip_runtime::prompt::markers::{COMMAND, Prefix};
#[cfg(any(test, feature = "native-secrets"))]
pub(super) use quip_runtime::prompt::markers::{MARKER, TICK};
use quip_runtime::prompt::markers::{Normalizer, normalized_characters, scan};
pub(crate) use quip_runtime::prompt::markers::{Rejected, marked, marked_edit};

/// A palette, an attachment lookup or a focus change can consume or defer
/// part of an introducer before it reaches the draft. Carry every distinct
/// partial match forward. These are only offsets into two fixed markers.
#[derive(Default)]
pub(super) struct Pending(pub(super) Vec<Prefix>);

impl Pending {
    pub(super) fn observe(&mut self, cursor: Prefix) {
        if cursor != Prefix::default() && !self.0.contains(&cursor) {
            self.0.push(cursor);
        }
    }

    pub(super) fn opens(&self, ch: char) -> bool {
        self.0.iter().any(|p| p.opens(ch))
    }

    pub(super) fn ordinary(&mut self, ch: char) -> Result<(), Rejected> {
        if self.opens(ch) {
            // An opener in the input stream but absent at the actual
            // insertion point cannot safely be reinterpreted as text.
            return Err(Rejected);
        }
        self.0.retain_mut(|p| {
            p.ordinary(ch);
            *p != Prefix::default()
        });
        // Converging matches must not grow the list when repeatedly
        // alternating targets. There are only two short ASCII markers.
        for i in (1..self.0.len()).rev() {
            if self.0[..i].contains(&self.0[i]) {
                self.0.swap_remove(i);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct PublicStream {
    raw: Pending,
    normalized: Pending,
    filter: Normalizer,
}

impl PublicStream {
    /// A modal, completion or deferred paste may consume some of the
    /// keystrokes. Also follow the input stream across those transitions.
    pub(crate) fn opens(&mut self, before: &str, text: &str) -> bool {
        fn advance(pending: &mut Pending, before: &str, chars: impl Iterator<Item = char>) -> bool {
            pending.observe(Prefix::at_cursor(before));
            let mut fragment = Prefix::default();
            for ch in chars {
                if fragment.opens(ch) || pending.ordinary(ch).is_err() {
                    return true;
                }
                fragment.ordinary(ch);
            }
            pending.observe(fragment);
            false
        }
        advance(&mut self.raw, before, text.chars())
            || advance(
                &mut self.normalized,
                before,
                text.chars().filter_map(|ch| self.filter.next_char(ch)),
            )
    }
}

/// A remote file upload starts before the UI can check the result. Take
/// just the marker state and bounded public suffix across the await.
pub(crate) struct Boundary {
    prefix: Prefix,
    suffix: String,
}

impl Boundary {
    pub(crate) fn at(editor: &crate::editor::Editor) -> Self {
        let range = editor
            .selection()
            .unwrap_or(editor.cursor()..editor.cursor());
        Self {
            prefix: Prefix::at_cursor(&editor.text()[..range.start]),
            suffix: editor.text()[range.end..]
                .chars()
                .take(COMMAND.len() + 1)
                .collect(),
        }
    }

    pub(crate) fn rejects(&self, text: &str) -> bool {
        scan(self.prefix, text.chars(), &self.suffix, false)
            || scan(
                self.prefix,
                normalized_characters(text),
                &self.suffix,
                false,
            )
    }
}
