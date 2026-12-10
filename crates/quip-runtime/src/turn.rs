//! Turn preparation that clients without a terminal share.

/// The name of the prompt template a slash command could expand: the word
/// after a leading `/`, up to whitespace other than U+0085 or a U+FEFF.
/// `None` when that word is empty or holds a `/` or a control character.
///
/// Built-in command names pass too: a client with its own commands, as the
/// terminal client has, filters them out.
pub fn template_candidate(input: &str) -> Option<&str> {
    let name = input
        .strip_prefix('/')?
        .split(|ch: char| (ch.is_whitespace() && ch != '\u{0085}') || ch == '\u{feff}')
        .next()?;
    (!name.is_empty() && !name.contains('/') && !name.chars().any(char::is_control)).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::template_candidate;

    #[test]
    fn template_candidates_are_the_first_word_after_a_slash() {
        assert_eq!(template_candidate("/review"), Some("review"));
        assert_eq!(template_candidate("/review main"), Some("review"));
        assert_eq!(template_candidate("/review\tmain"), Some("review"));
        assert_eq!(template_candidate("/review\nmain"), Some("review"));
        assert_eq!(
            template_candidate("/review-λ\u{feff}fixture"),
            Some("review-λ")
        );
        assert_eq!(template_candidate("/Review-λ"), Some("Review-λ"));
        // U+0085 is whitespace to Rust but not to Pi's template split, so it
        // stays in the name, and a control character refuses the name.
        assert_eq!(template_candidate("/review\u{0085}main"), None);
    }

    #[test]
    fn template_candidates_keep_built_in_command_names() {
        assert_eq!(template_candidate("/pause fixture"), Some("pause"));
        assert_eq!(template_candidate("/model"), Some("model"));
        assert_eq!(template_candidate("/reload"), Some("reload"));
    }

    #[test]
    fn inputs_that_name_no_template_have_no_candidate() {
        for input in [
            "",
            "review",
            " /review",
            "/",
            "/ review",
            "//review",
            "/a/b",
            "/\u{feff}x",
        ] {
            assert_eq!(template_candidate(input), None, "{input:?}");
        }
        assert_eq!(template_candidate("/re\u{7}view"), None);
    }
}
