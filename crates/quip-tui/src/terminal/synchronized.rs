//! Fullscreen frames as synchronized updates (performance design R-P1).

use crossterm::{
    execute, queue,
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::io::{self, Write};

/// Draw one fullscreen frame with `draw` as one synchronized update
/// (`ESC[?2026h` ... `ESC[?2026l`), as the upstream alternate screen writes
/// each frame, so a terminal that supports it never shows a frame half
/// drawn; others ignore the brackets. The update ends also when `draw`
/// fails, so the terminal does not hold the screen waiting for it.
pub(super) fn draw<W: Write, T>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    draw: impl FnOnce(&mut Terminal<CrosstermBackend<W>>) -> io::Result<T>,
) -> io::Result<T> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = draw(terminal);
    let ended = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    let value = drawn?;
    ended?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Style};

    /// Output kept in memory, which a test reads while the terminal holds it.
    #[derive(Clone, Default)]
    struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        /// What was written since the last call.
        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.borrow_mut())).unwrap()
        }
    }

    /// A terminal of `width` x `height` that writes to `output`.
    fn in_memory(output: &Shared, width: u16, height: u16) -> Terminal<CrosstermBackend<Shared>> {
        use ratatui::{TerminalOptions, Viewport, layout::Rect};
        Terminal::with_options(
            CrosstermBackend::new(output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .unwrap()
    }

    #[test]
    fn a_fullscreen_frame_is_one_synchronized_update() {
        let output = Shared::default();
        let mut terminal = in_memory(&output, 12, 3);
        let frame = |text: &'static str| {
            move |terminal: &mut Terminal<CrosstermBackend<Shared>>| {
                terminal
                    .draw(|frame| {
                        frame.buffer_mut().set_string(
                            0,
                            1,
                            text,
                            Style::new().fg(Color::Indexed(2)),
                        );
                    })
                    .map(|_| ())
            }
        };
        let frames = ["frame one", "frame one", "frame two"];
        for (index, text) in frames.into_iter().enumerate() {
            draw(&mut terminal, frame(text)).unwrap();
            let sent = output.take();
            assert!(sent.starts_with("\x1b[?2026h"), "{index}: {sent:?}");
            assert!(sent.ends_with("\x1b[?2026l"), "{index}: {sent:?}");
            assert_eq!(sent.matches("\x1b[?2026h").count(), 1, "{sent:?}");
            assert_eq!(sent.matches("\x1b[?2026l").count(), 1, "{sent:?}");
            // The frame's cells are inside the brackets: the first frame's
            // text, nothing for the unchanged one, and the changed cells of
            // the third.
            match index {
                0 => assert!(sent.contains("frame one"), "{sent:?}"),
                1 => assert!(!sent.contains("frame"), "{sent:?}"),
                _ => assert!(sent.contains("two") && !sent.contains("one")),
            }
        }
        // A draw that fails still ends the update, and its error is returned.
        let error = draw(&mut terminal, |_| {
            Err::<(), _>(io::Error::other("the terminal went away"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "the terminal went away");
        assert_eq!(output.take(), "\x1b[?2026h\x1b[?2026l");
    }
}
