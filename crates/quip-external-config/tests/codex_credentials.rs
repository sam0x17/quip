//! Codex provider and credential resolution (EP §4.3.2, §4.3.4, §4.1.7),
//! against the 0.175.0 fixtures in `fixtures/codex-0.175.0`, each in a
//! temporary `CODEX_HOME` with sentinels in every credential slot. Nothing
//! here reads the real `CODEX_HOME` or spawns anything, except the opt-in
//! Q19 test, which runs a real `codex` in a throwaway home without network.
#![cfg(feature = "credentials")]

mod support;

use quip_external_config::command::CommandKind;
use quip_external_config::{
    ConfigErrorKind, EnvView, Platform,
    codex::{
        self,
        catalog::{CatalogEntry, ReasoningLevel, WindowConfig, parse_catalog, quip_default},
        credentials::{CodexConfig, CodexCredentials, CodexOverrides, Verdict, resolve},
        layers::CodexInput,
        login::LoginState,
        models::{self, ListingInput, cli_trigger, context_choices, knobs, listing},
        provider::ProviderSource,
    },
    guidance,
};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use support::{Tree, env, sentinel::Sentinel};

const USER: &str = "/home/u/.codex/config.toml";

fn load(tree: &Tree, view: &EnvView, profile: Option<&str>) -> CodexConfig {
    tree.dir("/home/u/.codex").dir("/work");
    let fs = tree.fs();
    let home = codex::home(view, &fs).unwrap();
    CodexConfig::load(&CodexInput {
        env: view,
        fs: &fs,
        home: &home,
        cwd: Path::new("/work"),
        platform: Platform::Linux,
        profile,
    })
}

fn view_with(vars: &[(&str, &str)]) -> EnvView {
    let mut pairs = vec![("HOME", "/home/u")];
    pairs.extend_from_slice(vars);
    env(&pairs)
}

/// Everything a resolution can render, for sentinel checks.
fn rendered(config: &CodexConfig, resolved: &CodexCredentials) -> String {
    let mut text = format!("{config:?}\n{resolved:?}\n");
    for error in config.errors.iter().chain(&config.view.errors) {
        text.push_str(&format!(
            "{error}\n{}\n",
            serde_json::to_string(error).unwrap()
        ));
    }
    if let Some(reason) = resolved.verdict.reason() {
        text.push_str(&reason.text);
        text.push_str(&serde_json::to_string(reason).unwrap());
    }
    if let Verdict::Ready(endpoint) = &resolved.verdict {
        text.push_str(&endpoint.provenance().join("\n"));
        for header in &endpoint.headers {
            text.push_str(&header.source);
        }
        if let Some(bearer) = &endpoint.bearer {
            text.push_str(&bearer.label(&endpoint.provider_id));
        }
    }
    for notice in resolved.notices.iter().chain(&config.view.notices) {
        text.push_str(&notice.text);
    }
    text
}

/// A synthetic token in the ChatGPT access-token shape: a JWT whose payload
/// carries the `https://api.openai.com/auth` claim, with `marker` inside.
fn chatgpt_jwt(marker: &str) -> String {
    fn base64url(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..=chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }
    let header = base64url(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = base64url(
        format!(r#"{{"https://api.openai.com/auth":{{"chatgpt_account_id":"{marker}"}}}}"#)
            .as_bytes(),
    );
    format!("{header}.{payload}.c2lnbmF0dXJl")
}

#[test]
fn every_0_175_provider_fixture_resolves_as_codex_would() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-0.175.0/providers.json"
    ))
    .unwrap();
    assert_eq!(fixture["codex_version"], codex::FIXTURE_CODEX_VERSION);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 40, "{}", cases.len());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let (first, second) = (Sentinel::new(), Sentinel::new());
        let jwt = chatgpt_jwt(first.as_str());
        let fill = |text: &str| {
            text.replace("$SENTINEL2", second.as_str())
                .replace("$SENTINEL", first.as_str())
                .replace("$JWT", &jwt)
        };
        let tree = Tree::new();
        tree.file(USER, &fill(case["config"].as_str().unwrap()));
        if let Some(files) = case["files"].as_object() {
            for (path, text) in files {
                tree.file(path, &fill(text.as_str().unwrap()));
            }
        }
        let vars: Vec<(String, String)> = case["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), fill(value.as_str().unwrap())))
            .collect();
        let mut pairs = vec![("HOME".to_owned(), "/home/u".to_owned())];
        pairs.extend(vars);
        let view = EnvView::from_vars(pairs);
        let config = load(&tree, &view, case["profile"].as_str());
        let credential_env = case["credential_env"].as_str();
        let resolved = resolve(&config, &view, CodexOverrides { credential_env });
        let shown = rendered(&config, &resolved);
        first.assert_absent(name, &shown);
        second.assert_absent(name, &shown);
        assert!(!shown.contains(&jwt), "{name}: the token leaked");
        let expect = &case["expect"];
        if expect["code"] != guidance::CODEX_CONFIG_ERROR.code {
            assert_eq!(config.refusal(), None, "{name}");
        }
        if let Some(provider) = expect["provider"].as_str() {
            assert_eq!(resolved.provider.id, provider, "{name}");
        }
        if let Some(code) = expect["code"].as_str() {
            assert_eq!(resolved.verdict.code(), Some(code), "{name}");
            if let Some(text) = expect["text"].as_str() {
                assert_eq!(resolved.verdict.reason().unwrap().text, text, "{name}");
            }
            continue;
        }
        let ready = &expect["ready"];
        let Verdict::Ready(endpoint) = &resolved.verdict else {
            panic!("{name}: not ready: {:?}", resolved.verdict.code());
        };
        assert_eq!(endpoint.base_url.as_string(), ready["base_url"], "{name}");
        let credential = endpoint
            .bearer
            .as_ref()
            .map(|bearer| serde_json::to_value(bearer.source).unwrap())
            .unwrap_or(Value::Null);
        assert_eq!(credential, ready["credential"], "{name}");
        if let Some(secret) = endpoint.bearer.as_ref().and_then(|bearer| bearer.fixed()) {
            let expected = fill(ready["secret"].as_str().unwrap_or("$SENTINEL"));
            assert!(secret.matches(&expected), "{name}: wrong value");
        }
        let headers: Vec<&str> = endpoint.headers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            serde_json::to_value(&headers).unwrap(),
            ready["headers"],
            "{name}"
        );
        let query: Vec<&str> = endpoint.query.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            serde_json::to_value(&query).unwrap(),
            ready["query"],
            "{name}"
        );
        assert_eq!(
            serde_json::to_value(endpoint.billing).unwrap(),
            ready["billing"],
            "{name}"
        );
        if let Some(provider_name) = ready["name"].as_str() {
            assert_eq!(endpoint.name, provider_name, "{name}");
        }
        if let Some(source) = ready["base_url_source"].as_str() {
            assert_eq!(endpoint.base_url_source, source, "{name}");
        }
        if let Some(timeout) = ready["stream_idle_timeout_ms"].as_u64() {
            assert_eq!(endpoint.stream_idle_timeout_ms, Some(timeout), "{name}");
        }
        let notices: Vec<&str> = resolved.notices.iter().map(|n| n.code).collect();
        let expected: Vec<&str> = ready["notices"]
            .as_array()
            .map(|codes| codes.iter().map(|code| code.as_str().unwrap()).collect())
            .unwrap_or_default();
        assert_eq!(notices, expected, "{name}");
    }
}

#[test]
fn provider_tables_merge_key_by_key_over_the_layers_and_never_from_a_project() {
    let tree = Tree::new();
    let token = Sentinel::new();
    let project = Sentinel::new();
    tree.file(
        "/etc/codex/config.toml",
        "[model_providers.gw]\nname = \"Gateway\"\nbase_url = \"https://system.example/v1\"\nhttp_headers = { \"X-System\" = \"s\" }\n",
    )
    .file(
        USER,
        &format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nexperimental_bearer_token = \"{}\"\nhttp_headers = {{ \"X-User\" = \"u\" }}\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n",
            token.as_str()
        ),
    )
    .file(
        "/etc/codex/managed_config.toml",
        "[model_providers.gw]\nbase_url = \"https://managed.example/v1\"\n",
    )
    .file(
        "/work/.codex/config.toml",
        &format!(
            "model_provider = \"other\"\nopenai_base_url = \"https://project.example\"\n[model_providers.gw]\nbase_url = \"https://project.example/v1\"\nexperimental_bearer_token = \"{}\"\n",
            project.as_str()
        ),
    )
    .dir("/work/.git");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    assert!(config.view.trusted, "the project layer applies");
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert_eq!(endpoint.base_url.as_string(), "https://managed.example/v1");
    assert_eq!(
        endpoint.base_url_source,
        "base_url of model_providers.gw in /etc/codex/managed_config.toml"
    );
    let bearer = endpoint.bearer.as_ref().unwrap();
    assert!(bearer.fixed().unwrap().matches(token.as_str()));
    let headers: Vec<&str> = endpoint.headers.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(headers, ["x-system", "x-user"]);
    // The project's values never reach the resolution, nor its redaction.
    let shown = rendered(&config, &resolved);
    project.assert_absent("resolution", &shown);
    let credentials = config.redaction_credentials(&view, None);
    assert_eq!(
        credentials.names().collect::<Vec<_>>(),
        ["experimental_bearer_token"]
    );

    // Each value names the layer it came from, not the highest layer that
    // mentions the table.
    let tree = Tree::new();
    let token = Sentinel::new();
    tree.file(
        "/etc/codex/config.toml",
        &format!(
            "[model_providers.gw]\nname = \"Gateway\"\nbase_url = \"https://system.example/v1\"\nexperimental_bearer_token = \"{}\"\n",
            token.as_str()
        ),
    )
    .file(
        USER,
        "model_provider = \"gw\"\n[model_providers.gw]\nhttp_headers = { \"X-User\" = \"u\" }\n",
    );
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert_eq!(
        endpoint.base_url_source,
        "base_url of model_providers.gw in /etc/codex/config.toml"
    );
    let bearer = endpoint.bearer.as_ref().unwrap();
    assert!(bearer.fixed().unwrap().matches(token.as_str()));
    assert_eq!(bearer.layer, "/etc/codex/config.toml");
    assert_eq!(
        bearer.label("gw"),
        "experimental_bearer_token of model_providers.gw in /etc/codex/config.toml"
    );
}

#[test]
fn the_quip_profile_layer_sits_between_user_and_project() {
    let tree = Tree::new();
    let key = Sentinel::new();
    tree.file(USER, "model_provider = \"openai\"\nmodel = \"user-model\"\n")
        .file(
            "/home/u/.codex/work.config.toml",
            "model_provider = \"gw\"\nmodel_reasoning_effort = \"high\"\n[model_providers.gw]\nname = \"Gateway\"\nbase_url = \"https://gw.example/v1\"\nenv_key = \"GW_KEY\"\n",
        );
    let view = view_with(&[("GW_KEY", key.as_str())]);
    let config = load(&tree, &view, Some("work"));
    let resolved = resolve(&config, &view, CodexOverrides::default());
    assert_eq!(resolved.provider.id, "gw");
    assert_eq!(resolved.provider.source, ProviderSource::ProfileConfig);
    assert!(matches!(resolved.verdict, Verdict::Ready(_)));
    assert_eq!(config.view.model().unwrap().0, "user-model");
    assert_eq!(config.view.reasoning().effort, Some("high"));

    // Without the setting, the profile file is not read.
    let config = load(&tree, &view, None);
    assert_eq!(
        resolve(&config, &view, CodexOverrides::default())
            .provider
            .id,
        "openai"
    );

    // A profile file that doesn't exist reads as empty, with a notice; a
    // name Codex would refuse is never read.
    let config = load(&tree, &view, Some("missing"));
    assert_eq!(
        config
            .view
            .notices
            .iter()
            .map(|n| n.code)
            .collect::<Vec<_>>(),
        [guidance::CODEX_PROFILE_MISSING.code]
    );
    assert_eq!(
        config.view.notices[0].text,
        "[providers.codex] profile = \"missing\" selects ~/.codex/missing.config.toml, which doesn't exist; Codex reads it as empty"
    );
    let config = load(&tree, &view, Some("../work"));
    assert!(config.view.notices.is_empty());
    assert_eq!(
        resolve(&config, &view, CodexOverrides::default())
            .provider
            .id,
        "openai"
    );
}

#[test]
fn a_legacy_profile_blocks_every_codex_target() {
    let tree = Tree::new();
    tree.file(USER, "profile = \"work\"\n");
    let view = view_with(&[("CODEX_API_KEY", Sentinel::new().as_str())]);
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    assert!(matches!(resolved.verdict, Verdict::Unsupported(_)));
    assert_eq!(
        resolved.verdict.reason().unwrap().text,
        "~/.codex/config.toml sets profile = \"work\" (or a [profiles.work] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to ~/.codex/work.config.toml and remove the legacy line. To use it in Quip, set [providers.codex] profile = \"work\"."
    );
    // A [profiles.x] table blocks only when x is the selected profile.
    let tree = Tree::new();
    tree.file(USER, "[profiles.work]\nmodel = \"x\"\n");
    let config = load(&tree, &view, Some("work"));
    assert_eq!(
        resolve(&config, &view, CodexOverrides::default())
            .verdict
            .code(),
        Some(guidance::CODEX_LEGACY_PROFILE.code)
    );
    let config = load(&tree, &view, Some("other"));
    assert!(matches!(
        resolve(&config, &view, CodexOverrides::default()).verdict,
        Verdict::Ready(_)
    ));
}

#[test]
fn the_q19_profile_fixture_matches_quips_resolver() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-0.175.0/profiles.json"
    ))
    .unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let tree = Tree::new();
        for (file, text) in case["files"].as_object().unwrap() {
            tree.file(&format!("/home/u/.codex/{file}"), text.as_str().unwrap());
        }
        let view = view_with(&[]);
        let config = load(&tree, &view, case["profile"].as_str());
        let resolved = resolve(&config, &view, CodexOverrides::default());
        let quip = &case["quip"];
        assert_eq!(resolved.verdict.code(), quip["code"].as_str(), "{name}");
        if let Some(provider) = quip["provider"].as_str() {
            assert_eq!(resolved.provider.id, provider, "{name}");
            assert_eq!(
                serde_json::to_value(resolved.provider.source).unwrap(),
                quip["source"],
                "{name}"
            );
        }
    }
}

/// `0.177.3` as numbers; `None` for anything else.
fn version_numbers(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    let numbers = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(numbers)
}

/// How the profiles gate takes a Codex version.
#[derive(Debug, PartialEq, Eq)]
enum GateVersion {
    /// A version the gate passed on: `checked_with`.
    Checked,
    /// A newer patch of a checked version: the cases run with a note.
    Untested,
    /// Anything else: the gate needs re-pinning first.
    Unpinned,
}

fn gate_version(version: &str, checked: &[&str]) -> GateVersion {
    if checked.contains(&version) {
        return GateVersion::Checked;
    }
    let Some((major, minor, patch)) = version_numbers(version) else {
        return GateVersion::Unpinned;
    };
    let newer_patch = checked
        .iter()
        .filter_map(|known| version_numbers(known))
        .any(|(known_major, known_minor, known_patch)| {
            (known_major, known_minor) == (major, minor) && patch > known_patch
        });
    if newer_patch {
        GateVersion::Untested
    } else {
        GateVersion::Unpinned
    }
}

/// The fixture's `checked_with` is the list of versions whose configuration
/// reading Quip calls tested ([`codex::TESTED_CODEX_VERSIONS`]), and the
/// gate runs a newer patch of a checked version with a note instead of
/// failing on the pin.
#[test]
fn the_profiles_gate_takes_a_newer_patch_with_a_note() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-0.175.0/profiles.json"
    ))
    .unwrap();
    let checked: Vec<&str> = fixture["checked_with"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| version.as_str().unwrap())
        .collect();
    assert_eq!(checked, codex::TESTED_CODEX_VERSIONS);
    assert_eq!(fixture["codex_version"], codex::FIXTURE_CODEX_VERSION);
    assert_eq!(gate_version("0.177.3", &checked), GateVersion::Checked);
    assert_eq!(gate_version("0.175.0", &checked), GateVersion::Checked);
    assert_eq!(gate_version("0.177.9", &checked), GateVersion::Untested);
    assert_eq!(gate_version("0.175.4", &checked), GateVersion::Untested);
    for unpinned in ["0.177.1", "0.178.0", "1.177.3", "0.177", "0.177.4-alpha.1"] {
        assert_eq!(
            gate_version(unpinned, &checked),
            GateVersion::Unpinned,
            "{unpinned}"
        );
    }
}

/// Q19 against a real Codex: set `QUIP_TEST_REAL_CODEX` to its path. Each
/// case runs in a throwaway `HOME` and `CODEX_HOME` with a cleared
/// environment and proxies pointing at a closed port, and on macOS inside a
/// sandbox that denies outbound network. A version the gate passed on runs
/// as it is; a newer patch of one, as an auto-updated Codex brings, runs
/// with an "untested version" note on stderr; anything else fails until
/// the gate is re-pinned.
#[test]
#[ignore = "runs the real codex named by QUIP_TEST_REAL_CODEX in a throwaway CODEX_HOME"]
fn real_codex_reads_profiles_as_the_fixture_records() {
    let program = std::env::var_os("QUIP_TEST_REAL_CODEX")
        .expect("QUIP_TEST_REAL_CODEX names the codex binary");
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../fixtures/codex-0.175.0/profiles.json"
    ))
    .unwrap();
    let version = std::process::Command::new(&program)
        .arg("--version")
        .env_clear()
        .env("CODEX_HOME", tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    let version = version.split_whitespace().last().unwrap_or_default();
    let checked: Vec<&str> = fixture["checked_with"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    match gate_version(version, &checked) {
        GateVersion::Checked => {}
        GateVersion::Untested => eprintln!(
            "note: Codex {version} is an untested version: this gate passed on {}; \
             running the cases anyway",
            checked.join(", ")
        ),
        GateVersion::Unpinned => panic!(
            "Codex {version:?} is neither a version this gate passed on ({}) nor a newer \
             patch of one. Once every case passes on it, add it to checked_with in \
             fixtures/codex-0.175.0/profiles.json and to codex::TESTED_CODEX_VERSIONS.",
            checked.join(", ")
        ),
    }
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (home, codex_home, work) = (
            root.path().join("home"),
            root.path().join("codex"),
            root.path().join("work"),
        );
        for dir in [&home, &codex_home, &work] {
            std::fs::create_dir(dir).unwrap();
        }
        for (file, text) in case["files"].as_object().unwrap() {
            std::fs::write(codex_home.join(file), text.as_str().unwrap()).unwrap();
        }
        let mut argv: Vec<String> = Vec::new();
        if let Some(profile) = case["profile"].as_str() {
            argv.extend(["--profile".into(), profile.into()]);
        }
        argv.extend(
            fixture["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap().to_owned()),
        );
        let mut command = if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("/usr/bin/sandbox-exec");
            command
                .arg("-p")
                .arg("(version 1)(allow default)(deny network-outbound)(allow network-outbound (remote unix-socket))")
                .arg(&program);
            command
        } else {
            std::process::Command::new(&program)
        };
        let output = command
            .args(&argv)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("CODEX_HOME", &codex_home)
            .env("TMPDIR", root.path())
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .current_dir(&work)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let expected = &case["codex"];
        assert_eq!(
            output.status.code(),
            expected["exit"].as_i64().map(|code| code as i32),
            "{name}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().next().unwrap_or_default();
        if let Some(start) = expected["stderr_starts"].as_str() {
            assert!(first.starts_with(start), "{name}: {first}");
        }
        if let Some(part) = expected["stderr_contains"].as_str() {
            assert!(first.contains(part), "{name}: {first}");
        }
        for credential in ["auth.json", ".credentials.json"] {
            assert!(!codex_home.join(credential).exists(), "{name}");
        }
    }
}

#[test]
fn a_file_or_key_codex_refuses_to_start_with_blocks_every_codex_target() {
    let key = Sentinel::new();
    let view = view_with(&[("CODEX_API_KEY", key.as_str())]);
    // A trusted project layer Codex can't parse stops it too.
    let tree = Tree::new();
    tree.file(USER, "[projects.\"/work\"]\ntrust_level = \"trusted\"\n")
        .file("/work/.codex/config.toml", "model = [\n")
        .dir("/work/.git");
    let config = load(&tree, &view, None);
    assert!(config.view.trusted);
    let refusal = config.view.refusal.as_ref().expect("the project layer");
    assert_eq!(refusal.file.as_str(), "/work/.codex/config.toml");
    assert_eq!(refusal.kind, ConfigErrorKind::InvalidToml);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    assert_eq!(
        resolved.verdict.code(),
        Some(guidance::CODEX_CONFIG_ERROR.code)
    );
    key.assert_absent("refusal", rendered(&config, &resolved));

    // So does a wrong type on any key the layers are read for.
    for text in [
        "model = 5\n",
        "model_reasoning_effort = 1\n",
        "project_root_markers = \".git\"\n",
        "projects = 1\n",
        "chatgpt_base_url = 1\n",
        "model_providers = \"x\"\n",
    ] {
        let tree = Tree::new();
        tree.file(USER, text);
        let config = load(&tree, &view, None);
        assert_eq!(
            resolve(&config, &view, CodexOverrides::default())
                .verdict
                .code(),
            Some(guidance::CODEX_CONFIG_ERROR.code),
            "{text}"
        );
    }

    // A negative token count is reported and dropped, but Codex reads it as
    // an i64 and starts, so Quip does too.
    let tree = Tree::new();
    tree.file(USER, "model_context_window = -1\n");
    let config = load(&tree, &view, None);
    assert_eq!(config.view.errors.len(), 1);
    assert_eq!(config.refusal(), None);
    assert!(matches!(
        resolve(&config, &view, CodexOverrides::default()).verdict,
        Verdict::Ready(_)
    ));
}

#[test]
fn a_fedramp_key_carries_codexs_header_over_a_configured_one() {
    let key = format!("sk-proj-fedramp-{}", Sentinel::new().as_str());
    let tree = Tree::new();
    tree.file(
        USER,
        "model_provider = \"gw\"\n[model_providers.gw]\nname = \"OpenAI\"\nenv_key = \"GW_KEY\"\nhttp_headers = { \"X-OpenAI-Fedramp\" = \"false\" }\n",
    );
    let view = view_with(&[("GW_KEY", &key)]);
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert_eq!(
        endpoint.base_url.as_string(),
        codex::credentials::FEDRAMP_API_BASE_URL
    );
    let [header] = endpoint.headers.as_slice() else {
        panic!("{:?}", endpoint.headers);
    };
    assert_eq!(header.name, "x-openai-fedramp");
    assert!(header.value.matches("true"));
    assert_eq!(endpoint.billing, quip_types::Billing::Metered);
    // An ordinary key gets neither.
    let view = view_with(&[("GW_KEY", Sentinel::new().as_str())]);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert_eq!(endpoint.base_url.as_string(), "https://api.openai.com/v1");
    assert!(endpoint.headers[0].value.matches("false"));
}

#[test]
fn config_errors_from_a_malformed_table_never_carry_its_bearer() {
    let secret = Sentinel::new();
    let s = secret.as_str();
    let corruptions = [
        format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"G\"\nhttp_headers = \"Bearer {s}\"\n"
        ),
        format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"G\"\nquery_params = {{ key = [\"{s}\"] }}\n"
        ),
        format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"G\"\nexperimental_bearer_token = [\"{s}\"]\n"
        ),
        format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"G\"\nbase_url = {{ url = \"https://u:{s}@gw.example\" }}\n"
        ),
        format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"G\"\nenv_http_headers = {{ \"X-Key\" = {{ v = \"{s}\" }} }}\n"
        ),
        format!("model_provider = \"gw\"\n[model_providers]\ngw = \"{s}\"\n"),
        format!("openai_base_url = [\"https://u:{s}@proxy.example\"]\nchatgpt_base_url = 1\n"),
        format!("[model_providers.gw]\nexperimental_bearer_token = \"{s}\n"),
        format!("[model_providers.gw]\nhttp_headers = {{ \"k\" = {s} }}\n"),
    ];
    for (index, text) in corruptions.iter().enumerate() {
        let tree = Tree::new();
        tree.file(USER, text);
        let view = view_with(&[]);
        let config = load(&tree, &view, None);
        let errors: Vec<_> = config.errors.iter().chain(&config.view.errors).collect();
        assert!(!errors.is_empty(), "case {index}");
        for error in &errors {
            assert!(matches!(
                error.kind,
                ConfigErrorKind::WrongType { .. } | ConfigErrorKind::InvalidToml
            ));
            assert!(error.line >= 1, "case {index}: {error:?}");
        }
        let resolved = resolve(&config, &view, CodexOverrides::default());
        secret.assert_absent(&format!("case {index}"), rendered(&config, &resolved));
    }
}

#[test]
fn redaction_covers_every_configured_credential_whatever_the_verdict() {
    let (bearer, header, query, env_key, env_header, credential_env, password) = (
        Sentinel::new(),
        Sentinel::new(),
        Sentinel::new(),
        Sentinel::new(),
        Sentinel::new(),
        Sentinel::new(),
        Sentinel::new(),
    );
    let tree = Tree::new();
    tree.file(
        USER,
        &format!(
            "model_provider = \"amazon-bedrock\"\nopenai_base_url = \"https://u:{}@proxy.example/v1\"\n[model_providers.gw]\nname = \"G\"\nenv_key = \"PLAIN_NAME\"\nexperimental_bearer_token = \"{}\"\nhttp_headers = {{ \"X-Api-Key\" = \"{}\", \"X-Route\" = \"eu-west\" }}\nquery_params = {{ key = \"{}\" }}\nenv_http_headers = {{ \"X-Gateway-Auth\" = \"HEADER_VALUE\" }}\n",
            password.as_str(),
            bearer.as_str(),
            header.as_str(),
            query.as_str()
        ),
    );
    let view = view_with(&[
        ("PLAIN_NAME", env_key.as_str()),
        ("HEADER_VALUE", env_header.as_str()),
        ("MY_GATEWAY", credential_env.as_str()),
    ]);
    let config = load(&tree, &view, None);
    // The provider in use is unsupported, and the gateway is unused.
    let resolved = resolve(&config, &view, CodexOverrides::default());
    assert_eq!(
        resolved.verdict.code(),
        Some(guidance::CODEX_CLOUD_PROVIDER.code)
    );
    let credentials = config.redaction_credentials(&view, Some("MY_GATEWAY"));
    let mut names: Vec<&str> = credentials.names().collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "HEADER_VALUE",
            "MY_GATEWAY",
            "PLAIN_NAME",
            "experimental_bearer_token",
            "http_headers",
            "openai_base_url",
            "query_params"
        ]
    );
    let scrubber = config.scrubber(&view, Some("MY_GATEWAY"));
    for sentinel in [
        &bearer,
        &header,
        &query,
        &env_key,
        &env_header,
        &credential_env,
        &password,
    ] {
        let text = format!("error: {} rejected", sentinel.as_str());
        sentinel.assert_absent("scrubbed", scrubber.scrub(&text));
    }
    assert!(scrubber.scrub("route eu-west").contains("eu-west"));
}

#[test]
fn login_status_refines_only_a_missing_codex_login() {
    let tree = Tree::new();
    tree.file(USER, "");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let base = || resolve(&config, &view, CodexOverrides::default());
    assert_eq!(
        base().verdict.code(),
        Some(guidance::CODEX_NEEDS_CODEX_LOGIN.code)
    );
    for (state, code) in [
        (LoginState::ChatGpt, Some("codex.chatgpt")),
        (LoginState::ApiKey, Some("codex.api_key_login")),
        (LoginState::Token, Some("codex.token_login")),
        (LoginState::CloudProvider, Some("codex.cloud_provider")),
        (LoginState::NotLoggedIn, Some("codex.not_logged_in")),
        (LoginState::Other, Some("codex.needs_codex_login")),
    ] {
        assert_eq!(
            base().refine(state, "~/.codex").verdict.code(),
            code,
            "{state:?}"
        );
    }
    assert_eq!(
        base()
            .refine(LoginState::ApiKey, "~/.codex")
            .verdict
            .reason()
            .unwrap()
            .text,
        "Codex keeps its API key in its own credential store, which Quip doesn't read. Export the key as CODEX_API_KEY (Codex uses it too), or define a provider with env_key in ~/.codex/config.toml."
    );
    assert_eq!(
        base()
            .refine(LoginState::NotLoggedIn, "~/.codex")
            .verdict
            .reason()
            .unwrap()
            .text,
        "Codex isn't signed in and the provider openai needs an OpenAI login. Set CODEX_API_KEY or configure a provider with env_key."
    );
    // A usable verdict is never refined.
    let view = view_with(&[("CODEX_API_KEY", Sentinel::new().as_str())]);
    let ready = resolve(&config, &view, CodexOverrides::default());
    assert!(matches!(
        ready.refine(LoginState::ChatGpt, "~/.codex").verdict,
        Verdict::Ready(_)
    ));
}

fn entry(slug: &str, priority: i64, lite: bool, mode: Option<&str>) -> CatalogEntry {
    CatalogEntry {
        slug: slug.into(),
        visibility: Some("list".into()),
        priority: Some(priority),
        supported_in_api: Some(true),
        context_window: Some(272_000),
        use_responses_lite: Some(lite),
        tool_mode: mode.map(str::to_owned),
        default_reasoning_level: Some("medium".into()),
        supported_reasoning_levels: ["low", "medium", "high"]
            .iter()
            .map(|effort| ReasoningLevel {
                effort: (*effort).into(),
                description: format!("{effort} effort"),
            })
            .collect(),
        ..CatalogEntry::default()
    }
}

#[test]
fn the_drivable_filter_hides_lite_and_code_mode_models_unless_untested() {
    let entries = vec![
        entry("lite-default", 0, true, Some("code_mode_only")),
        entry("code-only", 1, false, Some("code_mode_only")),
        entry("direct", 2, false, Some("direct")),
        entry("code-mode", 3, false, Some("code_mode")),
        entry("unknown-mode", 4, false, Some("future_mode")),
        entry("lite-direct", 5, true, None),
    ];
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.is_drivable())
            .map(|e| e.slug.as_str())
            .collect::<Vec<_>>(),
        ["direct", "code-mode", "unknown-mode"]
    );
    let tree = Tree::new();
    tree.file(USER, "");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let input = |untested| ListingInput {
        view: &config.view,
        entries: &entries,
        openai: true,
        untested,
        extra: &[],
        pipe: false,
        chatgpt: false,
    };
    let hidden = listing(&input(false));
    let slugs = |listing: &models::CodexListing| {
        listing
            .models
            .iter()
            .map(|m| (m.slug.clone(), m.untested))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        slugs(&hidden),
        [
            ("direct".to_owned(), false),
            ("code-mode".to_owned(), false),
            ("unknown-mode".to_owned(), false)
        ]
    );
    assert_eq!(
        hidden.not_drivable,
        ["lite-default", "code-only", "lite-direct"]
    );
    assert_eq!(hidden.default.as_deref(), Some("direct"));
    assert_eq!(
        hidden.default_note.as_deref(),
        Some(
            "Codex's default lite-default uses a tool format Quip doesn't support yet; using direct"
        )
    );
    assert_eq!(
        guidance::CODEX_MODEL_NOT_DRIVABLE.render(&[("slug", "lite-default")]),
        "lite-default uses a Codex tool format Quip doesn't support yet. Choose another model, or set [providers.codex] untested_models = true to try it."
    );
    let shown = listing(&input(true));
    assert_eq!(shown.models.len(), 6);
    assert!(shown.models[0].untested && shown.models[0].slug == "lite-default");
    assert!(shown.not_drivable.is_empty());
    assert_eq!(shown.default.as_deref(), Some("lite-default"));
    assert_eq!(quip_default(&entries, true).replaced, None);
    // Through the Codex pipe every model is drivable and none is marked
    // (CP §4.4).
    let piped = listing(&ListingInput {
        pipe: true,
        ..input(false)
    });
    assert_eq!(piped.models.len(), 6);
    assert!(piped.models.iter().all(|model| !model.untested));
    assert!(piped.not_drivable.is_empty() && piped.default_note.is_none());
    assert_eq!(piped.default.as_deref(), Some("lite-default"));
}

#[test]
fn a_forced_pipe_requires_catalog_entries_even_for_explicit_models() {
    let entries = vec![
        entry("ordinary", 0, false, None),
        entry("available", 1, true, None),
    ];
    let tree = Tree::new();
    tree.file(USER, "model = \"stale\"\n");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let extras = vec!["missing".to_owned(), "available".to_owned()];
    let input = ListingInput {
        view: &config.view,
        entries: &entries,
        openai: false,
        untested: true,
        extra: &extras,
        pipe: true,
        chatgpt: false,
    };
    let filtered = listing(&input);
    assert_eq!(filtered.missing, ["stale", "missing"]);
    assert_eq!(filtered.models.len(), 1);
    assert_eq!(filtered.default.as_deref(), Some("available"));
    let absent = listing(&ListingInput {
        extra: &[],
        ..input
    });
    assert!(absent.default.is_none() && absent.models.is_empty());
    let unset = Tree::new();
    unset.file(USER, "");
    let base = load(&unset, &view, None);
    let implicit = listing(&ListingInput {
        view: &base.view,
        extra: &[],
        ..input
    });
    assert_eq!(implicit.default.as_deref(), Some("ordinary"));
}

#[test]
fn listing_follows_the_provider_and_the_configured_model() {
    let entries = vec![
        entry("lite-default", 0, true, Some("code_mode_only")),
        entry("direct", 2, false, None),
        CatalogEntry {
            visibility: Some("hide".into()),
            ..entry("hidden", 1, false, None)
        },
        CatalogEntry {
            supported_in_api: Some(false),
            ..entry("chat-only", 1, false, None)
        },
    ];
    // A configured Lite model is hidden, with a note naming it.
    let tree = Tree::new();
    tree.file(USER, "model = \"lite-default\"\n");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let extra = vec!["extra-model".to_owned(), "has space".to_owned()];
    let openai = listing(&ListingInput {
        view: &config.view,
        entries: &entries,
        openai: true,
        untested: false,
        extra: &extra,
        pipe: false,
        chatgpt: false,
    });
    assert_eq!(
        openai
            .models
            .iter()
            .map(|m| m.slug.as_str())
            .collect::<Vec<_>>(),
        ["direct", "extra-model"]
    );
    assert_eq!(openai.default.as_deref(), Some("direct"));
    assert_eq!(
        openai.default_note.as_deref(),
        Some("lite-default uses a tool format Quip doesn't support yet; using direct")
    );
    let chatgpt = listing(&ListingInput {
        view: &config.view,
        entries: &entries,
        openai: true,
        untested: false,
        extra: &[],
        pipe: true,
        chatgpt: true,
    });
    // A ChatGPT login's picker shows the model an API key may not use, and
    // the pipe drives the configured Lite model.
    assert_eq!(
        chatgpt
            .models
            .iter()
            .map(|m| m.slug.as_str())
            .collect::<Vec<_>>(),
        ["lite-default", "chat-only", "direct"]
    );
    assert_eq!(chatgpt.default.as_deref(), Some("lite-default"));
    assert_eq!(chatgpt.default_note, None);
    // Another provider lists its configured model and the extras only.
    let tree = Tree::new();
    tree.file(USER, "model = \"qwen3:32b\"\n");
    let config = load(&tree, &view, None);
    let local = listing(&ListingInput {
        view: &config.view,
        entries: &entries,
        openai: false,
        untested: false,
        extra: &extra,
        pipe: false,
        chatgpt: false,
    });
    assert_eq!(
        local
            .models
            .iter()
            .map(|m| m.slug.as_str())
            .collect::<Vec<_>>(),
        ["qwen3:32b", "extra-model"]
    );
    assert_eq!(local.default.as_deref(), Some("qwen3:32b"));
    assert_eq!(local.default_source, "model in ~/.codex/config.toml");
    // Without catalog metadata a model is text only, with the minimal efforts.
    let model = &local.models[0];
    assert!(model.entry.is_none() && !model.accepts_images());
    assert_eq!(
        model
            .efforts()
            .iter()
            .map(|l| l.effort.as_str())
            .collect::<Vec<_>>(),
        models::MINIMAL_EFFORTS
    );
    assert_eq!(
        model.window(&WindowConfig::default()).context_window,
        128_000
    );
}

#[test]
fn effort_summary_and_verbosity_follow_codex_keys_and_the_catalog() {
    let catalog = br#"{"models":[
        {"slug":"m","context_window":272000,"default_reasoning_level":"medium",
         "supported_reasoning_levels":[{"effort":"low","description":"Fast"},{"effort":"medium","description":"Balanced"},{"effort":"xhigh","description":"Deep"},{"effort":"Bad Effort"},{"effort":"low"}],
         "support_verbosity":true,"default_verbosity":"low","input_modalities":["text"],
         "supports_reasoning_summary_parameter":true},
        {"slug":"n","supports_reasoning_summary_parameter":false,"support_verbosity":"yes",
         "supported_reasoning_levels":[{"effort":"high"}],"use_responses_lite":"maybe","tool_mode":7}
    ]}"#;
    let file = quip_external_config::PathLabel::new(Path::new("/catalog.json"), None);
    let parsed = parse_catalog(catalog, &file).unwrap();
    assert_eq!(parsed.skipped, 0, "wrong-typed new fields read as absent");
    let (m, n) = (&parsed.entries[0], &parsed.entries[1]);
    assert_eq!(
        m.efforts()
            .iter()
            .map(|l| (l.effort.as_str(), l.description.as_str()))
            .collect::<Vec<_>>(),
        [("low", "Fast"), ("medium", "Balanced"), ("xhigh", "Deep")]
    );
    assert!(!m.accepts_images() && n.accepts_images());
    assert!(n.is_drivable() && n.support_verbosity.is_none());
    let listed = |entry: &CatalogEntry| models::ListedModel {
        slug: entry.slug.clone(),
        entry: Some(entry.clone()),
        untested: false,
    };
    let tree = Tree::new();
    tree.file(USER, "");
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let defaults = knobs(&config.view, &listed(m), "auto");
    assert_eq!(defaults.default_effort.as_deref(), Some("medium"));
    assert_eq!(defaults.summary.as_deref(), Some("auto"));
    assert_eq!(defaults.verbosity.as_deref(), Some("low"));
    assert_eq!(knobs(&config.view, &listed(m), "none").summary, None);
    let other = knobs(&config.view, &listed(n), "detailed");
    assert_eq!((other.summary, other.verbosity), (None, None));

    // Codex's keys win, from any layer, a trusted project's included; an
    // effort the model doesn't offer falls back to the catalog's.
    let tree = Tree::new();
    tree.file(
        USER,
        "model_reasoning_effort = \"xhigh\"\nmodel_reasoning_summary = \"concise\"\nmodel_verbosity = \"high\"\n[projects.\"/work\"]\ntrust_level = \"trusted\"\n",
    )
    .file("/work/.codex/config.toml", "model_reasoning_summary = \"detailed\"\n")
    .dir("/work/.git");
    let config = load(&tree, &view, None);
    let set = knobs(&config.view, &listed(m), "auto");
    assert_eq!(set.default_effort.as_deref(), Some("xhigh"));
    assert_eq!(set.summary.as_deref(), Some("detailed"));
    assert_eq!(set.verbosity.as_deref(), Some("high"));
    let tree = Tree::new();
    tree.file(
        USER,
        "model_reasoning_effort = \"max\"\nmodel_reasoning_summary = \"none\"\n",
    );
    let config = load(&tree, &view, None);
    let fallback = knobs(&config.view, &listed(m), "auto");
    assert_eq!(fallback.default_effort.as_deref(), Some("medium"));
    assert_eq!(fallback.summary, None);
}

#[test]
fn context_choices_and_the_cli_trigger_follow_the_window() {
    let model = entry("gpt-5.5", 0, false, None);
    let window =
        quip_external_config::codex::catalog::window(Some(&model), &WindowConfig::default());
    assert_eq!(
        (window.context_window, window.effective, window.auto_compact),
        (272_000, 258_400, 244_800)
    );
    assert_eq!(context_choices(&window), [65_536, 131_072, 258_400]);
    assert_eq!(cli_trigger(&window, 258_400), 244_800);
    assert_eq!(cli_trigger(&window, 131_072), 117_964);
    let small = quip_external_config::codex::catalog::window(
        Some(&CatalogEntry {
            context_window: Some(100_000),
            ..model.clone()
        }),
        &WindowConfig::default(),
    );
    assert_eq!(context_choices(&small), [65_536, 95_000]);
}

/// The command a ready resolution's bearer runs.
fn auth_command(resolved: &CodexCredentials) -> &quip_external_config::command::CommandCredential {
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("not ready: {:?}", resolved.verdict.code());
    };
    let bearer = endpoint.bearer.as_ref().expect("a bearer");
    bearer.value.command().expect("an auth command")
}

#[test]
fn an_auth_command_takes_codexs_defaults_and_its_own_keys() {
    let tree = Tree::new();
    let argument = Sentinel::new();
    tree.file(
        USER,
        &format!(
            "model_provider = \"gw\"\n[model_providers.gw]\nname = \"Gateway\"\n\
             base_url = \"https://gw.example/v1\"\n[model_providers.gw.auth]\n\
             command = \"bin/print-token\"\nargs = [\"--audience\", \"{}\"]\n",
            argument.as_str()
        ),
    );
    let view = view_with(&[("PATH", ".:/usr/bin")]);
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let command = auth_command(&resolved);
    assert_eq!(command.kind(), CommandKind::CodexAuth);
    assert_eq!(command.label(), "the auth command of model_providers.gw");
    // The default cwd is CODEX_HOME, and a path with a `/` is under it.
    assert_eq!(command.spec().cwd(), Path::new("/home/u/.codex"));
    assert_eq!(command.spec().timeout(), Duration::from_millis(5_000));
    assert_eq!(
        command.spec().refresh(),
        Some(Duration::from_millis(300_000))
    );
    assert_eq!(command.spec().env().get("PATH"), Some("/usr/bin"));
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        unreachable!()
    };
    assert_eq!(
        endpoint.provenance()[1],
        "credential: the auth command of model_providers.gw in ~/.codex/config.toml -> \
         Authorization: Bearer"
    );
    argument.assert_absent("the resolution", rendered(&config, &resolved));

    // Every key, with the cwd relative to the file that sets it and `~`
    // under HOME; 0 turns the scheduled refresh off.
    for (cwd, expected) in [
        ("tokens", "/home/u/.codex/tokens"),
        ("../shared/./tokens", "/home/u/shared/tokens"),
        ("~/tokens", "/home/u/tokens"),
        ("/srv/tokens", "/srv/tokens"),
    ] {
        let tree = Tree::new();
        tree.file(
            USER,
            &format!(
                "model_provider = \"gw\"\n[model_providers.gw]\nname = \"Gateway\"\n\
                 [model_providers.gw.auth]\ncommand = \"/opt/bin/print-token\"\n\
                 timeout_ms = 1500\nrefresh_interval_ms = 0\ncwd = \"{cwd}\"\n"
            ),
        );
        let view = view_with(&[]);
        let config = load(&tree, &view, None);
        let resolved = resolve(&config, &view, CodexOverrides::default());
        let command = auth_command(&resolved);
        assert_eq!(command.spec().cwd(), Path::new(expected), "{cwd}");
        assert_eq!(command.spec().timeout(), Duration::from_millis(1_500));
        assert_eq!(command.spec().refresh(), None);
    }
}

#[test]
fn auth_tables_merge_key_by_key_and_requirements_replace_them() {
    let tree = Tree::new();
    tree.file(
        "/etc/codex/config.toml",
        "[model_providers.gw]\nname = \"Gateway\"\n[model_providers.gw.auth]\n\
         command = \"/opt/bin/system-token\"\ncwd = \"tokens\"\n",
    )
    .file(
        USER,
        "model_provider = \"gw\"\n[model_providers.gw.auth]\ntimeout_ms = 9000\n",
    );
    let view = view_with(&[]);
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let command = auth_command(&resolved);
    assert_eq!(command.spec().cwd(), Path::new("/etc/codex/tokens"));
    assert_eq!(command.spec().timeout(), Duration::from_millis(9_000));
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        unreachable!()
    };
    assert_eq!(
        endpoint.bearer.as_ref().unwrap().layer,
        "/etc/codex/config.toml"
    );

    // A required table replaces the layers' table whole, auth included.
    tree.file(
        "/etc/codex/requirements.toml",
        "[model_providers.gw]\nname = \"Gateway\"\nenv_key = \"GW_KEY\"\n",
    );
    let view = view_with(&[("GW_KEY", "gw-key-0123")]);
    let config = load(&tree, &view, None);
    let resolved = resolve(&config, &view, CodexOverrides::default());
    let Verdict::Ready(endpoint) = &resolved.verdict else {
        panic!("{:?}", resolved.verdict.code());
    };
    assert!(endpoint.bearer.as_ref().unwrap().fixed().is_some());
}

#[test]
fn an_auth_table_codex_cant_read_is_a_config_error() {
    let secret_arg = Sentinel::new();
    for (auth, key_path) in [
        ("args = [\"--x\"]", "model_providers.<id>.auth.command"),
        ("command = 7", "model_providers.<id>.auth.command"),
        (
            "command = \"t\"\ntimeout_ms = 0",
            "model_providers.<id>.auth.timeout_ms",
        ),
        (
            "command = \"t\"\nrefresh_interval_ms = -1",
            "model_providers.<id>.auth.refresh_interval_ms",
        ),
        (
            &format!("command = \"t\"\nargs = \"{}\"", secret_arg.as_str()),
            "model_providers.<id>.auth.args",
        ),
        (
            &format!("command = \"t\"\nargs = [\"{}\", 1]", secret_arg.as_str()),
            "model_providers.<id>.auth.args",
        ),
        ("command = \"t\"\ncwd = 1", "model_providers.<id>.auth.cwd"),
    ] {
        let tree = Tree::new();
        tree.file(
            USER,
            &format!(
                "model_provider = \"gw\"\n[model_providers.gw]\nname = \"Gateway\"\n\
                 [model_providers.gw.auth]\n{auth}\n"
            ),
        );
        let view = view_with(&[]);
        let config = load(&tree, &view, None);
        let resolved = resolve(&config, &view, CodexOverrides::default());
        assert_eq!(
            resolved.verdict.code(),
            Some(guidance::CODEX_CONFIG_ERROR.code),
            "{auth}"
        );
        assert!(
            config.errors.iter().any(|error| matches!(
                &error.kind,
                ConfigErrorKind::WrongType { key_path: path } if path == key_path
            )),
            "{auth}: {:?}",
            config.errors
        );
        secret_arg.assert_absent(auth, rendered(&config, &resolved));
    }
    // An empty command is Codex's validation error; unknown keys are
    // ignored, as Codex ignores them outside --strict-config.
    let tree = Tree::new();
    tree.file(
        USER,
        "model_provider = \"gw\"\n[model_providers.gw]\nname = \"Gateway\"\n\
         [model_providers.gw.auth]\ncommand = \"  \"\n",
    );
    let view = view_with(&[]);
    let resolved = resolve(&load(&tree, &view, None), &view, CodexOverrides::default());
    assert_eq!(
        resolved.verdict.code(),
        Some(guidance::CODEX_PROVIDER_INVALID.code)
    );
    assert!(
        resolved
            .verdict
            .reason()
            .unwrap()
            .text
            .contains("its auth.command is empty")
    );
    let tree = Tree::new();
    tree.file(
        USER,
        "model_provider = \"gw\"\n[model_providers.gw]\nname = \"Gateway\"\n\
         [model_providers.gw.auth]\ncommand = \"/opt/bin/t\"\nshell = true\n",
    );
    let resolved = resolve(&load(&tree, &view, None), &view, CodexOverrides::default());
    auth_command(&resolved);
}
