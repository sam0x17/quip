//! The theme-authoring skill Quip ships: its files match what the terminal
//! embeds and generates, its color roles are the loader's, and a model that
//! follows its steps with the `quip` commands it names gets a theme that the
//! terminal loads.

use quip_tools::skills::{BuiltinSkill, builtin_root, materialize_builtin};
use quip_tui::theme_files::{self, BUILTIN_THEMES};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const NAME: &str = "theme-authoring";

fn skill() -> &'static BuiltinSkill {
    BuiltinSkill::named(NAME).expect("the theme skill is built in")
}

/// With `QUIP_UPDATE_GOLDENS=1`, rewrite a shipped file in the source tree
/// with the bytes it must hold.
fn update(name: &str, contents: &str) {
    if std::env::var_os("QUIP_UPDATE_GOLDENS").is_some() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../quip-tools/src/skills/builtin")
            .join(NAME)
            .join(name);
        fs::write(path, contents).unwrap();
    }
}

#[test]
fn the_shipped_themes_are_the_terminal_s_built_ins_and_load() {
    for (name, embedded) in BUILTIN_THEMES {
        let file = format!("{name}.json");
        update(&file, embedded);
        let shipped = skill().file(&file).expect("the skill ships the theme");
        assert_eq!(
            shipped.as_bytes(),
            embedded.as_bytes(),
            "{file} differs from the terminal's built-in {name}; rerun with QUIP_UPDATE_GOLDENS=1"
        );
        let loaded = theme_files::parse(&file, shipped.as_bytes()).unwrap();
        assert_eq!(loaded.name, name);
        assert_eq!(loaded.appearance, Some(name));
    }
}

#[test]
fn the_shipped_schema_is_the_one_the_loader_s_lists_give() {
    let generated = serde_json::to_string_pretty(&theme_files::schema()).unwrap() + "\n";
    update("theme.schema.json", &generated);
    let shipped = skill().file("theme.schema.json").unwrap();
    assert_eq!(
        shipped, generated,
        "theme.schema.json is stale; rerun with QUIP_UPDATE_GOLDENS=1"
    );
    let schema: serde_json::Value = serde_json::from_str(shipped).unwrap();
    let roles: Vec<&str> = schema["properties"]["colors"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let expected: Vec<&str> = theme_files::color_roles().map(|role| role.name).collect();
    assert_eq!(roles, expected);
    assert!(schema.get("$schema").is_none(), "no external schema URL");
}

/// A role in the skill's list, and the role it defaults to when optional.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    name: String,
    fallback: Option<String>,
}

/// The roles the skill's `## Color roles` section lists, in order: each
/// backquoted name on its bullet lines, with ` (optional, defaults to
/// `ROLE`)` after an optional one.
fn listed_roles(markdown: &str) -> Vec<Listed> {
    let start = markdown
        .find("\n## Color roles\n")
        .expect("a color role section");
    let section = &markdown[start + 1..];
    let section = &section[..section[3..]
        .find("\n## ")
        .map_or(section.len(), |end| end + 3)];
    let mut roles = Vec::new();
    for line in section.lines().filter(|line| line.starts_with("- ")) {
        let (_, mut rest) = line.split_once(": ").expect("an area, then its roles");
        while let Some(open) = rest.find('`') {
            let after = &rest[open + 1..];
            let close = after.find('`').expect("a closed name");
            let name = after[..close].to_owned();
            rest = &after[close + 1..];
            let fallback = rest.strip_prefix(" (optional, defaults to `").map(|tail| {
                let end = tail.find("`)").expect("a closed fallback");
                rest = &tail[end + 2..];
                tail[..end].to_owned()
            });
            roles.push(Listed { name, fallback });
        }
    }
    roles
}

/// Every role the loader knows is listed once, in its order, and marked
/// optional with its fallback exactly when the loader has one. The section
/// says that roles ending in `Bg` are backgrounds, which holds too.
#[test]
fn the_skill_lists_every_color_role_the_loader_knows() {
    let markdown = skill().markdown;
    let expected: Vec<Listed> = theme_files::color_roles()
        .map(|role| Listed {
            name: role.name.to_owned(),
            fallback: role.fallback.map(str::to_owned),
        })
        .collect();
    assert_eq!(listed_roles(markdown), expected);
    assert!(markdown.contains("Roles ending in `Bg` color the cells behind text"));
    for role in theme_files::color_roles() {
        assert_eq!(role.background, role.name.ends_with("Bg"), "{}", role.name);
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap().join("home");
        let state = home.join(".local/share/quip");
        let config = home.join(".quip");
        for directory in [&state, &config, &home.join("dotfiles/themes")] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            _root: root,
            home,
            state,
            config,
        }
    }

    /// `command` through `sh`, as a chat's `bash` tool runs it: with the
    /// chat's `HOME`, `QUIP_HOME` and `QUIP_CONFIG_HOME`, and this build's
    /// `quip` first on `PATH`.
    fn shell(&self, command: &str) -> Output {
        let bin = Path::new(env!("CARGO_BIN_EXE_quip")).parent().unwrap();
        let path = format!("{}:/usr/bin:/bin", bin.display());
        Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("QUIP_HOME", &self.state)
            .env("QUIP_CONFIG_HOME", &self.config)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn run(fixture: &Fixture, command: &str, code: i32) -> String {
    let output = fixture.shell(command);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{command}\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// The skill's `quip …` commands, in order.
fn skill_commands(markdown: &str) -> Vec<&str> {
    markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("quip "))
        .collect()
}

/// A model following the skill: it copies the shipped `dark.json` from the
/// skill's folder, which the daemon writes, renames it, runs the check the
/// skill names after each change, saves the choice and installs a folder of
/// themes with `theme_paths`, all through the commands the skill gives.
#[test]
fn a_model_following_the_skill_makes_a_theme_the_terminal_loads() {
    let fixture = Fixture::new();
    let commands = skill_commands(skill().markdown);
    assert_eq!(
        commands,
        [
            "quip theme check <file>",
            "quip --theme PATH",
            "quip theme check",
            "quip settings set appearance.theme <name>",
            "quip settings init",
            "quip settings set appearance.theme --unset",
            "quip --use-theme <name>",
            "quip theme check",
            "quip theme check",
            r#"quip theme check "$QUIP_CONFIG_HOME/themes/<name>.json""#,
            "quip theme check",
            "quip theme check <file>",
            "quip theme check",
            r#"quip settings set theme_paths '["~/dotfiles/themes"]'"#,
            "quip settings show",
            "quip theme check <path>",
        ],
        "the test follows the skill's commands; update both together"
    );

    // The skill's folder as the daemon writes it.
    let materialized = materialize_builtin(&fixture.state).unwrap();
    assert!(materialized.written.contains(&NAME));
    let folder = builtin_root(&fixture.state).join(NAME);
    for file in skill().files {
        assert_eq!(
            fs::read_to_string(folder.join(file.name)).unwrap(),
            file.contents
        );
    }

    // Create a theme: copy dark.json to <config>/themes/<name>.json and set
    // its name, then check it.
    let mut document: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(folder.join("dark.json")).unwrap()).unwrap();
    document["name"] = "ocean".into();
    document["vars"]["blueBg"] = "#0b3d5c".into();
    let themes = fixture.config.join("themes");
    fs::create_dir_all(&themes).unwrap();
    let file = themes.join("ocean.json");
    fs::write(&file, serde_json::to_string_pretty(&document).unwrap()).unwrap();
    let check = commands[9].replace("<name>", "ocean");
    assert_eq!(
        run(&fixture, &check, 0),
        "Theme \"ocean\" (dark): auto (user) ~/.quip/themes/ocean.json\n\nNo problems found.\n"
    );

    // A mistake is reported with the terminal's text, and the fix passes.
    document["colors"]["accentColor"] = "#ffffff".into();
    fs::write(&file, serde_json::to_string_pretty(&document).unwrap()).unwrap();
    let report = run(
        &fixture,
        &commands[0].replace("<file>", "~/.quip/themes/ocean.json"),
        1,
    );
    assert!(
        report.starts_with("[Theme conflicts]\n  ~/.quip/themes/ocean.json\n    Invalid theme "),
        "{report}"
    );
    assert!(
        report.contains("  - /colors/accentColor: schema is false\n"),
        "{report}"
    );
    document["colors"]
        .as_object_mut()
        .unwrap()
        .remove("accentColor");
    fs::write(&file, serde_json::to_string_pretty(&document).unwrap()).unwrap();
    run(&fixture, &check, 0);

    // Choose it, check the saved setting, and return to system.
    // The skill says to initialize settings when `settings set` finds none.
    let set = commands[3].replace("<name>", "ocean");
    run(&fixture, &set, 1);
    run(&fixture, commands[4], 0);
    run(&fixture, &set, 0);
    let report = run(&fixture, commands[2], 0);
    assert!(
        report.contains("The theme setting \"ocean\" loads.\n"),
        "{report}"
    );
    run(&fixture, commands[5], 0);
    assert!(!run(&fixture, commands[2], 0).contains("theme setting"));

    // Add a folder of themes kept elsewhere through theme_paths.
    let mut paper: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(folder.join("light.json")).unwrap()).unwrap();
    paper["name"] = "paper".into();
    fs::write(
        fixture.home.join("dotfiles/themes/paper.json"),
        paper.to_string(),
    )
    .unwrap();
    run(&fixture, commands[13], 0);
    assert!(run(&fixture, commands[14], 0).contains("theme_paths = [\"~/dotfiles/themes\"]"));
    assert_eq!(
        run(
            &fixture,
            &commands[15].replace("<path>", "~/dotfiles/themes"),
            0
        ),
        "Theme \"paper\" (light): user ~/dotfiles/themes/paper.json\n  The terminal watches paper.json in a themes directory, not this file, so edits to it show after /reload.\n\nNo problems found.\n"
    );

    // The shipped files load where the daemon wrote them, as the built-ins
    // they replace would.
    let report = run(
        &fixture,
        &format!("quip theme check '{}'", folder.join("light.json").display()),
        0,
    );
    assert!(
        report.starts_with("Theme \"light\" (light, replaces the built-in theme): "),
        "{report}"
    );

    // The flags the skill names parse.
    for flags in [
        commands[1].replace("PATH", "~/.quip/themes/ocean.json"),
        commands[6].replace("<name>", "ocean"),
    ] {
        let output = fixture.shell(&format!("{flags} --help"));
        assert!(output.status.success(), "{flags}: {output:?}");
    }
}
