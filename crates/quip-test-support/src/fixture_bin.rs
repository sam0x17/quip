//! Binaries of workspace packages, built on demand for tests in other
//! packages.
//!
//! Cargo provides `CARGO_BIN_EXE_<name>` only to the defining package's own
//! integration tests. Other packages call [`fixture_bin`], which builds the
//! binary once per test process with
//! `cargo build --offline --locked -p <package> --bin <name>` into
//! `<target>/quip-test-fixtures`. That separate target directory avoids the
//! lock the outer build holds on its own.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

/// The directory under the target directory that holds fixture builds.
pub const FIXTURE_TARGET: &str = "quip-test-fixtures";

/// The variable that names a prebuilt copy of binary `name` instead:
/// `QUIP_TEST_BIN_<NAME>`, upper case with `-` replaced by `_`.
pub fn override_variable(name: &str) -> String {
    format!(
        "QUIP_TEST_BIN_{}",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// The path of binary `name` from workspace package `package`, built on first
/// use. Panics if the build fails or the binary is missing.
pub fn fixture_bin(package: &str, name: &str) -> PathBuf {
    static BUILT: Mutex<BTreeMap<(String, String), PathBuf>> = Mutex::new(BTreeMap::new());
    let mut built = BUILT.lock().unwrap_or_else(|error| error.into_inner());
    let key = (package.to_owned(), name.to_owned());
    if let Some(path) = built.get(&key) {
        return path.clone();
    }
    let path = match env::var_os(override_variable(name)) {
        Some(path) => PathBuf::from(path),
        None => build(package, name),
    };
    let path = fs::canonicalize(&path)
        .unwrap_or_else(|error| panic!("fixture binary {path:?} is missing: {error}"));
    built.insert(key, path.clone());
    path
}

/// Shared by the extension host and RPC suites. Keep the original
/// override usable for existing builds of the example.
pub fn hello_extension() -> PathBuf {
    env::var_os("QUIP_TEST_HELLO_EXTENSION")
        .map(PathBuf::from)
        .unwrap_or_else(|| fixture_bin("quip-hello-extension", "quip-hello-extension"))
}

fn workspace() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::canonicalize(&root).unwrap_or(root)
}

/// The fixture target directory: under `CARGO_TARGET_DIR` when it is set
/// (relative to the workspace when relative), otherwise under the
/// workspace's `target`.
pub fn fixture_target() -> PathBuf {
    let workspace = workspace();
    env::var_os("CARGO_TARGET_DIR")
        .filter(|directory| !directory.is_empty())
        .map(|directory| workspace.join(directory))
        .unwrap_or_else(|| workspace.join("target"))
        .join(FIXTURE_TARGET)
}

fn build(package: &str, name: &str) -> PathBuf {
    let target = fixture_target();
    let cargo = env::var_os("CARGO")
        .or_else(|| option_env!("CARGO").map(Into::into))
        .unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(workspace())
        .args([
            "build",
            "--quiet",
            "--offline",
            "--locked",
            "-p",
            package,
            "--bin",
            name,
        ])
        .arg("--target-dir")
        .arg(&target)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("cannot run cargo to build {name}: {error}"));
    assert!(
        status.success(),
        "building fixture binary {name} from {package} failed ({status}): {command:?}"
    );
    target.join("debug").join(name)
}
