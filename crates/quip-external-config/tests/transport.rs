//! The transport rule (CT §3.1, §3.2) over every kind and setting.

use quip_external_config::claude::{
    auth_status::LoginState,
    transport::{
        LoginKind, OPT_IN_SMOKE_RECORDED, SessionEnabled, SessionHint, SessionPlan, SessionProfile,
        SettingSources, TransportChoice, TransportPolicy, TransportSetting, choose,
    },
};

const ALL_KINDS: [LoginKind; 11] = [
    LoginKind::Direct,
    LoginKind::Gateway,
    LoginKind::Subscription,
    LoginKind::SetupToken,
    LoginKind::KeychainKey,
    LoginKind::HelperNotYet,
    LoginKind::ProfileNotYet,
    LoginKind::NoUsableCredential,
    LoginKind::Unknown,
    LoginKind::SignedOut,
    LoginKind::NotEligible,
];

fn policy(transport: TransportSetting, enabled: SessionEnabled) -> TransportPolicy {
    TransportPolicy {
        transport,
        enabled,
        ..TransportPolicy::default()
    }
}

fn session(profile: SessionProfile, sources: SettingSources, notice: bool) -> TransportChoice {
    TransportChoice::Session(SessionPlan {
        profile,
        setting_sources: sources,
        notice,
        user_settings: None,
    })
}

const GUIDE: TransportChoice = TransportChoice::Guidance { hint: None };
const HINT: TransportChoice = TransportChoice::Guidance {
    hint: Some(SessionHint::Available),
};
const OFF: TransportChoice = TransportChoice::Guidance {
    hint: Some(SessionHint::Off),
};

#[test]
fn defaults_serve_subscription_kinds_and_leave_the_others_to_guidance() {
    // The opt-in kinds have no recorded live smoke in this release.
    const { assert!(!OPT_IN_SMOKE_RECORDED) };
    let defaults = TransportPolicy::default();
    let expected = [
        TransportChoice::Direct,
        session(SessionProfile::UserConfig, SettingSources::None, false),
        session(SessionProfile::UserConfig, SettingSources::None, true),
        session(SessionProfile::Isolated, SettingSources::None, true),
        HINT,
        HINT,
        HINT,
        TransportChoice::Refine,
        GUIDE,
        GUIDE,
        GUIDE,
    ];
    for (kind, expected) in ALL_KINDS.into_iter().zip(expected) {
        assert_eq!(choose(kind, &defaults, None), expected, "{kind:?}");
    }
}

#[test]
fn opt_in_kinds_need_enabled_on_a_forced_transport_or_a_recorded_smoke() {
    let on = policy(TransportSetting::Auto, SessionEnabled::On);
    let forced = policy(TransportSetting::ClaudeSession, SessionEnabled::Auto);
    let smoked = TransportPolicy {
        opt_in_smoke_recorded: true,
        ..TransportPolicy::default()
    };
    for policy in [on, forced, smoked] {
        assert_eq!(
            choose(LoginKind::KeychainKey, &policy, None),
            session(SessionProfile::UserConfig, SettingSources::None, false)
        );
        assert_eq!(
            choose(LoginKind::HelperNotYet, &policy, None),
            session(SessionProfile::UserConfig, SettingSources::User, false)
        );
        assert_eq!(
            choose(LoginKind::ProfileNotYet, &policy, None),
            session(SessionProfile::Isolated, SettingSources::None, false)
        );
    }
    // The user-config profile follows setting_sources; the isolated one
    // never loads user settings.
    let user = TransportPolicy {
        setting_sources: SettingSources::User,
        ..on
    };
    assert_eq!(
        choose(LoginKind::KeychainKey, &user, None),
        session(SessionProfile::UserConfig, SettingSources::User, false)
    );
    assert_eq!(
        choose(LoginKind::Subscription, &user, None),
        session(SessionProfile::UserConfig, SettingSources::User, true)
    );
    assert_eq!(
        choose(LoginKind::SetupToken, &user, None),
        session(SessionProfile::Isolated, SettingSources::None, true)
    );
}

#[test]
fn the_kill_switch_and_direct_never_choose_a_session() {
    for transport in [
        TransportSetting::Auto,
        TransportSetting::Direct,
        TransportSetting::ClaudeSession,
    ] {
        for enabled in [
            SessionEnabled::Auto,
            SessionEnabled::On,
            SessionEnabled::Off,
        ] {
            if transport != TransportSetting::Direct && enabled != SessionEnabled::Off {
                continue;
            }
            let policy = TransportPolicy {
                opt_in_smoke_recorded: true,
                ..policy(transport, enabled)
            };
            for kind in ALL_KINDS {
                let choice = choose(kind, &policy, Some("ANTHROPIC_AUTH_TOKEN"));
                assert!(
                    !matches!(
                        choice,
                        TransportChoice::Session(_) | TransportChoice::Refine
                    ),
                    "{kind:?} {policy:?}: {choice:?}"
                );
                // A usable credential still goes direct.
                if kind == LoginKind::Gateway && transport != TransportSetting::Direct {
                    assert_eq!(choice, OFF);
                } else if matches!(kind, LoginKind::Direct | LoginKind::Gateway) {
                    assert_eq!(choice, TransportChoice::Direct);
                }
            }
        }
    }
    // With the switch off, eligible kinds get the sentence that says so;
    // transport = "direct" keeps the resolver's guidance alone.
    let off = policy(TransportSetting::Auto, SessionEnabled::Off);
    assert_eq!(choose(LoginKind::Subscription, &off, None), OFF);
    assert_eq!(choose(LoginKind::SetupToken, &off, None), OFF);
    assert_eq!(choose(LoginKind::KeychainKey, &off, None), OFF);
    assert_eq!(choose(LoginKind::NoUsableCredential, &off, None), GUIDE);
    let direct = policy(TransportSetting::Direct, SessionEnabled::On);
    assert_eq!(choose(LoginKind::Subscription, &direct, None), GUIDE);
    assert_eq!(choose(LoginKind::NoUsableCredential, &direct, None), GUIDE);
}

#[test]
fn a_value_from_user_settings_makes_any_session_load_them() {
    const VARIABLE: Option<&str> = Some("ANTHROPIC_BASE_URL");
    let loads = |notice| {
        TransportChoice::Session(SessionPlan {
            profile: SessionProfile::UserConfig,
            setting_sources: SettingSources::User,
            notice,
            user_settings: VARIABLE,
        })
    };
    let defaults = TransportPolicy::default();
    let forced = policy(TransportSetting::ClaudeSession, SessionEnabled::Auto);
    let on = policy(TransportSetting::Auto, SessionEnabled::On);
    // The isolated kinds move to the user's config dir, where those
    // settings are.
    assert_eq!(
        choose(LoginKind::Subscription, &defaults, VARIABLE),
        loads(true)
    );
    assert_eq!(
        choose(LoginKind::SetupToken, &defaults, VARIABLE),
        loads(true)
    );
    assert_eq!(choose(LoginKind::KeychainKey, &on, VARIABLE), loads(false));
    assert_eq!(
        choose(LoginKind::ProfileNotYet, &on, VARIABLE),
        loads(false)
    );
    assert_eq!(choose(LoginKind::Direct, &forced, VARIABLE), loads(false));
    assert_eq!(
        choose(LoginKind::Gateway, &defaults, VARIABLE),
        loads(false)
    );
    // Without one, a forced session for a usable credential keeps the
    // user's setting sources.
    assert_eq!(
        choose(LoginKind::Direct, &forced, None),
        session(SessionProfile::UserConfig, SettingSources::None, false)
    );
    // When user settings load anyway, there is nothing to say.
    let with_user = TransportPolicy {
        setting_sources: SettingSources::User,
        ..forced
    };
    assert_eq!(
        choose(LoginKind::Direct, &with_user, VARIABLE),
        session(SessionProfile::UserConfig, SettingSources::User, false)
    );
    assert_eq!(
        choose(LoginKind::HelperNotYet, &on, VARIABLE),
        session(SessionProfile::UserConfig, SettingSources::User, false)
    );
    // Guidance and direct are unchanged.
    assert_eq!(
        choose(LoginKind::Direct, &defaults, VARIABLE),
        TransportChoice::Direct
    );
    assert_eq!(choose(LoginKind::NotEligible, &forced, VARIABLE), GUIDE);
    assert_eq!(choose(LoginKind::KeychainKey, &defaults, VARIABLE), HINT);
}

#[test]
fn codes_and_refinements_map_to_kinds() {
    for (code, kind) in [
        (None, LoginKind::Direct),
        (Some("claude.subscription"), LoginKind::Subscription),
        (Some("claude.setup_token"), LoginKind::SetupToken),
        (Some("claude.keychain_key"), LoginKind::KeychainKey),
        (Some("claude.helper_not_yet"), LoginKind::HelperNotYet),
        (Some("claude.profile_not_yet"), LoginKind::ProfileNotYet),
        (
            Some("claude.no_usable_credential"),
            LoginKind::NoUsableCredential,
        ),
        (Some("claude.none"), LoginKind::SignedOut),
        (Some("claude.oauth_shaped_token"), LoginKind::NotEligible),
        (Some("claude.cloud_provider"), LoginKind::NotEligible),
        (Some("claude.base_url_invalid"), LoginKind::NotEligible),
    ] {
        assert_eq!(LoginKind::from_code(code), kind, "{code:?}");
    }
    for (state, kind) in [
        (LoginState::Subscription, LoginKind::Subscription),
        (LoginState::KeychainKey, LoginKind::KeychainKey),
        (LoginState::SignedOut, LoginKind::SignedOut),
        (LoginState::Other, LoginKind::Unknown),
    ] {
        assert_eq!(LoginKind::refined(state), kind);
    }
    // A refinement never asks to refine again.
    for state in [
        LoginState::Subscription,
        LoginState::KeychainKey,
        LoginState::SignedOut,
        LoginState::Other,
    ] {
        assert_ne!(
            choose(LoginKind::refined(state), &TransportPolicy::default(), None),
            TransportChoice::Refine
        );
    }
}

#[test]
fn settings_parse_from_their_toml_spellings() {
    #[derive(serde::Deserialize)]
    struct Claude {
        transport: TransportSetting,
        session: Session,
    }
    #[derive(serde::Deserialize)]
    struct Session {
        enabled: SessionEnabled,
        setting_sources: SettingSources,
    }
    let parsed: Claude = serde_json::from_str(
        r#"{"transport":"claude-session","session":{"enabled":"off","setting_sources":"user"}}"#,
    )
    .unwrap();
    assert_eq!(parsed.transport, TransportSetting::ClaudeSession);
    assert_eq!(parsed.session.enabled, SessionEnabled::Off);
    assert_eq!(parsed.session.setting_sources, SettingSources::User);
    assert!(serde_json::from_str::<TransportSetting>(r#""claude_session""#).is_err());
    assert_eq!(
        serde_json::to_value(choose(
            LoginKind::Subscription,
            &TransportPolicy::default(),
            None
        ))
        .unwrap(),
        serde_json::json!({
            "transport": "session",
            "profile": "user-config",
            "setting_sources": "none",
            "notice": true,
            "user_settings": null
        })
    );
}

/// The guidance a subscription kind shows when the transport doesn't serve
/// it never says that Quip can't use the login, and the kill switch's
/// sentence says how to turn it on.
#[test]
fn guidance_for_an_unserved_subscription_reads_as_one_message() {
    use quip_external_config::guidance::{CLAUDE_SETUP_TOKEN, CLAUDE_SUBSCRIPTION};
    let off = policy(TransportSetting::Auto, SessionEnabled::Off);
    for (kind, guidance) in [
        (LoginKind::Subscription, CLAUDE_SUBSCRIPTION),
        (LoginKind::SetupToken, CLAUDE_SETUP_TOKEN),
    ] {
        let TransportChoice::Guidance { hint: Some(hint) } = choose(kind, &off, None) else {
            panic!("{kind:?}");
        };
        let text = format!("{} {}", guidance.text, hint.guidance().text);
        assert!(!text.contains("can only be used by Claude Code"), "{text}");
        assert!(!text.contains("doesn't use it"), "{text}");
        assert!(
            text.contains("only through the Claude-session transport"),
            "{text}"
        );
        assert!(text.contains("enabled = \"off\""), "{text}");
        assert_eq!(hint.guidance().code, "claude.session_off");
    }
    assert_eq!(
        CLAUDE_SUBSCRIPTION.text,
        "Claude Code is signed in with a Claude subscription, which Quip can use only through the Claude-session transport. To use Claude in Quip without it, set an API key (ANTHROPIC_API_KEY), sign in with `ant auth login` (Console billing), or point ANTHROPIC_BASE_URL at a gateway that holds its own API credentials."
    );
    assert_eq!(
        SessionHint::Off.guidance().text,
        "The Claude-session transport, which can use your Claude Code login, is off: [providers.claude.session] enabled = \"off\". See `quip provider session claude` to turn it on."
    );
    assert_eq!(
        SessionHint::Available.guidance().code,
        "claude.session_available"
    );
    assert_eq!(
        serde_json::to_value(choose(LoginKind::Subscription, &off, None)).unwrap(),
        serde_json::json!({"transport": "guidance", "hint": "off"})
    );
}
