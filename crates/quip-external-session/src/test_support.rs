//! Helpers for the writers' tests.

use std::path::PathBuf;

/// Compares `bytes` with the golden file `tests/golden/<name>`. Set
/// `QUIP_UPDATE_GOLDENS=1` to rewrite it from the current output.
pub(crate) fn golden(name: &str, bytes: &[u8]) {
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

/// SplitMix64: a small seeded generator for the property tests.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    pub(crate) fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Text with the characters JSON has to escape, multi-byte ones, and
    /// backticks, never empty or blank.
    pub(crate) fn text(&mut self) -> String {
        const PIECES: [&str; 12] = [
            "word", " ", "\n", "\"q\"", "\\", "tab\t", "é", "日本", "```", "🙂", "<tag>", "\u{7f}",
        ];
        let mut text = String::from("t");
        for _ in 0..self.below(12) {
            text.push_str(PIECES[self.below(PIECES.len() as u64) as usize]);
        }
        text
    }
}
