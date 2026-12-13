//! The spawn allowlist, against the shared fake CLIs in `fixtures/fake-cli`.
//! The fakes log every invocation with its home and fail when the home is
//! not an existing, empty directory.

mod support;

use quip_external_config::{
    CliQuery, EnvView, ExplicitQuery, ProcessSpawner, RealFs, SpawnError, Spawner,
    claude::auth_status::{self, AuthStatus, AuthStatusError, LoginState},
    codex::{
        catalog::{self, CatalogSource, parse_catalog},
        layers::CodexConfigView,
    },
    scrub::Scrubber,
    spawn::{
        MAX_CATALOG_STDOUT_BYTES, MAX_EXPLICIT_STDERR_BYTES, MAX_STDOUT_BYTES, claude_version,
        codex_version, find_program, parse_version,
    },
};
use std::{
    collections::HashSet,
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use support::{FakeSpawner, sentinel::Sentinel};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");

struct Sandbox {
    root: tempfile::TempDir,
}

/// Runs a fake CLI the sandbox just wrote, again after a short wait while
/// Linux reports it busy. Another test's fork can hold the script's write
/// descriptor until that child execs, so a script written moments before can
/// fail with `ExecutableFileBusy`, as the crate's own spawner allows for.
fn retrying_busy<T>(mut run: impl FnMut() -> std::io::Result<T>) -> T {
    for attempt in 1..=20u64 {
        match run() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
            result => return result.unwrap(),
        }
    }
    run().unwrap()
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
    assert_eq!(claude_version(&spawner, &env).as_deref(), Some("2.1.341"));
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
        refusal: None,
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
        let mut command = Command::new(sandbox.root.path().join("bin").join(program));
        command
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(variable, home);
        retrying_busy(|| command.output()).status.code()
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
    // A credential or configuration file in a temporary home has its own
    // status, so a test can tell it from a merely reused home.
    std::fs::remove_dir_all(&home).unwrap();
    for name in [".credentials.json", "settings.json", ".claude.json"] {
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(name), "{}").unwrap();
        assert_eq!(
            run("claude", "CLAUDE_CONFIG_DIR", &home, &["--version"]),
            Some(95),
            "{name}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
    for name in ["auth.json", "config.toml"] {
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(name), "").unwrap();
        assert_eq!(
            run("codex", "CODEX_HOME", &home, &["--version"]),
            Some(95),
            "{name}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join("other"), "").unwrap();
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
            quip_external_config::codex::FIXTURE_CODEX_VERSION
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

/// The explicit-only row: `auth status --json` answers from a fixture with
/// the real config dir, but only with nonessential traffic off and outside
/// another session. Every other argv still exits 97.
#[test]
fn the_fake_claude_answers_auth_status_from_fixtures_only() {
    let sandbox = Sandbox::new();
    let config = sandbox.root.path().join("home/.claude");
    std::fs::create_dir_all(&config).unwrap();
    // A real config dir holds settings and credentials; this row allows it.
    std::fs::write(config.join("settings.json"), "{}").unwrap();
    std::fs::write(config.join(".credentials.json"), "{}").unwrap();
    let fixture = sandbox.root.path().join("auth-status.json");
    std::fs::write(&fixture, AUTH_NONE).unwrap();
    let run = |arguments: &[&str], extra: &[(&str, &str)]| {
        let mut command = Command::new(sandbox.root.path().join("bin/claude"));
        command
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", &config)
            .env("FAKE_CLI_LOG", sandbox.log())
            .env("FAKE_CLAUDE_AUTH", &fixture)
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        for (name, value) in extra {
            command.env(name, value);
        }
        retrying_busy(|| command.output())
    };
    let output = run(
        &["auth", "status", "--json"],
        &[("FAKE_CLAUDE_AUTH_EXIT", "1")],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, AUTH_NONE.as_bytes());
    let output = run(
        &["auth", "status", "--json"],
        &[("FAKE_CLAUDE_AUTH_STDERR", "warning: something")],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stderr, b"warning: something\n");
    let refused = [
        (
            &["auth", "status", "--json"][..],
            &[("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "0")][..],
            96,
        ),
        (&["auth", "status", "--json"], &[("CLAUDECODE", "1")], 94),
        (
            &["auth", "status", "--json"],
            &[("CLAUDE_CODE_CHILD_X", "1")],
            94,
        ),
        (
            &["auth", "status", "--json"],
            &[("FAKE_CLAUDE_AUTH", "/nonexistent")],
            93,
        ),
        (&["auth", "status", "--text"], &[], 95),
        (&["auth", "status"], &[], 95),
        (&["auth", "login"], &[], 95),
        (&["-p", "hi"], &[], 95),
        (&["--input-format", "stream-json"], &[], 95),
        (&["setup-token"], &[], 95),
    ];
    for (arguments, extra, status) in refused {
        let output = run(arguments, extra);
        assert_eq!(
            output.status.code(),
            Some(status),
            "{arguments:?} {extra:?}"
        );
        assert!(output.stdout.is_empty(), "{arguments:?}");
    }
    // The real config dir fails the temporary-home check (95); with an empty
    // directory the same argv reach the allowlist check.
    let empty = sandbox.root.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    for arguments in [
        &["auth", "status", "--text"][..],
        &["auth", "status"],
        &["auth", "login"],
        &["auth", "logout"],
        &["-p", "hi"],
        &["--input-format", "stream-json", "-p"],
        &["setup-token"],
        &["--version", "--debug"],
    ] {
        let mut command = Command::new(sandbox.root.path().join("bin/claude"));
        command
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", &empty);
        let status = retrying_busy(|| command.status());
        assert_eq!(status.code(), Some(97), "{arguments:?}");
    }
    let logged = sandbox.invocations();
    assert!(
        logged
            .iter()
            .all(|(program, home, _)| program == "claude" && home == &config),
        "{logged:?}"
    );
}

/// Every fixture is the JSON Claude Code 2.1.340 printed, with the fields
/// Quip reads.
#[test]
fn the_auth_status_fixtures_parse_as_json_with_a_login_state() {
    for (name, text) in AUTH_FIXTURES {
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert!(value["loggedIn"].is_boolean(), "{name}");
        assert!(value["authMethod"].is_string(), "{name}");
        assert!(
            value.get("email").is_none_or(serde_json::Value::is_null),
            "{name}"
        );
    }
}

const AUTH_NONE: &str = include_str!("../../../fixtures/claude-2.1.341/auth-status/none.json");

const AUTH_FIXTURES: [(&str, &str); 11] = [
    ("none", AUTH_NONE),
    (
        "api-key",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/api-key.json"),
    ),
    (
        "auth-token",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/auth-token.json"),
    ),
    (
        "api-key-and-auth-token",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/api-key-and-auth-token.json"),
    ),
    (
        "setup-token",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/setup-token.json"),
    ),
    (
        "api-key-helper",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/api-key-helper.json"),
    ),
    (
        "bedrock",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/bedrock.json"),
    ),
    (
        "anthropic-aws",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/anthropic-aws.json"),
    ),
    (
        "claude-ai",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/claude-ai.json"),
    ),
    (
        "login-managed-key",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/login-managed-key.json"),
    ),
    (
        "force-login-console",
        include_str!("../../../fixtures/claude-2.1.341/auth-status/force-login-console.json"),
    ),
];

/// The view for the explicit row: the sandbox's, with a real-looking config
/// dir and a fixture for the fake.
fn explicit_env(sandbox: &Sandbox, fixture: &Path, extra: &[(&str, &str)]) -> EnvView {
    let config = sandbox.root.path().join("home/.claude");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), "{}").unwrap();
    let mut vars: Vec<(String, String)> = sandbox
        .env()
        .iter()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .filter(|(name, _)| name != "CLAUDE_CONFIG_DIR")
        .collect();
    vars.push(("CLAUDE_CONFIG_DIR".into(), config.display().to_string()));
    vars.push(("FAKE_CLAUDE_AUTH".into(), fixture.display().to_string()));
    vars.extend(
        extra
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    EnvView::from_vars(vars)
}

#[test]
fn explicit_queries_run_only_on_a_spawner_built_for_them() {
    assert_eq!(
        ExplicitQuery::from_argv(&["/usr/local/bin/claude", "auth", "status", "--json"]),
        Ok(ExplicitQuery::ClaudeAuthStatus)
    );
    assert_eq!(
        ExplicitQuery::from_argv(&["/opt/bin/codex", "login", "status"]),
        Ok(ExplicitQuery::CodexLoginStatus)
    );
    let refused: &[&[&str]] = &[
        &["claude", "auth", "status"],
        &["claude", "auth", "status", "--text"],
        &["claude", "auth", "status", "--json", "--text"],
        &["claude", "auth", "login"],
        &["claude", "-p", "hi"],
        &["claude", "--version"],
        &["codex", "login"],
        &["codex", "login", "status", "--json"],
        &["codex", "logout"],
        &["codex", "exec", "hi"],
        &["codex", "app-server"],
        &["sh", "-c", "claude auth status --json"],
    ];
    for argv in refused {
        assert_eq!(
            ExplicitQuery::from_argv(argv),
            Err(SpawnError::NotAllowed),
            "{argv:?}"
        );
    }

    let sandbox = Sandbox::new();
    let fixture = sandbox.root.path().join("auth.json");
    std::fs::write(&fixture, AUTH_NONE).unwrap();
    let env = explicit_env(&sandbox, &fixture, &[]);
    // A plain spawner, and a fake that doesn't override the method, refuse.
    assert_eq!(
        sandbox.spawner().run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env)
        ),
        Err(SpawnError::NotAllowed)
    );
    assert_eq!(
        FakeSpawner::default().run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env)
        ),
        Err(SpawnError::NotAllowed)
    );
    assert_eq!(
        auth_status::check(&sandbox.spawner(), &env, &Scrubber::from_env(&env)),
        Err(AuthStatusError::Spawn(SpawnError::NotAllowed))
    );
    // The static path never runs it, even on an explicit spawner.
    let explicit = sandbox.spawner().allow_explicit_queries();
    for argv in [
        &["claude", "auth", "status", "--json"][..],
        &["codex", "login", "status"],
        &["claude", "auth", "status", "--text"],
        &["claude", "-p", "hi"],
        &["codex", "exec", "hi"],
        &["codex", "app-server"],
    ] {
        let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
        assert_eq!(explicit.run_argv(&argv, &env), Err(SpawnError::NotAllowed));
    }
    assert!(
        sandbox.invocations().is_empty(),
        "{:?}",
        sandbox.invocations()
    );
}

#[test]
fn auth_status_runs_with_the_real_config_dir_outside_any_project() {
    let sandbox = Sandbox::new();
    let fixture = sandbox.root.path().join("auth.json");
    std::fs::write(&fixture, AUTH_NONE).unwrap();
    // The sandbox view sets CLAUDECODE and a CLAUDE_CODE_CHILD_ variable; the
    // fake exits 94 if either reaches it, and 96 without nonessential
    // traffic off.
    let env = explicit_env(&sandbox, &fixture, &[("FAKE_CLAUDE_AUTH_EXIT", "1")]);
    let spawner = sandbox.spawner().allow_explicit_queries();
    let output = spawner
        .run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env),
        )
        .unwrap();
    assert_eq!(output.status, Some(1));
    assert_eq!(output.stdout, AUTH_NONE.as_bytes());
    assert_eq!(output.stderr, "");
    // Signed out exits 1 and is still an answer.
    let status = auth_status::check(&spawner, &env, &Scrubber::from_env(&env)).unwrap();
    assert_eq!(status.login(), LoginState::SignedOut);
    let invocations = sandbox.invocations();
    assert_eq!(invocations.len(), 2);
    for (program, home, arguments) in &invocations {
        assert_eq!(program, "claude");
        assert_eq!(home, &sandbox.root.path().join("home/.claude"));
        assert_eq!(arguments, "auth status --json");
    }
    // The working directory was a fresh temporary one, now removed.
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
    let script = sandbox.root.path().join("bin/claude");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '{\"loggedIn\":false,\"authMethod\":\"none\",\"cwd\":\"%s\"}' \"$(pwd -P)\"\n",
    )
    .unwrap();
    let output = spawner
        .run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env),
        )
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let temp = std::fs::canonicalize(sandbox.temp()).unwrap();
    assert!(
        Path::new(value["cwd"].as_str().unwrap()).starts_with(&temp),
        "{value}"
    );
}

#[test]
fn every_auth_status_fixture_maps_to_a_login_state() {
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner().allow_explicit_queries();
    let fixture = sandbox.root.path().join("auth.json");
    for (name, text) in AUTH_FIXTURES {
        std::fs::write(&fixture, text).unwrap();
        let env = explicit_env(&sandbox, &fixture, &[]);
        let status = auth_status::check(&spawner, &env, &Scrubber::from_env(&env)).unwrap();
        let expected = match name {
            "none" => LoginState::SignedOut,
            "claude-ai" => LoginState::Subscription,
            "login-managed-key" => LoginState::KeychainKey,
            _ => LoginState::Other,
        };
        assert_eq!(status.login(), expected, "{name}");
        assert_eq!(AuthStatus::parse(text.as_bytes()), Some(status.clone()));
    }
    let claude_ai = AuthStatus::parse(AUTH_FIXTURES[8].1.as_bytes()).unwrap();
    assert_eq!(
        claude_ai,
        AuthStatus {
            logged_in: true,
            auth_method: "claude.ai".into(),
            api_key_source: None,
            api_provider: Some("firstParty".into()),
        }
    );
    // Account fields are never kept.
    for field in ["max", "subscriptionType", "storedClaudeAiLogin", "orgName"] {
        assert!(!format!("{claude_ai:?}").contains(field), "{field}");
    }
    assert_eq!(
        claude_ai.label(),
        "authMethod claude.ai, apiProvider firstParty"
    );
    let managed = AuthStatus::parse(AUTH_FIXTURES[9].1.as_bytes()).unwrap();
    assert_eq!(
        managed.label(),
        "authMethod api_key, apiKeySource /login managed key, apiProvider firstParty"
    );
    // Odd values become labels; missing fields and other shapes are no answer.
    let odd = AuthStatus::parse(
        br#"{"loggedIn":true,"authMethod":"x y","apiKeySource":"/etc/key path","apiProvider":7}"#,
    );
    assert_eq!(odd, None);
    let odd = AuthStatus::parse(
        br#"{"loggedIn":true,"authMethod":"x y","apiKeySource":"/etc/key path"}"#,
    )
    .unwrap();
    assert_eq!(odd.label(), "authMethod <other>, apiKeySource <other>");
    for text in [
        &b"[]"[..],
        b"{}",
        br#"{"loggedIn":"yes","authMethod":"none"}"#,
        b"not json",
    ] {
        assert_eq!(AuthStatus::parse(text), None);
    }
}

#[test]
fn auth_status_stderr_is_scrubbed_and_capped() {
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner().allow_explicit_queries();
    let key = Sentinel::new();
    let token = Sentinel::oauth_shaped();
    let fixture = sandbox.root.path().join("auth.json");
    std::fs::write(&fixture, "warning: not json").unwrap();
    // The known key straddles the 512-byte cut; the bearer token is only
    // recognisable by its shape.
    let stderr = format!(
        "{}{} Authorization: Bearer {} {}",
        "w".repeat(500),
        key.as_str(),
        token.as_str(),
        "x".repeat(10_000)
    );
    let env = explicit_env(
        &sandbox,
        &fixture,
        &[
            ("ANTHROPIC_API_KEY", key.as_str()),
            ("FAKE_CLAUDE_AUTH_STDERR", &stderr),
            ("FAKE_CLAUDE_AUTH_EXIT", "2"),
        ],
    );
    let output = spawner
        .run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env),
        )
        .unwrap();
    assert_eq!(output.status, Some(2));
    // Scrubbed first, then cut: the key is redacted whole, not cut in two.
    assert_eq!(output.stderr.len(), MAX_EXPLICIT_STDERR_BYTES);
    assert_eq!(output.stderr, format!("{}<redacted> A", "w".repeat(500)));
    key.assert_absent("auth status stderr", &output.stderr);
    key.assert_absent("explicit output debug", format!("{output:?}"));
    let error = auth_status::check(&spawner, &env, &Scrubber::from_env(&env)).unwrap_err();
    let AuthStatusError::Unreadable { status, stderr } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(*status, Some(2));
    key.assert_absent("the check error", error.to_string());
    key.assert_absent("the check error", stderr);
    // The token shape is redacted wherever it falls inside the window.
    let env = explicit_env(
        &sandbox,
        &fixture,
        &[(
            "FAKE_CLAUDE_AUTH_STDERR",
            &format!("failed: Bearer {} and {}", token.as_str(), key.as_str()),
        )],
    );
    let error = auth_status::check(&spawner, &env, &Scrubber::from_env(&env)).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "claude auth status printed no status (exit status 0): failed: Bearer <redacted> and {}",
            key.as_str()
        ),
        "a value is redacted only when a known secret or its shape gives it away"
    );
    token.assert_absent("the check error", error.to_string());
    // A missing fixture is the fake's own failure, still with a status.
    let env = explicit_env(&sandbox, Path::new("/nonexistent"), &[]);
    assert_eq!(
        auth_status::check(&spawner, &env, &Scrubber::from_env(&env))
            .unwrap_err()
            .to_string(),
        "claude auth status printed no status (exit status 93): fake claude: FAKE_CLAUDE_AUTH names no fixture"
    );
    // A hung command times out.
    std::fs::write(
        sandbox.root.path().join("bin/claude"),
        "#!/bin/sh\nsleep 5\n",
    )
    .unwrap();
    let slow = sandbox
        .spawner()
        .allow_explicit_queries()
        .with_timeout(std::time::Duration::from_millis(200));
    assert_eq!(
        auth_status::check(&slow, &env, &Scrubber::from_env(&env)),
        Err(AuthStatusError::Spawn(SpawnError::TimedOut))
    );
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
}

/// The check's stderr is scrubbed with the resolution's secrets: values that
/// live only in the env blocks of Claude settings, and the proxy and header
/// values of the snapshot that the name rule misses.
#[cfg(feature = "credentials")]
#[test]
fn auth_status_stderr_is_scrubbed_with_the_resolutions_secrets() {
    use quip_external_config::{Platform, RootedFs, claude::credentials::ClaudeConfig};
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner().allow_explicit_queries();
    let fixture = sandbox.root.path().join("auth.json");
    std::fs::write(&fixture, "warning: not json").unwrap();
    let settings_token = Sentinel::new();
    let settings_header = Sentinel::new();
    let settings_proxy = Sentinel::new();
    let shell_proxy = Sentinel::new();
    let shell_header = Sentinel::new();
    let unknown = "QUIP-UNKNOWN-VALUE-0123456789";
    let stderr = format!(
        "token {} header {} proxy http://u:{}@settings.example shell http://u:{}@shell.example {} unknown {unknown}",
        settings_token.as_str(),
        settings_header.as_str(),
        settings_proxy.as_str(),
        shell_proxy.as_str(),
        shell_header.as_str(),
    );
    let shell_proxy_url = format!("http://u:{}@shell.example:3128", shell_proxy.as_str());
    let shell_headers = format!("X-Shell: {}", shell_header.as_str());
    let env = explicit_env(
        &sandbox,
        &fixture,
        &[
            ("FAKE_CLAUDE_AUTH_STDERR", &stderr),
            ("HTTPS_PROXY", &shell_proxy_url),
            ("ANTHROPIC_CUSTOM_HEADERS", &shell_headers),
        ],
    );
    std::fs::write(
        sandbox.root.path().join("home/.claude/settings.json"),
        serde_json::json!({"env": {
            "ANTHROPIC_AUTH_TOKEN": settings_token.as_str(),
            "ANTHROPIC_CUSTOM_HEADERS": format!("X-Upstream-Auth: {}", settings_header.as_str()),
            "HTTP_PROXY": format!("http://u:{}@settings.example:3128", settings_proxy.as_str()),
        }})
        .to_string(),
    )
    .unwrap();
    let fs = RootedFs::new(sandbox.root.path()).unwrap();
    let config = ClaudeConfig::load(&fs, Path::new("/home/.claude"), Platform::Linux, &env);
    // The snapshot alone covers the shell's proxy password and header value,
    // but not what lives only in settings.
    let error = auth_status::check(&spawner, &env, &Scrubber::from_env(&env))
        .unwrap_err()
        .to_string();
    // (Whole values only: every sentinel starts with the same characters.)
    assert!(!error.contains(shell_proxy.as_str()));
    assert!(!error.contains(shell_header.as_str()));
    assert!(error.contains(settings_token.as_str()));
    // The resolution's scrubber covers all of them.
    let scrubber = config.scrubber(&env);
    assert!(!format!("{scrubber:?}").contains("QUIP-"));
    let error = auth_status::check(&spawner, &env, &scrubber).unwrap_err();
    let text = format!("{error}\n{error:?}");
    for sentinel in [
        &settings_token,
        &settings_header,
        &settings_proxy,
        &shell_proxy,
        &shell_header,
    ] {
        sentinel.assert_absent("the resolution-scrubbed error", &text);
    }
    assert_eq!(
        error.to_string(),
        format!(
            "claude auth status printed no status (exit status 0): token <redacted> header <redacted> proxy http://<redacted>@settings.example shell http://<redacted>@shell.example <redacted> unknown {unknown}"
        )
    );
}

/// A secret across the end of the 4 KiB capture window is cut before it can
/// be matched whole; the window's last word is dropped, so no part of it
/// survives even when earlier redactions shrink the text into the 512 bytes.
#[test]
fn a_secret_across_the_capture_window_never_survives_in_part() {
    let sandbox = Sandbox::new();
    let spawner = sandbox.spawner().allow_explicit_queries();
    let fixture = sandbox.root.path().join("auth.json");
    std::fs::write(&fixture, "warning: not json").unwrap();
    let first = Sentinel::new();
    let second = Sentinel::new();
    let long_key = format!(
        "{}{}",
        first.as_str(),
        "k".repeat(797 - first.as_str().len())
    );
    let long_token = format!(
        "{}{}",
        second.as_str(),
        "t".repeat(301 - second.as_str().len())
    );
    // Five keys and their spaces fill 3,990 bytes, so the token starts 106
    // bytes before the window ends.
    let stderr = format!(
        "{}{long_token} {}",
        format!("{long_key} ").repeat(5),
        "x".repeat(10_000)
    );
    let env = explicit_env(
        &sandbox,
        &fixture,
        &[
            ("ANTHROPIC_API_KEY", &long_key),
            ("ANTHROPIC_AUTH_TOKEN", &long_token),
            ("FAKE_CLAUDE_AUTH_STDERR", &stderr),
        ],
    );
    let output = spawner
        .run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env),
        )
        .unwrap();
    assert_eq!(output.stderr, "<redacted> ".repeat(5));
    second.assert_absent("the cut stderr", &output.stderr);
    assert!(!output.stderr.contains("tttttttt"));
    // Without a cut the whole stream is scrubbed as before.
    let env = explicit_env(
        &sandbox,
        &fixture,
        &[
            ("ANTHROPIC_AUTH_TOKEN", &long_token),
            ("FAKE_CLAUDE_AUTH_STDERR", &format!("failed {long_token}")),
        ],
    );
    let output = spawner
        .run_explicit(
            ExplicitQuery::ClaudeAuthStatus,
            &env,
            &Scrubber::from_env(&env),
        )
        .unwrap();
    assert_eq!(output.stderr, "failed <redacted>\n");
}

/// `codex login status` runs with the real `CODEX_HOME`, outside any
/// project, and keeps only the leading phrase of its first stderr line: the
/// masked key after it never leaves the spawner.
#[test]
fn codex_login_status_keeps_only_the_leading_phrase() {
    use quip_external_config::codex::login::{LoginState as CodexLogin, login_state};

    let sandbox = Sandbox::new();
    let home = sandbox.root.path().join("home/.codex");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"x\"\n").unwrap();
    let masked = Sentinel::new();
    let view = |login: &str| {
        let mut vars: Vec<(String, String)> = sandbox
            .env()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .filter(|(name, _)| name != "CODEX_HOME")
            .collect();
        vars.push(("CODEX_HOME".into(), home.display().to_string()));
        vars.push(("FAKE_CODEX_LOGIN".into(), login.into()));
        vars.push(("FAKE_CODEX_MASKED_KEY".into(), masked.as_str().into()));
        EnvView::from_vars(vars)
    };
    let spawner = sandbox.spawner().allow_explicit_queries();
    // A plain spawner refuses it.
    let env = view("apikey");
    assert_eq!(
        sandbox
            .spawner()
            .run_explicit(ExplicitQuery::CodexLoginStatus, &env, &Scrubber::default()),
        Err(SpawnError::NotAllowed)
    );
    for (login, phrase, status, state) in [
        ("chatgpt", "Logged in using ChatGPT", 0, CodexLogin::ChatGpt),
        ("apikey", "API key configured", 0, CodexLogin::ApiKey),
        (
            "token",
            "Logged in using access token",
            0,
            CodexLogin::Token,
        ),
        (
            "pat",
            "Logged in using personal access token",
            0,
            CodexLogin::Token,
        ),
        (
            "bedrock",
            "Logged in using Amazon Bedrock",
            0,
            CodexLogin::CloudProvider,
        ),
        ("none", "Not logged in", 1, CodexLogin::NotLoggedIn),
        ("error", "", 1, CodexLogin::Other),
    ] {
        let env = view(login);
        // An empty scrubber: the phrase rule alone keeps the key out.
        let output = spawner
            .run_explicit(ExplicitQuery::CodexLoginStatus, &env, &Scrubber::default())
            .unwrap();
        assert_eq!(output.stderr, phrase, "{login}");
        assert_eq!(output.status, Some(status), "{login}");
        assert!(output.stdout.is_empty());
        masked.assert_absent(login, format!("{output:?}{}", output.stderr));
        assert_eq!(login_state(output.status, &output.stderr), state, "{login}");
    }
    for (program, home_seen, arguments) in sandbox.invocations() {
        assert_eq!(program, "codex");
        assert_eq!(home_seen, home, "the real CODEX_HOME");
        assert_eq!(arguments, "login status");
    }
    // The user's configuration was left alone, and the working directory
    // was a fresh temporary one, now removed.
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        "model = \"x\"\n"
    );
    assert_eq!(std::fs::read_dir(sandbox.temp()).unwrap().count(), 0);
}
