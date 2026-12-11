//! Claude Code resolution over a fake root: environment precedence, project
//! settings, model selection and the working window. Synthetic fixtures only.

mod support;

use quip_external_config::{
    ConfigErrorKind, Platform,
    claude::{
        self,
        env::{EnvSource, effective},
        models::{ModelSource, TESTED_CLAUDE_VERSION, resolve_model},
        settings::{self, ClaudeLayerKind, ClaudeSettings},
        windows::{WindowSource, working_window},
    },
};
use support::{Tree, env, path};

const MANAGED: &str = "/etc/claude-code/managed-settings.json";
const USER: &str = "/home/u/.claude/settings.json";

fn load(tree: &Tree, shell: &[(&str, &str)]) -> (quip_external_config::EnvView, ClaudeSettings) {
    let mut pairs = vec![("HOME", "/home/u")];
    pairs.extend_from_slice(shell);
    let view = env(&pairs);
    let dir = claude::config_dir(&view).unwrap();
    let settings = ClaudeSettings::load(&tree.fs(), &dir.path, Platform::Linux, &view);
    (view, settings)
}

#[test]
fn config_dir_prefers_the_variable_and_falls_back_to_home() {
    let dir =
        claude::config_dir(&env(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfg")])).unwrap();
    assert_eq!(dir.path, path("/cfg"));
    let dir = claude::config_dir(&env(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "")])).unwrap();
    assert_eq!(dir.path, path("/home/u/.claude"));
    assert!(claude::config_dir(&env(&[("HOME", "relative")])).is_err());
}

#[test]
fn settings_beat_the_shell_and_managed_beats_user() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env":{"ANTHROPIC_MODEL":"user-model","ANTHROPIC_DEFAULT_SONNET_MODEL":"user-sonnet","CLAUDE_CODE_AUTO_COMPACT_WINDOW":"300000"}}"#,
    )
    .file(MANAGED, r#"{"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL":"managed-sonnet"}}"#);
    let (view, settings) = load(
        &tree,
        &[
            ("ANTHROPIC_MODEL", "shell-model"),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "shell-haiku"),
        ],
    );
    let merged = effective(&view, &settings);
    let model = merged.get("ANTHROPIC_MODEL").unwrap();
    assert_eq!(
        (model.value.as_str(), model.source),
        ("user-model", EnvSource::UserSettings)
    );
    let sonnet = merged.get("ANTHROPIC_DEFAULT_SONNET_MODEL").unwrap();
    assert_eq!(
        (sonnet.value.as_str(), sonnet.source),
        ("managed-sonnet", EnvSource::ManagedSettings)
    );
    let haiku = merged.get("ANTHROPIC_DEFAULT_HAIKU_MODEL").unwrap();
    assert_eq!(
        (haiku.value.as_str(), haiku.source),
        ("shell-haiku", EnvSource::Shell)
    );
    assert_eq!(
        merged.number("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        Some((300_000, EnvSource::UserSettings))
    );
}

#[test]
fn an_empty_string_removes_a_variable_at_any_layer() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env":{"ANTHROPIC_MODEL":"","ANTHROPIC_DEFAULT_OPUS_MODEL":"user-opus"}}"#,
    )
    .file(MANAGED, r#"{"env":{"ANTHROPIC_DEFAULT_OPUS_MODEL":""}}"#);
    let (view, settings) = load(
        &tree,
        &[
            ("ANTHROPIC_MODEL", "shell-model"),
            ("DISABLE_AUTO_COMPACT", ""),
        ],
    );
    let merged = effective(&view, &settings);
    assert_eq!(merged.get("ANTHROPIC_MODEL"), None);
    assert_eq!(merged.get("ANTHROPIC_DEFAULT_OPUS_MODEL"), None);
    assert_eq!(merged.get("DISABLE_AUTO_COMPACT"), None);
}

#[test]
fn broken_layers_are_reported_and_skipped() {
    let tree = Tree::new();
    tree.file(USER, "{\"model\": \"x\",\n  \"env\": {\n").file(
        MANAGED,
        r#"{"model": 7, "autoCompactWindow": 300000, "env": {"ANTHROPIC_MODEL": "m"}}"#,
    );
    let (view, settings) = load(&tree, &[]);
    // A syntax error and a wrong-typed `model` both drop the whole file.
    assert!(settings.user.is_none());
    assert!(settings.managed.is_none());
    assert_eq!(
        settings.skipped,
        [ClaudeLayerKind::User, ClaudeLayerKind::Managed]
    );
    assert!(matches!(
        settings.errors[0].kind,
        ConfigErrorKind::UnexpectedEof
    ));
    assert_eq!(settings.errors[0].file.as_str(), "~/.claude/settings.json");
    assert_eq!(wrong_types(&settings.errors[1..]), ["model"]);
    assert_eq!(effective(&view, &settings).get("ANTHROPIC_MODEL"), None);
    assert_eq!(settings.auto_compact_window(), None);

    // Lenient keys and env entries are dropped one by one; the layer stays.
    let tree = Tree::new();
    tree.file(
        MANAGED,
        r#"{"model": "m", "autoCompactWindow": "big", "forceLoginMethod": 5, "allowedProviders": "x", "env": {"ANTHROPIC_MODEL": ["a"], "CLAUDE_CODE_EFFORT_LEVEL": null, "CLAUDE_CODE_MAX_OUTPUT_TOKENS": 4096, "CLAUDE_CODE_DISABLE_1M_CONTEXT": true}}"#,
    );
    let (view, settings) = load(&tree, &[]);
    let managed = settings.managed.as_ref().unwrap();
    assert_eq!(managed.view.model.as_deref(), Some("m"));
    assert!(settings.skipped.is_empty());
    assert_eq!(
        wrong_types(&settings.errors),
        [
            "autoCompactWindow",
            "forceLoginMethod",
            "allowedProviders",
            "env.ANTHROPIC_MODEL",
            "env.CLAUDE_CODE_EFFORT_LEVEL"
        ]
    );
    let merged = effective(&view, &settings);
    assert_eq!(merged.value("CLAUDE_CODE_MAX_OUTPUT_TOKENS"), Some("4096"));
    assert!(merged.is_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"));
    // The odd shapes are reported and still applied, converted as Claude
    // Code converts them, so they hide what lower layers set.
    assert_eq!(merged.value("ANTHROPIC_MODEL"), Some("a"));
    assert_eq!(merged.value("CLAUDE_CODE_EFFORT_LEVEL"), Some("null"));
    let tree = Tree::new();
    tree.file(USER, r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": "1"}}"#)
        .file(MANAGED, r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": null}}"#);
    let (view, settings) = load(&tree, &[]);
    assert!(!effective(&view, &settings).is_truthy("CLAUDE_CODE_USE_BEDROCK"));
    // Numbers are written as JavaScript writes them, so whole floats are
    // integers and the knobs apply.
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env": {"CLAUDE_CODE_DISABLE_1M_CONTEXT": 1.0, "CLAUDE_CODE_MAX_OUTPUT_TOKENS": 32000.0, "CLAUDE_CODE_AUTO_COMPACT_WINDOW": 3e5}}"#,
    );
    let (view, settings) = load(&tree, &[]);
    assert!(settings.errors.is_empty());
    let merged = effective(&view, &settings);
    assert!(merged.is_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"));
    assert_eq!(
        merged
            .number("CLAUDE_CODE_MAX_OUTPUT_TOKENS")
            .map(|(value, _)| value),
        Some(32000)
    );
    assert_eq!(
        merged.value("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        Some("300000")
    );
}

fn wrong_types(errors: &[quip_external_config::ConfigError]) -> Vec<&str> {
    errors
        .iter()
        .map(|error| match &error.kind {
            ConfigErrorKind::WrongType { key_path } => key_path.as_str(),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Each case in the fixture is a user settings file and whether Claude Code
/// 2.1.340 applied it; Quip applies exactly the same files.
#[test]
fn layers_are_applied_or_dropped_as_claude_code_does() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../fixtures/claude-2.1.340/settings-layers.json"
    ))
    .unwrap();
    assert_eq!(fixture["claude_code"], TESTED_CLAUDE_VERSION);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 20);
    let file = quip_external_config::PathLabel::new(path(USER), None);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let text = case["settings"].as_str().unwrap();
        let applied = case["applied"].as_bool().unwrap();
        assert_eq!(
            settings::parse(text.as_bytes(), &file).is_ok(),
            applied,
            "{name}"
        );
    }
    // A repeated key keeps its last value, as JSON.parse does.
    let parsed = settings::parse(
        br#"{"env":{"ANTHROPIC_MODEL":"a"},"model":7,"env":{"CLAUDE_CODE_EFFORT_LEVEL":"low"},"model":"m","autoCompactWindow":"x","autoCompactWindow":5}"#,
        &file,
    )
    .unwrap();
    assert_eq!(
        parsed.view.env.into_iter().collect::<Vec<_>>(),
        [("CLAUDE_CODE_EFFORT_LEVEL", "low".to_owned())]
    );
    assert_eq!(parsed.view.model.as_deref(), Some("m"));
    assert_eq!(parsed.view.auto_compact_window, Some(5));
    assert!(parsed.problems.is_empty(), "{:?}", parsed.problems);
    let parsed = settings::parse(br#"{"model":"m","model":null}"#, &file);
    assert!(parsed.is_err());
}

/// What a Claude-session step's overlay keeps from the user's settings (CT
/// §3.4, §14.3): the effective `cleanupPeriodDays`, managed first, and the
/// plugins user settings enable; and whether managed settings define hooks
/// (CT §5.6). Wrong types read as unset, never as an error.
#[test]
fn the_cleanup_period_and_enabled_plugins_are_read_for_the_session_overlay() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"cleanupPeriodDays":365,"enabledPlugins":{"formatter@market":true,"linter@market":false,"odd":"yes"}}"#,
    )
    .file(
        MANAGED,
        r#"{"cleanupPeriodDays":90,"enabledPlugins":{"managed@market":true},"hooks":{"Stop":[]}}"#,
    );
    let (_, settings) = load(&tree, &[]);
    assert!(settings.managed_hooks());
    assert_eq!(settings.cleanup_period_days(), Some(90));
    assert_eq!(settings.enabled_plugins(), ["formatter@market".to_owned()]);
    assert!(settings.errors.is_empty(), "{:?}", settings.errors);

    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"cleanupPeriodDays":"soon","enabledPlugins":["formatter@market"]}"#,
    );
    let (_, settings) = load(&tree, &[]);
    assert!(!settings.managed_hooks());
    assert_eq!(settings.cleanup_period_days(), None);
    assert!(settings.enabled_plugins().is_empty());
    assert!(settings.errors.is_empty(), "{:?}", settings.errors);
}

#[test]
fn login_hints_and_helpers_are_read_as_labels_only() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"apiKeyHelper":"/opt/get-key --secret QUIP_LABEL_TEST","forceLoginMethod":"console","allowedProviders":["firstParty","custom endpoint!"]}"#,
    )
    .file(MANAGED, r#"{"forceLoginMethod":"claudeai"}"#);
    let (view, settings) = load(&tree, &[]);
    assert_eq!(settings.api_key_helper(false), Some(ClaudeLayerKind::User));
    assert_eq!(settings.api_key_helper(true), None);
    assert_eq!(
        settings.force_login_method(),
        Some((settings::LoginMethod::ClaudeAi, ClaudeLayerKind::Managed))
    );
    let (providers, layer) = settings.allowed_providers().unwrap();
    assert_eq!(
        (providers, layer),
        (
            &["firstParty".to_owned(), "<other>".to_owned()][..],
            ClaudeLayerKind::User
        )
    );
    assert!(!format!("{settings:?}").contains("QUIP_LABEL_TEST"));
    let notices = settings::hints(&tree.fs(), &settings, Platform::Linux, &view);
    let texts: Vec<_> = notices.iter().map(|notice| notice.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "managed settings sets forceLoginMethod = claudeai, which limits how Claude Code signs in; Quip uses only the credentials it can read",
            "user settings sets allowedProviders = firstParty, <other>, which Quip doesn't apply yet"
        ]
    );
}

#[test]
fn unread_managed_sources_get_a_notice() {
    let tree = Tree::new();
    tree.file(
        "/Library/Managed Preferences/com.anthropic.claudecode.plist",
        "",
    )
    .file(
        "/Library/Managed Preferences/u/com.anthropic.claudecode.plist",
        "",
    )
    .dir("/Library/Application Support/ClaudeCode/managed-settings.d")
    .dir("/etc/claude-code/managed-settings.d");
    let view = env(&[("HOME", "/home/u"), ("USER", "u")]);
    let settings = ClaudeSettings::default();
    let notices = settings::hints(&tree.fs(), &settings, Platform::MacOs, &view);
    let texts: Vec<_> = notices.iter().map(|notice| notice.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "/Library/Managed Preferences/com.anthropic.claudecode.plist may hold managed Claude Code settings, which Quip can't read",
            "/Library/Managed Preferences/u/com.anthropic.claudecode.plist may hold managed Claude Code settings, which Quip can't read",
            "/Library/Application Support/ClaudeCode/managed-settings.d may hold managed Claude Code settings, which Quip can't read"
        ]
    );
    assert!(
        notices
            .iter()
            .all(|notice| notice.code == "claude.managed_may_apply")
    );
    let linux = settings::hints(&tree.fs(), &settings, Platform::Linux, &view);
    assert_eq!(linux.len(), 1);
    assert!(
        linux[0]
            .text
            .starts_with("/etc/claude-code/managed-settings.d")
    );
    // A user name that is not a plain label is not used in a path.
    let odd = env(&[("HOME", "/home/u"), ("USER", "../u")]);
    assert_eq!(
        settings::hints(&tree.fs(), &settings, Platform::MacOs, &odd).len(),
        2
    );
}

/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` in the shell bars settings files
/// from the provider, credential and model-name variables and
/// `apiKeyHelper`, but not from `model` or the window knobs. Set only in
/// settings, it does nothing (fixtures/claude-2.1.340/managed-by-host.json).
#[test]
fn managed_by_host_keeps_settings_from_choosing_the_provider() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"model":"settings-model","apiKeyHelper":"/bin/key","env":{"ANTHROPIC_MODEL":"settings-env-model","ANTHROPIC_DEFAULT_SONNET_MODEL":"settings-sonnet","CLAUDE_CODE_USE_BEDROCK":"1","CLAUDE_CODE_AUTO_COMPACT_WINDOW":"300000","CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST":"1"}}"#,
    );
    let (view, settings) = load(&tree, &[("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1")]);
    let merged = effective(&view, &settings);
    assert!(merged.managed_by_host());
    assert_eq!(merged.get("ANTHROPIC_MODEL"), None);
    assert_eq!(merged.get("ANTHROPIC_DEFAULT_SONNET_MODEL"), None);
    assert_eq!(merged.get("CLAUDE_CODE_USE_BEDROCK"), None);
    assert_eq!(
        merged.number("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        Some((300_000, EnvSource::UserSettings))
    );
    let model = resolve_model(None, &merged, &settings);
    assert_eq!(
        (model.id.as_str(), model.source),
        (
            "settings-model",
            ModelSource::Setting(ClaudeLayerKind::User)
        )
    );
    assert_eq!(
        resolve_model(Some("sonnet"), &merged, &settings).id,
        "claude-sonnet-5-5"
    );
    assert_eq!(settings.api_key_helper(merged.managed_by_host()), None);
    let codes: Vec<_> = settings::hints(&tree.fs(), &settings, Platform::Linux, &view)
        .into_iter()
        .map(|notice| notice.code)
        .collect();
    assert_eq!(codes, ["claude.managed_by_host"]);

    // Shell values still apply under the switch.
    let (view, settings) = load(
        &tree,
        &[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "TRUE"),
            ("ANTHROPIC_MODEL", "shell-model"),
        ],
    );
    let merged = effective(&view, &settings);
    assert_eq!(merged.value("ANTHROPIC_MODEL"), Some("shell-model"));

    for value in ["0", "false", "", "2"] {
        let (view, settings) = load(&tree, &[("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", value)]);
        let merged = effective(&view, &settings);
        assert!(!merged.managed_by_host(), "{value:?}");
        assert_eq!(merged.value("ANTHROPIC_MODEL"), Some("settings-env-model"));
        assert!(merged.is_truthy("CLAUDE_CODE_USE_BEDROCK"));
    }
    // Only the snapshot counts: the settings entry above changed nothing.
    let (view, settings) = load(&tree, &[]);
    assert!(!effective(&view, &settings).managed_by_host());
}

#[test]
fn project_settings_are_never_applied_but_get_a_notice() {
    let tree = Tree::new();
    tree.file(
        "/work/app/.claude/settings.json",
        r#"{"env":{"ANTHROPIC_MODEL":"project-model"},"model":"project-model","autoCompactWindow":5}"#,
    )
    .file("/work/plain/.claude/settings.local.json", r#"{"permissions":{"allow":[]}}"#)
    .file("/work/helper/.claude/settings.json", r#"{"apiKeyHelper":"./get-key"}"#)
    .file("/work/local/.claude/settings.local.json", r#"{"autoCompactWindow":100000}"#);
    let (view, settings) = load(&tree, &[]);
    let merged = effective(&view, &settings);
    assert_eq!(merged.get("ANTHROPIC_MODEL"), None);
    assert_eq!(settings.model(), None);

    let notice = settings::project_notice(&tree.fs(), path("/work/app"), &view).unwrap();
    assert_eq!(notice.code, "claude.project_settings_ignored");
    assert_eq!(
        notice.text,
        "Project Claude settings in /work/app are not used by Quip yet"
    );
    assert!(!notice.text.contains("project-model"));
    assert!(settings::project_notice(&tree.fs(), path("/work/plain"), &view).is_none());
    assert!(settings::project_notice(&tree.fs(), path("/work/local"), &view).is_some());
    assert!(settings::project_notice(&tree.fs(), path("/work/helper"), &view).is_some());
    assert!(settings::project_notice(&tree.fs(), path("/work/none"), &view).is_none());
}

#[test]
fn model_order_follows_claude_code() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"model":"user-model","env":{"ANTHROPIC_DEFAULT_MODEL":"default-env"}}"#,
    )
    .file(MANAGED, r#"{"model":"managed-model"}"#);
    let (view, settings) = load(&tree, &[("ANTHROPIC_MODEL", "shell-model")]);
    let merged = effective(&view, &settings);

    let requested = resolve_model(Some("requested"), &merged, &settings);
    assert_eq!(
        (requested.id.as_str(), requested.source),
        ("requested", ModelSource::Requested)
    );
    let shell = resolve_model(None, &merged, &settings);
    assert_eq!(
        (shell.id.as_str(), shell.source),
        ("shell-model", ModelSource::AnthropicModel(EnvSource::Shell))
    );

    let (view, settings) = load(&tree, &[]);
    let merged = effective(&view, &settings);
    let setting = resolve_model(None, &merged, &settings);
    assert_eq!(
        (setting.id.as_str(), setting.source),
        (
            "managed-model",
            ModelSource::Setting(ClaudeLayerKind::Managed)
        )
    );

    let tree = Tree::new();
    tree.file(USER, r#"{"env":{"ANTHROPIC_DEFAULT_MODEL":"default-env"}}"#);
    let (view, settings) = load(&tree, &[]);
    let merged = effective(&view, &settings);
    let default_env = resolve_model(None, &merged, &settings);
    assert_eq!(
        (default_env.id.as_str(), default_env.source),
        (
            "default-env",
            ModelSource::AnthropicDefaultModel(EnvSource::UserSettings)
        )
    );

    let tree = Tree::new();
    let (view, settings) = load(&tree, &[]);
    let merged = effective(&view, &settings);
    let fallback = resolve_model(None, &merged, &settings);
    assert_eq!(fallback.id, "claude-opus-5-5");
    assert_eq!(fallback.alias_of.as_deref(), Some("default"));
    assert_eq!(fallback.source, ModelSource::Default);
}

#[test]
fn aliases_resolve_through_variables_then_the_table() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL":"gateway-sonnet"}}"#,
    );
    let (view, settings) = load(
        &tree,
        &[("ANTHROPIC_DEFAULT_HAIKU_MODEL", "claude-haiku-4-5[1m]")],
    );
    let merged = effective(&view, &settings);
    let cases = [
        ("opus", "claude-opus-5-5", false),
        ("default", "claude-opus-5-5", false),
        ("opusplan", "claude-opus-5-5", false),
        ("fable", "claude-fable-5-2", false),
        ("sonnet", "gateway-sonnet", false),
        ("Sonnet[1M]", "gateway-sonnet", true),
        ("haiku", "claude-haiku-4-5", true),
        ("claude-sonnet-4-6[1m]", "claude-sonnet-4-6", true),
        ("claude-sonnet-4-6", "claude-sonnet-4-6", false),
    ];
    for (selection, id, one_m) in cases {
        let model = resolve_model(Some(selection), &merged, &settings);
        assert_eq!((model.id.as_str(), model.one_m), (id, one_m), "{selection}");
    }
    let alias = resolve_model(Some("opusplan"), &merged, &settings);
    assert_eq!(alias.alias_of.as_deref(), Some("opusplan"));
    assert_eq!(
        resolve_model(Some("claude-x"), &merged, &settings).alias_of,
        None
    );
}

#[test]
fn the_alias_table_matches_the_tested_claude_code_version() {
    // Changing the fake CLI's version must force a review of the alias table.
    let fake = include_str!("../../../fixtures/fake-cli/claude");
    assert!(
        fake.contains(&format!(
            "FAKE_CLAUDE_VERSION:-{}}}",
            claude::models::TESTED_CLAUDE_VERSION
        )),
        "fixtures/fake-cli/claude reports another version; review claude::models::ALIASES"
    );
    let fake = include_str!("../../../fixtures/fake-cli/codex");
    assert!(
        fake.contains(&format!(
            "FAKE_CODEX_VERSION:-{}}}",
            quip_external_config::codex::TESTED_CODEX_VERSION
        )),
        "fixtures/fake-cli/codex reports another version; review the Codex rules"
    );
}

fn window_for(
    selection: &str,
    user: &str,
    managed: &str,
    shell: &[(&str, &str)],
) -> claude::windows::ClaudeWindow {
    let tree = Tree::new();
    if !user.is_empty() {
        tree.file(USER, user);
    }
    if !managed.is_empty() {
        tree.file(MANAGED, managed);
    }
    let (view, settings) = load(&tree, shell);
    let merged = effective(&view, &settings);
    let model = resolve_model(Some(selection), &merged, &settings);
    working_window(&model, &merged, &settings)
}

#[test]
fn working_windows_follow_the_table_and_knobs() {
    let one_m = window_for("opus", "", "", &[]);
    assert_eq!(
        (one_m.context, one_m.working, one_m.threshold),
        (1_000_000, 400_000, 367_000)
    );
    assert_eq!(one_m.source, WindowSource::Table);

    let two_hundred = window_for("claude-haiku-4-5", "", "", &[]);
    assert_eq!(
        (
            two_hundred.context,
            two_hundred.working,
            two_hundred.threshold
        ),
        (200_000, 200_000, 167_000)
    );
    let suffix = window_for("claude-opus-4-6[1m]", "", "", &[]);
    assert_eq!((suffix.context, suffix.working), (1_000_000, 400_000));
    let plain = window_for("claude-opus-4-6", "", "", &[]);
    assert_eq!(plain.context, 200_000);

    let disabled = window_for("opus", "", "", &[("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1")]);
    assert_eq!(
        (disabled.context, disabled.working, disabled.threshold),
        (200_000, 200_000, 167_000)
    );
    let disabled_in_settings = window_for(
        "opus",
        r#"{"env":{"CLAUDE_CODE_DISABLE_1M_CONTEXT":"true"}}"#,
        "",
        &[],
    );
    assert_eq!(disabled_in_settings.context, 200_000);

    let unknown = window_for("some-gateway-model", "", "", &[]);
    assert_eq!(
        (unknown.context, unknown.working, unknown.known_model),
        (200_000, 200_000, false)
    );
    let sized = window_for(
        "some-gateway-model",
        "",
        "",
        &[("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "500000")],
    );
    assert_eq!((sized.context, sized.working), (500_000, 500_000));
    assert_eq!(
        sized.source,
        WindowSource::MaxContextTokens(EnvSource::Shell)
    );
}

#[test]
fn auto_compact_window_env_beats_settings_and_managed_beats_user() {
    let env_wins = window_for(
        "opus",
        r#"{"autoCompactWindow":300000}"#,
        r#"{"autoCompactWindow":250000}"#,
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "1000000")],
    );
    assert_eq!((env_wins.working, env_wins.threshold), (1_000_000, 967_000));
    assert_eq!(
        env_wins.source,
        WindowSource::AutoCompactEnv(EnvSource::Shell)
    );

    let settings_env_wins = window_for(
        "opus",
        r#"{"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"600000"}}"#,
        "",
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "900000")],
    );
    assert_eq!(settings_env_wins.working, 600_000);
    assert_eq!(
        settings_env_wins.source,
        WindowSource::AutoCompactEnv(EnvSource::UserSettings)
    );

    let managed_wins = window_for(
        "opus",
        r#"{"autoCompactWindow":300000}"#,
        r#"{"autoCompactWindow":250000}"#,
        &[],
    );
    assert_eq!(
        (managed_wins.working, managed_wins.threshold),
        (250_000, 217_000)
    );
    assert_eq!(
        managed_wins.source,
        WindowSource::AutoCompactSetting(ClaudeLayerKind::Managed)
    );

    let user_only = window_for("opus", r#"{"autoCompactWindow":300000}"#, "", &[]);
    assert_eq!(user_only.working, 300_000);

    let capped = window_for(
        "claude-haiku-4-5",
        r#"{"autoCompactWindow":900000}"#,
        "",
        &[],
    );
    assert_eq!(
        (capped.context, capped.working, capped.threshold),
        (200_000, 200_000, 167_000)
    );
    let capped_by_disable = window_for(
        "opus",
        "",
        "",
        &[
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "yes"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "700000"),
        ],
    );
    assert_eq!(capped_by_disable.working, 200_000);
}

#[test]
fn claude_export_capacity_matches_the_worked_budgets() {
    use quip_external_config::capacity::{CapacityTarget, target_capacity};
    use quip_types::{BudgetError, CapacitySource, FitPolicy, TokenCounter};

    let budget = |window: &claude::windows::ClaudeWindow| {
        FitPolicy::default().budget(&target_capacity(CapacityTarget::Claude(window)))
    };
    let one_m = window_for("opus", "", "", &[]);
    let capacity = target_capacity(CapacityTarget::Claude(&one_m));
    assert_eq!(
        (
            capacity.limit_tokens,
            capacity.overhead_tokens,
            capacity.first_turn_tokens,
            capacity.item_cap,
            capacity.image_tier,
        ),
        (367_000, 30_000, 16_000, None, None)
    );
    assert_eq!(capacity.counter, TokenCounter::ClaudeEstimate);
    assert_eq!(capacity.source, CapacitySource::Table);
    assert_eq!(budget(&one_m), Ok(160_500));

    let small = window_for("claude-haiku-4-5", "", "", &[]);
    assert_eq!(budget(&small), Ok(60_500));
    let disabled = window_for("opus", "", "", &[("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1")]);
    assert_eq!(budget(&disabled), Ok(60_500));

    let wide = window_for(
        "opus",
        "",
        "",
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "1000000")],
    );
    assert_eq!(budget(&wide), Ok(460_500));
    assert_eq!(
        target_capacity(CapacityTarget::Claude(&wide)).source,
        CapacitySource::Env
    );
    let setting = window_for("opus", r#"{"autoCompactWindow":300000}"#, "", &[]);
    assert_eq!(
        target_capacity(CapacityTarget::Claude(&setting)).source,
        CapacitySource::Setting
    );

    // Fill and an explicit budget (D-3).
    let capacity = target_capacity(CapacityTarget::Claude(&one_m));
    assert_eq!(
        FitPolicy::with_fill(0.8, None).unwrap().budget(&capacity),
        Ok(256_800)
    );
    assert_eq!(
        FitPolicy::with_fill(0.5, Some(50_000))
            .unwrap()
            .budget(&capacity),
        Ok(50_000)
    );

    // A window that leaves under 8,192 usable tokens is too small.
    let tiny = window_for(
        "some-gateway-model",
        "",
        "",
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "85000")],
    );
    assert!(matches!(budget(&tiny), Err(BudgetError::TooSmall { .. })));
}
