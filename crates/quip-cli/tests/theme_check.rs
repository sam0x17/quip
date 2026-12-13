//! `quip theme check`: theme files loaded with the terminal's rules, without
//! a daemon, reporting the terminal's `[Theme conflicts]` text and exiting 1
//! on any problem.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output, Stdio},
};

struct Fixture {
    _root: tempfile::TempDir,
    /// The canonical home directory, so paths under it show as `~`.
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap().join("home");
        fs::create_dir_all(home.join(".quip/themes")).unwrap();
        fs::create_dir_all(home.join("work")).unwrap();
        // Quip keeps its settings in an owner-only directory.
        fs::set_permissions(home.join(".quip"), fs::Permissions::from_mode(0o700)).unwrap();
        Self { _root: root, home }
    }

    fn write(&self, path: &str, text: &str) -> PathBuf {
        let path = self.home.join(path);
        fs::write(&path, text).unwrap();
        path
    }

    /// Write `settings.toml`, owner-only as Quip writes it.
    fn settings(&self, text: &str) {
        let path = self.write(".quip/settings.toml", text);
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_quip"))
            .env("HOME", &self.home)
            .env_remove("QUIP_HOME")
            .env_remove("QUIP_CONFIG_HOME")
            .env_remove(quip_types::compat::AGENT_DIR_VAR)
            .current_dir(self.home.join("work"))
            .arg("--state-dir")
            .arg(self.home.join("state"))
            .arg("--config-dir")
            .arg(self.home.join(".quip"))
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

/// A theme file: the built-in `dark` under another name.
fn theme(name: &str) -> String {
    let (_, dark) = quip_tui::theme_files::BUILTIN_THEMES[0];
    let mut document: serde_json::Value = serde_json::from_str(dark).unwrap();
    document["name"] = name.into();
    serde_json::to_string_pretty(&document).unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn expect(output: &Output, code: i32, text: &str) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}{}",
        stdout(output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(output), text);
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn a_good_theme_file_loads_and_exits_0_without_a_daemon_or_state() {
    let fixture = Fixture::new();
    fixture.write(".quip/themes/ocean.json", &theme("ocean"));
    let output = fixture.quip(&["theme", "check", "../.quip/themes/ocean.json"]);
    expect(
        &output,
        0,
        "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json\n\nNo problems found.\n",
    );
    assert!(!fixture.home.join("state").exists());
}

/// A file that does not load, and a name an earlier file defines, get the
/// terminal's `[Theme conflicts]` lines, and the command exits 1.
#[test]
fn problems_print_the_theme_conflicts_text_and_exit_1() {
    let fixture = Fixture::new();
    let broken = fixture.write(
        ".quip/themes/broken.json",
        &theme("broken").replace("\"accent\": \"violet\"", "\"accent\": \"base03\""),
    );
    let output = fixture.quip(&["theme", "check", &broken.to_string_lossy()]);
    expect(
        &output,
        1,
        "[Theme conflicts]\n  ~/.quip/themes/broken.json\n    Variable reference not found: base03\n\n1 problem found.\n",
    );

    fixture.write("work/ocean.json", &theme("ocean"));
    fixture.write(".quip/themes/ocean.json", &theme("ocean"));
    assert!(fixture.quip(&["settings", "init"]).status.success());
    let set = fixture.quip(&["settings", "set", "theme_paths", r#"["~/work/ocean.json"]"#]);
    assert!(set.status.success(), "{set:?}");
    let output = fixture.quip(&["theme", "check", "~/.quip/themes/ocean.json"]);
    expect(
        &output,
        1,
        "[Theme conflicts]\n  \"ocean\" collision:\n    ✓ user ~/work/ocean.json\n    ✗ ~/.quip/themes/ocean.json (skipped)\n\n1 problem found.\n",
    );
}

/// Without paths, every theme file and the saved theme setting are checked,
/// as `quip settings set appearance.theme` writes it.
#[test]
fn without_paths_the_saved_theme_setting_is_checked() {
    let fixture = Fixture::new();
    fixture.write(".quip/themes/ocean.json", &theme("ocean"));
    let init = fixture.quip(&["settings", "init"]);
    assert!(init.status.success(), "{init:?}");
    let set = fixture.quip(&["settings", "set", "appearance.theme", "light/ocean"]);
    assert!(set.status.success(), "{set:?}");
    expect(
        &fixture.quip(&["theme", "check"]),
        0,
        "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json\nThe theme setting \"light/ocean\" loads.\n\nNo problems found.\n",
    );

    let set = fixture.quip(&["settings", "set", "appearance.theme", "solarized"]);
    assert!(set.status.success(), "{set:?}");
    expect(
        &fixture.quip(&["theme", "check"]),
        1,
        "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json\nError: Failed to load theme \"solarized\": Theme not found: solarized\n\n1 problem found.\n",
    );
}

/// Settings that cannot be read are a problem, and the themes still load.
#[test]
fn unreadable_settings_are_reported_first() {
    let fixture = Fixture::new();
    fixture.write(".quip/themes/ocean.json", &theme("ocean"));
    fixture.settings("revision = [");
    let output = fixture.quip(&["theme", "check", "~/.quip/themes/ocean.json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("settings.toml error: "), "{text}");
    assert_eq!(
        lines[1],
        "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json"
    );
    assert_eq!(lines.last(), Some(&"1 problem found."));
}

/// Escape sequences in a theme's name and file name are removed.
#[test]
fn control_characters_never_reach_the_terminal() {
    let fixture = Fixture::new();
    fixture.write(
        ".quip/themes/x\u{1b}[2J.json",
        &theme("evil\u{1b}]0;title\u{7}name"),
    );
    let output = fixture.quip(&["theme", "check", "~/.quip/themes"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = stdout(&output);
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{7}'),
        "{text:?}"
    );
    assert!(
        text.starts_with("Theme \"evilname\" (dark): auto (user) ~/.quip/themes/x.json\n"),
        "{text}"
    );
}

#[test]
fn the_help_names_the_command() {
    let output = fixture_free_help();
    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert!(
        text.contains("Load theme files as the terminal does"),
        "{text}"
    );
    assert!(
        text.contains("Exit status: 0 without problems, 1 with any."),
        "{text}"
    );
}

fn fixture_free_help() -> Output {
    Command::new(env!("CARGO_BIN_EXE_quip"))
        .args(["theme", "check", "--help"])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
