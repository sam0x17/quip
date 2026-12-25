//! Ask for unambiguous key reports for the duration of each approval.
use crate::terminal::input::Rejected;
use crossterm::{
    event::{KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags},
    execute,
};
use std::io;

pub(in crate::app::protected) struct Keys;

impl Drop for Keys {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
}

impl Keys {
    pub(in crate::app::protected) fn push() -> Result<Self, Rejected> {
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        )
        .map_err(|_| Rejected)?;
        Ok(Self)
    }
}
