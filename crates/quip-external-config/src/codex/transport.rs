//! The transport rule (CP §3.1-§3.4): whether a resolved Codex provider goes
//! to the Responses API directly, through the Codex pipe (the user's own
//! `codex app-server daemon`), or to guidance.
//!
//! The rule reads the resolver's reason code, Quip's own settings and
//! whether the daemon's control socket is there. It connects to nothing;
//! [`TransportChoice::Refine`] asks the caller to read the login through the
//! pipe (`account/read {refreshToken: false}`) and choose again with
//! [`LoginKind::refined`].

use crate::guidance::{self, Guidance};

/// `[providers.codex] transport`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportSetting {
    /// The Responses API for a usable credential, the pipe for the logins
    /// it serves.
    #[default]
    Auto,
    /// Never connects to the daemon.
    Direct,
    /// Forces the pipe, even for a usable credential: for testing, and for
    /// a provider the direct path refuses on its ChatGPT-host guard (CP §25
    /// D11).
    CodexPipe,
}

impl TransportSetting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Direct => "direct",
            Self::CodexPipe => "codex-pipe",
        }
    }
}

/// Whether the daemon's control socket is there, as the socket checks
/// found it before any connect (CP §3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Daemon {
    /// A trusted socket; whether it answers is the connect's to say.
    Running,
    /// No socket, a stale link, or `/tmp` cleared.
    NotRunning,
    /// A socket Quip won't use (`codex.pipe_socket_untrusted`).
    Untrusted,
}

/// What `account/read` said, as a kind: never more than the login's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountAnswer {
    Chatgpt,
    ApiKey,
    /// Amazon Bedrock or Google Cloud.
    CloudProvider,
    /// A type this Quip doesn't know.
    Unknown,
    /// Codex has no login.
    None,
}

/// The resolver's outcome as the rule sees it: a kind, never a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginKind {
    /// A usable credential: the resolver is ready.
    Direct,
    /// `codex.chatgpt`.
    Chatgpt,
    /// `codex.api_key_login` (CP §25 D12).
    ApiKeyLogin,
    /// `codex.token_login` (CP §25 D12).
    TokenLogin,
    /// `codex.needs_codex_login`, not yet refined.
    NeedsLogin,
    /// `codex.not_logged_in`.
    NotLoggedIn,
    /// `codex.chatgpt_backend`: forced only (CP §25 D11).
    ChatgptBackend,
    /// Every other code: the token guard, a cloud provider, another wire
    /// API, a legacy profile, a missing home, a broken configuration.
    NotEligible,
}

impl LoginKind {
    /// The kind for a resolver code; `None` (ready) is [`Self::Direct`].
    pub fn from_code(code: Option<&str>) -> Self {
        match code {
            None => Self::Direct,
            Some(code) => match code {
                "codex.chatgpt" => Self::Chatgpt,
                "codex.api_key_login" => Self::ApiKeyLogin,
                "codex.token_login" => Self::TokenLogin,
                "codex.needs_codex_login" => Self::NeedsLogin,
                "codex.not_logged_in" => Self::NotLoggedIn,
                "codex.chatgpt_backend" => Self::ChatgptBackend,
                _ => Self::NotEligible,
            },
        }
    }

    /// The kind once the pipe read the login. A type Quip doesn't know
    /// goes to the resolver's guidance, which stays
    /// `codex.needs_codex_login`; a refined kind never asks to refine
    /// again.
    pub fn refined(answer: AccountAnswer) -> Self {
        match answer {
            AccountAnswer::Chatgpt => Self::Chatgpt,
            AccountAnswer::ApiKey => Self::ApiKeyLogin,
            AccountAnswer::None => Self::NotLoggedIn,
            AccountAnswer::CloudProvider | AccountAnswer::Unknown => Self::NotEligible,
        }
    }
}

/// Which login a pipe route uses: the one-time notice is kept per kind, and
/// the default permits follow it (CP §13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipeKind {
    /// A ChatGPT login: usage counts against the plan.
    Chatgpt,
    /// An API key in Codex's own store: billed to the key's owner.
    ApiKeyLogin,
    /// An access-token login.
    TokenLogin,
    /// `transport = "codex-pipe"` for a provider the resolver could serve
    /// itself, or for a ChatGPT-backend provider.
    Forced,
}

impl PipeKind {
    /// The label the notice store keys on.
    pub fn key(self) -> &'static str {
        match self {
            Self::Chatgpt => "chatgpt",
            Self::ApiKeyLogin => "api_key_login",
            Self::TokenLogin => "token_login",
            Self::Forced => "forced",
        }
    }

    /// The login, as `quip provider show` and the model panel name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Chatgpt => "ChatGPT login",
            Self::ApiKeyLogin => "API key in Codex's credential store",
            Self::TokenLogin => "access-token login",
            Self::Forced => "Codex's provider, forced",
        }
    }

    /// Sampling permits across chats when `max_concurrent` is 0: 2 for a
    /// ChatGPT login, whose plan limits agents and goals could exhaust, 4
    /// otherwise (CP §13, §25 D9).
    pub fn default_permits(self) -> u32 {
        match self {
            Self::Chatgpt => 2,
            Self::ApiKeyLogin | Self::TokenLogin | Self::Forced => 4,
        }
    }
}

/// Quip's transport settings, from its user settings only (CP §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePolicy {
    pub transport: TransportSetting,
    /// `[providers.codex.pipe] enabled`: `false` is the kill switch, and
    /// Quip never attaches to the daemon.
    pub enabled: bool,
    /// Quip's `[providers.codex] profile` is set. The daemon's threads
    /// can't take it (Codex 0.175's `thread/start` has no profile, and a
    /// config override can't name one), so they would run on another
    /// provider or base URL than the one Quip resolved: the pipe isn't
    /// used.
    pub profile: bool,
}

impl Default for PipePolicy {
    fn default() -> Self {
        Self {
            transport: TransportSetting::Auto,
            enabled: true,
            profile: false,
        }
    }
}

/// Why a route that would use the pipe can't.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipeBlock {
    /// `codex.pipe_daemon_not_running`: the route is not configured, not
    /// refused (CP §3.3).
    DaemonNotRunning,
    /// `codex.pipe_socket_untrusted`: refused before any connect.
    SocketUntrusted,
    /// `codex.pipe_off`: `transport = "codex-pipe"` with the pipe turned
    /// off.
    Off,
    /// `codex.pipe_profile`: `transport = "codex-pipe"` with Quip's
    /// `[providers.codex] profile` set, which the pipe can't apply.
    Profile,
}

impl PipeBlock {
    /// The reason code and its guidance; `<CODEX_HOME>` is the home's
    /// label.
    pub fn guidance(self) -> Guidance {
        match self {
            Self::DaemonNotRunning => guidance::CODEX_PIPE_DAEMON_NOT_RUNNING,
            Self::SocketUntrusted => guidance::CODEX_PIPE_SOCKET_UNTRUSTED,
            Self::Off => guidance::CODEX_PIPE_OFF,
            Self::Profile => guidance::CODEX_PIPE_PROFILE,
        }
    }

    /// Whether the route is merely not configured, which `enabled = "auto"`
    /// hides, rather than unusable.
    pub fn not_configured(self) -> bool {
        self == Self::DaemonNotRunning
    }
}

/// The sentence after the guidance of a kind the pipe could serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipeHint {
    /// The kill switch is on: [`crate::guidance::CODEX_PIPE_AVAILABLE`].
    Available,
    /// Quip's `[providers.codex] profile` is set:
    /// [`crate::guidance::CODEX_PIPE_PROFILE_HINT`].
    Profile,
}

impl PipeHint {
    pub fn guidance(self) -> Guidance {
        match self {
            Self::Available => guidance::CODEX_PIPE_AVAILABLE,
            Self::Profile => guidance::CODEX_PIPE_PROFILE_HINT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "transport")]
pub enum TransportChoice {
    /// The Responses API with the resolved credential.
    Direct,
    /// The Codex pipe, behind calibration and the per-step audit.
    Pipe { kind: PipeKind },
    /// Read the login through the pipe, then choose again with
    /// [`LoginKind::refined`].
    Refine,
    /// The pipe would serve the route but can't.
    Blocked { block: PipeBlock },
    /// The resolver's guidance, followed by the hint's sentence if any.
    Guidance { hint: Option<PipeHint> },
}

/// Chooses the transport (CP §3.1). `daemon` runs only when the answer
/// depends on it: never for a usable credential under `auto`, a
/// `direct` transport, a turned-off pipe or a profile the pipe can't
/// apply.
pub fn choose(
    kind: LoginKind,
    policy: &PipePolicy,
    daemon: impl FnOnce() -> Daemon,
) -> TransportChoice {
    let forced = policy.transport == TransportSetting::CodexPipe;
    let pipe = |kind: PipeKind, daemon: Daemon| match daemon {
        Daemon::Running => TransportChoice::Pipe { kind },
        Daemon::NotRunning => TransportChoice::Blocked {
            block: PipeBlock::DaemonNotRunning,
        },
        Daemon::Untrusted => TransportChoice::Blocked {
            block: PipeBlock::SocketUntrusted,
        },
    };
    let eligible = match kind {
        LoginKind::Direct | LoginKind::ChatgptBackend if !forced => {
            return match kind {
                LoginKind::Direct => TransportChoice::Direct,
                _ => TransportChoice::Guidance { hint: None },
            };
        }
        LoginKind::Direct | LoginKind::ChatgptBackend => PipeKind::Forced,
        LoginKind::Chatgpt => PipeKind::Chatgpt,
        LoginKind::ApiKeyLogin => PipeKind::ApiKeyLogin,
        LoginKind::TokenLogin => PipeKind::TokenLogin,
        LoginKind::NeedsLogin => PipeKind::Forced,
        LoginKind::NotLoggedIn | LoginKind::NotEligible => {
            return TransportChoice::Guidance { hint: None };
        }
    };
    if policy.transport == TransportSetting::Direct {
        return TransportChoice::Guidance { hint: None };
    }
    let unused = |block, hint| {
        if forced {
            TransportChoice::Blocked { block }
        } else {
            TransportChoice::Guidance { hint: Some(hint) }
        }
    };
    if !policy.enabled {
        return unused(PipeBlock::Off, PipeHint::Available);
    }
    if policy.profile {
        return unused(PipeBlock::Profile, PipeHint::Profile);
    }
    let daemon = daemon();
    if kind == LoginKind::NeedsLogin {
        return match daemon {
            // Without a daemon EP's own refinement applies unchanged.
            Daemon::NotRunning if !forced => TransportChoice::Guidance { hint: None },
            Daemon::Running => TransportChoice::Refine,
            other => pipe(eligible, other),
        };
    }
    pipe(eligible, daemon)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [LoginKind; 8] = [
        LoginKind::Direct,
        LoginKind::Chatgpt,
        LoginKind::ApiKeyLogin,
        LoginKind::TokenLogin,
        LoginKind::NeedsLogin,
        LoginKind::NotLoggedIn,
        LoginKind::ChatgptBackend,
        LoginKind::NotEligible,
    ];
    const TRANSPORTS: [TransportSetting; 3] = [
        TransportSetting::Auto,
        TransportSetting::Direct,
        TransportSetting::CodexPipe,
    ];
    const DAEMONS: [Daemon; 3] = [Daemon::Running, Daemon::NotRunning, Daemon::Untrusted];

    fn pipe(kind: PipeKind) -> TransportChoice {
        TransportChoice::Pipe { kind }
    }

    fn blocked(block: PipeBlock) -> TransportChoice {
        TransportChoice::Blocked { block }
    }

    const GUIDANCE: TransportChoice = TransportChoice::Guidance { hint: None };
    const AVAILABLE: TransportChoice = TransportChoice::Guidance {
        hint: Some(PipeHint::Available),
    };

    /// CP §3.1 as a table: what each verdict gets under each transport,
    /// with the pipe on or off, a Quip profile or none, and the daemon
    /// running, absent or untrusted.
    fn expected(
        kind: LoginKind,
        transport: TransportSetting,
        enabled: bool,
        profile: bool,
        daemon: Daemon,
    ) -> TransportChoice {
        use LoginKind as K;
        use TransportSetting as T;
        let served = |pipe_kind| match daemon {
            Daemon::Running => pipe(pipe_kind),
            Daemon::NotRunning => blocked(PipeBlock::DaemonNotRunning),
            Daemon::Untrusted => blocked(PipeBlock::SocketUntrusted),
        };
        match (kind, transport, enabled) {
            (K::NotLoggedIn | K::NotEligible, _, _) => GUIDANCE,
            (K::Direct, T::Auto | T::Direct, _) => TransportChoice::Direct,
            (K::ChatgptBackend, T::Auto | T::Direct, _) => GUIDANCE,
            (_, T::Direct, _) => GUIDANCE,
            (_, T::CodexPipe, false) => blocked(PipeBlock::Off),
            (_, T::Auto, false) => AVAILABLE,
            (_, T::CodexPipe, true) if profile => blocked(PipeBlock::Profile),
            (_, T::Auto, true) if profile => TransportChoice::Guidance {
                hint: Some(PipeHint::Profile),
            },
            (K::Direct | K::ChatgptBackend, T::CodexPipe, true) => served(PipeKind::Forced),
            (K::Chatgpt, _, true) => served(PipeKind::Chatgpt),
            (K::ApiKeyLogin, _, true) => served(PipeKind::ApiKeyLogin),
            (K::TokenLogin, _, true) => served(PipeKind::TokenLogin),
            (K::NeedsLogin, transport, true) => match daemon {
                Daemon::Running => TransportChoice::Refine,
                Daemon::NotRunning if transport == T::Auto => GUIDANCE,
                _ => served(PipeKind::Forced),
            },
        }
    }

    #[test]
    fn the_selection_matrix_covers_every_verdict_transport_switch_and_daemon() {
        let mut checked = 0;
        for kind in KINDS {
            for transport in TRANSPORTS {
                for enabled in [true, false] {
                    for profile in [false, true] {
                        for daemon in DAEMONS {
                            let policy = PipePolicy {
                                transport,
                                enabled,
                                profile,
                            };
                            let mut probed = false;
                            let choice = choose(kind, &policy, || {
                                probed = true;
                                daemon
                            });
                            let case = format!(
                                "{kind:?} under {transport:?}, enabled {enabled}, profile \
                                 {profile}, daemon {daemon:?}"
                            );
                            assert_eq!(
                                choice,
                                expected(kind, transport, enabled, profile, daemon),
                                "{case}"
                            );
                            // The socket is looked at only when the answer
                            // depends on it.
                            let needs_daemon = matches!(
                                choice,
                                TransportChoice::Pipe { .. }
                                    | TransportChoice::Refine
                                    | TransportChoice::Blocked {
                                        block: PipeBlock::DaemonNotRunning
                                            | PipeBlock::SocketUntrusted
                                    }
                            ) || (kind == LoginKind::NeedsLogin
                                && enabled
                                && !profile
                                && transport == TransportSetting::Auto);
                            assert_eq!(probed, needs_daemon, "{case}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 8 * 3 * 2 * 2 * 3);
    }

    #[test]
    fn the_defaults_put_chatgpt_logins_on_the_pipe_and_keep_credentials_direct() {
        let policy = PipePolicy::default();
        let running = || Daemon::Running;
        assert_eq!(
            choose(LoginKind::Chatgpt, &policy, running),
            pipe(PipeKind::Chatgpt)
        );
        assert_eq!(
            choose(LoginKind::Direct, &policy, || panic!("no probe")),
            TransportChoice::Direct
        );
        // A ChatGPT-host provider stays refused under `auto` (CP §25 D11).
        assert_eq!(
            choose(LoginKind::ChatgptBackend, &policy, || panic!("no probe")),
            GUIDANCE
        );
    }

    #[test]
    fn codes_and_account_answers_map_to_kinds() {
        assert_eq!(LoginKind::from_code(None), LoginKind::Direct);
        assert_eq!(
            LoginKind::from_code(Some("codex.chatgpt")),
            LoginKind::Chatgpt
        );
        assert_eq!(
            LoginKind::from_code(Some("codex.chatgpt_token")),
            LoginKind::NotEligible
        );
        assert_eq!(
            LoginKind::from_code(Some("codex.home_missing")),
            LoginKind::NotEligible
        );
        assert_eq!(
            LoginKind::from_code(Some("codex.chatgpt_backend")),
            LoginKind::ChatgptBackend
        );
        assert_eq!(
            LoginKind::refined(AccountAnswer::Chatgpt),
            LoginKind::Chatgpt
        );
        assert_eq!(
            LoginKind::refined(AccountAnswer::ApiKey),
            LoginKind::ApiKeyLogin
        );
        assert_eq!(
            LoginKind::refined(AccountAnswer::None),
            LoginKind::NotLoggedIn
        );
        assert_eq!(
            LoginKind::refined(AccountAnswer::CloudProvider),
            LoginKind::NotEligible
        );
        // A refined kind never asks to refine again.
        for answer in [
            AccountAnswer::Chatgpt,
            AccountAnswer::ApiKey,
            AccountAnswer::CloudProvider,
            AccountAnswer::Unknown,
            AccountAnswer::None,
        ] {
            let choice = choose(LoginKind::refined(answer), &PipePolicy::default(), || {
                Daemon::Running
            });
            assert_ne!(choice, TransportChoice::Refine, "{answer:?}");
        }
        assert_eq!(PipeKind::Chatgpt.default_permits(), 2);
        assert_eq!(PipeKind::ApiKeyLogin.default_permits(), 4);
        assert_eq!(
            PipeBlock::DaemonNotRunning.guidance().code,
            "codex.pipe_daemon_not_running"
        );
        assert!(PipeBlock::DaemonNotRunning.not_configured());
        assert!(!PipeBlock::SocketUntrusted.not_configured());
        assert_eq!(PipeHint::Available.guidance().code, "codex.pipe_available");
    }
}
