//! Canary: credential values in Claude settings and Codex provider tables
//! never reach a resolved view, its `Debug` output or anything the resolvers
//! render. CI runs this with the `credentials` feature on (workspace tests use
//! `--all-features`) and off (a separate no-default-features run).

mod support;

use quip_external_config::{
    Platform,
    claude::{
        self, env::effective, models::resolve_model, settings::ClaudeSettings,
        windows::working_window,
    },
    codex::{
        self,
        catalog::window,
        layers::{CodexConfigView, CodexInput},
        provider::effective_provider,
    },
};
use support::{Tree, env, path};

const CANARY: &str = "QUIP_CANARY_c7e1d9f04b2a";

#[test]
fn credential_values_in_settings_env_never_reach_the_view() {
    let tree = Tree::new();
    tree.file(
        "/home/u/.claude/settings.json",
        &format!(
            r#"{{"apiKeyHelper":"/bin/echo {CANARY}","env":{{"ANTHROPIC_AUTH_TOKEN":"{CANARY}","ANTHROPIC_API_KEY":"{CANARY}","ANTHROPIC_CUSTOM_HEADERS":"x-key: {CANARY}","ANTHROPIC_MODEL":"claude-opus-5-5"}},"model":"opus","unknown":{{"nested":["{CANARY}"]}}}}"#
        ),
    )
    .file(
        "/etc/claude-code/managed-settings.json",
        &format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"https://{CANARY}.example"}}}}"#),
    );
    let view = env(&[("HOME", "/home/u")]);
    let dir = claude::config_dir(&view).unwrap();
    let settings = ClaudeSettings::load(&tree.fs(), &dir.path, Platform::Linux, &view);
    let merged = effective(&view, &settings);
    let model = resolve_model(None, &merged, &settings);
    let window = working_window(&model, &merged, &settings);

    let rendered = format!(
        "{settings:?}\n{merged:?}\n{model:?}\n{window:?}\n{}\n{}",
        serde_json::to_string(&model).unwrap(),
        serde_json::to_string(&window).unwrap(),
    );
    assert!(!rendered.contains(CANARY), "{rendered}");
    assert_eq!(model.id, "claude-opus-5-5");
    assert!(settings.errors.is_empty(), "{:?}", settings.errors);
    let names: Vec<_> = merged.iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["ANTHROPIC_MODEL"]);
    report_feature();
}

#[test]
fn provider_tables_contribute_ids_only() {
    let tree = Tree::new();
    tree.dir("/work").file(
        "/home/u/.codex/config.toml",
        &format!(
            "model_provider = \"gateway\"\nexperimental_bearer_token = \"{CANARY}\"\n\n[model_providers.gateway]\nbase_url = \"https://{CANARY}.example/v1\"\nenv_key = \"{CANARY}\"\nexperimental_bearer_token = \"{CANARY}\"\nhttp_headers = {{ \"x-key\" = \"{CANARY}\" }}\n\n[profiles.x]\nmodel = \"{CANARY}\"\n"
        ),
    );
    let view = env(&[("HOME", "/home/u")]);
    let fs = tree.fs();
    let home = codex::home(&view, &fs).unwrap();
    let config = CodexConfigView::load(&CodexInput {
        env: &view,
        fs: &fs,
        home: &home,
        cwd: path("/work"),
        platform: Platform::Linux,
        profile: None,
    });
    let provider = effective_provider(&config);
    let window = window(None, &config.window_config());
    let rendered = format!(
        "{config:?}\n{provider:?}\n{window:?}\n{}",
        serde_json::to_string(&provider).unwrap()
    );
    assert!(!rendered.contains(CANARY), "{rendered}");
    assert_eq!(
        (provider.id.as_str(), provider.configured),
        ("gateway", true)
    );
    report_feature();
}

fn report_feature() {
    // Record which build ran, so a log shows both configurations were tested.
    eprintln!(
        "allowlist canary passed with credentials {}",
        if cfg!(feature = "credentials") {
            "on"
        } else {
            "off"
        }
    );
}
