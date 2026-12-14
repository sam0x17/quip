//! Text instructions and prompt templates scoped to a session's working directory.
mod system_files;
mod template;

use crate::ResourceLabels;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use quip_types::{
    DiagnosticSeverity, MAX_STORED_TEXT_BYTES, PromptTemplateInfo, ResourceCollision,
    ResourceDiagnostic, ResourceInventory, ResourceScope, compat,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
pub use system_files::{LoadedText, MAX_SYSTEM_FILE_BYTES, SystemPromptFiles};
use template::MAX_TEMPLATE_BYTES;

const INSTRUCTION_NAMES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];
const MAX_INSTRUCTIONS: usize = 128 * 1024;
const MAX_TEMPLATE_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_TEMPLATES: usize = 256;
/// Combined limit for configured and explicit template paths.
pub const MAX_EXTRA_PATHS: usize = 128;
const MAX_DIAGNOSTICS: usize = 64;
/// The bytes one load may read to compare a template with a later file of
/// the same name. Past it, a file counts as different and is reported.
const MAX_COMPARED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ResourceError(&'static str);

#[derive(Clone, Default)]
pub struct ProjectResources {
    instructions: String,
    /// The same sections with `</project_instructions>` in a body escaped,
    /// so a file cannot close its own tag (prompt-injection defenses on).
    escaped_instructions: String,
    system_files: SystemPromptFiles,
    inventory: ResourceInventory,
    labels: ResourceLabels,
    /// Actual file and text by command name. Only its label enters the inventory.
    bodies: BTreeMap<String, (PathBuf, String)>,
    omitted: OmittedDiagnostics,
}

/// Warnings past the shared limit of 64, which the inventory leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OmittedDiagnostics {
    /// Prompt template warnings and name collisions.
    pub prompt: usize,
    /// Context file warnings.
    pub context: usize,
}

/// Which inventory list a warning belongs to.
#[derive(Clone, Copy)]
enum Origin {
    Prompt,
    Context,
}

impl ProjectResources {
    /// Templates in the working directory's `.quip/prompts` and the legacy
    /// project directory's `prompts` are `project` templates. Those in the
    /// Quip config and compatible agent directories, and the `extra_prompts` from
    /// the global `prompt_paths`, are `user` templates, since they hold
    /// global settings. The high-risk classifier in
    /// `quip_types::untrusted::risk` mirrors these roots and the system
    /// files' to tell which writes add instructions; `tests/resources.rs`
    /// checks that the two agree.
    pub fn load(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        extra_prompts: &[PathBuf],
    ) -> Result<Self, ResourceError> {
        Self::load_labeled(
            cwd,
            config,
            compat_agent_dir,
            extra_prompts,
            ResourceLabels::default(),
        )
    }

    /// As `load`, with session labels for locations in prompts and listings.
    pub fn load_labeled(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        extra_prompts: &[PathBuf],
        labels: ResourceLabels,
    ) -> Result<Self, ResourceError> {
        Self::load_selected(
            cwd,
            config,
            compat_agent_dir,
            extra_prompts,
            labels,
            &Default::default(),
        )
    }

    /// Use one bounded catalog across configured paths and explicit paths.
    /// A launch may suppress the configured paths without losing its own.
    pub fn load_selected(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        extra_prompts: &[PathBuf],
        labels: ResourceLabels,
        launch: &quip_types::LaunchResources,
    ) -> Result<Self, ResourceError> {
        let extra_prompts = if launch.no_prompt_templates {
            &[]
        } else {
            extra_prompts
        };
        if extra_prompts.len() + launch.templates.len() > MAX_EXTRA_PATHS
            || extra_prompts
                .iter()
                .chain(&launch.templates)
                .any(|path| path.as_os_str().len() > 4096)
        {
            return Err(ResourceError(
                "explicit prompt paths exceed the resource limits",
            ));
        }
        let mut resources =
            Self::selected_instructions(cwd, config, compat_agent_dir, labels, launch)?;
        let agent_dir = compat_agent_dir.map(|dir| cwd.join(dir));
        let mut budget = Budget {
            entries: MAX_ENTRIES,
            bytes: MAX_TEMPLATE_CATALOG_BYTES,
            metadata: 1024 * 1024,
            compared: MAX_COMPARED_BYTES,
        };
        // The upstream package-manager rank places project auto-discovery before user auto-discovery.
        // The resource loader appends additional CLI template paths after those ranked entries.
        let roots = [
            Some((cwd.join(".quip/prompts"), ResourceScope::Project)),
            Some((
                cwd.join(compat::PROJECT_DIR).join("prompts"),
                ResourceScope::Project,
            )),
            Some((config.join("prompts"), ResourceScope::User)),
            agent_dir.map(|p| (p.join("prompts"), ResourceScope::User)),
        ];
        let mut seen = BTreeSet::new();
        for (path, scope, explicit) in roots
            .into_iter()
            .flatten()
            .filter(|_| !launch.no_prompt_templates)
            .map(|(path, scope)| (path, scope, false))
            .chain(
                extra_prompts
                    .iter()
                    .map(|p| (cwd.join(p), ResourceScope::User, true)),
            )
            .chain(
                launch
                    .templates
                    .iter()
                    .map(|path| (path.clone(), ResourceScope::Path, true)),
            )
        {
            if seen.insert((path.clone(), explicit)) {
                resources.collect(&path, scope, explicit, &mut budget);
            }
        }
        resources
            .inventory
            .templates
            .sort_by(|a, b| a.name.cmp(&b.name));
        Ok(resources)
    }

    /// Read instructions for inference without walking or loading unused prompt templates.
    pub fn load_instructions(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
    ) -> Result<Self, ResourceError> {
        Self::load_instructions_labeled(cwd, config, compat_agent_dir, ResourceLabels::default())
    }

    /// As `load_instructions`, shortening paths before escaping and budgeting.
    pub fn load_instructions_labeled(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        labels: ResourceLabels,
    ) -> Result<Self, ResourceError> {
        Self::selected_instructions(cwd, config, compat_agent_dir, labels, &Default::default())
    }

    /// Read global system files independently of project instructions.
    pub fn selected_instructions(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        labels: ResourceLabels,
        launch: &quip_types::LaunchResources,
    ) -> Result<Self, ResourceError> {
        if !cwd.is_absolute() || !config.is_absolute() || !cwd.is_dir() {
            return Err(ResourceError(
                "resource discovery needs an absolute session directory and config path",
            ));
        }
        if [cwd, config]
            .into_iter()
            .chain(compat_agent_dir)
            .any(|path| path.as_os_str().len() > 4096)
        {
            return Err(ResourceError("resource path exceeds 4096 bytes"));
        }
        let mut resources = Self {
            labels,
            ..Self::default()
        };
        // The compatible agent directory may be relative to the captured cwd. Never consult the daemon's HOME.
        let agent_dir = compat_agent_dir.map(|dir| cwd.join(dir));
        let system_files = SystemPromptFiles::selected(cwd, config, agent_dir.as_deref(), launch);
        for (path, message) in &system_files.diagnostics {
            resources.warn(Origin::Context, path, message);
        }
        // The system prompt files are listed first, in the order the prompt uses them.
        for loaded in [&system_files.system, &system_files.append]
            .into_iter()
            .flatten()
        {
            resources
                .inventory
                .instructions
                .push(resources.labels.text(&loaded.path));
        }
        if launch.no_context_files {
            resources.system_files = system_files;
            return Ok(resources);
        }
        let ancestors: Vec<_> = cwd.ancestors().take(129).collect();
        if ancestors.len() > 128 {
            return Err(ResourceError("session path has too many ancestors"));
        }
        let mut instructions = Vec::new();
        // The project addendum is ordinary project text: it comes first among
        // the instruction files and shares their combined budget.
        if let Some(loaded) = &system_files.project_append {
            match loaded.contribution() {
                Some(text) => instructions.push((loaded.path.clone(), text.to_owned())),
                None => resources
                    .inventory
                    .instructions
                    .push(resources.labels.text(&loaded.path)),
            }
        }
        for directory in agent_dir
            .as_deref()
            .into_iter()
            .chain([config])
            .chain(ancestors.iter().rev().copied())
        {
            if let Some(entry) = resources.instruction_in(directory)
                && !instructions.iter().any(|(path, _)| path == &entry.0)
            {
                instructions.push(entry);
            }
        }
        if let Some((main, worktree)) = nested_worktree(&ancestors)
            && let Some((copy, _)) = instructions
                .iter()
                .find(|(path, _)| path.parent() == Some(worktree))
            && let Some(name) = copy.file_name()
        {
            let shadowed = main.join(name);
            instructions.retain(|(path, _)| path != &shadowed);
        }
        let mut remaining = MAX_INSTRUCTIONS;
        for (path, body) in instructions {
            let origin = resources.labels.text(&path);
            let attribute = origin
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            let prefix = if resources.instructions.is_empty() {
                "Project-specific instructions and guidelines:\n\n"
            } else {
                "\n\n"
            };
            let section = format!(
                "{prefix}<project_instructions path=\"{attribute}\">\n{body}\n</project_instructions>"
            );
            let escaped = format!(
                "{prefix}<project_instructions path=\"{attribute}\">\n{}\n</project_instructions>",
                escape_closing_tag(&body)
            );
            // Journaled system sections use JSON. Include the escaping overhead
            // so a control-heavy file cannot exhaust the record budget.
            let bytes = serde_json::to_vec(&section)
                .expect("string section is serializable")
                .len();
            if bytes > remaining {
                resources.warn(
                    Origin::Context,
                    &path,
                    "project instructions exceed the combined byte limit",
                );
                continue;
            }
            remaining -= bytes;
            resources.instructions.push_str(&section);
            resources.escaped_instructions.push_str(&escaped);
            resources.inventory.instructions.push(origin);
        }
        resources.system_files = system_files;
        Ok(resources)
    }

    pub fn instruction_prompt(&self) -> String {
        self.instructions.clone()
    }

    /// The instruction prompt with each body's `</project_instructions>`
    /// escaped by a zero-width space.
    pub fn escaped_instruction_prompt(&self) -> String {
        self.escaped_instructions.clone()
    }

    /// The global `SYSTEM.md` text that replaces Quip's base prompt.
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_files.system_prompt()
    }

    /// The global `APPEND_SYSTEM.md` text, which follows the custom prompt.
    pub fn append_prompt(&self) -> Option<&str> {
        self.system_files.append_prompt()
    }

    /// The inventory: each warning is in the legacy `diagnostics` strings
    /// and in `prompt_diagnostics` or `context_diagnostics`, which together
    /// hold at most 64.
    pub fn manifest(&self) -> ResourceInventory {
        self.inventory.clone()
    }

    /// How many warnings [`manifest`](Self::manifest) leaves out.
    pub fn omitted_diagnostics(&self) -> OmittedDiagnostics {
        self.omitted
    }

    /// Return the single expansion of a known slash command.
    pub fn expand(&self, text: &str) -> Result<Option<String>, ResourceError> {
        let Some(command) = text.strip_prefix('/') else {
            return Ok(None);
        };
        if text.len() > MAX_STORED_TEXT_BYTES {
            return Err(ResourceError("prompt exceeds its byte limit"));
        }
        let (name, args) = command
            .split_once(crate::js_whitespace)
            .unwrap_or((command, ""));
        self.bodies
            .get(name)
            .map(|(_, body)| {
                template::expand(
                    body,
                    args.trim_start_matches(crate::js_whitespace),
                    MAX_STORED_TEXT_BYTES,
                )
                .map_err(ResourceError)
            })
            .transpose()
    }

    fn instruction_in(&mut self, directory: &Path) -> Option<(PathBuf, String)> {
        for name in INSTRUCTION_NAMES {
            let path = directory.join(name);
            match read_text(&path, MAX_INSTRUCTIONS) {
                Ok(Some(text)) => {
                    return Some((
                        path,
                        text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
                    ));
                }
                Ok(None) => {}
                Err(error) => self.warn(Origin::Context, &path, error),
            }
        }
        None
    }

    fn collect(&mut self, path: &Path, scope: ResourceScope, explicit: bool, budget: &mut Budget) {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if !explicit && e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.warn(Origin::Prompt, path, "could not read prompt path");
                return;
            }
        };
        if meta.is_file() && explicit && markdown(path) {
            self.prompt_file(path, scope, budget);
            return;
        }
        if !meta.is_dir() {
            self.warn(
                Origin::Prompt,
                path,
                "prompt path must be a Markdown file or directory",
            );
            return;
        }
        let ignore = if explicit {
            None
        } else {
            match Self::ignore_rules(path) {
                Ok(rules) => Some(rules),
                Err(message) => {
                    self.warn(Origin::Prompt, path, message);
                    return;
                }
            }
        };
        let Ok(entries) = fs::read_dir(path) else {
            self.warn(Origin::Prompt, path, "could not list prompt directory");
            return;
        };
        let mut files = Vec::new();
        for entry in entries {
            if budget.entries == 0 {
                self.warn(Origin::Prompt, path, "prompt directory entry limit reached");
                return;
            }
            budget.entries -= 1;
            let Ok(entry) = entry else {
                self.warn(Origin::Prompt, path, "could not read directory entry");
                continue;
            };
            let file = entry.path();
            if !markdown(&file)
                || !explicit && entry.file_name().as_encoded_bytes().starts_with(b".")
                || ignore
                    .as_ref()
                    .is_some_and(|rules| rules.matched(&file, false).is_ignore())
            {
                continue;
            }
            if fs::metadata(&file).is_ok_and(|meta| meta.is_file()) {
                files.push(file);
            }
        }
        files.sort();
        for file in files {
            self.prompt_file(&file, scope, budget);
        }
    }

    fn ignore_rules(dir: &Path) -> Result<Gitignore, &'static str> {
        let mut rules = GitignoreBuilder::new(dir);
        let mut count = 0;
        for name in [".gitignore", ".ignore", ".fdignore"] {
            let path = dir.join(name);
            if let Some(text) = read_text(&path, 16 * 1024)? {
                for line in text.lines() {
                    count += 1;
                    if count > 512 {
                        return Err("too many prompt ignore patterns");
                    }
                    rules
                        .add_line(Some(path.clone()), line)
                        .map_err(|_| "invalid prompt ignore pattern")?;
                }
            }
        }
        rules.build().map_err(|_| "invalid prompt ignore rules")
    }

    fn prompt_file(&mut self, path: &Path, scope: ResourceScope, budget: &mut Budget) {
        let Some(name) = path.file_stem().and_then(|p| p.to_str()) else {
            self.warn(
                Origin::Prompt,
                path,
                "invalid UTF-8 in prompt template name",
            );
            return;
        };
        if let Some((loaded, _)) = self.bodies.get(name) {
            // The same file reached by another path, or a byte-for-byte copy
            // of the template that loaded, changes nothing.
            if loaded != path && !same_template(loaded, path, budget) {
                self.collide(name, self.labels.text(loaded), path);
            }
            return;
        }
        if self.bodies.len() >= MAX_TEMPLATES || budget.bytes == 0 {
            self.warn(Origin::Prompt, path, "prompt catalog limit reached");
            return;
        }
        let raw = match read_text(path, budget.bytes.min(MAX_TEMPLATE_BYTES)) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                self.warn(Origin::Prompt, path, "prompt template disappeared");
                return;
            }
            Err(error) => {
                self.warn(Origin::Prompt, path, error);
                return;
            }
        };
        budget.bytes -= raw.len();
        match template::parse(&raw) {
            Ok((description, argument_hint, body)) => {
                let info = PromptTemplateInfo {
                    name: name.to_owned(),
                    path: self.labels.text(path),
                    description,
                    argument_hint,
                    scope: Some(scope),
                };
                // Bound the actual wire size, including escapes in user-authored metadata.
                let size = serde_json::to_vec(&info)
                    .expect("string metadata is serializable")
                    .len();
                if size > budget.metadata {
                    self.warn(
                        Origin::Prompt,
                        path,
                        "prompt metadata exceeds the catalog byte limit",
                    );
                    return;
                }
                budget.metadata -= size;
                self.inventory.templates.push(info);
                self.bodies.insert(name.to_owned(), (path.to_owned(), body));
            }
            Err(message) => self.warn(Origin::Prompt, path, message),
        }
    }

    fn warn(&mut self, origin: Origin, path: &Path, message: &str) {
        let path = self.labels.text(path);
        let diagnostic = ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(path.clone()),
            message: message.to_owned(),
            collision: None,
        };
        self.record(origin, format!("{path}: {message}"), diagnostic);
    }

    /// A template whose name an earlier one took, reported as the reference
    /// agent's `dedupePrompts` reports it.
    fn collide(&mut self, name: &str, winner: String, loser: &Path) {
        let loser = self.labels.text(loser);
        let legacy = format!("{loser}: prompt /{name} already loaded from {winner}");
        let diagnostic = ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(loser.clone()),
            message: format!("name \"/{name}\" collision"),
            collision: Some(ResourceCollision {
                name: name.to_owned(),
                winner_path: winner,
                loser_path: loser,
            }),
        };
        self.record(Origin::Prompt, legacy, diagnostic);
    }

    fn record(&mut self, origin: Origin, legacy: String, diagnostic: ResourceDiagnostic) {
        let inventory = &mut self.inventory;
        let (list, omitted) = match origin {
            Origin::Prompt => (&mut inventory.prompt_diagnostics, &mut self.omitted.prompt),
            Origin::Context => (
                &mut inventory.context_diagnostics,
                &mut self.omitted.context,
            ),
        };
        if inventory.diagnostics.len() < MAX_DIAGNOSTICS {
            inventory.diagnostics.push(legacy);
            list.push(diagnostic);
        } else {
            *omitted += 1;
        }
    }
}

struct Budget {
    entries: usize,
    bytes: usize,
    metadata: usize,
    /// What is left of [`MAX_COMPARED_BYTES`].
    compared: usize,
}

/// Whether the template file at `copy` is the one at `loaded`, reached by
/// another path, or holds the same bytes. Only a file of the same length is
/// read, within the budget's comparison bytes, and a file that cannot be read
/// counts as different.
fn same_template(loaded: &Path, copy: &Path, budget: &mut Budget) -> bool {
    if let (Ok(first), Ok(second)) = (fs::canonicalize(loaded), fs::canonicalize(copy))
        && first == second
    {
        return true;
    }
    let length = match (fs::metadata(loaded), fs::metadata(copy)) {
        (Ok(first), Ok(second)) if first.len() == second.len() => first.len(),
        _ => return false,
    };
    let Some(cost) = usize::try_from(length)
        .ok()
        .filter(|length| *length <= MAX_TEMPLATE_BYTES)
        .map(|length| length * 2)
        .filter(|cost| *cost <= budget.compared)
    else {
        return false;
    };
    budget.compared -= cost;
    matches!(
        (read_text(loaded, MAX_TEMPLATE_BYTES), read_text(copy, MAX_TEMPLATE_BYTES)),
        (Ok(Some(first)), Ok(Some(second))) if first == second
    )
}

fn markdown(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "md")
}

/// A launch argument names a file only when it resolves to a regular file.
/// Long literals routinely exceed the filesystem's component length limit.
/// Never include the argument in an error, as it may itself contain secrets.
pub fn launch_system_prompt(value: &str, cwd: &Path, limit: usize) -> Result<String, &'static str> {
    let path = cwd.join(value);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let mut text = read_text(&path, limit)?.ok_or("prompt file disappeared")?;
            if text.starts_with('\u{feff}') {
                text.remove(0);
            }
            return Ok(text);
        }
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidFilename
            ) => {}
        Err(_) => return Err("could not inspect prompt file"),
    }
    if value.len() > limit {
        return Err("launch system prompts exceed the combined 1 MiB limit");
    }
    Ok(value.to_owned())
}

fn read_text(path: &Path, limit: usize) -> Result<Option<String>, &'static str> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("could not open resource file"),
    };
    let metadata = file
        .metadata()
        .map_err(|_| "could not inspect resource file")?;
    if !metadata.is_file() {
        return Err("resource must be a regular file");
    }
    if metadata.len() > limit as u64 {
        return Err("resource exceeds its byte limit");
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read resource file")?;
    if bytes.len() > limit {
        return Err("resource exceeds its byte limit");
    }
    let text = String::from_utf8(bytes).map_err(|_| "resource is not valid UTF-8")?;
    if text.contains('\0') {
        return Err("resource contains NUL");
    }
    Ok(Some(text))
}

// A linked checkout nested inside its main worktree shadows the main checkout's
// instruction of the same filename. Sibling checkouts and bare repos keep normal inheritance.
fn nested_worktree<'a>(ancestors: &[&'a Path]) -> Option<(PathBuf, &'a Path)> {
    let root = ancestors
        .iter()
        .copied()
        .find(|p| p.join(".git").exists())?;
    let gitfile = read_text(&root.join(".git"), 4096).ok()??;
    let gitdir = root.join(gitfile.trim().strip_prefix("gitdir: ")?);
    if !gitdir.join("HEAD").is_file() {
        return None;
    }
    let common = read_text(&gitdir.join("commondir"), 4096).ok()??;
    let common = fs::canonicalize(gitdir.join(common.trim())).ok()?;
    let main = common.parent()?;
    if fs::canonicalize(main.join(".git")).ok()? != common {
        return None;
    }
    let physical = fs::canonicalize(root).ok()?;
    if physical == main || !physical.starts_with(main) {
        return None;
    }
    let ancestor = ancestors
        .iter()
        .copied()
        .find(|p| fs::canonicalize(p).ok().as_deref() == Some(main))?;
    Some((ancestor.to_owned(), root))
}

fn escape_closing_tag(body: &str) -> std::borrow::Cow<'_, str> {
    const TAG: &str = "</project_instructions>";
    if body.contains(TAG) {
        std::borrow::Cow::Owned(body.replace(TAG, "</project_instructions\u{200B}>"))
    } else {
        std::borrow::Cow::Borrowed(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget with `compared` bytes left for comparisons.
    fn budget(compared: usize) -> Budget {
        Budget {
            entries: MAX_ENTRIES,
            bytes: MAX_TEMPLATE_CATALOG_BYTES,
            metadata: 1024 * 1024,
            compared,
        }
    }

    /// Each comparison spends both files' bytes, and one the budget cannot
    /// pay for counts as different without reading either file; the same
    /// file through a link costs nothing.
    #[test]
    fn comparing_templates_spends_the_budget_and_then_reports_copies() {
        let root = tempfile::tempdir().unwrap();
        let path = |name: &str| root.path().join(name);
        for name in ["a.md", "b.md", "c.md"] {
            fs::write(path(name), "0123456789").unwrap();
        }
        std::os::unix::fs::symlink(path("a.md"), path("link.md")).unwrap();
        let mut left = budget(40);
        assert!(same_template(&path("a.md"), &path("b.md"), &mut left));
        assert_eq!(left.compared, 20);
        assert!(same_template(&path("a.md"), &path("link.md"), &mut left));
        assert_eq!(left.compared, 20);
        assert!(same_template(&path("a.md"), &path("c.md"), &mut left));
        assert_eq!(left.compared, 0);
        assert!(!same_template(&path("a.md"), &path("b.md"), &mut left));
        assert!(same_template(&path("a.md"), &path("link.md"), &mut left));
        // One byte short of a comparison.
        assert!(!same_template(
            &path("a.md"),
            &path("b.md"),
            &mut budget(19)
        ));
        assert!(same_template(&path("a.md"), &path("b.md"), &mut budget(20)));
        // A file that is gone or has another length is different.
        assert!(!same_template(
            &path("a.md"),
            &path("gone.md"),
            &mut budget(40)
        ));
        fs::write(path("d.md"), "01234567890").unwrap();
        assert!(!same_template(
            &path("a.md"),
            &path("d.md"),
            &mut budget(40)
        ));
    }
}
