use super::*;

fn key(body: &[u8], code: KeyCode, mods: Mods, kind: Kind, state: State) {
    let Ok(Event::Key(event)) = decode(body) else {
        panic!("expected a key");
    };
    // KeyEvent equality normalizes ASCII case. Inspect the raw fields.
    assert!(event.code == code && event.modifiers == mods);
    assert!(event.kind == kind && event.state == state);
}

fn reject(bodies: &[&[u8]]) {
    for body in bodies {
        assert!(decode(body).is_err());
    }
}

#[test]
fn focus_ss3_and_legacy_function_keys() {
    assert!(decode(b"[I") == Ok(Event::FocusGained));
    assert!(decode(b"[O") == Ok(Event::FocusLost));
    for (body, code) in [
        (b"OA".as_slice(), KeyCode::Up),
        (b"OR", KeyCode::F(3)),
        (b"[[E", KeyCode::F(5)),
        (b"[Q", KeyCode::F(2)),
        (b"[D", KeyCode::Left),
        (b"[H", KeyCode::Home),
        (b"[F", KeyCode::End),
        (b"[11~", KeyCode::F(1)),
        (b"[24~", KeyCode::F(12)),
        (b"[3~", KeyCode::Delete),
    ] {
        key(body, code, Mods::NONE, Kind::Press, State::NONE);
    }
    key(
        b"[Z",
        KeyCode::BackTab,
        Mods::SHIFT,
        Kind::Press,
        State::NONE,
    );
    key(b"[2D", KeyCode::Left, Mods::SHIFT, Kind::Press, State::NONE);
    key(
        b"[;1:3B",
        KeyCode::Down,
        Mods::NONE,
        Kind::Release,
        State::NONE,
    );
    key(
        b"[1;7:2C",
        KeyCode::Right,
        Mods::CONTROL | Mods::ALT,
        Kind::Repeat,
        State::NONE,
    );
    key(
        b"[6;5:3~",
        KeyCode::PageDown,
        Mods::CONTROL,
        Kind::Release,
        State::NONE,
    );
}

#[test]
fn scalar_alternates_and_modifier_bits_are_preserved() {
    key(
        b"[97;2u",
        KeyCode::Char('a'),
        Mods::SHIFT,
        Kind::Press,
        State::NONE,
    );
    key(
        b"[57:40;4u",
        KeyCode::Char('('),
        Mods::ALT,
        Kind::Press,
        State::NONE,
    );
    key(
        b"[97::65;1:2u",
        KeyCode::Char('a'),
        Mods::NONE,
        Kind::Repeat,
        State::NONE,
    );
    key(
        b"[97:65:97;6:3u",
        KeyCode::Char('A'),
        Mods::CONTROL,
        Kind::Release,
        State::NONE,
    );
    key(
        b"[129408u",
        KeyCode::Char('🦀'),
        Mods::NONE,
        Kind::Press,
        State::NONE,
    );
    key(
        b"[49;256u",
        KeyCode::Char('1'),
        Mods::SHIFT | Mods::ALT | Mods::CONTROL | Mods::SUPER | Mods::HYPER | Mods::META,
        Kind::Press,
        State::CAPS_LOCK | State::NUM_LOCK,
    );
}

#[test]
fn raw_mode_and_functional_keys() {
    for (body, code) in [
        (b"[13u".as_slice(), KeyCode::Enter),
        (b"[10u", KeyCode::Char('\n')),
        (b"[9u", KeyCode::Tab),
        (b"[27u", KeyCode::Esc),
        (b"[127u", KeyCode::Backspace),
        (b"[57358u", KeyCode::CapsLock),
        (b"[57376u", KeyCode::F(13)),
        (b"[57398u", KeyCode::F(35)),
        (b"[57428u", KeyCode::Media(Media::Play)),
        (b"[57440u", KeyCode::Media(Media::MuteVolume)),
    ] {
        key(body, code, Mods::NONE, Kind::Press, State::NONE);
    }
    key(
        b"[9;2u",
        KeyCode::BackTab,
        Mods::SHIFT,
        Kind::Press,
        State::NONE,
    );
    key(
        b"[57399u",
        KeyCode::Char('0'),
        Mods::NONE,
        Kind::Press,
        State::KEYPAD,
    );
    key(
        b"[57419u",
        KeyCode::Up,
        Mods::NONE,
        Kind::Press,
        State::KEYPAD,
    );
    key(
        b"[57414;193:3u",
        KeyCode::Enter,
        Mods::NONE,
        Kind::Release,
        State::KEYPAD | State::CAPS_LOCK | State::NUM_LOCK,
    );
    key(
        b"[57449;1:3u",
        KeyCode::Modifier(Modifier::RightAlt),
        Mods::ALT,
        Kind::Release,
        State::NONE,
    );
}

#[test]
fn all_mouse_encodings_report_zero_based_coordinates() {
    for (body, kind, modifiers) in [
        (
            b"[M0!!".as_slice(),
            Mouse::Down(MouseButton::Left),
            Mods::CONTROL,
        ),
        (b"[35;1;1;M", Mouse::Up(MouseButton::Left), Mods::NONE),
        (b"[<2;1;1;m", Mouse::Up(MouseButton::Right), Mods::NONE),
        (
            b"[<45;1;1M",
            Mouse::Drag(MouseButton::Middle),
            Mods::SHIFT | Mods::ALT,
        ),
        (b"[<35;1;1M", Mouse::Moved, Mods::NONE),
        (b"[<64;1;1M", Mouse::ScrollUp, Mods::NONE),
        (b"[<67;1;1M", Mouse::ScrollRight, Mods::NONE),
    ] {
        assert!(
            decode(body)
                == Ok(Event::Mouse(MouseEvent {
                    kind,
                    column: 0,
                    row: 0,
                    modifiers
                }))
        );
    }
    let Ok(Event::Mouse(event)) = decode(b"[<0;65535;31M") else {
        panic!("expected a mouse event");
    };
    assert!(event.column == 65534 && event.row == 30);
}

#[test]
fn bad_coordinates_buttons_and_lengths_are_rejected() {
    reject(&[
        b"[M",
        b"[M !!x",
        b"[M\x1f!!",
        b"[M  !",
        b"[M ! ",
        b"[31;1;1M",
        b"[32;1;1m",
        b"[32;0;1M",
        b"[<0;1;0M",
        b"[<0;1;65536M",
        b"[<128;1;1M",
        b"[<256;1;1M",
        b"[<64;1;1m",
        b"[<0;1;1;2M",
        b"[<0;1;1;;M",
        b"[<0;+1;2M",
        b"[<0;1;M",
        b"[<0;\xff;1M",
    ]);
}

#[test]
fn invalid_fields_must_never_default_to_an_enter_press() {
    reject(&[
        b"[13;u",
        b"[13;:2u",
        b"[13;0u",
        b"[13;257u",
        b"[13;1:u",
        b"[13;1:0u",
        b"[13;1:4u",
        b"[13;1:1:2u",
        b"[13;1;13u",
        b"[13;1\xffu",
        b"[+13u",
        b"[13:65u",
        b"[57414;255:9u",
        b"[97:13;2u",
        b"[97::u",
        b"[97:65:66:67u",
        b"[97:55296u",
        b"[55296u",
        b"[1114112u",
        b"[9999999999999u",
    ]);
}

#[test]
fn rejects_paste_markers_reports_and_unknown_or_partial_sequences() {
    reject(&[
        b"", b"[", b"O", b"OAQ", b"\x1b[A", b"[[F", b"[IA", b"[1;5R", b"[?1u", b"[?1;2c", b"[200~",
        b"[201~", b"[1;5:9A", b"[2;5A", b"[;A", b"[13;0~", b"[1;1;2~", b"[3;1:4~", b"[A~", b"[Zx",
    ]);
}
