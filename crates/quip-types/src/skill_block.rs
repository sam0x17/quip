//! Recognize the user text that Pi 1.8.0's `/skill:name` command sends, so
//! clients and exports can show it as a skill block. The command's split and
//! the error for a skill that could not be read are here too, so the daemon
//! that expands the command and the clients that send it agree on both.
//!
//! [`parse_skill_block`] ports Pi's `parseSkillBlock`
//! (`dist/core/agent-session.js`) and its regular expression
//! `^<skill name="([^"]+)" location="([^"]+)">\n([\s\S]*?)\n<\/skill>(?:\n\n([\s\S]+))?$`
//! without a regex engine. See PI-LICENSE in this directory for the upstream
//! MIT notice.

/// The parts of a message that a `/skill:name` command expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillBlock<'a> {
    pub name: &'a str,
    /// The skill file's path as the block names it.
    pub location: &'a str,
    /// Everything between the opening line and the closing `</skill>`: the
    /// base-directory line, a blank line and the skill's instructions.
    pub content: &'a str,
    /// The command's arguments, which Pi shows as a separate user message.
    /// Trimmed as JavaScript trims; `None` when nothing is left.
    pub args: Option<&'a str>,
}

/// A skill block's opening line, which is all a truncated preview may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillHeader<'a> {
    pub name: &'a str,
    pub location: &'a str,
}

const CLOSE: &str = "\n</skill>";

/// Split `/skill:name args` as Pi's `_expandSkillCommand` does: `None` unless
/// `input` starts with `/skill:`. The name runs to the first space, U+0020
/// only, so a tab or a newline stays part of it, and the arguments are the
/// rest, untrimmed.
pub fn split_skill_command(input: &str) -> Option<(&str, &str)> {
    let command = input.strip_prefix("/skill:")?;
    Some(command.split_once(' ').unwrap_or((command, "")))
}

const LOAD_ERROR_NAME: &str = "Skill \"";
const LOAD_ERROR_REASON: &str = "\" could not be loaded: ";

/// The error a daemon answers `/skill:name` with when the skill exists but
/// its file could not be read. Pi reports such an error and then expands
/// the command as a prompt template, or sends it as typed when no template
/// has its name, so a client that recognizes it with [`is_skill_load_error`]
/// does the same, asking for the template with `templates_only`.
pub fn skill_load_error(name: &str, reason: &str) -> String {
    format!("{LOAD_ERROR_NAME}{name}{LOAD_ERROR_REASON}{reason}")
}

/// Whether `message` is the [`skill_load_error`] for the skill `name`.
pub fn is_skill_load_error(name: &str, message: &str) -> bool {
    message
        .strip_prefix(LOAD_ERROR_NAME)
        .and_then(|rest| rest.strip_prefix(name))
        .is_some_and(|rest| rest.starts_with(LOAD_ERROR_REASON))
}

/// Match the whole of `text` as Pi's skill-block pattern does.
///
/// The content ends at the first `\n</skill>` that is followed by the end of
/// the text, or by a blank line and at least one more character, which become
/// the arguments. So content can contain `</skill>` lines, and arguments can
/// too once the content has ended.
pub fn parse_skill_block(text: &str) -> Option<SkillBlock<'_>> {
    let (header, rest) = opening(text)?;
    let body = rest.strip_prefix('\n')?;
    let mut from = 0;
    while let Some(found) = body[from..].find(CLOSE) {
        let end = from + found;
        let after = &body[end + CLOSE.len()..];
        let args = if after.is_empty() {
            Some(None)
        } else {
            after
                .strip_prefix("\n\n")
                .filter(|args| !args.is_empty())
                .map(Some)
        };
        if let Some(args) = args {
            return Some(SkillBlock {
                name: header.name,
                location: header.location,
                content: &body[..end],
                args: args.map(js_trim).filter(|args| !args.is_empty()),
            });
        }
        // `\n` is one byte, so the next search starts on a character boundary.
        from = end + 1;
    }
    None
}

/// Match only the first line of `text`, up to its first `\n` or the end of a
/// preview cut short there, against the opening of Pi's pattern. A name or
/// location that continues onto another line does not match.
pub fn parse_skill_header(text: &str) -> Option<SkillHeader<'_>> {
    let line = text.split_once('\n').map_or(text, |(line, _)| line);
    match opening(line)? {
        (header, "") => Some(header),
        _ => None,
    }
}

/// `<skill name="([^"]+)" location="([^"]+)">`, returning the text after it.
/// Neither attribute can contain a quote, so each ends at the next one.
fn opening(text: &str) -> Option<(SkillHeader<'_>, &str)> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(" location=\"")?;
    let (location, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix('>')?;
    (!name.is_empty() && !location.is_empty()).then_some((SkillHeader { name, location }, rest))
}

/// Whether `c` is JavaScript whitespace, which `String.prototype.trim`
/// removes: Unicode `White_Space` except U+0085, plus U+FEFF. Pi trims skill
/// blocks' arguments, skill bodies and prompt templates with it.
pub fn is_js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}'
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block<'a>(
        name: &'a str,
        location: &'a str,
        content: &'a str,
        args: Option<&'a str>,
    ) -> Option<SkillBlock<'a>> {
        Some(SkillBlock {
            name,
            location,
            content,
            args,
        })
    }

    // Each expectation is what Pi 1.8.0's own `parseSkillBlock` returned for
    // the same text under Node, with `userMessage` as `args`.
    #[test]
    fn blocks_match_pi_with_and_without_args() {
        assert_eq!(
            parse_skill_block(
                "<skill name=\"fixture\" location=\"/p/SKILL.md\">\nReferences are relative to /p.\n\nBody\n</skill>"
            ),
            block(
                "fixture",
                "/p/SKILL.md",
                "References are relative to /p.\n\nBody",
                None
            )
        );
        assert_eq!(
            parse_skill_block(
                "<skill name=\"fixture\" location=\"/p/SKILL.md\">\nReferences are relative to /p.\n\nBody\n</skill>\n\n  do it\u{3000}\n"
            ),
            block(
                "fixture",
                "/p/SKILL.md",
                "References are relative to /p.\n\nBody",
                Some("do it")
            )
        );
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/l\">\n\n</skill>"),
            block("a", "/l", "", None)
        );
        assert_eq!(
            parse_skill_block("<skill name=\"ü-🦀\" location=\"/ü/SKILL.md\">\n終\n</skill>\n\n🦀"),
            block("ü-🦀", "/ü/SKILL.md", "終", Some("🦀"))
        );
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/x&quot;y/SKILL.md\">\nx\n</skill>"),
            block("a", "/x&quot;y/SKILL.md", "x", None)
        );
        // The pattern's attributes may span lines; only the header is limited.
        assert_eq!(
            parse_skill_block("<skill name=\"a\nb\" location=\"/l\">\nx\n</skill>"),
            block("a\nb", "/l", "x", None)
        );
    }

    #[test]
    fn content_ends_at_the_first_close_that_can_end_the_block() {
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/l\">\nx\n</skill>\ny\n</skill>"),
            block("a", "/l", "x\n</skill>\ny", None)
        );
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/l\">\nx\n</skill>\n\nz\n</skill>"),
            block("a", "/l", "x", Some("z\n</skill>"))
        );
    }

    #[test]
    fn args_are_trimmed_as_javascript_trims_them() {
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/l\">\nx\n</skill>\n\n \t\n"),
            block("a", "/l", "x", None)
        );
        assert_eq!(
            parse_skill_block("<skill name=\"a\" location=\"/l\">\nx\n</skill>\n\n\u{0085}"),
            block("a", "/l", "x", Some("\u{0085}"))
        );
        assert_eq!(
            parse_skill_block(
                "<skill name=\"a\" location=\"/l\">\nx\n</skill>\n\n\u{feff}y\u{2029}"
            ),
            block("a", "/l", "x", Some("y"))
        );
    }

    // ECMAScript's WhiteSpace (tab, vertical tab, form feed, U+FEFF and the
    // space separators) and LineTerminator code points, which `\s` and
    // `trim` use.
    #[test]
    fn javascript_whitespace_is_ecmascript_whitespace_and_line_terminators() {
        let ecmascript = [
            '\t', '\n', '\u{b}', '\u{c}', '\r', ' ', '\u{a0}', '\u{1680}', '\u{2000}', '\u{2001}',
            '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}',
            '\u{2009}', '\u{200a}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}',
            '\u{feff}',
        ];
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            assert_eq!(is_js_whitespace(c), ecmascript.contains(&c), "{c:?}");
        }
    }

    #[test]
    fn other_text_does_not_match() {
        for text in [
            "",
            "/skill:a",
            "<skill name=\"a\" location=\"/l\"></skill>",
            "<skill name=\"\" location=\"/l\">\nx\n</skill>",
            "<skill name=\"a\" location=\"\">\nx\n</skill>",
            "<skill name=\"a\" location=\"/l\">\nx\n</skill>\n\n",
            "<skill name=\"a\" location=\"/l\">\nx\n</skill>\nmore",
            "<skill name=\"a\" location=\"/l\">\nx\n</skill>\n",
            " <skill name=\"a\" location=\"/l\">\nx\n</skill>",
            "<skill name='a' location='/l'>\nx\n</skill>",
            "<skill name=\"a\" location=\"/l\">\r\nx\r\n</skill>",
            "<skill name=\"a\" location=\"/x\"y/SKILL.md\">\nx\n</skill>",
            "<skill name=\"a\" location=\"/l\">\nx\n</skill >",
            "<skill name=\"a\" location=\"/l\">\nx",
        ] {
            assert_eq!(parse_skill_block(text), None, "{text:?}");
        }
    }

    // Each expectation is the `skillName` and `args` that Pi 1.8.0's
    // `_expandSkillCommand` computes for the same text, before it trims the
    // arguments.
    #[test]
    fn skill_commands_split_at_the_first_ascii_space() {
        assert_eq!(
            split_skill_command("/skill:fixture do  it "),
            Some(("fixture", "do  it "))
        );
        assert_eq!(split_skill_command("/skill:fixture"), Some(("fixture", "")));
        assert_eq!(split_skill_command("/skill:"), Some(("", "")));
        assert_eq!(split_skill_command("/skill: args"), Some(("", "args")));
        assert_eq!(
            split_skill_command("/skill:a\tb\nc d"),
            Some(("a\tb\nc", "d"))
        );
        assert_eq!(
            split_skill_command("/skill:a\u{3000}b c"),
            Some(("a\u{3000}b", "c"))
        );
        for text in ["/skills:a", " /skill:a", "skill:a", "/Skill:a", "/review x"] {
            assert_eq!(split_skill_command(text), None, "{text:?}");
        }
    }

    #[test]
    fn load_errors_are_recognized_for_their_skill_only() {
        let message = skill_load_error("edit", "skill body exceeds its byte limit");
        assert_eq!(
            message,
            "Skill \"edit\" could not be loaded: skill body exceeds its byte limit"
        );
        assert!(is_skill_load_error("edit", &message));
        assert!(!is_skill_load_error("edi", &message));
        assert!(!is_skill_load_error("edit2", &message));
        assert!(!is_skill_load_error(
            "edit",
            "skill body exceeds its byte limit"
        ));
        assert!(!is_skill_load_error(
            "edit",
            "Skill \"edit\" could not be found"
        ));
        let quoted = skill_load_error("a\" b", "reason");
        assert!(is_skill_load_error("a\" b", &quoted));
        assert!(!is_skill_load_error("a", &quoted));
    }

    #[test]
    fn headers_match_the_first_line_only() {
        let header = Some(SkillHeader {
            name: "fixture",
            location: "/p/SKILL.md",
        });
        assert_eq!(
            parse_skill_header(
                "<skill name=\"fixture\" location=\"/p/SKILL.md\">\nReferences are relative to /p.\n\nBo"
            ),
            header
        );
        assert_eq!(
            parse_skill_header("<skill name=\"fixture\" location=\"/p/SKILL.md\">"),
            header
        );
        for text in [
            "<skill name=\"fixture\" location=\"/p/SKI",
            "<skill name=\"a\nb\" location=\"/l\">\nx\n</skill>",
            "<skill name=\"a\" location=\"/l\nm\">\nx\n</skill>",
            "<skill name=\"a\" location=\"/l\">x\n</skill>",
            "<skill name=\"a\" location=\"/l\">\r\nx",
            "<skill name=\"\" location=\"/l\">\n",
            "text\n<skill name=\"a\" location=\"/l\">\n",
        ] {
            assert_eq!(parse_skill_header(text), None, "{text:?}");
        }
    }
}
