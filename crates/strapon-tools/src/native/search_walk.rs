//! Bounded traversal and ignore-file evaluation for the native search tools.

use super::{
    Budget, Entry, MAX_DEPTH, ToolContext, ToolError, check_cancelled, check_pattern,
    strip_dot_prefix,
};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::{Override, OverrideBuilder},
};
use std::{
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
struct IgnoreLayer {
    kind: u8,
    matcher: Arc<Gitignore>,
}

#[derive(Clone, Default)]
struct Ignores {
    layers: Vec<IgnoreLayer>,
    has_git: bool,
}

/// Control files are read through bounded, nonblocking regular-file handles.
/// Calling GitignoreBuilder::add would reopen them using unbounded line reads.
fn control_file(path: &Path, budget: &mut Budget<'_>) -> Result<Option<Vec<u8>>, ToolError> {
    if !budget.checkpoint()? {
        return Err(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "search time limit reached").into(),
        );
    }
    // Git users commonly select the standard null device to disable a config
    // or exclude file. Treat that exact path as empty without opening a device.
    if path == Path::new("/dev/null") {
        return Ok(Some(Vec::new()));
    }
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(ToolError::Invalid(
            "search configuration must be a regular file".into(),
        ));
    }
    let limit = budget.context.limits.max_file_bytes.min(1024 * 1024);
    let line_limit = budget.context.limits.max_line_bytes.min(64 * 1024);
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut line_bytes = 0usize;
    loop {
        if !budget.checkpoint()? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "search time limit reached",
            )
            .into());
        }
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        budget.control_bytes = budget.control_bytes.saturating_add(count as u64);
        if !budget.input(count)
            || budget.control_bytes > budget.context.limits.max_search_path_bytes as u64
            || bytes.len() as u64 + count as u64 > limit
        {
            return Err(ToolError::Invalid(
                "search configuration exceeds its byte limit".into(),
            ));
        }
        for byte in &buffer[..count] {
            if *byte == b'\n' {
                line_bytes = 0;
            } else {
                line_bytes += 1;
            }
            if line_bytes > line_limit {
                return Err(ToolError::Invalid(
                    "search configuration line exceeds its byte limit".into(),
                ));
            }
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(Some(bytes))
}

fn add_ignore(
    layers: &mut Ignores,
    root: &Path,
    path: &Path,
    kind: u8,
    budget: &mut Budget<'_>,
) -> Result<(), ToolError> {
    let Some(bytes) = control_file(path, budget)? else {
        return Ok(());
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ToolError::Invalid("search ignore file is not UTF-8".into()))?;
    let mut builder = GitignoreBuilder::new(root);
    for (index, line) in text.lines().enumerate() {
        check_cancelled(budget.cancellation)?;
        let line = if index == 0 {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        builder
            .add_line(Some(path.to_owned()), line)
            .map_err(|error| ToolError::Invalid(format!("invalid ignore rule: {error}")))?;
    }
    let matcher = builder
        .build()
        .map_err(|error| ToolError::Invalid(format!("invalid ignore rules: {error}")))?;
    layers.layers.push(IgnoreLayer {
        kind,
        matcher: Arc::new(matcher),
    });
    Ok(())
}

fn environment_path(context: &ToolContext, key: &str) -> Option<PathBuf> {
    context
        .environment
        .iter()
        .find(|(name, value)| name == key && !value.is_empty())
        .map(|(_, value)| PathBuf::from(value))
}

fn global_excludes(root: &Path, budget: &mut Budget<'_>) -> Result<Option<PathBuf>, ToolError> {
    let home = environment_path(budget.context, "HOME");
    let xdg = environment_path(budget.context, "XDG_CONFIG_HOME")
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    let mut configs = Vec::new();
    if let Some(explicit) = environment_path(budget.context, "GIT_CONFIG_GLOBAL") {
        configs.push(explicit);
    } else {
        if let Some(home) = &home {
            configs.push(home.join(".gitconfig"));
        }
        if let Some(xdg) = &xdg {
            configs.push(xdg.join("git/config"));
        }
    }
    let no_system = budget
        .context
        .environment
        .iter()
        .any(|(key, value)| key == "GIT_CONFIG_NOSYSTEM" && value != "0" && !value.is_empty());
    if !no_system {
        configs.push(
            environment_path(budget.context, "GIT_CONFIG_SYSTEM")
                .unwrap_or_else(|| PathBuf::from("/etc/gitconfig")),
        );
    }
    for config in configs {
        let config = if config.is_absolute() {
            config
        } else {
            root.join(config)
        };
        let Some(bytes) = control_file(&config, budget)? else {
            continue;
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ToolError::Invalid("global Git config is not UTF-8".into()))?;
        // Like the baseline's ignore library, only the excludesFile assignment
        // is interpreted. Config include directives are not executed or expanded.
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if !key.trim().eq_ignore_ascii_case("excludesfile") {
                continue;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value);
            if value.is_empty() {
                return Ok(None);
            }
            let path = if value == "~" || value.starts_with("~/") {
                let home = home.as_ref().ok_or_else(|| {
                    ToolError::Invalid("HOME is missing for Git excludesFile expansion".into())
                })?;
                if value == "~" {
                    home.clone()
                } else {
                    home.join(&value[2..])
                }
            } else {
                PathBuf::from(value)
            };
            return Ok(Some(if path.is_absolute() {
                path
            } else {
                root.join(path)
            }));
        }
    }
    Ok(xdg.map(|xdg| xdg.join("git/ignore")))
}

fn git_directory(dir: &Path, budget: &mut Budget<'_>) -> Result<Option<PathBuf>, ToolError> {
    let dot_git = dir.join(".git");
    let metadata = match fs::metadata(&dot_git) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let git = if metadata.is_dir() {
        dot_git
    } else {
        let bytes = control_file(&dot_git, budget)?.unwrap_or_default();
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ToolError::Invalid("Git directory pointer is not UTF-8".into()))?;
        let target = text
            .trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| ToolError::Invalid("invalid Git directory pointer".into()))?
            .trim();
        if target.is_empty() {
            return Err(ToolError::Invalid("empty Git directory pointer".into()));
        }
        let target = Path::new(target);
        if target.is_absolute() {
            target.to_owned()
        } else {
            dir.join(target)
        }
    };
    if let Some(bytes) = control_file(&git.join("commondir"), budget)? {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ToolError::Invalid("Git common-directory pointer is not UTF-8".into()))?;
        let target = Path::new(text.trim());
        return Ok(Some(if target.is_absolute() {
            target.to_owned()
        } else {
            git.join(target)
        }));
    }
    Ok(Some(git))
}

fn extend_ignores(
    mut layers: Ignores,
    dir: &Path,
    require_git: bool,
    custom: &str,
    budget: &mut Budget<'_>,
) -> Result<Ignores, ToolError> {
    if let Some(git) = git_directory(dir, budget)? {
        if require_git {
            layers
                .layers
                .retain(|layer| layer.kind != 1 && layer.kind != 2);
        }
        layers.has_git = true;
        add_ignore(&mut layers, dir, &git.join("info/exclude"), 1, budget)?;
    }
    add_ignore(&mut layers, dir, &dir.join(".gitignore"), 2, budget)?;
    add_ignore(&mut layers, dir, &dir.join(".ignore"), 3, budget)?;
    add_ignore(&mut layers, dir, &dir.join(custom), 4, budget)?;
    Ok(layers)
}

fn ignored(
    path: &Path,
    directory: bool,
    layers: &Ignores,
    overrides: &Override,
    require_git: bool,
) -> bool {
    let override_match = overrides.matched(path, directory);
    if override_match.is_ignore() {
        return true;
    }
    if override_match.is_whitelist() {
        return false;
    }
    for kind in (0..=4).rev() {
        if kind <= 2 && require_git && !layers.has_git {
            continue;
        }
        for layer in layers
            .layers
            .iter()
            .rev()
            .filter(|layer| layer.kind == kind)
        {
            let matched = layer.matcher.matched(path, directory);
            if matched.is_ignore() {
                return true;
            }
            if matched.is_whitelist() {
                return false;
            }
        }
    }
    false
}

struct Traversal<'a> {
    require_git: bool,
    files_only: bool,
    custom: &'a str,
    overrides: Override,
    path_bytes: usize,
    entries: Vec<Entry>,
}

impl Traversal<'_> {
    fn visit(
        &mut self,
        dir: &Path,
        layers: &Ignores,
        depth: usize,
        budget: &mut Budget<'_>,
    ) -> Result<bool, ToolError> {
        let children = match fs::read_dir(dir) {
            Ok(children) => children,
            Err(_) => {
                budget.inaccessible += 1;
                budget.reasons.insert("inaccessible_directory");
                return Ok(true);
            }
        };
        for entry in children {
            if !budget.checkpoint()? || !budget.entry() {
                return Ok(false);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    budget.inaccessible += 1;
                    budget.reasons.insert("inaccessible_entry");
                    continue;
                }
            };
            if entry.file_name() == ".git" {
                continue;
            }
            let kind = entry.file_type()?;
            let path = entry.path();
            if ignored(
                &path,
                kind.is_dir(),
                layers,
                &self.overrides,
                self.require_git,
            ) {
                continue;
            }
            if !self.files_only || kind.is_file() {
                let length = path.as_os_str().as_bytes().len();
                if self.path_bytes.saturating_add(length)
                    > budget.context.limits.max_search_path_bytes
                {
                    budget.reasons.insert("path_byte_limit");
                    return Ok(false);
                }
                self.path_bytes += length;
                self.entries.push(Entry {
                    path: path.clone(),
                    directory: kind.is_dir(),
                });
            }
            if kind.is_dir() {
                if depth >= MAX_DEPTH {
                    budget.reasons.insert("depth_limit");
                } else {
                    let child_layers = extend_ignores(
                        layers.clone(),
                        &path,
                        self.require_git,
                        self.custom,
                        budget,
                    )?;
                    if !self.visit(&path, &child_layers, depth + 1, budget)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

/// Own traversal counts ignored entries too and checks cancellation before each
/// directory entry or configuration read. Candidate sorting is byte-bounded.
pub(super) fn collect_entries(
    root: &Path,
    require_git: bool,
    grep_glob: Option<&str>,
    files_only: bool,
    budget: &mut Budget<'_>,
) -> Result<Vec<Entry>, ToolError> {
    let mut builder = OverrideBuilder::new(root);
    if let Some(glob) = grep_glob {
        check_pattern(glob)?;
        let (negated, pattern) = glob
            .strip_prefix('!')
            .map_or((false, glob), |pattern| (true, pattern));
        let pattern = strip_dot_prefix(pattern);
        let pattern = if negated {
            format!("!{pattern}")
        } else {
            pattern.to_owned()
        };
        builder
            .add(&pattern)
            .map_err(|error| ToolError::Invalid(format!("invalid glob: {error}")))?;
    }
    let overrides = builder
        .build()
        .map_err(|error| ToolError::Invalid(format!("invalid glob: {error}")))?;
    let custom = if files_only { ".rgignore" } else { ".fdignore" };
    let mut layers = Ignores::default();
    if let Some(global) = global_excludes(root, budget)? {
        add_ignore(&mut layers, root, &global, 0, budget)?;
    }
    let mut ancestors: Vec<_> = root.ancestors().take(MAX_DEPTH + 1).collect();
    if ancestors.len() > MAX_DEPTH {
        budget.reasons.insert("ancestor_depth_limit");
        return Ok(Vec::new());
    }
    ancestors.reverse();
    for dir in ancestors {
        layers = extend_ignores(layers, dir, require_git, custom, budget)?;
    }
    let mut traversal = Traversal {
        require_git,
        files_only,
        custom,
        overrides,
        path_bytes: 0,
        entries: Vec::new(),
    };
    traversal.visit(root, &layers, 0, budget)?;
    traversal
        .entries
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(traversal.entries)
}
