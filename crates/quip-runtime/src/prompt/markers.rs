//! Reserved input syntax shared by the terminal, print and RPC clients.
//! Only the private terminal reader can turn an opener into a protected
//! value. Other clients check the raw and normalized text and reject it.
pub const BLOCKED: &str =
    "Secret input is unavailable in ordinary prompts and templates. The message was discarded.";

/// Rejection is sticky. The caller must throw away the whole paste and
/// explicitly exit secret entry before accepting ordinary text again.
#[derive(Debug, PartialEq, Eq)]
pub struct Rejected;

pub const MARKER: &str = "secret";
pub const TICK: char = '`';

pub const COMMAND: &str = "/secret";

/// Track possible markers across event boundaries and before the caret.
/// Only ordinary text passes through this matcher.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Prefix {
    literal: usize,
    command: usize,
}

impl Prefix {
    pub fn at_cursor(before: &str) -> Self {
        // Either marker may straddle the caret. A command pasted into
        // an existing draft must stay protected even without a line break.
        fn overlap(before: &str, marker: &str) -> usize {
            (1..=marker.len())
                .rev()
                .find(|&n| before.ends_with(&marker[..n]))
                .unwrap_or(0)
        }
        Self {
            literal: overlap(before, MARKER),
            command: overlap(before, COMMAND),
        }
    }

    pub fn ordinary(&mut self, ch: char) {
        // Both markers are ASCII and contain their initial character once.
        fn advance(marker: &str, matched: usize, ch: char) -> usize {
            if marker[matched..].starts_with(ch) {
                matched + 1
            } else {
                usize::from(marker.starts_with(ch))
            }
        }
        self.literal = advance(MARKER, self.literal, ch);
        self.command = advance(COMMAND, self.command, ch);
    }

    pub fn command_started(&self) -> bool {
        self.command != 0
    }

    pub fn command(&self) -> bool {
        self.command == COMMAND.len()
    }

    pub fn opens_literal(&self, ch: char) -> bool {
        self.literal == MARKER.len() && ch == TICK
    }

    pub fn opens(self, ch: char) -> bool {
        self.opens_literal(ch) || self.command() && Self::separator(ch)
    }

    pub fn separator(ch: char) -> bool {
        // Include the separator accepted by prompt templates.
        ch.is_whitespace() || ch == '\u{feff}'
    }

    /// Check the join when inserting or replacing a selection. Text to
    /// the right of the caret has already been exposed to the editor.
    pub fn check_join(mut self, after: &str) -> Result<(), Rejected> {
        let tail = if self == Self::default() {
            after.trim_start()
        } else {
            after
        };
        for ch in tail.chars().take(COMMAND.len() + 1) {
            if self.opens(ch) {
                return Err(Rejected);
            }
            self.ordinary(ch);
        }
        Ok(())
    }
}

pub fn scan(
    mut prefix: Prefix,
    chars: impl Iterator<Item = char>,
    after: &str,
    complete: bool,
) -> bool {
    for ch in chars.chain(after.chars().take(COMMAND.len() + 1)) {
        if prefix.opens(ch) {
            return true;
        }
        prefix.ordinary(ch);
    }
    complete && prefix.command()
}

fn check(before: &str, value: &str, after: &str, complete: bool) -> bool {
    let prefix = Prefix::at_cursor(before);
    scan(prefix, value.chars(), after, complete)
        || value.contains(char::is_control)
            && scan(prefix, normalized_characters(value), after, complete)
}

/// At submit or handoff even the command without a separator is reserved.
pub fn marked(text: &str) -> bool {
    check("", text, "", true)
}

/// Prefixes while typing are public. A separator, including one already
/// present to the right of the replacement, crosses the boundary.
pub fn marked_edit(before: &str, value: &str, after: &str) -> bool {
    check(before, value, after, false)
}

#[derive(Clone, Copy, Default)]
enum Escape {
    #[default]
    None,
    Start,
    Csi,
    String,
    StringTerminator,
}

pub fn normalized_characters(input: &str) -> impl Iterator<Item = char> + '_ {
    let mut normalizer = Normalizer::default();
    input
        .chars()
        .filter_map(move |character| normalizer.next_char(character))
}

/// Keep the character filter identical when an escape sequence spans
/// multiple fragments of a delayed paste.
#[derive(Default)]
pub struct Normalizer {
    escape: Escape,
    previous_cr: bool,
}

impl Normalizer {
    pub fn next_char(&mut self, character: char) -> Option<char> {
        match self.escape {
            Escape::Start => {
                self.escape = match character {
                    '[' => Escape::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => Escape::String,
                    _ => Escape::None,
                };
                return None;
            }
            Escape::Csi => {
                if ('@'..='~').contains(&character) {
                    self.escape = Escape::None;
                }
                return None;
            }
            Escape::String => {
                self.escape = match character {
                    '\u{7}' | '\u{9c}' => Escape::None,
                    '\u{1b}' => Escape::StringTerminator,
                    _ => Escape::String,
                };
                return None;
            }
            Escape::StringTerminator => {
                self.escape = if character == '\\' {
                    Escape::None
                } else {
                    Escape::String
                };
                return None;
            }
            Escape::None => {}
        }
        match character {
            '\u{1b}' => {
                self.escape = Escape::Start;
                return None;
            }
            '\u{9b}' => {
                self.escape = Escape::Csi;
                return None;
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                self.escape = Escape::String;
                return None;
            }
            _ => {}
        }
        let normalized = match character {
            '\r' => Some('\n'),
            '\n' if self.previous_cr => None,
            '\n' | '\t' => Some(character),
            _ if character.is_control() => None,
            _ => Some(character),
        };
        self.previous_cr = character == '\r';
        normalized
    }
}
