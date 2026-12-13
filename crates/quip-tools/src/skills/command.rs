//! The text a `/skill:name` command sends in place of the command, as version
//! 1.8.0 of the reference agent writes it (`_expandSkillCommand` in
//! `dist/core/agent-session.js`, `stripFrontmatter` in
//! `dist/utils/frontmatter.js`). The upstream MIT notice is the license file
//! in the `resources` module's directory.

use super::SkillError;
use crate::js_whitespace;
use std::{borrow::Cow, ops::Range, path::Path};

/// A skill file's instructions as a skill command sends them:
/// `stripFrontmatter(content)` and then `trim()`.
///
/// A leading byte order mark is dropped and CRLF and CR line endings become
/// LF. The result borrows from `markdown` unless line endings had to change.
/// Text that then starts with `---` loses everything up to and including the
/// first later `\n---`, even when more text follows those dashes on their
/// line. Without that closing line, the whole text is the body. The body is
/// trimmed as JavaScript trims.
///
/// The frontmatter's YAML is not read here. Discovery ends the frontmatter at
/// the same line and refuses a file whose YAML is invalid, and loading refuses
/// a file changed since discovery, which is where a YAML error surfaces.
pub fn body(markdown: &str) -> Cow<'_, str> {
    let text = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    if !text.contains('\r') {
        return Cow::Borrowed(&text[body_range(text)]);
    }
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    let range = body_range(&text);
    text.truncate(range.end);
    text.replace_range(..range.start, "");
    Cow::Owned(text)
}

fn body_range(text: &str) -> Range<usize> {
    // The closing line is searched for from index 3, after the opening dashes.
    let start = text.strip_prefix("---").map_or(0, |after| {
        after
            .find("\n---")
            .map_or(0, |end| "---".len() + end + "\n---".len())
    });
    let rest = &text[start..];
    let trimmed = rest.trim_start_matches(js_whitespace);
    let start = start + rest.len() - trimmed.len();
    start..start + trimmed.trim_end_matches(js_whitespace).len()
}

/// The skill block `/skill:name args` sends, byte for byte:
///
/// ```text
/// <skill name="NAME" location="LOCATION">
/// References are relative to BASE_DIR.
///
/// BODY
/// </skill>
/// ```
///
/// followed by a blank line and `args` when `args`, trimmed as JavaScript
/// trims, is not empty. `location` is the skill file's path as discovery found
/// it ([`SkillDescriptor::origin`](super::SkillDescriptor::origin)) and
/// `base_dir` its parent, the reference agent's `filePath` and `baseDir`;
/// `body` is what [`body`] returns.
///
/// The reference agent writes the attributes verbatim. Here a `"` in
/// `location` becomes `&quot;`, so the block still parses as a skill block;
/// every other path gives the same bytes. A name keeps a quote, and its block
/// then reads as plain text. A name or location that is empty or has a newline, or a path
/// that is not UTF-8, cannot be written in a block and is refused.
pub fn invocation_text(
    name: &str,
    location: &Path,
    base_dir: &Path,
    body: &str,
    args: &str,
) -> Result<String, SkillError> {
    const INEXPRESSIBLE: &str = "skill path cannot be expressed in a skill block";
    let expressible = |text: &str| !text.is_empty() && !text.contains('\n');
    let (Some(location), Some(base_dir)) = (location.to_str(), base_dir.to_str()) else {
        return Err(SkillError::Invalid(INEXPRESSIBLE));
    };
    if !expressible(name) || !expressible(location) {
        return Err(SkillError::Invalid(INEXPRESSIBLE));
    }
    let hint = if location.starts_with("quip-resource://") {
        super::RESOURCE_HINT
    } else {
        ""
    };
    let location = location.replace('"', "&quot;");
    let mut text = format!(
        "<skill name=\"{name}\" location=\"{location}\">\nReferences are relative to {base_dir}.{hint}\n\n{body}\n</skill>"
    );
    let args = args.trim_matches(js_whitespace);
    if !args.is_empty() {
        text.push_str("\n\n");
        text.push_str(args);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    fn oracle_body(markdown: &str) -> String {
        body(markdown).into_owned()
    }

    // Each expectation is what the reference agent 1.8.0's
    // `stripFrontmatter(text).trim()` returned for the same text under Node.
    #[test]
    fn bodies_match_the_reference_for_line_endings_marks_and_unclosed_frontmatter() {
        assert_eq!(
            oracle_body("---\r\nname: a\r\ndescription: d\r\n---\r\n\r\nLine one\r\nLine two\r\n"),
            "Line one\nLine two"
        );
        assert_eq!(
            oracle_body("---\rname: a\rdescription: d\r---\rBody\r"),
            "Body"
        );
        assert_eq!(oracle_body("\u{feff}---\nname: a\n---\n Body \n"), "Body");
        assert_eq!(oracle_body("  # Title\n\nText\n"), "# Title\n\nText");
        assert_eq!(
            oracle_body("---\nname: a\ndescription: d\nBody\n"),
            "---\nname: a\ndescription: d\nBody"
        );
        assert_eq!(oracle_body("---\na: b\n...\nBody"), "---\na: b\n...\nBody");
        assert_eq!(oracle_body("---\na: b\n---"), "");
        assert_eq!(oracle_body(""), "");
    }

    #[test]
    fn bodies_match_the_reference_where_its_closing_search_differs_from_yaml() {
        assert_eq!(
            oracle_body("---\na: b\n---trailing\nBody"),
            "trailing\nBody"
        );
        assert_eq!(oracle_body("---\n---\nBody"), "Body");
        assert_eq!(oracle_body("----\nBody\n---\nRest"), "Rest");
        // Only one mark is dropped before the frontmatter check; trimming then
        // drops the second.
        assert_eq!(
            oracle_body("\u{feff}\u{feff}---\na: b\n---\nBody"),
            "---\na: b\n---\nBody"
        );
        assert_eq!(
            oracle_body("---\na: b\n---\n\u{0085}Body\u{3000}\u{feff}"),
            "\u{0085}Body"
        );
    }

    #[test]
    fn bodies_borrow_unless_line_endings_change() {
        assert!(matches!(
            body("\u{feff}---\na: b\n---\nBody\n"),
            Cow::Borrowed("Body")
        ));
        assert!(matches!(body("Body\r\n"), Cow::Owned(text) if text == "Body"));
    }

    // The reference agent 1.8.0's `_expandSkillCommand` returned these for
    // `/skill:fixture` and `/skill:fixture   do it now \n` with this file at
    // this path under Node.
    #[test]
    fn invocation_text_matches_the_reference_byte_for_byte() {
        let markdown = "---\r\nname: fixture\r\ndescription: Fixture skill\r\n---\r\n\r\n# Fixture\r\n\r\nRead `notes.md`.\r\n\r\n";
        let location = Path::new("/tmp/quip-px1-oracle/skills/fixture/SKILL.md");
        let base_dir = location.parent().unwrap();
        let expected = "<skill name=\"fixture\" location=\"/tmp/quip-px1-oracle/skills/fixture/SKILL.md\">\nReferences are relative to /tmp/quip-px1-oracle/skills/fixture.\n\n# Fixture\n\nRead `notes.md`.\n</skill>";
        assert_eq!(
            invocation_text("fixture", location, base_dir, &body(markdown), "").unwrap(),
            expected
        );
        assert_eq!(
            invocation_text(
                "fixture",
                location,
                base_dir,
                &body(markdown),
                "  do it now \n"
            )
            .unwrap(),
            format!("{expected}\n\ndo it now")
        );
        assert_eq!(
            invocation_text("fixture", location, base_dir, "", "\u{3000}\u{feff}").unwrap(),
            "<skill name=\"fixture\" location=\"/tmp/quip-px1-oracle/skills/fixture/SKILL.md\">\nReferences are relative to /tmp/quip-px1-oracle/skills/fixture.\n\n\n</skill>"
        );
    }

    #[test]
    fn a_quote_is_escaped_in_the_location_but_kept_in_the_name() {
        let location = Path::new("/tmp/say \"hi\"/SKILL.md");
        let text =
            invocation_text("hi", location, location.parent().unwrap(), "Body", "now").unwrap();
        assert_eq!(
            text,
            "<skill name=\"hi\" location=\"/tmp/say &quot;hi&quot;/SKILL.md\">\nReferences are relative to /tmp/say \"hi\".\n\nBody\n</skill>\n\nnow"
        );
        assert_eq!(
            quip_types::skill_block::parse_skill_block(&text),
            Some(quip_types::skill_block::SkillBlock {
                name: "hi",
                location: "/tmp/say &quot;hi&quot;/SKILL.md",
                content: "References are relative to /tmp/say \"hi\".\n\nBody",
                args: Some("now"),
            })
        );

        let text = invocation_text(
            "say \"hi\"",
            Path::new("/s/SKILL.md"),
            Path::new("/s"),
            "Body",
            "",
        )
        .unwrap();
        assert_eq!(
            text,
            "<skill name=\"say \"hi\"\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nBody\n</skill>"
        );
        assert_eq!(quip_types::skill_block::parse_skill_block(&text), None);
    }

    #[test]
    fn names_and_paths_a_block_cannot_hold_are_refused() {
        let refused = |name: &str, location: &Path, base_dir: &Path| {
            matches!(
                invocation_text(name, location, base_dir, "Body", ""),
                Err(SkillError::Invalid(message))
                    if message == "skill path cannot be expressed in a skill block"
            )
        };
        let location = Path::new("/s/SKILL.md");
        let base_dir = Path::new("/s");
        assert!(refused("a", Path::new("/s\n/SKILL.md"), Path::new("/s\n")));
        assert!(refused("a\nb", location, base_dir));
        assert!(refused("", location, base_dir));
        assert!(refused("a", Path::new(""), base_dir));
        let invalid = Path::new(OsStr::from_bytes(b"/s\xff/SKILL.md"));
        assert!(refused("a", invalid, invalid.parent().unwrap()));
        assert!(refused(
            "a",
            location,
            Path::new(OsStr::from_bytes(b"/s\xff"))
        ));
    }
}
