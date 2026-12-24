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
/// fails or panics, so the terminal does not hold the screen waiting for it.
pub(super) fn draw<W: Write, T>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    draw: impl FnOnce(&mut Terminal<CrosstermBackend<W>>) -> io::Result<T>,
) -> io::Result<T> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let update = Update {
        terminal,
        open: true,
    };
    let drawn = draw(&mut *update.terminal);
    let ended = update.end();
    let value = drawn?;
    ended?;
    Ok(value)
}

/// A synchronized update begun on a terminal. Dropped without
/// [`Update::end`], as when the frame's drawing panics, it still ends the
/// update, so the terminal shows what the unwinding
/// [`TerminalGuard`](super::TerminalGuard) restores.
struct Update<'a, W: Write> {
    terminal: &'a mut Terminal<CrosstermBackend<W>>,
    open: bool,
}

impl<W: Write> Update<'_, W> {
    /// End the update, with the result of writing its end.
    fn end(mut self) -> io::Result<()> {
        self.open = false;
        execute!(self.terminal.backend_mut(), EndSynchronizedUpdate)
    }
}

impl<W: Write> Drop for Update<'_, W> {
    fn drop(&mut self) {
        if self.open {
            let _ = execute!(self.terminal.backend_mut(), EndSynchronizedUpdate);
        }
    }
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

    #[test]
    fn a_frame_whose_drawing_panics_still_ends_the_update() {
        let output = Shared::default();
        let mut terminal = in_memory(&output, 12, 3);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            draw(&mut terminal, |terminal| {
                terminal
                    .draw(|_| panic!("a frame that cannot be drawn"))
                    .map(|_| ())
            })
        }));
        assert!(panicked.is_err());
        assert_eq!(output.take(), "\x1b[?2026h\x1b[?2026l");
    }

    /// Set for [`restore_helper`] when a test runs it in a process of its
    /// own.
    const RESTORE_HELPER: &str = "QUIP_TEST_RESTORE_HELPER";

    const BEGIN: &str = "\x1b[?2026h";
    const END: &str = "\x1b[?2026l";
    const POP_KEYBOARD: &str = "\x1b[<1u";
    const LEAVE_ALTERNATE: &str = "\x1b[?1049l";

    /// A terminal guard in `mode` over standard output, as one that pushed
    /// keyboard flags leaves it.
    fn stdout_guard(mode: crate::TerminalMode) -> super::super::TerminalGuard {
        use ratatui::{TerminalOptions, Viewport, layout::Rect};
        super::super::TerminalGuard {
            title: Default::default(),
            pointer: super::super::pointer::Pointer::new(&crate::terminal_caps::Environment::of(
                &[("TERM_PROGRAM", "iTerm.app")],
            )),
            terminal: Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 12, 3)),
                },
            )
            .unwrap(),
            mode,
            inline: Default::default(),
            keyboard: true,
            active: true,
        }
    }

    // Writes to standard output, so it runs in a process of its own, which
    // the test below starts with `RESTORE_HELPER` set. Each case follows a
    // marker line: a fullscreen frame whose drawing panics, unwinding to
    // the guard, and a guard in each layout dropped while an update a
    // failed write began is still open. Any other run passes over it.
    #[test]
    #[ignore = "subprocess helper for a_restored_terminal_ends_an_open_update_first"]
    fn restore_helper() {
        use crate::TerminalMode;
        if std::env::var_os(RESTORE_HELPER).is_none() {
            return;
        }
        let mark = |name: &str| {
            let mut output = io::stdout();
            write!(output, "\n<{name}>\n").unwrap();
            output.flush().unwrap();
        };
        mark("panic");
        let mut guard = stdout_guard(TerminalMode::Fullscreen);
        guard.set_pointer(true).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut guard = guard;
            guard.draw_synchronized(|terminal| {
                terminal
                    .draw(|_| panic!("a frame that cannot be drawn"))
                    .map(|_| ())
            })
        }));
        assert!(panicked.is_err());
        for (name, mode) in [
            ("fullscreen", TerminalMode::Fullscreen),
            ("regular", TerminalMode::Regular),
        ] {
            mark(name);
            let mut guard = stdout_guard(mode);
            guard.set_pointer(true).unwrap();
            queue!(io::stdout(), BeginSynchronizedUpdate).unwrap();
            drop(guard);
        }
        mark("done");
    }

    /// A terminal restored after a frame was cut short ends the update the
    /// frame began before it pops the keyboard flags or leaves the
    /// alternate screen, as the upstream exit restore does, so a terminal
    /// with synchronized output shows the restored screen and the shell.
    #[test]
    fn a_restored_terminal_ends_an_open_update_first() {
        // The helper's libtest name, without the crate.
        let (_, module) = module_path!().split_once("::").unwrap();
        let helper = format!("{module}::restore_helper");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &helper, "--ignored", "--nocapture"])
            .env(RESTORE_HELPER, "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && output.contains("1 passed"),
            "{output:?}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        let case = |name: &str, next: &str| {
            let start = output.find(&format!("<{name}>")).expect(name);
            let end = output.find(&format!("<{next}>")).expect(next);
            output[start..end].to_owned()
        };
        for (name, next, alternate) in [
            ("panic", "fullscreen", true),
            ("fullscreen", "regular", true),
            ("regular", "done", false),
        ] {
            let sent = case(name, next);
            let begin = sent.rfind(BEGIN).expect(name);
            let end = begin + sent[begin..].find(END).expect(name);
            let pop = sent.find(POP_KEYBOARD).expect(name);
            assert!(end < pop, "{name}: {sent:?}");
            if alternate {
                assert!(sent.contains("\x1b]22;hand2\x1b\\"));
                assert!(sent[end..pop].contains("\x1b]22;\x1b\\"));
            } else {
                assert!(!sent.contains("\x1b]22;"));
            }
            match sent.find(LEAVE_ALTERNATE) {
                Some(leave) => assert!(alternate && end < leave, "{name}: {sent:?}"),
                None => assert!(!alternate, "{name}: {sent:?}"),
            }
        }
    }
}
