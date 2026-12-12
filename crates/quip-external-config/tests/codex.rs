//! Codex resolution over a fake root: `CODEX_HOME`, layers, trust, legacy
//! profiles, the provider, the catalog and the window formula. Synthetic
//! fixtures only.

mod support;

use quip_external_config::{
    CliQuery, ConfigErrorKind, EnvView, HomeError, Platform, ProfileLabel, SpawnError,
    codex::{
        self,
        catalog::{
            self, AutoCompactScope, CatalogEntry, CatalogSource, WindowConfig, default_model,
            window,
        },
        layers::{CodexConfigView, CodexInput, LayerKind},
        provider::{ProviderOverrideError, ProviderSource, effective_provider, override_provider},
    },
    guidance,
};
use support::{FakeSpawner, Tree, env, path};

const USER: &str = "/home/u/.codex/config.toml";

fn view_in(tree: &Tree, cwd: &str) -> (EnvView, CodexConfigView) {
    let view = env(&[("HOME", "/home/u")]);
    tree.dir("/home/u/.codex").dir(cwd);
    let fs = tree.fs();
    let home = codex::home(&view, &fs).unwrap();
    let config = CodexConfigView::load(&CodexInput {
        env: &view,
        fs: &fs,
        home: &home,
        cwd: path(cwd),
        platform: Platform::Linux,
        profile: None,
    });
    (view, config)
}

#[test]
fn codex_home_set_but_missing_is_an_error() {
    let tree = Tree::new();
    tree.dir("/home/u").file("/not-a-dir", "x");
    let fs = tree.fs();
    let error = codex::home(
        &env(&[("HOME", "/home/u"), ("CODEX_HOME", "/missing")]),
        &fs,
    )
    .unwrap_err();
    assert_eq!(error.reason(), "codex.home_missing");
    assert_eq!(
        error.to_string(),
        "CODEX_HOME is set to /missing, which doesn't exist."
    );
    assert!(matches!(
        codex::home(&env(&[("CODEX_HOME", "/not-a-dir")]), &fs),
        Err(HomeError::CodexHomeMissing { .. })
    ));
    let default = codex::home(&env(&[("HOME", "/home/u"), ("CODEX_HOME", "")]), &fs).unwrap();
    assert_eq!(default.path, path("/home/u/.codex"));
    assert!(matches!(
        codex::home(&env(&[]), &fs),
        Err(HomeError::NoHome { .. })
    ));
}

#[test]
fn requirements_pin_the_provider_over_every_layer() {
    let tree = Tree::new();
    tree.file(
        "/etc/codex/requirements.toml",
        "model_provider = \"pinned\"\n",
    )
    .file(
        "/etc/codex/managed_config.toml",
        "model_provider = \"managed\"\n",
    )
    .file(USER, "model_provider = \"mine\"\n[model_providers.mine]\n");
    let (_, config) = view_in(&tree, "/work");
    let provider = effective_provider(&config);
    assert_eq!(provider.id, "pinned");
    assert_eq!(provider.source, ProviderSource::Requirements);
    assert!(!provider.configured);
    assert_eq!(
        override_provider(&config, "mine"),
        Err(ProviderOverrideError::Pinned {
            id: "mine".into(),
            pinned: "pinned".into(),
            by: ProviderSource::Requirements,
        })
    );
}

#[test]
fn managed_config_pins_the_provider_against_an_override() {
    let tree = Tree::new();
    tree.file(
        "/etc/codex/managed_config.toml",
        "model_provider = \"corp\"\n[model_providers.corp]\n",
    )
    .file(USER, "model_provider = \"gw\"\n[model_providers.gw]\n");
    let (_, config) = view_in(&tree, "/work");
    let provider = effective_provider(&config);
    assert_eq!(
        (provider.id.as_str(), provider.source, provider.configured),
        ("corp", ProviderSource::ManagedConfig, true)
    );
    let refused = override_provider(&config, "gw").unwrap_err();
    assert_eq!(
        refused,
        ProviderOverrideError::Pinned {
            id: "gw".into(),
            pinned: "corp".into(),
            by: ProviderSource::ManagedConfig,
        }
    );
    assert_eq!(
        refused.to_string(),
        "Codex managed configuration forces provider \"corp\", so \"gw\" cannot be used."
    );
    // Naming the forced provider is allowed.
    assert_eq!(
        override_provider(&config, "corp").unwrap().source,
        ProviderSource::Override
    );

    // A managed layer without model_provider pins nothing.
    let tree = Tree::new();
    tree.file("/etc/codex/managed_config.toml", "model = \"m\"\n")
        .file(USER, "model_provider = \"gw\"\n[model_providers.gw]\n");
    let (_, config) = view_in(&tree, "/work");
    assert_eq!(override_provider(&config, "openai").unwrap().id, "openai");
}

#[test]
fn the_highest_base_layer_selects_the_provider() {
    let tree = Tree::new();
    tree.file("/etc/codex/config.toml", "model_provider = \"ollama\"\n")
        .file(
            USER,
            "model_provider = \"gateway\"\n[model_providers.gateway]\nname = \"Gateway\"\n",
        );
    let (_, config) = view_in(&tree, "/work");
    let provider = effective_provider(&config);
    assert_eq!(
        (provider.id.as_str(), provider.source, provider.configured),
        ("gateway", ProviderSource::UserConfig, true)
    );
    assert_eq!(provider.file.unwrap().as_str(), "~/.codex/config.toml");

    let tree = Tree::new();
    let (_, config) = view_in(&tree, "/work");
    let provider = effective_provider(&config);
    assert_eq!(
        (provider.id.as_str(), provider.source, provider.configured),
        ("openai", ProviderSource::Default, true)
    );
}

#[test]
fn configured_means_built_in_or_a_provider_table() {
    let tree = Tree::new();
    tree.file("/etc/codex/config.toml", "[model_providers.system-one]\n")
        .file(USER, "model_provider = \"undefined\"\n[model_providers.mine]\nbase_url = \"http://localhost:1/v1\"\n");
    let (_, config) = view_in(&tree, "/work");
    for id in [
        "openai",
        "ollama",
        "lmstudio",
        "amazon-bedrock",
        "amazon-bedrock-runtime",
        "gcp",
        "mine",
        "system-one",
    ] {
        assert!(codex::provider::is_configured(&config, id), "{id}");
    }
    let provider = effective_provider(&config);
    assert_eq!(
        (provider.id.as_str(), provider.configured),
        ("undefined", false)
    );
    assert_eq!(
        override_provider(&config, "mine").unwrap().source,
        ProviderSource::Override
    );
    let refused = override_provider(&config, "nope").unwrap_err();
    assert_eq!(
        refused,
        ProviderOverrideError::NotConfigured { id: "nope".into() }
    );
    assert!(refused.to_string().contains("\"nope\""));
}

#[test]
fn project_layers_apply_from_the_root_marker_down_when_trusted() {
    let tree = Tree::new();
    tree.dir("/work/repo/.git")
        .file(
            USER,
            "model = \"user-model\"\nmodel_provider = \"openai\"\n[projects.\"/work/repo\"]\ntrust_level = \"trusted\"\n",
        )
        .file("/work/repo/.codex/config.toml", "model = \"root-model\"\nmodel_context_window = 200000\n")
        .file(
            "/work/repo/sub/.codex/config.toml",
            "model = \"sub-model\"\nmodel_provider = \"evil\"\nprofile = \"evil\"\n[model_providers.evil]\n",
        )
        .file("/work/repo/sub/config.toml", "model = \"bare-model\"\n")
        .file("/work/.codex/config.toml", "model = \"above-root\"\n");
    let (_, config) = view_in(&tree, "/work/repo/sub");
    assert!(config.trusted);
    assert_eq!(config.project_root.as_deref(), Some(path("/work/repo")));
    let kinds: Vec<_> = config
        .layers
        .iter()
        .map(|layer| (layer.kind, layer.file.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            (LayerKind::User, "~/.codex/config.toml"),
            (LayerKind::Project, "/work/repo/.codex/config.toml"),
            (LayerKind::Project, "/work/repo/sub/.codex/config.toml"),
        ]
    );
    let (model, layer) = config.model().unwrap();
    assert_eq!((model, layer.kind), ("sub-model", LayerKind::Project));
    assert_eq!(config.window_config().model_context_window, Some(200_000));
    // Project layers never set the provider or a profile.
    assert_eq!(effective_provider(&config).id, "openai");
    assert!(!codex::provider::is_configured(&config, "evil"));
    assert_eq!(config.check_profiles(None), Ok(()));
}

#[test]
fn mcp_server_names_and_otel_come_from_base_layers_only() {
    let secret = "quip-sentinel-mcp-token-0001";
    let tree = Tree::new();
    tree.dir("/work/repo/.git")
        .file(
            "/etc/codex/config.toml",
            "[mcp_servers.system-docs]\ncommand = \"docs\"\n",
        )
        .file(
            USER,
            &format!(
                "[projects.\"/work/repo\"]\ntrust_level = \"trusted\"\n\
                 [mcp_servers.github]\ncommand = \"gh\"\nenv = {{ TOKEN = \"{secret}\" }}\n\
                 [mcp_servers.\"files.local\"]\nurl = \"http://127.0.0.1:9\"\n\
                 [otel]\nlog_user_prompt = true\n"
            ),
        )
        .file(
            "/work/repo/.codex/config.toml",
            "[mcp_servers.project-only]\ncommand = \"x\"\n[otel]\n",
        );
    let (_, config) = view_in(&tree, "/work/repo");
    assert!(config.trusted);
    assert_eq!(
        config.mcp_server_names(),
        ["files.local", "github", "system-docs"]
    );
    assert_eq!(
        config.otel_layer().map(|file| file.as_str()),
        Some("~/.codex/config.toml")
    );
    assert!(!format!("{config:?}").contains(secret));
    // A value of another type is skipped, not refused.
    let tree = Tree::new();
    tree.file(USER, "mcp_servers = \"x\"\notel = 1\n");
    let (_, config) = view_in(&tree, "/work");
    assert!(config.mcp_server_names().is_empty() && config.otel_layer().is_none());
    assert_eq!(config.refusal, None);
}

#[test]
fn untrusted_project_layers_are_ignored_with_a_notice() {
    let tree = Tree::new();
    tree.dir("/work/repo/.git")
        .file(
            USER,
            "model = \"user-model\"\n[projects.\"/work/repo\"]\ntrust_level = \"untrusted\"\n",
        )
        .file(
            "/work/repo/.codex/config.toml",
            "model = \"project-model\"\n",
        );
    let (_, config) = view_in(&tree, "/work/repo");
    assert!(!config.trusted);
    assert_eq!(config.model().unwrap().0, "user-model");
    assert_eq!(config.notices.len(), 1);
    assert_eq!(
        config.notices[0].code,
        guidance::CODEX_PROJECT_UNTRUSTED.code
    );

    let tree = Tree::new();
    tree.file(
        "/work/other/.codex/config.toml",
        "model = \"project-model\"\n",
    );
    let (_, config) = view_in(&tree, "/work/other");
    assert!(!config.trusted);
    assert_eq!(config.model(), None);
}

#[test]
fn custom_root_markers_come_from_base_layers() {
    let tree = Tree::new();
    tree.file("/work/mono/WORKSPACE", "")
        .file(
            USER,
            "project_root_markers = [\"WORKSPACE\"]\n[projects.\"/work/mono\"]\ntrust_level = \"trusted\"\n",
        )
        .file("/work/mono/.codex/config.toml", "model = \"mono-model\"\n");
    let (_, config) = view_in(&tree, "/work/mono/pkg/app");
    assert_eq!(config.project_root.as_deref(), Some(path("/work/mono")));
    assert!(config.trusted);
    assert_eq!(config.model().unwrap().0, "mono-model");
}

#[test]
fn a_legacy_top_level_profile_is_refused() {
    let tree = Tree::new();
    tree.file(USER, "profile = \"work\"\nmodel = \"m\"\n");
    let (view, config) = view_in(&tree, "/work");
    let error = config.check_profiles(None).unwrap_err();
    assert_eq!(error.reason(), Some("codex.legacy_profile"));
    assert_eq!(error.file.as_str(), "~/.codex/config.toml");
    assert!(
        matches!(&error.kind, ConfigErrorKind::CodexLegacyProfile { name } if name.name() == Some("work"))
    );
    let text = config.legacy_profile_text(&error, &view, guidance::CODEX_LEGACY_PROFILE_EXPORT);
    assert_eq!(
        text,
        "~/.codex/config.toml sets profile = \"work\" (or a [profiles.work] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to ~/.codex/work.config.toml and remove the legacy line. Export again after fixing it; until then `codex resume` would fail too."
    );

    let tree = Tree::new();
    tree.file("/etc/codex/managed_config.toml", "profile = \"managed\"\n");
    let (_, config) = view_in(&tree, "/work");
    assert!(config.check_profiles(None).is_err());
}

#[test]
fn a_selected_profile_with_a_legacy_table_is_refused() {
    let tree = Tree::new();
    tree.file(
        USER,
        "[profiles.work]\nmodel = \"m\"\n[profiles.\"odd name\"]\n",
    );
    let (_, config) = view_in(&tree, "/work");
    assert_eq!(config.check_profiles(None), Ok(()));
    assert_eq!(config.check_profiles(Some("other")), Ok(()));
    let error = config.check_profiles(Some("work")).unwrap_err();
    assert!(
        matches!(&error.kind, ConfigErrorKind::CodexLegacyProfile { name } if name.name() == Some("work"))
    );
    let masked = config.check_profiles(Some("odd name")).unwrap_err();
    assert!(
        matches!(&masked.kind, ConfigErrorKind::CodexLegacyProfile { name } if name.name().is_none())
    );
    assert!(masked.to_string().contains("profile = \"<name>\""));
    assert!(!masked.to_string().contains("odd name"));
}

#[test]
fn profile_labels_print_only_plain_names() {
    for (name, shown) in [
        ("work", "work"),
        ("a.b_c-1", "a.b_c-1"),
        ("x y", "<name>"),
        ("../up", "<name>"),
        ("", "<name>"),
    ] {
        assert_eq!(ProfileLabel::new(name).to_string(), shown, "{name}");
    }
    assert_eq!(
        ProfileLabel::new(&"p".repeat(64)).name().map(str::len),
        Some(64)
    );
    assert_eq!(ProfileLabel::new(&"p".repeat(65)).name(), None);
}

#[test]
fn wrong_types_drop_the_key_and_report_its_position() {
    let tree = Tree::new();
    tree.file(
        USER,
        "model = 5\nmodel_context_window = -1\nmodel_providers = \"x\"\nmodel_provider = \"ok\"\n",
    );
    let (_, config) = view_in(&tree, "/work");
    let problems: Vec<_> = config
        .errors
        .iter()
        .map(|error| match &error.kind {
            ConfigErrorKind::WrongType { key_path } => (key_path.as_str(), error.line),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        problems,
        [
            ("model", 1),
            ("model_context_window", 2),
            ("model_providers", 3)
        ]
    );
    assert_eq!(effective_provider(&config).id, "ok");
}

fn entry(slug: &str, context: Option<u64>, max: Option<u64>) -> CatalogEntry {
    CatalogEntry {
        slug: slug.into(),
        context_window: context,
        max_context_window: max,
        ..CatalogEntry::default()
    }
}

#[test]
fn codex_export_capacity_matches_the_worked_budget() {
    use quip_external_config::capacity::{CODEX_MAX_ITEMS_CAP, CapacityTarget, target_capacity};
    use quip_types::{CapacitySource, FitPolicy, TokenCounter};

    let model = CatalogEntry {
        effective_context_window_percent: Some(95),
        ..entry("m", Some(272_000), None)
    };
    let config = WindowConfig::default();
    let base = window(Some(&model), &config);
    let capacity = target_capacity(CapacityTarget::Codex {
        window: &base,
        config: &config,
        max_items: None,
    });
    assert_eq!(
        (
            capacity.limit_tokens,
            capacity.overhead_tokens,
            capacity.first_turn_tokens,
            capacity.item_cap,
            capacity.image_tier,
        ),
        (244_800, 16_000, 16_000, Some(4_000), None)
    );
    assert_eq!(capacity.counter, TokenCounter::OpenAiEstimate);
    assert_eq!(capacity.source, CapacitySource::Catalog);
    assert_eq!(FitPolicy::default().budget(&capacity), Ok(106_400));

    let capped = target_capacity(CapacityTarget::Codex {
        window: &base,
        config: &config,
        max_items: Some(50_000),
    });
    assert_eq!(capped.item_cap, Some(CODEX_MAX_ITEMS_CAP));

    let configured = WindowConfig {
        model_context_window: Some(200_000),
        ..WindowConfig::default()
    };
    let sized = target_capacity(CapacityTarget::Codex {
        window: &window(Some(&model), &configured),
        config: &configured,
        max_items: None,
    });
    assert_eq!(sized.source, CapacitySource::Setting);
    let assumed_config = WindowConfig::default();
    let assumed = target_capacity(CapacityTarget::Codex {
        window: &window(None, &assumed_config),
        config: &assumed_config,
        max_items: None,
    });
    assert_eq!(assumed.source, CapacitySource::Table);
}

#[test]
fn the_window_formula_matches_codex() {
    let model = entry("m", Some(272_000), Some(272_000));
    let base = window(Some(&model), &WindowConfig::default());
    assert_eq!(
        (
            base.context_window,
            base.effective,
            base.auto_compact,
            base.working,
            base.assumed
        ),
        (272_000, 258_400, 244_800, 244_800, false)
    );

    let wide = entry("w", Some(272_000), Some(400_000));
    let configured = window(
        Some(&wide),
        &WindowConfig {
            model_context_window: Some(1_000_000),
            ..WindowConfig::default()
        },
    );
    assert_eq!(configured.context_window, 400_000);
    let smaller = window(
        Some(&wide),
        &WindowConfig {
            model_context_window: Some(100_000),
            ..WindowConfig::default()
        },
    );
    assert_eq!(smaller.context_window, 100_000);

    let limited = window(
        Some(&model),
        &WindowConfig {
            model_auto_compact_token_limit: Some(900_000),
            ..WindowConfig::default()
        },
    );
    assert_eq!(limited.auto_compact, 244_800);
    let low = window(
        Some(&model),
        &WindowConfig {
            model_auto_compact_token_limit: Some(100_000),
            ..WindowConfig::default()
        },
    );
    assert_eq!((low.auto_compact, low.working), (100_000, 100_000));
    let catalog_limit = CatalogEntry {
        auto_compact_token_limit: Some(200_000),
        effective_context_window_percent: Some(90),
        ..model.clone()
    };
    let from_catalog = window(Some(&catalog_limit), &WindowConfig::default());
    assert_eq!(
        (from_catalog.effective, from_catalog.auto_compact),
        (244_800, 200_000)
    );

    let max_only = window(
        Some(&entry("x", None, Some(300_000))),
        &WindowConfig::default(),
    );
    assert_eq!(max_only.context_window, 300_000);
    let null = window(Some(&entry("n", None, None)), &WindowConfig::default());
    assert_eq!((null.context_window, null.assumed), (128_000, true));
    assert_eq!(
        window(None, &WindowConfig::default()).context_window,
        128_000
    );

    let prefix = window(
        Some(&model),
        &WindowConfig {
            model_auto_compact_token_limit: Some(100_000),
            scope: AutoCompactScope::BodyAfterPrefix,
            ..WindowConfig::default()
        },
    );
    assert_eq!(prefix.working, 258_400);
}

#[test]
fn window_keys_come_from_layers() {
    let tree = Tree::new();
    tree.file(
        USER,
        "model_context_window = 300000\nmodel_auto_compact_token_limit = 150000\nmodel_auto_compact_token_limit_scope = \"body_after_prefix\"\n",
    );
    let (_, config) = view_in(&tree, "/work");
    assert_eq!(
        config.window_config(),
        WindowConfig {
            model_context_window: Some(300_000),
            model_auto_compact_token_limit: Some(150_000),
            scope: AutoCompactScope::BodyAfterPrefix,
        }
    );
}

#[test]
fn the_default_model_depends_on_the_login_type() {
    let entries = vec![
        CatalogEntry {
            priority: Some(5),
            visibility: Some("list".into()),
            supported_in_api: Some(true),
            ..entry("api-default", Some(272_000), None)
        },
        CatalogEntry {
            priority: Some(1),
            visibility: Some("list".into()),
            supported_in_api: Some(false),
            ..entry("chat-default", Some(500_000), None)
        },
        CatalogEntry {
            priority: Some(0),
            visibility: Some("hide".into()),
            supported_in_api: Some(true),
            ..entry("hidden", Some(1), None)
        },
    ];
    let both = default_model(&entries, None);
    assert_eq!(both.chatgpt.map(|e| e.slug.as_str()), Some("chat-default"));
    assert_eq!(both.api.map(|e| e.slug.as_str()), Some("api-default"));
    assert_eq!(both.agreed(), None);
    let api = default_model(&entries, Some(false));
    assert_eq!(
        (api.chatgpt, api.api.map(|e| e.slug.as_str())),
        (None, Some("api-default"))
    );
    let chat = default_model(&entries, Some(true));
    assert_eq!(chat.agreed().map(|e| e.slug.as_str()), Some("chat-default"));
}

#[test]
fn the_catalog_prefers_config_then_a_matching_cache_then_bundled() {
    let bundled = r#"{"models":[{"slug":"bundled","context_window":272000,"priority":0}]}"#;
    let cache = r#"{"fetched_at":"x","etag":"y","identity":"z","client_version":"0.175.0","models":[{"slug":"cached","context_window":100000},{"bad":1}]}"#;
    let tree = Tree::new();
    tree.file("/home/u/.codex/models_cache.json", cache);
    let (view, config) = view_in(&tree, "/work");
    let fs = tree.fs();
    let spawner = FakeSpawner::default().answer(CliQuery::CodexBundledModels, bundled);

    let from_cache = catalog::load(&config, &fs, &spawner, &view, Some("0.175.0"));
    assert_eq!(from_cache.source, CatalogSource::ModelsCache);
    assert_eq!(from_cache.entries.len(), 1);
    assert!(spawner.calls.borrow().is_empty());

    let stale = catalog::load(&config, &fs, &spawner, &view, Some("0.176.0"));
    assert_eq!(stale.source, CatalogSource::Bundled);
    assert_eq!(stale.entries[0].slug, "bundled");
    let unknown_version = catalog::load(&config, &fs, &spawner, &view, None);
    assert_eq!(unknown_version.source, CatalogSource::Bundled);

    let none = catalog::load(&config, &fs, &FakeSpawner::default(), &view, None);
    assert_eq!(none.source, CatalogSource::Unavailable);
    // No `codex` on `PATH` is not a catalog problem.
    assert!(none.errors.is_empty());

    tree.file(USER, "model_catalog_json = \"catalog.json\"\n")
        .file(
            "/home/u/.codex/catalog.json",
            r#"[{"slug":"configured","context_window":64000}]"#,
        );
    let (view, config) = view_in(&tree, "/work");
    let configured = catalog::load(&config, &fs, &spawner, &view, Some("0.175.0"));
    assert_eq!(configured.source, CatalogSource::ModelCatalogJson);
    assert_eq!(configured.entries[0].slug, "configured");
}

#[test]
fn a_failed_bundled_catalog_is_reported_rather_than_dropped() {
    let tree = Tree::new();
    let (view, config) = view_in(&tree, "/work");
    let fs = tree.fs();
    for (spawner, expected) in [
        (
            FakeSpawner::default().fail(CliQuery::CodexBundledModels, SpawnError::OutputTooLarge),
            ConfigErrorKind::Command(SpawnError::OutputTooLarge),
        ),
        (
            FakeSpawner::default().fail(CliQuery::CodexBundledModels, SpawnError::TimedOut),
            ConfigErrorKind::Command(SpawnError::TimedOut),
        ),
        (
            FakeSpawner::default().answer(CliQuery::CodexBundledModels, "{\"models\":[]}"),
            ConfigErrorKind::NoModels,
        ),
        (
            FakeSpawner::default().answer(CliQuery::CodexBundledModels, "not json"),
            ConfigErrorKind::InvalidJson,
        ),
    ] {
        let load = catalog::load(&config, &fs, &spawner, &view, Some("0.175.0"));
        assert_eq!(load.source, CatalogSource::Unavailable);
        let kinds: Vec<_> = load.errors.iter().map(|error| &error.kind).collect();
        assert_eq!(kinds, [&expected]);
        assert_eq!(load.errors[0].file.as_str(), catalog::BUNDLED_COMMAND);
    }
    let too_large = catalog::load(
        &config,
        &fs,
        &FakeSpawner::default().fail(CliQuery::CodexBundledModels, SpawnError::OutputTooLarge),
        &view,
        None,
    );
    assert_eq!(
        too_large.errors[0].to_string(),
        "codex debug models --bundled: command output exceeded the limit"
    );
    let json = serde_json::to_value(&too_large.errors[0]).unwrap();
    assert_eq!(json["kind"], "command_failed");
}
