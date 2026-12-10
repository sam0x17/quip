//! `claude auth status --json`, the explicit cross-check, which also
//! settles an Anthropic profile on disk on the route path (EP §4.1.4,
//! §4.2.4 step 3).
//!
//! Only `loggedIn`, `authMethod`, `apiKeySource` and `apiProvider` are read,
//! as labels. Account fields (`email`, `orgId`, `orgName`,
//! `subscriptionType` and the rest) are skipped by the parser and never
//! stored. Values come from the fixtures Claude Code 2.1.340 printed
//! (`fixtures/claude-2.1.340/auth-status`).

use super::settings::plain_label;
use crate::{EnvView, ExplicitQuery, SpawnError, Spawner, scrub::Scrubber};
use serde::Deserialize;
use std::fmt;

/// `authMethod` for a claude.ai subscription login.
pub const AUTH_METHOD_CLAUDE_AI: &str = "claude.ai";
/// `apiKeySource` for a Console key that `/login` keeps in Claude Code's
/// credential store.
pub const API_KEY_SOURCE_LOGIN_MANAGED: &str = "/login managed key";

/// `apiKeySource` values shown as they are; any other value goes through
/// [`plain_label`].
const KNOWN_API_KEY_SOURCES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "apiKeyHelper",
    API_KEY_SOURCE_LOGIN_MANAGED,
    "none",
];

/// The allowlisted fields, as labels.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AuthStatus {
    pub logged_in: bool,
    pub auth_method: String,
    pub api_key_source: Option<String>,
    pub api_provider: Option<String>,
}

/// What a check adds to a `claude.no_usable_credential` verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    /// A claude.ai login: `claude.subscription`.
    Subscription,
    /// A Console key stored by `/login`: `claude.keychain_key`.
    KeychainKey,
    /// Signed out: `claude.none`.
    SignedOut,
    /// Anything else leaves the verdict as it was.
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    logged_in: bool,
    auth_method: String,
    #[serde(default)]
    api_key_source: Option<String>,
    #[serde(default)]
    api_provider: Option<String>,
}

impl AuthStatus {
    /// Parses the JSON object. `None` when it is not one or lacks
    /// `loggedIn` or `authMethod`.
    pub fn parse(stdout: &[u8]) -> Option<Self> {
        let raw: Raw = serde_json::from_slice(stdout).ok()?;
        let api_key_source = raw.api_key_source.map(|source| {
            if KNOWN_API_KEY_SOURCES.contains(&source.as_str()) {
                source
            } else {
                plain_label(&source)
            }
        });
        Some(Self {
            logged_in: raw.logged_in,
            auth_method: plain_label(&raw.auth_method),
            api_key_source,
            api_provider: raw.api_provider.as_deref().map(plain_label),
        })
    }

    pub fn login(&self) -> LoginState {
        if !self.logged_in || self.auth_method == "none" {
            LoginState::SignedOut
        } else if self.auth_method == AUTH_METHOD_CLAUDE_AI {
            LoginState::Subscription
        } else if self.api_key_source.as_deref() == Some(API_KEY_SOURCE_LOGIN_MANAGED) {
            LoginState::KeychainKey
        } else {
            LoginState::Other
        }
    }

    /// `authMethod claude.ai, apiProvider firstParty`, for provenance.
    pub fn label(&self) -> String {
        let mut label = format!("authMethod {}", self.auth_method);
        if let Some(source) = &self.api_key_source {
            label.push_str(&format!(", apiKeySource {source}"));
        }
        if let Some(provider) = &self.api_provider {
            label.push_str(&format!(", apiProvider {provider}"));
        }
        label
    }
}

/// Why a check gave no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthStatusError {
    Spawn(SpawnError),
    /// The command ran but printed no usable JSON. `stderr` is scrubbed and
    /// at most 512 bytes.
    Unreadable {
        status: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for AuthStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "claude auth status: {error}"),
            Self::Unreadable { status, stderr } => {
                f.write_str("claude auth status printed no status")?;
                if let Some(status) = status {
                    write!(f, " (exit status {status})")?;
                }
                let line = stderr.lines().find(|line| !line.trim().is_empty());
                if let Some(line) = line {
                    write!(f, ": {}", line.trim())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for AuthStatusError {}

/// Runs `claude auth status --json` through an explicit spawner and parses
/// it. Any exit status with parseable JSON is an answer: 2.1.340 exits 1
/// when signed out. `scrubber` holds the resolution's secrets
/// (`ClaudeConfig::scrubber`, or [`Scrubber::from_env`] without the
/// `credentials` feature); its stderr is scrubbed with them.
pub fn check(
    spawner: &dyn Spawner,
    env: &EnvView,
    scrubber: &Scrubber<'_>,
) -> Result<AuthStatus, AuthStatusError> {
    let output = spawner
        .run_explicit(ExplicitQuery::ClaudeAuthStatus, env, scrubber)
        .map_err(AuthStatusError::Spawn)?;
    AuthStatus::parse(&output.stdout).ok_or(AuthStatusError::Unreadable {
        status: output.status,
        stderr: output.stderr,
    })
}
