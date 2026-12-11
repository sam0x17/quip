//! The base features must stay usable from the terminal client, whose normal,
//! build and development trees may not contain the store, agent, model or
//! tool crates (the TUI boundary check in `.github/workflows/checks.yml`).

use serde_json::Value;
use std::{env, process::Command};

/// Quip crates that the base features may depend on.
const BASE_QUIP_DEPENDENCIES: &[&str] = &["quip-types"];

/// This package as Cargo reads its manifest. Cargo resolves every way of
/// declaring a dependency (inline, dotted and target tables, renames), so
/// none of them can slip past the check.
fn package() -> Value {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
            concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        ])
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("cargo metadata JSON");
    metadata["packages"]
        .as_array()
        .expect("metadata packages")
        .iter()
        .find(|package| package["name"] == env!("CARGO_PKG_NAME"))
        .cloned()
        .expect("this package in the workspace metadata")
}

#[test]
fn base_features_depend_on_no_quip_crate_beyond_quip_types() {
    let package = package();
    let default = &package["features"]["default"];
    assert!(
        default.as_array().is_none_or(Vec::is_empty),
        "the default feature set must stay empty: {default}"
    );
    let dependencies = package["dependencies"]
        .as_array()
        .expect("package dependencies");
    assert!(
        dependencies
            .iter()
            .any(|dependency| dependency["kind"].is_null()),
        "no normal dependencies were read: {dependencies:?}"
    );
    for dependency in dependencies {
        let name = dependency["name"].as_str().expect("dependency name");
        if !name.starts_with("quip-") {
            continue;
        }
        match dependency["kind"].as_str() {
            Some("dev") => {}
            Some("build") => panic!("build dependencies must not include {name}: {dependency}"),
            None => assert!(
                dependency["optional"] == true || BASE_QUIP_DEPENDENCIES.contains(&name),
                "base features must not depend on {name}: {dependency}"
            ),
            Some(kind) => panic!("unknown dependency kind {kind:?}: {dependency}"),
        }
    }
}
