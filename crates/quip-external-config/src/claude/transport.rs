//! The transport rule (CT §3.1, §3.2): whether a resolved Claude login goes
//! to the Messages API directly, through the Claude-session transport
//! (`claude -p`), or to guidance.
//!
//! The rule reads the resolver's reason code, the first credential,
//! endpoint or transport variable that comes from the env block of the
//! user's Claude settings (or their `apiKeyHelper`, when it fills a slot),
//! and Quip's own settings. It runs nothing;
//! [`TransportChoice::Refine`] asks the caller for an explicit
//! `claude auth status --json` check first.

/// `[providers.claude] transport`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportSetting {
    #[default]
    Auto,
    /// Never spawns `claude -p`.
    Direct,
    /// Forces the session transport, even for a usable credential.
    ClaudeSession,
}

/// `[providers.claude.session] enabled`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionEnabled {
    /// On for the subscription kinds; opt-in for the others until a release
    /// records their live smoke (CT §25 D2).
    #[default]
    Auto,
    On,
    /// The kill switch: no `claude -p` at all.
    Off,
}

/// `[providers.claude.session] setting_sources` (CT §3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingSources {
    /// `--setting-sources ""`.
    #[default]
    None,
    /// User settings, with hooks and plugins turned off by an overlay.
    User,
}

/// The session's profile (CT §3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionProfile {
    /// The user's own config dir, where Claude Code finds its login.
    UserConfig,
    /// A Quip-owned config dir under Quip state.
    Isolated,
}

/// Whether this release records the live smoke for the opt-in kinds
/// (`keychain_key`, and before EP slice 3 `helper_not_yet` and
/// `profile_not_yet`). Until it does, `enabled = "auto"` leaves them to
/// guidance.
pub const OPT_IN_SMOKE_RECORDED: bool = false;

/// Quip's transport settings, from its user settings only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportPolicy {
    pub transport: TransportSetting,
    pub enabled: SessionEnabled,
    pub setting_sources: SettingSources,
    /// [`OPT_IN_SMOKE_RECORDED`] outside tests.
    pub opt_in_smoke_recorded: bool,
}

impl Default for TransportPolicy {
    fn default() -> Self {
        Self {
            transport: TransportSetting::Auto,
            enabled: SessionEnabled::Auto,
            setting_sources: SettingSources::None,
            opt_in_smoke_recorded: OPT_IN_SMOKE_RECORDED,
        }
    }
}

/// The resolver's outcome as the rule sees it: a kind, never a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginKind {
    /// A usable credential (the resolver is ready).
    Direct,
    /// An automatic CLI route for a custom endpoint, either selected for
    /// its bearer token or remembered after an earlier refusal.
    Gateway,
    Subscription,
    SetupToken,
    KeychainKey,
    /// `claude.helper_not_yet`, which no resolution gives since EP slice 3
    /// runs `apiKeyHelper`.
    HelperNotYet,
    /// `claude.profile_not_yet`, which no resolution gives since EP slice 3
    /// takes a profile's token from `ant`.
    ProfileNotYet,
    /// `claude.no_usable_credential` before an explicit check.
    NoUsableCredential,
    /// `claude.no_usable_credential` after a check that found nothing the
    /// transport serves.
    Unknown,
    /// `claude.none`: signed out.
    SignedOut,
    /// Refused or unsupported for good: an OAuth-shaped token in a generic
    /// variable, a cloud provider, an invalid base URL.
    NotEligible,
}

impl LoginKind {
    /// The kind for a resolver code; `None` (ready) is [`Self::Direct`].
    pub fn from_code(code: Option<&str>) -> Self {
        match code {
            None => Self::Direct,
            Some(code) => match code {
                "claude.subscription" => Self::Subscription,
                "claude.setup_token" => Self::SetupToken,
                "claude.keychain_key" => Self::KeychainKey,
                "claude.helper_not_yet" => Self::HelperNotYet,
                "claude.profile_not_yet" => Self::ProfileNotYet,
                "claude.no_usable_credential" => Self::NoUsableCredential,
                "claude.none" => Self::SignedOut,
                _ => Self::NotEligible,
            },
        }
    }

    /// The kind after an explicit check refined `no_usable_credential`.
    pub fn refined(state: super::auth_status::LoginState) -> Self {
        use super::auth_status::LoginState;
        match state {
            LoginState::Subscription => Self::Subscription,
            LoginState::KeychainKey => Self::KeychainKey,
            LoginState::SignedOut => Self::SignedOut,
            LoginState::Other => Self::Unknown,
        }
    }

    /// The kinds the transport serves unless switched off.
    pub fn on_by_default(self) -> bool {
        matches!(self, Self::Subscription | Self::SetupToken)
    }

    /// The kind as the status and `quip provider` name it: `subscription`,
    /// `setup_token`, `keychain_key`, …, and `forced` for a usable
    /// credential the transport serves because `transport =
    /// "claude-session"` asks for it.
    pub fn key(self) -> &'static str {
        match self {
            Self::Direct => "forced",
            Self::Gateway => "gateway",
            Self::Subscription => "subscription",
            Self::SetupToken => "setup_token",
            Self::KeychainKey => "keychain_key",
            Self::HelperNotYet => "helper_not_yet",
            Self::ProfileNotYet => "profile_not_yet",
            Self::NoUsableCredential => "no_usable_credential",
            Self::Unknown => "unknown",
            Self::SignedOut => "signed_out",
            Self::NotEligible => "not_eligible",
        }
    }

    /// The login the transport uses, as `/model`, `/login` and `quip
    /// provider show` name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "your Claude Code configuration, forced",
            Self::Gateway => "your Claude Code gateway",
            Self::Subscription => "Claude subscription",
            Self::SetupToken => "Claude subscription token (CLAUDE_CODE_OAUTH_TOKEN)",
            Self::KeychainKey => "API key in Claude Code's credential store",
            Self::HelperNotYet => "apiKeyHelper, run by Claude Code",
            Self::ProfileNotYet => "Anthropic profile, read by Claude Code",
            Self::NoUsableCredential | Self::Unknown => "no login Quip can name",
            Self::SignedOut => "signed out",
            Self::NotEligible => "not usable on this transport",
        }
    }

    /// Model requests across chats when `max_concurrent` is 0 (CT §13): 2
    /// for the subscription kinds, whose plan limits agents and goals
    /// could exhaust, 4 otherwise.
    pub fn default_permits(self) -> u32 {
        if self.on_by_default() { 2 } else { 4 }
    }
}

/// How to run one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SessionPlan {
    pub profile: SessionProfile,
    pub setting_sources: SettingSources,
    /// The one-time notice applies (CT §3.3): subscription kinds only.
    pub notice: bool,
    /// Set when the session loads user settings, with the user-config
    /// profile, because this variable comes from the env block of user
    /// settings, or `apiKeyHelper` from user settings fills a slot, and
    /// the user's `setting_sources` would leave it out:
    /// [`crate::guidance::CLAUDE_SESSION_USER_SETTINGS`].
    pub user_settings: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "transport")]
pub enum TransportChoice {
    /// The Messages API with the resolved credential.
    Direct,
    /// One `claude -p` per model request.
    Session(SessionPlan),
    /// Run `claude auth status --json`, then choose again with
    /// [`LoginKind::refined`].
    Refine,
    /// The resolver's guidance, followed by the hint's sentence if any.
    Guidance { hint: Option<SessionHint> },
}

/// The sentence after the guidance of a kind the transport could serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionHint {
    /// An opt-in kind under `enabled = "auto"`:
    /// [`crate::guidance::CLAUDE_SESSION_AVAILABLE`].
    Available,
    /// The kill switch, `enabled = "off"`:
    /// [`crate::guidance::CLAUDE_SESSION_OFF`].
    Off,
}

impl SessionHint {
    pub fn guidance(self) -> crate::guidance::Guidance {
        match self {
            Self::Available => crate::guidance::CLAUDE_SESSION_AVAILABLE,
            Self::Off => crate::guidance::CLAUDE_SESSION_OFF,
        }
    }
}

/// Chooses the transport. `user_settings` is the first credential, endpoint
/// or transport variable whose value comes from the env block of user
/// settings, or `apiKeyHelper` when the helper of user settings fills a
/// slot (`ClaudeCredentials::session_user_settings`): a session without
/// user setting sources wouldn't see it, and would use another credential or
/// endpoint than the user's `claude`.
pub fn choose(
    kind: LoginKind,
    policy: &TransportPolicy,
    user_settings: Option<&'static str>,
) -> TransportChoice {
    let session_off = policy.enabled == SessionEnabled::Off;
    let forced = policy.transport == TransportSetting::ClaudeSession;
    match kind {
        LoginKind::Direct if forced && !session_off => {
            TransportChoice::Session(plan(kind, policy, user_settings))
        }
        LoginKind::Gateway if !session_off && policy.transport != TransportSetting::Direct => {
            TransportChoice::Session(plan(kind, policy, user_settings))
        }
        LoginKind::Gateway if policy.transport != TransportSetting::Direct => {
            TransportChoice::Guidance {
                hint: Some(SessionHint::Off),
            }
        }
        LoginKind::Direct | LoginKind::Gateway => TransportChoice::Direct,
        LoginKind::NotEligible | LoginKind::SignedOut | LoginKind::Unknown => {
            TransportChoice::Guidance { hint: None }
        }
        _ if policy.transport == TransportSetting::Direct => {
            TransportChoice::Guidance { hint: None }
        }
        LoginKind::NoUsableCredential if session_off => TransportChoice::Guidance { hint: None },
        LoginKind::NoUsableCredential => TransportChoice::Refine,
        _ if session_off => TransportChoice::Guidance {
            hint: Some(SessionHint::Off),
        },
        LoginKind::Subscription | LoginKind::SetupToken => {
            TransportChoice::Session(plan(kind, policy, user_settings))
        }
        _ if policy.enabled == SessionEnabled::On || forced || policy.opt_in_smoke_recorded => {
            TransportChoice::Session(plan(kind, policy, user_settings))
        }
        _ => TransportChoice::Guidance {
            hint: Some(SessionHint::Available),
        },
    }
}

/// The profile and setting sources for an eligible kind (CT §3.1, §3.4).
fn plan(
    kind: LoginKind,
    policy: &TransportPolicy,
    user_settings: Option<&'static str>,
) -> SessionPlan {
    let (profile, setting_sources) = match kind {
        LoginKind::SetupToken | LoginKind::ProfileNotYet => {
            (SessionProfile::Isolated, SettingSources::None)
        }
        // The helper lives in user settings, which the session must load.
        LoginKind::HelperNotYet => (SessionProfile::UserConfig, SettingSources::User),
        _ => (SessionProfile::UserConfig, policy.setting_sources),
    };
    // So does a credential, endpoint or transport value that comes from
    // them, and a usable credential from their helper (forced), or the
    // session would send another credential, or send it elsewhere, than the
    // user's `claude` does. Only the user's own config dir has those
    // settings.
    let (profile, setting_sources, user_settings) = match user_settings {
        Some(variable) if setting_sources == SettingSources::None => (
            SessionProfile::UserConfig,
            SettingSources::User,
            Some(variable),
        ),
        _ => (profile, setting_sources, None),
    };
    SessionPlan {
        profile,
        setting_sources,
        notice: kind.on_by_default(),
        user_settings,
    }
}
