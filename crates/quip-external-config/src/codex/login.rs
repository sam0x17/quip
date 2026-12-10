//! `codex login status`, the explicit-only cross-check (EP §4.1.4, §4.3.4).
//!
//! Codex 0.175 prints the login mode on standard error. Only the leading
//! phrase of the first line is kept: the rest of an API-key line holds a
//! partially masked key, so [`leading_phrase`] drops it as soon as the
//! command finishes, before anything else sees the text.

/// The login modes `codex login status` reports, by their leading phrase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    /// `Logged in using ChatGPT`.
    ChatGpt,
    /// `API key configured`: a key in Codex's own store.
    ApiKey,
    /// `Logged in using access token` or `… personal access token`.
    Token,
    /// `Logged in using Amazon Bedrock …`.
    CloudProvider,
    /// `Not logged in`, exit 1.
    NotLoggedIn,
    /// Anything else, such as a configuration error or a workload identity.
    Other,
}

/// The phrases Quip keeps, longest first where one starts another.
const PHRASES: [(&str, LoginState); 6] = [
    ("Logged in using ChatGPT", LoginState::ChatGpt),
    ("API key configured", LoginState::ApiKey),
    ("Logged in using personal access token", LoginState::Token),
    ("Logged in using access token", LoginState::Token),
    ("Logged in using Amazon Bedrock", LoginState::CloudProvider),
    ("Not logged in", LoginState::NotLoggedIn),
];

/// The known leading phrase of `stderr`'s first line, or `""`. Nothing after
/// the phrase is kept.
pub fn leading_phrase(stderr: &str) -> &'static str {
    let first = stderr.lines().next().unwrap_or_default().trim_start();
    PHRASES
        .iter()
        .find(|(phrase, _)| first.starts_with(phrase))
        .map_or("", |(phrase, _)| phrase)
}

/// The login state from a run's exit status and its kept phrase.
pub fn login_state(status: Option<i32>, phrase: &str) -> LoginState {
    let state = PHRASES
        .iter()
        .find(|(known, _)| *known == phrase)
        .map_or(LoginState::Other, |(_, state)| *state);
    match (state, status) {
        // Codex exits 1 when signed out; another status is a failure that
        // happened to print the phrase.
        (LoginState::NotLoggedIn, Some(1)) => LoginState::NotLoggedIn,
        (LoginState::NotLoggedIn, _) => LoginState::Other,
        (state, Some(0)) => state,
        _ => LoginState::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_leading_phrase_survives() {
        assert_eq!(
            leading_phrase("API key configured - sk-proj-***abcde\nnotice\n"),
            "API key configured"
        );
        assert_eq!(
            leading_phrase("Logged in using ChatGPT\n"),
            "Logged in using ChatGPT"
        );
        assert_eq!(
            leading_phrase("Logged in using personal access token\n"),
            "Logged in using personal access token"
        );
        assert_eq!(
            leading_phrase("Logged in using Amazon Bedrock API key\n"),
            "Logged in using Amazon Bedrock"
        );
        assert_eq!(leading_phrase("Error loading configuration: x\n"), "");
        assert_eq!(leading_phrase(""), "");
        assert_eq!(
            login_state(Some(1), "Not logged in"),
            LoginState::NotLoggedIn
        );
        assert_eq!(
            login_state(Some(0), "API key configured"),
            LoginState::ApiKey
        );
        assert_eq!(
            login_state(Some(1), "API key configured"),
            LoginState::Other
        );
        assert_eq!(login_state(Some(0), ""), LoginState::Other);
        assert_eq!(
            login_state(None, "Logged in using ChatGPT"),
            LoginState::Other
        );
    }
}
