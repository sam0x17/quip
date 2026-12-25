//! A single native submission owns the editor's verified projection and
//! the original draft allocations until it is consumed or cancelled.
use super::{Reference, Rejected, SlotKey, Slots, now};
use crate::{editor::Editor, terminal::input::Field};
use quip_runtime::Client;
use quip_types::secret_use::{NativeBatch, NativeEntry};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

mod confirmation;
pub(super) use confirmation::{Confirmation, Screen};

struct Window {
    expires: Instant,
    changed: CancellationToken,
}

impl Window {
    fn active(&self) -> bool {
        !self.changed.is_cancelled() && now() < self.expires
    }
}

pub(super) struct Submission {
    batch: NativeBatch,
    text: String,
    slots: Slots,
    keys: Vec<SlotKey>,
    window: Window,
}

impl Submission {
    fn from_draft(
        mut batch: NativeBatch,
        field: Field,
        editor: &Editor,
        window: Window,
    ) -> Result<Self, Rejected> {
        if !batch.entries.is_empty() || field.choices(editor).is_empty() {
            return Err(Rejected);
        }
        // Submit validates these exact spans, the revision and the editor
        // identity. Never find a key by searching the public text.
        let spans = field.spans();
        let (slots, keys) = field.submit(editor)?;
        if keys.len() != spans.len() {
            return Err(Rejected);
        }
        let text = editor.text().to_owned();
        for (key, span) in keys.iter().zip(spans) {
            let offset = span.start.try_into().map_err(|_| Rejected)?;
            let label = text.get(span).ok_or(Rejected)?;
            let slot = slots.draft_slot(key, label, now()).ok_or(Rejected)?;
            batch.entries.push(NativeEntry {
                reference: Reference::try_from(label.to_owned()).map_err(|_| Rejected)?,
                offset,
                length: slot
                    .value
                    .as_bytes()
                    .len()
                    .try_into()
                    .map_err(|_| Rejected)?,
            });
        }
        Self::checked(batch, text, slots, keys, window)
    }

    fn without_bodies(batch: NativeBatch, text: String, window: Window) -> Result<Self, Rejected> {
        Self::checked(batch, text, Slots::new(), Vec::new(), window)
    }

    fn checked(
        batch: NativeBatch,
        text: String,
        slots: Slots,
        keys: Vec<SlotKey>,
        window: Window,
    ) -> Result<Self, Rejected> {
        // Reject duplicate occurrences and invalid offsets before staging.
        if batch.entries.len() != keys.len()
            || batch.request(text.clone()).is_none()
            || !window.active()
        {
            return Err(Rejected);
        }
        Ok(Self {
            batch,
            text,
            slots,
            keys,
            window,
        })
    }

    pub(super) fn batch(&self) -> &NativeBatch {
        &self.batch
    }

    fn bodies(&self) -> impl Iterator<Item = Result<&[u8], Rejected>> {
        self.keys
            .iter()
            .zip(&self.batch.entries)
            .map(move |(key, entry)| {
                let slot = self
                    .slots
                    .draft_slot(key, entry.reference.label(), now())
                    .ok_or(Rejected)?;
                Ok(slot.value.as_bytes())
            })
    }

    async fn permit(&self, check: impl Future<Output = bool>) -> bool {
        // Either the receive reply or the previous write can suspend.
        // A single lost slot invalidates the entire ordered group.
        check.await && self.window.active() && self.bodies().all(|body| body.is_ok())
    }

    pub(super) async fn stage<F: Future<Output = bool> + Send>(
        self,
        socket: &mut Client,
        mut check: impl FnMut() -> F,
    ) -> Result<Self, Rejected> {
        if !self.window.active() {
            return Err(Rejected);
        }
        let values = self.bodies().collect::<Result<Vec<_>, _>>()?;
        socket
            .stage_native(&self.batch, &values, || self.permit(check()))
            .await
            .map_err(|_| Rejected)?;
        Ok(self)
    }

    pub(super) fn finish(self) -> Result<(NativeBatch, String), Rejected> {
        // Check again after acknowledgement and the final foreground probe,
        // then wipe the local buffers before the public submission.
        if !self.window.active() || self.bodies().any(|body| body.is_err()) {
            return Err(Rejected);
        }
        Ok((self.batch, self.text))
    }
}

#[cfg(test)]
pub(super) async fn read_edit(
    input: &mut crate::terminal::input::Input,
    field: &mut Field,
    editor: &mut Editor,
    expires: Instant,
) -> Result<(), Rejected> {
    use crate::{keymap::Keymap, terminal::input::Reading};
    let keys = Keymap::test_bindings(&[]);
    tokio::time::timeout(super::CLAIM_TIME, async {
        let Reading::Redraw = input
            .next(1, true, editor, &keys)
            .await
            .map_err(|_| Rejected)?
        else {
            return Err(Rejected);
        };
        let Reading::Edit(edit) = input
            .next(1, true, editor, &keys)
            .await
            .map_err(|_| Rejected)?
        else {
            return Err(Rejected);
        };
        field.apply(editor, edit, expires)?;
        input
            .displayed(1, true, editor, &keys)
            .map_err(|_| Rejected)
    })
    .await
    .map_err(|_| Rejected)?
}

#[cfg(test)]
mod tests {
    use super::super::REVIEW_TIME;
    use super::*;
    use crate::terminal::input::{Input, pair};
    use quip_types::{BranchId, CommandId, NodeId, RunId, SessionId};
    use rustix::io::write;

    fn window() -> Window {
        Window {
            expires: now() + REVIEW_TIME + REVIEW_TIME,
            changed: CancellationToken::new(),
        }
    }

    pub(super) fn batch() -> NativeBatch {
        NativeBatch {
            attachment: CommandId::new(),
            batch: CommandId::new(),
            command: CommandId::new(),
            run: RunId::new(),
            root: SessionId::new(),
            branch: BranchId::new(),
            revision: 0,
            prompt: NodeId::new(),
            entries: Vec::new(),
        }
    }

    async fn prepend(field: &mut Field, editor: &mut Editor, text: &str, end: Instant) {
        editor.select(0, 0);
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let paste = format!("\x1b[200~{text}\x1b[201~");
        assert_eq!(write(&writer, paste.as_bytes()).unwrap(), paste.len());
        read_edit(&mut input, field, editor, end).await.unwrap();
    }

    async fn draft() -> (Field, Editor) {
        let mut field = Field::default();
        let mut editor = Editor::new();
        let end = now() + REVIEW_TIME;
        prepend(&mut field, &mut editor, "secret`last`.", end).await;
        prepend(
            &mut field,
            &mut editor,
            "☁ secret```one\ntwo\n``` then ",
            end + REVIEW_TIME,
        )
        .await;
        (field, editor)
    }

    #[tokio::test]
    async fn keeps_verified_public_bytes_and_original_bodies_in_display_order() {
        let (field, mut editor) = draft().await;
        let labels = field.labels();
        let original = editor.text().to_owned();
        let turn = Submission::from_draft(batch(), field, &editor, window()).unwrap();
        editor.set_text("changed").unwrap();
        let entries = &turn.batch.entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].offset as usize, "☁ ".len());
        assert_eq!(
            entries[1].offset as usize,
            "☁ ".len() + labels[0].len() + " then ".len()
        );
        assert_eq!(entries[0].reference.label(), labels[0]);
        assert_eq!(entries[1].reference.label(), labels[1]);
        let bodies = turn.bodies().collect::<Result<Vec<_>, _>>().unwrap();
        assert!(bodies[0] == b"one\ntwo\n" && bodies[1] == b"last");
        let (batch, text) = turn.finish().unwrap();
        assert_eq!(text, original);
        assert!(Submission::without_bodies(batch, text, window()).is_err());
    }

    #[tokio::test]
    async fn copied_restored_and_ambiguous_projections_cannot_stage() {
        let (field, editor) = draft().await;
        assert!(Submission::from_draft(batch(), field, &editor.clone(), window()).is_err());
        assert!(Submission::from_draft(batch(), Field::default(), &editor, window()).is_err());
        let (field, mut restored) = draft().await;
        let text = restored.text().to_owned();
        restored.set_text(&text).unwrap();
        assert!(Submission::from_draft(batch(), field, &restored, window()).is_err());
        let (mut field, mut editor) = draft().await;
        let labels = field.labels();
        field.insert(&mut editor, &labels[0]).unwrap();
        assert!(Submission::from_draft(batch(), field, &editor, window()).is_err());
    }

    #[tokio::test]
    async fn expiry_during_a_later_body_check_invalidates_the_whole_group() {
        let (field, editor) = draft().await;
        let turn = Submission::from_draft(batch(), field, &editor, window()).unwrap();
        tokio::time::pause();
        assert!(turn.permit(async { true }).await);
        let allowed = turn
            .permit(async {
                tokio::time::advance(REVIEW_TIME).await;
                true
            })
            .await;
        assert!(!allowed);
        assert!(turn.bodies().next().unwrap().is_ok());
        assert!(turn.finish().is_err());
    }

    #[tokio::test]
    async fn revocation_during_a_probe_or_after_staging_blocks_submission() {
        for index in 0..2 {
            let (field, editor) = draft().await;
            let turn = Submission::from_draft(batch(), field, &editor, window()).unwrap();
            assert!(!turn.permit(async { false }).await);
            let token = turn.keys[index].identity.upgrade().unwrap();
            let allowed = turn
                .permit(async {
                    tokio::task::yield_now().await;
                    token.cancel();
                    true
                })
                .await;
            assert!(!allowed);
            assert!(turn.finish().is_err());
        }
    }
}
