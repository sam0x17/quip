//! The `.gitignore`, `.ignore` and `.fdignore` rules that Pi 1.8.0 applies
//! while it collects a skill root (`addIgnoreRules` and
//! `prefixIgnorePattern` in `dist/core/package-manager.js`).

use super::{SkillError, files};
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

/// The rules a walk of one root has read so far. As in Pi, the rules of each
/// directory the walk enters stay for the rest of the walk, each prefixed
/// with that directory's path relative to the root, and they match without
/// regard to case, as Pi's `ignore` package does by default.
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
    /// skipped with a warning. `Err` names a file whose rules could not be
    /// read: one that could not be opened, is over 64 KiB, or would pass the
    /// walk's 4096 patterns. The caller then leaves the directory out rather
    /// than collect what its rules may hide.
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

    /// Whether the rules hide `path`, which lies below the root.
    pub fn ignores(&self, path: &Path, is_dir: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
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
/// is no such file or it is not a regular file, which Pi passes over.
fn read(path: &Path) -> Result<Option<String>, String> {
    let file = match files::open(path) {
        Ok(file) => file,
        Err(SkillError::Io(std::io::ErrorKind::NotFound)) | Err(SkillError::Invalid(_)) => {
            return Ok(None);
        }
        Err(error) => return Err(error.to_string()),
    };
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_IGNORE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| SkillError::from(error).to_string())?;
    if bytes.len() > MAX_IGNORE_FILE_BYTES {
        return Err("skill ignore file exceeds its byte limit".into());
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Pi's `prefixIgnorePattern`: `None` for a blank line or a comment, and
/// otherwise the line with its negation kept in front, a leading slash
/// dropped and `prefix` put before the rest. As in Pi, a leading `\!` loses
/// its backslash, and blank and comment lines are judged after JavaScript's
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

    // Each expectation is what Pi 1.8.0's `prefixIgnorePattern` returns.
    #[test]
    fn patterns_are_prefixed_as_pi_prefixes_them() {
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
