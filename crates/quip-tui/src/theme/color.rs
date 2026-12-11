//! The upstream theme color grammar (upstream TUI `colors.js`): `#rgb`, `#rrggbb`, `oklch(L C H)`,
//! `okhsl(H S L)` and palette indexes 0-255, with the upstream error messages.

use crate::palette::{self, Rgb};
use ratatui::style::Color;

/// One token's color after variable resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ColorValue {
    /// `""`: the terminal's own foreground or background.
    Default,
    /// A 256-color palette index, emitted as is in every color mode.
    Indexed(u8),
    /// Hex or OKHSL. Upstream rounds OKHSL to whole sRGB channels when it parses it.
    Rgb(Rgb),
    /// OKLCH, rounded the same way. The declared lightness is kept, because upstream detects a theme's
    /// appearance from it rather than from the gamut-mapped color.
    Oklch { lightness: f64, rgb: Rgb },
}

impl ColorValue {
    /// The sRGB channels upstream renders, or `None` for the terminal default.
    pub(crate) fn rgb(self) -> Option<Rgb> {
        match self {
            Self::Default => None,
            Self::Indexed(index) => Some(indexed_rgb(index)),
            Self::Rgb(rgb) | Self::Oklch { rgb, .. } => Some(rgb),
        }
    }

    /// The upstream `colorToHex`.
    pub(crate) fn hex(self) -> Option<String> {
        self.rgb()
            .map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}"))
    }

    /// The upstream `colorToOklch(color).l`, from which a theme's appearance is detected.
    pub(crate) fn lightness(self) -> Option<f64> {
        match self {
            Self::Default => None,
            Self::Oklch { lightness, .. } => Some(lightness),
            Self::Indexed(_) | Self::Rgb(_) => self.rgb().map(palette::oklab::lightness),
        }
    }

    /// The terminal color upstream emits: palette indexes pass through, RGB maps to the 256-color
    /// cube without truecolor, and the terminal default resets the color.
    pub(crate) fn terminal(self, truecolor: bool) -> Color {
        match self {
            Self::Default => Color::Reset,
            Self::Indexed(index) => Color::Indexed(index),
            Self::Rgb(rgb) | Self::Oklch { rgb, .. } => palette::display_color(rgb, truecolor),
        }
    }
}

/// The upstream `indexedColor`, for a number in a theme file.
pub(crate) fn indexed(value: f64) -> Result<ColorValue, String> {
    if value.fract() == 0.0 && (0.0..=255.0).contains(&value) {
        Ok(ColorValue::Indexed(value as u8))
    } else {
        Err(format!(
            "ANSI color index must be an integer from 0 to 255: {}",
            js_number(value)
        ))
    }
}

/// The upstream `parseColor` for a string. The empty string, meaning the terminal default, is handled
/// before this, as the upstream theme loader does.
pub(crate) fn parse(value: &str) -> Result<ColorValue, String> {
    if let Some(rgb) = parse_hex(value) {
        Ok(ColorValue::Rgb(rgb))
    } else if let Some((lightness, chroma, hue)) = oklch_arguments(value) {
        finite(lightness, "l")?;
        finite(chroma, "c")?;
        finite(hue, "h")?;
        unit(lightness, "l")?;
        if chroma < 0.0 {
            return Err(format!("c must not be negative: {}", js_number(chroma)));
        }
        Ok(ColorValue::Oklch {
            lightness,
            rgb: palette::oklab::oklch(lightness, chroma, hue),
        })
    } else if let Some((hue, saturation, lightness)) = okhsl_arguments(value) {
        finite(hue, "h")?;
        finite(saturation, "s")?;
        finite(lightness, "l")?;
        unit(saturation, "s")?;
        unit(lightness, "l")?;
        Ok(ColorValue::Rgb(palette::oklab::okhsl(
            hue, saturation, lightness,
        )))
    } else {
        Err(format!("Invalid color value: {value}"))
    }
}

fn finite(value: f64, name: &str) -> Result<(), String> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(format!("{name} must be finite"))
    }
}

fn unit(value: f64, name: &str) -> Result<(), String> {
    if (0.0..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{name} must be between 0 and 1: {}",
            js_number(value)
        ))
    }
}

/// `/^#([\da-f]{3}|[\da-f]{6})$/i`
fn parse_hex(value: &str) -> Option<Rgb> {
    let digits = value.strip_prefix('#')?;
    if !matches!(digits.len(), 3 | 6) || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let width = digits.len() / 3;
    let channel = |index: usize| {
        let channel = u8::from_str_radix(&digits[index * width..(index + 1) * width], 16).ok()?;
        Some(if width == 1 { channel * 17 } else { channel })
    };
    Some([channel(0)?, channel(1)?, channel(2)?])
}

/// The upstream `OKLCH_PATTERN`, `/^oklch\(\s*(N)(%)?\s+(N)\s+(N)(?:deg)?\s*\)$/i`, with the lightness
/// percentage applied.
fn oklch_arguments(value: &str) -> Option<(f64, f64, f64)> {
    let mut scanner = Scanner::function(value, "oklch")?;
    let mut lightness = scanner.number()?;
    if scanner.literal("%") {
        lightness /= 100.0;
    }
    scanner.separator()?;
    let chroma = scanner.number()?;
    scanner.separator()?;
    let hue = scanner.number()?;
    scanner.literal("deg");
    scanner.finish()?;
    Some((lightness, chroma, hue))
}

/// The upstream `OKHSL_PATTERN`, `/^okhsl\(\s*(N)(?:deg)?\s+(N)(%)?\s+(N)(%)?\s*\)$/i`, with the
/// percentages applied.
fn okhsl_arguments(value: &str) -> Option<(f64, f64, f64)> {
    let mut scanner = Scanner::function(value, "okhsl")?;
    let hue = scanner.number()?;
    scanner.literal("deg");
    scanner.separator()?;
    let mut saturation = scanner.number()?;
    if scanner.literal("%") {
        saturation /= 100.0;
    }
    scanner.separator()?;
    let mut lightness = scanner.number()?;
    if scanner.literal("%") {
        lightness /= 100.0;
    }
    scanner.finish()?;
    Some((hue, saturation, lightness))
}

/// A left-to-right matcher for the two upstream color function patterns. Each optional part of those
/// patterns is followed by something it cannot start, so matching greedily never needs the
/// backtracking a regular expression would do.
struct Scanner<'a>(&'a str);

impl<'a> Scanner<'a> {
    /// The arguments of `name(…)`, with `name` matched case-insensitively and leading `\s*`
    /// skipped.
    fn function(value: &'a str, name: &str) -> Option<Self> {
        let bytes = value.as_bytes();
        if bytes.len() <= name.len()
            || !bytes[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            || bytes[name.len()] != b'('
        {
            return None;
        }
        let mut scanner = Self(value[name.len() + 1..].strip_suffix(')')?);
        scanner.spaces();
        Some(scanner)
    }

    /// `\s*`, with JavaScript's definition of whitespace.
    fn spaces(&mut self) -> usize {
        let rest = self.0.trim_start_matches(super::is_js_space);
        let skipped = self.0.len() - rest.len();
        self.0 = rest;
        skipped
    }

    /// `\s+`
    fn separator(&mut self) -> Option<()> {
        (self.spaces() > 0).then_some(())
    }

    /// `\s*$`
    fn finish(mut self) -> Option<()> {
        self.spaces();
        self.0.is_empty().then_some(())
    }

    /// An optional ASCII literal, matched case-insensitively.
    fn literal(&mut self, literal: &str) -> bool {
        let bytes = self.0.as_bytes();
        let matched = bytes.len() >= literal.len()
            && bytes[..literal.len()].eq_ignore_ascii_case(literal.as_bytes());
        if matched {
            self.0 = &self.0[literal.len()..];
        }
        matched
    }

    /// `[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?`, converted as `Number.parseFloat` does.
    fn number(&mut self) -> Option<f64> {
        let bytes = self.0.as_bytes();
        let digits = |from: usize| {
            bytes.get(from..).map_or(0, |rest| {
                rest.iter().take_while(|byte| byte.is_ascii_digit()).count()
            })
        };
        let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
        let whole = digits(end);
        end += whole;
        if bytes.get(end) == Some(&b'.') {
            let fraction = digits(end + 1);
            if whole == 0 && fraction == 0 {
                return None;
            }
            end += 1 + fraction;
        } else if whole == 0 {
            return None;
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent = digits(end + 1 + sign);
            if exponent > 0 {
                end += 1 + sign + exponent;
            }
        }
        let (number, rest) = self.0.split_at(end);
        self.0 = rest;
        number.parse().ok()
    }
}

/// The xterm colors the upstream `indexedToRgb` assumes for palette indexes.
fn indexed_rgb(index: u8) -> Rgb {
    const BASIC: [Rgb; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match index {
        0..=15 => BASIC[usize::from(index)],
        16..=231 => {
            let cube = usize::from(index - 16);
            [CUBE[cube / 36], CUBE[cube % 36 / 6], CUBE[cube % 6]]
        }
        _ => [8 + (index - 232) * 10; 3],
    }
}

/// JavaScript's `Number.prototype.toString()`, for numbers quoted in the upstream error messages.
pub(crate) fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value == 0.0 {
        return "0".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value < 0.0 {
        return format!("-{}", js_number(-value));
    }
    // Both Rust's `{:e}` and ECMAScript use the shortest digits that round-trip.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("LowerExp always writes an exponent");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent
        .parse()
        .expect("LowerExp writes an integer exponent");
    let count = digits.len() as i32;
    let point = exponent + 1;
    if count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if 0 < point && point <= 21 {
        let (whole, fraction) = digits.split_at(point as usize);
        format!("{whole}.{fraction}")
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat(-point as usize))
    } else {
        let (first, rest) = digits.split_at(1);
        let point = if rest.is_empty() { "" } else { "." };
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{first}{point}{rest}e{sign}{}", exponent.abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_messages_use_javascript_formatting() {
        for (value, expected) in [
            (1.5, "1.5"),
            (2.0, "2"),
            (-0.1, "-0.1"),
            (1.01, "1.01"),
            (1e19, "10000000000000000000"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.25e-7, "1.25e-7"),
            (123456.789, "123456.789"),
            (-0.0, "0"),
            (0.1 + 0.2, "0.30000000000000004"),
        ] {
            assert_eq!(js_number(value), expected, "{value}");
        }
    }

    #[test]
    fn palette_indexes_map_to_xterm_colors() {
        assert_eq!(indexed_rgb(9), [255, 0, 0]);
        assert_eq!(indexed_rgb(16), [0, 0, 0]);
        assert_eq!(indexed_rgb(59), [95, 95, 95]);
        assert_eq!(indexed_rgb(231), [255, 255, 255]);
        assert_eq!(indexed_rgb(232), [8, 8, 8]);
        assert_eq!(indexed_rgb(255), [238, 238, 238]);
    }

    #[test]
    fn color_functions_need_their_exact_shape() {
        assert!(oklch_arguments("oklch(0.5 0.1 120deg)").is_some());
        assert!(oklch_arguments("oklch(0.5 0.1 120deg").is_none());
        assert!(oklch_arguments("oklch(0.5 0.1 120)x").is_none());
        assert!(oklch_arguments("oklc\u{e9}(0.5 0.1 120)").is_none());
        assert!(okhsl_arguments("okhsl(1e 2 3)").is_none());
        assert!(okhsl_arguments("okhsl(. 2 3)").is_none());
        assert_eq!(
            okhsl_arguments("okhsl(-1.e+1deg 50% .5)"),
            Some((-10.0, 0.5, 0.5))
        );
    }
}
