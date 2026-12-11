//! Text instructions and prompt templates scoped to a session's working directory.
mod system_files;
mod template;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use quip_types::{MAX_STORED_TEXT_BYTES, PromptTemplateInfo, ResourceInventory, compat};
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
const MAX_EXTRA_PATHS: usize = 128;
const MAX_DIAGNOSTICS: usize = 64;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ResourceError(&'static str);

#[derive(Clone, Default)]
pub struct ProjectResources {
    instructions: String,
    system_files: SystemPromptFiles,
    inventory: ResourceInventory,
    bodies: BTreeMap<String, String>,
}

impl ProjectResources {
    pub fn load(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        extra_prompts: &[PathBuf],
    ) -> Result<Self, ResourceError> {
        if extra_prompts.len() > MAX_EXTRA_PATHS
            || extra_prompts
                .iter()
                .any(|path| path.as_os_str().len() > 4096)
        {
            return Err(ResourceError(
                "explicit prompt paths exceed the resource limits",
            ));
        }
        let mut resources = Self::load_instructions(cwd, config, compat_agent_dir)?;
        let agent_dir = compat_agent_dir.map(|dir| cwd.join(dir));
        let mut budget = Budget {
            entries: MAX_ENTRIES,
            bytes: MAX_TEMPLATE_CATALOG_BYTES,
            metadata: 1024 * 1024,
        };
        // The upstream package-manager rank places project auto-discovery before user auto-discovery.
        // The resource loader appends additional CLI template paths after those ranked entries.
        let roots = [
            Some(cwd.join(".quip/prompts")),
            Some(cwd.join(compat::PROJECT_DIR).join("prompts")),
            Some(config.join("prompts")),
            agent_dir.map(|p| p.join("prompts")),
        ];
        let mut seen = BTreeSet::new();
        for (path, explicit) in roots
            .into_iter()
            .flatten()
            .map(|p| (p, false))
            .chain(extra_prompts.iter().map(|p| (cwd.join(p), true)))
        {
            if seen.insert((path.clone(), explicit)) {
                resources.collect(&path, explicit, &mut budget);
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
        let mut resources = Self::default();
        let ancestors: Vec<_> = cwd.ancestors().take(129).collect();
        if ancestors.len() > 128 {
            return Err(ResourceError("session path has too many ancestors"));
        }
        // The compatible agent directory may be relative to the captured cwd. Never consult the daemon's HOME.
        let agent_dir = compat_agent_dir.map(|dir| cwd.join(dir));
        let system_files = SystemPromptFiles::discover(cwd, config, agent_dir.as_deref());
        for message in &system_files.diagnostics {
            resources.diagnostic(message.clone());
        }
        // The system prompt files are listed first, in the order the prompt uses them.
        for loaded in [&system_files.system, &system_files.append]
            .into_iter()
            .flatten()
        {
            resources
                .inventory
                .instructions
                .push(loaded.path.to_string_lossy().into_owned());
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
                    .push(loaded.path.to_string_lossy().into_owned()),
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
            let origin = path.to_string_lossy();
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
            // Journaled system sections use JSON. Include the escaping overhead
            // so a control-heavy file cannot exhaust the record budget.
            let bytes = serde_json::to_vec(&section)
                .expect("string section is serializable")
                .len();
            if bytes > remaining {
                resources.warn(&path, "project instructions exceed the combined byte limit");
                continue;
            }
            remaining -= bytes;
            resources.instructions.push_str(&section);
            resources.inventory.instructions.push(origin.into_owned());
        }
        resources.system_files = system_files;
        Ok(resources)
    }

    pub fn instruction_prompt(&self) -> String {
        self.instructions.clone()
    }

    /// The global `SYSTEM.md` text that replaces Quip's base prompt.
    pub fn system_prompt(&self) -> Option<&str> {
        self.system_files.system_prompt()
    }

    /// The global `APPEND_SYSTEM.md` text, which follows the custom prompt.
    pub fn append_prompt(&self) -> Option<&str> {
        self.system_files.append_prompt()
    }

    pub fn manifest(&self) -> ResourceInventory {
        self.inventory.clone()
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
            .split_once(template::js_whitespace)
            .unwrap_or((command, ""));
        self.bodies
            .get(name)
            .map(|body| {
                template::expand(
                    body,
                    args.trim_start_matches(template::js_whitespace),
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
                Err(error) => self.warn(&path, error),
            }
        }
        None
    }

    fn collect(&mut self, path: &Path, explicit: bool, budget: &mut Budget) {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if !explicit && e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => {
                self.warn(path, "could not read prompt path");
                return;
            }
        };
        if meta.is_file() && explicit && markdown(path) {
            self.prompt_file(path, budget);
            return;
        }
        if !meta.is_dir() {
            self.warn(path, "prompt path must be a Markdown file or directory");
            return;
        }
        let ignore = if explicit {
            None
        } else {
            match Self::ignore_rules(path) {
                Ok(rules) => Some(rules),
                Err(message) => {
                    self.warn(path, message);
                    return;
                }
            }
        };
        let Ok(entries) = fs::read_dir(path) else {
            self.warn(path, "could not list prompt directory");
            return;
        };
        let mut files = Vec::new();
        for entry in entries {
            if budget.entries == 0 {
                self.warn(path, "prompt directory entry limit reached");
                return;
            }
            budget.entries -= 1;
            let Ok(entry) = entry else {
                self.warn(path, "could not read directory entry");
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
            self.prompt_file(&file, budget);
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

    fn prompt_file(&mut self, path: &Path, budget: &mut Budget) {
        let Some(name) = path.file_stem().and_then(|p| p.to_str()) else {
            self.warn(path, "invalid UTF-8 in prompt template name");
            return;
        };
        if let Some(winner) = self
            .inventory
            .templates
            .iter()
            .find(|info| info.name == name)
        {
            if Path::new(&winner.path) != path {
                self.warn(
                    path,
                    &format!("prompt /{name} already loaded from {}", winner.path),
                );
            }
            return;
        }
        if self.bodies.len() >= MAX_TEMPLATES || budget.bytes == 0 {
            self.warn(path, "prompt catalog limit reached");
            return;
        }
        let raw = match read_text(path, budget.bytes.min(MAX_TEMPLATE_BYTES)) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                self.warn(path, "prompt template disappeared");
                return;
            }
            Err(error) => {
                self.warn(path, error);
                return;
            }
        };
        budget.bytes -= raw.len();
        match template::parse(&raw) {
            Ok((description, argument_hint, body)) => {
                let info = PromptTemplateInfo {
                    name: name.to_owned(),
                    path: path.to_string_lossy().into_owned(),
                    description,
                    argument_hint,
                };
                // Bound the actual wire size, including escapes in user-authored metadata.
                let size = serde_json::to_vec(&info)
                    .expect("string metadata is serializable")
                    .len();
                if size > budget.metadata {
                    self.warn(path, "prompt metadata exceeds the catalog byte limit");
                    return;
                }
                budget.metadata -= size;
                self.inventory.templates.push(info);
                self.bodies.insert(name.to_owned(), body);
            }
            Err(message) => self.warn(path, message),
        }
    }

    fn warn(&mut self, path: &Path, message: &str) {
        self.diagnostic(format!("{}: {message}", path.display()));
    }

    fn diagnostic(&mut self, message: String) {
        if self.inventory.diagnostics.len() < MAX_DIAGNOSTICS {
            self.inventory.diagnostics.push(message);
        }
    }
}

struct Budget {
    entries: usize,
    bytes: usize,
    metadata: usize,
}

fn markdown(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "md")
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
