//! A corrupted configuration line that holds a sentinel never appears in a
//! `ConfigError`'s `Display`, `Debug` or JSON form, or in the views and
//! notices built around it. The library errors would quote that line.

mod support;

use quip_external_config::{
    ConfigError, ConfigErrorKind, PathLabel, Platform,
    claude::{self, settings::ClaudeSettings},
    codex::{
        self,
        catalog::{parse_catalog, parse_models_cache},
        layers::{CodexConfigView, CodexInput, LayerKind, parse_layer},
    },
};
use support::{Tree, env, path};

const SENTINEL: &str = "QUIP_SENTINEL_9f3a61c2d8";

fn assert_clean(errors: &[ConfigError]) {
    assert!(!errors.is_empty());
    for error in errors {
        let rendered = format!(
            "{error}\n{error:?}\n{}",
            serde_json::to_string(error).unwrap()
        );
        assert!(!rendered.contains(SENTINEL), "{rendered}");
    }
}

#[test]
fn toml_errors_never_echo_the_line() {
    let file = PathLabel::new(path("/home/u/.codex/config.toml"), None);
    let corruptions = [
        format!("model = \"ok\"\nexperimental_bearer_token = \"{SENTINEL}\n"),
        format!("[model_providers.x]\nhttp_headers = {{ \"k\" = {SENTINEL} }}\n"),
        format!("{SENTINEL} = = 1\n"),
        format!("a = 1\na = \"{SENTINEL}\"\n"),
        format!("model = '''{SENTINEL}"),
    ];
    for text in &corruptions {
        let library = toml_edit::Document::parse(text.as_str()).unwrap_err();
        // The library message quotes the line; ConfigError must not.
        let error = ConfigError::from_toml(file.clone(), text, &library);
        assert_eq!(error.kind, ConfigErrorKind::InvalidToml);
        assert!(error.line >= 1);
        assert_clean(&[error]);
        let parsed = parse_layer(text, &file, LayerKind::User).unwrap_err();
        assert_clean(&[parsed]);
    }
    let library = toml_edit::Document::parse(corruptions[0].as_str()).unwrap_err();
    assert!(
        library.to_string().contains(SENTINEL),
        "the library error no longer quotes the line; this test lost its premise"
    );
}

#[test]
fn json_errors_never_echo_the_value() {
    let file = PathLabel::new(path("/home/u/.claude/settings.json"), None);
    let corruptions = [
        format!("{{\"env\": {{\"ANTHROPIC_AUTH_TOKEN\": \"{SENTINEL}\n}}"),
        format!("{{\"env\": {{\"ANTHROPIC_API_KEY\": {SENTINEL}}}}}"),
        format!("\"{SENTINEL}\""),
        format!("[\"{SENTINEL}\"]"),
        format!("{{\"model\": \"x\"}} {SENTINEL}"),
    ];
    for text in &corruptions {
        let error = claude::settings::parse(text.as_bytes(), &file).unwrap_err();
        assert_clean(&[error]);
        // A bare array is a valid catalog shape; every failure must be clean.
        let errors: Vec<_> = [
            parse_catalog(text.as_bytes(), &file).err(),
            parse_models_cache(text.as_bytes(), &file).err(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !errors.is_empty() {
            assert_clean(&errors);
        }
    }
    let library =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&corruptions[2])
            .unwrap_err();
    assert!(
        library.to_string().contains(SENTINEL),
        "the library error no longer quotes the value; this test lost its premise"
    );
}

#[test]
fn loaded_views_carry_positions_and_no_sentinel() {
    let tree = Tree::new();
    tree.dir("/work")
        .file(
            "/home/u/.claude/settings.json",
            &format!("{{\n  \"env\": {{\n    \"ANTHROPIC_AUTH_TOKEN\": \"{SENTINEL}\n  }}\n}}\n"),
        )
        .file(
            "/home/u/.codex/config.toml",
            &format!("model = \"ok\"\nexperimental_bearer_token = \"{SENTINEL}\n"),
        );
    let view = env(&[("HOME", "/home/u")]);
    let fs = tree.fs();
    let dir = claude::config_dir(&view).unwrap();
    let settings = ClaudeSettings::load(&fs, &dir.path, Platform::Linux, &view);
    assert_clean(&settings.errors);
    assert_eq!(settings.errors[0].file.as_str(), "~/.claude/settings.json");
    assert!(settings.errors[0].line >= 3, "{:?}", settings.errors[0]);
    assert!(!format!("{settings:?}").contains(SENTINEL));

    let home = codex::home(&view, &fs).unwrap();
    let config = CodexConfigView::load(&CodexInput {
        env: &view,
        fs: &fs,
        home: &home,
        cwd: path("/work"),
        platform: Platform::Linux,
        profile: None,
    });
    assert_clean(&config.errors);
    let shown = config.errors[0].to_string();
    assert!(
        shown.starts_with("~/.codex/config.toml line 2, column "),
        "{shown}"
    );
    assert!(shown.ends_with(": invalid TOML"), "{shown}");
    assert!(!format!("{config:?}").contains(SENTINEL));
}
