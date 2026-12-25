//! The App receives ordinary events, opaque edits and a display state.
//! Only this boundary and the terminal owner handle a sealed value.
pub(crate) use super::draft::Candidate;
use super::{
    Edit, Feedback, Part, Rejected, Syntax,
    draft::Bindings,
    entry::{Delivery, Owner, Target},
    slots::{SlotKey, Slots},
};
use crate::{editor::Editor, keymap::Keymap, terminal::readiness::reader::Reader};
use crossterm::event::Event;
use std::{
    io,
    ops::Range,
    os::fd::AsFd,
    sync::{Arc, Weak},
    time::Instant,
};

#[derive(PartialEq, Eq)]
struct Position {
    editor: u64,
    revision: u64,
    cursor: usize,
    selection: Option<Range<usize>>,
}

impl Position {
    fn at(editor: &Editor) -> Self {
        Self {
            editor: editor.identity(),
            revision: editor.revision,
            cursor: editor.cursor(),
            selection: editor.selection(),
        }
    }
}

pub(crate) struct Sealed(Edit, Weak<()>, Position);

pub(crate) enum Reading {
    Event(Event),
    Insert(String),
    Edit(Sealed),
    Redraw,
    Blocked,
}

// None denotes a plain draft. Keep a spent origin after expiry so a
// retired protected prompt cannot silently turn into a reuse request.
pub(crate) struct Field(Bindings, Option<Weak<()>>);

impl Default for Field {
    fn default() -> Self {
        Self(Bindings::new(), None)
    }
}

impl Field {
    #[cfg(test)]
    pub(super) fn with_slots(slots: Slots) -> Self {
        Self(Bindings::with_slots(slots), None)
    }

    pub(super) fn submit(self, editor: &Editor) -> Result<(Slots, Vec<SlotKey>), Rejected> {
        self.0.submit(editor)
    }

    #[cfg(test)]
    pub(crate) fn labels(&self) -> Vec<String> {
        self.0.labels()
    }

    pub(crate) fn choices(&self, editor: &Editor) -> Vec<Candidate> {
        self.0.choices(editor)
    }

    #[cfg(test)]
    pub(super) fn transfer(
        &mut self,
        editor: &mut Editor,
        choice: &Candidate,
        destination: &mut Slots,
    ) -> Result<SlotKey, Rejected> {
        self.0.transfer(editor, choice, destination)
    }

    pub(crate) fn apply(
        &mut self,
        editor: &mut Editor,
        edit: Sealed,
        expires: Instant,
    ) -> Result<(), Rejected> {
        // Mixed origins may never become eligible for native submission.
        let original = edit.2 == Position::at(editor)
            && (!self.live() || self.1.as_ref().is_some_and(|source| source.ptr_eq(&edit.1)));
        self.0.apply(editor, edit.0, expires)?;
        self.1 = Some(if original { edit.1 } else { Weak::new() });
        Ok(())
    }

    // Only an intentional edit that removes the final live reference can
    // return the field to plain text. A failed edit may itself expire the
    // bindings, so keep the spent origin on every error.
    fn public_edit<T>(
        &mut self,
        edit: impl FnOnce(&mut Bindings) -> Result<T, Rejected>,
    ) -> Result<T, Rejected> {
        let was_live = self.live() && matches!(&self.1, Some(origin) if origin.strong_count() > 0);
        let result = edit(&mut self.0)?;
        if was_live && !self.live() {
            self.1 = None;
        }
        Ok(result)
    }

    pub(crate) fn insert(&mut self, editor: &mut Editor, text: &str) -> Result<(), Rejected> {
        let edit = Edit {
            remove_before: 0,
            parts: vec![Part::Text(text.to_owned())],
        };
        self.public_edit(|bindings| bindings.apply(editor, edit, Instant::now()))
    }

    pub(crate) fn erase(&mut self, editor: &mut Editor, backward: bool) -> Result<bool, Rejected> {
        self.public_edit(|bindings| bindings.erase_reference(editor, backward))
    }

    pub(crate) fn snap(&self, editor: &mut Editor, previous: usize) {
        self.0.snap(editor, previous);
    }

    pub(crate) fn spans(&self) -> Vec<Range<usize>> {
        self.0.spans()
    }

    pub(crate) fn decorations(&self, editor: &Editor) -> Vec<(Range<usize>, Syntax)> {
        self.0.decorations(editor)
    }

    pub(crate) fn live(&self) -> bool {
        self.0.has_references()
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        self.0.expire(now);
    }

    pub(crate) fn next_expiry(&self) -> Option<Instant> {
        self.0.next_expiry()
    }

    pub(crate) fn invalidate(&mut self) {
        self.0.invalidate();
        if self.1.is_some() {
            self.1 = Some(Weak::new());
        }
    }
}

pub(crate) struct Input {
    owner: Owner,
    empty: Editor,
    source: Arc<()>,
    target: Option<(u64, bool)>,
    shown: Option<Position>,
}

impl Input {
    pub(crate) fn new(source: &impl AsFd) -> io::Result<Self> {
        Ok(Self {
            owner: Owner::new(Reader::open(source)?),
            empty: Editor::new(),
            source: Arc::new(()),
            target: None,
            shown: None,
        })
    }

    pub(crate) fn ready(&mut self) -> io::Result<bool> {
        self.owner.ready()
    }

    pub(crate) fn feedback(&self) -> Option<Feedback> {
        self.owner.feedback()
    }

    pub(crate) fn cancel(&mut self) {
        self.source = Arc::new(());
        self.shown = None;
        self.owner.cancel();
    }

    fn retarget(&mut self, generation: u64, available: bool) {
        let target = (generation, available);
        if self.target != Some(target) {
            self.target = Some(target);
            self.source = Arc::new(());
            self.shown = None;
        }
    }

    pub(super) fn origin(&self) -> Weak<()> {
        Arc::downgrade(&self.source)
    }

    pub(super) fn displayed_field(&self, field: &Field, editor: &Editor) -> bool {
        self.shown.as_ref() == Some(&Position::at(editor))
            && match &field.1 {
                None => !field.live(),
                Some(source) => field.live() && source.ptr_eq(&self.origin()),
            }
    }

    pub(crate) fn idle(&mut self) -> io::Result<bool> {
        self.owner.idle()
    }

    pub(crate) fn can_decline(&mut self) -> io::Result<bool> {
        self.owner.can_decline()
    }

    pub(crate) fn needs_redraw(&self) -> bool {
        self.owner.needs_redraw()
    }

    pub(crate) fn discard_drained(&mut self) -> io::Result<bool> {
        self.owner.discard_drained()
    }

    pub(crate) async fn wait_discard(&mut self) -> io::Result<bool> {
        self.owner.wait_discard().await
    }

    pub(crate) fn display_size(&self, output: &impl AsFd) -> io::Result<Option<(u16, u16)>> {
        self.owner.display_size(output)
    }

    pub(crate) fn display(&self, output: &impl AsFd, width: u16, height: u16) -> io::Result<()> {
        self.owner.display(output, width, height)
    }

    pub(super) async fn press(&mut self, expected: u8) -> io::Result<bool> {
        self.owner.press(expected).await
    }

    pub(super) async fn ask_choice(&mut self, key: u8) -> Result<bool, Rejected> {
        self.owner
            .choice(key, true)
            .await
            .map_err(|_| Rejected)?
            .ok_or(Rejected)
    }

    /// Only the caller holding the original, freshly painted empty
    /// editor can open this field. Consume the single sealed buffer here,
    /// before an edit, label or history entry can reach the composer.
    pub(super) async fn answer(&mut self, editor: &Editor) -> Result<super::Buffer, Rejected> {
        let Some((generation, true)) = self.target else {
            return Err(Rejected);
        };
        if self.shown.take().as_ref() != Some(&Position::at(editor))
            || !editor.is_empty()
            || editor.queued.is_some()
            || editor.selection().is_some()
        {
            return Err(Rejected);
        }
        // The active private field has no remappable commands.
        let keys = Keymap::defaults(Default::default());
        let target = Target {
            generation,
            available: true,
            editor,
            keys: &keys,
        };
        self.owner.begin_answer(target)?;
        loop {
            match self.owner.next(target).await.map_err(|_| Rejected)? {
                Delivery::Redraw
                    if self.feedback() == Some(Feedback::Capturing(Syntax::Command)) =>
                {
                    // The fixed mask never changes. In particular, a
                    // paste must drain before a separate Enter can seal.
                    self.owner.displayed(target).map_err(|_| Rejected)?;
                }
                Delivery::Edit(mut edit) if edit.remove_before == 0 && edit.parts.len() == 1 => {
                    let Some(Part::Value(Syntax::Command, value)) = edit.parts.pop() else {
                        return Err(Rejected);
                    };
                    self.owner.displayed(target).map_err(|_| Rejected)?;
                    if value.is_empty() || !self.idle().unwrap_or(false) {
                        return Err(Rejected);
                    }
                    return Ok(value);
                }
                _ => return Err(Rejected),
            }
        }
    }

    pub(crate) fn displayed(
        &mut self,
        generation: u64,
        available: bool,
        editor: &Editor,
        keys: &Keymap,
    ) -> io::Result<()> {
        self.retarget(generation, available);
        self.shown = None;
        let visible = available && self.feedback().is_none();
        let editor = if self.feedback().is_some_and(Feedback::blocked) {
            &self.empty
        } else {
            editor
        };
        self.owner.displayed(Target {
            generation,
            available,
            editor,
            keys,
        })?;
        self.shown = visible.then(|| Position::at(editor));
        Ok(())
    }

    pub(crate) fn bind(
        &mut self,
        generation: u64,
        available: bool,
        editor: &Editor,
        keys: &Keymap,
    ) -> io::Result<bool> {
        self.retarget(generation, available);
        self.owner.bind(Target {
            generation,
            available,
            editor,
            keys,
        })
    }

    pub(crate) async fn wait(&mut self) -> io::Result<()> {
        self.owner.wait().await
    }

    pub(crate) async fn next(
        &mut self,
        generation: u64,
        available: bool,
        editor: &Editor,
        keys: &Keymap,
    ) -> io::Result<Reading> {
        self.retarget(generation, available);
        let shown = self.shown.take();
        let editor = if self.feedback().is_some_and(Feedback::blocked) {
            &self.empty
        } else {
            editor
        };
        Ok(
            match self
                .owner
                .next(Target {
                    generation,
                    available,
                    editor,
                    keys,
                })
                .await?
            {
                Delivery::Event(event) => {
                    if let Event::Key(key) = &event
                        && key.kind == crossterm::event::KeyEventKind::Press
                        && keys.matches(crate::keymap::Action::TuiInputSubmit, key)
                        && available
                        && shown.as_ref() == Some(&Position::at(editor))
                    {
                        self.shown = shown;
                    }
                    Reading::Event(event)
                }
                Delivery::Insert(text) => Reading::Insert(text),
                Delivery::Edit(edit) => {
                    Reading::Edit(Sealed(edit, self.origin(), Position::at(editor)))
                }
                Delivery::Redraw => Reading::Redraw,
                Delivery::Blocked => Reading::Blocked,
            },
        )
    }
}

#[test]
fn only_the_original_field_can_submit_its_labels() {
    let mut field = Field::default();
    let mut editor = Editor::new();
    let mut tx = super::Transaction::new("", true);
    tx.feed("secret`synthetic`").unwrap();
    let edit = Sealed(tx.finish("").unwrap(), Weak::new(), Position::at(&editor));
    field
        .apply(
            &mut editor,
            edit,
            Instant::now() + std::time::Duration::from_secs(120),
        )
        .unwrap();
    let label = editor.text().to_owned();
    editor.select(0, 0);
    field.insert(&mut editor, "public ").unwrap();
    assert_eq!(field.labels(), [label]);
    let mut copy = Field::default();
    let mut restored = Editor::new();
    copy.insert(&mut restored, editor.text()).unwrap();
    assert!(copy.labels().is_empty());
    assert!(copy.submit(&restored).is_err());
    let (slots, keys) = field.submit(&editor).unwrap();
    assert_eq!(keys.len(), 1);
    assert!(slots.matches(&keys[0]));
}

#[cfg(test)]
#[tokio::test]
async fn a_plain_draft_requires_intentional_removal_of_the_last_live_reference() {
    use crate::terminal::input::pair;
    use std::time::Duration;
    let keys = Keymap::test_bindings(&[]);
    for (action, plain) in [
        ("backspace", true),
        ("delete", true),
        ("replace", true),
        ("expire", false),
        ("invalidate", false),
        ("retarget", false),
    ] {
        let (_writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let mut editor = Editor::new();
        let mut field = Field::default();
        let mut generation = 1;
        input.displayed(generation, true, &editor, &keys).unwrap();
        let mut tx = super::Transaction::new("", true);
        tx.feed("Check secret`one` and secret`two`.").unwrap();
        let edit = Sealed(
            tx.finish("").unwrap(),
            input.origin(),
            Position::at(&editor),
        );
        let end = Instant::now() + Duration::from_secs(120);
        field.apply(&mut editor, edit, end).unwrap();

        let first = field.spans()[0].clone();
        editor.select(first.start, first.end);
        assert!(field.erase(&mut editor, true).unwrap());
        assert_eq!(field.choices(&editor).len(), 1);
        input.displayed(generation, true, &editor, &keys).unwrap();
        assert!(input.displayed_field(&field, &editor));

        let last = field.spans()[0].clone();
        editor.select(last.start + 1, last.end);
        assert!(field.insert(&mut editor, "partial").is_err());
        assert!(field.live());
        if matches!(action, "backspace" | "delete") {
            let backward = action == "backspace";
            let at = if backward { last.end } else { last.start };
            editor.select(at, at);
            assert!(field.erase(&mut editor, backward).unwrap());
        } else {
            editor.select(last.start, last.end);
            match action {
                "expire" => field.expire(end),
                "invalidate" => field.invalidate(),
                "retarget" => {
                    generation += 1;
                    input.displayed(generation, true, &editor, &keys).unwrap();
                }
                "replace" => {}
                _ => unreachable!(),
            }
            field.insert(&mut editor, "text").unwrap();
        }
        assert!(!field.live() && field.next_expiry().is_none());
        assert!(!editor.text().contains("{{SECRET_ID="));
        assert!(!input.displayed_field(&field, &editor));
        input.displayed(generation, true, &editor, &keys).unwrap();
        assert_eq!(input.displayed_field(&field, &editor), plain, "{action}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn only_submit_can_retain_the_same_displayed_editor_for_confirmation() {
    use crate::terminal::input::pair;
    use rustix::io::write;
    use std::time::Duration;
    let keys = Keymap::test_bindings(&[]);
    for (key, generation, edited, allowed) in [
        (b'\r', 7, false, true),
        (b'\r', 7, true, false),
        (b'\r', 8, false, false),
        (b'x', 7, false, false),
    ] {
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let mut editor = Editor::new();
        editor.set_text("A public prompt").unwrap();
        input.displayed(7, true, &editor, &keys).unwrap();
        if edited {
            editor.set_text("Another prompt").unwrap();
            editor.set_text("A public prompt").unwrap();
        }
        assert_eq!(write(&writer, &[key]).unwrap(), 1);
        let event = tokio::time::timeout(
            Duration::from_secs(2),
            input.next(generation, true, &editor, &keys),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            event,
            Reading::Event(Event::Key(_)) | Reading::Blocked | Reading::Insert(_)
        ));
        assert_eq!(input.displayed_field(&Field::default(), &editor), allowed);
    }
}
