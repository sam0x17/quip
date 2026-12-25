use crate::terminal::readiness::reader::PrivateBytes;
use zeroize::{Zeroize, Zeroizing};

pub(super) const CAPACITY: usize = 16 * 1024;

/// Allocate once, before accepting input. Moving the owner leaves the bytes
/// in place and dropping it wipes the entire allocation.
pub(super) struct Buffer {
    storage: Zeroizing<PrivateBytes>,
    used: usize,
}

impl Buffer {
    pub(super) fn new() -> Self {
        Self {
            storage: PrivateBytes::allocate(CAPACITY),
            used: 0,
        }
    }

    /// Each append must contain complete UTF-8 scalars. A failed append
    /// leaves the previous value intact so the caller can cancel the input.
    pub(super) fn push(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > CAPACITY - self.used || std::str::from_utf8(bytes).is_err() {
            return false;
        }
        let end = self.used + bytes.len();
        self.storage[self.used..end].copy_from_slice(bytes);
        self.used = end;
        true
    }

    pub(super) fn pop_char(&mut self) {
        // Valid UTF-8 ends with one leading byte and up to three continuations.
        let start = self
            .as_bytes()
            .iter()
            .rposition(|byte| byte & 0xc0 != 0x80)
            .unwrap_or(0);
        self.storage[start..self.used].zeroize();
        self.used = start;
    }

    pub(super) fn clear(&mut self) {
        self.storage[..self.used].zeroize();
        self.used = 0;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.used == 0
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.storage[..self.used]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        editor::Editor,
        keymap::Keymap,
        terminal::{
            input::{Capture, Field, Input, Reading, Rejected, pair},
            readiness::reader::tests::WipeCheck,
        },
    };
    use rustix::io::write;
    use std::{
        os::fd::OwnedFd,
        time::{Duration, Instant},
    };
    use tokio::time::timeout;

    #[test]
    fn edits_wipe_each_scalar_immediately_even_after_moving_the_buffer() {
        let mut input = Buffer::new();
        let address = input.as_bytes().as_ptr();
        assert!(input.push("a\u{301}界🦀".as_bytes()));
        let mut moved = input;
        for remaining in ["a\u{301}界", "a\u{301}", "a", "", ""] {
            moved.pop_char();
            assert!(moved.as_bytes() == remaining.as_bytes());
            assert!(moved.storage[remaining.len()..].iter().all(|&b| b == 0));
            assert!(moved.as_bytes().as_ptr() == address);
        }
        assert!(moved.is_empty());
        assert!(moved.push(b"\nabc\r\n"));
        moved.clear();
        assert!(moved.is_empty());
        assert!(moved.storage.iter().all(|&b| b == 0));
        assert!(moved.as_bytes().as_ptr() == address);
    }

    #[test]
    fn exact_capacity_is_usable_and_oversized_appends_are_atomic() {
        let mut input = Buffer::new();
        let address = input.as_bytes().as_ptr();
        assert!(!input.push(&[b'x'; CAPACITY + 1]));
        assert!(input.is_empty());
        assert!(input.push(&[b'a'; CAPACITY - 2]));
        assert!(!input.push(b"xyz"));
        assert!(input.as_bytes() == [b'a'; CAPACITY - 2]);
        assert!(input.storage[CAPACITY - 2..].iter().all(|&b| b == 0));
        assert!(input.push("é".as_bytes()));
        assert!(!input.push(b"b"));
        assert!(input.push(b""));
        assert!(input.as_bytes().len() == CAPACITY);
        assert!(input.as_bytes().ends_with("é".as_bytes()));
        assert!(input.as_bytes().as_ptr() == address);
        input.pop_char();
        assert!(input.push(b"ab"));
        input.clear();
        assert!(input.storage.iter().all(|&b| b == 0));
    }

    #[test]
    fn single_byte_appends_accept_exactly_ascii_including_controls() {
        let mut input = Buffer::new();
        for byte in u8::MIN..=u8::MAX {
            assert!(input.push(&[byte]) == byte.is_ascii());
            if byte.is_ascii() {
                assert!(input.as_bytes() == [byte]);
                input.pop_char();
            }
            assert!(input.is_empty());
            assert!(input.storage[0] == 0);
        }
    }

    #[test]
    fn malformed_or_truncated_scalars_reject_the_whole_chunk() {
        let mut input = Buffer::new();
        assert!(input.push(b"x"));
        for malformed in [b"a\xc0\x80".as_slice(), b"b\xed\xa0\x80", b"c\xf0\x90\x80"] {
            assert!(!input.push(malformed));
            assert!(input.as_bytes() == b"x");
            assert!(input.storage[1..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn rejection_wipes_immediately_and_unwinding_wipes_the_whole_allocation() {
        let check = WipeCheck::observe(CAPACITY);
        let mut capture = Capture::literal();
        assert!(capture.feed("synthetic").unwrap().is_none());
        assert!(!capture.value.is_empty());
        assert!(capture.submit().is_err());
        assert!(capture.value.storage.iter().all(|&b| b == 0));
        drop(capture);
        check.expect(1);

        let result = std::panic::catch_unwind(|| {
            let mut input = Buffer::new();
            assert!(input.push(b"x"));
            // Simulate an interrupted append before the length advances.
            input.storage[CAPACITY - 1] = 1;
            std::panic::resume_unwind(Box::new(()));
        });
        assert!(result.is_err_and(|error| error.is::<()>()));
        check.expect(2);
    }

    async fn paste(input: &mut Input, writer: &OwnedFd, editor: &Editor, bytes: &[u8]) -> Reading {
        let keys = Keymap::test_bindings(&[]);
        assert_eq!(write(writer, bytes).unwrap(), bytes.len());
        timeout(Duration::from_secs(3), async {
            assert!(matches!(
                input.next(1, true, editor, &keys).await.unwrap(),
                Reading::Redraw
            ));
            input.next(1, true, editor, &keys).await.unwrap()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn cancelling_an_unconfirmed_field_releases_its_value_immediately() {
        let check = WipeCheck::observe(CAPACITY);
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let editor = Editor::new();
        assert!(matches!(
            paste(
                &mut input,
                &writer,
                &editor,
                b"\x1b[200~/secret synthetic\x1b[201~"
            )
            .await,
            Reading::Redraw
        ));
        check.expect(0);
        input.cancel();
        check.expect(1);
        assert!(editor.text().is_empty());
    }

    async fn apply_value(
        field: &mut Field,
        editor: &mut Editor,
        expires: Instant,
    ) -> Result<(), Rejected> {
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let Reading::Edit(edit) = paste(
            &mut input,
            &writer,
            editor,
            b"\x1b[200~secret`synthetic`\x1b[201~",
        )
        .await
        else {
            panic!("expected sealed edit");
        };
        field.apply(editor, edit, expires)
    }

    #[tokio::test]
    async fn sealed_values_are_wiped_on_failed_staging_replacement_expiry_and_invalidation() {
        let check = WipeCheck::observe(CAPACITY);
        let mut field = Field::default();
        let mut editor = Editor::new();
        assert!(
            apply_value(&mut field, &mut editor, Instant::now())
                .await
                .is_err()
        );
        assert!(!field.live() && editor.text().is_empty());
        check.expect(1);

        let deadline = Instant::now() + Duration::from_secs(120);
        apply_value(&mut field, &mut editor, deadline)
            .await
            .unwrap();
        assert!(field.live());
        check.expect(1);
        editor.select(0, editor.text().len());
        apply_value(&mut field, &mut editor, deadline)
            .await
            .unwrap();
        assert!(field.live());
        check.expect(2);
        field.expire(deadline);
        assert!(!field.live());
        check.expect(3);

        let mut editor = Editor::new();
        apply_value(&mut field, &mut editor, deadline)
            .await
            .unwrap();
        assert!(field.live());
        field.invalidate();
        assert!(!field.live());
        check.expect(4);
    }
}
