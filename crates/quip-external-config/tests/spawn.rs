//! The spawn allowlist, against the shared fake CLIs in `fixtures/fake-cli`.
//! The fakes log every invocation with its home and fail when the home is
//! not an existing, empty directory.

mod support;

use quip_external_config::{
    CliQuery, EnvView, ProcessSpawner, RealFs, SpawnError, Spawner,
    codex::{
        catalog::{self, CatalogSource, parse_catalog},
        layers::CodexConfigView,
    },
    spawn::{
        MAX_CATALOG_STDOUT_BYTES, MAX_STDOUT_BYTES, claude_version, codex_version, find_program,
        parse_version,
    },
};
use std::{
    collections::HashSet,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.path().join("tmp")).unwrap();
        for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let path = bin.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { root }
    }

    fn log(&self) -> PathBuf {
        self.root.path().join("fake-cli.log")
    }

    fn temp(&self) -> PathBuf {
        self.root.path().join("tmp")
    }

    fn env(&self) -> EnvView {
        EnvView::from_vars([
            (
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.path().join("bin").display()),
            ),
            ("FAKE_CLI_LOG", self.log().display().to_string()),
            ("HOME", self.root.path().join("home").display().to_string()),
            // A real home the child must never see.
            ("CODEX_HOME", "/nonexistent/real-codex-home".into()),
            ("CLAUDE_CONFIG_DIR", "/nonexistent/real-claude".into()),
            ("CLAUDECODE", "1".into()),
            ("CLAUDE_CODE_CHILD_SESSION", "x".into()),
        ])
    }

    fn spawner(&self) -> ProcessSpawner {
        ProcessSpawner::new(self.temp())
    }

    /// `(program, home, arguments)` for each logged invocation.
    fn invocations(&self) -> Vec<(String, PathBuf, String)> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let mut fields = line.splitn(3, '\t');
                let program = fields.next().unwrap().to_owned();
                let home = fields.next().unwrap().split_once('=').unwrap().1.into();
                let arguments = fields.next().unwrap_or_default().to_owned();
                (program, home, arguments)
            })
            .collect()
    }
}

#[test]
fn argv_outside_the_allowlist_is_refused() {
    for allowed in [
        &["claude", "--version"][..],
        &["/opt/bin/codex", "--version"],
        &["codex", "debug", "models", "--bundled"],
    ] {
        assert!(CliQuery::from_argv(allowed).is_ok(), "{allowed:?}");
    }
    let refused: &[&[&str]] = &[
        &[],
        &["claude"],
        &["claude", "-p", "hi"],
        &["claude", "--version", "--debug"],
        &["claude", "auth", "status", "--json"],
        &["claude", "auth", "status", "--text"],
        &["claude", "--resume", "x"],
        &["codex"],
        &["codex", "exec", "hi"],
        &["codex", "app-server"],
        &["codex", "login", "status"],
        &["codex", "debug", "models"],
        &["codex", "debug", "models", "--bundled", "--json"],
        &["codex", "doctor"],
        &["claude-wrapper", "--version"],
        &["sh", "-c", "claude --version"],
    ];
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner();
    for argv in refused {
        assert_eq!(
            CliQuery::from_argv(argv),
            Err(SpawnError::NotAllowed),
            "{argv:?}"
        );
        let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
        assert_eq!(
            spawner.run_argv(&argv, &sandbox.env()),
            Err(SpawnError::NotAllowed)
        );
    }
    assert!(
        sandbox.invocations().is_empty(),
        "a refused argv reached a process"
    );
}

#[test]
fn every_spawn_gets_a_fresh_deleted_empty_home() {
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner();
    let env = sandbox.env();
    assert_eq!(claude_version(&spawner, &env).as_deref(), Some("2.1.340"));
    assert_eq!(codex_version(&spawner, &env).as_deref(), Some("0.175.0"));
    assert_eq!(codex_version(&spawner, &env).as_deref(), Some("0.175.0"));
    let catalog = spawner.run(CliQuery::CodexBundledModels, &env).unwrap();
    // Like the real catalog, the fake's is larger than a version query may print.
    assert!(catalog.stdout.len() > MAX_STDOUT_BYTES, "{catalog:?}");
    let catalog = parse_catalog(
        &catalog.stdout,
        &quip_external_config::label(Path::new("bundled"), &env),
    )
    .unwrap();
    assert_eq!(catalog.entries.len(), 3);
    let argv: Vec<&OsStr> = ["claude", "--version"].iter().map(OsStr::new).collect();
    assert!(spawner.run_argv(&argv, &env).is_ok());

    let invocations = sandbox.invocations();
    let programs: Vec<_> = invocations
        .iter()
        .map(|(program, _, arguments)| format!("{program} {arguments}"))
        .collect();
    assert_eq!(
        programs,
        [
            "claude --version",
            "codex --version",
            "codex --version",
            "codex debug models --bundled",
            "claude --version"
        ]
    );
    let mut homes = HashSet::new();
    for (_, home, _) in &invocations {
        assert!(home.starts_with(sandbox.temp()), "{home:?}");
        assert!(!home.exists(), "{home:?} was not deleted");
        assert!(homes.insert(home.clone()), "{home:?} was reused");
    }
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
}

#[test]
fn the_child_environment_drops_session_variables() {
    let sandbox = Sandbox::new();
    let script = sandbox.root.path().join("bin/claude");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"${CLAUDECODE-unset}\" \"${CLAUDE_CODE_CHILD_SESSION-unset}\" \"${CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC-unset}\" \"$(pwd -P)\"\n",
    )
    .unwrap();
    let output = sandbox
        .spawner()
        .run(CliQuery::ClaudeVersion, &sandbox.env())
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let fields: Vec<_> = text.trim().split('|').collect();
    assert_eq!(&fields[..3], ["unset", "unset", "1"]);
    let temp = std::fs::canonicalize(sandbox.temp()).unwrap();
    assert!(Path::new(fields[3]).starts_with(&temp), "{text}");
}

#[test]
fn failures_are_typed() {
    let sandbox = Sandbox::new();
    let env = EnvView::from_vars([("PATH", "/nonexistent")]);
    assert_eq!(
        sandbox.spawner().run(CliQuery::CodexVersion, &env),
        Err(SpawnError::NotFound)
    );
    assert_eq!(claude_version(&sandbox.spawner(), &env), None);
    assert_eq!(
        find_program("codex", &EnvView::from_vars([("PATH", "relative/bin")])),
        None
    );

    std::fs::write(
        sandbox.root.path().join("bin/codex"),
        "#!/bin/sh\nsleep 5\n",
    )
    .unwrap();
    let slow = sandbox
        .spawner()
        .with_timeout(std::time::Duration::from_millis(200))
        .run(CliQuery::CodexVersion, &sandbox.env());
    assert_eq!(slow, Err(SpawnError::TimedOut));
    std::fs::write(sandbox.root.path().join("bin/codex"), "#!/bin/sh\nexit 3\n").unwrap();
    assert_eq!(
        sandbox
            .spawner()
            .run(CliQuery::CodexVersion, &sandbox.env()),
        Err(SpawnError::Failed(Some(3)))
    );
    std::fs::write(
        sandbox.root.path().join("bin/codex"),
        "#!/bin/sh\nhead -c 70000 /dev/zero\n",
    )
    .unwrap();
    assert_eq!(
        sandbox
            .spawner()
            .run(CliQuery::CodexVersion, &sandbox.env()),
        Err(SpawnError::OutputTooLarge)
    );
    // The bundled catalog has its own, larger cap.
    std::fs::write(
        sandbox.root.path().join("bin/codex"),
        "#!/bin/sh\nhead -c 70000 /dev/zero\n",
    )
    .unwrap();
    let catalog = sandbox
        .spawner()
        .run(CliQuery::CodexBundledModels, &sandbox.env())
        .unwrap();
    assert_eq!(catalog.stdout.len(), 70_000);
    std::fs::write(
        sandbox.root.path().join("bin/codex"),
        format!(
            "#!/bin/sh\nhead -c {} /dev/zero\n",
            MAX_CATALOG_STDOUT_BYTES + 1
        ),
    )
    .unwrap();
    assert_eq!(
        sandbox
            .spawner()
            .run(CliQuery::CodexBundledModels, &sandbox.env()),
        Err(SpawnError::OutputTooLarge)
    );
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
}

#[test]
fn the_catalog_falls_back_to_the_bundled_query_through_the_fake_cli() {
    let sandbox = Sandbox::new();
    let env = sandbox.env();
    let home = sandbox.root.path().join("home/.codex");
    std::fs::create_dir_all(&home).unwrap();
    // A cache written by another Codex version is ignored, as Codex ignores it.
    std::fs::write(
        home.join("models_cache.json"),
        r#"{"client_version":"0.174.0","models":[{"slug":"stale","context_window":1}]}"#,
    )
    .unwrap();
    let config = CodexConfigView {
        home,
        layers: Vec::new(),
        pin: None,
        project_root: None,
        trusted: false,
        notices: Vec::new(),
        errors: Vec::new(),
    };
    let spawner = sandbox.spawner();
    let version = codex_version(&spawner, &env);
    let load = catalog::load(&config, &RealFs, &spawner, &env, version.as_deref());
    assert_eq!(load.source, CatalogSource::Bundled, "{:?}", load.errors);
    assert!(load.errors.is_empty());
    let slugs: Vec<_> = load
        .entries
        .iter()
        .map(|entry| entry.slug.as_str())
        .collect();
    assert_eq!(slugs, ["fake-large", "fake-chat-only", "fake-hidden"]);
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
}

#[test]
fn the_fakes_refuse_other_invocations_and_non_empty_homes() {
    let sandbox = Sandbox::new();
    let home = sandbox.root.path().join("busy-home");
    std::fs::create_dir(&home).unwrap();
    let run = |program: &str, variable: &str, home: &Path, arguments: &[&str]| {
        Command::new(sandbox.root.path().join("bin").join(program))
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(variable, home)
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(
        run("claude", "CLAUDE_CONFIG_DIR", &home, &["--version"]),
        Some(0)
    );
    assert_eq!(
        run("claude", "CLAUDE_CONFIG_DIR", &home, &["-p", "hi"]),
        Some(97)
    );
    assert_eq!(run("codex", "CODEX_HOME", &home, &["exec", "hi"]), Some(97));
    assert_eq!(
        run("codex", "CODEX_HOME", &home, &["debug", "models"]),
        Some(97)
    );
    // The fake codex marks its home like the real one, so a reuse fails.
    assert_eq!(run("codex", "CODEX_HOME", &home, &["--version"]), Some(0));
    assert_eq!(run("codex", "CODEX_HOME", &home, &["--version"]), Some(98));
    std::fs::write(home.join("settings.json"), "{}").unwrap();
    assert_eq!(
        run("claude", "CLAUDE_CONFIG_DIR", &home, &["--version"]),
        Some(98)
    );
    assert_eq!(
        run(
            "claude",
            "CLAUDE_CONFIG_DIR",
            Path::new("/nonexistent"),
            &["--version"]
        ),
        Some(98)
    );
}

#[test]
fn the_rules_match_the_tested_cli_versions() {
    // Changing a fake CLI's version must force a review of the rules checked
    // against that version.
    assert!(
        FAKE_CLAUDE.contains(&format!(
            "FAKE_CLAUDE_VERSION:-{}}}",
            quip_external_config::claude::models::TESTED_CLAUDE_VERSION
        )),
        "fixtures/fake-cli/claude reports another version; review claude::models::ALIASES"
    );
    assert!(
        FAKE_CODEX.contains(&format!(
            "FAKE_CODEX_VERSION:-{}}}",
            quip_external_config::codex::TESTED_CODEX_VERSION
        )),
        "fixtures/fake-cli/codex reports another version; review the Codex rules"
    );
}

#[test]
fn versions_parse_from_both_clis() {
    assert_eq!(
        parse_version(b"2.1.340 (Claude Code)\n").as_deref(),
        Some("2.1.340")
    );
    assert_eq!(
        parse_version(b"codex-cli 0.175.0\n").as_deref(),
        Some("0.175.0")
    );
    assert_eq!(
        parse_version(b"codex-cli v0.176.0-alpha.2").as_deref(),
        Some("0.176.0-alpha.2")
    );
    assert_eq!(parse_version(b"no version here"), None);
    assert_eq!(parse_version(&[0xff, 0xfe]), None);
}
