use super::*;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

#[test]
fn a_path_inside_the_project_base_is_recorded_relative_to_it() {
    let base = Path::new("/repo");
    assert_eq!(
        PathRef::new(Path::new("/repo/tools/./server.sh"), base),
        Ok(PathRef::Project("tools/server.sh".into()))
    );
    assert_eq!(
        PathRef::new(Path::new("/repo/sub/../bin/x"), base),
        Ok(PathRef::Project("sub/../bin/x".into())),
        "the kernel resolves .., so it stays"
    );
    assert_eq!(
        PathRef::new(Path::new("/repo"), base),
        Ok(PathRef::Project(String::new()))
    );
    assert_eq!(
        PathRef::new(Path::new("/repository/x"), base),
        Ok(PathRef::Absolute("/repository/x".into())),
        "a prefix of a component is not inside"
    );
    assert_eq!(
        PathRef::new(Path::new("/usr/./bin/node"), base),
        Ok(PathRef::Absolute("/usr/bin/node".into()))
    );
    assert_eq!(
        PathRef::new(Path::new(OsStr::from_bytes(b"/repo/\xff")), base),
        Err(NotUtf8)
    );
    assert_eq!(
        serde_json::to_string(&PathRef::Project("a".into())).unwrap(),
        r#"{"project":"a"}"#
    );
    assert_eq!(
        serde_json::to_string(&ResourceKind::McpStdio).unwrap(),
        r#""mcp_stdio""#
    );
}

#[test]
fn display_text_replaces_controls_and_bounds_its_length() {
    assert_eq!(display_text("a\u{1b}[31mb\n", 64), "a\u{fffd}[31mb\u{fffd}");
    assert_eq!(display_text("abcdef", 6), "abcdef");
    assert_eq!(display_text("abcdefg", 6), "abc…");
    // The cut never splits a character.
    assert_eq!(display_text("aé€xyz", 7), "aé…");
    assert!(display_text(&"€".repeat(100), 128).len() <= 128);
}

#[test]
fn display_name_escapes_what_debug_escapes_and_keeps_names_apart() {
    assert_eq!(display_name("notes"), "notes");
    assert_eq!(display_name("my-server_2"), "my-server_2");
    assert_eq!(display_name("a\u{1b}[2Jb"), "a\\u{1b}[2Jb");
    assert_eq!(display_name("a\nb\t"), "a\\nb\\t");
    assert_eq!(display_name("bad name"), "bad name");
    assert_eq!(display_name("say \"hi\""), "say \\\"hi\\\"");
    assert_eq!(display_name("é"), "é");
    // A name written as another's escape stays apart from it.
    assert_ne!(display_name("a\\u{1b}"), display_name("a\u{1b}"));
    assert!(!display_name("\u{7f}\u{9b}").chars().any(char::is_control));
}
