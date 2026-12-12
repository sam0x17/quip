#![cfg(feature = "client")]
//! Model resolution against outputs captured from the upstream 1.8
//! `model-resolver.js` over a synthetic catalog. The generator sits next to
//! the fixture and names the source file and hash it ran. Quip's three
//! documented differences are applied to the expected messages here, so the
//! fixture stays the oracle's own output.

use quip_runtime::model_select::{
    NO_MODELS, Reference, Status, Suffix, locale_compare, parse_scope, resolve_cli_model,
    resolve_model_reference, resolve_scope,
};
use quip_types::{ChatModel, ReasoningLevel, ThinkingLevel};
use serde::Deserialize;
use std::cmp::Ordering;

#[derive(Deserialize)]
struct Fixture {
    source: Source,
    collator_locale: String,
    models: Vec<FixtureModel>,
    cli: Vec<CliCase>,
    references: Vec<ReferenceCase>,
    collation: Collation,
}

#[derive(Deserialize)]
struct Source {
    version: String,
}

#[derive(Deserialize)]
struct FixtureModel {
    provider: String,
    id: String,
    name: String,
    reasoning: bool,
}

#[derive(Deserialize)]
struct CliCase {
    provider: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
    #[serde(default)]
    empty_catalog: bool,
    resolved: Option<String>,
    thinking_level: Option<String>,
    warning: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct ReferenceCase {
    text: String,
    suffix: String,
    fuzzy: bool,
    status: String,
    resolved: Option<String>,
    candidates: Vec<String>,
    thinking_level: Option<String>,
    warning: Option<String>,
}

#[derive(Deserialize)]
struct Collation {
    strings: Vec<String>,
    sorted: Vec<String>,
    comparisons: Vec<i8>,
}

fn fixture() -> Fixture {
    let fixture: Fixture =
        serde_json::from_str(include_str!("fixtures/reference-model-resolution.json")).unwrap();
    assert_eq!(fixture.source.version, "1.8.0");
    assert_eq!(fixture.collator_locale, "en-US");
    fixture
}

fn catalog(models: &[FixtureModel]) -> Vec<ChatModel> {
    models
        .iter()
        .map(|model| ChatModel {
            id: model.id.clone(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            thinking_levels: if model.reasoning {
                vec![ReasoningLevel::Off, ReasoningLevel::High]
            } else {
                Vec::new()
            },
            ..ChatModel::default()
        })
        .collect()
}

fn name(model: &ChatModel) -> String {
    format!("{}/{}", model.provider, model.id)
}

fn level(text: &Option<String>) -> Option<ThinkingLevel> {
    text.as_deref()
        .map(|text| ThinkingLevel::parse(text).unwrap())
}

/// Upstream builds a custom model where Quip, which routes only configured models,
/// reports the reference as not found; Quip's ambiguity omits the sentence
/// about authenticated providers; and an empty catalog points to setup.
fn quip_expectation(case: &CliCase) -> Result<Option<(String, Option<String>)>, String> {
    let model = case.model.as_deref().unwrap_or_default();
    if case.empty_catalog {
        assert!(
            case.error
                .as_deref()
                .unwrap()
                .starts_with("No models available.")
        );
        return Err(NO_MODELS.into());
    }
    if let Some(warning) = &case.warning
        && warning.ends_with("Using custom model id.")
    {
        return Err(format!(
            "Model \"{model}\" not found. Use --list-models to see available models."
        ));
    }
    assert_eq!(case.warning, None, "strict references never warn");
    if let Some(error) = &case.error {
        return Err(error.replace(" More than one matching provider is authenticated.", ""));
    }
    Ok(case
        .resolved
        .clone()
        .map(|resolved| (resolved, case.thinking_level.clone())))
}

#[test]
fn cli_models_resolve_as_the_oracle_resolves_them() {
    let fixture = fixture();
    let models = catalog(&fixture.models);
    let mut rewritten = 0;
    for case in &fixture.cli {
        let expected = quip_expectation(case);
        rewritten += usize::from(expected.as_ref().err() != case.error.as_ref());
        let catalog = if case.empty_catalog { &[][..] } else { &models };
        let found = resolve_cli_model(case.provider.as_deref(), case.model.as_deref(), catalog)
            .map(|found| {
                found.map(|found| {
                    assert_eq!(found.warning, None);
                    (
                        name(found.model),
                        found.thinking.map(|level| level.to_string()),
                    )
                })
            });
        assert_eq!(
            found, expected,
            "--provider {:?} --model {:?} --thinking {:?}",
            case.provider, case.model, case.thinking
        );
    }
    // The upstream custom-model fallbacks, its ambiguity hints and its empty catalog.
    assert!(rewritten >= 10, "{rewritten}");
}

#[test]
fn every_suffix_rule_matches_the_oracle() {
    let fixture = fixture();
    let models = catalog(&fixture.models);
    for case in &fixture.references {
        let suffix = match case.suffix.as_str() {
            "none" => Suffix::None,
            "lenient" => Suffix::Lenient,
            "strict" => Suffix::Strict,
            other => panic!("unknown suffix rule {other}"),
        };
        let resolution = resolve_model_reference(
            Reference {
                text: &case.text,
                provider: None,
                suffix,
                fuzzy: case.fuzzy,
            },
            &models,
        );
        let context = format!("{:?} {} fuzzy={}", case.text, case.suffix, case.fuzzy);
        match (&resolution.status, case.status.as_str()) {
            (Status::Resolved(model), "resolved") => {
                assert_eq!(Some(name(model)), case.resolved, "{context}");
            }
            (Status::Ambiguous(candidates), "ambiguous") => {
                let names: Vec<String> = candidates.iter().map(|model| name(model)).collect();
                assert_eq!(names, case.candidates, "{context}");
            }
            (Status::NotFound, "not-found") => {}
            (status, expected) => panic!("{context}: {status:?} where the oracle was {expected}"),
        }
        assert_eq!(
            resolution.thinking,
            level(&case.thinking_level),
            "{context}"
        );
        assert_eq!(resolution.warning, case.warning, "{context}");
    }
}

#[test]
fn ascii_collation_matches_javascript_locale_compare() {
    let fixture = fixture();
    let strings = &fixture.collation.strings;
    let mut sorted = strings.clone();
    sorted.sort_by(|a, b| locale_compare(a, b));
    assert_eq!(sorted, fixture.collation.sorted);
    let mut comparisons = fixture.collation.comparisons.iter();
    for a in strings {
        for b in strings {
            let expected = match comparisons.next().unwrap() {
                -1 => Ordering::Less,
                0 => Ordering::Equal,
                _ => Ordering::Greater,
            };
            assert_eq!(locale_compare(a, b), expected, "{a:?} against {b:?}");
        }
    }
}

/// The expected `--models` scopes, captured from the reference CLI's
/// `resolveModelScopeFromModels` by `fixtures/model-scope.mjs`.
#[derive(Deserialize)]
struct ScopeFixture {
    source: Source,
    models: Vec<FixtureModel>,
    scopes: Vec<ScopeCase>,
}

#[derive(Deserialize)]
struct ScopeCase {
    patterns: Vec<String>,
    scoped: Vec<ScopedCase>,
    diagnostics: Vec<DiagnosticCase>,
}

#[derive(Deserialize)]
struct ScopedCase {
    model: String,
    thinking: Option<String>,
}

#[derive(Deserialize)]
struct DiagnosticCase {
    r#type: String,
    message: String,
}

#[test]
fn model_scopes_resolve_as_the_reference_resolves_them() {
    let fixture: ScopeFixture =
        serde_json::from_str(include_str!("fixtures/model-scope.json")).unwrap();
    assert_eq!(fixture.source.version, "1.8.0");
    let models = catalog(&fixture.models);
    assert!(fixture.scopes.len() >= 30, "{}", fixture.scopes.len());
    for case in &fixture.scopes {
        let scope = resolve_scope(&case.patterns, &models);
        let found: Vec<(String, Option<PiThinkingLevel>)> = scope
            .models
            .iter()
            .map(|scoped| (name(scoped.model), scoped.thinking))
            .collect();
        let expected: Vec<(String, Option<PiThinkingLevel>)> = case
            .scoped
            .iter()
            .map(|scoped| (scoped.model.clone(), level(&scoped.thinking)))
            .collect();
        assert_eq!(found, expected, "--models {:?}", case.patterns);
        assert!(
            case.diagnostics
                .iter()
                .all(|diagnostic| diagnostic.r#type == "warning")
        );
        let warnings: Vec<&str> = case
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(scope.warnings, warnings, "--models {:?}", case.patterns);
    }
}

#[test]
fn a_models_value_splits_on_commas_and_drops_empty_patterns() {
    assert_eq!(
        parse_scope(" sonnet:high ,,\u{a0}haiku , claude/*"),
        ["sonnet:high", "haiku", "claude/*"]
    );
    assert!(parse_scope(" , ").is_empty());
    assert!(parse_scope("").is_empty());
}
