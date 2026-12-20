//! `quip --list-models [SEARCH]`, the upstream model table. The models come from the
//! daemon, or from the saved settings when no daemon answers. The model
//! flags' diagnostics print first and the command exits 0.

use crate::{diagnostics, provider_cli};
use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    chat_setup::{self, ChatSetup, Diagnostic},
    model_select::{NO_MODELS, locale_compare},
    settings::{SettingsError, SettingsStore},
};
use quip_types::{
    ChatModel, ChatModelCatalog, ClientAction, ReasoningLevel, ServerResult, fuzzy::fuzzy_filter,
};
use std::{
    io::{self, Write},
    time::Duration,
};

/// A daemon that accepts no connection in this time is treated as absent.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Prints the table for `search` and the diagnostics of the model flags in
/// `setup`, resolved against the same models. In print and JSON modes the
/// table goes to stderr: stdout belongs to the answer, which is set up
/// before the models are listed.
pub async fn run(paths: &RuntimePaths, setup: &ChatSetup, search: Option<&str>, print_mode: bool) {
    let mut warnings = Vec::new();
    let daemon = daemon_models(paths).await.unwrap_or_else(|error| {
        warnings.push(Diagnostic::warning(format!(
            "Could not read the daemon's models: {error}. Listing the models in the settings instead."
        )));
        None
    });
    let models = match daemon {
        Some(models) => models,
        None => {
            let (models, warning) = settings_models(paths);
            warnings.extend(warning);
            models
        }
    };
    // Claude's and Codex's rows are what a chat started here would list
    // (EP §6.1).
    let claude = provider_cli::flags_claude(paths);
    let codex = provider_cli::flags_codex(paths);
    let catalog = provider_cli::with_providers(
        ChatModelCatalog {
            models,
            default_model: None,
        },
        claude.as_ref(),
        codex.as_ref(),
    );
    let setup = ChatSetup {
        models: provider_cli::resolve_aliases(&setup.models, claude.as_ref()),
        ..setup.clone()
    };
    let (_, resolved) = chat_setup::resolve(&setup, &catalog);
    warnings.extend(resolved);
    diagnostics::print(&warnings);
    let table = render(catalog.models, search);
    // A reader that hangs up early, such as `head`, is not an error.
    let _ = if print_mode {
        io::stderr().lock().write_all(table.as_bytes())
    } else {
        io::stdout().lock().write_all(table.as_bytes())
    };
}

/// The daemon's catalog, or `None` when no daemon listens.
async fn daemon_models(paths: &RuntimePaths) -> Result<Option<Vec<ChatModel>>, String> {
    let mut client = match tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(paths)).await {
        Ok(Ok(client)) => client,
        Ok(Err(RuntimeError::Io(error)))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => return Err("the daemon did not accept a connection in time".into()),
    };
    match tokio::time::timeout(
        REQUEST_TIMEOUT,
        client.request(ClientAction::ListChatModels),
    )
    .await
    {
        Ok(Ok(ServerResult::ChatModelCatalog(catalog))) => Ok(Some(catalog.models)),
        Ok(Ok(_)) => Err("unexpected response".into()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the daemon did not answer in time".into()),
    }
}

/// The catalog a daemon started from the saved settings would list. Missing
/// settings list nothing, as a daemon without settings serves no model.
fn settings_models(paths: &RuntimePaths) -> (Vec<ChatModel>, Option<Diagnostic>) {
    let catalog = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .and_then(|snapshot| snapshot.settings.chat_model_catalog(paths));
    match catalog {
        Ok(catalog) => (catalog.models, None),
        Err(SettingsError::Missing) => (Vec::new(), None),
        Err(error) => (
            Vec::new(),
            Some(Diagnostic::warning(format!(
                "Could not read the settings: {error}"
            ))),
        ),
    }
}

/// The upstream `listModels` output: an empty search lists every model.
pub fn render(models: Vec<ChatModel>, search: Option<&str>) -> String {
    if models.is_empty() {
        return format!("{NO_MODELS}\n");
    }
    let search = search.filter(|search| !search.is_empty());
    let mut models = match search {
        Some(search) => fuzzy_filter(models, search, |model| {
            format!("{} {}", model.provider, model.label())
        }),
        None => models,
    };
    if models.is_empty() {
        let search = crate::terminal_safe(search.unwrap_or_default());
        return format!("No models matching \"{search}\"\n");
    }
    models.sort_by(|a, b| {
        locale_compare(&a.provider, &b.provider).then_with(|| locale_compare(a.label(), b.label()))
    });
    let header = [
        "provider", "model", "context", "max-out", "thinking", "images",
    ]
    .map(String::from);
    let rows: Vec<[String; 6]> = models
        .iter()
        .map(|model| {
            let yes = |offered: bool| if offered { "yes" } else { "no" }.to_owned();
            [
                crate::terminal_safe(&model.provider),
                crate::terminal_safe(model.label()),
                // A managed model can offer an exact fit above Auto. A
                // rounded value here need not be a selectable ceiling.
                if model.local.is_some()
                    && model
                        .context
                        .as_ref()
                        .is_some_and(|context| context.default < model.context_tokens)
                {
                    model.context_tokens.to_string()
                } else {
                    format_token_count(model.context_tokens)
                },
                format_token_count(u64::from(model.output_tokens)),
                // An external model's efforts are its levels (EP §6.3).
                yes(model
                    .thinking_levels
                    .iter()
                    .any(|level| *level != ReasoningLevel::Off)
                    || model
                        .external
                        .as_ref()
                        .is_some_and(|external| !external.efforts.is_empty())),
                yes(model.images),
            ]
        })
        .collect();
    let mut widths = [0; 6];
    for row in std::iter::once(&header).chain(&rows) {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(js_length(cell));
        }
    }
    let mut table = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell}{}", " ".repeat(width - js_length(cell))))
            .collect();
        table.push_str(&cells.join("  "));
        table.push('\n');
    }
    table
}

/// A string's length in JavaScript, which `padEnd` pads to: UTF-16 units.
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The upstream `formatTokenCount`: 200000 is `200K`, 1048576 is `1.0M`.
pub fn format_token_count(count: u64) -> String {
    // JavaScript divides in doubles, so the same rounding applies here.
    let scaled = |divisor: f64| {
        let value = count as f64 / divisor;
        if value.fract() == 0.0 {
            format!("{value}")
        } else {
            to_fixed_1(value)
        }
    };
    if count >= 1_000_000 {
        format!("{}M", scaled(1_000_000.0))
    } else if count >= 1_000 {
        format!("{}K", scaled(1_000.0))
    } else {
        count.to_string()
    }
}

/// JavaScript's `value.toFixed(1)` for a positive double: the exact binary
/// value is rounded at one decimal, half up. Rust's `{:.1}` rounds an exact
/// tie such as 2.25 to even, giving `2.2` where JavaScript gives `2.3`.
fn to_fixed_1(value: f64) -> String {
    // A double of at least 1 has at most 52 binary, so 52 decimal, digits
    // after the point, so this expansion is exact.
    let exact = format!("{value:.60}");
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, "0"));
    let mut digits = fraction.bytes().map(|digit| u128::from(digit - b'0'));
    let tenths = digits.next().unwrap_or(0);
    let round_up = digits.next().is_some_and(|digit| digit >= 5);
    let whole: u128 = whole.parse().unwrap_or(0);
    let rounded = whole * 10 + tenths + u128::from(round_up);
    format!("{}.{}", rounded / 10, rounded % 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Oracle {
        source: serde_json::Value,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        search: Option<String>,
        models: Vec<Model>,
        output: String,
    }

    #[derive(Deserialize)]
    struct Model {
        provider: String,
        id: String,
        context: u64,
        max_out: u32,
        reasoning: bool,
        images: bool,
    }

    /// The upstream 1.8 `listModels` printed each expected table, from
    /// `tests/fixtures/reference-list-models.mjs`.
    #[test]
    fn tables_match_the_oracle() {
        let oracle: Oracle =
            serde_json::from_str(include_str!("../tests/fixtures/reference-list-models.json"))
                .unwrap();
        assert_eq!(oracle.source["version"], "1.8.0");
        for case in oracle.cases {
            let models = case
                .models
                .into_iter()
                .map(|model| ChatModel {
                    name: model.id.clone(),
                    id: model.id,
                    provider: model.provider,
                    // Qwen's levels, or none, as the oracle's `reasoning` flag.
                    thinking_levels: if model.reasoning {
                        vec![
                            ReasoningLevel::Off,
                            ReasoningLevel::Low,
                            ReasoningLevel::High,
                        ]
                    } else {
                        Vec::new()
                    },
                    context_tokens: model.context,
                    output_tokens: model.max_out,
                    images: model.images,
                    ..ChatModel::default()
                })
                .collect();
            // Quip replaces the upstream login guidance.
            let expected = if case.output.starts_with("No models available.") {
                format!("{NO_MODELS}\n")
            } else {
                case.output
            };
            assert_eq!(
                render(models, case.search.as_deref()),
                expected,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn a_managed_context_above_auto_keeps_the_exact_maximum() {
        let mut row = ChatModel {
            id: "model".into(),
            provider: "llama.cpp".into(),
            context_tokens: 657_152,
            context: Some(quip_types::ModelContext {
                choices: vec![262_144, 524_288, 657_152],
                default: 262_144,
                ..Default::default()
            }),
            local: Some(Default::default()),
            ..Default::default()
        };
        assert!(render(vec![row.clone()], None).contains("657152"));
        row.local = None;
        assert!(render(vec![row], None).contains("657.2K"));
    }

    #[test]
    fn a_model_with_only_off_has_no_thinking_and_controls_are_escaped() {
        let model = |levels: Vec<ReasoningLevel>| ChatModel {
            id: "a\u{1b}[2Jb".into(),
            provider: "p".into(),
            thinking_levels: levels,
            ..ChatModel::default()
        };
        assert_eq!(
            render(vec![model(vec![ReasoningLevel::Off])], None),
            "provider  model        context  max-out  thinking  images\n\
             p         a\\u{1b}[2Jb  0        0        no        no    \n"
        );
        assert_eq!(
            render(vec![model(Vec::new())], Some("\u{7}")),
            "No models matching \"\\u{7}\"\n"
        );
    }

    #[test]
    fn token_counts_round_as_javascripts_to_fixed() {
        for (count, expected) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1K"),
            (2_250, "2.3K"),
            (2_050, "2.0K"),
            (2_150, "2.1K"),
            (32_768, "32.8K"),
            (65_536, "65.5K"),
            (200_000, "200K"),
            (262_144, "262.1K"),
            (999_950, "1000.0K"),
            (999_999, "1000.0K"),
            (1_000_000, "1M"),
            (1_048_576, "1.0M"),
            (1_250_000, "1.3M"),
            (2_000_000, "2M"),
            (u64::MAX, "18446744073709.6M"),
        ] {
            assert_eq!(format_token_count(count), expected, "{count}");
        }
    }
}
