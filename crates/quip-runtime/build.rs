//! Record the commit this build comes from for `quip_runtime::build_identity`.
//! The script reads Git's files and never runs `git`. Set `QUIP_BUILD_COMMIT`
//! to name the commit when the source has no `.git` directory.

#[path = "src/build_identity/git_head.rs"]
mod git_head;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/build_identity/git_head.rs");
    println!("cargo:rerun-if-env-changed={}", git_head::OVERRIDE);
    let manifest_dir = std::path::PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR"),
    );
    let override_value = std::env::var(git_head::OVERRIDE).ok();
    let source = git_head::detect(&manifest_dir, override_value.as_deref())
        .unwrap_or_else(|message| panic!("{message}"));
    for path in &source.watched {
        if let Some(path) = path.to_str().filter(|path| !path.contains(['\n', '\r'])) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    println!(
        "cargo:rustc-env=QUIP_RUNTIME_BUILD_COMMIT={}",
        source.commit.unwrap_or_default()
    );
}
