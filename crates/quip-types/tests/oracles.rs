//! The fuzzy matcher and thinking-level clamp against outputs captured from
//! the upstream 1.8 code. The fixtures' generators sit next to them and name the source
//! files and hashes they ran.

use quip_types::{
    InvalidThinkingLevel, ReasoningLevel, ThinkingLevel,
    fuzzy::{fuzzy_filter, fuzzy_match},
};
use serde::Deserialize;

#[derive(Deserialize)]
struct FuzzyFixture {
    source: Source,
    matches: Vec<MatchCase>,
    filters: Vec<FilterCase>,
}

#[derive(Deserialize)]
struct Source {
    version: String,
}

#[derive(Deserialize)]
struct MatchCase {
    query: String,
    text: String,
    matches: bool,
    bits: String,
}

#[derive(Deserialize)]
struct FilterCase {
    query: String,
    items: Vec<String>,
    expected: Vec<String>,
}

#[test]
fn fuzzy_scores_are_bit_identical_to_the_oracle() {
    let fixture: FuzzyFixture =
        serde_json::from_str(include_str!("fixtures/reference-fuzzy.json")).unwrap();
    assert_eq!(fixture.source.version, "1.8.0");
    assert!(fixture.matches.len() > 40);
    for case in &fixture.matches {
        let found = fuzzy_match(&case.query, &case.text);
        let bits = u64::from_str_radix(&case.bits, 16).unwrap();
        assert_eq!(
            (found.matches, found.score.to_bits()),
            (case.matches, bits),
            "{:?} in {:?}: Quip scored {} where the oracle scored {}",
            case.query,
            case.text,
            found.score,
            f64::from_bits(bits),
        );
    }
}

#[test]
fn fuzzy_filters_keep_the_oracle_order() {
    let fixture: FuzzyFixture =
        serde_json::from_str(include_str!("fixtures/reference-fuzzy.json")).unwrap();
    for case in &fixture.filters {
        let filtered = fuzzy_filter(case.items.clone(), &case.query, |item| item.clone());
        assert_eq!(filtered, case.expected, "query {:?}", case.query);
    }
}

#[derive(Deserialize)]
struct ClampFixture {
    source: Source,
    cases: Vec<ClampCase>,
}

#[derive(Deserialize)]
struct ClampCase {
    levels: Vec<String>,
    requested: String,
    clamped: String,
}

fn reasoning(level: &str) -> ReasoningLevel {
    serde_json::from_value(serde_json::Value::String(level.into())).unwrap()
}

fn clamp_fixture() -> ClampFixture {
    let fixture: ClampFixture =
        serde_json::from_str(include_str!("fixtures/reference-thinking-clamp.json")).unwrap();
    assert_eq!(fixture.source.version, "1.8.0");
    // Every subset of the seven levels, and the model without reasoning.
    assert_eq!(fixture.cases.len(), 7 * ((1 << 7) + 1));
    fixture
}

#[test]
fn thinking_levels_clamp_upward_first_then_downward() {
    let mut checked = 0;
    for case in &clamp_fixture().cases {
        let Some(offered) = case
            .levels
            .iter()
            .map(|level| ThinkingLevel::parse(level).unwrap().reasoning())
            .collect::<Option<Vec<ReasoningLevel>>>()
        else {
            // Quip's levels never include minimal, medium or max.
            continue;
        };
        let requested = ThinkingLevel::parse(&case.requested).unwrap();
        // The oracle answers "off" for a model with no levels at all; such a Quip
        // model has no thinking setting.
        let expected = Some(reasoning(&case.clamped)).filter(|level| offered.contains(level));
        assert_eq!(
            requested.clamp(&offered),
            expected,
            "{} over {:?}",
            case.requested,
            case.levels
        );
        checked += 1;
    }
    // Every subset of Quip's four levels, and the model without reasoning.
    assert_eq!(checked, 7 * ((1 << 4) + 1));
}

/// An external model's efforts can be any of the seven levels, so the clamp over
/// arbitrary settings is checked against every subset.
#[test]
fn settings_named_by_thinking_levels_clamp_like_the_levels() {
    for case in &clamp_fixture().cases {
        // Settings that stand for no thinking level are skipped wherever they sit.
        let offered: Vec<(&str, Option<ThinkingLevel>)> = case
            .levels
            .iter()
            .flat_map(|level| {
                [
                    ("unnamed", None),
                    (level.as_str(), Some(ThinkingLevel::parse(level).unwrap())),
                ]
            })
            .collect();
        let requested = ThinkingLevel::parse(&case.requested).unwrap();
        let expected = (!case.levels.is_empty()).then_some(case.clamped.as_str());
        assert_eq!(
            requested
                .clamp_by(&offered, |setting| setting.1)
                .map(|setting| setting.0),
            expected,
            "{} over {:?}",
            case.requested,
            case.levels
        );
    }
    // The first setting for the chosen level wins.
    let duplicated = [
        ("first", ThinkingLevel::Low),
        ("second", ThinkingLevel::Low),
    ];
    assert_eq!(
        ThinkingLevel::Off.clamp_by(&duplicated, |setting| Some(setting.1)),
        Some(&duplicated[0])
    );
    assert_eq!(
        ThinkingLevel::High.clamp_by(&[ReasoningLevel::Low], |_| None),
        None
    );
}

#[test]
fn thinking_levels_parse_only_exact_spellings() {
    for level in ThinkingLevel::ALL {
        assert_eq!(ThinkingLevel::parse(level.as_str()), Some(level));
        assert_eq!(level.as_str().parse(), Ok(level));
        assert_eq!(level.to_string(), level.as_str());
    }
    for invalid in ["HIGH", "High", " high", "medium-high", "", "none"] {
        assert_eq!(ThinkingLevel::parse(invalid), None);
    }
    assert_eq!(
        "bogus".parse::<ThinkingLevel>().unwrap_err().to_string(),
        r#"Invalid thinking level "bogus". Valid values: off, minimal, low, medium, high, xhigh, max"#
    );
    assert_eq!(
        "x".parse::<ThinkingLevel>(),
        Err(InvalidThinkingLevel("x".into()))
    );
    for level in [
        ReasoningLevel::Off,
        ReasoningLevel::Low,
        ReasoningLevel::High,
        ReasoningLevel::Xhigh,
    ] {
        assert_eq!(ThinkingLevel::from(level).reasoning(), Some(level));
    }
}
