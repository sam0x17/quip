//! Decode a complete escape body in raw mode. The reader handles framing,
//! pastes, terminal reports and the initial ESC. Invalid fields reject the
//! whole event, including a key with an unrecognized press or release type.

// Key and mouse mappings adapted from crossterm 0.29.0,
// src/event/sys/unix/parse.rs. Recheck them on dependency upgrades.
//
// MIT License
//
// Copyright (c) 2019 Timon
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use super::Rejected;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind as Kind, KeyEventState as State, KeyModifiers as Mods,
    MediaKeyCode as Media, ModifierKeyCode as Modifier, MouseButton, MouseEvent,
    MouseEventKind as Mouse,
};

pub(super) fn decode(body: &[u8]) -> Result<Event, Rejected> {
    match body {
        b"[I" => Ok(Event::FocusGained),
        b"[O" => Ok(Event::FocusLost),
        b"[Z" => Ok(Event::Key(KeyEvent::new(KeyCode::BackTab, Mods::SHIFT))),
        [b'O', key] => Ok(Event::Key(named(*key)?.into())),
        [b'[', b'[', f @ b'A'..=b'E'] => Ok(Event::Key(KeyCode::F(1 + f - b'A').into())),
        [b'[', b'M', button, x, y] => mouse(
            button.checked_sub(32).ok_or(Rejected)?,
            u16::from(*x).checked_sub(32).ok_or(Rejected)?,
            u16::from(*y).checked_sub(32).ok_or(Rejected)?,
            false,
        ),
        [b'[', args @ .., last] => {
            let args = std::str::from_utf8(args).map_err(|_| Rejected)?;
            match last {
                b'M' | b'm' => mouse_report(args, *last == b'm'),
                _ => keyboard(args, *last),
            }
        }
        _ => Err(Rejected),
    }
}

fn number(field: &str) -> Result<u32, Rejected> {
    // Even the largest Unicode scalar fits in seven decimal digits.
    if field.is_empty() || field.len() > 7 || !field.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Rejected);
    }
    field.parse().map_err(|_| Rejected)
}

fn keyboard(args: &str, last: u8) -> Result<Event, Rejected> {
    let (value, flags) = match args.split_once(';') {
        Some(pair) => pair,
        None if matches!(last, b'u' | b'~') => (args, "1"),
        None if args.is_empty() => ("", "1"),
        // Legacy abbreviated modifier, for example CSI 2 D.
        None if args.len() == 1 => ("", args),
        None => return Err(Rejected),
    };
    let (mut mods, kind, mut state) = modifiers(flags)?;
    let code = match last {
        b'u' => unicode_key(value, &mut mods, &mut state)?,
        b'~' => tilde(number(value)?)?,
        // A numbered CSI R can be a cursor report. F3 also has SS3 R.
        b'R' if !args.starts_with(';') => return Err(Rejected),
        _ if matches!(value, "" | "1") => named(last)?,
        _ => return Err(Rejected),
    };
    Ok(Event::Key(KeyEvent::new_with_kind_and_state(
        code, mods, kind, state,
    )))
}

fn modifiers(field: &str) -> Result<(Mods, Kind, State), Rejected> {
    let (mask, kind) = match field.split_once(':') {
        None => (field, Kind::Press),
        Some((mask, "1")) => (mask, Kind::Press),
        Some((mask, "2")) => (mask, Kind::Repeat),
        Some((mask, "3")) => (mask, Kind::Release),
        _ => return Err(Rejected),
    };
    let bits = number(mask)?.checked_sub(1).ok_or(Rejected)?;
    if bits > 255 {
        return Err(Rejected);
    }
    let mut mods = Mods::NONE;
    mods.set(Mods::SHIFT, bits & 1 != 0);
    mods.set(Mods::ALT, bits & 2 != 0);
    mods.set(Mods::CONTROL, bits & 4 != 0);
    mods.set(Mods::SUPER, bits & 8 != 0);
    mods.set(Mods::HYPER, bits & 16 != 0);
    mods.set(Mods::META, bits & 32 != 0);
    let mut state = State::NONE;
    state.set(State::CAPS_LOCK, bits & 64 != 0);
    state.set(State::NUM_LOCK, bits & 128 != 0);
    Ok((mods, kind, state))
}

fn named(key: u8) -> Result<KeyCode, Rejected> {
    Ok(match key {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'F' => KeyCode::End,
        b'H' => KeyCode::Home,
        b'P'..=b'S' => KeyCode::F(1 + key - b'P'),
        _ => return Err(Rejected),
    })
}

fn tilde(value: u32) -> Result<KeyCode, Rejected> {
    let key = u8::try_from(value).map_err(|_| Rejected)?;
    Ok(match key {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        11..=15 => KeyCode::F(key - 10),
        17..=21 => KeyCode::F(key - 11),
        23..=26 => KeyCode::F(key - 12),
        28..=29 => KeyCode::F(key - 15),
        31..=34 => KeyCode::F(key - 17),
        _ => return Err(Rejected),
    })
}

fn scalar(field: &str) -> Result<char, Rejected> {
    char::from_u32(number(field)?).ok_or(Rejected)
}

fn unicode_key(field: &str, mods: &mut Mods, state: &mut State) -> Result<KeyCode, Rejected> {
    let (primary, alternatives) = field.split_once(':').unzip();
    let ch = scalar(primary.unwrap_or(field))?;
    let mut code = functional(ch, mods, state);
    if let Some(alternatives) = alternatives {
        // Kitty allows an absent shifted key before the base layout key.
        // Associated text needs a separate input path and is never enabled.
        if !matches!(code, KeyCode::Char(c) if !c.is_control()) {
            return Err(Rejected);
        }
        let shifted = match alternatives.split_once(':') {
            Some((shifted, base)) => {
                if scalar(base)?.is_control() {
                    return Err(Rejected);
                }
                if shifted.is_empty() {
                    return Ok(code);
                }
                shifted
            }
            None => alternatives,
        };
        let shifted = scalar(shifted)?;
        if shifted.is_control() {
            return Err(Rejected);
        }
        if mods.contains(Mods::SHIFT) {
            code = KeyCode::Char(shifted);
            mods.remove(Mods::SHIFT);
        }
    }
    Ok(code)
}

fn functional(ch: char, mods: &mut Mods, state: &mut State) -> KeyCode {
    use KeyCode as K;
    let n = ch as u32;
    if (57399..=57427).contains(&n) {
        state.insert(State::KEYPAD);
    }
    match n {
        9 if mods.contains(Mods::SHIFT) => K::BackTab,
        9 => K::Tab,
        13 => K::Enter,
        27 => K::Esc,
        127 => K::Backspace,
        57358 => K::CapsLock,
        57359 => K::ScrollLock,
        57360 => K::NumLock,
        57361 => K::PrintScreen,
        57362 => K::Pause,
        57363 => K::Menu,
        57376..=57398 => K::F(13 + (n - 57376) as u8),
        57399..=57408 => K::Char(char::from(b'0' + (n - 57399) as u8)),
        57409 => K::Char('.'),
        57410 => K::Char('/'),
        57411 => K::Char('*'),
        57412 => K::Char('-'),
        57413 => K::Char('+'),
        57414 => K::Enter,
        57415 => K::Char('='),
        57416 => K::Char(','),
        57417 => K::Left,
        57418 => K::Right,
        57419 => K::Up,
        57420 => K::Down,
        57421 => K::PageUp,
        57422 => K::PageDown,
        57423 => K::Home,
        57424 => K::End,
        57425 => K::Insert,
        57426 => K::Delete,
        57427 => K::KeypadBegin,
        57428 => K::Media(Media::Play),
        57429 => K::Media(Media::Pause),
        57430 => K::Media(Media::PlayPause),
        57431 => K::Media(Media::Reverse),
        57432 => K::Media(Media::Stop),
        57433 => K::Media(Media::FastForward),
        57434 => K::Media(Media::Rewind),
        57435 => K::Media(Media::TrackNext),
        57436 => K::Media(Media::TrackPrevious),
        57437 => K::Media(Media::Record),
        57438 => K::Media(Media::LowerVolume),
        57439 => K::Media(Media::RaiseVolume),
        57440 => K::Media(Media::MuteVolume),
        57441..=57454 => {
            let (key, flag) = match n {
                57441 => (Modifier::LeftShift, Mods::SHIFT),
                57442 => (Modifier::LeftControl, Mods::CONTROL),
                57443 => (Modifier::LeftAlt, Mods::ALT),
                57444 => (Modifier::LeftSuper, Mods::SUPER),
                57445 => (Modifier::LeftHyper, Mods::HYPER),
                57446 => (Modifier::LeftMeta, Mods::META),
                57447 => (Modifier::RightShift, Mods::SHIFT),
                57448 => (Modifier::RightControl, Mods::CONTROL),
                57449 => (Modifier::RightAlt, Mods::ALT),
                57450 => (Modifier::RightSuper, Mods::SUPER),
                57451 => (Modifier::RightHyper, Mods::HYPER),
                57452 => (Modifier::RightMeta, Mods::META),
                57453 => (Modifier::IsoLevel3Shift, Mods::NONE),
                _ => (Modifier::IsoLevel5Shift, Mods::NONE),
            };
            mods.insert(flag);
            K::Modifier(key)
        }
        _ => K::Char(ch),
    }
}

fn mouse_report(args: &str, release: bool) -> Result<Event, Rejected> {
    let sgr = args.strip_prefix('<');
    if release && sgr.is_none() {
        return Err(Rejected);
    }
    let args = sgr.unwrap_or(args);
    let mut fields = args.strip_suffix(';').unwrap_or(args).split(';');
    let mut next = || number(fields.next().ok_or(Rejected)?);
    let mut button = u8::try_from(next()?).map_err(|_| Rejected)?;
    if sgr.is_none() {
        button = button.checked_sub(32).ok_or(Rejected)?;
    }
    let x = u16::try_from(next()?).map_err(|_| Rejected)?;
    let y = u16::try_from(next()?).map_err(|_| Rejected)?;
    if fields.next().is_some() {
        return Err(Rejected);
    }
    mouse(button, x, y, release)
}

fn mouse(button: u8, x: u16, y: u16, release: bool) -> Result<Event, Rejected> {
    let mut modifiers = Mods::NONE;
    modifiers.set(Mods::SHIFT, button & 4 != 0);
    modifiers.set(Mods::ALT, button & 8 != 0);
    modifiers.set(Mods::CONTROL, button & 16 != 0);
    let kind = match button & !(4 | 8 | 16) {
        0 => Mouse::Down(MouseButton::Left),
        1 => Mouse::Down(MouseButton::Middle),
        2 => Mouse::Down(MouseButton::Right),
        3 => Mouse::Up(MouseButton::Left),
        32 => Mouse::Drag(MouseButton::Left),
        33 => Mouse::Drag(MouseButton::Middle),
        34 => Mouse::Drag(MouseButton::Right),
        35 | 96 | 97 => Mouse::Moved,
        64 => Mouse::ScrollUp,
        65 => Mouse::ScrollDown,
        66 => Mouse::ScrollLeft,
        67 => Mouse::ScrollRight,
        _ => return Err(Rejected),
    };
    let kind = match (kind, release) {
        (Mouse::Down(button), true) => Mouse::Up(button),
        (_, true) => return Err(Rejected),
        (kind, false) => kind,
    };
    Ok(Event::Mouse(MouseEvent {
        kind,
        column: x.checked_sub(1).ok_or(Rejected)?,
        row: y.checked_sub(1).ok_or(Rejected)?,
        modifiers,
    }))
}

#[cfg(test)]
mod tests;
