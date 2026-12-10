//! Byte encodings of the keys terminal tests send.
//!
//! Printable text is sent as its UTF-8 bytes. Keys whose legacy encoding is
//! ambiguous are sent in the kitty keyboard protocol's `CSI <code>;<mods> u`
//! form, which crossterm decodes once a program pushes
//! `DISAMBIGUATE_ESCAPE_CODES`, as Quip does.

/// Backspace as a terminal sends it (DEL).
pub const BACKSPACE: &[u8] = b"\x7f";
/// Enter as a terminal sends it (CR).
pub const ENTER: &[u8] = b"\r";
pub const TAB: &[u8] = b"\t";
/// Ctrl+D (EOT).
pub const CTRL_D: &[u8] = b"\x04";
/// Ctrl+U (NAK).
pub const CTRL_U: &[u8] = b"\x15";
/// Escape in the kitty keyboard protocol, which a program that asked for
/// disambiguated keys cannot mistake for the start of a sequence.
pub const ESCAPE: &[u8] = b"\x1b[27u";

/// Modifier bits of the kitty keyboard protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

impl Modifiers {
    pub const CTRL: Self = Self {
        shift: false,
        alt: false,
        ctrl: true,
    };
    pub const CTRL_SHIFT: Self = Self {
        shift: true,
        alt: false,
        ctrl: true,
    };

    /// The protocol's parameter: one plus the modifier bits.
    pub fn parameter(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }
}

/// `CSI <code>;<modifiers> u` for an unshifted key `key`, such as `'f'`
/// with [`Modifiers::CTRL_SHIFT`] for Ctrl+Shift+F (`ESC [ 102 ; 6 u`).
pub fn csi_u(key: char, modifiers: Modifiers) -> Vec<u8> {
    let code = u32::from(key);
    match modifiers.parameter() {
        1 => format!("\x1b[{code}u"),
        parameter => format!("\x1b[{code};{parameter}u"),
    }
    .into_bytes()
}

/// The legacy control byte for Ctrl plus an ASCII letter, such as `0x06`
/// for Ctrl+F.
pub fn ctrl(letter: char) -> Vec<u8> {
    assert!(
        letter.is_ascii_alphabetic(),
        "Ctrl+{letter} has no control byte"
    );
    vec![letter.to_ascii_lowercase() as u8 & 0x1f]
}

/// `text` wrapped in bracketed-paste markers.
pub fn bracketed_paste(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 12);
    bytes.extend_from_slice(b"\x1b[200~");
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_their_terminal_encodings() {
        assert_eq!(csi_u('f', Modifiers::CTRL_SHIFT), b"\x1b[102;6u");
        assert_eq!(csi_u('d', Modifiers::CTRL), b"\x1b[100;5u");
        assert_eq!(csi_u('\u{1b}', Modifiers::default()), ESCAPE);
        assert_eq!(
            Modifiers {
                shift: true,
                alt: true,
                ctrl: true
            }
            .parameter(),
            8
        );
        assert_eq!(ctrl('f'), b"\x06");
        assert_eq!(ctrl('D'), CTRL_D);
        assert_eq!(ctrl('u'), CTRL_U);
        assert_eq!(bracketed_paste("a\nb"), b"\x1b[200~a\nb\x1b[201~");
    }
}
