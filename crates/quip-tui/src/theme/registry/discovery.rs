//! Discovery for saved theme paths and the automatic theme directories.
//! Explicit flags and lookup by filename have their own shallow directory scan.

use super::{LABEL_USER, MAX_DIRECTORY_FILES, file, identity, js_trim};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

/// Filters select from files discovered by plain paths. An automatic theme
/// only sees the overrides. An exact removal always wins.
pub(super) struct Filters {
    include: Option<Gitignore>,
    exclude: Gitignore,
    enable: HashSet<PathBuf>,
    disable: HashSet<PathBuf>,
}

impl Filters {
    pub(super) fn split(settings: &[PathBuf]) -> (Self, Vec<&Path>) {
        let mut roots = Vec::new();
        let mut include = None;
        let mut exclude = GitignoreBuilder::new(".");
        let mut enable = HashSet::new();
        let mut disable = HashSet::new();
        for path in settings {
            let Some(text) = path.to_str().map(js_trim) else {
                roots.push(path.as_path());
                continue;
            };
            if let Some(exact) = text.strip_prefix(['+', '-']) {
                let exact = exact
                    .strip_prefix("./")
                    .or_else(|| exact.strip_prefix(".\\"))
                    .unwrap_or(exact);
                let set = if text.starts_with('+') {
                    &mut enable
                } else {
                    &mut disable
                };
                set.insert(PathBuf::from(exact));
            } else if let Some(pattern) = text.strip_prefix('!') {
                let _ = exclude.add_line(None, &format!("/{pattern}"));
            } else if text.contains(['*', '?']) {
                // Anchor each glob to the full candidate. Basenames are
                // matched separately, as are relative and absolute paths.
                let builder = include.get_or_insert_with(|| GitignoreBuilder::new("."));
                let _ = builder.add_line(None, &format!("/{text}"));
            } else {
                roots.push(path.as_path());
            }
        }
        let build =
            |builder: GitignoreBuilder| builder.build().unwrap_or_else(|_| Gitignore::empty());
        (
            Self {
                include: include.map(build),
                exclude: build(exclude),
                enable,
                disable,
            },
            roots,
        )
    }

    pub(super) fn enabled(&self, path: &Path, config: &Path, label: Option<&str>) -> bool {
        // Compare the spelling used for discovery, even for symlinks or a
        // compatible theme directory outside the config directory.
        let mut relative = PathBuf::new();
        for ancestor in config.ancestors() {
            if let Ok(suffix) = path.strip_prefix(ancestor) {
                relative.push(suffix);
                break;
            }
            relative.push("..");
        }
        let exact = |paths: &HashSet<PathBuf>| paths.contains(path) || paths.contains(&relative);
        let matches = |rules: &Gitignore| {
            rules.matched(&relative, false).is_ignore()
                || rules.matched(path, false).is_ignore()
                || path
                    .file_name()
                    .is_some_and(|name| rules.matched(Path::new(name), false).is_ignore())
        };
        !exact(&self.disable)
            && (exact(&self.enable)
                || ((label != Some(LABEL_USER) || self.include.as_ref().is_none_or(matches))
                    && !matches(&self.exclude)))
    }
}

const MAX_DEPTH: usize = 32;
const MAX_ENTRIES: usize = 4096;

/// Read regular ignore files in priority order with a shared byte limit.
pub(super) fn ignores(dir: &Path, remaining: &mut u64) -> Gitignore {
    let mut builder = GitignoreBuilder::new(dir);
    for name in [".gitignore", ".ignore", ".fdignore"] {
        let path = dir.join(name);
        if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= *remaining) {
            continue;
        }
        let Ok(bytes) = file::read(&path) else {
            continue;
        };
        *remaining = remaining.saturating_sub(bytes.len() as u64);
        for line in String::from_utf8_lossy(&bytes).lines() {
            let _ = builder.add_line(None, line);
        }
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Bound the whole walk from one configured root, including trees with
/// many directories but few themes. Keep the first spelling of aliases for
/// the registry's precedence and filter checks.
struct Walk {
    entries_left: usize,
    rules_left: u64,
    ancestors: Vec<(PathBuf, Gitignore)>,
    files: Vec<PathBuf>,
}

pub(super) fn configured(dir: &Path) -> Vec<PathBuf> {
    let mut walk = Walk {
        entries_left: MAX_ENTRIES,
        rules_left: file::MAX_FILE_BYTES,
        ancestors: Vec::new(),
        files: Vec::new(),
    };
    walk.visit(dir);
    walk.files
}

impl Walk {
    fn visit(&mut self, dir: &Path) {
        if self.ancestors.len() >= MAX_DEPTH || self.entries_left == 0 {
            return;
        }
        let key = identity(dir);
        if self.ancestors.iter().any(|(ancestor, _)| *ancestor == key) {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        // Skip oversized directories as a unit. Picking the first entries
        // returned by the filesystem would make collisions unpredictable.
        let mut names = Vec::new();
        for entry in entries {
            if self.entries_left == 0 {
                return;
            }
            self.entries_left -= 1;
            if let Ok(entry) = entry {
                let name = entry.file_name();
                if !name.as_encoded_bytes().starts_with(b".") && name != "node_modules" {
                    names.push(name);
                }
            }
        }
        names.sort();
        self.ancestors
            .push((key, ignores(dir, &mut self.rules_left)));
        for name in names {
            if self.files.len() == MAX_DIRECTORY_FILES {
                break;
            }
            let path = dir.join(name);
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let ignored = self
                .ancestors
                .iter()
                .rev()
                .map(|(_, rules)| rules.matched(&path, meta.is_dir()))
                .find(|matched| !matched.is_none())
                .is_some_and(|matched| matched.is_ignore());
            if ignored {
                continue;
            }
            if meta.is_dir() {
                self.visit(&path);
            } else if meta.is_file() && path.extension().is_some_and(|ext| ext == "json") {
                self.files.push(path);
            }
        }
        self.ancestors.pop();
    }
}
