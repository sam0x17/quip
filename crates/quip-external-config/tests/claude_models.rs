//! The Claude fallback table, the knobs, context choices and
//! `availableModels`. Synthetic fixtures only.

mod support;

use quip_external_config::{
    EnvView, Platform,
    claude::{
        self,
        env::{ClaudeEnv, EnvSource, effective},
        knobs::{
            CacheTtl, EffortKnob, MIN_REQUEST_OUTPUT, default_effort, knobs, output_limit,
            request_max_tokens,
        },
        models::{
            ADAPTIVE_EFFORTS, ADAPTIVE_EFFORTS_4_6, BUDGET_EFFORTS, ImageTier, ThinkingStyle,
            enforce_available_models, fallback_listing, limits, resolve_model,
        },
        settings::{ClaudeLayerKind, ClaudeSettings},
        windows::{ContextDefaultSource, context_choices},
    },
};
use support::{Tree, env};

const MANAGED: &str = "/etc/claude-code/managed-settings.json";
const USER: &str = "/home/u/.claude/settings.json";
const MINIMUM: u64 = 16_384;

fn load(tree: &Tree, shell: &[(&str, &str)]) -> (EnvView, ClaudeSettings, ClaudeEnv) {
    let mut pairs = vec![("HOME", "/home/u")];
    pairs.extend_from_slice(shell);
    let view = env(&pairs);
    let dir = claude::config_dir(&view).unwrap();
    let settings = ClaudeSettings::load(&tree.fs(), &dir.path, Platform::Linux, &view);
    let merged = effective(&view, &settings);
    (view, settings, merged)
}

#[test]
fn the_fallback_table_has_every_row() {
    let (_, settings, merged) = load(&Tree::new(), &[]);
    let row = |id: &str| limits(&resolve_model(Some(id), &merged, &settings));
    for (id, effort) in [
        ("claude-fable-5-2", "medium"),
        ("claude-fable-5-1", "high"),
        ("claude-mythos-5", "high"),
        ("claude-opus-5-5", "medium"),
        ("opus", "medium"),
        ("claude-opus-5", "high"),
        ("claude-opus-4-8", "high"),
        ("claude-opus-4-7", "xhigh"),
        ("claude-sonnet-5-5", "medium"),
        ("claude-sonnet-5", "high"),
        ("claude-haiku-5-5", "medium"),
    ] {
        let row = row(id);
        assert_eq!(row.api_window, Some(1_000_000), "{id}");
        assert_eq!(row.max_output, 128_000, "{id}");
        assert_eq!(row.efforts, ADAPTIVE_EFFORTS, "{id}");
        assert_eq!(row.default_effort, Some(effort), "{id}");
        assert_eq!(row.thinking, ThinkingStyle::Adaptive, "{id}");
        assert_eq!(row.image_tier, ImageTier::HighRes, "{id}");
    }
    for (id, window) in [
        ("claude-opus-4-6", 200_000),
        ("claude-sonnet-4-6", 200_000),
        ("claude-sonnet-4-6[1m]", 1_000_000),
        ("claude-opus-4-6-20260101[1m]", 1_000_000),
    ] {
        let row = row(id);
        assert_eq!(row.api_window, Some(window), "{id}");
        assert_eq!(row.max_output, 128_000);
        assert_eq!(row.efforts, ADAPTIVE_EFFORTS_4_6);
        assert_eq!(row.default_effort, Some("high"));
        assert_eq!(row.image_tier, ImageTier::Standard);
    }
    let haiku = row("claude-haiku-4-5-20251001");
    assert_eq!(haiku.api_window, Some(200_000));
    assert_eq!(haiku.max_output, 64_000);
    assert_eq!(haiku.efforts, BUDGET_EFFORTS);
    assert_eq!(haiku.thinking, ThinkingStyle::Budget);
    assert_eq!(haiku.image_tier, ImageTier::Standard);
    let tier = |id: &str| claude::models::image_tier(&resolve_model(Some(id), &merged, &settings));
    assert_eq!(tier("claude-opus-4-7"), ImageTier::HighRes);
    assert_eq!(tier("claude-sonnet-4-6"), ImageTier::Standard);
    assert_eq!(tier("gateway-model"), ImageTier::HighRes);
    let preserved =
        |id: &str| claude::models::preserved_thinking(&resolve_model(Some(id), &merged, &settings));
    for id in [
        "claude-fable-5-2",
        "claude-mythos-5",
        "claude-opus-5-5",
        "claude-sonnet-5-5-20261101",
        "claude-haiku-5-5",
    ] {
        assert!(preserved(id), "{id}");
    }
    for id in [
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-sonnet-5",
        "claude-haiku-4-5",
        "gateway-model",
    ] {
        assert!(!preserved(id), "{id}");
    }
    let managed =
        |id: &str| claude::models::context_management(&resolve_model(Some(id), &merged, &settings));
    assert!(managed("claude-haiku-4-5") && managed("claude-opus-5-5"));
    assert!(!managed("gateway-model"));
    for id in [
        "gateway-model",
        "claude-3-5-sonnet-20241022",
        "claude-opus-4-1",
    ] {
        let row = row(id);
        assert_eq!(row.api_window, None, "{id}");
        assert_eq!(row.max_output, 32_000);
        assert!(row.efforts.is_empty());
        assert_eq!(row.default_effort, None);
        assert_eq!(row.image_tier, ImageTier::HighRes, "unknown counts high");
    }
}

#[test]
fn knobs_follow_the_effective_environment_when_honoured() {
    let tree = Tree::new();
    tree.file(
        USER,
        r#"{"env":{"CLAUDE_CODE_EFFORT_LEVEL":"XHigh","CLAUDE_CODE_MAX_OUTPUT_TOKENS":"16000","DISABLE_PROMPT_CACHING_HAIKU":"1","CLAUDE_CODE_PROMPT_CACHE_TTL":"1h"}}"#,
    );
    let (_, settings, merged) = load(&tree, &[("CLAUDE_CODE_EFFORT_LEVEL", "low")]);
    let opus = resolve_model(Some("opus"), &merged, &settings);
    let opus_limits = limits(&opus);
    let honoured = knobs(&merged, &opus, true);
    assert_eq!(
        honoured.effort,
        Some((EffortKnob::Level("xhigh".into()), EnvSource::UserSettings))
    );
    assert_eq!(default_effort(&opus_limits, &honoured), Some("xhigh"));
    assert_eq!(
        honoured.max_output_tokens,
        Some((16_000, EnvSource::UserSettings))
    );
    assert_eq!(output_limit(&opus_limits, &honoured), 16_000);
    assert!(honoured.prompt_caching);
    assert_eq!(honoured.cache_ttl, Some(CacheTtl::OneHour));
    // The family variable turns caching off for Haiku only.
    let haiku = resolve_model(Some("haiku"), &merged, &settings);
    assert!(!knobs(&merged, &haiku, true).prompt_caching);
    // A level the model does not offer falls back to the table's default.
    let old = resolve_model(Some("claude-opus-4-6"), &merged, &settings);
    assert_eq!(
        default_effort(&limits(&old), &knobs(&merged, &old, true)),
        Some("high")
    );
    // Not honoured: Quip's defaults.
    let ignored = knobs(&merged, &haiku, false);
    assert_eq!(ignored.effort, None);
    assert_eq!(ignored.max_output_tokens, None);
    assert!(ignored.prompt_caching);
    assert_eq!(ignored.cache_ttl, None);
    assert_eq!(default_effort(&opus_limits, &ignored), Some("medium"));
    assert_eq!(output_limit(&opus_limits, &ignored), 128_000);

    let (_, settings, merged) = load(
        &Tree::new(),
        &[
            ("CLAUDE_CODE_EFFORT_LEVEL", "auto"),
            ("DISABLE_PROMPT_CACHING", "true"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "500000"),
            ("CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY", "1"),
        ],
    );
    let opus = resolve_model(None, &merged, &settings);
    let knobs = knobs(&merged, &opus, true);
    assert_eq!(
        knobs.effort.as_ref().map(|(knob, _)| knob),
        Some(&EffortKnob::Auto)
    );
    assert_eq!(default_effort(&limits(&opus), &knobs), None);
    assert!(!knobs.prompt_caching);
    assert!(knobs.gateway_model_discovery);
    // A cap above the model's maximum leaves the maximum.
    assert_eq!(output_limit(&limits(&opus), &knobs), 128_000);
    // Unknown models offer no effort at all.
    let unknown = resolve_model(Some("gateway-model"), &merged, &settings);
    assert_eq!(default_effort(&limits(&unknown), &knobs), None);
}

#[test]
fn request_output_follows_the_worked_numbers() {
    // EP §5.7: Opus 5.5 streams up to 128,000 tokens while they fit.
    assert_eq!(request_max_tokens(128_000, 1_000_000, 50_000), 128_000);
    assert_eq!(request_max_tokens(16_000, 1_000_000, 50_000), 16_000);
    assert_eq!(
        request_max_tokens(128_000, 1_000_000, 990_000),
        1_000_000 - 990_000 - 1_024
    );
    let tight = request_max_tokens(128_000, 200_000, 196_000);
    assert!(tight < MIN_REQUEST_OUTPUT, "{tight}");
    assert_eq!(request_max_tokens(128_000, 200_000, 250_000), 0);
}

#[test]
fn context_choices_cover_every_knob_combination() {
    let choices = |shell: &[(&str, &str)],
                   user: Option<&str>,
                   model: &str,
                   honor: bool,
                   quip: Option<u64>| {
        let tree = Tree::new();
        if let Some(user) = user {
            tree.file(USER, user);
        }
        let (_, settings, merged) = load(&tree, shell);
        let model = resolve_model(Some(model), &merged, &settings);
        context_choices(&model, &merged, &settings, honor, quip, MINIMUM)
    };

    let one_m = choices(&[], None, "opus", true, None);
    assert_eq!(one_m.choices, [200_000, 400_000, 1_000_000]);
    assert_eq!(one_m.default, 400_000);
    assert!(one_m.recommended());
    assert!(!one_m.capped_by_disable_1m);

    let two_hundred = choices(&[], None, "claude-sonnet-4-6", true, None);
    assert_eq!(two_hundred.choices, [200_000]);
    assert_eq!(
        (two_hundred.default, two_hundred.source),
        (200_000, ContextDefaultSource::Window)
    );
    assert_eq!(
        choices(&[], None, "claude-sonnet-4-6[1m]", true, None).choices,
        [200_000, 400_000, 1_000_000]
    );

    let disabled = choices(
        &[("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1")],
        None,
        "opus",
        true,
        None,
    );
    assert_eq!(disabled.choices, [200_000]);
    assert_eq!(disabled.default, 200_000);
    assert!(disabled.capped_by_disable_1m);
    assert!(!disabled.recommended());
    // A chat that stored 1M is lowered to the largest choice.
    assert_eq!(disabled.effective(Some(1_000_000)), 200_000);
    assert_eq!(one_m.effective(Some(1_000_000)), 1_000_000);
    assert_eq!(one_m.effective(Some(300_000)), 200_000);
    assert_eq!(one_m.effective(Some(1_000)), 200_000);
    assert_eq!(one_m.effective(None), 400_000);

    let env_window = choices(
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000")],
        Some(r#"{"autoCompactWindow":250000}"#),
        "opus",
        true,
        None,
    );
    assert_eq!(env_window.choices, [200_000, 300_000, 400_000, 1_000_000]);
    assert_eq!(
        (env_window.default, env_window.source),
        (
            300_000,
            ContextDefaultSource::AutoCompactEnv(EnvSource::Shell)
        )
    );
    let setting_window = choices(
        &[],
        Some(r#"{"autoCompactWindow":250000}"#),
        "opus",
        true,
        None,
    );
    assert_eq!(
        (setting_window.default, setting_window.source),
        (
            250_000,
            ContextDefaultSource::AutoCompactSetting(ClaudeLayerKind::User)
        )
    );
    // Quip's own setting beats the Claude Code knobs.
    let quip = choices(
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000")],
        None,
        "opus",
        true,
        Some(600_000),
    );
    assert_eq!(quip.choices, [200_000, 400_000, 600_000, 1_000_000]);
    assert_eq!(
        (quip.default, quip.source),
        (600_000, ContextDefaultSource::QuipSetting)
    );
    // Clamped to the floor and to the largest choice.
    assert_eq!(
        choices(
            &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "1000")],
            None,
            "opus",
            true,
            None
        )
        .default,
        MINIMUM
    );
    let above = choices(
        &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "5000000")],
        None,
        "opus",
        true,
        None,
    );
    assert_eq!((above.default, above.choices.len()), (1_000_000, 3));
    let capped_window = choices(
        &[
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000"),
        ],
        None,
        "opus",
        true,
        None,
    );
    assert_eq!(
        (capped_window.choices.as_slice(), capped_window.default),
        (&[200_000][..], 200_000)
    );

    // Unknown ids take CLAUDE_CODE_MAX_CONTEXT_TOKENS, else 200K.
    assert_eq!(
        choices(&[], None, "gateway-model", true, None).choices,
        [200_000]
    );
    let sized = choices(
        &[("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "500000")],
        None,
        "gateway-model",
        true,
        None,
    );
    assert_eq!(
        (sized.choices.as_slice(), sized.default),
        (&[500_000][..], 500_000)
    );
    let sized_1m = choices(
        &[("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "1000000")],
        None,
        "gateway-model",
        true,
        None,
    );
    assert_eq!(sized_1m.default, 400_000);

    // Not honoured: the knobs change nothing, Quip's setting still applies.
    let ignored = choices(
        &[
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000"),
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "500000"),
        ],
        Some(r#"{"autoCompactWindow":250000}"#),
        "opus",
        false,
        None,
    );
    assert_eq!(ignored, one_m);
    assert_eq!(
        choices(
            &[("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "500000")],
            None,
            "gateway-model",
            false,
            None
        )
        .choices,
        [200_000]
    );
    assert_eq!(
        choices(&[], None, "opus", false, Some(300_000)).default,
        300_000
    );
}

#[test]
fn a_managed_model_list_is_enforced_and_any_list_filters_the_listing() {
    let tree = Tree::new();
    tree.file(
        MANAGED,
        r#"{"availableModels":["sonnet","claude-haiku-4-5"]}"#,
    );
    let (_, settings, merged) = load(&tree, &[]);
    let enforced = enforce_available_models(
        resolve_model(Some("opus"), &merged, &settings),
        &merged,
        &settings,
    );
    assert_eq!(enforced.model.id, "claude-sonnet-5-5");
    let notice = enforced.notice.unwrap();
    assert_eq!(notice.code, "claude.model_not_available");
    assert_eq!(
        notice.text,
        "claude-opus-5-5 is not in availableModels in managed settings, so Quip uses claude-sonnet-5-5"
    );
    for allowed in [
        "sonnet",
        "claude-sonnet-5-5",
        "SONNET[1m]",
        "claude-haiku-4-5",
    ] {
        let enforced = enforce_available_models(
            resolve_model(Some(allowed), &merged, &settings),
            &merged,
            &settings,
        );
        assert_eq!(enforced.notice, None, "{allowed}");
    }
    // `haiku` maps to Haiku 5.5, which the list does not name.
    let haiku = enforce_available_models(
        resolve_model(Some("haiku"), &merged, &settings),
        &merged,
        &settings,
    );
    assert!(haiku.notice.is_some());
    let listed: Vec<_> = fallback_listing(&merged, &settings, &[])
        .into_iter()
        .map(|model| model.id)
        .collect();
    assert_eq!(listed, ["claude-sonnet-5-5"]);

    // A default the list allows is the replacement.
    let tree = Tree::new();
    tree.file(USER, r#"{"model":"haiku"}"#)
        .file(MANAGED, r#"{"availableModels":["haiku","fable"]}"#);
    let (_, settings, merged) = load(&tree, &[]);
    let enforced = enforce_available_models(
        resolve_model(Some("opus"), &merged, &settings),
        &merged,
        &settings,
    );
    assert_eq!(enforced.model.id, "claude-haiku-5-5");

    // A user list filters the listing but is not enforced on a route.
    let tree = Tree::new();
    tree.file(USER, r#"{"availableModels":["opus","fable"]}"#);
    let (_, settings, merged) = load(
        &tree,
        &[("ANTHROPIC_CUSTOM_MODEL_OPTION", "claude-fable-5-1")],
    );
    let enforced = enforce_available_models(
        resolve_model(Some("haiku"), &merged, &settings),
        &merged,
        &settings,
    );
    assert_eq!(
        (enforced.model.id.as_str(), enforced.notice),
        ("claude-haiku-5-5", None)
    );
    let listed: Vec<_> = fallback_listing(&merged, &settings, &[])
        .into_iter()
        .map(|model| model.id)
        .collect();
    assert_eq!(listed, ["claude-opus-5-5", "claude-fable-5-2"]);
}

#[test]
fn the_listing_deduplicates_and_adds_the_custom_option_and_quip_models() {
    let (_, settings, merged) = load(
        &Tree::new(),
        &[
            ("ANTHROPIC_CUSTOM_MODEL_OPTION", "gateway-model"),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "claude-opus-5-5"),
        ],
    );
    let listed: Vec<_> = fallback_listing(
        &merged,
        &settings,
        &[
            "claude-opus-4-6[1m]".into(),
            "claude-opus-4-6".into(),
            "opus".into(),
        ],
    )
    .into_iter()
    .map(|model| (model.id, model.one_m))
    .collect();
    assert_eq!(
        listed,
        [
            ("claude-opus-5-5".to_owned(), false),
            ("claude-sonnet-5-5".to_owned(), false),
            ("claude-fable-5-2".to_owned(), false),
            ("gateway-model".to_owned(), false),
            ("claude-opus-4-6".to_owned(), true),
            ("claude-opus-4-6".to_owned(), false),
        ]
    );
}
