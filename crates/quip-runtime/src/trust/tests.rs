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
