//! The upstream theme registry: theme files from `theme_paths`, the theme directories and `--theme`,
//! loaded in the upstream precedence order (`resource-loader.js` `loadThemes` and `dedupeThemes`,
//! `package-manager.js` `resourcePrecedenceRank`), and the upstream lookup of a theme by name
//! (`theme.js` `loadTheme`, `loadThemeJson` and `getAvailableThemesWithPaths`).
//!
//! The first file to define a name wins, and later ones are reported as collisions. Reads are
//! blocking and bounded: 256 KiB per file, 256 theme files per directory and 4 MiB per load.

mod discovery;

use super::{BUILTINS, ResolvedTheme, builtin, file, js_trim};
use quip_types::compat::PROJECT_DIR;
use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

/// The generated theme. Its name is reserved: a file of that name never replaces it.
pub(crate) const SYSTEM: &str = "system";
/// Theme files read from one directory, past which the rest are skipped (Quip's bound).
pub(crate) const MAX_DIRECTORY_FILES: usize = 256;
/// Bytes of theme files read by one load, past which the rest are skipped (Quip's bound).
pub(crate) const MAX_LOAD_BYTES: u64 = 4 * 1024 * 1024;

const MISSING_PATH: &str = "theme path does not exist";
const NOT_JSON: &str = "theme path is not a json file";
const DIRECTORY_FULL: &str =
    "theme directory holds more than 256 theme files; the rest are skipped";
const LOAD_FULL: &str =
    "theme files exceed 4 MiB in total; this file and the theme files after it are skipped";

// The upstream source labels (`getDisplaySourceInfo`), which head a theme's paths under
// `[Theme conflicts]`.
/// A `theme_paths` file, or a `--theme` file under a theme directory.
const LABEL_USER: &str = "user";
/// A file that a theme directory's scan found.
const LABEL_DIRECTORY: &str = "auto (user)";
/// A `--theme` file under `themes` in the working directory's `.quip` or legacy project
/// directory.
pub(crate) const LABEL_PROJECT: &str = "project";
/// Any other `--theme` file.
pub(crate) const LABEL_TEMPORARY: &str = "path (temp)";

/// Where the registry looks for theme files.
pub(crate) struct Sources<'a> {
    /// Quip's config directory. Relative `theme_paths` entries start here, and its `themes`
    /// directory is the first theme directory.
    pub config: &'a Path,
    /// The compatible agent directory, whose `themes` directory is the second theme directory.
    pub agent_dir: Option<&'a Path>,
    /// The directory a leading `~` names.
    pub home: Option<&'a Path>,
    /// Where relative `--theme` paths start. A `--theme` file under `themes` in its `.quip`
    /// or legacy project directory is labelled `project`, as upstream labels its project
    /// directory's.
    pub cwd: &'a Path,
    /// `theme_paths` from settings, as written.
    pub settings: &'a [PathBuf],
    /// `--theme` paths, as given.
    pub cli: &'a [PathBuf],
    /// `--no-themes`: load neither `theme_paths` nor the theme directories. As in upstream, a theme in
    /// a theme directory can still be chosen by its file name and is still listed.
    pub no_themes: bool,
}

/// A theme file that loaded and defines a name no earlier file defined.
#[derive(Debug)]
pub(crate) struct Registered {
    pub name: String,
    pub path: PathBuf,
    /// The upstream label for where the file came from.
    pub label: &'static str,
    pub theme: ResolvedTheme,
}

/// Later files defining a name an earlier file already defined. Upstream lists them under the winner.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Collision {
    pub name: String,
    pub winner: PathBuf,
    pub losers: Vec<PathBuf>,
}

/// A theme path that loaded nothing, and why.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Warning {
    pub path: PathBuf,
    pub message: String,
}

/// A loaded theme file and the upstream label for where it came from, in the shape of mcp MR11's
/// `ClientSource`. As in upstream, it labels each diagnostic path at or under it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ThemeSource<'a> {
    pub path: &'a Path,
    pub label: &'static str,
}

/// One of the upstream theme diagnostics (`ResourceDiagnostic`), in the shape of mcp MR11's: a path
/// that loaded nothing, with why, or a name collision with its winner and one skipped file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ThemeDiagnostic<'a> {
    pub path: &'a Path,
    pub message: String,
    pub collision: Option<ThemeCollision<'a>>,
}

/// The files of a name collision, as the upstream `ResourceCollision` names them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ThemeCollision<'a> {
    pub name: &'a str,
    pub winner_path: &'a Path,
    pub loser_path: &'a Path,
}

/// A `.json` file in a theme directory, which upstream loads by its file name.
#[derive(Debug)]
struct Named {
    /// The file name without `.json`.
    stem: String,
    /// The theme, or why it failed, with errors labelled by `stem` as upstream labels them.
    theme: Result<ResolvedTheme, String>,
}

/// What a theme name selects.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Found<'a> {
    /// The theme generated from the terminal's colors.
    System,
    Theme(&'a ResolvedTheme),
}

/// The themes one load found, with the upstream diagnostics for the rest.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    themes: Vec<Registered>,
    /// Files of the theme directories, the config directory's first.
    named: Vec<Named>,
    collisions: Vec<Collision>,
    warnings: Vec<Warning>,
    /// The theme directories, the config directory's first.
    directories: Vec<PathBuf>,
}

/// The upstream built-in `dark` and `light`, parsed once.
fn builtins() -> &'static [(&'static str, ResolvedTheme)] {
    static BUILT: LazyLock<Vec<(&'static str, ResolvedTheme)>> = LazyLock::new(|| {
        BUILTINS
            .iter()
            .map(|(name, _)| (*name, builtin(name).expect("built-in theme")))
            .collect()
    });
    &BUILT
}

impl Registry {
    /// The upstream `loadTheme`: `system` is reserved; then a loaded file of that name; then the
    /// built-in `dark` or `light`; then `<name>.json` in a theme directory, read even under
    /// `--no-themes`. The error is the upstream reason for falling back to `system`.
    pub(crate) fn find(&self, name: &str) -> Result<Found<'_>, String> {
        if name == SYSTEM {
            return Ok(Found::System);
        }
        if let Some(entry) = self.themes.iter().find(|entry| entry.name == name) {
            return Ok(Found::Theme(&entry.theme));
        }
        if let Some((_, theme)) = builtins().iter().find(|(builtin, _)| *builtin == name) {
            return Ok(Found::Theme(theme));
        }
        match self.named.iter().find(|named| named.stem == name) {
            Some(named) => named.theme.as_ref().map(Found::Theme).map_err(Clone::clone),
            None => Err(format!("Theme not found: {name}")),
        }
    }

    /// The upstream theme watcher's `registeredThemes.set`: from now on `name` selects `theme`, the
    /// watched file read again, wherever the theme it selected before came from.
    pub(crate) fn replace(&mut self, name: &str, theme: ResolvedTheme) {
        if let Some(entry) = self.themes.iter_mut().find(|entry| entry.name == name) {
            entry.theme = theme;
        } else if let Some(named) = self.named.iter_mut().find(|named| named.stem == name) {
            named.theme = Ok(theme);
        } else {
            self.named.push(Named {
                stem: name.to_owned(),
                theme: Ok(theme),
            });
        }
    }

    /// The theme directories, `themes` under the config directory first, then the compatible agent
    /// directory's, where the upstream watcher looks for the file of the theme shown.
    pub(crate) fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    /// The upstream `getAvailableThemesWithPaths`: `system` first, then every other name once, sorted
    /// without regard to case and then by code point (upstream uses `localeCompare`).
    pub(crate) fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        let mut seen = HashSet::from([SYSTEM]);
        let candidates = builtins()
            .iter()
            .map(|(name, _)| *name)
            .chain(
                self.named
                    .iter()
                    .filter_map(|named| named.theme.as_ref().ok())
                    .map(|theme| theme.name.as_str()),
            )
            .chain(self.themes.iter().map(|entry| entry.name.as_str()));
        for name in candidates {
            if seen.insert(name) {
                names.push(name);
            }
        }
        names.sort_by(|a, b| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });
        names.insert(0, SYSTEM);
        names
    }

    /// The loaded theme files, in precedence order.
    pub(crate) fn themes(&self) -> &[Registered] {
        &self.themes
    }

    /// Names defined by more than one file, in the order the first collision of each was found.
    #[cfg(test)]
    pub(crate) fn collisions(&self) -> &[Collision] {
        &self.collisions
    }

    /// Theme paths that loaded nothing, in load order.
    #[cfg(test)]
    pub(crate) fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Whether the listing shows a `[Theme conflicts]` section.
    #[cfg(test)]
    pub(crate) fn has_diagnostics(&self) -> bool {
        !self.collisions.is_empty() || !self.warnings.is_empty()
    }

    /// Every loaded theme file with its label, as upstream adds each loaded theme to the sources
    /// that label its listing's diagnostics.
    pub(crate) fn sources(&self) -> impl Iterator<Item = ThemeSource<'_>> {
        self.themes.iter().map(|entry| ThemeSource {
            path: &entry.path,
            label: entry.label,
        })
    }

    /// The upstream theme diagnostics: each path that loaded nothing, in load order, then a collision
    /// for each file that a name's first file kept from loading, grouped by name in the order
    /// upstream lists them.
    pub(crate) fn diagnostics(&self) -> Vec<ThemeDiagnostic<'_>> {
        let warnings = self.warnings.iter().map(|warning| ThemeDiagnostic {
            path: &warning.path,
            message: warning.message.clone(),
            collision: None,
        });
        let collisions = self.collisions.iter().flat_map(|collision| {
            collision.losers.iter().map(move |loser| ThemeDiagnostic {
                path: loser,
                message: format!("name \"{}\" collision", collision.name),
                collision: Some(ThemeCollision {
                    name: &collision.name,
                    winner_path: &collision.winner,
                    loser_path: loser,
                }),
            })
        });
        warnings.chain(collisions).collect()
    }
}

/// What a directory scan reports under `[Theme conflicts]`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Report {
    /// Nothing, as the upstream resource discovery reports nothing for a `theme_paths` directory.
    Nothing,
    /// Only Quip's file cap. The upstream discovery of its theme directory ignores read errors, such as
    /// a `themes` that is a file or cannot be read.
    Cap,
    /// Read errors and the cap, as the upstream `loadThemesFromDir` reports a `--theme` directory.
    All,
}

/// A path to load, in precedence order.
struct Candidate {
    path: PathBuf,
    /// The upstream label for the files loaded from it, or `None` for a `--theme` path, whose files
    /// each take the label upstream finds for them ([`Labels::flag_label`]).
    label: Option<&'static str>,
    /// A path upstream checks before loading: missing, a directory, a `.json` file or neither. The
    /// files of a directory entry in `theme_paths` and of the theme directories are known
    /// `.json` files.
    checked: bool,
}

/// One file's theme, or why it failed with the bytes read, which upstream parses again under another
/// label when the file is chosen by name.
#[derive(Clone)]
struct Parsed {
    theme: Result<ResolvedTheme, String>,
    bytes: Option<Vec<u8>>,
}

/// Reads theme files within the load's byte budget.
struct Loader {
    budget: u64,
    exhausted: bool,
    warnings: Vec<Warning>,
}

impl Loader {
    /// Read and parse one file, labelled by its path. `None` once the budget is spent.
    fn load(&mut self, path: &Path) -> Option<Parsed> {
        if self.exhausted {
            return None;
        }
        let size = fs::metadata(path).map_or(0, |metadata| metadata.len());
        let charge = size.min(file::MAX_FILE_BYTES + 1);
        if charge > self.budget {
            self.exhausted = true;
            self.warnings.push(Warning {
                path: path.to_owned(),
                message: LOAD_FULL.into(),
            });
            return None;
        }
        let read = file::read(path);
        self.budget -= read
            .as_ref()
            .map_or(charge, |bytes| bytes.len() as u64)
            .min(self.budget);
        Some(match read {
            Ok(bytes) => match file::parse(&path.to_string_lossy(), &bytes) {
                Ok(theme) => Parsed {
                    theme: Ok(theme),
                    bytes: None,
                },
                Err(error) => Parsed {
                    theme: Err(error),
                    bytes: Some(bytes),
                },
            },
            Err(error) => Parsed {
                theme: Err(error),
                bytes: None,
            },
        })
    }

    /// The `.json` regular files of a directory, symlinks followed, sorted by name, at most
    /// [`MAX_DIRECTORY_FILES`]. Automatic discovery skips hidden and ignored files.
    fn directory(&mut self, dir: &Path, automatic: bool, report: Report) -> Vec<PathBuf> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if report == Report::All && error.kind() != std::io::ErrorKind::NotFound {
                    self.warnings.push(Warning {
                        path: dir.to_owned(),
                        message: error.to_string(),
                    });
                }
                return Vec::new();
            }
        };
        let mut names: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| {
                let name = name.as_encoded_bytes();
                name.ends_with(b".json") && !(automatic && name.starts_with(b"."))
            })
            .collect();
        names.sort();
        let rules = automatic.then(|| {
            let mut remaining = file::MAX_FILE_BYTES;
            discovery::ignores(dir, &mut remaining)
        });
        let mut files = Vec::new();
        for name in names {
            let path = dir.join(name);
            if rules
                .as_ref()
                .is_some_and(|rules| rules.matched(&path, false).is_ignore())
                || !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file())
            {
                continue;
            }
            if files.len() == MAX_DIRECTORY_FILES {
                if report != Report::Nothing {
                    self.warnings.push(Warning {
                        path: dir.to_owned(),
                        message: DIRECTORY_FULL.into(),
                    });
                }
                break;
            }
            files.push(path);
        }
        files
    }
}

/// Load every theme the sources name.
pub(crate) fn build(sources: &Sources) -> Registry {
    let mut loader = Loader {
        budget: MAX_LOAD_BYTES,
        exhausted: false,
        warnings: Vec::new(),
    };
    let theme_dirs: Vec<PathBuf> = std::iter::once(sources.config.join("themes"))
        .chain(sources.agent_dir.map(|dir| dir.join("themes")))
        .collect();

    // The upstream resolved resources: `theme_paths` entries (rank 2), then the theme directories
    // (rank 3), each file once. Upstream resolves them under `--no-themes` too, where they load
    // nothing but still label `--theme` files.
    let mut resolved = Vec::new();
    let (filters, roots) = discovery::Filters::split(sources.settings);
    for entry in roots {
        let path = resolve(entry, sources.config, sources.home);
        let Ok(metadata) = fs::metadata(&path) else {
            // Upstream skips settings entries that do not exist.
            continue;
        };
        if metadata.is_dir() {
            for path in discovery::configured(&path) {
                resolved.push(candidate(path, Some(LABEL_USER), false));
            }
        } else if metadata.is_file() {
            resolved.push(candidate(path, Some(LABEL_USER), true));
        }
    }
    let report = if sources.no_themes {
        Report::Nothing
    } else {
        Report::Cap
    };
    for dir in &theme_dirs {
        for path in loader.directory(dir, true, report) {
            resolved.push(candidate(path, Some(LABEL_DIRECTORY), false));
        }
    }
    let mut seen = HashSet::new();
    resolved.retain(|candidate| seen.insert(identity(&candidate.path)));
    let labels = Labels {
        resolved: resolved
            .iter()
            .filter_map(|candidate| Some((candidate.path.clone(), candidate.label?)))
            .collect(),
        user: theme_dirs.clone(),
        project: [".quip", PROJECT_DIR]
            .iter()
            .map(|dir| sources.cwd.join(dir).join("themes"))
            .collect(),
    };
    // Keep the labels and precedence of disabled files, but let a
    // subsequent explicit flag load one that discovery filtered out.
    let mut candidates = resolved;
    candidates.retain(|candidate| {
        let enabled =
            !sources.no_themes && filters.enabled(&candidate.path, sources.config, candidate.label);
        if !enabled {
            seen.remove(&identity(&candidate.path));
        }
        enabled
    });
    // `--theme` paths load last, except one already loaded.
    for entry in sources.cli {
        let path = resolve(entry, sources.cwd, sources.home);
        if seen.insert(identity(&path)) {
            candidates.push(candidate(path, None, true));
        }
    }

    // The upstream `loadThemes`.
    let mut loaded: Vec<(PathBuf, &'static str, ResolvedTheme)> = Vec::new();
    let mut parsed: Vec<(PathBuf, Parsed)> = Vec::new();
    let mut load = |loader: &mut Loader, path: PathBuf, label: &'static str| {
        let Some(result) = loader.load(&path) else {
            return;
        };
        match &result.theme {
            Ok(theme) => loaded.push((path.clone(), label, theme.clone())),
            Err(message) => loader.warnings.push(Warning {
                path: path.clone(),
                message: message.clone(),
            }),
        }
        parsed.push((path, result));
    };
    for Candidate {
        path,
        label,
        checked,
    } in candidates
    {
        let label_of = |file: &Path| label.unwrap_or_else(|| labels.flag_label(file));
        if !checked {
            let label = label_of(&path);
            load(&mut loader, path, label);
            continue;
        }
        match fs::metadata(&path) {
            Err(_) => loader.warnings.push(Warning {
                path,
                message: MISSING_PATH.into(),
            }),
            Ok(metadata) if metadata.is_dir() => {
                for file in loader.directory(&path, false, Report::All) {
                    let label = label_of(&file);
                    load(&mut loader, file, label);
                }
            }
            Ok(metadata)
                if metadata.is_file()
                    && path.as_os_str().as_encoded_bytes().ends_with(b".json") =>
            {
                let label = label_of(&path);
                load(&mut loader, path, label);
            }
            Ok(_) => loader.warnings.push(Warning {
                path,
                message: NOT_JSON.into(),
            }),
        }
    }

    // The upstream `dedupeThemes`: the first file of each name wins.
    let mut themes: Vec<Registered> = Vec::new();
    let mut collisions: Vec<Collision> = Vec::new();
    for (path, label, theme) in loaded {
        let Some(winner) = themes.iter().find(|entry| entry.name == theme.name) else {
            themes.push(Registered {
                name: theme.name.clone(),
                path,
                label,
                theme,
            });
            continue;
        };
        match collisions
            .iter_mut()
            .find(|collision| collision.name == theme.name)
        {
            Some(collision) => collision.losers.push(path),
            None => collisions.push(Collision {
                name: theme.name,
                winner: winner.path.clone(),
                losers: vec![path],
            }),
        }
    }

    // Upstream reads its theme directory again when a theme is chosen by name, so these files count
    // even under `--no-themes`, and a broken one fails with its name as the label.
    let mut named = Vec::new();
    for dir in &theme_dirs {
        for path in loader.directory(dir, false, Report::Nothing) {
            let Some(stem) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".json"))
                .map(str::to_owned)
            else {
                continue;
            };
            let done = parsed
                .iter()
                .find(|(parsed, _)| *parsed == path)
                .map(|(_, result)| result.clone());
            let Some(result) = done.or_else(|| loader.load_quietly(&path)) else {
                continue;
            };
            let theme = match result.bytes {
                Some(bytes) => file::parse(&stem, &bytes),
                None => result.theme,
            };
            named.push(Named { stem, theme });
        }
    }

    Registry {
        themes,
        named,
        collisions,
        warnings: loader.warnings,
        directories: theme_dirs,
    }
}

impl Loader {
    /// [`Loader::load`] without reporting a spent budget.
    fn load_quietly(&mut self, path: &Path) -> Option<Parsed> {
        let warnings = self.warnings.len();
        let loaded = self.load(path);
        self.warnings.truncate(warnings);
        loaded
    }
}

/// What upstream labels a `--theme` file by.
struct Labels {
    /// The upstream `metadataByPath`: each resolved `theme_paths` and theme directory file with its
    /// label, the first file at a path first.
    resolved: Vec<(PathBuf, &'static str)>,
    /// The theme directories, whose files are `user`.
    user: Vec<PathBuf>,
    /// The working directory's `themes` directories, whose files are `project`.
    project: Vec<PathBuf>,
}

impl Labels {
    /// The upstream label for a `--theme` file (`findSourceInfoForPath`, then
    /// `getDefaultSourceInfoForPath`): the label of the resolved file at the same path, as
    /// written; else `user` anywhere under a theme directory, `project` under the working
    /// directory's, and `path (temp)` elsewhere.
    fn flag_label(&self, path: &Path) -> &'static str {
        if let Some((_, label)) = self.resolved.iter().find(|(known, _)| known == path) {
            return label;
        }
        if self.user.iter().any(|dir| path.starts_with(dir)) {
            LABEL_USER
        } else if self.project.iter().any(|dir| path.starts_with(dir)) {
            LABEL_PROJECT
        } else {
            LABEL_TEMPORARY
        }
    }
}

fn candidate(path: PathBuf, label: Option<&'static str>, checked: bool) -> Candidate {
    Candidate {
        path,
        label,
        checked,
    }
}

/// The upstream `resolvePath` with `trim`: trim the entry as JavaScript does, expand a leading `~`,
/// start a relative path at `base`, and resolve `.` and `..` without reading the file system.
pub(crate) fn resolve(entry: &Path, base: &Path, home: Option<&Path>) -> PathBuf {
    let entry = match entry.to_str() {
        Some(text) => {
            let text = js_trim(text);
            match (text, text.strip_prefix("~/"), home) {
                ("~", _, Some(home)) => home.to_owned(),
                (_, Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(text),
            }
        }
        None => entry.to_owned(),
    };
    let mut resolved = PathBuf::new();
    for component in base.join(entry).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            component => resolved.push(component),
        }
    }
    resolved
}

/// The upstream `getResourcePathKey`: the path with symlinks resolved, or as given when it cannot be.
fn identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of the upstream `dark` theme under another name.
    fn theme(name: &str) -> String {
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = name.into();
        document.to_string()
    }

    struct Fixture {
        root: tempfile::TempDir,
        settings: Vec<PathBuf>,
        cli: Vec<PathBuf>,
        no_themes: bool,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["config/themes", "agent/themes", "home", "cwd"] {
                fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            Self {
                root,
                settings: Vec::new(),
                cli: Vec::new(),
                no_themes: false,
            }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            path
        }

        fn build(&self) -> Registry {
            build(&Sources {
                config: &self.path("config"),
                agent_dir: Some(&self.path("agent")),
                home: Some(&self.path("home")),
                cwd: &self.path("cwd"),
                settings: &self.settings,
                cli: &self.cli,
                no_themes: self.no_themes,
            })
        }
    }

    /// The label of the theme loaded from `path`.
    fn label<'a>(registry: &'a Registry, path: &Path) -> Option<&'a str> {
        registry
            .sources()
            .find(|source| source.path == path)
            .map(|source| source.label)
    }

    fn source(registry: &Registry, name: &str) -> Option<PathBuf> {
        registry
            .themes()
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.path.clone())
    }

    #[test]
    fn theme_paths_beat_the_config_directory_which_beats_the_agent_directory_and_then_theme_flags()
    {
        let mut fixture = Fixture::new();
        let settings = fixture.write("home/mine/one.json", &theme("one"));
        let config = fixture.write("config/themes/a.json", &theme("one"));
        let config_two = fixture.write("config/themes/b.json", &theme("two"));
        let agent = fixture.write("agent/themes/a.json", &theme("two"));
        let agent_three = fixture.write("agent/themes/b.json", &theme("three"));
        let cli = fixture.write("cwd/flag.json", &theme("three"));
        let cli_four = fixture.write("cwd/four.json", &theme("four"));
        fixture.settings = vec!["~/mine".into()];
        fixture.cli = vec!["flag.json".into(), "four.json".into()];
        let registry = fixture.build();
        let names: Vec<_> = registry.themes().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["one", "two", "three", "four"]);
        assert_eq!(source(&registry, "one"), Some(settings.clone()));
        assert_eq!(source(&registry, "two"), Some(config_two.clone()));
        assert_eq!(source(&registry, "three"), Some(agent_three.clone()));
        assert_eq!(source(&registry, "four"), Some(cli_four));
        assert_eq!(
            registry.collisions(),
            [
                Collision {
                    name: "one".into(),
                    winner: settings.clone(),
                    losers: vec![config],
                },
                Collision {
                    name: "two".into(),
                    winner: config_two.clone(),
                    losers: vec![agent],
                },
                Collision {
                    name: "three".into(),
                    winner: agent_three.clone(),
                    losers: vec![cli],
                },
            ]
        );
        assert_eq!(label(&registry, &settings), Some("user"));
        assert_eq!(label(&registry, &config_two), Some("auto (user)"));
        assert_eq!(label(&registry, &agent_three), Some("auto (user)"));
        assert!(registry.warnings().is_empty());
    }

    #[test]
    fn missing_settings_entries_are_silent_and_a_missing_theme_flag_warns_in_lowercase() {
        let mut fixture = Fixture::new();
        let notes = fixture.write("home/notes.txt", "not a theme");
        fixture.settings = vec![
            "absent".into(),
            "~/absent.json".into(),
            "  ~/notes.txt  ".into(),
        ];
        fixture.cli = vec!["nope.json".into(), notes.clone()];
        let registry = fixture.build();
        assert!(registry.themes().is_empty());
        assert_eq!(
            registry.warnings(),
            [
                Warning {
                    path: notes.clone(),
                    message: "theme path is not a json file".into(),
                },
                Warning {
                    path: fixture.path("cwd/nope.json"),
                    message: "theme path does not exist".into(),
                },
            ]
        );
    }

    #[test]
    fn a_custom_dark_replaces_the_built_in_and_a_custom_system_never_loads() {
        let fixture = Fixture::new();
        fixture.write("config/themes/dark.json", &theme("dark"));
        let mut custom: serde_json::Value = serde_json::from_str(&theme("system")).unwrap();
        custom["colors"]["accent"] = "#123456".into();
        fixture.write("config/themes/system.json", &custom.to_string());
        let registry = fixture.build();
        let Ok(Found::Theme(dark)) = registry.find("dark") else {
            panic!("dark did not load");
        };
        assert!(std::ptr::eq(dark, &registry.themes()[0].theme));
        assert!(matches!(registry.find("system"), Ok(Found::System)));
        assert!(matches!(registry.find("light"), Ok(Found::Theme(_))));
        assert!(!registry.has_diagnostics());
        assert_eq!(
            registry.find("absent").unwrap_err(),
            "Theme not found: absent"
        );
    }

    #[test]
    fn later_files_of_a_name_collide_with_the_first() {
        let mut fixture = Fixture::new();
        let first = fixture.write("config/themes/a.json", &theme("solarized"));
        let second = fixture.write("agent/themes/a.json", &theme("solarized"));
        let third = fixture.write("cwd/dir/x.json", &theme("solarized"));
        fixture.write("cwd/dir/y.json", &theme("other"));
        fixture.cli = vec!["dir".into()];
        let registry = fixture.build();
        assert_eq!(
            registry.collisions(),
            [Collision {
                name: "solarized".into(),
                winner: first.clone(),
                losers: vec![second.clone(), third.clone()],
            }]
        );
        assert_eq!(label(&registry, &first), Some("auto (user)"));
        // The upstream diagnostics carry one collision for each skipped file.
        let diagnostics = registry.diagnostics();
        let collision = |loser| ThemeDiagnostic {
            path: loser,
            message: "name \"solarized\" collision".into(),
            collision: Some(ThemeCollision {
                name: "solarized",
                winner_path: &first,
                loser_path: loser,
            }),
        };
        assert_eq!(diagnostics, [collision(&second), collision(&third)]);
        assert!(source(&registry, "other").is_some());
    }

    #[test]
    fn no_themes_loads_only_theme_flags_but_the_directories_still_list_and_resolve() {
        let mut fixture = Fixture::new();
        fixture.write("home/mine.json", &theme("mine"));
        fixture.write("config/themes/configured.json", &theme("Configured"));
        fixture.write("agent/themes/agent-file.json", &theme("from-agent"));
        fixture.write("config/themes/broken.json", "{\"name\": \"broken\"}");
        fixture.write("cwd/flag.json", &theme("flag"));
        fixture.settings = vec!["~/mine.json".into()];
        fixture.cli = vec!["flag.json".into()];
        fixture.no_themes = true;
        let registry = fixture.build();
        let names: Vec<_> = registry.themes().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["flag"]);
        assert!(!registry.has_diagnostics());
        assert_eq!(
            registry.names(),
            [
                "system",
                "Configured",
                "dark",
                "flag",
                "from-agent",
                "light"
            ]
        );
        // Upstream finds a theme directory's file by its file name, not the name inside it.
        assert!(
            matches!(registry.find("configured"), Ok(Found::Theme(theme)) if theme.name == "Configured")
        );
        assert!(
            matches!(registry.find("agent-file"), Ok(Found::Theme(theme)) if theme.name == "from-agent")
        );
        assert!(matches!(registry.find("mine"), Err(error) if error == "Theme not found: mine"));
        let error = registry.find("broken").unwrap_err();
        assert!(error.starts_with("Invalid theme \"broken\":\n"), "{error}");
    }

    #[test]
    fn a_broken_theme_directory_file_is_reported_under_its_path() {
        let fixture = Fixture::new();
        let broken = fixture.write("config/themes/broken.json", "{\"name\": ");
        let registry = fixture.build();
        let [warning] = registry.warnings() else {
            panic!("{:?}", registry.warnings());
        };
        assert_eq!(warning.path, broken);
        let label = broken.to_string_lossy();
        assert!(
            warning
                .message
                .starts_with(&format!("Failed to parse theme {label}: ")),
            "{}",
            warning.message
        );
        // By name, upstream labels the same failure with the name.
        let error = registry.find("broken").unwrap_err();
        assert!(
            error.starts_with("Failed to parse theme broken: "),
            "{error}"
        );
    }

    #[test]
    fn directories_load_sorted_json_files_and_follow_symlinks_to_files() {
        let mut fixture = Fixture::new();
        fixture.write("home/set/b.json", &theme("b"));
        fixture.write("home/set/a.json", &theme("a"));
        fixture.write("home/set/.hidden.json", &theme("hidden"));
        fixture.write("home/set/notes.txt", "x");
        fixture.write("home/set/nested/c.json", &theme("c"));
        let target = fixture.write("home/elsewhere/linked.json", &theme("linked"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, fixture.path("home/set/link.json")).unwrap();
            std::os::unix::fs::symlink(
                fixture.path("home/set/nested"),
                fixture.path("home/set/dir.json"),
            )
            .unwrap();
        }
        fixture.write("cwd/flags/.dot.json", &theme("dot"));
        fixture.write("cwd/flags/.ignore", "*.json\n");
        fixture.write("cwd/flags/nested/other.json", &theme("other"));
        fixture.settings = vec!["~/set".into()];
        fixture.cli = vec!["flags".into()];
        let registry = fixture.build();
        let names: Vec<_> = registry.themes().iter().map(|e| e.name.as_str()).collect();
        // The linked directory sorts before the linked file. The flag scans only its
        // immediate files, including dot files, without consulting ignore files.
        #[cfg(unix)]
        assert_eq!(names, ["a", "b", "c", "linked", "dot"]);
        #[cfg(not(unix))]
        assert_eq!(names, ["a", "b", "c", "dot"]);
        assert!(!registry.has_diagnostics(), "{:?}", registry.diagnostics());
    }

    #[test]
    fn patterns_filter_plain_entries_without_discovering_files_or_reordering_roots() {
        let mut fixture = Fixture::new();
        fixture.write("config/set/deep/sun.json", &theme("sun"));
        fixture.write("config/set/deep/sunset.json", &theme("sunset"));
        fixture.write("config/set/deep/blue-1.json", &theme("blue"));
        fixture.write("config/set/deep/blue-2.json", "broken");
        fixture.write("home/mine/sky.json", &theme("sky"));
        fixture.write("home/mine/other.json", &theme("other"));
        fixture.settings = vec!["set/**/*.json".into(), "+set/deep/sun.json".into()];
        let registry = fixture.build();
        assert!(registry.themes().is_empty());
        assert!(!registry.has_diagnostics());

        fixture.settings = vec![
            "~/mine".into(),
            "set/**/su?.json".into(),
            "set".into(),
            "blue-*.json".into(),
            "!blue-2.json".into(),
            fixture.path("home/mine/sk*.json"),
        ];
        let registry = fixture.build();
        let names: Vec<_> = registry.themes().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["sky", "blue", "sun"]);
        assert!(!registry.has_diagnostics());
    }

    #[test]
    fn relative_filters_reach_outside_the_config_and_recursive_walks_are_bounded() {
        let mut fixture = Fixture::new();
        fixture.write("home/extra/a.json", &theme("first"));
        fixture.write("home/extra/b.json", &theme("second"));
        fixture.write("home/extra/c.json", &theme("third"));
        let deep = "sub/".repeat(31);
        fixture.write(&format!("home/extra/{deep}limit.json"), &theme("limit"));
        fixture.write(
            &format!("home/extra/{deep}sub/beyond.json"),
            &theme("beyond"),
        );
        fixture.settings = vec![
            "~/extra".into(),
            "../home/extra/**/*.json".into(),
            "!../home/extra/b.json".into(),
            "-../home/extra/c.json".into(),
        ];
        let registry = fixture.build();
        let names: Vec<_> = registry
            .themes()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["first", "limit"]);
    }

    #[test]
    fn exact_overrides_restore_exclusions_in_place_and_minus_always_wins() {
        let mut fixture = Fixture::new();
        let first = fixture.write("config/set/a.json", &theme("solar"));
        let second = fixture.write("config/set/b.json", &theme("solar"));
        fixture.write("config/set/c.json", &theme("third"));
        fixture.write("config/set/d.json", &theme("fourth"));
        fixture.settings = vec![
            "set".into(),
            "-./set/c.json".into(),
            "+set/c.json".into(),
            format!("+{}", second.display()).into(),
            r"+.\set/a.json".into(),
            "+d.json".into(),
            "+set/*.json".into(),
            "-b.json".into(),
            "-set/*.json".into(),
            "!*.json".into(),
        ];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), 1);
        assert_eq!(label(&registry, &first), Some("user"));
        assert_eq!(
            registry.collisions(),
            [Collision {
                name: "solar".into(),
                winner: first,
                losers: vec![second],
            }]
        );
        assert!(registry.warnings().is_empty());
    }

    #[test]
    fn recursive_discovery_inherits_ignore_rules_and_reads_local_rules_in_order() {
        let mut fixture = Fixture::new();
        fixture.write("config/set/.gitignore", "vendor/\n*.draft.json\n");
        fixture.write("config/set/sub/.gitignore", "/local.json\n");
        fixture.write(
            "config/set/sub/.ignore",
            "!keep.draft.json\n!drop.draft.json\n",
        );
        fixture.write("config/set/sub/.fdignore", "drop.draft.json\n");
        for path in [
            ".cache/a.json",
            "sub/node_modules/b.json",
            "vendor/c.json",
            "sub/local.json",
            "sub/old.draft.json",
            "sub/drop.draft.json",
        ] {
            fixture.write(&format!("config/set/{path}"), "broken");
        }
        fixture.write("config/set/sub/keep.draft.json", &theme("keep"));
        fixture.write("config/set/local.json", &theme("local"));
        fixture.settings = vec!["set".into()];
        let registry = fixture.build();
        let names: Vec<_> = registry.themes().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["local", "keep"]);
        assert!(!registry.has_diagnostics(), "{:?}", registry.diagnostics());
    }

    #[test]
    fn automatic_scans_are_shallow_and_apply_ignores_and_overrides_but_no_positive_globs() {
        let mut fixture = Fixture::new();
        let auto = fixture.write("config/themes/auto.json", &theme("auto"));
        let kept = fixture.write("config/themes/keep.json", &theme("keep"));
        let dropped = fixture.write("config/themes/drop.json", &theme("drop"));
        fixture.write("config/themes/.ignore", "ignored.json\n");
        fixture.write("config/themes/ignored.json", &theme("Ignored"));
        fixture.write("config/themes/sub/other.json", &theme("other"));
        fixture.write("agent/themes/skip.json", &theme("skip"));
        fixture.settings = vec![
            "missing/*.json".into(),
            "!k*.json".into(),
            "+./themes/keep.json".into(),
            format!("-{}", dropped.display()).into(),
            "!skip.json".into(),
        ];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), 2);
        assert_eq!(label(&registry, &auto), Some("auto (user)"));
        assert_eq!(label(&registry, &kept), Some("auto (user)"));
        assert!(matches!(registry.find("ignored"), Ok(Found::Theme(t)) if t.name == "Ignored"));
        assert!(!registry.has_diagnostics());
    }

    #[test]
    fn disabled_files_keep_their_labels_for_flags_and_remain_available_by_filename() {
        let mut fixture = Fixture::new();
        let listed = fixture.write("config/themes/listed.json", &theme("Listed"));
        let auto = fixture.write("config/themes/auto.json", &theme("Auto"));
        fixture.settings = vec![
            "themes/listed.json".into(),
            "unmatched/*.json".into(),
            "!auto.json".into(),
        ];
        let registry = fixture.build();
        assert!(registry.themes().is_empty());
        assert!(registry.find("Listed").is_err());
        assert!(matches!(registry.find("listed"), Ok(Found::Theme(t)) if t.name == "Listed"));
        assert!(registry.names().contains(&"Listed"));
        fixture.cli = vec![listed.clone(), auto.clone()];
        for no_themes in [false, true] {
            fixture.no_themes = no_themes;
            let registry = fixture.build();
            assert_eq!(label(&registry, &listed), Some("user"));
            assert_eq!(label(&registry, &auto), Some("auto (user)"));
            assert!(!registry.has_diagnostics());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_root_skips_cycles_and_its_disabled_alias_still_beats_the_automatic_scan() {
        use std::os::unix::fs::symlink;
        let mut fixture = Fixture::new();
        let original = fixture.write("config/themes/original.json", &theme("original"));
        fixture.write("home/set/sub/z.json", &theme("last"));
        symlink(fixture.path("home/set"), fixture.path("config/link")).unwrap();
        symlink(fixture.path("home/set"), fixture.path("home/set/sub/back")).unwrap();
        symlink(&original, fixture.path("home/set/alias.json")).unwrap();
        fixture.settings = vec!["link".into(), "!link/alias.json".into()];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), 1);
        assert_eq!(
            source(&registry, "last"),
            Some(fixture.path("config/link/sub/z.json"))
        );
        assert!(!registry.has_diagnostics());

        let alias = fixture.path("config/link/alias.json");
        fixture.cli = vec![alias.clone(), original];
        fixture.no_themes = true;
        let registry = fixture.build();
        assert_eq!(label(&registry, &alias), Some("user"));
        assert!(!registry.has_diagnostics());
    }

    #[test]
    fn a_file_reached_twice_loads_once() {
        let mut fixture = Fixture::new();
        let path = fixture.write("config/themes/one.json", &theme("one"));
        fixture.settings = vec!["themes/one.json".into(), "./themes/../themes".into()];
        fixture.cli = vec![path.clone()];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), 1);
        assert_eq!(registry.themes()[0].label, "user");
        assert!(!registry.has_diagnostics());
    }

    #[test]
    fn a_theme_flag_file_takes_the_label_upstream_finds_for_its_path() {
        let mut fixture = Fixture::new();
        let elsewhere = fixture.write("cwd/x/a.json", &theme("elsewhere"));
        let found = fixture.write("agent/themes/z.json", &theme("found"));
        let dot = fixture.write("agent/themes/.dot.json", &theme("dot"));
        let nested = fixture.write("config/themes/sub/n.json", &theme("nested"));
        let listed = fixture.write("home/set/s.json", &theme("listed"));
        let project = fixture.write(
            &format!("cwd/{PROJECT_DIR}/themes/p.json"),
            &theme("project"),
        );
        let quip_project = fixture.write("cwd/.quip/themes/q.json", &theme("quip-project"));
        fixture.settings = vec!["~/set".into()];
        fixture.cli = vec![
            "x".into(),
            fixture.path("agent/themes"),
            nested.clone(),
            "~/set/s.json".into(),
            format!("{PROJECT_DIR}/themes/p.json").into(),
            ".quip/themes".into(),
        ];
        // `--no-themes` loads only the flags, but upstream still resolves the other sources to label
        // them: a file the theme directory's scan finds, or a `theme_paths` entry names.
        fixture.no_themes = true;
        let registry = fixture.build();
        for (path, expected) in [
            (&elsewhere, "path (temp)"),
            (&found, "auto (user)"),
            // The scan skips dot files and subdirectories, which take the label of where they
            // are.
            (&dot, "user"),
            (&nested, "user"),
            (&listed, "user"),
            (&project, "project"),
            (&quip_project, "project"),
        ] {
            assert_eq!(label(&registry, path), Some(expected), "{}", path.display());
        }
        assert_eq!(registry.themes().len(), 7);
        assert!(!registry.has_diagnostics(), "{:?}", registry.diagnostics());
        // A file both listed and in a theme directory is `user`, as upstream resolves `theme_paths`
        // first.
        fixture.settings = vec![fixture.path("agent/themes/z.json")];
        fixture.cli = vec![found.clone()];
        assert_eq!(label(&fixture.build(), &found), Some("user"));
    }

    #[test]
    fn a_theme_directory_named_by_a_flag_loads_its_files_again_under_their_own_label() {
        let mut fixture = Fixture::new();
        let file = fixture.write("agent/themes/z.json", &theme("twice"));
        fixture.cli = vec![fixture.path("agent/themes")];
        let registry = fixture.build();
        assert_eq!(
            registry.collisions(),
            [Collision {
                name: "twice".into(),
                winner: file.clone(),
                losers: vec![file.clone()],
            }]
        );
        assert_eq!(label(&registry, &file), Some("auto (user)"));
    }

    #[test]
    fn theme_directories_that_cannot_be_read_are_silent_but_theme_flag_directories_report() {
        let mut fixture = Fixture::new();
        // A `themes` that is a file, as the upstream discovery ignores it.
        fs::remove_dir(fixture.path("config/themes")).unwrap();
        fixture.write("config/themes", "not a directory");
        let registry = fixture.build();
        assert!(!registry.has_diagnostics(), "{:?}", registry.warnings());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = fixture.path("agent/themes");
            fixture.write("agent/themes/a.json", &theme("a"));
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // A user who can read it anyway, such as root, has nothing to report.
            if fs::read_dir(&locked).is_err() {
                assert!(!fixture.build().has_diagnostics());
                fixture.cli = vec![locked.clone()];
                let registry = fixture.build();
                let [warning] = registry.warnings() else {
                    panic!("{:?}", registry.warnings());
                };
                assert_eq!(warning.path, locked);
                assert!(warning.message.contains("ermission denied"), "{warning:?}");
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_directory_loads_at_most_256_theme_files() {
        let mut fixture = Fixture::new();
        for index in 0..=MAX_DIRECTORY_FILES {
            fixture.write(
                &format!("home/many/{index:03}.json"),
                &theme(&format!("t{index:03}")),
            );
        }
        // The configured root shares its file cap across subdirectories.
        fixture.write("home/many/extra/nested.json", &theme("extra"));
        fixture.settings = vec!["~/many".into()];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), MAX_DIRECTORY_FILES);
        assert_eq!(registry.themes().last().unwrap().name, "t255");
        // A `theme_paths` directory is expanded without reports, as the upstream discovery is, but the
        // cap still applies; a `--theme` directory reports it.
        assert!(registry.warnings().is_empty());
        fixture.settings.clear();
        fixture.cli = vec![fixture.path("home/many")];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), MAX_DIRECTORY_FILES);
        assert_eq!(
            registry.warnings(),
            [Warning {
                path: fixture.path("home/many"),
                message: DIRECTORY_FULL.into(),
            }]
        );
        // A theme directory reports it too.
        fixture.cli.clear();
        for index in 0..=MAX_DIRECTORY_FILES {
            fs::rename(
                fixture.path(&format!("home/many/{index:03}.json")),
                fixture.path(&format!("config/themes/{index:03}.json")),
            )
            .unwrap();
        }
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), MAX_DIRECTORY_FILES);
        assert_eq!(
            registry.warnings(),
            [Warning {
                path: fixture.path("config/themes"),
                message: DIRECTORY_FULL.into(),
            }]
        );
    }

    #[test]
    fn one_load_reads_at_most_4_mib() {
        let mut fixture = Fixture::new();
        // Each file is a valid theme padded to just under the 256 KiB file cap.
        let padded = |name: &str| {
            let text = theme(name);
            let padding = file::MAX_FILE_BYTES as usize - text.len() - 1;
            format!("{text}{}", " ".repeat(padding))
        };
        let count = (MAX_LOAD_BYTES / file::MAX_FILE_BYTES) as usize;
        for index in 0..count + 2 {
            fixture.write(
                &format!("home/big/nested/{index:02}.json"),
                &padded(&format!("t{index:02}")),
            );
        }
        fixture.settings = vec!["~/big".into()];
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), count);
        assert_eq!(
            registry.warnings(),
            [Warning {
                path: fixture.path(&format!("home/big/nested/{count:02}.json")),
                message: LOAD_FULL.into(),
            }]
        );
        // Disabled candidates consume none of the byte budget.
        fixture.settings.push("!00.json".into());
        fixture.settings.push("!01.json".into());
        let registry = fixture.build();
        assert_eq!(registry.themes().len(), count);
        assert_eq!(
            registry.themes().last().unwrap().name,
            format!("t{:02}", count + 1)
        );
        assert!(!registry.has_diagnostics());
    }

    #[test]
    fn oversized_and_irregular_files_are_reported() {
        let mut fixture = Fixture::new();
        let big = fixture.write(
            "cwd/big.json",
            &" ".repeat(file::MAX_FILE_BYTES as usize + 1),
        );
        let empty = fixture.write("cwd/empty.json", "");
        fixture.cli = vec![big.clone(), empty.clone()];
        let registry = fixture.build();
        let warnings = registry.warnings();
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0].path, big);
        assert_eq!(warnings[0].message, "theme file exceeds 256 KiB");
        assert_eq!(warnings[1].path, empty);
        assert!(warnings[1].message.starts_with("Failed to parse theme "));
    }

    #[test]
    fn names_follow_the_upstream_picker_order() {
        let fixture = Fixture::new();
        fixture.write("config/themes/a.json", &theme("Zed"));
        fixture.write("config/themes/b.json", &theme("alpha"));
        fixture.write("config/themes/c.json", &theme("Alpha"));
        fixture.write("config/themes/d.json", &theme("system"));
        fixture.write("config/themes/e.json", &theme("dark"));
        let registry = fixture.build();
        assert_eq!(
            registry.names(),
            ["system", "Alpha", "alpha", "dark", "light", "Zed"]
        );
    }

    #[test]
    fn entries_resolve_as_upstream_resolves_them() {
        let home = Path::new("/home/u");
        let base = Path::new("/base/dir");
        for (entry, expected) in [
            ("~", "/home/u"),
            ("~/x.json", "/home/u/x.json"),
            ("~x/y", "/base/dir/~x/y"),
            ("  rel/../a.json\t", "/base/dir/a.json"),
            ("/abs/./b/../c.json", "/abs/c.json"),
            ("../../..", "/"),
            ("   ", "/base/dir"),
        ] {
            assert_eq!(
                resolve(Path::new(entry), base, Some(home)),
                PathBuf::from(expected),
                "{entry:?}"
            );
        }
        assert_eq!(
            resolve(Path::new("~/x"), base, None),
            PathBuf::from("/base/dir/~/x")
        );
    }
}
