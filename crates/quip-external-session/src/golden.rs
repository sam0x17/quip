//! Golden files for the writers' tests, under `tests/golden/`. Set
//! `QUIP_UPDATE_GOLDENS=1` to rewrite them from the current output.

use std::path::PathBuf;

pub(crate) fn check(name: &str, bytes: &[u8]) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("QUIP_UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let expected = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run with QUIP_UPDATE_GOLDENS=1",
            path.display()
        )
    });
    assert_eq!(
        String::from_utf8_lossy(bytes),
        String::from_utf8_lossy(&expected),
        "{} differs; run with QUIP_UPDATE_GOLDENS=1 and review the diff",
        path.display()
    );
}
