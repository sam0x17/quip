//! The transport rule (CT §3.1, §3.2) over every kind and setting.

use quip_external_config::claude::{
    auth_status::LoginState,
    transport::{
        LoginKind, OPT_IN_SMOKE_RECORDED, SessionEnabled, SessionPlan, SessionProfile,
        SettingSources, TransportChoice, TransportPolicy, TransportSetting, choose,
    },
};

const ALL_KINDS: [LoginKind; 10] = [
    LoginKind::Direct,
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
        user_settings_hint: false,
    })
}

const GUIDE: TransportChoice = TransportChoice::Guidance {
    session_hint: false,
};
const HINT: TransportChoice = TransportChoice::Guidance { session_hint: true };

#[test]
fn defaults_serve_subscription_kinds_and_leave_the_others_to_guidance() {
    // The opt-in kinds have no recorded live smoke in this release.
    const { assert!(!OPT_IN_SMOKE_RECORDED) };
    let defaults = TransportPolicy::default();
    let expected = [
        TransportChoice::Direct,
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
        assert_eq!(choose(kind, &defaults, false), expected, "{kind:?}");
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
            choose(LoginKind::KeychainKey, &policy, false),
            session(SessionProfile::UserConfig, SettingSources::None, false)
        );
        assert_eq!(
            choose(LoginKind::HelperNotYet, &policy, false),
            session(SessionProfile::UserConfig, SettingSources::User, false)
        );
        assert_eq!(
            choose(LoginKind::ProfileNotYet, &policy, false),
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
        choose(LoginKind::KeychainKey, &user, false),
        session(SessionProfile::UserConfig, SettingSources::User, false)
    );
    assert_eq!(
        choose(LoginKind::Subscription, &user, false),
        session(SessionProfile::UserConfig, SettingSources::User, true)
    );
    assert_eq!(
        choose(LoginKind::SetupToken, &user, false),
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
                let choice = choose(kind, &policy, true);
                assert!(
                    !matches!(
                        choice,
                        TransportChoice::Session(_) | TransportChoice::Refine
                    ),
                    "{kind:?} {policy:?}: {choice:?}"
                );
                // A usable credential still goes direct.
                if kind == LoginKind::Direct {
                    assert_eq!(choice, TransportChoice::Direct);
                }
            }
        }
    }
    // With the switch off, eligible kinds get the session sentence;
    // transport = "direct" keeps the resolver's guidance alone.
    let off = policy(TransportSetting::Auto, SessionEnabled::Off);
    assert_eq!(choose(LoginKind::Subscription, &off, false), HINT);
    assert_eq!(choose(LoginKind::KeychainKey, &off, false), HINT);
    assert_eq!(choose(LoginKind::NoUsableCredential, &off, false), GUIDE);
    let direct = policy(TransportSetting::Direct, SessionEnabled::On);
    assert_eq!(choose(LoginKind::Subscription, &direct, false), GUIDE);
    assert_eq!(choose(LoginKind::NoUsableCredential, &direct, false), GUIDE);
}

#[test]
fn forcing_the_session_for_a_usable_credential_flags_user_settings() {
    let forced = policy(TransportSetting::ClaudeSession, SessionEnabled::Auto);
    assert_eq!(
        choose(LoginKind::Direct, &forced, false),
        session(SessionProfile::UserConfig, SettingSources::None, false)
    );
    assert_eq!(
        choose(LoginKind::Direct, &forced, true),
        TransportChoice::Session(SessionPlan {
            profile: SessionProfile::UserConfig,
            setting_sources: SettingSources::None,
            notice: false,
            user_settings_hint: true,
        })
    );
    let with_user = TransportPolicy {
        setting_sources: SettingSources::User,
        ..forced
    };
    assert_eq!(
        choose(LoginKind::Direct, &with_user, true),
        session(SessionProfile::UserConfig, SettingSources::User, false)
    );
    // Not eligible stays not eligible, even when forced.
    assert_eq!(choose(LoginKind::NotEligible, &forced, false), GUIDE);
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
            choose(
                LoginKind::refined(state),
                &TransportPolicy::default(),
                false
            ),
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
            false
        ))
        .unwrap(),
        serde_json::json!({
            "transport": "session",
            "profile": "user-config",
            "setting_sources": "none",
            "notice": true,
            "user_settings_hint": false
        })
    );
}
