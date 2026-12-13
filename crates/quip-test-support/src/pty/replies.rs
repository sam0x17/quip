//! The answers a real terminal gives to a program's queries.

use std::{fmt, str::FromStr};

/// Which queries the emulated terminal answers, and with what colors.
///
/// `Dark` and `Light` answer cursor position reports (`CSI 6 n`), primary
/// device attributes (`CSI c`), the kitty keyboard protocol's flag query
/// (`CSI ? u`) and the foreground, background and palette color queries
/// (OSC 10, 11 and 4 with `?`), as a terminal with a dark or light theme
/// does. `None` answers nothing, like a terminal that ignores them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replies {
    Dark,
    Light,
    None,
}

impl Replies {
    pub fn as_str(self) -> &'static str {
        match self {
            Replies::Dark => "dark",
            Replies::Light => "light",
            Replies::None => "none",
        }
    }

    /// The `rgb:` color a theme reports for OSC 10 (foreground), 11
    /// (background) or palette entry `index` of OSC 4.
    pub fn color(self, query: ColorQuery) -> Option<String> {
        let [red, green, blue] = match (self, query) {
            (Replies::None, _) => return None,
            (Replies::Dark, ColorQuery::Foreground) => [0xd4, 0xd4, 0xd4],
            (Replies::Dark, ColorQuery::Background) => [0x1e, 0x1e, 0x1e],
            (Replies::Light, ColorQuery::Foreground) => [0x1e, 0x1e, 0x1e],
            (Replies::Light, ColorQuery::Background) => [0xff, 0xff, 0xff],
            (_, ColorQuery::Palette(index)) => xterm_color(index),
        };
        let channel = |value: u8| format!("{value:02x}{value:02x}");
        Some(format!(
            "rgb:{}/{}/{}",
            channel(red),
            channel(green),
            channel(blue)
        ))
    }
}

impl fmt::Display for Replies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Replies {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "dark" => Ok(Replies::Dark),
            "light" => Ok(Replies::Light),
            "none" => Ok(Replies::None),
            other => Err(format!(
                "terminal replies are dark, light or none, not {other:?}"
            )),
        }
    }
}

/// The color an OSC query asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorQuery {
    Foreground,
    Background,
    Palette(u8),
}

/// xterm's default 256-color palette.
fn xterm_color(index: u8) -> [u8; 3] {
    const BASE: [[u8; 3]; 16] = [
        [0x00, 0x00, 0x00],
        [0xcd, 0x00, 0x00],
        [0x00, 0xcd, 0x00],
        [0xcd, 0xcd, 0x00],
        [0x00, 0x00, 0xee],
        [0xcd, 0x00, 0xcd],
        [0x00, 0xcd, 0xcd],
        [0xe5, 0xe5, 0xe5],
        [0x7f, 0x7f, 0x7f],
        [0xff, 0x00, 0x00],
        [0x00, 0xff, 0x00],
        [0xff, 0xff, 0x00],
        [0x5c, 0x5c, 0xff],
        [0xff, 0x00, 0xff],
        [0x00, 0xff, 0xff],
        [0xff, 0xff, 0xff],
    ];
    match index {
        0..=15 => BASE[usize::from(index)],
        16..=231 => {
            let level = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
            let index = index - 16;
            [level(index / 36), level(index / 6 % 6), level(index % 6)]
        }
        232..=255 => {
            let gray = 8 + (index - 232) * 10;
            [gray, gray, gray]
        }
    }
}

/// The screen model's callbacks: answers queries into a buffer the parser
/// thread writes back, and counts synchronized-output frame ends.
pub(super) struct Responder {
    replies: Replies,
    out: Vec<u8>,
    answered: u64,
    frame_ends: u64,
    /// The kitty keyboard protocol's flag stack; the top is current.
    keyboard: Vec<u16>,
}

impl Responder {
    pub(super) fn new(replies: Replies) -> Self {
        Self {
            replies,
            out: Vec::new(),
            answered: 0,
            frame_ends: 0,
            keyboard: Vec::new(),
        }
    }

    /// Frame ends, the bytes to write back and the queries answered since
    /// the last call.
    pub(super) fn take(&mut self) -> (u64, Vec<u8>, u64) {
        (
            std::mem::take(&mut self.frame_ends),
            std::mem::take(&mut self.out),
            std::mem::take(&mut self.answered),
        )
    }

    fn answer(&mut self, reply: &str) {
        if self.replies != Replies::None {
            self.out.extend_from_slice(reply.as_bytes());
            self.answered += 1;
        }
    }

    fn color(&mut self, prefix: &str, query: ColorQuery) {
        if let Some(color) = self.replies.color(query) {
            self.answer(&format!("\x1b]{prefix};{color}\x07"));
        }
    }
}

fn first(params: &[&[u16]]) -> Option<u16> {
    params.first().and_then(|param| param.first()).copied()
}

impl vt100::Callbacks for Responder {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        match (i1, i2, c) {
            (None, None, 'n') if first(params) == Some(6) => {
                let (row, col) = screen.cursor_position();
                self.answer(&format!("\x1b[{};{}R", row + 1, col + 1));
            }
            (None, None, 'c') if first(params).unwrap_or(0) == 0 => {
                // A VT220 with ANSI color, as many emulators report.
                self.answer("\x1b[?62;22c");
            }
            (Some(b'?'), None, 'u') => {
                let flags = self.keyboard.last().copied().unwrap_or(0);
                self.answer(&format!("\x1b[?{flags}u"));
            }
            (Some(b'>'), None, 'u') => self.keyboard.push(first(params).unwrap_or(0)),
            (Some(b'<'), None, 'u') => {
                let count = first(params).unwrap_or(1).max(1);
                for _ in 0..count {
                    self.keyboard.pop();
                }
            }
            (Some(b'='), None, 'u') => {
                let flags = first(params).unwrap_or(0);
                match self.keyboard.last_mut() {
                    Some(top) => *top = flags,
                    None => self.keyboard.push(flags),
                }
            }
            (Some(b'?'), None, 'l') if params.iter().any(|param| param.first() == Some(&2026)) => {
                self.frame_ends += 1;
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            [b"10", b"?"] => self.color("10", ColorQuery::Foreground),
            [b"11", b"?"] => self.color("11", ColorQuery::Background),
            [b"4", pairs @ ..] => {
                for pair in pairs.chunks(2) {
                    let [index, b"?"] = pair else { continue };
                    let Some(index) = std::str::from_utf8(index)
                        .ok()
                        .and_then(|index| index.parse::<u8>().ok())
                    else {
                        continue;
                    };
                    self.color(&format!("4;{index}"), ColorQuery::Palette(index));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn parse(replies: Replies, bytes: &[u8]) -> (u64, String, u64) {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
            Responder::new(replies),
        );
        parser.process(bytes);
        let (frames, out, answered) = parser.callbacks_mut().take();
        (frames, String::from_utf8(out).unwrap(), answered)
    }

    #[test]
    fn color_queries_get_the_themes_colors() {
        let (_, out, answered) = parse(Replies::Dark, b"\x1b]10;?\x07\x1b]11;?\x1b\\");
        assert_eq!(
            out,
            "\x1b]10;rgb:d4d4/d4d4/d4d4\x07\x1b]11;rgb:1e1e/1e1e/1e1e\x07"
        );
        assert_eq!(answered, 2);
        let (_, out, _) = parse(Replies::Light, b"\x1b]11;?\x07\x1b]4;1;?;196;?\x07");
        assert_eq!(
            out,
            "\x1b]11;rgb:ffff/ffff/ffff\x07\x1b]4;1;rgb:cdcd/0000/0000\x07\
             \x1b]4;196;rgb:ffff/0000/0000\x07"
        );
        let (_, out, answered) = parse(Replies::None, b"\x1b]10;?\x07\x1b[6n\x1b[c");
        assert_eq!((out.as_str(), answered), ("", 0));
    }

    #[test]
    fn position_device_and_keyboard_queries_are_answered() {
        let (_, out, _) = parse(Replies::Dark, b"\x1b[5;9H\x1b[6n\x1b[c");
        assert_eq!(out, "\x1b[5;9R\x1b[?62;22c");
        let (_, out, _) = parse(Replies::Dark, b"\x1b[?u\x1b[>1u\x1b[?u\x1b[<u\x1b[?u");
        assert_eq!(out, "\x1b[?0u\x1b[?1u\x1b[?0u");
    }

    #[test]
    fn synchronized_output_frame_ends_are_counted() {
        let (frames, out, _) = parse(
            Replies::Dark,
            b"\x1b[?2026hone\x1b[?2026l\x1b[?2026htwo\x1b[?2026l\x1b[?25l",
        );
        assert_eq!((frames, out.as_str()), (2, ""));
    }

    #[test]
    fn the_palette_follows_xterm() {
        assert_eq!(xterm_color(0), [0, 0, 0]);
        assert_eq!(xterm_color(16), [0, 0, 0]);
        assert_eq!(xterm_color(21), [0, 0, 255]);
        assert_eq!(xterm_color(231), [255, 255, 255]);
        assert_eq!(xterm_color(232), [8, 8, 8]);
        assert_eq!(xterm_color(255), [238, 238, 238]);
        assert_eq!("light".parse::<Replies>(), Ok(Replies::Light));
        assert!("bright".parse::<Replies>().is_err());
    }
}
