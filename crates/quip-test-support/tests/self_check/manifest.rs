//! The base features must stay usable from the terminal client, whose normal,
//! build and development trees may not contain the store, agent, model or
//! tool crates (the TUI boundary check in `.github/workflows/checks.yml`).

const MANIFEST: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));

/// Quip crates that the base features may depend on.
const BASE_QUIP_DEPENDENCIES: &[&str] = &["quip-types"];

#[derive(Debug)]
struct Dependency {
    section: String,
    name: String,
    optional: bool,
}

/// Reads the dependency tables of this package's manifest. The manifest keeps
/// one dependency per line; anything else in a dependency table fails loudly
/// instead of being skipped.
fn dependencies() -> (Vec<Dependency>, Vec<String>) {
    let mut section = String::new();
    let mut dependencies = Vec::new();
    let mut default_features = Vec::new();
    for line in MANIFEST.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_owned();
            continue;
        }
        let in_dependencies = section.ends_with("dependencies]");
        if section == "[features]" && line.starts_with("default") {
            let (_, value) = line.split_once('=').expect("default feature list");
            default_features = value
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split(',')
                .map(|feature| feature.trim().trim_matches('"').to_owned())
                .filter(|feature| !feature.is_empty())
                .collect();
        }
        if !in_dependencies {
            continue;
        }
        let name: String = line
            .chars()
            .take_while(|character| character.is_ascii_alphanumeric() || "-_".contains(*character))
            .collect();
        let rest = &line[name.len()..];
        assert!(
            !name.is_empty() && (rest.starts_with(" =") || rest.starts_with(".workspace")),
            "unrecognized dependency line in {section}: {line:?}"
        );
        dependencies.push(Dependency {
            section: section.clone(),
            name,
            optional: line.contains("optional = true"),
        });
    }
    (dependencies, default_features)
}

#[test]
fn base_features_depend_on_no_quip_crate_beyond_quip_types() {
    let (dependencies, default_features) = dependencies();
    assert!(
        default_features.is_empty(),
        "the default feature set must stay empty: {default_features:?}"
    );
    assert!(
        dependencies
            .iter()
            .any(|dependency| dependency.section == "[dependencies]"),
        "no normal dependencies were read; the manifest parser is out of date"
    );
    for dependency in &dependencies {
        let normal = !dependency.section.contains("dev-dependencies");
        if normal && !dependency.optional && dependency.name.starts_with("quip-") {
            assert!(
                BASE_QUIP_DEPENDENCIES.contains(&dependency.name.as_str()),
                "base features must not depend on {} ({})",
                dependency.name,
                dependency.section
            );
        }
        assert!(
            !dependency.section.contains("build-dependencies")
                || !dependency.name.starts_with("quip-"),
            "build dependencies must not include {}",
            dependency.name
        );
    }
}
