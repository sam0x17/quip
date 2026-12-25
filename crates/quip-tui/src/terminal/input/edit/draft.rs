//! Bind private slots to exact edits in a single terminal draft. Labels
//! are ordinary public text. Never recover bindings by scanning that text.

use super::{
    COMMAND, Edit, MARKER, Part, Prefix, Rejected, Syntax,
    slots::{Piece, Projection, SlotId, SlotKey, Slots},
};
use crate::editor::{Editor, MAX_INPUT_BYTES, normalize};
use std::{ops::Range, time::Instant};
use unicode_segmentation::GraphemeCursor;

struct Reference {
    span: Range<usize>,
    label: String,
    key: SlotKey,
}

/// An editor clone retains its public revision but has a new identity.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    edit: u64,
    editor: u64,
    count: usize,
}

impl Revision {
    fn for_editor(editor: &Editor, count: usize) -> Option<Self> {
        (count != 0).then_some(Self {
            edit: editor.revision,
            editor: editor.identity(),
            count,
        })
    }
}

/// A snapshot for display and revalidation only. No slot key or value.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    slot: SlotId,
    revision: Revision,
    span: Range<usize>,
    cursor: usize,
    label: String,
}

impl Candidate {
    pub(crate) fn label(&self) -> &str {
        &self.label
    }
}

/// Owning fixture. The App uses Bindings directly with its existing editor.
#[cfg(test)]
pub(super) struct Draft {
    editor: Editor,
    bindings: Bindings,
}

#[cfg(test)]
impl Draft {
    pub(super) fn new(editor: Editor) -> Self {
        Self {
            editor,
            bindings: Bindings::new(),
        }
    }

    pub(super) fn editor(&self) -> &Editor {
        &self.editor
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.bindings.expire(now);
    }

    pub(super) fn invalidate(&mut self) {
        self.bindings.invalidate();
    }

    pub(super) fn apply(&mut self, edit: Edit, expires: Instant) -> Result<(), Rejected> {
        self.bindings.apply(&mut self.editor, edit, expires)
    }

    pub(super) fn erase_reference(&mut self, backspace: bool) -> Result<bool, Rejected> {
        self.bindings.erase_reference(&mut self.editor, backspace)
    }
}

/// Belongs to one composer generation. Invalidate before replacing the
/// draft, recalling history, restoring undo or changing the owner.
pub(super) struct Bindings {
    slots: Box<Slots>,
    refs: Vec<Reference>,
    // Only a successful edit may advance the revision or change how
    // many atoms are required. Moving the caret does neither.
    authorized: Option<Revision>,
}

impl Bindings {
    pub(super) fn new() -> Self {
        Self::with_slots(Slots::new())
    }

    pub(super) fn with_slots(slots: Slots) -> Self {
        Self {
            slots: Box::new(slots),
            refs: Vec::new(),
            authorized: None,
        }
    }

    #[cfg(test)]
    pub(super) fn single(mut self) -> Result<(Slots, SlotKey), Rejected> {
        self.sweep(Instant::now())?;
        let r = self.refs.pop().ok_or(Rejected)?;
        if !self.refs.is_empty() {
            return Err(Rejected);
        }
        Ok((*self.slots, r.key))
    }

    /// Transfer exactly this draft's original keys in display order.
    /// Previously published slots travel with their table, without keys.
    pub(super) fn submit(mut self, editor: &Editor) -> Result<(Slots, Vec<SlotKey>), Rejected> {
        self.check_editor(editor)?;
        if self.refs.is_empty() {
            return Err(Rejected);
        }
        let keys = self.refs.into_iter().map(|r| r.key).collect();
        Ok((*self.slots, keys))
    }

    #[cfg(test)]
    pub(super) fn labels(&self) -> Vec<String> {
        self.refs.iter().map(|r| r.label.clone()).collect()
    }

    pub(super) fn choices(&self, editor: &Editor) -> Vec<Candidate> {
        let Some(revision) = self.authorized else {
            return Vec::new();
        };
        if editor.selection().is_some()
            || editor.queued.is_some()
            || self.interior(editor.cursor()).is_some()
            || !self.matches_editor(editor)
        {
            return Vec::new();
        }
        let now = Instant::now();
        self.refs
            .iter()
            .map(|r| {
                Some(Candidate {
                    slot: self.slots.draft_id(&r.key, &r.label, now)?,
                    revision,
                    span: r.span.clone(),
                    cursor: editor.cursor(),
                    label: r.label.clone(),
                })
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn transfer(
        &mut self,
        editor: &mut Editor,
        choice: &Candidate,
        destination: &mut Slots,
    ) -> Result<SlotKey, Rejected> {
        let index = self
            .choices(editor)
            .iter()
            .position(|c| c == choice)
            .ok_or(Rejected)?;
        let target = &choice.span;
        let mut next = editor.clone();
        project_edit(&mut next, target, "", &[], &self.refs)?;
        // Preserve the caret relative to untouched text. A deletion
        // between graphemes can join them into one (e.g. a flag).
        let cursor = if choice.cursor >= target.end {
            choice.cursor - target.len()
        } else {
            choice.cursor
        };
        if !boundary(next.text(), target.start) || !boundary(next.text(), cursor) {
            return Err(Rejected);
        }
        next.select(cursor, cursor);
        next.clear_selection();

        // Recheck every deadline after staging the public edit. No
        // fallible work remains once the selected allocation moves.
        self.sweep(Instant::now())?;
        let key = destination.adopt_one(
            &mut self.slots,
            &self.refs[index].key,
            choice.label(),
            &choice.slot,
        )?;
        self.shift_references(target, 0);
        self.authorized = Revision::for_editor(&next, self.refs.len());
        *editor = next;
        Ok(key)
    }

    pub(super) fn has_references(&self) -> bool {
        !self.refs.is_empty()
    }

    pub(super) fn next_expiry(&self) -> Option<Instant> {
        self.slots.next_expiry()
    }

    pub(super) fn spans(&self) -> Vec<Range<usize>> {
        self.refs.iter().map(|r| r.span.clone()).collect()
    }

    /// A selection may still be highlighted. A copied draft, an expired
    /// group or a label restored by undo must look like ordinary text.
    pub(super) fn decorations(&self, editor: &Editor) -> Vec<(Range<usize>, Syntax)> {
        if self.refs.is_empty() || !self.matches_editor(editor) {
            return Vec::new();
        }
        let now = Instant::now();
        self.refs
            .iter()
            .map(|r| {
                let syntax = self.slots.draft_syntax(&r.key, &r.label, now)?;
                Some((r.span.clone(), syntax))
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }

    pub(super) fn expire(&mut self, now: Instant) {
        let _ = self.sweep(now);
    }

    fn sweep(&mut self, now: Instant) -> Result<(), Rejected> {
        self.slots.expire(now);
        if self.refs.iter().all(|r| self.slots.matches(&r.key)) {
            return Ok(());
        }
        // Never turn a partially expired draft into a valid submission
        // of the surviving keys. Leave unrelated published slots alone.
        for r in self.refs.drain(..) {
            self.slots.revoke(&r.key);
        }
        self.authorized = None;
        Err(Rejected)
    }

    pub(super) fn invalidate(&mut self) {
        self.slots.clear();
        self.refs.clear();
        self.authorized = None;
    }

    fn interior(&self, at: usize) -> Option<&Range<usize>> {
        self.refs
            .iter()
            .map(|r| &r.span)
            .find(|span| span.start < at && at < span.end)
    }

    /// Move past an entire reference in the direction of travel. A drag
    /// includes every touched reference and keeps its moving end.
    pub(super) fn snap(&self, editor: &mut Editor, previous: usize) {
        let cursor = editor.cursor();
        if let Some(selection) = editor.selection() {
            let start = self
                .interior(selection.start)
                .map_or(selection.start, |r| r.start);
            let end = self
                .interior(selection.end)
                .map_or(selection.end, |r| r.end);
            if start != selection.start || end != selection.end {
                if cursor == selection.start {
                    editor.select(end, start);
                } else {
                    editor.select(start, end);
                }
            }
        } else if let Some(span) = self.interior(cursor) {
            let at = if cursor < previous {
                span.start
            } else {
                span.end
            };
            editor.select(at, at);
        }
    }

    fn matches_editor(&self, editor: &Editor) -> bool {
        self.authorized == Revision::for_editor(editor, self.refs.len())
            && self
                .refs
                .windows(2)
                .all(|pair| pair[0].span.end <= pair[1].span.start)
            && self.refs.iter().all(|r| {
                !r.span.is_empty()
                    && editor.text().get(r.span.clone()) == Some(r.label.as_str())
                    && boundary(editor.text(), r.span.start)
                    && boundary(editor.text(), r.span.end)
            })
    }

    /// Never relocate a binding by looking for another copy of its label.
    fn check_editor(&mut self, editor: &Editor) -> Result<(), Rejected> {
        if !self.matches_editor(editor) {
            self.invalidate();
            return Err(Rejected);
        }
        self.sweep(Instant::now())
    }

    /// A selection may cover an entire label. A partial overwrite must
    /// neither truncate it nor take the remainder as a new reference.
    pub(super) fn apply(
        &mut self,
        editor: &mut Editor,
        edit: Edit,
        expires: Instant,
    ) -> Result<(), Rejected> {
        self.check_editor(editor)?;
        if edit.parts.is_empty() {
            return Err(Rejected);
        }
        let mut target = editor
            .selection()
            .unwrap_or(editor.cursor()..editor.cursor());
        let before = target.start;
        target.start = before.checked_sub(edit.remove_before).ok_or(Rejected)?;
        if edit.remove_before != 0 {
            let marker = match edit.parts.first() {
                Some(Part::Value(Syntax::Command, _)) => COMMAND,
                Some(Part::Value(_, _)) => MARKER,
                _ => return Err(Rejected),
            };
            if marker.get(..edit.remove_before).ok_or(Rejected)?
                != editor.text().get(target.start..before).ok_or(Rejected)?
            {
                return Err(Rejected);
            }
        }
        self.replace(editor, target, edit, expires)
    }

    fn replace(
        &mut self,
        editor: &mut Editor,
        target: Range<usize>,
        edit: Edit,
        expires: Instant,
    ) -> Result<(), Rejected> {
        let deleting = edit.parts.is_empty();
        let mut retired = Vec::new();
        for r in &self.refs {
            if target.start < r.span.end && target.end > r.span.start {
                if target.start > r.span.start || target.end < r.span.end {
                    return Err(Rejected);
                }
                retired.push(&r.key);
            }
        }

        // Stage only the public projection, including normalization and
        // the editor's own selection, size, undo and cursor rules.
        let mut next = editor.clone();
        let mut spans = Vec::new();
        let mut inserted_len = 0;
        let added = self.slots.insert(edit, &retired, expires, |projection| {
            let text = project(projection, &target, &mut spans)?;
            if !deleting && text.is_empty() {
                return Err(Rejected);
            }
            inserted_len = text.len();
            project_edit(&mut next, &target, &text, &spans, &self.refs)
        })?;

        let count = self.refs.len() - retired.len() + added.keys.len();
        self.shift_references(&target, inserted_len);
        let labels = added
            .projection
            .parts
            .into_iter()
            .filter_map(|part| match part {
                Piece::Reference(label) => Some(label),
                Piece::Text(_) => None,
            });
        self.refs.extend(
            spans
                .into_iter()
                .zip(labels)
                .zip(added.keys)
                .map(|((span, label), key)| Reference { span, label, key }),
        );
        self.refs.sort_unstable_by_key(|r| r.span.start);
        self.authorized = Revision::for_editor(&next, count);
        self.check_editor(&next)?;
        *editor = next;
        Ok(())
    }

    fn shift_references(&mut self, target: &Range<usize>, inserted_len: usize) {
        self.refs.retain_mut(|r| {
            if let Some(span) = shifted(&r.span, target, inserted_len) {
                r.span = span;
                true
            } else {
                false
            }
        });
    }

    /// Handle deletion while any bindings exist, including an ordinary
    /// grapheme that shifts later references. A selection must encompass
    /// each label it touches. Undo can restore only inert text.
    pub(super) fn erase_reference(
        &mut self,
        editor: &mut Editor,
        backspace: bool,
    ) -> Result<bool, Rejected> {
        self.check_editor(editor)?;
        if !self.has_references() {
            return Ok(false);
        }
        let cursor = editor.cursor();
        let target = if let Some(selection) = editor.selection() {
            selection
        } else if let Some(r) = self
            .refs
            .iter()
            .find(|r| cursor == if backspace { r.span.end } else { r.span.start })
        {
            r.span.clone()
        } else {
            let text = editor.text();
            let mut at = GraphemeCursor::new(cursor, text.len(), true);
            let other = if backspace {
                at.prev_boundary(text, 0)
            } else {
                at.next_boundary(text, 0)
            }
            .map_err(|_| Rejected)?;
            let Some(other) = other else { return Ok(false) };
            cursor.min(other)..cursor.max(other)
        };
        let deletion = Edit {
            remove_before: 0,
            parts: Vec::new(),
        };
        self.replace(editor, target, deletion, Instant::now())?;
        Ok(true)
    }
}

fn boundary(text: &str, at: usize) -> bool {
    GraphemeCursor::new(at, text.len(), true)
        .is_boundary(text, 0)
        .unwrap_or(false)
}

/// Stage public bytes and check both joins for every edit, including
/// removal of a single value for review.
fn project_edit(
    next: &mut Editor,
    target: &Range<usize>,
    text: &str,
    added: &[Range<usize>],
    refs: &[Reference],
) -> Result<(), Rejected> {
    let mut prefix = Prefix::at_cursor(&next.text()[..target.start]);
    for ch in text.chars() {
        if prefix.opens_literal(ch) || (prefix.command() && ch.is_whitespace()) {
            return Err(Rejected);
        }
        prefix.ordinary(ch);
    }
    prefix.check_join(&next.text()[target.end..])?;
    next.select(target.start, target.end);
    if next.selection().unwrap_or(next.cursor()..next.cursor()) != *target {
        return Err(Rejected);
    }
    if text.is_empty() {
        next.backspace();
    } else {
        next.insert(text).map_err(|_| Rejected)?;
    }
    for span in added.iter().cloned().chain(
        refs.iter()
            .filter_map(|r| shifted(&r.span, target, text.len())),
    ) {
        if !boundary(next.text(), span.start) || !boundary(next.text(), span.end) {
            return Err(Rejected);
        }
    }
    Ok(())
}

fn shifted(span: &Range<usize>, target: &Range<usize>, len: usize) -> Option<Range<usize>> {
    if span.end <= target.start {
        Some(span.clone())
    } else if span.start >= target.end {
        let offset = |n: usize| n - target.len() + len;
        Some(offset(span.start)..offset(span.end))
    } else {
        None
    }
}

fn project(
    projection: &Projection,
    target: &Range<usize>,
    spans: &mut Vec<Range<usize>>,
) -> Result<String, Rejected> {
    let mut text = String::new();
    for part in &projection.parts {
        match part {
            Piece::Text(s) => text.push_str(&normalize(s, MAX_INPUT_BYTES).map_err(|_| Rejected)?),
            Piece::Reference(label) => {
                let start = target.start + text.len();
                text.push_str(label);
                spans.push(start..start + label.len());
            }
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests;
