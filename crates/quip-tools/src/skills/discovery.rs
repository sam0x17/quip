use super::{
    DiscoveryLimits, SkillCatalog, SkillDescriptor, SkillDiagnostic, SkillError, SkillPaths,
    SkillSettings, SkillSource, files, plugins,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

/// Extra paths take precedence, then Codex, Claude, installed Claude plugins,
/// and last the skills shipped with Quip. Duplicate names and aliases keep
/// their first entry. Results are deterministic for a stable directory tree
/// and settings snapshot.
pub fn discover(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
) -> Result<SkillCatalog, SkillError> {
    discover_with_cancellation(paths, settings, limits, &AtomicBool::new(false))
}

/// Cancellation is observed between filesystem operations. An OS filesystem
/// call itself may block; callers that need a responsive async control plane
/// should run discovery in a bounded owned worker and cancel when detached.
pub fn discover_with_cancellation(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    cancellation: &AtomicBool,
) -> Result<SkillCatalog, SkillError> {
    super::check_cancelled(cancellation)?;
    limits.validate()?;
    if !paths.home.is_absolute() || !paths.codex.is_absolute() || !paths.claude.is_absolute() {
        return Err(SkillError::Configuration(
            "skill home and config paths must be absolute",
        ));
    }
    let catalog = SkillCatalog {
        skills: Vec::new(),
        diagnostics: Vec::new(),
        omitted_diagnostics: 0,
        paths: paths.clone(),
        limits: limits.clone(),
    };
    if !settings.enabled {
        return Ok(catalog);
    }
    if settings.additional_dirs.len() > limits.max_roots
        || settings.disabled_skills.len() > limits.max_skills
    {
        return Err(SkillError::Configuration(
            "too many configured skill paths or disabled names",
        ));
    }
    let mut walker = Walker {
        catalog,
        settings,
        limits,
        directories: BTreeMap::new(),
        files: BTreeSet::new(),
        names: BTreeMap::new(),
        entries: 0,
        path_bytes: 0,
        index_bytes: 2, // JSON array brackets, even for an empty catalog.
        exhausted: false,
        cancellation,
    };
    let mut roots: Vec<(PathBuf, SkillSource, Option<PathBuf>)> = Vec::new();
    for path in &settings.additional_dirs {
        super::check_cancelled(cancellation)?;
        let path = if path == Path::new("~") {
            paths.home.clone()
        } else if let Ok(relative) = path.strip_prefix("~") {
            paths.home.join(relative)
        } else {
            path.clone()
        };
        if !path.is_absolute() {
            return Err(SkillError::Configuration(
                "extra skill paths must be absolute or start with ~/",
            ));
        }
        roots.push((path, SkillSource::Additional, None));
    }
    if settings.codex {
        roots.push((paths.codex.join("skills"), SkillSource::Codex, None));
    }
    if settings.claude {
        roots.push((paths.claude.join("skills"), SkillSource::Claude, None));
    }
    if settings.claude && settings.claude_plugins {
        match plugins::plugin_roots_with_cancellation(paths, limits, cancellation) {
            Ok(plugins) => {
                for plugin in plugins {
                    roots.push((
                        plugin.path.clone(),
                        SkillSource::ClaudePlugin {
                            plugin: plugin.plugin,
                        },
                        Some(plugin.path),
                    ));
                }
            }
            Err(SkillError::Cancelled) => return Err(SkillError::Cancelled),
            Err(error) => walker.warn(&paths.claude.join("plugins"), error.to_string()),
        }
    }
    if settings.builtin
        && let Some(root) = &paths.builtin
    {
        if !root.is_absolute() {
            return Err(SkillError::Configuration(
                "the built-in skill root must be absolute",
            ));
        }
        roots.push((root.clone(), SkillSource::Builtin, None));
    }
    if roots.len() > limits.max_roots {
        return Err(SkillError::Configuration("too many total skill roots"));
    }
    for (path, source, plugin_root) in roots {
        super::check_cancelled(cancellation)?;
        if walker.exhausted {
            break;
        }
        walker.visit(&path, &source, plugin_root.as_deref(), 0);
    }
    super::check_cancelled(cancellation)?;
    Ok(walker.catalog)
}

struct Walker<'a> {
    catalog: SkillCatalog,
    settings: &'a SkillSettings,
    limits: &'a DiscoveryLimits,
    directories: BTreeMap<(u64, u64), usize>,
    files: BTreeSet<(u64, u64)>,
    names: BTreeMap<String, PathBuf>,
    entries: usize,
    path_bytes: usize,
    index_bytes: usize,
    exhausted: bool,
    cancellation: &'a AtomicBool,
}

impl Walker<'_> {
    fn warn(&mut self, path: &Path, message: impl Into<String>) {
        if self.catalog.diagnostics.len() < self.limits.max_diagnostics {
            self.catalog.diagnostics.push(SkillDiagnostic {
                path: path.to_owned(),
                message: message.into(),
            });
        } else {
            self.catalog.omitted_diagnostics = self.catalog.omitted_diagnostics.saturating_add(1);
        }
    }

    fn exhaust(&mut self, path: &Path, message: &'static str) {
        self.exhausted = true;
        self.warn(path, message);
    }

    fn charge_path(&mut self, path: &Path) -> bool {
        let size = path.as_os_str().as_bytes().len();
        if size > self.limits.max_path_bytes.saturating_sub(self.path_bytes) {
            self.exhaust(path, "skill traversal path-byte limit reached");
            return false;
        }
        self.path_bytes += size;
        true
    }

    fn visit(
        &mut self,
        path: &Path,
        source: &SkillSource,
        plugin_root: Option<&Path>,
        depth: usize,
    ) {
        if self.exhausted || super::check_cancelled(self.cancellation).is_err() {
            return;
        }
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.warn(path, SkillError::from(error).to_string());
                return;
            }
        };
        if super::check_cancelled(self.cancellation).is_err() {
            return;
        }
        if meta.is_file() {
            if path.file_name().is_some_and(|name| name == "SKILL.md") {
                self.add(path, source, plugin_root);
            }
            return;
        }
        if !meta.is_dir() {
            return;
        }
        let identity = (meta.dev(), meta.ino());
        let seen_depth = self.directories.get(&identity);
        if seen_depth.is_some_and(|seen| *seen <= depth) {
            return;
        }
        if seen_depth.is_none() && self.directories.len() >= self.limits.max_directories {
            self.exhaust(path, "skill directory limit reached");
            return;
        }
        if !self.charge_path(path) {
            return;
        }
        // A deeper symlink route must not suppress a later shallower route that
        // can reach more descendants within the depth budget. Recursive cycles
        // always arrive deeper and are skipped by the comparison above.
        self.directories.insert(identity, depth);
        let skill = path.join("SKILL.md");
        match fs::symlink_metadata(&skill) {
            Ok(_) => {
                self.add(&skill, source, plugin_root);
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                self.warn(&skill, SkillError::from(error).to_string());
                return;
            }
        }
        if depth >= self.limits.max_depth {
            self.warn(path, "skill discovery depth limit reached");
            return;
        }
        let children = match fs::read_dir(path) {
            Ok(children) => children,
            Err(error) => {
                self.warn(path, SkillError::from(error).to_string());
                return;
            }
        };
        let mut paths = Vec::new();
        for entry in children {
            if super::check_cancelled(self.cancellation).is_err() {
                return;
            }
            if self.entries >= self.limits.max_entries {
                // Discard this directory's partial unsorted listing. Processing
                // it would make truncation depend on filesystem enumeration order.
                self.exhaust(path, "skill directory-entry limit reached");
                return;
            }
            self.entries += 1;
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    if !self.charge_path(&path) {
                        return;
                    }
                    paths.push(path);
                }
                Err(error) => self.warn(path, SkillError::from(error).to_string()),
            }
        }
        paths.sort();
        for path in paths {
            if self.exhausted || super::check_cancelled(self.cancellation).is_err() {
                break;
            }
            let name = path.file_name().unwrap_or_default().as_bytes();
            if (name.starts_with(b".") && name != b".system")
                || matches!(name, b"node_modules" | b"target" | b"venv" | b"__pycache__")
            {
                continue;
            }
            self.visit(&path, source, plugin_root, depth + 1);
        }
    }

    fn add(&mut self, origin: &Path, source: &SkillSource, plugin_root: Option<&Path>) {
        if super::check_cancelled(self.cancellation).is_err() {
            return;
        }
        if self.catalog.skills.len() >= self.limits.max_skills {
            self.exhaust(origin, "skill count limit reached");
            return;
        }
        match self.read(origin, source, plugin_root) {
            Ok(()) => {}
            Err(SkillError::Cancelled) => {}
            Err(error) => self.warn(origin, error.to_string()),
        }
    }

    fn read(
        &mut self,
        origin: &Path,
        source: &SkillSource,
        plugin_root: Option<&Path>,
    ) -> Result<(), SkillError> {
        super::check_cancelled(self.cancellation)?;
        let path = fs::canonicalize(origin)?;
        if !self.charge_path(&path) {
            return Ok(());
        }
        // Serialized paths must be lossless, never a replacement-character alias.
        if path.to_str().is_none() {
            return Err(SkillError::Invalid("skill source path must be UTF-8"));
        }
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(SkillError::Invalid("skill source must be a regular file"));
        }
        let identity = (meta.dev(), meta.ino());
        if !self.files.insert(identity) {
            return Ok(());
        }
        let (metadata, fingerprint, header_digest) =
            files::inspect(&path, self.limits.max_frontmatter_bytes)?;
        super::check_cancelled(self.cancellation)?;
        if fs::canonicalize(origin)? != path
            || files::Fingerprint::new(&fs::metadata(&path)?) != fingerprint
        {
            return Err(SkillError::Changed);
        }
        if self.settings.disabled_skills.contains(&metadata.name) {
            return Ok(());
        }
        if self.names.contains_key(&metadata.name) {
            // Shadowing a built-in skill is the intended way to replace it.
            if *source != SkillSource::Builtin {
                self.warn(
                    origin,
                    "duplicate skill name; the earlier source takes precedence",
                );
            }
            return Ok(());
        }
        let descriptor = SkillDescriptor {
            name: metadata.name,
            description: metadata.description,
            disable_model_invocation: metadata.disable_model_invocation,
            path,
            source: source.clone(),
            origin: origin.to_owned(),
            plugin_root: plugin_root.map(Path::to_owned),
            fingerprint,
            header_digest,
        };
        let separator = usize::from(!self.catalog.skills.is_empty());
        let available = self
            .limits
            .max_index_bytes
            .saturating_sub(self.index_bytes)
            .saturating_sub(separator);
        let Some(bytes) = json_size(&descriptor, available) else {
            self.exhaust(origin, "skill metadata index byte limit reached");
            return Ok(());
        };
        self.index_bytes += bytes + separator;
        self.names
            .insert(descriptor.name.clone(), descriptor.path.clone());
        self.catalog.skills.push(descriptor);
        Ok(())
    }
}

fn json_size(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes) {
                return Err(std::io::Error::other("skill index limit"));
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.bytes)
}
