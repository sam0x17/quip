//! Request the terminal's pointing hand only while hovering a control.
//! OSC 22 sets the shape directly and asks for no terminal response.

use crate::terminal_caps::Environment;
use std::io::{self, Write};

pub(super) struct Pointer {
    name: Option<&'static str>,
    hand: bool,
}

impl Pointer {
    pub(super) fn new(environment: &Environment) -> Self {
        Self {
            name: environment.hand_cursor(),
            hand: false,
        }
    }

    pub(super) fn set(&mut self, out: &mut impl Write, hand: bool) -> io::Result<()> {
        let Some(name) = self.name else {
            return Ok(());
        };
        if hand != self.hand {
            // Even a failed write may have reached the terminal. Leave a
            // reset due until it has been flushed successfully.
            self.hand = true;
            write!(out, "\x1b]22;{}\x1b\\", if hand { name } else { "" })?;
            out.flush()?;
            self.hand = hand;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_names_are_limited_to_known_direct_terminals() {
        let check = |vars: &[(&'static str, &str)], expected: &[u8]| {
            let mut pointer = Pointer::new(&Environment::of(vars));
            let mut out = Vec::new();
            for hand in [false, true, true, false, false] {
                pointer.set(&mut out, hand).unwrap();
            }
            assert_eq!(out, expected, "{vars:?}");
        };
        let iterm = b"\x1b]22;hand2\x1b\\\x1b]22;\x1b\\";
        let css = b"\x1b]22;pointer\x1b\\\x1b]22;\x1b\\";
        check(&[("TERM_PROGRAM", "iTerm.app")], iterm);
        check(&[("ITERM_SESSION_ID", "session")], iterm);
        check(&[("TERM", "xterm-kitty")], css);
        check(&[("TERM_PROGRAM", "Ghostty")], css);
        check(&[("KITTY_WINDOW_ID", "2"), ("TMUX", "session")], b"");
        check(
            &[("TERM_PROGRAM", "iTerm.app"), ("TERM", "tmux-256color")],
            b"",
        );
        check(&[("ITERM_SESSION_ID", "session"), ("TERM", "screen")], b"");
        check(&[("TERM_PROGRAM", "kitty"), ("STY", "session")], b"");
        check(
            &[("TERM_PROGRAM", "other"), ("ITERM_SESSION_ID", "session")],
            b"",
        );
        check(&[], b"");
    }

    #[test]
    fn pointer_reset_is_retried_after_a_failed_write() {
        let mut pointer = Pointer::new(&Environment::of(&[("TERM_PROGRAM", "kitty")]));
        let mut full: &mut [u8] = &mut [];
        assert!(pointer.set(&mut full, true).is_err());
        assert!(pointer.set(&mut full, false).is_err());
        let mut out = Vec::new();
        pointer.set(&mut out, false).unwrap();
        assert_eq!(out, b"\x1b]22;\x1b\\");
    }
}
