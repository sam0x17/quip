//! The `.gitignore`, `.ignore` and `.fdignore` rules that apply while a skill
//! root is collected, as version 1.8.0 of the reference agent applies them
//! (`addIgnoreRules` and `prefixIgnorePattern` in
//! `dist/core/package-manager.js`).

use super::files;
use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];
const MAX_IGNORE_FILE_BYTES: usize = 64 * 1024;
/// Patterns one walk of a root keeps, across all of its ignore files.
const MAX_PATTERNS: usize = 4096;

/// The rules a walk of one root has read so far. The rules of each directory
/// the walk enters stay for the rest of the walk, each prefixed with that
/// directory's path relative to the root, and they match without regard to
/// case, as the `ignore` package does by default.
pub(super) struct IgnoreRules {
    root: PathBuf,
    /// One matcher per directory whose files held patterns, in the order the
    /// walk read them. A later pattern decides over an earlier one.
    layers: Vec<Gitignore>,
    patterns: usize,
}

impl IgnoreRules {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            layers: Vec::new(),
            patterns: 0,
        }
    }

    /// Adds the rules in `directory`'s ignore files. An invalid pattern is
    /// skipped with a warning, and a file that cannot be read adds no rules.
    /// `Err` names a file whose rules could not all be kept: one
    /// over 64 KiB, or one that would pass the walk's 4096 patterns. The
    /// caller then leaves the directory out rather than collect what its
    /// rules may hide.
    pub fn enter(
        &mut self,
        directory: &Path,
        warn: &mut dyn FnMut(&Path, String),
    ) -> Result<(), (PathBuf, String)> {
        let prefix = match directory.strip_prefix(&self.root) {
            Ok(relative) if relative.as_os_str().is_empty() => String::new(),
            Ok(relative) => format!("{}/", relative.to_string_lossy()),
            Err(_) => return Ok(()),
        };
        let mut builder = GitignoreBuilder::new(&self.root);
        builder.case_insensitive(true).ok();
        builder.allow_unclosed_class(true);
        let mut added = 0usize;
        for name in IGNORE_FILE_NAMES {
            let path = directory.join(name);
            let Some(text) = read(&path).map_err(|message| (path.clone(), message))? else {
                continue;
            };
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            for line in text.lines() {
                let Some(pattern) = prefix_pattern(line, &prefix) else {
                    continue;
                };
                if self.patterns + added >= MAX_PATTERNS {
                    return Err((path, "skill ignore pattern limit reached".into()));
                }
                match builder.add_line(None, &pattern) {
                    Ok(_) => added += 1,
                    Err(_) => warn(&path, "invalid skill ignore pattern skipped".into()),
                }
            }
        }
        if added == 0 {
            return Ok(());
        }
        let layer = builder.build().map_err(|_| {
            (
                directory.to_owned(),
                "skill ignore rules could not be built".to_owned(),
            )
        })?;
        self.patterns += added;
        self.layers.push(layer);
        Ok(())
    }

    /// Whether the rules hide `path`, which lies below the root, leaving
    /// aside its parent directories, which `hides` tests.
    pub fn ignores(&self, path: &Path, is_dir: bool) -> bool {
        path.strip_prefix(&self.root)
            .is_ok_and(|relative| self.matched(relative, is_dir))
    }

    /// Whether the rules hide `directory` or a directory between it and the
    /// root, and so everything in it. The `ignore` package tests each of a
    /// path's parent directories before the path, with the rules it holds then, so
    /// a rule from a directory's own ignore files, such as `/`, which
    /// becomes the directory's path, hides all of its contents.
    pub fn hides(&self, directory: &Path) -> bool {
        directory.strip_prefix(&self.root).is_ok_and(|relative| {
            relative
                .ancestors()
                .filter(|path| !path.as_os_str().is_empty())
                .any(|path| self.matched(path, true))
        })
    }

    /// The last rule that matches `relative` decides.
    fn matched(&self, relative: &Path, is_dir: bool) -> bool {
        for layer in self.layers.iter().rev() {
            match layer.matched(relative, is_dir) {
                Match::None => {}
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
            }
        }
        false
    }
}

/// An ignore file's text, as Node's UTF-8 decoder reads it. `None` when there
/// is no such file, it is not a regular file or it cannot be read, all of
/// which `addIgnoreRules` passes over without a diagnostic.
fn read(path: &Path) -> Result<Option<String>, String> {
    let Ok(file) = files::open(path) else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    if (&file)
        .take(MAX_IGNORE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(None);
    }
    if bytes.len() > MAX_IGNORE_FILE_BYTES {
        return Err("skill ignore file exceeds its byte limit".into());
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// `prefixIgnorePattern`: `None` for a blank line or a comment, and
/// otherwise the line with its negation kept in front, a leading slash
/// dropped and `prefix` put before the rest. A leading `\!` loses its
/// backslash, and blank and comment lines are judged after JavaScript's
/// `trim`, while the pattern keeps the untrimmed line.
fn prefix_pattern(line: &str, prefix: &str) -> Option<String> {
    let trimmed = line.trim_matches(crate::js_whitespace);
    if trimmed.is_empty() || (trimmed.starts_with('#') && !trimmed.starts_with("\\#")) {
        return None;
    }
    let (negated, pattern) = match line.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (
            false,
            line.strip_prefix('\\')
                .filter(|rest| rest.starts_with('!'))
                .unwrap_or(line),
        ),
    };
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let prefixed = format!("{prefix}{pattern}");
    Some(if negated {
        format!("!{prefixed}")
    } else {
        prefixed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each expectation is what the reference agent 1.8.0's
    // `prefixIgnorePattern` returns.
    #[test]
    fn patterns_are_prefixed_as_the_reference_prefixes_them() {
        let cases = [
            ("", "sub/", None),
            ("   ", "sub/", None),
            ("# note", "sub/", None),
            ("  # note", "sub/", None),
            ("\\#literal", "sub/", Some("sub/\\#literal")),
            ("draft.md", "", Some("draft.md")),
            ("draft.md", "sub/", Some("sub/draft.md")),
            ("/draft.md", "sub/", Some("sub/draft.md")),
            ("!keep.md", "sub/", Some("!sub/keep.md")),
            ("!/keep.md", "", Some("!keep.md")),
            ("\\!bang.md", "sub/", Some("sub/!bang.md")),
            ("\\!bang.md", "", Some("!bang.md")),
            (" spaced", "", Some(" spaced")),
        ];
        for (line, prefix, expected) in cases {
            assert_eq!(
                prefix_pattern(line, prefix).as_deref(),
                expected,
                "{line:?} with {prefix:?}"
            );
        }
    }
}
