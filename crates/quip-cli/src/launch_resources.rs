//! The invocation's resources. Relative arguments use this process's
//! directory even if we subsequently open a chat stored somewhere else.
use crate::diagnostics::Failure;
use quip_tools::{extension::validate_extension_name, resources::launch_system_prompt};
use quip_types::{LaunchExtensions, LaunchResources, MAX_SYSTEM_PROMPT_BYTES};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(clap::Args, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResourceArgs {
    /// Add a native extension executable or directory, subject to project approval
    #[arg(
        long = "extension",
        short = 'e',
        value_name = "PATH",
        allow_hyphen_values = true
    )]
    extensions: Vec<String>,
    /// Skip automatic extension discovery (-ne). Explicit extensions still participate
    #[arg(long, overrides_with = "no_extensions")]
    no_extensions: bool,
    /// Add a skill file or directory
    #[arg(long = "skill", value_name = "PATH", allow_hyphen_values = true)]
    skills: Vec<String>,
    /// Skip skill discovery except for --skill paths (-ns)
    #[arg(long, overrides_with = "no_skills")]
    no_skills: bool,
    /// Add a prompt template file or directory
    #[arg(
        long = "prompt-template",
        value_name = "PATH",
        allow_hyphen_values = true
    )]
    templates: Vec<String>,
    /// Skip template discovery except for --prompt-template paths (-np)
    #[arg(long, overrides_with = "no_prompt_templates")]
    no_prompt_templates: bool,
    /// Skip automatic instruction files and project addenda (-nc)
    #[arg(long, overrides_with = "no_context_files")]
    no_context_files: bool,
    /// Replace the base prompt with text or a file's contents
    #[arg(
        long,
        value_name = "TEXT_OR_FILE",
        allow_hyphen_values = true,
        overrides_with = "system_prompt"
    )]
    system_prompt: Option<String>,
    /// Append text or a file's contents to the system prompt, in argument order
    #[arg(
        long = "append-system-prompt",
        value_name = "TEXT_OR_FILE",
        allow_hyphen_values = true
    )]
    append: Vec<String>,
}

impl std::fmt::Debug for ResourceArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceArgs").finish_non_exhaustive()
    }
}

impl ResourceArgs {
    pub fn then(mut self, later: Self) -> Self {
        self.extensions.extend(later.extensions);
        self.no_extensions |= later.no_extensions;
        self.skills.extend(later.skills);
        self.no_skills |= later.no_skills;
        self.templates.extend(later.templates);
        self.no_prompt_templates |= later.no_prompt_templates;
        self.no_context_files |= later.no_context_files;
        self.system_prompt = later.system_prompt.or(self.system_prompt);
        self.append.extend(later.append);
        self
    }

    /// Verify inputs before connecting, importing or changing any chat.
    pub fn resolve(&self, cwd: &Path) -> Result<LaunchResources, Failure> {
        self.read(cwd)
            .map_err(|reason| Failure::new(format!("Error: {reason}")))
    }

    fn read(&self, cwd: &Path) -> Result<LaunchResources, &'static str> {
        if self.append.len() > 128
            || self.skills.len() > 128
            || self.templates.len() > 128
            || self.extensions.len() > 32
        {
            return Err("too many explicit resource arguments");
        }
        let path = |arg: &String| {
            if arg.is_empty() {
                return Err("resource paths must be non-empty");
            }
            let path = cwd.join(quip_runtime::normalize_path(arg));
            let metadata =
                fs::metadata(&path).map_err(|_| "could not inspect explicit resource path")?;
            if !metadata.is_file() && !metadata.is_dir() {
                return Err("a resource path must name a regular file or directory");
            }
            Ok(path)
        };
        let mut selection = LaunchResources {
            exact_session: false,
            no_skills: self.no_skills,
            skills: self.skills.iter().map(path).collect::<Result<_, _>>()?,
            no_prompt_templates: self.no_prompt_templates,
            templates: self.templates.iter().map(path).collect::<Result<_, _>>()?,
            no_context_files: self.no_context_files,
            extensions: LaunchExtensions {
                no_extensions: self.no_extensions,
                paths: extension_files(
                    self.extensions.iter().map(path).collect::<Result<_, _>>()?,
                )?,
            },
            system_prompt: self
                .system_prompt
                .as_deref()
                .map(|value| launch_system_prompt(value, cwd, MAX_SYSTEM_PROMPT_BYTES))
                .transpose()?,
            append_system_prompt: String::new(),
        };
        let budget =
            MAX_SYSTEM_PROMPT_BYTES - selection.system_prompt.as_ref().map_or(0, String::len);
        for value in &self.append {
            let appended = &mut selection.append_system_prompt;
            let available = budget.saturating_sub(appended.len());
            let text = launch_system_prompt(value, cwd, available)?;
            if !text.is_empty() {
                if !appended.is_empty() {
                    appended.push_str("\n\n");
                }
                appended.push_str(&text);
            }
        }
        selection.validate()?;
        Ok(selection)
    }
}

/// Directory arguments contribute their direct executable children in
/// filename order, using the same budgets as the native project scanner.
fn extension_files(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, &'static str> {
    let mut selected = Vec::new();
    let mut remaining = 4096_usize;
    for path in paths {
        let mut files = Vec::new();
        if path.is_dir() {
            let failure = "could not read extension directory";
            for entry in fs::read_dir(path).map_err(|_| failure)? {
                remaining = remaining
                    .checked_sub(1)
                    .ok_or("too many extension directory entries")?;
                let entry = entry.map_err(|_| failure)?;
                let path = entry.path();
                if !entry.file_name().as_encoded_bytes().starts_with(b".") && executable(&path) {
                    files.push(path);
                }
            }
            files.sort();
        } else if executable(&path) {
            files.push(path);
        } else {
            return Err("--extension requires an executable file or directory");
        }
        for file in files {
            let name = file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            validate_extension_name(name)
                .map_err(|_| "extension names use 1 to 32 lowercase letters, digits or hyphens")?;
            if !selected.contains(&file) {
                selected.push(file);
                if selected.len() > 32 {
                    return Err("too many explicit extensions");
                }
            }
        }
    }
    Ok(selected)
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}
