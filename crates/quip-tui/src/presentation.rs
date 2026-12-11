//! The client's presentation files, loaded before the first frame: the keybinding file with its
//! diagnostics, and the theme files with Pi's. Reads are blocking and bounded by each file's
//! cap.

use crate::{
    Presentation,
    keymap::{Keymap, Platform, conflicts, file},
    settings::{Snapshot, Source},
    theme::registry::{self, Registry, Sources},
};
use quip_runtime::RuntimePaths;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Everything [`load`] read.
pub(crate) struct Loaded {
    pub keybindings: Keybindings,
    /// The saved settings, when the host has them and they can be read.
    pub snapshot: Option<Snapshot>,
    /// The theme files of the saved `theme_paths`, the theme directories and `--theme`.
    pub themes: Registry,
    /// The saved `theme_paths` the themes were loaded from: those of `snapshot`, or the ones
    /// kept from the last settings read when these could not be read.
    pub theme_paths: Vec<PathBuf>,
}

/// The keybinding file in use, what it sets, and what is wrong with it. Messages leave out the
/// file's path: `path` heads them wherever they are listed, as Pi heads a theme's diagnostics.
pub(crate) struct Keybindings {
    /// The file the keymap came from: `<config>/keybindings.toml` or `.json`, or Pi's
    /// `<agent dir>/keybindings.json`. `None` when there is no file.
    pub path: Option<PathBuf>,
    /// Pi's defaults for the platform with the file applied, or why the file could not be read,
    /// such as a parse error with the parser's line and column.
    pub keymap: Result<Keymap, String>,
    /// Entries the file sets that have no effect, conflicts, and an ignored second file.
    pub issues: Vec<String>,
}

/// Read the presentation files for `paths`, finding Pi's agent directory and the home directory
/// from this process's environment. Without settings, or with settings that cannot be read,
/// themes still load from the theme directories and `--theme`, and from `kept_theme_paths`,
/// the saved `theme_paths` of the last settings read, as Pi keeps its last settings when they
/// cannot be read again.
pub(crate) fn load(
    paths: &RuntimePaths,
    source: Option<&dyn Source>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
) -> Loaded {
    let cwd = env::current_dir().unwrap_or_default();
    load_in(
        paths,
        source,
        options,
        platform,
        kept_theme_paths,
        |name| env::var_os(name),
        &cwd,
    )
}

/// [`load`] with the environment and working directory given.
pub(crate) fn load_in(
    paths: &RuntimePaths,
    source: Option<&dyn Source>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> Loaded {
    let pi = pi_agent_dir(&var);
    let home = var("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let snapshot = source.and_then(|source| source.open(paths).ok());
    let theme_paths = snapshot.as_ref().map_or_else(
        || kept_theme_paths.to_vec(),
        |snapshot| snapshot.theme_paths.clone(),
    );
    let themes = registry::build(&Sources {
        config: &paths.config,
        pi_agent_dir: pi.as_deref(),
        home: home.as_deref(),
        cwd,
        settings: &theme_paths,
        cli: &options.theme_paths,
        no_themes: options.no_themes,
    });
    Loaded {
        keybindings: keybindings(&paths.config, pi.as_deref(), platform),
        snapshot,
        themes,
        theme_paths,
    }
}

/// Read the first keybinding file that exists (see [`file::locate`]).
pub(crate) fn keybindings(
    config: &Path,
    pi_agent_dir: Option<&Path>,
    platform: Platform,
) -> Keybindings {
    let located = file::locate(config, pi_agent_dir);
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

/// Pi's agent directory, by the daemon's rule: `PI_CODING_AGENT_DIR` with a leading `~`
/// expanded, else `$HOME/.pi/agent`. Empty variables count as unset.
pub(crate) fn pi_agent_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let get = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = get("HOME");
    let Some(dir) = get("PI_CODING_AGENT_DIR") else {
        return home.map(|home| home.join(".pi/agent"));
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
    fn finds_pi_agent_dir_as_the_daemon_does() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            pi_agent_dir(env(&[("HOME", "/home/u")])),
            Some(PathBuf::from("/home/u/.pi/agent"))
        );
        assert_eq!(
            pi_agent_dir(env(&[("HOME", "/home/u"), ("PI_CODING_AGENT_DIR", "")])),
            Some(PathBuf::from("/home/u/.pi/agent"))
        );
        assert_eq!(
            pi_agent_dir(env(&[
                ("HOME", "/home/u"),
                ("PI_CODING_AGENT_DIR", "~/π agent")
            ])),
            Some(PathBuf::from("/home/u/π agent"))
        );
        assert_eq!(
            pi_agent_dir(env(&[("HOME", "/home/u"), ("PI_CODING_AGENT_DIR", "~pi")])),
            Some(PathBuf::from("~pi"))
        );
        assert_eq!(
            pi_agent_dir(env(&[("PI_CODING_AGENT_DIR", "/srv/pi")])),
            Some(PathBuf::from("/srv/pi"))
        );
        assert_eq!(pi_agent_dir(env(&[])), None);
    }

    /// A settings host whose saved theme is `setting` and whose `theme_paths` are `paths`.
    struct Saved {
        setting: Option<&'static str>,
        paths: Vec<PathBuf>,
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

    /// A settings host whose settings cannot be read.
    struct Unreadable;

    impl Source for Unreadable {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Err("settings.toml: expected `=`".into())
        }
    }

    impl Source for Saved {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            let mut draft = crate::settings::Draft::default();
            draft.appearance.theme = self.setting.map(str::to_owned);
            Ok(Snapshot {
                draft,
                models: Vec::new(),
                max_instances: None,
                session: std::sync::Arc::new(Unsaved),
                theme_paths: self.paths.clone(),
            })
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
            ("pi/themes/a.json", "from-pi"),
            ("home/flag.json", "flag"),
        ] {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, theme(name)).unwrap();
        }
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let home = root.path().join("home");
        let pi = root.path().join("pi");
        let var = |name: &str| match name {
            "HOME" => Some(home.clone().into_os_string()),
            "PI_CODING_AGENT_DIR" => Some(pi.clone().into_os_string()),
            _ => None,
        };
        let options = Presentation {
            theme_paths: vec!["~/flag.json".into()],
            ..Presentation::default()
        };
        let source = Saved {
            setting: Some("saved"),
            paths: vec!["saved".into()],
        };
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
            &paths,
            Some(&source),
            &options,
            Platform::default(),
            &kept,
            var,
            root.path(),
        );
        assert_eq!(names(&loaded), ["saved", "configured", "from-pi", "flag"]);
        assert_eq!(loaded.theme_paths, [PathBuf::from("saved")]);
        let snapshot = loaded.snapshot.unwrap();
        assert_eq!(snapshot.draft.appearance.theme.as_deref(), Some("saved"));
        // Settings that cannot be read keep the `theme_paths` of the last ones read.
        let loaded = load_in(
            &paths,
            Some(&Unreadable),
            &options,
            Platform::default(),
            &[PathBuf::from("saved")],
            var,
            root.path(),
        );
        assert_eq!(names(&loaded), ["saved", "configured", "from-pi", "flag"]);
        assert_eq!(loaded.theme_paths, [PathBuf::from("saved")]);
        assert!(loaded.snapshot.is_none());
        // Without a settings host, everything else still loads.
        let loaded = load_in(
            &paths,
            None,
            &options,
            Platform::default(),
            &[],
            var,
            root.path(),
        );
        assert_eq!(names(&loaded), ["configured", "from-pi", "flag"]);
        assert!(loaded.snapshot.is_none());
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
    fn reads_pi_keybindings_when_quip_has_none() {
        let config = tempfile::tempdir().unwrap();
        let pi = tempfile::tempdir().unwrap();
        let path = pi.path().join("keybindings.json");
        fs::write(
            &path,
            r#"{"app.session.new": "ctrl+l", "selectModel": "alt+m", "app.sesion.new": "x"}"#,
        )
        .unwrap();
        let loaded = keybindings(config.path(), Some(pi.path()), Platform::default());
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
