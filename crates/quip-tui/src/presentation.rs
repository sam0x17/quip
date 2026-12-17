//! The client's presentation files, loaded before the first frame: the keybinding file with its
//! diagnostics, and the theme files with their diagnostics. Reads are blocking and bounded by each file's
//! cap.

use crate::{
    Presentation,
    keymap::{Keymap, Platform, conflicts, file},
    settings::Snapshot,
    theme::registry::{self, Registry, Sources},
};
use quip_runtime::RuntimePaths;
use quip_types::compat::{AGENT_DIR_VAR, HOME_AGENT_DIR};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

/// The read-only presentation check for the selected config directory.
/// The doctor treats problems as notices because the terminal has defaults.
pub fn check(
    config: &Path,
    theme_paths: &[PathBuf],
    theme: Option<&str>,
) -> crate::theme_files::CheckReport {
    use crate::{theme_files, transcript::safe_text};
    let mut report = theme_files::for_doctor(&theme_files::CheckOptions {
        config,
        theme_paths,
        theme: Some(theme.unwrap_or(registry::SYSTEM)),
        settings_error: None,
        files: &[],
    });
    let agent = compat_agent_dir(|name| env::var_os(name));
    let mut bindings = keybindings(config, agent.as_deref(), Platform::detect());
    if let Err(error) = bindings.keymap {
        bindings.issues.push(error);
    }
    let source = bindings.path.map_or_else(
        || "defaults".to_owned(),
        |path| safe_text(&path.to_string_lossy()),
    );
    let count = bindings.issues.len();
    let noun = if count == 1 { "issue" } else { "issues" };
    report.problems += count;
    let mut lines = vec![format!("Keybindings: {source} ({count} {noun}).")];
    lines.extend(bindings.issues.iter().map(|issue| safe_text(issue)));
    lines.append(&mut report.lines);
    report.lines = lines;
    report
}

/// Everything [`load`] read.
pub(crate) struct Loaded {
    pub keybindings: Keybindings,
    /// The theme files of the saved `theme_paths`, the theme directories and `--theme`.
    pub themes: Registry,
    /// The saved `theme_paths` the themes were loaded from: those of the settings read, or the
    /// ones kept from the last settings read when these could not be read.
    pub theme_paths: Vec<PathBuf>,
}

/// The keybinding file in use, what it sets, and what is wrong with it. Messages leave out the
/// file's path: `path` heads them wherever they are listed, as a theme's diagnostics are headed.
pub(crate) struct Keybindings {
    /// The file the keymap came from: `<config>/keybindings.toml` or `.json`, or the compatible
    /// `<agent dir>/keybindings.json`. `None` when there is no file.
    pub path: Option<PathBuf>,
    /// The upstream defaults for the platform with the file applied, or why the file could not be read,
    /// such as a parse error with the parser's line and column.
    pub keymap: Result<Keymap, String>,
    /// Entries the file sets that have no effect, conflicts, and an ignored second file.
    pub issues: Vec<String>,
}

/// The SSH socket has a temporary config directory. Only keyboard shortcuts
/// use the local installation's config, both on startup and on reload.
pub(crate) struct Directories<'a> {
    config: &'a Path,
    keybindings: &'a Path,
}

impl<'a> Directories<'a> {
    pub(crate) fn new(paths: &'a RuntimePaths, ssh_keybindings: Option<&'a Path>) -> Self {
        Self {
            config: &paths.config,
            keybindings: ssh_keybindings
                .filter(|_| paths.is_remote())
                .unwrap_or(&paths.config),
        }
    }
}

/// Read the presentation files for `paths` with `settings`, the saved settings just read,
/// finding the compatible agent directory and the home directory from this process's
/// environment. Without settings, or with settings that could not be read, themes still load
/// from the theme directories and `--theme`, and from `kept_theme_paths`, the saved
/// `theme_paths` of the last settings read, so the last settings that loaded stay in use when
/// they cannot be read again.
pub(crate) fn load(
    paths: Directories<'_>,
    settings: Option<&Snapshot>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
) -> Loaded {
    let cwd = env::current_dir().unwrap_or_default();
    load_in(
        paths,
        settings,
        options,
        platform,
        kept_theme_paths,
        |name| env::var_os(name),
        &cwd,
    )
}

/// [`load`] with the environment and working directory given.
pub(crate) fn load_in(
    paths: Directories<'_>,
    settings: Option<&Snapshot>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> Loaded {
    let agent_dir = compat_agent_dir(&var);
    let home = var("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let theme_paths = settings.map_or_else(
        || kept_theme_paths.to_vec(),
        |settings| settings.theme_paths.clone(),
    );
    let themes = registry::build(&Sources {
        config: paths.config,
        agent_dir: agent_dir.as_deref(),
        home: home.as_deref(),
        cwd,
        settings: &theme_paths,
        cli: &options.theme_paths,
        no_themes: options.no_themes,
    });
    Loaded {
        keybindings: keybindings(paths.keybindings, agent_dir.as_deref(), platform),
        themes,
        theme_paths,
    }
}

/// Read the first keybinding file that exists (see [`file::locate`]).
pub(crate) fn keybindings(
    config: &Path,
    compat_agent_dir: Option<&Path>,
    platform: Platform,
) -> Keybindings {
    let located = file::locate(config, compat_agent_dir);
    let mut issues = Vec::new();
    if located.ignored_json {
        issues.push(file::IGNORED_JSON.to_owned());
    }
    let Some((path, format)) = located.source else {
        return Keybindings {
            path: None,
            keymap: Ok(Keymap::defaults(platform)),
            issues,
        };
    };
    let keymap = file::read(&path, format).map(|read| {
        issues.extend(read.issues);
        let keymap = Keymap::new(platform, read.overrides);
        issues.extend(conflicts::conflicts(&keymap));
        keymap
    });
    Keybindings {
        path: Some(path),
        keymap,
        issues,
    }
}

/// The compatible agent directory, by the daemon's rule: [`AGENT_DIR_VAR`] with a leading `~`
/// expanded, else [`HOME_AGENT_DIR`] under `$HOME`. Empty variables count as unset.
pub(crate) fn compat_agent_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let get = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = get("HOME");
    let Some(dir) = get(AGENT_DIR_VAR) else {
        return home.map(|home| home.join(HOME_AGENT_DIR));
    };
    match (home, dir.strip_prefix("~")) {
        (Some(home), Ok(tail)) => Some(home.join(tail)),
        _ => Some(dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{Action, KeyId};
    use std::fs;

    fn keys(keymap: &Keymap, action: Action) -> Vec<&str> {
        keymap.keys(action).iter().map(KeyId::raw).collect()
    }

    #[test]
    fn finds_the_compatible_agent_dir_as_the_daemon_does() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            compat_agent_dir(env(&[("HOME", "/home/u")])),
            Some(Path::new("/home/u").join(HOME_AGENT_DIR))
        );
        assert_eq!(
            compat_agent_dir(env(&[("HOME", "/home/u"), (AGENT_DIR_VAR, "")])),
            Some(Path::new("/home/u").join(HOME_AGENT_DIR))
        );
        assert_eq!(
            compat_agent_dir(env(&[("HOME", "/home/u"), (AGENT_DIR_VAR, "~/π agent")])),
            Some(PathBuf::from("/home/u/π agent"))
        );
        assert_eq!(
            compat_agent_dir(env(&[("HOME", "/home/u"), (AGENT_DIR_VAR, "~other")])),
            Some(PathBuf::from("~other"))
        );
        assert_eq!(
            compat_agent_dir(env(&[(AGENT_DIR_VAR, "/srv/agent")])),
            Some(PathBuf::from("/srv/agent"))
        );
        assert_eq!(compat_agent_dir(env(&[])), None);
    }

    struct Unsaved;

    impl crate::settings::Session for Unsaved {
        fn validate(&self, _draft: &crate::settings::Draft) -> Result<(), String> {
            Ok(())
        }

        fn save(
            self: std::sync::Arc<Self>,
            _draft: Option<crate::settings::Draft>,
        ) -> crate::settings::SaveFuture {
            Box::pin(async { Err("unused".into()) })
        }
    }

    /// Saved settings whose theme is `setting` and whose `theme_paths` are `paths`.
    fn saved(setting: Option<&str>, paths: Vec<PathBuf>) -> Snapshot {
        let mut draft = crate::settings::Draft::default();
        draft.appearance.theme = setting.map(str::to_owned);
        Snapshot {
            draft,
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: std::sync::Arc::new(Unsaved),
            theme_paths: paths,
            preferences: Default::default(),
            overview: Default::default(),
        }
    }

    #[test]
    fn themes_load_from_saved_paths_both_theme_directories_and_flags() {
        let root = tempfile::tempdir().unwrap();
        let theme = |name: &str| {
            let mut document: serde_json::Value =
                serde_json::from_str(crate::theme::BUILTINS[0].1).unwrap();
            document["name"] = name.into();
            document.to_string()
        };
        for (path, name) in [
            ("config/saved/a.json", "saved"),
            ("config/themes/a.json", "configured"),
            ("agent/themes/a.json", "from-agent"),
            ("home/flag.json", "flag"),
        ] {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, theme(name)).unwrap();
        }
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let home = root.path().join("home");
        let agent = root.path().join("agent");
        let var = |name: &str| match name {
            "HOME" => Some(home.clone().into_os_string()),
            AGENT_DIR_VAR => Some(agent.clone().into_os_string()),
            _ => None,
        };
        let options = Presentation {
            theme_paths: vec!["~/flag.json".into()],
            ..Presentation::default()
        };
        let settings = saved(Some("saved"), vec!["saved".into()]);
        let names = |loaded: &Loaded| -> Vec<String> {
            loaded
                .themes
                .themes()
                .iter()
                .map(|entry| entry.name.clone())
                .collect()
        };
        let kept = [PathBuf::from("kept")];
        let loaded = load_in(
            Directories::new(&paths, None),
            Some(&settings),
            &options,
            Platform::default(),
            &kept,
            var,
            root.path(),
        );
        assert_eq!(
            names(&loaded),
            ["saved", "configured", "from-agent", "flag"]
        );
        assert_eq!(loaded.theme_paths, [PathBuf::from("saved")]);
        // Settings that cannot be read keep the `theme_paths` of the last ones read.
        let loaded = load_in(
            Directories::new(&paths, None),
            None,
            &options,
            Platform::default(),
            &[PathBuf::from("saved")],
            var,
            root.path(),
        );
        assert_eq!(
            names(&loaded),
            ["saved", "configured", "from-agent", "flag"]
        );
        assert_eq!(loaded.theme_paths, [PathBuf::from("saved")]);
        // Without settings or kept `theme_paths`, everything else still loads.
        let loaded = load_in(
            Directories::new(&paths, None),
            None,
            &options,
            Platform::default(),
            &[],
            var,
            root.path(),
        );
        assert_eq!(names(&loaded), ["configured", "from-agent", "flag"]);
        assert_eq!(
            loaded.keybindings.keymap.unwrap().keys(Action::AppExit)[0].raw(),
            "ctrl+d"
        );
    }

    #[test]
    fn without_a_file_the_defaults_apply() {
        let config = tempfile::tempdir().unwrap();
        let loaded = keybindings(config.path(), None, Platform::default());
        assert_eq!(loaded.path, None);
        assert!(loaded.issues.is_empty());
        assert_eq!(keys(&loaded.keymap.unwrap(), Action::AppExit), ["ctrl+d"]);
    }

    #[test]
    fn reads_compatible_keybindings_when_quip_has_none() {
        let config = tempfile::tempdir().unwrap();
        let agent_dir = tempfile::tempdir().unwrap();
        let path = agent_dir.path().join("keybindings.json");
        fs::write(
            &path,
            r#"{"app.session.new": "ctrl+l", "selectModel": "alt+m", "app.sesion.new": "x"}"#,
        )
        .unwrap();
        let loaded = keybindings(config.path(), Some(agent_dir.path()), Platform::default());
        assert_eq!(loaded.path, Some(path));
        let keymap = loaded.keymap.unwrap();
        assert_eq!(keys(&keymap, Action::AppSessionNew), ["ctrl+l"]);
        assert_eq!(keys(&keymap, Action::AppModelSelect), ["alt+m"]);
        // ctrl+l moved off app.model.select, so nothing conflicts.
        assert_eq!(
            loaded.issues,
            [r#""app.sesion.new": unknown keybinding action"#]
        );
    }

    #[test]
    fn the_toml_file_wins_and_reports_conflicts() {
        let config = tempfile::tempdir().unwrap();
        fs::write(config.path().join("keybindings.json"), "{}").unwrap();
        let path = config.path().join("keybindings.toml");
        fs::write(&path, "[app.session]\nnew = \"ctrl+l\"\n").unwrap();
        let loaded = keybindings(config.path(), None, Platform::default());
        assert_eq!(loaded.path, Some(path));
        assert_eq!(
            keys(&loaded.keymap.unwrap(), Action::AppSessionNew),
            ["ctrl+l"]
        );
        assert_eq!(
            loaded.issues,
            [
                "Ignoring keybindings.json because keybindings.toml exists.",
                "ctrl+l: app.session.new and app.model.select both apply in the chat editor; \
                 app.model.select runs first",
            ]
        );
    }

    #[test]
    fn an_unreadable_file_is_an_error() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("keybindings.toml");
        fs::write(&path, "\"app.exit\" = \n").unwrap();
        let loaded = keybindings(config.path(), None, Platform::default());
        assert_eq!(loaded.path, Some(path));
        let error = loaded.keymap.unwrap_err();
        assert!(error.ends_with(" at line 1 column 14"), "{error}");
        assert!(loaded.issues.is_empty());
    }

    #[test]
    fn files_at_the_cap_load_without_stalling_startup() {
        // Pad a document of repeated entries up to the cap.
        fn fill(open: &str, entry: impl Fn(usize) -> String, close: &str) -> String {
            let mut text = open.to_owned();
            for index in 0.. {
                let next = entry(index);
                if text.len() + next.len() + close.len() > file::MAX_BYTES as usize {
                    break;
                }
                text.push_str(&next);
            }
            text.trim_end_matches(',').to_owned() + close
        }
        let ids: Vec<&str> = Action::ALL.iter().map(|action| action.id()).collect();
        let shared: Vec<String> = ('a'..='z')
            .flat_map(|ch| ["ctrl", "alt", "ctrl+alt", "ctrl+shift"].map(|m| format!("{m}+{ch}")))
            .take(80)
            .collect();
        let shared = format!("{shared:?}");
        let documents = [
            (
                "keybindings.json",
                fill("{", |index| format!("\"k{index:06}\": \"a\","), "}"),
            ),
            (
                "keybindings.toml",
                fill("", |index| format!("k{index:06} = \"a\"\n"), ""),
            ),
            (
                "keybindings.toml",
                fill("", |index| format!("[t{index:05}]\nk = \"a\"\n"), ""),
            ),
            (
                "keybindings.json",
                fill(
                    "{",
                    |index| format!("{:?}: {shared},", ids[index % ids.len()]),
                    "}",
                ),
            ),
        ];
        let started = std::time::Instant::now();
        for (name, text) in documents {
            let config = tempfile::tempdir().unwrap();
            fs::write(config.path().join(name), text).unwrap();
            let loaded = keybindings(config.path(), None, Platform::default());
            assert!(loaded.keymap.is_ok());
            assert!(!loaded.issues.is_empty());
        }
        // Each took seconds to minutes while entries and keys were compared pairwise.
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_the_file_is_an_error() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join("keybindings.json");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let loaded = keybindings(config.path(), None, Platform::default());
        assert_eq!(loaded.path, Some(path));
        assert_eq!(
            loaded.keymap.unwrap_err(),
            "keybindings file is not a regular file"
        );
    }
}
