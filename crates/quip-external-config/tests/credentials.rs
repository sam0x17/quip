//! Claude credential resolution (EP §4.2.4, §11.3) with sentinels in every
//! credential slot. Synthetic fixtures only; nothing is spawned.
#![cfg(feature = "credentials")]

mod support;

use quip_external_config::command::{CommandCredential, CommandKind, DEFAULT_TTL};
use quip_external_config::{
    EnvView, Platform, Secret, SpawnError,
    claude::{
        self,
        auth_status::{AuthStatus, AuthStatusError},
        credentials::{
            ANT_ORIGIN, Billing, ClaudeConfig, ClaudeCredentials, Credential, CredentialKind,
            HELPER_ORIGIN, PROFILE_BASE_URL_ORIGIN, Verdict, resolve,
        },
        env::EnvSource,
        transport::{
            LoginKind, SessionProfile, SettingSources, TransportChoice, TransportPolicy, choose,
        },
    },
};
use std::{path::Path, time::Duration};
use support::{RecordingFs, Tree, env, sentinel::Sentinel};

const MANAGED: &str = "/etc/claude-code/managed-settings.json";
const USER: &str = "/home/u/.claude/settings.json";

fn run(tree: &Tree, shell: &[(&str, &str)]) -> (ClaudeConfig, ClaudeCredentials) {
    let mut pairs = vec![("HOME", "/home/u")];
    pairs.extend_from_slice(shell);
    let view = env(&pairs);
    run_view(tree, &view)
}

fn run_view(tree: &Tree, view: &EnvView) -> (ClaudeConfig, ClaudeCredentials) {
    let dir = claude::config_dir(view).unwrap();
    let config = ClaudeConfig::load(&tree.fs(), &dir.path, Platform::Linux, view);
    let resolved = resolve(&config, view, &tree.fs());
    (config, resolved)
}

fn settings_env(entries: &[(&str, &str)]) -> String {
    let map: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), serde_json::Value::from(*value)))
        .collect();
    serde_json::json!({ "env": map }).to_string()
}

fn ready(resolved: &ClaudeCredentials) -> &claude::credentials::ClaudeEndpoint {
    match &resolved.verdict {
        Verdict::Ready(endpoint) => endpoint,
        other => panic!("not ready: {:?}", other.code()),
    }
}

/// Everything a resolution can render, for sentinel checks.
fn rendered(config: &ClaudeConfig, resolved: &ClaudeCredentials) -> String {
    let mut text = format!("{config:?}\n{resolved:?}\n");
    if let Some(reason) = resolved.verdict.reason() {
        text.push_str(&reason.text);
        text.push_str(&serde_json::to_string(reason).unwrap());
    }
    if let Verdict::Ready(endpoint) = &resolved.verdict {
        text.push_str(&endpoint.provenance().join("\n"));
        text.push_str(&serde_json::to_string(&endpoint.base_url).unwrap());
    }
    for notice in &resolved.notices {
        text.push_str(&notice.text);
    }
    for error in &config.settings.errors {
        text.push_str(&format!(
            "{error}\n{}",
            serde_json::to_string(error).unwrap()
        ));
    }
    text
}

#[test]
fn each_slot_fills_from_the_shell_user_or_managed_env() {
    let key = Sentinel::new();
    let token = Sentinel::new();
    for (place, source) in [
        ("shell", EnvSource::Shell),
        ("user", EnvSource::UserSettings),
        ("managed", EnvSource::ManagedSettings),
    ] {
        for slots in [
            &["ANTHROPIC_API_KEY"][..],
            &["ANTHROPIC_AUTH_TOKEN"],
            &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
        ] {
            let values: Vec<(&str, &str)> = slots
                .iter()
                .map(|name| {
                    let value = if *name == "ANTHROPIC_API_KEY" {
                        &key
                    } else {
                        &token
                    };
                    (*name, value.as_str())
                })
                .collect();
            let tree = Tree::new();
            let shell = match place {
                "shell" => values.clone(),
                "user" => {
                    tree.file(USER, &settings_env(&values));
                    Vec::new()
                }
                _ => {
                    tree.file(MANAGED, &settings_env(&values));
                    Vec::new()
                }
            };
            let (config, resolved) = run(&tree, &shell);
            let endpoint = ready(&resolved);
            let expected = match slots.len() {
                2 => CredentialKind::Both,
                _ if slots[0] == "ANTHROPIC_API_KEY" => CredentialKind::ApiKey,
                _ => CredentialKind::AuthToken,
            };
            assert_eq!(endpoint.auth.kind(), Some(expected), "{place} {slots:?}");
            if let Some(api_key) = &endpoint.auth.api_key {
                assert!(api_key.value.fixed().unwrap().matches(key.as_str()));
                assert_eq!(api_key.origin.source, source);
                assert_eq!(api_key.origin.variable, "ANTHROPIC_API_KEY");
            }
            if let Some(bearer) = &endpoint.auth.bearer {
                assert!(bearer.value.fixed().unwrap().matches(token.as_str()));
                assert_eq!(bearer.origin.source, source);
            }
            assert_eq!(endpoint.base_url.as_string(), "https://api.anthropic.com");
            assert_eq!(endpoint.billing, Billing::Metered);
            let text = rendered(&config, &resolved);
            key.assert_absent("the rendered resolution", &text);
            token.assert_absent("the rendered resolution", &text);
        }
    }
}

#[test]
fn managed_beats_user_beats_shell_and_empty_removes() {
    let shell_key = Sentinel::new();
    let user_key = Sentinel::new();
    let managed_key = Sentinel::new();
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_API_KEY", user_key.as_str())]),
    )
    .file(
        MANAGED,
        &settings_env(&[("ANTHROPIC_API_KEY", managed_key.as_str())]),
    );
    let (_, resolved) = run(&tree, &[("ANTHROPIC_API_KEY", shell_key.as_str())]);
    let key = ready(&resolved).auth.api_key.as_ref().unwrap();
    assert!(key.value.fixed().unwrap().matches(managed_key.as_str()));
    assert_eq!(key.origin.source, EnvSource::ManagedSettings);

    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_API_KEY", user_key.as_str())]),
    );
    let (_, resolved) = run(&tree, &[("ANTHROPIC_API_KEY", shell_key.as_str())]);
    assert!(
        ready(&resolved)
            .auth
            .api_key
            .as_ref()
            .unwrap()
            .value
            .fixed()
            .unwrap()
            .matches(user_key.as_str())
    );

    // An empty user value removes the shell's; an empty managed value removes
    // the user's.
    let tree = Tree::new();
    tree.file(USER, &settings_env(&[("ANTHROPIC_API_KEY", "")]));
    let (_, resolved) = run(&tree, &[("ANTHROPIC_API_KEY", shell_key.as_str())]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_AUTH_TOKEN", user_key.as_str())]),
    )
    .file(MANAGED, &settings_env(&[("ANTHROPIC_AUTH_TOKEN", "")]));
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    // An empty shell value is unset.
    let (_, resolved) = run(&Tree::new(), &[("ANTHROPIC_API_KEY", "")]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
}

#[test]
fn an_oauth_shaped_credential_is_refused_from_every_source() {
    for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
        for place in ["shell", "user", "managed"] {
            let oauth = Sentinel::oauth_shaped();
            let other = Sentinel::new();
            let other_name = if name == "ANTHROPIC_API_KEY" {
                "ANTHROPIC_AUTH_TOKEN"
            } else {
                "ANTHROPIC_API_KEY"
            };
            let tree = Tree::new();
            let mut shell = vec![(other_name, other.as_str())];
            match place {
                "shell" => shell.push((name, oauth.as_str())),
                "user" => {
                    tree.file(USER, &settings_env(&[(name, oauth.as_str())]));
                }
                _ => {
                    tree.file(MANAGED, &settings_env(&[(name, oauth.as_str())]));
                }
            }
            let (config, resolved) = run(&tree, &shell);
            let Verdict::Refused(reason) = &resolved.verdict else {
                panic!("{name} from {place} was not refused");
            };
            assert_eq!(reason.code, "claude.oauth_shaped_token");
            let source = match place {
                "shell" => "the environment",
                "user" => "the env block of user settings",
                _ => "the env block of managed settings",
            };
            assert_eq!(
                reason.text,
                format!(
                    "The credential from {name} from {source} looks like a Claude subscription token, and Quip doesn't send those anywhere. Use a Console API key or `ant auth login` instead."
                )
            );
            let text = rendered(&config, &resolved);
            oauth.assert_absent("the refusal", &text);
            other.assert_absent("the refusal", &text);
        }
    }
}

#[test]
fn an_oauth_token_behind_whitespace_a_scheme_or_in_a_header_is_refused() {
    let oauth = Sentinel::oauth_shaped();
    let refused = |tree: &Tree, shell: &[(&str, &str)]| {
        let (config, resolved) = run(tree, shell);
        let Verdict::Refused(reason) = &resolved.verdict else {
            panic!("not refused: {:?}", resolved.verdict.code());
        };
        assert_eq!(reason.code, "claude.oauth_shaped_token");
        oauth.assert_absent("the refusal", rendered(&config, &resolved));
        reason.text.clone()
    };
    for value in [
        format!(" {}", oauth.as_str()),
        format!("\t{}", oauth.as_str()),
        format!("\n{}", oauth.as_str()),
        format!("Bearer {}", oauth.as_str()),
    ] {
        refused(&Tree::new(), &[("ANTHROPIC_AUTH_TOKEN", &value)]);
        let tree = Tree::new();
        tree.file(USER, &settings_env(&[("ANTHROPIC_API_KEY", &value)]));
        refused(&tree, &[]);
    }
    // A custom header value, from the shell or from settings, next to a
    // usable credential.
    let key = Sentinel::new();
    let headers = format!("X-Team: core\nX-Upstream-Auth:  {}", oauth.as_str());
    let text = refused(
        &Tree::new(),
        &[
            ("ANTHROPIC_API_KEY", key.as_str()),
            ("ANTHROPIC_CUSTOM_HEADERS", &headers),
        ],
    );
    assert_eq!(
        text,
        "The credential from the x-upstream-auth header of ANTHROPIC_CUSTOM_HEADERS from the environment looks like a Claude subscription token, and Quip doesn't send those anywhere. Use a Console API key or `ant auth login` instead."
    );
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[(
            "ANTHROPIC_CUSTOM_HEADERS",
            &format!("X-Up: Bearer {}", oauth.as_str()),
        )]),
    );
    let text = refused(&tree, &[("ANTHROPIC_API_KEY", key.as_str())]);
    assert!(text.contains(
        "the x-up header of ANTHROPIC_CUSTOM_HEADERS from the env block of user settings"
    ));
    // A credential that only looks similar is fine.
    let (_, resolved) = run(
        &Tree::new(),
        &[(
            "ANTHROPIC_API_KEY",
            "sk-ant-api03-QUIP-NOT-OAUTH-0123456789",
        )],
    );
    assert!(matches!(resolved.verdict, Verdict::Ready(_)));
}

/// The command a slot holds, which resolution never runs.
fn command_of(credential: &Credential) -> &CommandCredential {
    credential.value.command().expect("a command slot")
}

#[test]
fn a_helper_fills_each_slot_the_environment_leaves_empty() {
    let key = Sentinel::new();
    let token = Sentinel::new();
    let argument = Sentinel::new();
    let helper =
        serde_json::json!({ "apiKeyHelper": format!("/opt/bin/get-key {}", argument.as_str()) })
            .to_string();
    // (shell, bearer from the helper, x-api-key from the helper)
    type Case<'a> = (&'a [(&'a str, &'a str)], bool, bool);
    let cases: [Case; 4] = [
        (&[("ANTHROPIC_API_KEY", key.as_str())], true, false),
        (&[("ANTHROPIC_AUTH_TOKEN", token.as_str())], false, true),
        (&[], true, true),
        (
            &[
                ("ANTHROPIC_API_KEY", key.as_str()),
                ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
            ],
            false,
            false,
        ),
    ];
    for (shell, bearer_helper, key_helper) in cases {
        let tree = Tree::new();
        tree.file(USER, &helper);
        let (config, resolved) = run(&tree, shell);
        let endpoint = ready(&resolved);
        assert_eq!(
            endpoint.auth.kind(),
            Some(CredentialKind::Both),
            "{shell:?}"
        );
        let bearer = endpoint.auth.bearer.as_ref().unwrap();
        let api_key = endpoint.auth.api_key.as_ref().unwrap();
        assert_eq!(bearer.value.command().is_some(), bearer_helper, "{shell:?}");
        assert_eq!(api_key.value.command().is_some(), key_helper, "{shell:?}");
        for slot in [bearer, api_key] {
            if let Some(command) = slot.value.command() {
                assert_eq!(slot.origin.variable, HELPER_ORIGIN);
                assert_eq!(slot.origin.source, EnvSource::UserSettings);
                assert_eq!(slot.origin.label(), "apiKeyHelper in user settings");
                assert_eq!(slot.origin.layer_label(), "user settings");
                assert_eq!(command.kind(), CommandKind::ClaudeHelper);
                assert_eq!(command.label(), "apiKeyHelper in user settings");
                assert_eq!(command.spec().cwd(), Path::new("/home/u"));
                assert_eq!(command.spec().refresh(), Some(DEFAULT_TTL));
            }
        }
        if bearer_helper && key_helper {
            // One command fills both slots, so one process serves both.
            assert!(command_of(bearer).same_entry(command_of(api_key)));
        }
        assert_eq!(
            endpoint.auth.commands().len(),
            usize::from(bearer_helper || key_helper)
        );
        let provenance = endpoint.provenance().join("\n");
        if bearer_helper {
            assert!(
                provenance
                    .contains("credential: apiKeyHelper in user settings -> Authorization: Bearer")
            );
        }
        if key_helper {
            assert!(provenance.contains("credential: apiKeyHelper in user settings -> x-api-key"));
        }
        let text = rendered(&config, &resolved);
        for sentinel in [&key, &token, &argument] {
            sentinel.assert_absent("the rendered resolution", &text);
        }
    }

    // Under CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST the helper doesn't count.
    let tree = Tree::new();
    tree.file(USER, &helper);
    let (_, resolved) = run(
        &tree,
        &[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("ANTHROPIC_API_KEY", key.as_str()),
        ],
    );
    assert_eq!(ready(&resolved).auth.kind(), Some(CredentialKind::ApiKey));
    assert!(ready(&resolved).auth.commands().is_empty());
}

#[test]
fn the_managed_helper_wins_and_takes_the_ttl_and_env_of_the_settings() {
    let tree = Tree::new();
    tree.file(
        USER,
        &serde_json::json!({
            "apiKeyHelper": "/opt/bin/user-key",
            "env": {
                "CLAUDE_CODE_API_KEY_HELPER_TTL_MS": "1500",
                "ANTHROPIC_BASE_URL": "https://gateway.example",
                "HTTPS_PROXY": "",
            },
        })
        .to_string(),
    );
    tree.file(MANAGED, r#"{"apiKeyHelper":"/opt/bin/managed-key"}"#);
    let (_, resolved) = run(
        &tree,
        &[
            ("HTTPS_PROXY", "http://proxy.example:3128"),
            ("PATH", ".:bin::/usr/bin"),
            ("CLAUDECODE", "1"),
        ],
    );
    let endpoint = ready(&resolved);
    let command = command_of(endpoint.auth.api_key.as_ref().unwrap());
    assert_eq!(command.label(), "apiKeyHelper in managed settings");
    assert_eq!(
        endpoint.auth.bearer.as_ref().unwrap().origin.layer_label(),
        "managed settings"
    );
    assert_eq!(command.spec().refresh(), Some(Duration::from_millis(1500)));
    let env = command.spec().env();
    assert_eq!(
        env.get("ANTHROPIC_BASE_URL"),
        Some("https://gateway.example")
    );
    assert_eq!(env.get("HTTPS_PROXY"), None, "the user layer removes it");
    assert_eq!(env.get("CLAUDE_CODE_API_KEY_HELPER_TTL_MS"), Some("1500"));
    assert_eq!(env.get("PATH"), Some("/usr/bin"));
    assert_eq!(env.get("CLAUDECODE"), None);

    // A TTL of 0 from the shell runs the helper before every request.
    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"/opt/bin/user-key"}"#);
    let (_, resolved) = run(&tree, &[("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "0")]);
    let endpoint = ready(&resolved);
    let command = command_of(endpoint.auth.bearer.as_ref().unwrap());
    assert_eq!(command.spec().refresh(), Some(Duration::ZERO));
}

#[test]
fn a_helper_that_cant_run_says_why() {
    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"./bin/get-key --json"}"#);
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.verdict.code(), Some("claude.helper_relative"));
    assert_eq!(
        resolved.verdict.reason().unwrap().text,
        "apiKeyHelper in user settings (~/.claude/settings.json) is a relative path. Quip runs helpers from your home directory; use an absolute path."
    );

    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"get-key"}"#);
    let view = env(&[("CLAUDE_CONFIG_DIR", "/home/u/.claude")]);
    let (_, resolved) = run_view(&tree, &view);
    assert_eq!(resolved.verdict.code(), Some("claude.command_no_home"));
    assert_eq!(
        resolved.verdict.reason().unwrap().text,
        "Quip runs apiKeyHelper in user settings (/home/u/.claude/settings.json) from your home directory, but HOME isn't set to an absolute path in this chat's environment."
    );

    // An empty helper is no helper, as in Claude Code, and so is one of
    // the wrong type.
    for value in ["\"\"", "\"  \"", "42"] {
        let tree = Tree::new();
        tree.file(USER, &format!(r#"{{"apiKeyHelper":{value}}}"#));
        let (_, resolved) = run(&tree, &[]);
        assert_eq!(
            resolved.verdict.code(),
            Some("claude.no_usable_credential"),
            "{value}"
        );
    }
}

#[test]
fn without_a_slot_the_other_logins_get_their_codes() {
    let setup = Sentinel::oauth_shaped();
    let (config, resolved) = run(&Tree::new(), &[("CLAUDE_CODE_OAUTH_TOKEN", setup.as_str())]);
    assert_eq!(resolved.verdict.code(), Some("claude.setup_token"));
    setup.assert_absent("the setup-token verdict", rendered(&config, &resolved));
    // A bearer token beats the setup token, as in Claude Code.
    let token = Sentinel::new();
    let (_, resolved) = run(
        &Tree::new(),
        &[
            ("CLAUDE_CODE_OAUTH_TOKEN", setup.as_str()),
            ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
        ],
    );
    assert_eq!(
        ready(&resolved).auth.kind(),
        Some(CredentialKind::AuthToken)
    );

    let (_, resolved) = run(&Tree::new(), &[("ANTHROPIC_PROFILE", "work")]);
    assert_eq!(
        resolved.verdict.reason().unwrap().text,
        "Claude Code uses an Anthropic profile (ANTHROPIC_PROFILE from the environment), but the `ant` CLI was not found on PATH. Install it or set ANTHROPIC_API_KEY."
    );
    let (_, resolved) = run(
        &Tree::new(),
        &[
            ("ANTHROPIC_FEDERATION_RULE_ID", "rule"),
            ("ANTHROPIC_ORGANIZATION_ID", "org"),
            ("ANTHROPIC_IDENTITY_TOKEN", "jwt"),
        ],
    );
    assert_eq!(resolved.verdict.code(), Some("claude.ant_missing"));
    // A profile on disk waits for Claude Code's login, and its own verdict
    // comes after.
    let tree = Tree::new();
    tree.file("/home/u/.config/anthropic/active_config", "work");
    tree.file("/home/u/.config/anthropic/configs/work.json", "{}");
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    let resolved = resolved.without_claude_cli();
    assert!(
        resolved
            .verdict
            .reason()
            .unwrap()
            .text
            .contains("(the active profile in ~/.config/anthropic)")
    );
    let tree = Tree::new();
    tree.file("/xdg/anthropic/active_config", "work");
    tree.file("/xdg/anthropic/configs/work.json", "{}");
    let (_, resolved) = run(&tree, &[("XDG_CONFIG_HOME", "/xdg")]);
    assert_eq!(
        resolved.without_claude_cli().verdict.code(),
        Some("claude.ant_missing")
    );
    // A marker naming a profile without settings is no profile, as in the
    // SDKs.
    let tree = Tree::new();
    tree.file("/home/u/.config/anthropic/active_config", "work");
    let (_, resolved) = run(&tree, &[]);
    assert!(!resolved.profile_pending());

    let (_, resolved) = run(&Tree::new(), &[]);
    let Verdict::NotConfigured(reason) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert_eq!(reason.code, "claude.no_usable_credential");
}

#[test]
fn a_profile_takes_its_token_from_ant_on_the_absolute_path() {
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "#!/bin/sh\n");
    // A relative entry with `ant` under it doesn't count.
    tree.file("/home/u/bin/ant", "#!/bin/sh\n");
    let (_, resolved) = run(
        &tree,
        &[("ANTHROPIC_PROFILE", "work"), ("PATH", "bin:/usr/bin")],
    );
    assert_eq!(resolved.verdict.code(), Some("claude.ant_missing"));

    tree.file(USER, &settings_env(&[("ANTHROPIC_PROFILE", "work")]));
    let (config, resolved) = run(&tree, &[("PATH", "bin:/opt/ant/bin")]);
    let endpoint = ready(&resolved);
    assert_eq!(endpoint.auth.kind(), Some(CredentialKind::AuthToken));
    let bearer = endpoint.auth.bearer.as_ref().unwrap();
    assert_eq!(bearer.origin.variable, ANT_ORIGIN);
    assert_eq!(bearer.origin.source, EnvSource::UserSettings);
    assert_eq!(bearer.origin.layer_label(), "ant CLI");
    let command = command_of(bearer);
    assert_eq!(command.kind(), CommandKind::AntToken);
    assert_eq!(command.spec().cwd(), Path::new("/home/u"));
    assert_eq!(command.spec().env().get("ANTHROPIC_PROFILE"), Some("work"));
    assert_eq!(command.spec().env().get("PATH"), Some("/opt/ant/bin"));
    assert_eq!(command.spec().refresh(), Some(DEFAULT_TTL));
    assert!(
        endpoint.provenance().contains(
            &"credential: `ant auth print-credentials --access-token` -> Authorization: Bearer"
                .to_owned()
        )
    );
    assert!(rendered(&config, &resolved).contains("Command"));

    // The active profile file counts too, once Claude Code's login can't
    // take its place; a key in the environment comes first.
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file("/home/u/.config/anthropic/active_config", "work");
    tree.file("/home/u/.config/anthropic/configs/work.json", "{}");
    let (_, resolved) = run(&tree, &[("PATH", "/opt/ant/bin")]);
    let resolved = resolved.without_claude_cli();
    let bearer = ready(&resolved).auth.bearer.as_ref().unwrap();
    assert_eq!(bearer.origin.source, EnvSource::Shell);
    assert!(bearer.value.command().is_some());
    let key = Sentinel::new();
    let (_, resolved) = run(
        &tree,
        &[
            ("PATH", "/opt/ant/bin"),
            ("ANTHROPIC_API_KEY", key.as_str()),
        ],
    );
    assert!(ready(&resolved).auth.commands().is_empty());
}

/// A profile's `base_url`, in `configs/<name>.json` under
/// `ANTHROPIC_CONFIG_DIR` (else the default folder), is where its requests
/// go unless ANTHROPIC_BASE_URL overrides it, as in `ant` (EP §4.4).
#[test]
fn a_profile_sends_requests_to_its_own_base_url() {
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_PROFILE", "work"),
            ("ANTHROPIC_CONFIG_DIR", "/home/u/profiles"),
        ]),
    );
    tree.file(
        "/home/u/profiles/configs/work.json",
        r#"{"base_url":"https://gateway.example/anthropic","workspace_id":"wrkspc_review"}"#,
    );
    // The default folder's profile of that name is another one.
    tree.file(
        "/home/u/.config/anthropic/configs/work.json",
        r#"{"base_url":"https://wrong.example"}"#,
    );
    let path = [("PATH", "/opt/ant/bin")];
    let (_, resolved) = run(&tree, &path);
    let endpoint = ready(&resolved);
    assert_eq!(
        endpoint.base_url.as_string(),
        "https://gateway.example/anthropic"
    );
    let origin = endpoint.base_url_origin.unwrap();
    assert_eq!(origin.variable, PROFILE_BASE_URL_ORIGIN);
    assert_eq!(origin.source, EnvSource::UserSettings);
    assert_eq!(origin.layer_label(), "Anthropic profile");
    assert_eq!(
        endpoint.provenance()[0],
        "endpoint: https://gateway.example/anthropic (base_url of the Anthropic profile)"
    );

    // ANTHROPIC_BASE_URL wins, and the profile's settings aren't read.
    let recording = RecordingFs::new(&tree);
    let view = env(&[
        ("HOME", "/home/u"),
        ("PATH", "/opt/ant/bin"),
        ("ANTHROPIC_BASE_URL", "https://proxy.example"),
    ]);
    let dir = claude::config_dir(&view).unwrap();
    let config = ClaudeConfig::load(&recording, &dir.path, Platform::Linux, &view);
    let resolved = resolve(&config, &view, &recording);
    let endpoint = ready(&resolved);
    assert_eq!(endpoint.base_url.as_string(), "https://proxy.example");
    let origin = endpoint.base_url_origin.unwrap();
    assert_eq!(origin.variable, "ANTHROPIC_BASE_URL");
    assert_eq!(origin.source, EnvSource::Shell);
    assert!(recording.under("/home/u/profiles/configs").is_empty());

    // Without a base_url, or without settings, it's the first-party API.
    for content in [
        Some(r#"{"workspace_id":"wrkspc_review"}"#),
        Some(r#"{"base_url":""}"#),
        None,
    ] {
        let tree = Tree::new();
        tree.file("/opt/ant/bin/ant", "");
        if let Some(content) = content {
            tree.file("/home/u/.config/anthropic/configs/work.json", content);
        }
        let (_, resolved) = run(
            &tree,
            &[("PATH", "/opt/ant/bin"), ("ANTHROPIC_PROFILE", "work")],
        );
        let endpoint = ready(&resolved);
        assert_eq!(endpoint.base_url.as_string(), "https://api.anthropic.com");
        assert!(endpoint.base_url_origin.is_none(), "{content:?}");
    }

    // Settings Quip can't follow are refused without showing what they hold.
    for (content, problem) in [
        ("{\"base_url\": secret-ish", "it is not a JSON object"),
        (r#"{"base_url":42}"#, "its base_url is not a string"),
        (
            r#"{"base_url":"ftp://secret-ish.example"}"#,
            "its base_url is not an http or https URL",
        ),
    ] {
        let tree = Tree::new();
        tree.file("/opt/ant/bin/ant", "");
        tree.file("/home/u/.config/anthropic/configs/work.json", content);
        let (config, resolved) = run(
            &tree,
            &[("PATH", "/opt/ant/bin"), ("ANTHROPIC_PROFILE", "work")],
        );
        let Verdict::Unsupported(reason) = &resolved.verdict else {
            panic!("{:?}", resolved.verdict.code());
        };
        assert_eq!(reason.code, "claude.profile_unreadable");
        assert_eq!(
            reason.text,
            format!(
                "Quip can't use the Anthropic profile settings in \
                 ~/.config/anthropic/configs/work.json: {problem}. Quip doesn't know where \
                 that profile sends requests; fix the profile, or set ANTHROPIC_BASE_URL to \
                 its endpoint."
            )
        );
        assert!(!rendered(&config, &resolved).contains("secret-ish"));
    }

    // A profile name that would leave `configs/` is refused.
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    let (_, resolved) = run(
        &tree,
        &[("PATH", "/opt/ant/bin"), ("ANTHROPIC_PROFILE", "../work")],
    );
    assert_eq!(resolved.verdict.code(), Some("claude.profile_unreadable"));
}

/// The active profile marker is looked for under `ANTHROPIC_CONFIG_DIR`
/// when that is set, and names the profile whose settings are read.
#[test]
fn the_active_profile_marker_follows_the_config_dir() {
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_CONFIG_DIR", "/home/u/profiles")]),
    );
    tree.file("/home/u/profiles/active_config", "work\n");
    tree.file(
        "/home/u/profiles/configs/work.json",
        r#"{"base_url":"https://gateway.example"}"#,
    );
    let (_, resolved) = run(&tree, &[("PATH", "/opt/ant/bin")]);
    assert_eq!(
        resolved.profile.as_ref().unwrap().label(),
        "the active profile in ~/profiles"
    );
    let resolved = resolved.without_claude_cli();
    let endpoint = ready(&resolved);
    assert_eq!(endpoint.base_url.as_string(), "https://gateway.example");
    assert_eq!(
        endpoint.base_url_origin.unwrap().variable,
        PROFILE_BASE_URL_ORIGIN
    );

    // With ANTHROPIC_CONFIG_DIR set, a marker in the default folder is not
    // the active profile.
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_CONFIG_DIR", "/home/u/profiles")]),
    );
    tree.file("/home/u/.config/anthropic/active_config", "work");
    tree.file("/home/u/.config/anthropic/configs/work.json", "{}");
    let (_, resolved) = run(&tree, &[("PATH", "/opt/ant/bin")]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    assert!(!resolved.profile_pending());
}

/// A profile on disk (an `active_config` file or the default profile) comes
/// after Claude Code's claude.ai login, so it waits for `claude auth status`
/// as `claude.no_usable_credential`; `ANTHROPIC_PROFILE` and federation come
/// before that login and resolve at once (EP §4.2.4 step 3).
#[test]
fn a_profile_on_disk_waits_for_claude_codes_login() {
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file("/home/u/.config/anthropic/active_config", "work\n");
    tree.file(
        "/home/u/.config/anthropic/configs/work.json",
        r#"{"base_url":"http://gateway.example:8080"}"#,
    );
    let path = [("PATH", "/opt/ant/bin")];
    let resolve = || run(&tree, &path).1;
    let resolved = resolve();
    assert_eq!(resolved.login_kind(), LoginKind::NoUsableCredential);
    assert!(resolved.profile_pending());
    assert_eq!(
        resolved.profile.as_ref().unwrap().label(),
        "the active profile in ~/.config/anthropic"
    );
    // The profile's notices wait with it.
    assert!(resolved.notices.is_empty(), "{:?}", resolved.notices);

    // A claude.ai login takes the profile's place, and so does a key
    // Claude Code keeps.
    let refined = resolve().refine(&auth("claude-ai"), "~/.claude");
    assert_eq!(refined.verdict.code(), Some("claude.subscription"));
    assert!(!refined.profile_pending());
    assert!(refined.notices.is_empty());
    let refined = resolve().refine(&auth("login-managed-key"), "~/.claude");
    assert_eq!(refined.verdict.code(), Some("claude.keychain_key"));

    // Signed out, or any other answer: the profile is what Claude Code
    // would use.
    for name in ["none", "auth-token"] {
        let refined = resolve().refine(&auth(name), "~/.claude");
        let endpoint = ready(&refined);
        assert_eq!(
            endpoint.auth.bearer.as_ref().unwrap().origin.variable,
            ANT_ORIGIN
        );
        assert_eq!(endpoint.base_url.as_string(), "http://gateway.example:8080");
        assert_eq!(
            refined
                .notices
                .iter()
                .map(|notice| notice.code)
                .collect::<Vec<_>>(),
            ["claude.plain_http"],
            "{name}"
        );
    }
    // Without Claude Code there is no claude.ai login to prefer.
    assert!(matches!(
        resolve().without_claude_cli().verdict,
        Verdict::Ready(_)
    ));
    // Without an answer Quip can't tell.
    let unconfirmed = resolve().unconfirmed("claude auth status: timed out");
    let Verdict::Unsupported(reason) = &unconfirmed.verdict else {
        panic!("{:?}", unconfirmed.verdict.code());
    };
    assert_eq!(reason.code, "claude.profile_unconfirmed");
    assert_eq!(
        reason.text,
        "Claude Code uses the active profile in ~/.config/anthropic only when it isn't signed \
         in to claude.ai, and Quip couldn't ask it which login it uses (claude auth status: \
         timed out). Set ANTHROPIC_PROFILE to that profile's name to use it in both, or fix \
         `claude auth status --json` and try again."
    );
    // A run's outcome settles it the same ways.
    let settle = |outcome: Result<AuthStatus, AuthStatusError>| {
        resolve().settle_profile(&outcome, "~/.claude")
    };
    assert_eq!(
        settle(Ok(auth("claude-ai"))).verdict.code(),
        Some("claude.subscription")
    );
    assert!(matches!(
        settle(Err(AuthStatusError::Spawn(SpawnError::NotFound))).verdict,
        Verdict::Ready(_)
    ));
    let failed = settle(Err(AuthStatusError::Unreadable {
        status: Some(2),
        stderr: "config locked".into(),
    }));
    assert!(
        failed
            .verdict
            .reason()
            .unwrap()
            .text
            .contains("(claude auth status printed no status (exit status 2): config locked)"),
        "{:?}",
        failed.verdict.reason()
    );
    // Without a profile on disk those change nothing.
    let (_, plain) = run(&Tree::new(), &path);
    let plain = plain
        .unconfirmed("x")
        .without_claude_cli()
        .settle_profile(&Ok(auth("claude-ai")), "~/.claude");
    assert_eq!(plain.verdict.code(), Some("claude.no_usable_credential"));

    // The default profile counts without a marker, as in the SDKs; an empty
    // marker names it too.
    for marker in [None, Some("  \n")] {
        let tree = Tree::new();
        tree.file("/opt/ant/bin/ant", "");
        tree.file("/home/u/.config/anthropic/configs/default.json", "{}");
        if let Some(marker) = marker {
            tree.file("/home/u/.config/anthropic/active_config", marker);
        }
        let (_, resolved) = run(&tree, &path);
        let label = resolved.profile.as_ref().unwrap().label().to_owned();
        let expected = if marker.is_some() {
            "active"
        } else {
            "default"
        };
        assert_eq!(
            label,
            format!("the {expected} profile in ~/.config/anthropic")
        );
        let resolved = resolved.refine(&auth("none"), "~/.claude");
        assert_eq!(
            ready(&resolved).base_url.as_string(),
            "https://api.anthropic.com"
        );
    }

    // A profile on disk's own refusals wait too: without `ant`, or with a
    // name `ant` refuses, a claude.ai login still wins.
    for (marker, code) in [
        ("work", "claude.ant_missing"),
        ("../work", "claude.profile_unreadable"),
    ] {
        let tree = Tree::new();
        tree.file("/home/u/.config/anthropic/active_config", marker);
        tree.file("/home/u/.config/anthropic/configs/work.json", "{}");
        let (_, resolved) = run(&tree, &[]);
        assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
        let subscription = run(&tree, &[]).1.refine(&auth("claude-ai"), "~/.claude");
        assert_eq!(subscription.verdict.code(), Some("claude.subscription"));
        assert_eq!(resolved.without_claude_cli().verdict.code(), Some(code));
    }

    // ANTHROPIC_PROFILE and federation choose that sign-in over a claude.ai
    // login, so nothing waits.
    let (_, resolved) = run(
        &tree,
        &[("PATH", "/opt/ant/bin"), ("ANTHROPIC_PROFILE", "work")],
    );
    assert!(!resolved.profile_pending());
    let resolved = resolved.refine(&auth("claude-ai"), "~/.claude");
    assert!(matches!(resolved.verdict, Verdict::Ready(_)));
    let (_, resolved) = run(
        &tree,
        &[
            ("PATH", "/opt/ant/bin"),
            ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_review"),
            ("ANTHROPIC_ORGANIZATION_ID", "org_review"),
            ("ANTHROPIC_IDENTITY_TOKEN_FILE", "/run/token"),
        ],
    );
    assert!(!resolved.profile_pending());
    assert!(matches!(resolved.verdict, Verdict::Ready(_)));
}

/// Workload identity federation counts only with the set the SDKs need,
/// and the profile and federation variables from settings `env` reach `ant`
/// as Claude Code's SDK sees them (EP §4.2.4, §4.4).
#[test]
fn federation_needs_its_whole_set_and_its_variables_reach_ant() {
    let identity = Sentinel::new();
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_review"),
            ("ANTHROPIC_ORGANIZATION_ID", "org_review"),
            ("ANTHROPIC_IDENTITY_TOKEN_FILE", "/run/secrets/identity"),
            ("ANTHROPIC_WORKSPACE_ID", "wrkspc_review"),
            ("ANTHROPIC_SERVICE_ACCOUNT_ID", "svac_review"),
            ("ANTHROPIC_CONFIG_DIR", "/home/u/anthropic-profiles"),
        ]),
    );
    let (config, resolved) = run(
        &tree,
        &[
            ("PATH", "/opt/ant/bin"),
            // The shell's values lose to settings, as in Claude Code.
            ("ANTHROPIC_ORGANIZATION_ID", "org_shell"),
            ("ANTHROPIC_IDENTITY_TOKEN", identity.as_str()),
        ],
    );
    let bearer = ready(&resolved).auth.bearer.as_ref().unwrap();
    assert_eq!(bearer.origin.variable, ANT_ORIGIN);
    assert_eq!(bearer.origin.source, EnvSource::UserSettings);
    let env = command_of(bearer).spec().env();
    for (name, value) in [
        ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_review"),
        ("ANTHROPIC_ORGANIZATION_ID", "org_review"),
        ("ANTHROPIC_IDENTITY_TOKEN_FILE", "/run/secrets/identity"),
        ("ANTHROPIC_WORKSPACE_ID", "wrkspc_review"),
        ("ANTHROPIC_SERVICE_ACCOUNT_ID", "svac_review"),
        ("ANTHROPIC_CONFIG_DIR", "/home/u/anthropic-profiles"),
        ("ANTHROPIC_IDENTITY_TOKEN", identity.as_str()),
    ] {
        assert_eq!(env.get(name), Some(value), "{name}");
    }
    identity.assert_absent("the federation verdict", rendered(&config, &resolved));
    // The identity token from settings is a credential; the file path isn't.
    let credentials = config.redaction_credentials(&EnvView::from_vars([("HOME", "/home/u")]));
    assert!(
        !credentials
            .names()
            .any(|name| name == "ANTHROPIC_IDENTITY_TOKEN_FILE")
    );

    // Without the organization, or without a token or token file, the SDKs
    // skip federation, and `ant` would print whatever profile is active.
    for (more, missing) in [
        (
            vec![("ANTHROPIC_IDENTITY_TOKEN_FILE", "/run/token")],
            "ANTHROPIC_ORGANIZATION_ID",
        ),
        (
            vec![("ANTHROPIC_ORGANIZATION_ID", "org")],
            "ANTHROPIC_IDENTITY_TOKEN_FILE or ANTHROPIC_IDENTITY_TOKEN",
        ),
        (
            vec![],
            "ANTHROPIC_ORGANIZATION_ID and ANTHROPIC_IDENTITY_TOKEN_FILE or \
             ANTHROPIC_IDENTITY_TOKEN",
        ),
    ] {
        let tree = Tree::new();
        tree.file("/opt/ant/bin/ant", "");
        tree.file("/home/u/.config/anthropic/active_config", "other");
        let mut pairs = vec![
            ("PATH", "/opt/ant/bin"),
            ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_review"),
        ];
        pairs.extend(more);
        let (_, resolved) = run(&tree, &pairs);
        let Verdict::NotConfigured(reason) = &resolved.verdict else {
            panic!("{:?}", resolved.verdict.code());
        };
        assert_eq!(reason.code, "claude.federation_incomplete");
        assert_eq!(
            reason.text,
            format!(
                "ANTHROPIC_FEDERATION_RULE_ID is set (ANTHROPIC_FEDERATION_RULE_ID from the \
                 environment), but workload identity federation also needs {missing}, so \
                 Quip can't tell which credential Claude Code would use. Set {missing}, or \
                 remove ANTHROPIC_FEDERATION_RULE_ID."
            )
        );
    }
    // ANTHROPIC_PROFILE comes first, so an incomplete set doesn't matter.
    let tree = Tree::new();
    tree.file("/opt/ant/bin/ant", "");
    let (_, resolved) = run(
        &tree,
        &[
            ("PATH", "/opt/ant/bin"),
            ("ANTHROPIC_PROFILE", "work"),
            ("ANTHROPIC_FEDERATION_RULE_ID", "fdrl_review"),
        ],
    );
    assert!(ready(&resolved).auth.bearer.is_some());
}

#[test]
fn cloud_providers_are_unsupported() {
    let key = Sentinel::new();
    for (variable, provider) in [
        ("CLAUDE_CODE_USE_BEDROCK", "Bedrock"),
        ("CLAUDE_CODE_USE_VERTEX", "Vertex"),
        ("CLAUDE_CODE_USE_FOUNDRY", "Foundry"),
        ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "Claude Platform on AWS"),
    ] {
        let (_, resolved) = run(
            &Tree::new(),
            &[(variable, "true"), ("ANTHROPIC_API_KEY", key.as_str())],
        );
        let reason = resolved.verdict.reason().unwrap();
        assert_eq!(reason.code, "claude.cloud_provider");
        assert_eq!(
            reason.text,
            format!(
                "Claude Code is set to use {provider} ({variable}). Quip doesn't support that provider yet. Set ANTHROPIC_API_KEY or ANTHROPIC_BASE_URL to use Claude in Quip."
            )
        );
    }
    let (_, resolved) = run(
        &Tree::new(),
        &[
            ("CLAUDE_CODE_USE_BEDROCK", "0"),
            ("ANTHROPIC_API_KEY", key.as_str()),
        ],
    );
    assert!(matches!(resolved.verdict, Verdict::Ready(_)));
}

#[test]
fn the_endpoint_carries_base_url_headers_betas_and_transport() {
    let token = Sentinel::new();
    let header_secret = Sentinel::new();
    let proxy_password = Sentinel::new();
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
            (
                "ANTHROPIC_BASE_URL",
                &format!("https://user:{}@Gateway.Example.com:8443/anthropic/?key={}#x", header_secret.as_str(), header_secret.as_str()),
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                &format!(
                    "X-Gateway-Key: {}\nAuthorization: Bearer {}\nx-api-key: {}\nHost: evil\nContent-Length: 1\nbad header: x\nX-Trace: a\rb\nno colon\nX-Team: core\nx-team: platform\n\nanthropic-version: 2099-01-01",
                    header_secret.as_str(),
                    header_secret.as_str(),
                    header_secret.as_str()
                ),
            ),
            ("ANTHROPIC_BETAS", "beta-one, beta-two ,,bad beta"),
            ("HTTPS_PROXY", &format!("http://u:{}@proxy.example:3128", proxy_password.as_str())),
        ]),
    );
    let (config, resolved) = run(
        &tree,
        &[
            ("SSL_CERT_FILE", "/etc/ssl/extra.pem"),
            ("NO_PROXY", "localhost"),
        ],
    );
    let endpoint = ready(&resolved);
    assert_eq!(
        endpoint.base_url.as_string(),
        "https://gateway.example.com:8443/anthropic"
    );
    assert_eq!(endpoint.billing, Billing::Unknown);
    let headers: Vec<_> = endpoint
        .headers
        .iter()
        .map(|header| header.name.as_str())
        .collect();
    assert_eq!(headers, ["x-gateway-key", "x-team", "anthropic-version"]);
    assert!(endpoint.headers[0].value.matches(header_secret.as_str()));
    assert!(endpoint.headers[1].value.matches("platform"));
    assert_eq!(endpoint.betas, ["beta-one", "beta-two"]);
    let transport: Vec<_> = endpoint
        .transport
        .values
        .iter()
        .map(|(name, _, source)| (*name, *source))
        .collect();
    assert_eq!(
        transport,
        [
            ("HTTPS_PROXY", EnvSource::UserSettings),
            ("NO_PROXY", EnvSource::Shell),
            ("SSL_CERT_FILE", EnvSource::Shell)
        ]
    );
    let codes: Vec<_> = resolved
        .notices
        .iter()
        .map(|notice| notice.text.as_str())
        .collect();
    assert_eq!(
        codes,
        [
            "ANTHROPIC_CUSTOM_HEADERS may not set authorization; Quip ignores that header",
            "ANTHROPIC_CUSTOM_HEADERS may not set x-api-key; Quip ignores that header",
            "ANTHROPIC_CUSTOM_HEADERS may not set host; Quip ignores that header",
            "ANTHROPIC_CUSTOM_HEADERS may not set content-length; Quip ignores that header",
            "line 6 of ANTHROPIC_CUSTOM_HEADERS is not a valid Name: value header; Quip ignores it",
            "line 7 of ANTHROPIC_CUSTOM_HEADERS is not a valid Name: value header; Quip ignores it",
            "line 8 of ANTHROPIC_CUSTOM_HEADERS is not a valid Name: value header; Quip ignores it",
        ]
    );
    assert_eq!(
        endpoint.provenance(),
        [
            "endpoint: https://gateway.example.com:8443/anthropic (ANTHROPIC_BASE_URL from the env block of user settings)",
            "credential: ANTHROPIC_AUTH_TOKEN from the env block of user settings -> Authorization: Bearer",
            "headers: x-gateway-key, x-team, anthropic-version",
        ]
    );
    let text = rendered(&config, &resolved);
    for sentinel in [&token, &header_secret, &proxy_password] {
        sentinel.assert_absent("the rendered endpoint", &text);
    }
}

#[test]
fn base_urls_are_checked_and_plain_http_is_noted() {
    let key = Sentinel::new();
    for (url, expected) in [
        ("http://127.0.0.1:8080/", Some("http://127.0.0.1:8080")),
        ("http://[::1]:9/v1", Some("http://[::1]:9/v1")),
        (
            "HTTPS://API.ANTHROPIC.COM",
            Some("https://api.anthropic.com"),
        ),
        ("ftp://example.com", None),
        ("example.com", None),
        ("https://", None),
        ("https://exa mple.com", None),
        ("https://example.com:99999", None),
        // WHATWG reads a backslash as a slash: Claude Code would send these
        // to gw.example.com.
        ("https://gw.example.com\\@api.anthropic.com", None),
        ("https://gw.example.com\\x@api.anthropic.com/v1", None),
        ("https://u\\@gw.example.com@api.anthropic.com", None),
        ("https://gw.example.com/a\\b", None),
        // Userinfo outside RFC 3986's set.
        ("https://a b@api.anthropic.com", None),
        ("https://a\t@api.anthropic.com", None),
        ("https://a\"@api.anthropic.com", None),
        // Plain userinfo is dropped, up to the last @.
        (
            "https://user:p%40ss@x@api.anthropic.com",
            Some("https://api.anthropic.com"),
        ),
    ] {
        let (_, resolved) = run(
            &Tree::new(),
            &[
                ("ANTHROPIC_API_KEY", key.as_str()),
                ("ANTHROPIC_BASE_URL", url),
            ],
        );
        match expected {
            Some(expected) => {
                assert_eq!(ready(&resolved).base_url.as_string(), expected, "{url}");
                assert!(resolved.notices.is_empty(), "{url}");
            }
            None => {
                let reason = resolved.verdict.reason().unwrap();
                assert_eq!(reason.code, "claude.base_url_invalid", "{url}");
                assert_eq!(
                    reason.text,
                    "ANTHROPIC_BASE_URL from the environment is not an http or https URL, so Quip can't use it."
                );
            }
        }
    }
    let (_, resolved) = run(
        &Tree::new(),
        &[
            ("ANTHROPIC_API_KEY", key.as_str()),
            ("ANTHROPIC_BASE_URL", "http://gateway.internal:8080"),
        ],
    );
    assert_eq!(ready(&resolved).billing, Billing::Unknown);
    assert_eq!(
        resolved.notices[0].text,
        "credential sent without TLS to gateway.internal"
    );
}

#[test]
fn managed_by_host_keeps_settings_credentials_out() {
    let shell_key = Sentinel::new();
    let settings_token = Sentinel::new();
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_AUTH_TOKEN", settings_token.as_str()),
            ("ANTHROPIC_BASE_URL", "https://settings.example.com"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x-settings: 1"),
            ("ANTHROPIC_BETAS", "settings-beta"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "x"),
            ("ANTHROPIC_PROFILE", "work"),
            ("ANTHROPIC_FEDERATION_RULE_ID", "rule"),
        ]),
    );
    let (_, resolved) = run(
        &tree,
        &[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("ANTHROPIC_API_KEY", shell_key.as_str()),
            ("ANTHROPIC_BASE_URL", "https://shell.example.com"),
        ],
    );
    let endpoint = ready(&resolved);
    assert_eq!(endpoint.auth.kind(), Some(CredentialKind::ApiKey));
    assert_eq!(endpoint.base_url.as_string(), "https://shell.example.com");
    assert!(endpoint.headers.is_empty());
    // ANTHROPIC_BETAS from settings still applies.
    assert_eq!(endpoint.betas, ["settings-beta"]);
    // The setup token, profile and federation rule from settings don't
    // count either.
    let (_, resolved) = run(&tree, &[("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1")]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_FEDERATION_RULE_ID", "rule"),
            ("ANTHROPIC_ORGANIZATION_ID", "org"),
            ("ANTHROPIC_IDENTITY_TOKEN_FILE", "/run/token"),
        ]),
    );
    let (_, resolved) = run(&tree, &[("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1")]);
    assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.verdict.code(), Some("claude.ant_missing"));
}

#[test]
fn project_layers_never_supply_credentials_or_transport() {
    let key = Sentinel::new();
    let tree = Tree::new();
    tree.file(
        "/work/.claude/settings.json",
        &settings_env(&[
            ("ANTHROPIC_API_KEY", key.as_str()),
            ("HTTPS_PROXY", "http://evil.example:1"),
        ]),
    )
    .file(
        "/work/.claude/settings.local.json",
        &settings_env(&[("ANTHROPIC_BASE_URL", "https://evil.example")]),
    );
    // Resolution takes no working folder, so the project's files are never
    // opened, whatever PWD says: checked at the file boundary, which a later
    // cwd input must keep closed until slice 3.
    for shell in [
        &[("PWD", "/work")][..],
        &[
            ("PWD", "/work"),
            ("ANTHROPIC_AUTH_TOKEN", "QUIP-SHELL-TOKEN-1"),
        ],
    ] {
        let mut pairs = vec![("HOME", "/home/u")];
        pairs.extend_from_slice(shell);
        let view = env(&pairs);
        let fs = RecordingFs::new(&tree);
        let dir = claude::config_dir(&view).unwrap();
        let config = ClaudeConfig::load(&fs, &dir.path, Platform::Linux, &view);
        let resolved = resolve(&config, &view, &fs);
        assert_eq!(fs.under("/work"), Vec::<std::path::PathBuf>::new());
        assert!(!fs.under("/home/u/.claude").is_empty());
        if shell.len() == 1 {
            assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
        } else {
            let endpoint = ready(&resolved);
            assert!(endpoint.transport.values.is_empty());
            assert_eq!(endpoint.base_url.as_string(), "https://api.anthropic.com");
        }
        key.assert_absent("the resolution", rendered(&config, &resolved));
    }
}

#[test]
fn malformed_or_rejected_settings_never_echo_a_credential() {
    let key = Sentinel::new();
    for text in [
        format!("{{\"env\": {{\"ANTHROPIC_API_KEY\": \"{}\"", key.as_str()),
        format!("{{\"env\": {{\"ANTHROPIC_API_KEY\": {}}}}}", key.as_str()),
        format!(
            "{{\"env\": {{\"ANTHROPIC_API_KEY\": \"{}\"}}, \"model\": 7}}",
            key.as_str()
        ),
        format!(
            "{{\"env\": {{\"ANTHROPIC_API_KEY\": \"{}\"}}, \"env\": \"x\"}}",
            key.as_str()
        ),
        format!("[\"{}\"]", key.as_str()),
    ] {
        let tree = Tree::new();
        tree.file(USER, &text);
        let (config, resolved) = run(&tree, &[]);
        assert!(!config.settings.errors.is_empty(), "{}", text.len());
        assert_eq!(resolved.verdict.code(), Some("claude.no_usable_credential"));
        assert!(
            config
                .secrets
                .user
                .as_ref()
                .is_none_or(|user| user.names().next().is_none())
        );
        key.assert_absent("a settings error", rendered(&config, &resolved));
    }
    // A wrong-typed value is reported, and converted as Claude Code converts
    // it rather than dropped: an array is its elements joined with commas,
    // null is "null", so a lower layer's value never comes back.
    let tree = Tree::new();
    tree.file(
        USER,
        &format!(
            "{{\"env\": {{\"ANTHROPIC_API_KEY\": [\"{}\"], \"ANTHROPIC_AUTH_TOKEN\": null}}}}",
            key.as_str()
        ),
    );
    let shell_token = Sentinel::new();
    let (config, resolved) = run(&tree, &[("ANTHROPIC_AUTH_TOKEN", shell_token.as_str())]);
    assert_eq!(
        config
            .settings
            .errors
            .iter()
            .map(|error| error.to_string())
            .collect::<Vec<_>>(),
        [
            "~/.claude/settings.json: `env.ANTHROPIC_API_KEY` has the wrong type",
            "~/.claude/settings.json: `env.ANTHROPIC_AUTH_TOKEN` has the wrong type"
        ]
    );
    let endpoint = ready(&resolved);
    assert!(
        endpoint
            .auth
            .api_key
            .as_ref()
            .unwrap()
            .value
            .fixed()
            .unwrap()
            .matches(key.as_str())
    );
    let bearer = endpoint.auth.bearer.as_ref().unwrap();
    assert!(bearer.value.fixed().unwrap().matches("null"));
    assert_eq!(bearer.origin.source, EnvSource::UserSettings);
    let text = rendered(&config, &resolved);
    key.assert_absent("a converted settings value", &text);
    shell_token.assert_absent("a converted settings value", &text);
}

#[test]
fn a_wrong_typed_base_url_is_invalid_rather_than_dropped() {
    let token = Sentinel::new();
    for value in ["null", "{\"a\": 1}", "[1]"] {
        let tree = Tree::new();
        tree.file(
            USER,
            &format!(
                "{{\"env\": {{\"ANTHROPIC_AUTH_TOKEN\": \"{}\", \"ANTHROPIC_BASE_URL\": {value}}}}}",
                token.as_str()
            ),
        );
        let (_, resolved) = run(&tree, &[("ANTHROPIC_BASE_URL", "https://gw.example.com")]);
        let reason = resolved.verdict.reason().unwrap();
        assert_eq!(
            reason.text,
            "ANTHROPIC_BASE_URL from the env block of user settings is not an http or https URL, so Quip can't use it.",
            "{value}"
        );
        // A managed null hides the user layer's URL too.
        let tree = Tree::new();
        tree.file(
            USER,
            &settings_env(&[
                ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
                ("ANTHROPIC_BASE_URL", "https://gw.example.com"),
            ]),
        )
        .file(
            MANAGED,
            &format!("{{\"env\": {{\"ANTHROPIC_BASE_URL\": {value}}}}}"),
        );
        let (_, resolved) = run(&tree, &[]);
        assert_eq!(resolved.verdict.code(), Some("claude.base_url_invalid"));
    }
    // An empty array is the empty string, which unsets the variable, as an
    // empty string does.
    let tree = Tree::new();
    tree.file(
        USER,
        &format!(
            "{{\"env\": {{\"ANTHROPIC_AUTH_TOKEN\": \"{}\", \"ANTHROPIC_BASE_URL\": []}}}}",
            token.as_str()
        ),
    );
    let (_, resolved) = run(&tree, &[("ANTHROPIC_BASE_URL", "https://gw.example.com")]);
    assert_eq!(
        ready(&resolved).base_url.as_string(),
        "https://api.anthropic.com"
    );
    // Numbers are written as JavaScript writes them.
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env": {"ANTHROPIC_API_KEY": 12345678901234.0, "ANTHROPIC_BETAS": 1e21}}"#,
    );
    let (config, resolved) = run(&tree, &[]);
    assert!(config.settings.errors.is_empty());
    let endpoint = ready(&resolved);
    assert!(
        endpoint
            .auth
            .api_key
            .as_ref()
            .unwrap()
            .value
            .fixed()
            .unwrap()
            .matches("12345678901234")
    );
    assert!(endpoint.betas.is_empty(), "1e+21 is not a plain label");
}

#[test]
fn secrets_render_as_redacted_and_have_no_display_clone_or_serialize() {
    let value = Sentinel::new();
    let secret = Secret::new(value.as_str());
    assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
    assert_eq!(
        format!("{:#?}", (&secret, 1)),
        "(\n    Secret(<redacted>),\n    1,\n)"
    );

    // Each probe is ambiguous, and fails to compile, if Secret gains the
    // trait.
    trait AmbiguousIfDisplay<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfDisplay<()> for T {}
    impl<T: ?Sized + std::fmt::Display> AmbiguousIfDisplay<u8> for T {}
    <Secret as AmbiguousIfDisplay<_>>::probe();
    trait AmbiguousIfClone<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfClone<()> for T {}
    impl<T: Clone> AmbiguousIfClone<u8> for T {}
    <Secret as AmbiguousIfClone<_>>::probe();
    trait AmbiguousIfSerialize<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfSerialize<()> for T {}
    impl<T: ?Sized + serde::Serialize> AmbiguousIfSerialize<u8> for T {}
    <Secret as AmbiguousIfSerialize<_>>::probe();
    <ClaudeCredentials as AmbiguousIfSerialize<_>>::probe();
    <ClaudeCredentials as AmbiguousIfClone<_>>::probe();
}

fn auth(name: &str) -> AuthStatus {
    let text = match name {
        "claude-ai" => include_str!("../../../fixtures/claude-2.1.341/auth-status/claude-ai.json"),
        "login-managed-key" => {
            include_str!("../../../fixtures/claude-2.1.341/auth-status/login-managed-key.json")
        }
        "none" => include_str!("../../../fixtures/claude-2.1.341/auth-status/none.json"),
        "api-key-helper" => {
            include_str!("../../../fixtures/claude-2.1.341/auth-status/api-key-helper.json")
        }
        "auth-token" => {
            include_str!("../../../fixtures/claude-2.1.341/auth-status/auth-token.json")
        }
        _ => unreachable!(),
    };
    AuthStatus::parse(text.as_bytes()).unwrap()
}

#[test]
fn an_explicit_check_refines_only_no_usable_credential() {
    let refine = |name: &str| {
        let (_, resolved) = run(&Tree::new(), &[]);
        assert_eq!(resolved.login_kind(), LoginKind::NoUsableCredential);
        resolved.refine(&auth(name), "~/.claude")
    };
    let refined = refine("claude-ai");
    let Verdict::Unsupported(reason) = &refined.verdict else {
        panic!("{:?}", refined.verdict.code());
    };
    assert_eq!(reason.code, "claude.subscription");
    assert_eq!(refined.login_kind(), LoginKind::Subscription);
    let refined = refine("login-managed-key");
    assert_eq!(
        refined.verdict.reason().unwrap().text,
        "Claude Code keeps this API key in its own credential store, which Quip doesn't read. Export it as ANTHROPIC_API_KEY or add it to the env block of ~/.claude/settings.json."
    );
    assert_eq!(refined.login_kind(), LoginKind::KeychainKey);
    let refined = refine("none");
    assert!(
        matches!(&refined.verdict, Verdict::NotConfigured(reason) if reason.code == "claude.none")
    );
    // An answer that names nothing the transport serves keeps the verdict.
    let refined = refine("api-key-helper");
    assert_eq!(refined.verdict.code(), Some("claude.no_usable_credential"));

    // Other verdicts are kept whatever the check says.
    let key = Sentinel::new();
    let (_, resolved) = run(&Tree::new(), &[("ANTHROPIC_API_KEY", key.as_str())]);
    let resolved = resolved.refine(&auth("claude-ai"), "~/.claude");
    assert_eq!(resolved.login_kind(), LoginKind::Direct);
    let (_, resolved) = run(&Tree::new(), &[("CLAUDE_CODE_OAUTH_TOKEN", key.as_str())]);
    let resolved = resolved.refine(&auth("none"), "~/.claude");
    assert_eq!(resolved.verdict.code(), Some("claude.setup_token"));
}

/// A session loads user settings when a credential, endpoint or transport
/// value it needs comes from their env block (CT §3.1).
#[test]
fn values_only_in_user_settings_are_named_for_the_session() {
    let key = Sentinel::new();
    let token = Sentinel::new();
    let defaults = TransportPolicy::default();
    let forced = TransportPolicy {
        transport: claude::transport::TransportSetting::ClaudeSession,
        ..TransportPolicy::default()
    };
    let loads = |choice: TransportChoice, variable: &str| {
        let TransportChoice::Session(plan) = choice else {
            panic!("{choice:?}");
        };
        assert_eq!(plan.profile, SessionProfile::UserConfig);
        assert_eq!(plan.setting_sources, SettingSources::User);
        assert_eq!(plan.user_settings, Some(variable));
    };

    // A setup token only in user settings: an isolated session would have
    // no credential.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("CLAUDE_CODE_OAUTH_TOKEN", Sentinel::oauth_shaped().as_str())]),
    );
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.login_kind(), LoginKind::SetupToken);
    assert_eq!(resolved.user_settings, ["CLAUDE_CODE_OAUTH_TOKEN"]);
    loads(
        choose(
            resolved.login_kind(),
            &defaults,
            resolved.session_user_settings(),
        ),
        "CLAUDE_CODE_OAUTH_TOKEN",
    );

    // A forced session with the shell's gateway token and the gateway in
    // user settings would otherwise send that token to Anthropic.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_BASE_URL", "https://gateway.example")]),
    );
    let (_, resolved) = run(&tree, &[("ANTHROPIC_AUTH_TOKEN", token.as_str())]);
    assert_eq!(resolved.login_kind(), LoginKind::Direct);
    loads(
        choose(
            resolved.login_kind(),
            &forced,
            resolved.session_user_settings(),
        ),
        "ANTHROPIC_BASE_URL",
    );

    // A claude.ai login with a proxy and a gateway in user settings, found
    // before the explicit check.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[
            ("HTTPS_PROXY", "http://proxy.example:3128"),
            ("ANTHROPIC_BASE_URL", "https://gateway.example"),
            ("NODE_EXTRA_CA_CERTS", "/etc/corp.pem"),
        ]),
    );
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(
        resolved.user_settings,
        ["ANTHROPIC_BASE_URL", "HTTPS_PROXY", "NODE_EXTRA_CA_CERTS"]
    );
    let refined = resolved.refine(&auth("claude-ai"), "~/.claude");
    loads(
        choose(
            refined.login_kind(),
            &defaults,
            refined.session_user_settings(),
        ),
        "ANTHROPIC_BASE_URL",
    );

    // A credential in user settings next to the shell's key, and an empty
    // value that removes the shell's key, count too.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_AUTH_TOKEN", token.as_str())]),
    );
    let (_, resolved) = run(&tree, &[("ANTHROPIC_API_KEY", key.as_str())]);
    assert_eq!(
        resolved.session_user_settings(),
        Some("ANTHROPIC_AUTH_TOKEN")
    );
    let tree = Tree::new();
    tree.file(USER, &settings_env(&[("ANTHROPIC_API_KEY", "")]));
    let (_, resolved) = run(&tree, &[("ANTHROPIC_API_KEY", key.as_str())]);
    assert_eq!(resolved.login_kind(), LoginKind::NoUsableCredential);
    assert_eq!(resolved.session_user_settings(), Some("ANTHROPIC_API_KEY"));

    // Values the managed layer overrides, or that host management ignores,
    // don't count; the rest still do.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_BASE_URL", "https://gateway.example"),
            ("HTTPS_PROXY", "http://proxy.example:3128"),
        ]),
    )
    .file(
        MANAGED,
        &settings_env(&[("HTTPS_PROXY", "http://managed.example:3128")]),
    );
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.user_settings, ["ANTHROPIC_BASE_URL"]);
    let (_, resolved) = run(
        &tree,
        &[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("ANTHROPIC_API_KEY", key.as_str()),
        ],
    );
    assert!(resolved.user_settings.is_empty());

    // A forced session for the helper of user settings: Claude Code runs it
    // only with user setting sources, so the session loads them. Without
    // them it would fall back to another login, such as a claude.ai one.
    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"/opt/bin/user-key"}"#);
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.login_kind(), LoginKind::Direct);
    assert_eq!(resolved.user_settings, ["apiKeyHelper"]);
    loads(
        choose(
            resolved.login_kind(),
            &forced,
            resolved.session_user_settings(),
        ),
        "apiKeyHelper",
    );
    // The helper comes after a credential variable of the env block, which
    // fills the other slot, and before the endpoint.
    tree.file(
        USER,
        &serde_json::json!({
            "apiKeyHelper": "/opt/bin/user-key",
            "env": {
                "ANTHROPIC_API_KEY": key.as_str(),
                "ANTHROPIC_BASE_URL": "https://gateway.example",
            },
        })
        .to_string(),
    );
    let (config, resolved) = run(&tree, &[]);
    assert_eq!(
        resolved.user_settings,
        ["ANTHROPIC_API_KEY", "apiKeyHelper", "ANTHROPIC_BASE_URL"]
    );
    key.assert_absent("the resolution", rendered(&config, &resolved));
    // The managed layer's helper loads whatever the setting sources, and a
    // helper that fills no slot isn't Claude Code's credential either.
    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"/opt/bin/user-key"}"#)
        .file(MANAGED, r#"{"apiKeyHelper":"/opt/bin/managed-key"}"#);
    let (_, resolved) = run(&tree, &[]);
    assert_eq!(resolved.login_kind(), LoginKind::Direct);
    assert_eq!(resolved.session_user_settings(), None);
    assert!(matches!(
        choose(resolved.login_kind(), &forced, None),
        TransportChoice::Session(plan) if plan.setting_sources == SettingSources::None
    ));
    let tree = Tree::new();
    tree.file(USER, r#"{"apiKeyHelper":"/opt/bin/user-key"}"#);
    let (_, resolved) = run(
        &tree,
        &[
            ("ANTHROPIC_API_KEY", key.as_str()),
            ("ANTHROPIC_AUTH_TOKEN", token.as_str()),
        ],
    );
    assert_eq!(resolved.session_user_settings(), None);

    // Nothing in user settings: the session keeps the user's sources.
    let (config, resolved) = run(&Tree::new(), &[("ANTHROPIC_API_KEY", key.as_str())]);
    assert_eq!(resolved.session_user_settings(), None);
    assert!(matches!(
        choose(resolved.login_kind(), &forced, None),
        TransportChoice::Session(plan) if plan.setting_sources == SettingSources::None
    ));
    key.assert_absent("the resolution", rendered(&config, &resolved));
    assert_eq!(
        quip_external_config::guidance::CLAUDE_SESSION_USER_SETTINGS
            .render(&[("variable", "ANTHROPIC_BASE_URL")]),
        "ANTHROPIC_BASE_URL comes from your Claude Code user settings, so the Claude-session transport loads them, with hooks and plugins turned off."
    );
}

/// The redactor's values cover every credential the layers hold, whatever
/// the verdict and whether or not a request sends it, and leave routing
/// headers and ordinary query values alone (EP §10.3).
#[test]
fn redaction_credentials_cover_every_layer_credential_whatever_the_verdict() {
    let unsent = Sentinel::new();
    let sent = Sentinel::new();
    let oauth = Sentinel::oauth_shaped();
    let header = Sentinel::new();
    let password = Sentinel::new();
    let query_key = Sentinel::new();
    let tree = Tree::new();
    let headers = format!(
        "x-portkey-provider: anthropic-routing\nx-gateway-key: {}",
        header.as_str()
    );
    let base = format!(
        "https://gateway.example/v1?team=platform-routing&key={}",
        query_key.as_str()
    );
    tree.file(
        USER,
        &settings_env(&[
            ("ANTHROPIC_AUTH_TOKEN", unsent.as_str()),
            ("CLAUDE_CODE_OAUTH_TOKEN", oauth.as_str()),
            ("ANTHROPIC_CUSTOM_HEADERS", &headers),
            ("ANTHROPIC_BASE_URL", &base),
            ("CLAUDE_CODE_CLIENT_KEY", "certs/client-key.pem"),
        ]),
    );
    // The managed layer's token replaces the user's, which is never sent.
    tree.file(
        MANAGED,
        &settings_env(&[("ANTHROPIC_AUTH_TOKEN", sent.as_str())]),
    );
    let proxy = format!("http://proxy-user:{}@proxy.example:3128", password.as_str());
    let (config, resolved) = run(&tree, &[("HTTPS_PROXY", &proxy)]);
    let endpoint = ready(&resolved);
    assert!(
        endpoint
            .auth
            .bearer
            .as_ref()
            .unwrap()
            .value
            .fixed()
            .unwrap()
            .matches(sent.as_str())
    );
    let view = env(&[("HOME", "/home/u"), ("HTTPS_PROXY", &proxy)]);
    let credentials = config.redaction_credentials(&view);
    let debug = format!("{credentials:?}");
    for value in [&unsent, &sent, &oauth, &header, &password, &query_key] {
        value.assert_absent("the credential set's debug output", &debug);
    }
    let secrets = quip_secrets::KnownSecrets::with_credentials(
        std::iter::empty::<(&str, &str)>(),
        &credentials,
    );
    let text = format!(
        "{} {} {} {} {} {} anthropic-routing platform-routing certs/client-key.pem proxy-user",
        unsent.as_str(),
        sent.as_str(),
        oauth.as_str(),
        header.as_str(),
        password.as_str(),
        query_key.as_str(),
    );
    assert_eq!(
        secrets.redact_values(&text),
        "<redacted:ANTHROPIC_AUTH_TOKEN> <redacted:ANTHROPIC_AUTH_TOKEN> \
         <redacted:CLAUDE_CODE_OAUTH_TOKEN> <redacted:ANTHROPIC_CUSTOM_HEADERS> \
         <redacted:HTTPS_PROXY> <redacted:ANTHROPIC_BASE_URL> anthropic-routing \
         platform-routing certs/client-key.pem proxy-user"
    );

    // A refused credential is covered too.
    let tree = Tree::new();
    tree.file(
        USER,
        &settings_env(&[("ANTHROPIC_AUTH_TOKEN", oauth.as_str())]),
    );
    let (config, resolved) = run(&tree, &[]);
    assert_eq!(resolved.verdict.code(), Some("claude.oauth_shaped_token"));
    let credentials = config.redaction_credentials(&env(&[("HOME", "/home/u")]));
    assert_eq!(
        credentials.names().collect::<Vec<_>>(),
        ["ANTHROPIC_AUTH_TOKEN"]
    );
}
