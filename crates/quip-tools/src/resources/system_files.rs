//! The `SYSTEM.md` and `APPEND_SYSTEM.md` prompt files.
//!
//! The global files come from the Quip config directory, then the compatible agent
//! directory; the first candidate that exists and loads is the only one used.
//! A project may add an `APPEND_SYSTEM.md`, read like any other project
//! instruction file. A project `SYSTEM.md` is never used: it would replace
//! Quip's product policy, so discovery reports it instead.
use super::read_text;
use quip_types::compat;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Each file is limited like the custom system prompt in settings, to 1 MiB.
pub const MAX_SYSTEM_FILE_BYTES: usize = quip_types::MAX_SYSTEM_PROMPT_BYTES;

const PROJECT_SYSTEM: &str =
    "a project SYSTEM.md is not used; put project guidance in AGENTS.md or APPEND_SYSTEM.md";

/// The text of one discovered prompt file, without a leading byte order mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedText {
    pub path: PathBuf,
    pub text: String,
}

impl LoadedText {
    /// The text this file contributes. An empty or whitespace-only file
    /// contributes nothing, although it still shadows later candidates.
    pub fn contribution(&self) -> Option<&str> {
        (!self.text.trim().is_empty()).then_some(self.text.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemPromptFiles {
    /// The global `SYSTEM.md`, which replaces Quip's base prompt.
    pub system: Option<LoadedText>,
    /// The global `APPEND_SYSTEM.md`, appended after the custom prompt.
    pub append: Option<LoadedText>,
    /// The project `APPEND_SYSTEM.md`, the first project instruction entry.
    pub project_append: Option<LoadedText>,
    /// The path and reason for each skipped candidate and unused project file.
    pub diagnostics: Vec<(PathBuf, &'static str)>,
}

impl SystemPromptFiles {
    /// `compat_agent_dir` must already be resolved against `cwd`. Discovery reads
    /// only these fixed paths and never walks a directory.
    pub fn discover(cwd: &Path, config: &Path, compat_agent_dir: Option<&Path>) -> Self {
        Self::selected(cwd, config, compat_agent_dir, &Default::default())
    }

    pub(super) fn selected(
        cwd: &Path,
        config: &Path,
        compat_agent_dir: Option<&Path>,
        launch: &quip_types::LaunchResources,
    ) -> Self {
        let globals: Vec<&Path> = std::iter::once(config).chain(compat_agent_dir).collect();
        let mut files = Self::default();
        if launch.system_prompt.is_none() {
            files.system = files.first(globals.iter().map(|dir| dir.join("SYSTEM.md")));
        }
        files.append = files.first(globals.iter().map(|dir| dir.join("APPEND_SYSTEM.md")));
        if launch.no_context_files {
            return files;
        }
        // With the home directory as cwd, `<cwd>/.quip` is the config
        // directory. Its files are global and are not read twice.
        let projects: Vec<PathBuf> = [cwd.join(".quip"), cwd.join(compat::PROJECT_DIR)]
            .into_iter()
            .filter(|dir| !globals.iter().any(|global| same_directory(dir, global)))
            .collect();
        files.project_append = files.first(projects.iter().map(|dir| dir.join("APPEND_SYSTEM.md")));
        // Any entry that `existsSync` would find is reported, including a
        // directory or another non-regular file that a read would be tried on.
        for path in projects.iter().map(|dir| dir.join("SYSTEM.md")) {
            if fs::metadata(&path).is_ok() {
                files.warn(&path, PROJECT_SYSTEM);
            }
        }
        files
    }

    /// The replacement for Quip's base prompt, if a global `SYSTEM.md` has text.
    pub fn system_prompt(&self) -> Option<&str> {
        self.system.as_ref().and_then(LoadedText::contribution)
    }

    /// The global addendum, if a global `APPEND_SYSTEM.md` has text.
    pub fn append_prompt(&self) -> Option<&str> {
        self.append.as_ref().and_then(LoadedText::contribution)
    }

    fn first(&mut self, candidates: impl IntoIterator<Item = PathBuf>) -> Option<LoadedText> {
        for path in candidates {
            match read_text(&path, MAX_SYSTEM_FILE_BYTES) {
                Ok(Some(text)) => {
                    let text = match text.strip_prefix('\u{feff}') {
                        Some(rest) => rest.to_owned(),
                        None => text,
                    };
                    return Some(LoadedText { path, text });
                }
                Ok(None) => {}
                Err(reason) => self.warn(&path, reason),
            }
        }
        None
    }

    fn warn(&mut self, path: &Path, message: &'static str) {
        self.diagnostics.push((path.to_owned(), message));
    }
}

fn same_directory(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}
