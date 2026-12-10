//! Claude Code resolution over a fake root: environment precedence, project
//! settings, model selection and the working window. Synthetic fixtures only.

mod support;

use quip_external_config::{
    ConfigErrorKind, Platform,
    claude::{
        self,
        env::{EnvSource, effective},
        models::{ModelSource, resolve_model},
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
        r#"{"model": 7, "autoCompactWindow": "big", "env": {"ANTHROPIC_MODEL": ["a"]}}"#,
    );
    let (_, settings) = load(&tree, &[]);
    assert!(settings.user.is_none());
    let managed = settings.managed.as_ref().unwrap();
    assert_eq!(managed.view.model, None);
    let kinds: Vec<_> = settings.errors.iter().map(|error| &error.kind).collect();
    assert!(matches!(kinds[0], ConfigErrorKind::UnexpectedEof));
    assert_eq!(settings.errors[0].file.as_str(), "~/.claude/settings.json");
    let wrong: Vec<_> = settings.errors[1..]
        .iter()
        .map(|error| match &error.kind {
            ConfigErrorKind::WrongType { key_path } => key_path.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(wrong, ["model", "autoCompactWindow", "env.ANTHROPIC_MODEL"]);
}

#[test]
fn project_settings_are_never_applied_but_get_a_notice() {
    let tree = Tree::new();
    tree.file(
        "/work/app/.claude/settings.json",
        r#"{"env":{"ANTHROPIC_MODEL":"project-model"},"model":"project-model","autoCompactWindow":5}"#,
    )
    .file("/work/plain/.claude/settings.local.json", r#"{"permissions":{"allow":[]}}"#)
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
