use super::{
    DiscoveryLimits, SkillCatalog, SkillCollision, SkillDescriptor, SkillDiagnostic, SkillError,
    SkillPaths, SkillSettings, SkillSource, files, ignores::IgnoreRules, plugins,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
};

/// The diagnostic for project roots that used up their share of the limits.
const PROJECT_LIMIT: &str = "project skill limit reached; later project skills were not loaded";
/// Directories, from the working directory up, whose `.agents/skills` can be
/// project roots.
const MAX_PROJECT_ANCESTORS: usize = 128;
/// How many skill files' worth of bytes, at [`DiscoveryLimits::max_skill_bytes`],
/// one discovery may read to compare a skill with a later copy of the same
/// name: 16 MiB at the default limit. Past it, a copy counts as different and
/// is reported.
const COMPARED_SKILL_FILES: u64 = 8;
/// The deepest a skill directory's files are listed to compare it with a
/// copy's. A deeper directory counts as different.
const MAX_COMPARED_DEPTH: usize = 16;

/// Extra paths take precedence, then the user roots, then Codex, Claude,
/// installed Claude plugins, then the chat's project roots, so a project
/// cannot shadow a user's skill, and last the skills shipped with Quip. With
/// [`SkillPaths::project_first`], for a folder a trust decision trusts, the
/// project roots come first instead, and the rest keep their order.
/// Duplicate names and aliases keep their first entry. A later file with the
/// same name is reported as a collision unless it is a copy of the skill that
/// loaded: the same bytes, from the same plugin, and for a `SKILL.md` a
/// directory with the same files, by name and size. Unless the project roots
/// come first, a project skill that a skill from outside them keeps out is
/// reported even when it is a copy, since trusting the folder would let it
/// replace that skill; one that another project root's copy keeps out is
/// passed over, since trust never changes which of those two loads. Results
/// are deterministic for a stable directory tree and settings snapshot.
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
    discover_with_labels(
        paths,
        settings,
        limits,
        cancellation,
        crate::ResourceLabels::default(),
    )
}

/// Cancellable discovery with session labels for the skill index, loaded
/// skill provenance and diagnostic locations. Loading still revalidates both
/// the original and canonical paths on disk.
pub fn discover_with_labels(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    cancellation: &AtomicBool,
    labels: crate::ResourceLabels,
) -> Result<SkillCatalog, SkillError> {
    discover_selected(paths, settings, limits, cancellation, labels, &[])
}

/// Check the fixed roots without touching the filesystem. Project roots
/// have a separate ancestor and traversal budget.
pub fn validate_launch_roots(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    explicit: &[PathBuf],
) -> Result<(), SkillError> {
    if !settings.enabled || explicit.is_empty() {
        return Ok(());
    }
    if explicit.iter().any(|path| !path.is_absolute()) {
        return Err(SkillError::Configuration(
            "explicit skill paths must be absolute",
        ));
    }
    if launch_root_count(paths, settings, explicit) > limits.max_roots {
        return Err(SkillError::Configuration("too many total skill roots"));
    }
    Ok(())
}

fn launch_root_count(paths: &SkillPaths, settings: &SkillSettings, explicit: &[PathBuf]) -> usize {
    let users = if settings.user {
        user_roots(paths).len()
    } else {
        0
    };
    settings.additional_dirs.len()
        + users
        + usize::from(settings.codex)
        + usize::from(settings.claude)
        + usize::from(settings.builtin && paths.builtin.is_some())
        + explicit.len()
}

/// Before accepting an explicit launch, include installed plugin roots on
/// a resource worker. Discovery checks again and diagnoses a broken registry.
pub fn validate_launch_registry(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    explicit: &[PathBuf],
    cancellation: &AtomicBool,
) -> Result<(), SkillError> {
    validate_launch_roots(paths, settings, limits, explicit)?;
    if settings.enabled && !explicit.is_empty() && settings.claude && settings.claude_plugins {
        limits.validate()?;
        match plugins::plugin_roots_with_cancellation(paths, limits, cancellation) {
            Ok(roots)
                if launch_root_count(paths, settings, explicit) + roots.len()
                    > limits.max_roots =>
            {
                return Err(SkillError::Configuration("too many total skill roots"));
            }
            Err(error @ (SkillError::Cancelled | SkillError::Limit(_))) => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Discover a single launch. Only an explicitly named Markdown file can
/// bypass the SKILL.md convention for configured additional roots.
pub fn discover_selected(
    paths: &SkillPaths,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    cancellation: &AtomicBool,
    labels: crate::ResourceLabels,
    explicit: &[PathBuf],
) -> Result<SkillCatalog, SkillError> {
    super::check_cancelled(cancellation)?;
    limits.validate()?;
    validate_launch_roots(paths, settings, limits, explicit)?;
    if !paths.home.is_absolute()
        || !paths.codex.is_absolute()
        || !paths.claude.is_absolute()
        || [&paths.cwd, &paths.quip_config, &paths.compat_agent]
            .into_iter()
            .flatten()
            .any(|path| !path.is_absolute())
    {
        return Err(SkillError::Configuration(
            "skill home and config paths must be absolute",
        ));
    }
    let mut catalog = SkillCatalog {
        skills: Vec::new(),
        diagnostics: Vec::new(),
        omitted_diagnostics: 0,
        paths: paths.clone(),
        labels,
        limits: limits.clone(),
    };
    if !settings.enabled {
        return Ok(catalog);
    }
    // Exclusions do not occupy catalog slots. Accept every saved list and
    // preserve the larger allowance for callers with custom discovery limits.
    let max_disabled = limits.max_skills.max(quip_types::MAX_DISABLED_SKILLS);
    if settings.additional_dirs.len() > limits.max_roots
        || settings.disabled_skills.len() > max_disabled
    {
        return Err(SkillError::Configuration(
            "too many configured skill paths or disabled names",
        ));
    }
    catalog.labels.add_skill_aliases(cancellation)?;
    let mut walker = Walker::new(catalog, settings, limits, cancellation);
    let mut roots = Vec::new();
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
        roots.push(Root::quip(path, SkillSource::Additional));
    }
    for path in explicit {
        super::check_cancelled(cancellation)?;
        roots.push(Root {
            collection: Collection::Explicit,
            ..Root::quip(path.clone(), SkillSource::Additional)
        });
    }
    let user = user_roots(paths);
    if settings.user {
        roots.extend(user.iter().cloned());
    }
    if settings.codex {
        roots.push(Root::quip(paths.codex.join("skills"), SkillSource::Codex));
    }
    if settings.claude {
        roots.push(Root::quip(paths.claude.join("skills"), SkillSource::Claude));
    }
    if settings.claude && settings.claude_plugins {
        match plugins::plugin_roots_with_cancellation(paths, limits, cancellation) {
            Ok(plugins) => {
                for plugin in plugins {
                    roots.push(Root {
                        plugin_root: Some(plugin.path.clone()),
                        ..Root::quip(
                            plugin.path,
                            SkillSource::ClaudePlugin {
                                plugin: plugin.plugin,
                            },
                        )
                    });
                }
            }
            Err(SkillError::Cancelled) => return Err(SkillError::Cancelled),
            Err(error @ SkillError::Limit(_)) if !explicit.is_empty() => return Err(error),
            Err(error) => walker.warn(&paths.claude.join("plugins"), error.to_string()),
        }
    }
    let builtin = match &paths.builtin {
        Some(root) if settings.builtin => {
            if !root.is_absolute() {
                return Err(SkillError::Configuration(
                    "the built-in skill root must be absolute",
                ));
            }
            Some(Root::quip(root.clone(), SkillSource::Builtin))
        }
        _ => None,
    };
    if roots.len() + usize::from(builtin.is_some()) > limits.max_roots {
        return Err(SkillError::Configuration("too many total skill roots"));
    }
    // The skills shipped with Quip are searched last but always keep their
    // entries in the model's skill index: the room they take is set aside
    // before any other root is walked, so the other skills reach the index
    // and skill count limits first, in search order.
    if let Some(root) = &builtin {
        walker.reserved = reservation(root, &walker.catalog, settings, limits, cancellation)?;
    }
    // Project roots are bounded by their own share of the walker limits and
    // by the ancestors searched, not by `max_roots`.
    let projects = match &paths.cwd {
        Some(cwd) if settings.project => project_roots(cwd, &user, cancellation)?,
        _ => Vec::new(),
    };
    if paths.project_first {
        walker.visit_projects(&projects, true)?;
    }
    for root in &roots {
        super::check_cancelled(cancellation)?;
        if walker.exhausted {
            break;
        }
        walker.visit_root(root);
    }
    if !paths.project_first {
        walker.visit_projects(&projects, false)?;
    }
    // The skills shipped with Quip come after every other root, so a skill of
    // any other source with the same name replaces one. The room set aside
    // for them is theirs even when a limit stopped the other roots.
    if let Some(root) = &builtin {
        super::check_cancelled(cancellation)?;
        walker.reserved = Reserved::default();
        walker.exhausted = false;
        walker.visit_root(root);
    }
    super::check_cancelled(cancellation)?;
    Ok(walker.catalog)
}

/// How a root's tree is collected. The high-risk classifier in
/// `quip_types::untrusted::risk` mirrors the [`Collection::Direct`] and
/// [`Collection::Agents`] roots and rules to tell which writes add a skill;
/// `tests/skill_roots.rs` checks that the two agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Collection {
    /// Quip's walker: each `SKILL.md`, skipping hidden directories other than
    /// `.system`, and dependency and build trees.
    Quip,
    /// The explicit root itself may be a standalone Markdown file.
    Explicit,
    /// The reference agent's `collectSkillEntries` for a root of its own:
    /// also Markdown files directly in the root.
    Direct,
    /// The reference agent's `collectSkillEntries` for an `.agents/skills`
    /// root: also Markdown files below the root.
    Agents,
}

#[derive(Clone, Debug)]
struct Root {
    path: PathBuf,
    source: SkillSource,
    plugin_root: Option<PathBuf>,
    collection: Collection,
}

impl Root {
    fn quip(path: PathBuf, source: SkillSource) -> Self {
        Self {
            path,
            source,
            plugin_root: None,
            collection: Collection::Quip,
        }
    }

    fn listed(path: PathBuf, collection: Collection, project: bool) -> Self {
        let root = path.clone();
        Self {
            path,
            source: if project {
                SkillSource::Project { root }
            } else {
                SkillSource::User { root }
            },
            plugin_root: None,
            collection,
        }
    }
}

/// The user roots after Quip's own: the `skills` directories of Quip's
/// config directory and the compatible agent directory as [`Collection::Direct`]
/// roots, then `~/.agents/skills` as an [`Collection::Agents`] root.
fn user_roots(paths: &SkillPaths) -> Vec<Root> {
    let skills =
        |directory: &PathBuf| Root::listed(directory.join("skills"), Collection::Direct, false);
    paths
        .quip_config
        .iter()
        .map(skills)
        .chain(paths.compat_agent.iter().map(skills))
        .chain([Root::listed(
            paths.home.join(".agents/skills"),
            Collection::Agents,
            false,
        )])
        .collect()
}

/// The chat's project roots: `.quip/skills` and the legacy project
/// directory's `skills` in `cwd` as [`Collection::Direct`] roots, then
/// `.agents/skills` in `cwd` and each ancestor up to the directory that holds
/// `.git`, or the filesystem root outside a repository, as
/// [`Collection::Agents`] roots. As `~/.agents/skills` is left out of the
/// ancestors, a root that is also a user root is left out, whether or not
/// user roots are searched, so `skills.project = false` never turns off a
/// user's skills.
fn project_roots(
    cwd: &Path,
    user: &[Root],
    cancellation: &AtomicBool,
) -> Result<Vec<Root>, SkillError> {
    let ancestors: Vec<_> = cwd.ancestors().take(MAX_PROJECT_ANCESTORS).collect();
    let mut git_root = None;
    for directory in &ancestors {
        super::check_cancelled(cancellation)?;
        // Like `existsSync`, this follows a symbolic link and reads any error as absent.
        if directory.join(".git").try_exists().unwrap_or(false) {
            git_root = Some(*directory);
            break;
        }
    }
    let mut roots = vec![
        Root::listed(cwd.join(".quip/skills"), Collection::Direct, true),
        // The legacy project directory's skill root, a path another tool
        // writes.
        Root::listed(
            cwd.join(quip_types::compat::PROJECT_DIR).join("skills"),
            Collection::Direct,
            true,
        ),
    ];
    for directory in ancestors {
        roots.push(Root::listed(
            directory.join(".agents/skills"),
            Collection::Agents,
            true,
        ));
        if Some(directory) == git_root {
            break;
        }
    }
    let user: Vec<_> = user
        .iter()
        .filter_map(|root| fs::canonicalize(&root.path).ok())
        .collect();
    let mut kept = Vec::new();
    for root in roots {
        super::check_cancelled(cancellation)?;
        if fs::canonicalize(&root.path).map_or(true, |path| !user.contains(&path)) {
            kept.push(root);
        }
    }
    Ok(kept)
}

/// The room in the model's skill index, and the skill count, set aside for
/// the built-in skills while the other roots are walked.
#[derive(Clone, Copy, Debug, Default)]
struct Reserved {
    skills: usize,
    index_bytes: usize,
}

/// What the built-in skills under `root` take of the skill count and the
/// model's skill index when they load: each entry and the comma before it.
/// A skill that would not fit in the index by itself, or that the settings
/// disable, is not counted.
fn reservation(
    root: &Root,
    catalog: &SkillCatalog,
    settings: &SkillSettings,
    limits: &DiscoveryLimits,
    cancellation: &AtomicBool,
) -> Result<Reserved, SkillError> {
    let empty = SkillCatalog {
        skills: Vec::new(),
        diagnostics: Vec::new(),
        omitted_diagnostics: 0,
        paths: catalog.paths.clone(),
        labels: catalog.labels.clone(),
        limits: catalog.limits.clone(),
    };
    let mut scratch = Walker::new(empty, settings, limits, cancellation);
    scratch.visit_root(root);
    super::check_cancelled(cancellation)?;
    let skills = scratch.catalog.skills.len();
    Ok(Reserved {
        skills,
        // The brackets the scratch index started with, less one: a comma
        // before the first built-in entry.
        index_bytes: if skills == 0 {
            0
        } else {
            scratch.index_bytes - 1
        },
    })
}

/// What project roots have used of their share of the walker limits: a
/// quarter of each, so the global roots keep three quarters whatever the
/// order. When the project roots come first they get a quarter of the
/// model's skill index too; after the other roots they take what is left of
/// it, as the index fills in search order.
#[derive(Default)]
struct ProjectUse {
    skills: usize,
    entries: usize,
    directories: usize,
    path_bytes: usize,
    index_bytes: usize,
    /// Whether the project roots come first, ahead of every other root.
    first: bool,
    exhausted: bool,
}

/// A project root's share of a walker limit.
fn quarter(limit: usize) -> usize {
    (limit / 4).max(1)
}

struct Walker<'a> {
    catalog: SkillCatalog,
    settings: &'a SkillSettings,
    limits: &'a DiscoveryLimits,
    directories: BTreeMap<(u64, u64), usize>,
    files: BTreeSet<(u64, u64)>,
    /// Each loaded name, with the path its `SKILL.md` was found at.
    names: BTreeMap<String, PathBuf>,
    entries: usize,
    path_bytes: usize,
    index_bytes: usize,
    /// Bytes read to compare copies of a name, up to
    /// [`COMPARED_SKILL_FILES`] skill files.
    compared: u64,
    /// Directory entries listed to compare copies of a name, up to
    /// [`DiscoveryLimits::max_entries`].
    compared_entries: usize,
    exhausted: bool,
    /// Set while project roots are walked.
    project: Option<ProjectUse>,
    /// Set aside for the built-in skills while other skills load.
    reserved: Reserved,
    cancellation: &'a AtomicBool,
}

impl<'a> Walker<'a> {
    fn new(
        catalog: SkillCatalog,
        settings: &'a SkillSettings,
        limits: &'a DiscoveryLimits,
        cancellation: &'a AtomicBool,
    ) -> Self {
        Self {
            catalog,
            settings,
            limits,
            directories: BTreeMap::new(),
            files: BTreeSet::new(),
            names: BTreeMap::new(),
            entries: 0,
            path_bytes: 0,
            index_bytes: 2, // JSON array brackets, even for an empty catalog.
            compared: 0,
            compared_entries: 0,
            exhausted: false,
            project: None,
            reserved: Reserved::default(),
            cancellation,
        }
    }
}

impl Walker<'_> {
    fn warn(&mut self, path: &Path, message: impl Into<String>) {
        self.record(SkillDiagnostic {
            path: path.to_owned(),
            message: message.into(),
            collision: None,
        });
    }

    fn warn_io(&mut self, path: &Path, doing: &str, kind: io::ErrorKind) {
        self.warn(path, io_problem(&self.catalog.labels, path, doing, kind));
    }

    fn record(&mut self, mut diagnostic: SkillDiagnostic) {
        if self.catalog.diagnostics.len() < self.limits.max_diagnostics {
            diagnostic.path = self.catalog.labels.path(&diagnostic.path);
            if let Some(collision) = &mut diagnostic.collision {
                collision.winner = self.catalog.labels.path(&collision.winner);
            }
            self.catalog.diagnostics.push(diagnostic);
        } else {
            self.catalog.omitted_diagnostics = self.catalog.omitted_diagnostics.saturating_add(1);
        }
    }

    /// Stops the walk at a limit: while project roots are walked only them,
    /// so the roots searched after them still load, and otherwise every root.
    fn exhaust(&mut self, path: &Path, message: &'static str) {
        match &mut self.project {
            Some(project) => project.exhausted = true,
            None => self.exhausted = true,
        }
        self.warn(path, message);
    }

    /// Whether the skill file at `path`, found in `source` under
    /// `plugin_root`, is a copy of the loaded skill named `name`: from the
    /// same plugin, if any, with the same bytes, and for a `SKILL.md`, whose
    /// directory the skill's references resolve against, in a directory
    /// whose entries match the loaded one's by name, kind and size, hidden
    /// entries aside. The same file reached by another path never gets here,
    /// since each file is read once. Only a copy of the same length is read,
    /// within [`COMPARED_SKILL_FILES`] skill files and
    /// [`DiscoveryLimits::max_entries`] listed entries for the whole
    /// discovery; a copy past them, or one that cannot be read, counts as
    /// different. In a folder no trust decision trusts, whose project roots
    /// come after the others, a project skill that a skill from outside the
    /// project roots keeps out counts as different, identical or not, so the
    /// listing names each skill that trusting the folder would let the
    /// project replace; a project skill that another project skill keeps
    /// out is compared, since trust never changes which of the two loads.
    /// Either way the skill that loaded is the first one found.
    fn same_as_loaded(
        &mut self,
        name: &str,
        path: &Path,
        source: &SkillSource,
        plugin_root: Option<&Path>,
    ) -> bool {
        let Some(loaded) = self.catalog.skills.iter().find(|skill| skill.name == name) else {
            return false;
        };
        let project = |source: &SkillSource| matches!(source, SkillSource::Project { .. });
        if !self.catalog.paths.project_first && project(source) && !project(&loaded.source) {
            return false;
        }
        if loaded.plugin_root.as_deref() != plugin_root {
            return false;
        }
        let loaded = loaded.path.clone();
        let length = match (fs::metadata(&loaded), fs::metadata(path)) {
            (Ok(loaded), Ok(copy)) if loaded.len() == copy.len() => loaded.len(),
            _ => return false,
        };
        let budget = (self.limits.max_skill_bytes as u64).saturating_mul(COMPARED_SKILL_FILES);
        let cost = length.saturating_mul(2);
        if length > self.limits.max_skill_bytes as u64
            || cost > budget.saturating_sub(self.compared)
        {
            return false;
        }
        self.compared += cost;
        if !files::same_bytes(&loaded, path, self.limits.max_skill_bytes) {
            return false;
        }
        // A Markdown file other than `SKILL.md` is a skill of its own, and
        // one of each kind are not copies.
        let skill_file = |path: &Path| path.file_name().is_some_and(|name| name == "SKILL.md");
        match (skill_file(&loaded), skill_file(path)) {
            (false, false) => return true,
            (true, true) => {}
            _ => return false,
        }
        let (Some(first), Some(second)) = (loaded.parent(), path.parent()) else {
            return false;
        };
        let mut entries = self
            .limits
            .max_entries
            .saturating_sub(self.compared_entries);
        let available = entries;
        let same = files::same_tree(first, second, MAX_COMPARED_DEPTH, &mut entries);
        self.compared_entries += available - entries;
        same
    }

    /// Whether traversal of the current root must stop.
    fn stopped(&self) -> bool {
        self.exhausted
            || self
                .project
                .as_ref()
                .is_some_and(|project| project.exhausted)
            || super::check_cancelled(self.cancellation).is_err()
    }

    /// Charges `amount` against a limit of which `used` is spent and, while
    /// project roots are walked, against their quarter of it, which
    /// `project` selects. Running out of either while project roots are
    /// walked stops only them.
    fn charge(
        &mut self,
        path: &Path,
        amount: usize,
        (used, limit, message): (usize, usize, &'static str),
        project: fn(&mut ProjectUse) -> &mut usize,
    ) -> bool {
        if amount > limit.saturating_sub(used) {
            self.exhaust(path, message);
            return false;
        }
        if let Some(share) = &mut self.project {
            let spent = project(share);
            if amount > quarter(limit).saturating_sub(*spent) {
                self.exhaust(path, PROJECT_LIMIT);
                return false;
            }
            *spent += amount;
        }
        true
    }

    fn charge_path(&mut self, path: &Path) -> bool {
        self.charge_path_bytes(path, path.as_os_str().len())
    }

    fn charge_path_bytes(&mut self, origin: &Path, size: usize) -> bool {
        let limit = (
            self.path_bytes,
            self.limits.max_path_bytes,
            "skill traversal path-byte limit reached",
        );
        if !self.charge(origin, size, limit, |share| &mut share.path_bytes) {
            return false;
        }
        self.path_bytes += size;
        true
    }

    // A captured alias that cannot be displayed must not claim the
    // inode. Another link to the same directory may have a usable label.
    fn visible_directory(&mut self, path: &Path) -> bool {
        if path.to_str().is_none()
            && self
                .catalog
                .labels
                .shorten(path)
                .is_some_and(|label| label.to_str().is_none())
        {
            self.warn(path, "skill source path must be UTF-8");
            return false;
        }
        true
    }

    /// Charges a directory not seen before.
    fn charge_directory(&mut self, path: &Path) -> bool {
        let limit = (
            self.directories.len(),
            self.limits.max_directories,
            "skill directory limit reached",
        );
        self.charge(path, 1, limit, |share| &mut share.directories)
    }

    /// Charges one entry of `directory`'s listing.
    fn charge_entry(&mut self, directory: &Path) -> bool {
        let limit = (
            self.entries,
            self.limits.max_entries,
            "skill directory-entry limit reached",
        );
        if !self.charge(directory, 1, limit, |share| &mut share.entries) {
            return false;
        }
        self.entries += 1;
        true
    }

    /// Walks the chat's project roots within their share of the limits.
    /// Reaching a limit, their share or what is left of a limit, stops only
    /// the project roots, so roots searched before or after them are not
    /// starved, whichever comes first. `first` when they come before every
    /// other root.
    fn visit_projects(&mut self, roots: &[Root], first: bool) -> Result<(), SkillError> {
        self.project = Some(ProjectUse {
            first,
            ..ProjectUse::default()
        });
        for root in roots {
            super::check_cancelled(self.cancellation)?;
            if self.stopped() {
                break;
            }
            self.visit_root(root);
        }
        self.project = None;
        Ok(())
    }

    fn visit_root(&mut self, root: &Root) {
        match root.collection {
            Collection::Quip | Collection::Explicit => {
                self.visit(
                    &root.path,
                    &root.source,
                    root.plugin_root.as_deref(),
                    0,
                    root.collection == Collection::Explicit,
                );
            }
            Collection::Direct | Collection::Agents => {
                let mut rules = IgnoreRules::new(&root.path);
                self.collect(&root.path, root, &mut rules, 0);
            }
        }
    }

    /// The reference agent's `collectSkillEntries` for `directory`, `depth`
    /// levels below `root`. A `SKILL.md` that the ignore rules leave in makes
    /// the directory one skill. Otherwise Markdown files directly in a
    /// [`Collection::Direct`] root, or below an [`Collection::Agents`] root,
    /// are skills when they have a description, and every other directory is
    /// walked, except hidden ones and `node_modules`. A directory that cannot
    /// be read and a symbolic link that cannot be followed, whether broken,
    /// looping or barred, are passed over without a diagnostic.
    fn collect(&mut self, directory: &Path, root: &Root, rules: &mut IgnoreRules, depth: usize) {
        if self.stopped() {
            return;
        }
        // Like `existsSync`, false for any error, also below a file such as
        // `.agents`.
        let Ok(meta) = fs::metadata(directory) else {
            return;
        };
        if !meta.is_dir() || self.stopped() || !self.visible_directory(directory) {
            return;
        }
        let identity = (meta.dev(), meta.ino());
        let seen_depth = self.directories.get(&identity).copied();
        if seen_depth.is_some_and(|seen| seen <= depth) {
            return;
        }
        if seen_depth.is_none() && !self.charge_directory(directory) {
            return;
        }
        if !self.charge_path(directory) {
            return;
        }
        self.directories.insert(identity, depth);
        self.collect_listing(directory, root, rules, depth);
        if self.stopped() {
            // A limit cut the directory's walk short. Once the project roots
            // stop, a root searched after them that reaches the directory
            // walks it again for what they left out.
            match seen_depth {
                Some(seen) => self.directories.insert(identity, seen),
                None => self.directories.remove(&identity),
            };
        }
    }

    /// Collects `directory`, which [`collect`](Self::collect) has charged
    /// and recorded at `depth`.
    fn collect_listing(
        &mut self,
        directory: &Path,
        root: &Root,
        rules: &mut IgnoreRules,
        depth: usize,
    ) {
        if let Err((path, message)) =
            rules.enter(directory, &mut |path, message| self.warn(path, message))
        {
            self.warn(&path, message);
            return;
        }
        if rules.hides(directory) {
            return;
        }
        // Like `readdirSync`, this lists the whole directory or fails, and a
        // directory that fails is passed over.
        let Ok(children) = fs::read_dir(directory) else {
            return;
        };
        let mut entries = Vec::new();
        for entry in children {
            if self.stopped() || !self.charge_entry(directory) {
                // As in `visit`, a partial listing is discarded.
                return;
            }
            let Ok(entry) = entry else {
                return;
            };
            let path = entry.path();
            if !self.charge_path(&path) {
                return;
            }
            // The listing's own type for the entry, as a `Dirent` gives it.
            if let Ok(kind) = entry.file_type() {
                entries.push((path, kind));
            }
        }
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        if let Some((skill, _)) = entries.iter().find(|(path, kind)| {
            path.file_name().is_some_and(|name| name == "SKILL.md")
                && entry_kind(path, *kind) == Some(EntryKind::File)
        }) && !rules.ignores(skill, false)
        {
            self.add(skill, &root.source, None);
            return;
        }
        let markdown_here = match root.collection {
            Collection::Direct => depth == 0,
            Collection::Agents => depth > 0,
            Collection::Quip | Collection::Explicit => false,
        };
        let mut too_deep = false;
        for (path, kind) in entries {
            if self.stopped() {
                return;
            }
            let name = path.file_name().unwrap_or_default().as_bytes();
            if name.starts_with(b".") || name == b"node_modules" {
                continue;
            }
            match entry_kind(&path, kind) {
                Some(EntryKind::File) => {
                    if markdown_here && name.ends_with(b".md") && !rules.ignores(&path, false) {
                        self.add(&path, &root.source, None);
                    }
                }
                Some(EntryKind::Directory) if !rules.ignores(&path, true) => {
                    if depth >= self.limits.max_depth {
                        too_deep = true;
                        continue;
                    }
                    self.collect(&path, root, rules, depth + 1);
                }
                _ => {}
            }
        }
        if too_deep {
            self.warn(directory, "skill discovery depth limit reached");
        }
    }

    fn visit(
        &mut self,
        path: &Path,
        source: &SkillSource,
        plugin_root: Option<&Path>,
        depth: usize,
        explicit: bool,
    ) {
        if self.stopped() {
            return;
        }
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if depth == 0 && error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                self.warn_io(path, "check this path", error.kind());
                return;
            }
        };
        if super::check_cancelled(self.cancellation).is_err() {
            return;
        }
        if meta.is_file() {
            if path.file_name().is_some_and(|name| name == "SKILL.md")
                || (explicit && path.extension().is_some_and(|ext| ext == "md"))
            {
                self.add(path, source, plugin_root);
            }
            return;
        }
        if !meta.is_dir() || !self.visible_directory(path) {
            return;
        }
        let identity = (meta.dev(), meta.ino());
        let seen_depth = self.directories.get(&identity);
        if seen_depth.is_some_and(|seen| *seen <= depth) {
            return;
        }
        if seen_depth.is_none() && !self.charge_directory(path) {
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                self.warn_io(&skill, "check this file", error.kind());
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
                self.warn_io(path, "list this folder", error.kind());
                return;
            }
        };
        let mut paths = Vec::new();
        for entry in children {
            if super::check_cancelled(self.cancellation).is_err() {
                return;
            }
            if !self.charge_entry(path) {
                // Discard this directory's partial unsorted listing. Processing
                // it would make truncation depend on filesystem enumeration order.
                return;
            }
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    if !self.charge_path(&path) {
                        return;
                    }
                    paths.push(path);
                }
                Err(error) => self.warn_io(path, "list this folder", error.kind()),
            }
        }
        paths.sort();
        for path in paths {
            if self.stopped() {
                break;
            }
            let name = path.file_name().unwrap_or_default().as_bytes();
            if (name.starts_with(b".") && name != b".system")
                || matches!(name, b"node_modules" | b"target" | b"venv" | b"__pycache__")
            {
                continue;
            }
            self.visit(&path, source, plugin_root, depth + 1, false);
        }
    }

    /// Reads the skill at `origin`. A Markdown file other than `SKILL.md`
    /// that cannot be read as a skill, such as one without frontmatter or a
    /// description, is passed over without a diagnostic; one it cannot open
    /// is still reported, a broken link as one.
    fn add(&mut self, origin: &Path, source: &SkillSource, plugin_root: Option<&Path>) {
        if super::check_cancelled(self.cancellation).is_err() {
            return;
        }
        let declared = origin.file_name().is_some_and(|name| name == "SKILL.md");
        match self.read(origin, source, plugin_root) {
            Ok(()) => {}
            Err(SkillError::Cancelled) => {}
            Err(SkillError::Invalid(_) | SkillError::Frontmatter { .. } | SkillError::Limit(_))
                if !declared => {}
            Err(SkillError::Io(kind)) => {
                self.warn_io(origin, "read this skill file", kind);
            }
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
        // Charge the real path length without putting a link's private
        // target into the traversal diagnostic.
        if !self.charge_path_bytes(origin, path.as_os_str().len()) {
            return Ok(());
        }
        // Serialized paths must be lossless, never a replacement-character alias.
        let source_path = self
            .catalog
            .labels
            .skill_path(
                origin,
                &path,
                origin != path && fs::symlink_metadata(origin)?.is_symlink(),
            )
            .filter(|label| label.to_str().is_some() && path.to_str().is_some())
            .ok_or(SkillError::Invalid("skill source path must be UTF-8"))?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(SkillError::Invalid("skill source must be a regular file"));
        }
        let identity = (meta.dev(), meta.ino());
        if !self.files.insert(identity) {
            return Ok(());
        }
        // Use the public name of the directory where discovery found the skill,
        // before following any symbolic links.
        let fallback = origin
            .parent()
            .and_then(|directory| self.catalog.labels.skill_directory_name(directory));
        let (metadata, fingerprint, header_digest) =
            files::inspect(&path, fallback, self.limits.max_frontmatter_bytes)?;
        super::check_cancelled(self.cancellation)?;
        if fs::canonicalize(origin)? != path
            || files::Fingerprint::new(&fs::metadata(&path)?) != fingerprint
        {
            return Err(SkillError::Changed);
        }
        // A companion installed for another tool may appear under any
        // root or explicit alias. It never owns a name or an index slot.
        let disabled = &self.settings.disabled_skills;
        if metadata.external_companion || disabled.contains(&metadata.name) {
            return Ok(());
        }
        // An unnamed skill at a captured root used to take the directory's
        // basename. Honor existing exclusions without publishing that name.
        if metadata.implicit_name
            && let Some(previous) = origin
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
            && previous != metadata.name
            && disabled.iter().any(|name| name == previous)
        {
            return Ok(());
        }
        if let Some(winner) = self.names.get(&metadata.name).cloned() {
            // Shadowing a built-in skill is the intended way to replace it,
            // and a byte-for-byte copy of the skill that loaded, such as the
            // same skill installed for two tools, changes nothing.
            if *source != SkillSource::Builtin
                && !self.same_as_loaded(&metadata.name, &path, source, plugin_root)
            {
                let collision = SkillCollision {
                    winner,
                    name: metadata.name,
                };
                self.record(SkillDiagnostic {
                    path: origin.to_owned(),
                    message: "duplicate skill name; the earlier source takes precedence".into(),
                    collision: Some(collision),
                });
            }
            return Ok(());
        }
        let descriptor = SkillDescriptor {
            name: metadata.name,
            description: metadata.description,
            disable_model_invocation: metadata.disable_model_invocation,
            source_path,
            path,
            source: source.clone(),
            origin: origin.to_owned(),
            plugin_root: plugin_root.map(Path::to_owned),
            fingerprint,
            header_digest,
        };
        // The skill limits count skills that load, so a file that is not a
        // skill, a disabled skill or a duplicate never reports them.
        if !self.admit(&descriptor) {
            // A skill a limit leaves out is not taken as seen, so a root
            // searched after the stopped project roots that reaches the same
            // file still loads it.
            self.files.remove(&identity);
            return Ok(());
        }
        self.names
            .insert(descriptor.name.clone(), descriptor.origin.clone());
        self.catalog.skills.push(descriptor);
        Ok(())
    }

    /// Charges a skill about to load against the skill count and the model's
    /// skill index, and while project roots are walked against their share of
    /// them. `false`, once the walk is stopped, for a skill a limit leaves
    /// out.
    fn admit(&mut self, descriptor: &SkillDescriptor) -> bool {
        let origin = &descriptor.origin;
        // The built-in skills, which load last, use the room set aside for
        // them; every other skill leaves it.
        let reserved = if descriptor.source == SkillSource::Builtin {
            Reserved::default()
        } else {
            self.reserved
        };
        if self.catalog.skills.len() + reserved.skills >= self.limits.max_skills {
            self.exhaust(origin, "skill count limit reached");
            return false;
        }
        if self
            .project
            .as_ref()
            .is_some_and(|project| project.skills >= quarter(self.limits.max_skills))
        {
            self.exhaust(origin, PROJECT_LIMIT);
            return false;
        }
        let separator = usize::from(!self.catalog.skills.is_empty());
        let available = self
            .limits
            .max_index_bytes
            .saturating_sub(self.index_bytes)
            .saturating_sub(separator)
            .saturating_sub(reserved.index_bytes);
        // Project roots that come first take at most a quarter of the index,
        // so the roots after them keep three quarters of it.
        let share = self
            .project
            .as_ref()
            .filter(|project| project.first)
            .map(|project| {
                quarter(self.limits.max_index_bytes)
                    .saturating_sub(project.index_bytes)
                    .saturating_sub(separator)
            });
        let room = share.map_or(available, |share| share.min(available));
        let Some(bytes) = json_size(descriptor, room) else {
            let message = if room < available {
                PROJECT_LIMIT
            } else {
                "skill metadata index byte limit reached"
            };
            self.exhaust(origin, message);
            return false;
        };
        self.index_bytes += bytes + separator;
        if let Some(project) = &mut self.project {
            project.skills += 1;
            project.index_bytes += bytes + separator;
        }
        true
    }
}

/// What went wrong at `path` while discovery tried to `doing`, such as
/// `list this folder`, in plain words. A symbolic link whose target does not
/// exist is reported as broken, with where it leads.
fn io_problem(
    labels: &crate::ResourceLabels,
    path: &Path,
    doing: &str,
    kind: io::ErrorKind,
) -> String {
    if kind == io::ErrorKind::NotFound
        && let Some(target) = broken_link(path)
    {
        let Some(target) = labels.link_target(path, &target) else {
            return "broken link: remove the link or restore its missing target".into();
        };
        return format!(
            "broken link: {} does not exist; remove the link or restore its target",
            target.display()
        );
    }
    format!("could not {doing}: {}", super::io_words(&kind))
}

/// Where the symbolic link at `path` leads when nothing is there, after any
/// links it leads through, or `None` when `path` is not such a link. A
/// relative target is resolved against its link's folder, whose own links
/// are resolved first, so a `..` that starts it climbs where the system's
/// does.
fn broken_link(path: &Path) -> Option<PathBuf> {
    let mut link = path.to_path_buf();
    // At most as many links as macOS and Linux follow.
    for _ in 0..40 {
        if !fs::symlink_metadata(&link).ok()?.file_type().is_symlink() {
            return None;
        }
        let target = fs::read_link(&link).ok()?;
        let target = match link.parent() {
            Some(folder) if target.is_relative() => {
                let mut resolved =
                    fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
                for component in target.components() {
                    match component {
                        Component::CurDir => {}
                        Component::ParentDir => {
                            resolved.pop();
                        }
                        other => resolved.push(other),
                    }
                }
                resolved
            }
            _ => target,
        };
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => link = target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(target),
            Ok(_) | Err(_) => return None,
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Other,
}

/// What a listed entry is to `collectSkillEntries`: the listing's type, or
/// a symbolic link's target's, and `None` for a link that cannot be
/// followed, which is passed over.
fn entry_kind(path: &Path, kind: fs::FileType) -> Option<EntryKind> {
    let kind = if kind.is_symlink() {
        fs::metadata(path).ok()?.file_type()
    } else {
        kind
    };
    Some(if kind.is_file() {
        EntryKind::File
    } else if kind.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    })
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

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    fn root_budget_includes_all_enabled_fixed_sources() {
        let paths = SkillPaths::from_home("/home/user")
            .with_session("/project", "/config", Some("/agent".into()))
            .with_builtin("/builtin");
        let settings = SkillSettings {
            additional_dirs: vec!["/saved".into()],
            ..Default::default()
        };
        // Three user roots plus Codex, Claude, built-in, saved and explicit.
        let mut limits = DiscoveryLimits {
            max_roots: 8,
            ..Default::default()
        };
        let explicit = [PathBuf::from("/single.md")];
        validate_launch_roots(&paths, &settings, &limits, &explicit).unwrap();
        limits.max_roots -= 1;
        assert!(validate_launch_roots(&paths, &settings, &limits, &explicit).is_err());
    }
}
