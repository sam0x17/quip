//! Theme files as the terminal reads them, for `quip theme check` and the
//! skill Quip ships for writing themes: the color roles a theme sets, the
//! built-in `dark` and `light` files, a JSON schema of the format, and a
//! check that loads theme files by the terminal's rules and reports their
//! problems with the terminal's `[Theme conflicts]` text.
//!
//! Like every theme, this belongs to the client: nothing here reaches the
//! daemon.

use crate::{
    app::{listing::ThemeText, reload::theme_resources},
    presentation::compat_agent_dir,
    theme::{
        self, Appearance, file,
        registry::{self, Sources},
        setting::ThemeSelection,
        tokens::{Slot, TOKENS},
    },
    transcript::safe_text,
};
use serde_json::{Map, Value, json};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

/// One color role of a theme file's `colors`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorRole {
    /// The key in `colors`.
    pub name: &'static str,
    /// Whether the role colors the cells behind text rather than the text.
    pub background: bool,
    /// The role whose color it takes when the file leaves it out, or `None`
    /// for a role every theme must set.
    pub fallback: Option<&'static str>,
    /// What the role colors.
    pub description: &'static str,
}

/// Every color role, in the order the built-in themes list them.
pub fn color_roles() -> impl ExactSizeIterator<Item = ColorRole> + Clone {
    TOKENS.iter().map(|token| ColorRole {
        name: token.name,
        background: token.slot == Slot::Background,
        fallback: token.fallback,
        description: token.description,
    })
}

/// The built-in `dark` and `light` theme files, by name, exactly as the
/// terminal embeds them.
pub const BUILTIN_THEMES: [(&str, &str); 2] = theme::BUILTINS;

/// The name `system`, which always means the theme generated from the
/// terminal's colors. A theme file of that name is never used.
pub const RESERVED_NAME: &str = registry::SYSTEM;

/// A theme file that loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedTheme {
    pub name: String,
    /// `dark` or `light`: the background the theme is made for, as it
    /// declares it or as its colors suggest; `None` when it has no colors to
    /// judge by.
    pub appearance: Option<&'static str>,
}

/// Load one theme file's bytes as the terminal does. The error is the
/// terminal's text for it, which names the file by `label`.
pub fn parse(label: &str, bytes: &[u8]) -> Result<LoadedTheme, String> {
    file::parse(label, bytes).map(|theme| LoadedTheme {
        name: theme.name,
        appearance: theme.appearance.map(appearance_name),
    })
}

fn appearance_name(appearance: Appearance) -> &'static str {
    match appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    }
}

/// A JSON schema of the theme file format, built from the loader's own key
/// and role lists. The loader checks the same shape, with its own messages,
/// and also refuses a `name` over 1024 bytes and a `colors` value that is
/// neither a color nor a variable that leads to one.
pub fn schema() -> Value {
    let color = |description: &str| json!({ "$ref": "#/$defs/color", "description": description });
    let mut colors = Map::new();
    for role in color_roles() {
        colors.insert(role.name.to_owned(), color(role.description));
    }
    let required: Vec<&str> = color_roles()
        .filter(|role| role.fallback.is_none())
        .map(|role| role.name)
        .collect();
    let export_descriptions = [
        "HTML export page background",
        "HTML export card background",
        "HTML export info background",
    ];
    let mut export = Map::new();
    for (key, description) in file::EXPORT_KEYS.into_iter().zip(export_descriptions) {
        export.insert(key.to_owned(), color(description));
    }
    let mut properties = Map::new();
    for key in file::ROOT_KEYS {
        let property = match key {
            "$schema" => json!({
                "type": "string",
                "description": "Ignored. Quip's built-in themes leave it out."
            }),
            "name" => json!({
                "type": "string",
                "pattern": "^[^/]+$",
                "description": "The name settings, /settings and --use-theme choose the theme by: not empty, without \"/\", at most 1024 bytes. A theme named \"system\" is never used, and one named \"dark\" or \"light\" replaces the built-in theme of that name. Name the file <name>.json."
            }),
            "appearance" => json!({
                "enum": ["dark", "light"],
                "description": "The terminal background the theme is made for. Without it, Quip judges it from the colors."
            }),
            "vars" => json!({
                "type": "object",
                "additionalProperties": { "$ref": "#/$defs/color" },
                "description": "Named colors. A color in colors, export or another variable that is not a color literal names one of these; chains are followed, and a cycle or a missing name is an error."
            }),
            "colors" => json!({
                "type": "object",
                "required": required,
                "additionalProperties": false,
                "properties": colors,
                "description": "One color per role. A role with a fallback takes that role's color when left out."
            }),
            "export" => json!({
                "type": "object",
                "additionalProperties": false,
                "properties": export,
                "description": "Colors for HTML exports. Quip checks them but does not use them yet."
            }),
            other => unreachable!("theme key {other} has no schema"),
        };
        properties.insert(key.to_owned(), property);
    }
    json!({
        "title": "Quip theme",
        "description": "A color theme for Quip's terminal client, in the shape Quip's theme loader accepts. Unknown keys are errors.",
        "type": "object",
        "required": ["name", "colors"],
        "additionalProperties": false,
        "properties": properties,
        "$defs": {
            "color": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "integer", "minimum": 0, "maximum": 255 }
                ],
                "description": "\"#rrggbb\" or \"#rgb\" hex; \"oklch(L C H)\" with L from 0 to 1 or a percentage, C at least 0 and H in degrees; \"okhsl(H S L)\" with H in degrees and S and L from 0 to 1 or percentages; an integer from 0 to 255, a 256-color palette index whose first 16 follow the terminal's palette; \"\" for the terminal's own color; or the name of a variable in vars."
            }
        }
    })
}

/// What [`check`] loads.
#[derive(Clone, Copy, Debug)]
pub struct CheckOptions<'a> {
    /// Quip's config directory, whose `themes` directory the terminal reads
    /// and where a relative `theme_paths` entry starts.
    pub config: &'a Path,
    /// The saved `theme_paths`, as written.
    pub theme_paths: &'a [PathBuf],
    /// The saved theme setting, checked only when `files` is empty.
    pub theme: Option<&'a str>,
    /// Why the saved settings could not be read, when they could not. The
    /// report says so first, as the terminal does, and counts it as a
    /// problem; the themes still load, without `theme_paths`.
    pub settings_error: Option<&'a str>,
    /// Theme files, or directories of them, to check. A relative path starts
    /// at the working directory, and a leading `~` names the home directory.
    /// Empty checks every theme file the terminal loads at startup and the
    /// theme setting.
    pub files: &'a [PathBuf],
}

/// What [`check`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// The text to print, one line each, without control characters.
    pub lines: Vec<String>,
    /// How many problems it found. Each would show in the terminal, except
    /// a theme named `system`, which the terminal ignores without a note.
    pub problems: usize,
}

/// Load theme files as the terminal does when it starts: the saved
/// `theme_paths`, then `themes` under the config directory, then `themes`
/// under the compatible agent directory, and `options.files` last, as
/// `--theme` paths load, unless an earlier source already loads them. The
/// compatible agent directory and the home directory come from this
/// process's environment, as the terminal finds them.
///
/// The report names each theme that loaded from the files checked, then the
/// `[Theme conflicts]` section the terminal would show for them: files that
/// did not load, with why, and names that another file also defines. With
/// no files, it covers every theme file and also the saved theme setting.
pub fn check(options: &CheckOptions) -> CheckReport {
    run_check(options, false)
}

/// Run the same check for the doctor, counting loaded files by source
/// instead of listing every healthy file.
pub(crate) fn for_doctor(options: &CheckOptions) -> CheckReport {
    run_check(options, true)
}

fn run_check(options: &CheckOptions, summarize: bool) -> CheckReport {
    let cwd = std::env::current_dir().unwrap_or_default();
    check_in(options, |name| std::env::var_os(name), &cwd, summarize)
}

/// [`check`] with the environment and working directory given.
fn check_in(
    options: &CheckOptions,
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
    summarize: bool,
) -> CheckReport {
    let agent = compat_agent_dir(&var);
    let home = var("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let all = options.files.is_empty();
    // A directory given is read here, as a `--theme` directory is, so each
    // of its files loads once even when a theme directory holds it too.
    let mut files = Vec::new();
    for entry in options.files {
        let path = registry::resolve(entry, cwd, home.as_deref());
        match fs::read_dir(&path) {
            Ok(entries) => {
                let mut names: Vec<_> = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name())
                    .filter(|name| name.as_encoded_bytes().ends_with(b".json"))
                    .collect();
                names.sort();
                files.extend(
                    names
                        .into_iter()
                        .map(|name| path.join(name))
                        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_file())),
                );
            }
            // A missing path, or a directory that cannot be read, gets the
            // terminal's note.
            Err(_) => files.push(path),
        }
    }
    let registry = registry::build(&Sources {
        config: options.config,
        agent_dir: agent.as_deref(),
        home: home.as_deref(),
        cwd,
        settings: options.theme_paths,
        cli: &files,
        no_themes: false,
    });
    let checked: Vec<PathBuf> = files.iter().map(|path| identity(path)).collect();
    let concerns = |path: &str| all || checked.contains(&identity(Path::new(path)));

    let mut resources = theme_resources(&registry);
    // A collision shows whole when any of its files is checked.
    let collided: Vec<String> = resources
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.diagnostic.collision.as_ref())
        .filter(|collision| concerns(&collision.winner_path) || concerns(&collision.loser_path))
        .map(|collision| collision.name.clone())
        .collect();
    resources
        .diagnostics
        .retain(|diagnostic| match &diagnostic.diagnostic.collision {
            Some(collision) => collided.contains(&collision.name),
            None => diagnostic.diagnostic.path.as_deref().is_some_and(concerns),
        });
    let text = ThemeText {
        cwd: Some(cwd),
        home: home.as_deref(),
        agent: agent.as_deref(),
    };

    let mut lines = Vec::new();
    let mut problems = 0;
    let mut loaded = 0;
    let mut counts = std::collections::BTreeMap::<_, usize>::new();
    if let Some(error) = options.settings_error {
        problems += 1;
        lines.push(safe_text(&format!("settings.toml error: {error}")));
    }
    for entry in registry.themes() {
        if !concerns(&entry.path.to_string_lossy()) {
            continue;
        }
        loaded += 1;
        let name = safe_text(&entry.name);
        let source = text.source(&resources, &entry.path.to_string_lossy());
        if entry.name == registry::SYSTEM {
            problems += 1;
            lines.push(format!(
                "Theme \"{name}\" is never used, because \"system\" always means the theme generated from the terminal's colors: {source}"
            ));
            continue;
        }
        if summarize {
            *counts.entry(entry.label).or_default() += 1;
            continue;
        }
        let mut about = vec![
            entry
                .theme
                .appearance
                .map_or("follows the terminal", appearance_name),
        ];
        if matches!(entry.name.as_str(), "dark" | "light") {
            about.push("replaces the built-in theme");
        }
        lines.push(format!("Theme \"{name}\" ({}): {source}", about.join(", ")));
        // The terminal's theme watch, while the theme is shown, reads
        // `<name>.json` in the first theme directory that has one, and never
        // a theme named `dark` or `light`.
        if matches!(entry.name.as_str(), "dark" | "light") {
            lines.push(
                "  The terminal does not watch a theme named dark or light, so edits to it show after /reload.".to_owned(),
            );
        } else {
            let file_name = format!("{}.json", entry.name);
            let watched = registry
                .directories()
                .iter()
                .map(|directory| directory.join(&file_name))
                .find(|path| path.exists())
                .is_some_and(|path| identity(&path) == identity(&entry.path));
            if !watched {
                lines.push(format!(
                    "  The terminal watches {} in a themes directory, not this file, so edits to it show after /reload.",
                    safe_text(&file_name)
                ));
            }
        }
    }
    if summarize {
        let mut sources = vec![format!("{} built-in", BUILTIN_THEMES.len())];
        sources.extend(
            counts
                .into_iter()
                .map(|(label, count)| format!("{count} {label}")),
        );
        lines.insert(0, format!("Themes: {}.", sources.join(", ")));
    }
    if !all && loaded == 0 && resources.diagnostics.is_empty() {
        problems += 1;
        lines.push("No theme files were found in the paths given.".to_owned());
    }

    if all && let Some(setting) = options.theme {
        let shown = safe_text(setting);
        match ThemeSelection::parse(setting) {
            None => {
                problems += 1;
                lines.push(format!(
                    "The theme setting \"{shown}\" is neither a theme name nor two names as light/dark, so the terminal uses system."
                ));
            }
            Some(selection) => {
                let names = match selection {
                    ThemeSelection::Single(name) => vec![name],
                    ThemeSelection::Automatic { light, dark } => vec![light, dark],
                };
                let mut failed = false;
                for name in names {
                    if let Err(reason) = registry.find(name) {
                        failed = true;
                        problems += 1;
                        lines.push(safe_text(&format!(
                            "Error: Failed to load theme \"{name}\": {reason}"
                        )));
                    }
                }
                if !failed {
                    lines.push(format!("The theme setting \"{shown}\" loads."));
                }
            }
        }
    }

    let conflicts = text.conflicts(&resources);
    problems += resources.diagnostics.len();
    if !conflicts.is_empty() {
        lines.push(String::new());
        lines.extend(conflicts);
    }
    if !summarize {
        lines.push(String::new());
        lines.push(match problems {
            0 => "No problems found.".to_owned(),
            1 => "1 problem found.".to_owned(),
            count => format!("{count} problems found."),
        });
    }
    if lines.first().is_some_and(String::is_empty) {
        lines.remove(0);
    }
    CheckReport { lines, problems }
}

/// The path with symlinks resolved, or as given when it cannot be, as the
/// theme loader tells files apart.
fn identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The built-in `dark` theme under another name.
    fn theme(name: &str) -> String {
        let mut document: Value = serde_json::from_str(BUILTIN_THEMES[0].1).unwrap();
        document["name"] = name.into();
        serde_json::to_string_pretty(&document).unwrap()
    }

    struct Fixture {
        root: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["home/.quip/themes", "home/agent/themes", "home/work"] {
                fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            Self { root }
        }

        fn home(&self) -> PathBuf {
            self.root.path().join("home")
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.home().join(path);
            fs::write(&path, text).unwrap();
            path
        }

        fn check(&self, files: &[&str], theme_paths: &[&str], theme: Option<&str>) -> CheckReport {
            let config = self.home().join(".quip");
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            let theme_paths: Vec<PathBuf> = theme_paths.iter().map(PathBuf::from).collect();
            let home = self.home();
            check_in(
                &CheckOptions {
                    config: &config,
                    theme_paths: &theme_paths,
                    theme,
                    settings_error: None,
                    files: &files,
                },
                |name| match name {
                    "HOME" => Some(home.clone().into_os_string()),
                    quip_types::compat::AGENT_DIR_VAR => Some("~/agent".into()),
                    _ => None,
                },
                &self.home().join("work"),
                false,
            )
        }
    }

    #[test]
    fn color_roles_follow_the_loader_s_tokens() {
        assert_eq!(color_roles().len(), TOKENS.len());
        for (role, token) in color_roles().zip(&TOKENS) {
            assert_eq!(role.name, token.name);
            assert_eq!(role.fallback, token.fallback);
            // Every background role, and only those, ends in `Bg`.
            assert_eq!(role.background, role.name.ends_with("Bg"), "{}", role.name);
        }
        let required = color_roles().filter(|role| role.fallback.is_none()).count();
        assert_eq!(required, 51);
    }

    #[test]
    fn the_schema_lists_the_loader_s_keys_and_roles() {
        let schema = schema();
        let keys: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, file::ROOT_KEYS);
        let colors = &schema["properties"]["colors"];
        let roles: Vec<&str> = colors["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(roles, TOKENS.each_ref().map(|token| token.name));
        let required: Vec<&str> = colors["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let expected: Vec<&str> = TOKENS
            .iter()
            .filter(|token| token.fallback.is_none())
            .map(|token| token.name)
            .collect();
        assert_eq!(required, expected);
        let export: Vec<&str> = schema["properties"]["export"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(export, file::EXPORT_KEYS);
        assert!(!serde_json::to_string(&schema).unwrap().contains("://"));
    }

    #[test]
    fn the_built_in_files_load_with_their_own_names() {
        for (name, source) in BUILTIN_THEMES {
            let loaded = parse(name, source.as_bytes()).unwrap();
            assert_eq!(loaded.name, name);
            assert_eq!(loaded.appearance, Some(name));
        }
        let error = parse("broken.json", b"{\"name\":\"x\",\"colors\":{}}").unwrap_err();
        assert!(
            error.starts_with(
                "Invalid theme \"broken.json\":\n\nMissing required color tokens:\n  - accent\n"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_good_file_loads_with_its_name_appearance_and_source() {
        let fixture = Fixture::new();
        fixture.write(".quip/themes/ocean.json", &theme("ocean"));
        let report = fixture.check(&["~/.quip/themes/ocean.json"], &[], None);
        assert_eq!(
            report.lines,
            [
                "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json",
                "",
                "No problems found."
            ]
        );
        assert_eq!(report.problems, 0);

        // A `theme_paths` file loads under its label, and is not watched.
        let mut paper: Value = serde_json::from_str(BUILTIN_THEMES[1].1).unwrap();
        paper["name"] = "paper".into();
        fixture.write("work/paper.json", &paper.to_string());
        let report = fixture.check(&["paper.json"], &["~/work"], None);
        assert_eq!(
            report.lines,
            [
                "Theme \"paper\" (light): user ~/work/paper.json",
                "  The terminal watches paper.json in a themes directory, not this file, so edits to it show after /reload.",
                "",
                "No problems found."
            ]
        );
    }

    /// A broken file gets the terminal's `[Theme conflicts]` text, labelled
    /// by its path, and other broken files are left out.
    #[test]
    fn a_broken_file_reports_the_terminal_s_text() {
        let fixture = Fixture::new();
        let mut broken: Value = serde_json::from_str(&theme("broken")).unwrap();
        broken["colors"]["accent"] = "base03".into();
        broken["colors"]["bogus"] = "#fff".into();
        fixture.write(".quip/themes/broken.json", &broken.to_string());
        fixture.write(".quip/themes/other.json", "{");
        let report = fixture.check(&["../.quip/themes/broken.json"], &[], None);
        let path = fixture.home().join(".quip/themes/broken.json");
        assert_eq!(
            report.lines,
            [
                "[Theme conflicts]".to_owned(),
                "  ~/.quip/themes/broken.json".to_owned(),
                format!("    Invalid theme \"{}\":", path.display()),
                String::new(),
                String::new(),
                "Other errors:".to_owned(),
                "  - /colors/bogus: schema is false".to_owned(),
                "  - /colors: must not have additional properties".to_owned(),
                String::new(),
                "1 problem found.".to_owned(),
            ]
        );
        assert_eq!(report.problems, 1);

        broken["colors"].as_object_mut().unwrap().remove("bogus");
        fixture.write(".quip/themes/broken.json", &broken.to_string());
        let report = fixture.check(&["~/.quip/themes/broken.json"], &[], None);
        assert_eq!(
            report.lines[..3],
            [
                "[Theme conflicts]",
                "  ~/.quip/themes/broken.json",
                "    Variable reference not found: base03"
            ]
        );
    }

    /// A file whose name an earlier source defines is skipped, and the
    /// compatible agent directory shows by its label.
    #[test]
    fn a_name_another_file_defines_is_a_collision() {
        let fixture = Fixture::new();
        fixture.write("work/solarized.json", &theme("solarized"));
        fixture.write(".quip/themes/solarized.json", &theme("solarized"));
        fixture.write("agent/themes/solarized.json", &theme("solarized"));
        let report = fixture.check(
            &["~/agent/themes/solarized.json"],
            &["~/work/solarized.json"],
            None,
        );
        assert_eq!(
            report.lines,
            [
                "[Theme conflicts]",
                "  \"solarized\" collision:",
                "    ✓ user ~/work/solarized.json",
                "    ✗ ~/.quip/themes/solarized.json (skipped)",
                "    ✗ compatible agent directory/themes/solarized.json (skipped)",
                "",
                "2 problems found."
            ]
        );
    }

    #[test]
    fn reserved_and_built_in_names_and_unwatched_files_are_named() {
        let fixture = Fixture::new();
        fixture.write(".quip/themes/system.json", &theme("system"));
        fixture.write(".quip/themes/dark.json", &theme("dark"));
        fixture.write(".quip/themes/sea.json", &theme("ocean"));
        let report = fixture.check(&["~/.quip/themes"], &[], None);
        assert_eq!(
            report.lines,
            [
                "Theme \"dark\" (dark, replaces the built-in theme): auto (user) ~/.quip/themes/dark.json",
                "  The terminal does not watch a theme named dark or light, so edits to it show after /reload.",
                "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/sea.json",
                "  The terminal watches ocean.json in a themes directory, not this file, so edits to it show after /reload.",
                "Theme \"system\" is never used, because \"system\" always means the theme generated from the terminal's colors: auto (user) ~/.quip/themes/system.json",
                "",
                "1 problem found."
            ]
        );
    }

    #[test]
    fn missing_and_empty_paths_are_problems() {
        let fixture = Fixture::new();
        let report = fixture.check(&["nowhere.json", "~/work"], &[], None);
        assert_eq!(
            report.lines,
            [
                "[Theme conflicts]".to_owned(),
                "  ~/work/nowhere.json".to_owned(),
                "    theme path does not exist".to_owned(),
                String::new(),
                "1 problem found.".to_owned(),
            ]
        );
        let report = fixture.check(&["~/work"], &[], None);
        assert_eq!(
            report.lines,
            [
                "No theme files were found in the paths given.",
                "",
                "1 problem found."
            ]
        );
    }

    /// Without files, every theme file and the theme setting are checked.
    #[test]
    fn without_files_every_theme_and_the_setting_are_checked() {
        let fixture = Fixture::new();
        fixture.write(".quip/themes/ocean.json", &theme("ocean"));
        fixture.write("agent/themes/broken.json", "{");
        let report = fixture.check(&[], &[], Some("light/ocean"));
        assert_eq!(report.problems, 1);
        assert_eq!(
            report.lines[0],
            "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json"
        );
        assert_eq!(report.lines[1], "The theme setting \"light/ocean\" loads.");
        assert_eq!(report.lines[3], "[Theme conflicts]");
        assert_eq!(
            report.lines[4],
            "  compatible agent directory/themes/broken.json"
        );
        assert!(
            report.lines[5].starts_with("    Failed to parse theme "),
            "{:?}",
            report.lines
        );

        let report = fixture.check(&[], &[], Some("absent"));
        assert!(report.lines.contains(
            &"Error: Failed to load theme \"absent\": Theme not found: absent".to_owned()
        ));
        assert_eq!(report.problems, 2);
        let report = fixture.check(&[], &[], Some("a/b/c"));
        assert!(report.lines.contains(&"The theme setting \"a/b/c\" is neither a theme name nor two names as light/dark, so the terminal uses system.".to_owned()));
        // The setting is not checked with files.
        let report = fixture.check(&["~/.quip/themes/ocean.json"], &[], Some("absent"));
        assert_eq!(report.problems, 0);
    }

    /// Settings that cannot be read come first and count, and the themes
    /// still load.
    #[test]
    fn a_settings_error_comes_first_and_counts() {
        let fixture = Fixture::new();
        fixture.write(".quip/themes/ocean.json", &theme("ocean"));
        let config = fixture.home().join(".quip");
        let report = check_in(
            &CheckOptions {
                config: &config,
                theme_paths: &[],
                theme: None,
                settings_error: Some("bad\u{1b}[31m toml"),
                files: &[],
            },
            |_| None,
            &fixture.home(),
            false,
        );
        assert_eq!(report.problems, 1);
        assert_eq!(report.lines[0], "settings.toml error: bad toml");
        assert!(report.lines[1].starts_with("Theme \"ocean\" (dark): auto (user) "));
        assert_eq!(report.lines.last().unwrap(), "1 problem found.");
    }

    /// Control characters in names and paths never reach the output.
    #[test]
    fn control_characters_are_removed() {
        let fixture = Fixture::new();
        fixture.write(
            ".quip/themes/esc\u{1b}[31m.json",
            &theme("bad\u{1b}]0;title\u{7}name\u{7}"),
        );
        let report = fixture.check(&["~/.quip/themes"], &[], Some("x\u{1b}[2J"));
        let text = report.lines.join("\n");
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(
            text.contains("Theme \"badname\" (dark): auto (user) ~/.quip/themes/esc.json"),
            "{text}"
        );
    }
}
