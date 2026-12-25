use super::super::super::{CLAIM_TIME, REVIEW_TIME};
use super::super::{read_edit, tests::batch};
use super::*;
use crate::{
    keymap::Keymap,
    terminal::input::{Feedback, pair},
};
use quip_types::CommandId;
use rustix::io::write;
use std::{num::NonZeroU64, os::fd::OwnedFd};
use tokio::time::timeout;

struct Fixture {
    input: Input,
    focus: Focus,
    owner: CancellationToken,
    field: Field,
    changed: CancellationToken,
}

impl Fixture {
    fn empty() -> (Self, OwnedFd, Editor) {
        let (writer, tty) = pair().unwrap();
        (
            Self {
                input: Input::new(&tty).unwrap(),
                field: Field::default(),
                focus: Focus::synthetic(),
                owner: CancellationToken::new(),
                changed: CancellationToken::new(),
            },
            writer,
            Editor::new(),
        )
    }

    async fn paste(suffix: &str) -> (Self, OwnedFd, Editor) {
        let (mut fixture, writer, mut editor) = Self::empty();
        let paste = format!("\x1b[200~A secret`fixture`.\x1b[201~{suffix}");
        assert_eq!(write(&writer, paste.as_bytes()).unwrap(), paste.len());
        read_edit(
            &mut fixture.input,
            &mut fixture.field,
            &mut editor,
            now() + REVIEW_TIME,
        )
        .await
        .unwrap();
        (fixture, writer, editor)
    }

    fn display(&mut self, editor: &Editor) {
        self.input
            .displayed(1, true, editor, &Keymap::test_bindings(&[]))
            .unwrap();
    }

    fn view(&self) -> View {
        View {
            width: 80,
            height: 24,
            changed: self.changed.clone(),
        }
    }

    async fn show(
        &mut self,
        editor: &Editor,
        retained: &[Reference],
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Confirmation<'_>, Rejected> {
        let view = self.view();
        Confirmation::present(
            Screen::fixture(&mut self.input, &mut self.focus, view),
            &self.owner,
            batch(),
            (!retained.is_empty()).then_some(retained),
            std::mem::take(&mut self.field),
            editor,
            draw,
        )
        .await
    }

    async fn arm(&mut self, editor: &Editor) -> Result<Confirmation<'_>, Rejected> {
        self.show(editor, &[], |_| Ok(())).await
    }

    fn rejected(&self) {
        assert!(!self.focus.verified());
        assert_eq!(self.input.feedback(), Some(Feedback::Blocked));
    }
}

const ALLOW: &[u8] = b"\x1b[97u";

#[tokio::test]
async fn a_new_press_on_the_original_reader_accepts_the_displayed_field() {
    let (mut fixture, writer, editor) = Fixture::paste("").await;
    let labels = fixture.field.labels();
    let prompt = fixture
        .show(&editor, &[], |rows| {
            let notice = rows.join("\n");
            assert!(
                notice.contains("Arbitrary commands") && notice.contains("send them elsewhere")
            );
            assert!(!notice.contains("fixture") && !notice.contains(editor.text()));
            assert!(rows.contains(&labels[0]));
            assert_eq!(
                rows.last().unwrap(),
                "Press a to allow this turn. Esc cancels."
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
    let (_, turn) = timeout(CLAIM_TIME, prompt.confirm(&editor))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn.batch().entries.len(), 1);
    assert_eq!(turn.batch().entries[0].offset, 2);
    assert!(turn.finish().unwrap().1 == editor.text());
    assert!(fixture.focus.verified() && fixture.input.idle().unwrap());
}

#[tokio::test]
async fn a_paste_suffix_or_partial_escape_cannot_confirm_the_draft() {
    for suffix in ["\x1b[97u", "\x1b[13u", "\x1b[", "x"] {
        let (mut fixture, _writer, editor) = Fixture::paste(suffix).await;
        timeout(CLAIM_TIME, fixture.input.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(fixture.arm(&editor).await.is_err());
        fixture.rejected();
    }
}

#[tokio::test]
async fn selection_changed_caret_and_restored_text_cannot_spend_a_press() {
    let (mut fixture, _writer, mut editor) = Fixture::paste("").await;
    editor.select(0, 1);
    assert!(fixture.arm(&editor).await.is_err());
    fixture.rejected();

    for restore in [false, true] {
        let (mut fixture, writer, mut editor) = Fixture::paste("").await;
        let prompt = fixture.arm(&editor).await.unwrap();
        if restore {
            let text = editor.text().to_owned();
            editor.set_text(&text).unwrap();
        } else {
            editor.select(0, 0);
        }
        assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
        assert!(prompt.confirm(&editor).await.is_err());
        fixture.rejected();
    }
}

#[tokio::test]
async fn focus_loss_repeat_and_trailing_input_retire_the_prompt() {
    for input in [
        "\x1b[O\x1b[I\x1b[97u",
        "\x1b[97;1:2u",
        "\x1b[97u!",
        "\r",
        "\x1b[13u",
        "\x1b[13;1:1u",
        "\x1b[13;1:2u",
        "\x1b[200~\x1b[97u\x1b[201~",
    ] {
        let (mut fixture, writer, editor) = Fixture::paste("").await;
        let prompt = fixture.arm(&editor).await.unwrap();
        assert_eq!(write(&writer, input.as_bytes()).unwrap(), input.len());
        assert!(
            timeout(CLAIM_TIME, prompt.confirm(&editor))
                .await
                .unwrap()
                .is_err()
        );
        fixture.rejected();
    }
    let (mut fixture, writer, editor) = Fixture::paste("").await;
    let prompt = fixture.arm(&editor).await.unwrap();
    prompt.guard.screen.focus.fail_probe();
    assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
    assert!(prompt.confirm(&editor).await.is_err());
    fixture.rejected();
}

#[tokio::test]
async fn primary_loss_revocation_and_dropping_the_prompt_fail_closed() {
    let (mut fixture, writer, editor) = Fixture::paste("").await;
    let owner = fixture.owner.clone();
    let prompt = fixture.arm(&editor).await.unwrap();
    assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
    owner.cancel();
    assert!(prompt.confirm(&editor).await.is_err());
    fixture.rejected();

    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    let mut prompt = fixture.arm(&editor).await.unwrap();
    prompt.field.invalidate();
    assert!(prompt.confirm(&editor).await.is_err());
    fixture.rejected();

    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    drop(fixture.arm(&editor).await.unwrap());
    fixture.rejected();
}

#[tokio::test]
async fn expiry_while_waiting_disarms_the_reader_without_a_key() {
    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    let prompt = fixture.arm(&editor).await.unwrap();
    tokio::time::pause();
    let (result, ()) = tokio::join!(prompt.confirm(&editor), tokio::time::advance(REVIEW_TIME));
    assert!(result.is_err());
    drop(result);
    fixture.rejected();
}

#[tokio::test]
async fn a_replacement_reader_or_generation_cannot_spend_a_live_field() {
    let (mut prior, _writer, editor) = Fixture::paste("").await;
    let (mut other, _other_writer, _) = Fixture::empty();
    other.field = std::mem::take(&mut prior.field);
    other.display(&editor);
    assert!(other.arm(&editor).await.is_err());

    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    fixture
        .input
        .displayed(2, true, &editor, &Keymap::test_bindings(&[]))
        .unwrap();
    assert!(fixture.arm(&editor).await.is_err());
}

#[tokio::test]
async fn expired_fields_cannot_silently_turn_into_plain_reuse() {
    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    fixture.field.expire(now() + REVIEW_TIME);
    assert!(!fixture.field.live());
    fixture.display(&editor);
    let prior = Reference::new(CommandId::new(), NonZeroU64::MIN);
    assert!(
        fixture
            .show(&editor, &[prior], |_| panic!("retired draft"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn generation_needs_no_typed_value_but_still_requires_a_fresh_press() {
    for key in [b"\x1b[27u".as_slice(), ALLOW] {
        let (mut fixture, writer, mut editor) = Fixture::empty();
        editor.set_text("Generate a new value.").unwrap();
        fixture.display(&editor);
        let offer = fixture
            .show(&editor, &[], |rows| {
                assert!(
                    rows.iter()
                        .any(|row| row.contains("create and use new secrets"))
                );
                assert!(
                    !rows
                        .iter()
                        .any(|row| row.contains("SECRET_ID") || row.contains("submitted IDs"))
                );
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(write(&writer, key).unwrap(), key.len());
        if key == ALLOW {
            let (_, turn) = offer.confirm(&editor).await.unwrap();
            let (batch, text) = turn.finish().unwrap();
            assert!(batch.entries.is_empty());
            assert_eq!(text, "Generate a new value.");
        } else {
            assert!(offer.confirm(&editor).await.is_err());
            fixture.rejected();
        }
    }
}

#[tokio::test]
async fn plain_text_can_only_reuse_the_prior_connection_after_a_new_press() {
    let prior = Reference::new(CommandId::new(), NonZeroU64::MIN);
    let copied = Reference::new(CommandId::new(), NonZeroU64::MIN);
    let (mut fixture, _writer, mut editor) = Fixture::empty();
    editor.set_text(copied.label()).unwrap();
    fixture.display(&editor);
    assert!(fixture.arm(&editor).await.is_err());

    let (mut fixture, writer, mut editor) = Fixture::empty();
    editor.set_text(copied.label()).unwrap();
    fixture.display(&editor);
    let changed = fixture.changed.clone();
    let prompt = fixture
        .show(&editor, std::slice::from_ref(&prior), |rows| {
            assert!(rows.iter().any(|s| s == prior.label()));
            assert!(!rows.iter().any(|s| s == copied.label()));
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
    let (_, turn) = prompt.confirm(&editor).await.unwrap();
    assert!(turn.batch().entries.is_empty());
    changed.cancel();
    assert!(turn.finish().is_err());
}

#[tokio::test]
async fn changed_destination_or_replaced_plain_editor_invalidates_a_reuse_offer() {
    for cancel in [true, false] {
        let (mut fixture, writer, mut editor) = Fixture::empty();
        editor.set_text("Continue.").unwrap();
        fixture.display(&editor);
        let changed = fixture.changed.clone();
        let prior = Reference::new(CommandId::new(), NonZeroU64::MIN);
        let prompt = fixture.show(&editor, &[prior], |_| Ok(())).await.unwrap();
        if cancel {
            changed.cancel();
        } else {
            editor = editor.clone();
        }
        assert_eq!(write(&writer, ALLOW).unwrap(), ALLOW.len());
        assert!(prompt.confirm(&editor).await.is_err());
        fixture.rejected();
    }
}

#[tokio::test]
async fn failed_paint_clipping_or_unverified_terminal_cannot_arm() {
    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    assert!(fixture.show(&editor, &[], |_| Err(Rejected)).await.is_err());
    fixture.rejected();

    let (mut fixture, writer, editor) = Fixture::paste("").await;
    let view = fixture.view();
    let screen = Screen::new(&mut fixture.input, &mut fixture.focus, &writer, view);
    assert!(
        Confirmation::present(
            screen,
            &fixture.owner,
            batch(),
            None,
            fixture.field,
            &editor,
            |_| panic!("drew on an unverified terminal")
        )
        .await
        .is_err()
    );

    let (mut fixture, _writer, editor) = Fixture::paste("").await;
    let mut view = fixture.view();
    view.height = 3;
    let screen = Screen::fixture(&mut fixture.input, &mut fixture.focus, view);
    assert!(
        Confirmation::present(
            screen,
            &fixture.owner,
            batch(),
            None,
            fixture.field,
            &editor,
            |_| panic!("clipped the offer")
        )
        .await
        .is_err()
    );
}
