//! The client's presentation files, loaded before the first frame: the keybinding file with its
//! diagnostics. Reads are blocking and bounded by each file's cap.

use crate::keymap::{Keymap, Platform, conflicts, file};
use quip_runtime::RuntimePaths;
use quip_types::compat::{AGENT_DIR_VAR, HOME_AGENT_DIR};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Everything [`load`] read.
pub(crate) struct Loaded {
    pub keybindings: Keybindings,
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

/// Read the presentation files for `paths`, finding the compatible agent directory from this process's
/// environment.
pub(crate) fn load(paths: &RuntimePaths, platform: Platform) -> Loaded {
    let agent_dir = compat_agent_dir(|name| env::var_os(name));
    Loaded {
        keybindings: keybindings(&paths.config, agent_dir.as_deref(), platform),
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
