//! `quip provider` and doctor's provider lines (EP §6.8, §8.2), with a
//! temporary HOME, the fake Claude CLI on `PATH` and FakeAnthropic on
//! loopback. Credentials are sentinels, and no output may hold one.

use super::fake_providers::{FakeAnthropic, Scripted, anthropic};
use super::*;
use quip_runtime::{
    RuntimePaths,
    settings::{
        ClaudeProviderSettings, ClaudeSessionEnabled, ClaudeSessionSettings, ExecutionSettings,
        ExternalQwenSettings, ProviderEnabled, ProvidersSettings, Settings, SettingsStore,
    },
};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Output};

const TOKEN: &str = "quip-sentinel-provider-token-0001";
const KEY: &str = "quip-sentinel-provider-key-0002";
pub(super) const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");

/// A temporary HOME with `~/.claude`, the fake `claude` on `PATH`, and Quip
/// state and config directories.
pub(super) struct Providers {
    _root: tempfile::TempDir,
    pub(super) paths: RuntimePaths,
    pub(super) home: PathBuf,
    /// The working directory commands run in.
    pub(super) project: PathBuf,
    bin: PathBuf,
}

impl Providers {
    pub(super) fn new(enabled: ProviderEnabled) -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-provider-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::copy(format!("{FIXTURES}/fake-cli/claude"), bin.join("claude")).unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let fixture = Self {
            _root: root,
            paths,
            home,
            project,
            bin,
        };
        fixture.enable(enabled);
        fixture
    }

    /// Saves Claude as `enabled` and Codex off, so a Claude test sees no
    /// Codex rows whatever the default.
    pub(super) fn enable(&self, enabled: ProviderEnabled) {
        self.set_providers(ProvidersSettings {
            claude: ClaudeProviderSettings {
                enabled,
                ..ClaudeProviderSettings::default()
            },
            codex: quip_runtime::settings::CodexProviderSettings {
                enabled: ProviderEnabled::Off,
                ..Default::default()
            },
        });
    }

    /// Saves `providers` as the whole `[providers]` table.
    pub(super) fn set_providers(&self, providers: ProvidersSettings) {
        let store = SettingsStore::open(&self.paths.config).unwrap();
        let settings = Settings {
            providers,
            ..Settings::default()
        };
        match store.load() {
            Ok(snapshot) => {
                let revision = snapshot.settings.revision;
                store
                    .update(
                        &snapshot.stamp,
                        Settings {
                            revision,
                            ..settings
                        },
                    )
                    .unwrap();
            }
            Err(_) => {
                store.initialize(settings).unwrap();
            }
        }
    }

    /// Puts the fake CLI `name` from `fixtures/fake-cli` on `PATH`.
    pub(super) fn install(&self, name: &str) {
        let path = self.bin.join(name);
        std::fs::copy(format!("{FIXTURES}/fake-cli/{name}"), &path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `~/.claude/settings.json` with this `env` block.
    pub(super) fn settings_env(&self, env: Value) {
        std::fs::write(
            self.home.join(".claude/settings.json"),
            json!({ "env": env }).to_string(),
        )
        .unwrap();
    }

    /// The CLI with only this fixture's environment and `env`, in the
    /// project directory.
    pub(super) fn command(&self, env: &[(&str, &str)]) -> ProcessCommand {
        self.command_in(&self.paths.state, env)
    }

    /// [`Self::command`] with another state directory, such as a scripted
    /// daemon's.
    pub(super) fn command_in(
        &self,
        state: &std::path::Path,
        env: &[(&str, &str)],
    ) -> ProcessCommand {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("TMPDIR", "/tmp")
            .env("QUIP_TEST_DENY_EGRESS", "1")
            .env(
                "FAKE_CLAUDE_AUTH",
                format!("{FIXTURES}/claude-2.1.341/auth-status/auth-token.json"),
            )
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(state)
            .arg("--config-dir")
            .arg(&self.paths.config);
        command.envs(env.iter().copied());
        command
    }

    pub(super) fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(env).args(args).output().unwrap()
    }
}

pub(super) fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// No sentinel in stdout or stderr.
pub(super) fn assert_no_secret(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.contains(KEY), "{text}");
    }
}

fn auth_fixture(name: &str) -> String {
    format!("{FIXTURES}/claude-2.1.341/auth-status/{name}.json")
}

#[test]
fn provider_show_and_list_name_a_gateway_by_labels_without_sending_anything() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];

    let show = fixture.run(&["provider", "show", "claude"], &env);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    assert_no_secret(&show);
    let text = stdout(&show);
    for line in [
        "Claude (Claude Code 2.1.341)",
        "  status      ready",
        "  config      ~/.claude",
        &format!("  endpoint    {base}  (ANTHROPIC_BASE_URL, environment)"),
        "  credential  Bearer token  (ANTHROPIC_AUTH_TOKEN, user settings env)",
        "  default     claude-opus-5-5  (Claude Code's default)",
        "  billing     unknown (custom endpoint)",
    ] {
        assert!(
            text.lines().any(|candidate| candidate == line),
            "{line}\n{text}"
        );
    }
    let opus = text
        .lines()
        .find(|line| line.starts_with("  models      claude-opus-5-5 "))
        .unwrap_or_else(|| panic!("{text}"));
    for cell in ["1M api", "400K default", "128K out", "medium*", "images"] {
        assert!(opus.contains(cell), "{cell}: {opus}");
    }

    let json = fixture.run(&["provider", "show", "claude", "--json"], &env);
    assert_eq!(json.status.code(), Some(0), "{json:?}");
    assert_no_secret(&json);
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["provider"], "claude");
    assert_eq!(value["status"], "ready");
    assert_eq!(value["reason"], Value::Null);
    assert_eq!(value["cli_version"], "2.1.341");
    assert_eq!(value["endpoint"], "127.0.0.1");
    assert_eq!(value["session"]["kind"], "gateway");
    assert_eq!(value["session"]["choice"], "claude-session");
    assert_eq!(value["session"]["setting_sources"], "user");
    assert_eq!(
        value["credential"]["slots"],
        json!([{
            "header": "authorization",
            "source": "ANTHROPIC_AUTH_TOKEN",
            "layer": "user settings env",
        }])
    );
    assert_eq!(value["default_model"], "claude/claude-opus-5-5");
    let model = &value["models"][0];
    assert_eq!(model["id"], "claude/claude-opus-5-5");
    assert_eq!(model["wire_model"], "claude-opus-5-5");
    assert_eq!(model["api_window"], 1_000_000);
    assert_eq!(
        model["context_choices"],
        json!([200_000, 400_000, 1_000_000])
    );
    assert_eq!(model["context_default"], 400_000);
    assert_eq!(model["compaction_trigger"], 367_000);
    assert_eq!(model["default_effort"], "medium");
    assert_eq!(model["image_tier"], "anthropic_high_res");

    let list = fixture.run(&["provider", "list"], &env);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    assert_eq!(
        stdout(&list),
        "provider  enabled  status    detail\n\
         claude    auto     ready     Claude session via 127.0.0.1 (Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env))\n\
         codex     off      disabled  off in settings ([providers.codex] enabled)\n"
    );
    let list = fixture.run(&["provider", "list", "--json"], &env);
    let value: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(value["providers"][0]["status"], "ready");
    assert_eq!(value["providers"][0]["credential"], "auth_token");
    assert_eq!(value["providers"][0]["transport"], "claude-session");
    assert_eq!(value["providers"][1]["provider"], "codex");

    let check = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert_no_secret(&check);
    assert!(stdout(&check).contains("Claude session (gateway)"));
    assert!(
        fake.requests().is_empty(),
        "the CLI route never probes the gateway directly"
    );
}

#[test]
fn provider_show_exits_3_when_unusable_and_7_for_a_missing_directory() {
    let fixture = Providers::new(ProviderEnabled::On);
    let show = fixture.run(&["provider", "show", "claude"], &[]);
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    let text = stdout(&show);
    assert!(
        text.contains("  status      unavailable (claude.no_usable_credential)\n"),
        "{text}"
    );
    assert!(
        text.contains("  reason      Quip found no Claude credential"),
        "{text}"
    );
    assert!(!text.contains("models"), "{text}");

    // An OAuth-shaped token is refused, and its value never shown.
    let shaped = format!("sk-ant-oat01-{TOKEN}");
    let refused = fixture.run(
        &["provider", "show", "claude", "--json"],
        &[("ANTHROPIC_AUTH_TOKEN", &shaped)],
    );
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    assert_no_secret(&refused);
    let value: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(value["verdict"], "refused");
    assert_eq!(value["reason"]["code"], "claude.oauth_shaped_token");

    // Project settings are named, not applied.
    std::fs::create_dir(fixture.project.join(".claude")).unwrap();
    std::fs::write(
        fixture.project.join(".claude/settings.json"),
        json!({ "env": { "ANTHROPIC_API_KEY": KEY } }).to_string(),
    )
    .unwrap();
    let project = fixture.run(&["provider", "show", "claude"], &[]);
    assert_no_secret(&project);
    let text = stdout(&project);
    assert!(
        text.lines().any(
            |line| line.starts_with("  project     Project Claude settings in ")
                && line.ends_with("/project are not used by Quip yet")
        ),
        "{text}"
    );
    assert!(
        text.contains("unavailable (claude.no_usable_credential)"),
        "{text}"
    );
    // In HOME, `.claude` is the user's own settings directory.
    let home = fixture.run(&["provider", "show", "claude", "--cwd", "../home"], &[]);
    assert!(!stdout(&home).contains("project"), "{}", stdout(&home));

    let missing = fixture.run(&["provider", "show", "claude", "--cwd", "no-such-dir"], &[]);
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");

    // Codex is off in this fixture: show still says what it would use.
    let codex = fixture.run(&["provider", "show", "codex"], &[]);
    assert_eq!(codex.status.code(), Some(3), "{codex:?}");
    assert!(
        stdout(&codex).contains("  status      off in settings ([providers.codex] enabled)\n"),
        "{}",
        stdout(&codex)
    );
}

/// A gateway the daemon remembered as refusing Quip's direct requests is
/// named by `quip provider check claude`, which also resets it, so the next
/// request tries the gateway directly again.
#[test]
fn provider_check_reports_and_resets_a_remembered_gateway_route() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_API_KEY": KEY }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];
    let routes = fixture
        .paths
        .state
        .join(quip_runtime::providers::CLAUDE_GATEWAY_ROUTES_FILE);
    std::fs::create_dir_all(routes.parent().unwrap()).unwrap();
    std::fs::write(
        &routes,
        json!({"version": 1, "routes": [{
            "endpoint": anthropic_endpoint_key(&base),
            "credential": "ANTHROPIC_API_KEY (user settings env)",
            "config": "~/.claude",
            "host": "127.0.0.1",
            // 2026-12-09T00:00:00Z
            "since_ms": 1_796_774_400_000_u64,
        }]})
        .to_string(),
    )
    .unwrap();
    let line = "[notice] providers.claude.route  Claude gateway 127.0.0.1 refused Quip's direct \
                requests, so its requests have gone through the claude CLI session since \
                2026-12-09; this check reset that, and the next request tries 127.0.0.1 directly \
                again\n";
    let first = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    assert_no_secret(&first);
    assert!(stdout(&first).ends_with(line), "{}", stdout(&first));
    assert!(!routes.exists());
    let again = fixture.run(&["provider", "check", "claude"], &env);
    assert!(
        !stdout(&again).contains("providers.claude.route"),
        "{}",
        stdout(&again)
    );
}

/// The endpoint key (EP §5.4.1) of `base`, an `http://host:port` origin
/// on the Anthropic family, as a remembered route names it.
fn anthropic_endpoint_key(base: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(b"quip-endpoint-v1\nanthropic\n")
        .chain_update(base.as_bytes())
        .finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn provider_check_exits_with_what_the_endpoint_and_claude_code_said() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    // A direct gateway probe is an explicit choice for a token when the
    // CLI is installed.
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Auto,
            transport: quip_runtime::settings::ClaudeTransportSetting::Direct,
            ..Default::default()
        },
        codex: quip_runtime::settings::CodexProviderSettings {
            enabled: ProviderEnabled::Off,
            ..Default::default()
        },
    });
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];

    fake.push(Scripted::json(
        200,
        json!({ "data": [], "has_more": false }),
    ));
    let ok = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
    assert_no_secret(&ok);
    assert_eq!(
        stdout(&ok),
        "[ok] providers.claude.cli  Claude Code 2.1.341 on PATH\n\
         [ok] providers.claude.credential  Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env) -> 127.0.0.1\n\
         [ok] providers.claude.login  claude auth status agrees: authMethod oauth_token, apiProvider firstParty\n\
         [ok] providers.claude.reachable  GET /v1/models 200\n\
         [notice] providers.claude.route  127.0.0.1 is not Anthropic's API, and a models request can't tell whether it \
         refuses Quip's Messages requests; if it does, Quip can't send them through \
         the claude CLI session instead (`[providers.claude] transport = \"direct\"`)\n"
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/v1/models?limit=1");
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );

    fake.push(anthropic::error(404, "not_found_error", "no models api"));
    let gateway = fixture.run(&["provider", "check"], &env);
    assert_eq!(gateway.status.code(), Some(0), "{gateway:?}");
    assert!(stdout(&gateway).contains(
        "[ok] providers.claude.reachable  GET /v1/models 404 (reachable, without a Models API)\n"
    ));

    fake.push(anthropic::error(401, "authentication_error", "invalid"));
    let rejected = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(rejected.status.code(), Some(9), "{rejected:?}");
    assert_no_secret(&rejected);
    assert!(stdout(&rejected).contains(
        "[failed] providers.claude.reachable  GET /v1/models 401: 127.0.0.1 rejected the \
         Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env)\n"
    ));

    // Claude Code reports another credential than the one Quip sends.
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let differs = fixture.run(
        &["provider", "check", "claude"],
        &[
            ("ANTHROPIC_BASE_URL", &base),
            ("FAKE_CLAUDE_AUTH", &auth_fixture("api-key")),
        ],
    );
    assert_eq!(differs.status.code(), Some(0), "{differs:?}");
    assert!(stdout(&differs).contains(
        "[notice] providers.claude.login  claude auth status reports authMethod api_key, \
         apiKeySource ANTHROPIC_API_KEY, apiProvider firstParty; Quip uses Bearer token \
         (ANTHROPIC_AUTH_TOKEN, user settings env)\n"
    ));

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let unreachable = fixture.run(
        &["provider", "check", "claude"],
        &[("ANTHROPIC_BASE_URL", &format!("http://{address}"))],
    );
    assert_eq!(unreachable.status.code(), Some(8), "{unreachable:?}");
    assert_no_secret(&unreachable);
    assert!(
        stdout(&unreachable).contains(&format!(
            "[failed] providers.claude.reachable  {} did not answer GET /v1/models",
            address.ip()
        )),
        "{}",
        stdout(&unreachable)
    );

    // Without a credential nothing is sent; with the Claude-session
    // transport off, Claude Code's answer narrows the reason, and the
    // guidance says the transport is off.
    std::fs::remove_file(fixture.home.join(".claude/settings.json")).unwrap();
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Auto,
            session: ClaudeSessionSettings {
                enabled: ClaudeSessionEnabled::Off,
                ..ClaudeSessionSettings::default()
            },
            ..ClaudeProviderSettings::default()
        },
        ..ProvidersSettings::default()
    });
    let before = fake.requests().len();
    let subscription = fixture.run(
        &["provider", "check", "claude"],
        &[("FAKE_CLAUDE_AUTH", &auth_fixture("claude-ai"))],
    );
    assert_eq!(subscription.status.code(), Some(3), "{subscription:?}");
    let text = stdout(&subscription);
    assert!(
        text.contains("[failed] providers.claude.credential  Claude Code is signed in with a Claude subscription"),
        "{text}"
    );
    assert!(
        text.contains("[notice] providers.claude.login  claude auth status narrows the reason to claude.subscription\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "[providers.claude.session] enabled = \"off\". See `quip provider session claude`"
        ),
        "{text}"
    );
    assert!(
        text.contains("[notice] providers.claude.transport  the Claude-session transport is off"),
        "{text}"
    );
    assert!(!text.contains("reachable"), "{text}");
    assert_eq!(fake.requests().len(), before);
}

/// An Anthropic profile on disk comes after Claude Code's claude.ai login:
/// `quip provider show` and `check` ask `claude auth status --json`, as the
/// daemon does, and with that login use it through the Claude-session
/// transport (CT §3.1); without it they use the profile's `ant` token and
/// base_url (EP §4.2.4 step 3, §4.4).
#[test]
fn provider_show_and_check_put_a_claude_ai_login_ahead_of_a_profile_on_disk() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.install("ant");
    let profiles = fixture.home.join(".config/anthropic");
    std::fs::create_dir_all(profiles.join("configs")).unwrap();
    std::fs::write(profiles.join("active_config"), "work\n").unwrap();
    let base = fake.base_url();
    std::fs::write(
        profiles.join("configs/work.json"),
        json!({ "base_url": base, "authentication": { "type": "user_oauth" } }).to_string(),
    )
    .unwrap();
    let log = fixture.home.join("fake-cli.log");
    let log_text = log.display().to_string();
    let runs = |program: &str| {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with(&format!("{program}\t")))
            .count()
    };
    let claude_ai = auth_fixture("claude-ai");
    let signed_in = [
        ("FAKE_CLAUDE_AUTH", claude_ai.as_str()),
        ("FAKE_CLI_LOG", log_text.as_str()),
        ("FAKE_ANT_TOKEN", TOKEN),
    ];

    let show = fixture.run(&["provider", "show", "claude"], &signed_in);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let text = stdout(&show);
    assert!(text.contains("  status      ready\n"), "{text}");
    assert!(text.contains("  transport   Claude session  ("), "{text}");
    let check = fixture.run(&["provider", "check", "claude"], &signed_in);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    assert!(
        text.contains(
            "[ok] providers.claude.login  claude auth status reports authMethod claude.ai"
        ),
        "{text}"
    );
    assert!(
        text.contains("Quip uses this login through the Claude-session transport\n"),
        "{text}"
    );
    assert!(!text.contains("reachable"), "{text}");
    assert_eq!(runs("ant"), 0);
    assert!(fake.requests().is_empty());

    // Signed out: the profile is what Claude Code uses.
    let none = auth_fixture("none");
    let signed_out = [
        ("FAKE_CLAUDE_AUTH", none.as_str()),
        ("FAKE_CLAUDE_AUTH_EXIT", "1"),
        ("FAKE_CLI_LOG", log_text.as_str()),
        ("FAKE_ANT_TOKEN", TOKEN),
    ];
    let show = fixture.run(&["provider", "show", "claude"], &signed_out);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    assert_no_secret(&show);
    let text = stdout(&show);
    for line in [
        "  status      ready",
        &format!("  endpoint    {base}  (base_url, Anthropic profile)"),
    ] {
        assert!(
            text.lines().any(|candidate| candidate == line),
            "{line}\n{text}"
        );
    }
    let before = runs("claude");
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let check = fixture.run(&["provider", "check", "claude"], &signed_out);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert_no_secret(&check);
    let text = stdout(&check);
    assert!(
        text.contains(
            "[notice] providers.claude.login  claude auth status reports authMethod none, \
             apiProvider firstParty, no claude.ai login, so Quip uses the active profile in \
             ~/.config/anthropic\n"
        ),
        "{text}"
    );
    // One status run for the check (its `claude --version` aside), reused
    // for the login line.
    let statuses = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .skip(before)
        .filter(|line| line.ends_with("auth status --json"))
        .count();
    assert_eq!(statuses, 1);
    let requests = fake.requests();
    assert_eq!(
        requests.last().unwrap().header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

/// A Claude subscription goes through the Claude-session transport by
/// default (CT §3.1): `quip provider show`, `list`, `check`, `session` and
/// doctor say so by labels, repeat the one-time notice on request (CT
/// §3.3), name the calibration still to run, and send nothing and run no
/// `claude -p`; with the kill switch, `session` says it is off.
#[test]
fn provider_show_check_session_and_doctor_describe_the_claude_session_transport() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    let log = fixture.home.join("fake-cli.log");
    let log_text = log.display().to_string();
    let claude_ai = auth_fixture("claude-ai");
    let env = [
        ("FAKE_CLAUDE_AUTH", claude_ai.as_str()),
        ("FAKE_CLI_LOG", log_text.as_str()),
    ];

    let show = fixture.run(&["provider", "show", "claude"], &env);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let text = stdout(&show);
    for line in [
        "  status      ready",
        "  credential  Claude Code's own login  (Claude subscription, through the Claude-session transport)",
        "  transport   Claude session  (your Claude Code config dir, no setting sources)",
        "  billing     your Claude plan's usage limits (Claude session)",
    ] {
        assert!(
            text.lines().any(|candidate| candidate == line),
            "{line}\n{text}"
        );
    }
    assert!(text.contains("claude-opus-5-5"), "{text}");
    let notice = text
        .lines()
        .find(|line| line.starts_with("  notice      Quip is using your Claude Code login"))
        .unwrap_or_else(|| panic!("{text}"));
    for part in [
        "Claude subscription, ~/.claude",
        "https://code.claude.com/docs/en/legal-and-compliance",
        "[providers.claude.session] enabled = \"off\"",
    ] {
        assert!(notice.contains(part), "{part}: {notice}");
    }

    let json_show = fixture.run(&["provider", "show", "claude", "--json"], &env);
    let value: Value = serde_json::from_slice(&json_show.stdout).unwrap();
    assert_eq!(value["status"], "ready");
    assert_eq!(value["session"]["choice"], "claude-session");
    assert_eq!(value["session"]["kind"], "subscription");
    assert_eq!(value["session"]["serves"], true);
    assert_eq!(value["session"]["profile"], "user-config");

    let list = fixture.run(&["provider", "list"], &env);
    assert!(
        stdout(&list).contains("Claude subscription via Claude session"),
        "{}",
        stdout(&list)
    );

    let check = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    let text = stdout(&check);
    for line in [
        "[ok] providers.claude.credential  Claude Code's own login (Claude subscription) -> Claude session\n",
        "[ok] providers.claude.transport  Claude session: one `claude -p` per model request with Quip's prompt and tools; your Claude Code config dir, no setting sources\n",
        "[notice] providers.claude.calibration  not calibrated yet: the first request calibrates this binary against a loopback server, with no tokens\n",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    assert!(!text.contains("reachable"), "{text}");
    // The notice is repeated by show and doctor, not by every check.
    assert!(!text.contains("session_notice"), "{text}");

    let session = fixture.run(&["provider", "session", "claude"], &env);
    assert_eq!(session.status.code(), Some(0), "{session:?}");
    let text = stdout(&session);
    for line in [
        "Claude-session transport",
        "  status      in use for Claude subscription",
        "  enabled     auto  ([providers.claude.session] enabled)",
        "  login       Claude subscription",
        "  permits     2  ([providers.claude.session] max_concurrent = 0)",
        "  audit       records",
    ] {
        assert!(
            text.lines().any(|candidate| candidate == line),
            "{line}\n{text}"
        );
    }
    assert!(text.contains("  claude      "), "{text}");
    assert!(text.contains("(Claude Code 2.1.341)"), "{text}");
    assert!(
        text.contains("  notice      Quip is using your Claude Code login"),
        "{text}"
    );
    assert!(
        text.contains("  turn off    set [providers.claude.session] enabled = \"off\""),
        "{text}"
    );
    let json_session = fixture.run(&["provider", "session", "claude", "--json"], &env);
    let value: Value = serde_json::from_slice(&json_session.stdout).unwrap();
    assert_eq!(value["session_enabled"], "auto");
    assert_eq!(value["permits"], 2);
    assert_eq!(value["session"]["kind"], "subscription");
    assert!(
        value["session"]["notice"]
            .as_str()
            .unwrap()
            .contains("https://code.claude.com/docs/en/agent-sdk/overview")
    );

    let doctor = fixture.run(&["provider", "doctor", "claude"], &env);
    let text = stdout(&doctor);
    assert!(
        text.contains(
            "[notice] providers.claude.session_notice  Quip is using your Claude Code login"
        ),
        "{text}"
    );
    assert!(
        text.contains("[notice] providers.claude.calibration"),
        "{text}"
    );

    // Nothing was sent, and the fake ran only the allowlisted queries: it
    // fails anything else, `claude -p` included.
    assert!(fake.requests().is_empty());
    let invocations = std::fs::read_to_string(&log).unwrap();
    assert!(
        invocations
            .lines()
            .all(|line| line.ends_with("\tauth status --json") || line.ends_with("\t--version")),
        "{invocations}"
    );

    // The kill switch: guidance with its sentence, and `session` says off.
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Auto,
            session: ClaudeSessionSettings {
                enabled: ClaudeSessionEnabled::Off,
                ..ClaudeSessionSettings::default()
            },
            ..ClaudeProviderSettings::default()
        },
        ..ProvidersSettings::default()
    });
    let session = fixture.run(&["provider", "session", "claude"], &env);
    let text = stdout(&session);
    for line in [
        "  status      off ([providers.claude.session] enabled = \"off\")",
        "  enabled     off  ([providers.claude.session] enabled)",
    ] {
        assert!(
            text.lines().any(|candidate| candidate == line),
            "{line}\n{text}"
        );
    }
    assert!(!text.contains("in use"), "{text}");
    // Already off: only how to turn it on again.
    assert!(!text.contains("turn off"), "{text}");
    assert!(
        text.contains("  turn on     set [providers.claude.session] enabled = \"auto\""),
        "{text}"
    );
    // An ended daemon's steps are named whatever the settings say: the next
    // daemon start removes them, the off switch included.
    std::fs::create_dir_all(fixture.paths.state.join("claude-session/run/ended-daemon")).unwrap();
    let check = stdout(&fixture.run(&["provider", "check", "claude"], &env));
    assert!(
        check.contains("[notice] providers.claude.leftovers  an ended Quip daemon left"),
        "{check}"
    );
    let usage = fixture.run(&["provider", "session", "codex"], &env);
    assert_eq!(usage.status.code(), Some(2), "{usage:?}");
}

/// A login the Claude-session transport serves but whose every request its
/// gate refuses (CT §12.3) is named as blocked, not ready: a Claude Code
/// older than the minimum, or a failed calibration of the binary, fails the
/// check with exit 3, and show, list and session name the code.
#[test]
fn a_blocked_claude_session_is_unavailable_and_fails_the_check() {
    let fixture = Providers::new(ProviderEnabled::Auto);
    let claude_ai = auth_fixture("claude-ai");
    let old = [
        ("FAKE_CLAUDE_AUTH", claude_ai.as_str()),
        ("FAKE_CLAUDE_VERSION", "2.1.100"),
    ];

    let check = fixture.run(&["provider", "check", "claude"], &old);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    for line in [
        "[ok] providers.claude.credential  Claude Code's own login (Claude subscription) -> Claude session\n",
        "[failed] providers.claude.session_version  Claude Code 2.1.100 is older than 2.1.299",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    // A version too old to run is never calibrated.
    assert!(!text.contains("calibrat"), "{text}");

    let show = fixture.run(&["provider", "show", "claude"], &old);
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    let text = stdout(&show);
    assert!(
        text.lines()
            .any(|line| line == "  status      unavailable (claude.session_version)"),
        "{text}"
    );
    assert!(
        text.contains("  reason      Claude Code 2.1.100 is older than 2.1.299"),
        "{text}"
    );
    let value: Value = serde_json::from_slice(
        &fixture
            .run(&["provider", "show", "claude", "--json"], &old)
            .stdout,
    )
    .unwrap();
    assert_eq!(value["status"], "unavailable");
    assert_eq!(value["reason"]["code"], "claude.session_version");
    assert_eq!(value["session"]["serves"], true);

    let list = stdout(&fixture.run(&["provider", "list"], &old));
    assert!(
        list.contains("unavailable  unavailable (claude.session_version)"),
        "{list}"
    );
    let session = stdout(&fixture.run(&["provider", "session", "claude"], &old));
    assert!(
        session.lines().any(|line| line
            == "  status      blocked for Claude subscription: every request is refused (claude.session_version)"),
        "{session}"
    );

    // A failed calibration of this binary blocks it until another version
    // calibrates.
    let binary = std::fs::canonicalize(fixture.bin.join("claude")).unwrap();
    let identity = quip_models::wire::claude_session::BinaryIdentity::of(&binary).unwrap();
    let store = quip_models::wire::claude_session::CalibrationStore::new(
        &fixture.paths.state.join("claude-session"),
    );
    std::fs::create_dir_all(store.directory()).unwrap();
    store
        .save(&quip_models::wire::claude_session::CalibrationRecord {
            version: "2.1.341".into(),
            identity: identity.hash,
            path_hash: identity.path_hash,
            quip: env!("CARGO_PKG_VERSION").into(),
            passed: false,
            failures: vec!["resend probe".into()],
            ..Default::default()
        })
        .unwrap();
    let env = [("FAKE_CLAUDE_AUTH", claude_ai.as_str())];
    let check = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    assert!(
        stdout(&check).contains(
            "[failed] providers.claude.calibration  calibration of Claude Code 2.1.341 failed"
        ),
        "{}",
        stdout(&check)
    );
    let show = stdout(&fixture.run(&["provider", "show", "claude"], &env));
    assert!(
        show.lines()
            .any(|line| line == "  status      unavailable (claude.session_calibration_failed)"),
        "{show}"
    );
    let newer = [
        ("FAKE_CLAUDE_AUTH", claude_ai.as_str()),
        ("FAKE_CLAUDE_VERSION", "2.1.342"),
    ];
    let check = fixture.run(&["provider", "check", "claude"], &newer);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert!(
        stdout(&check).contains(
            "[notice] providers.claude.calibration  calibration of Claude Code 2.1.341 failed; Claude Code 2.1.342 calibrates again before its first request"
        ),
        "{}",
        stdout(&check)
    );
}

/// A forced session for the `apiKeyHelper` of user settings loads user
/// settings, where Claude Code finds the helper, and says so; without them
/// Claude Code would use another login (CT §3.1).
#[test]
fn a_forced_session_loads_user_settings_for_their_api_key_helper() {
    let fixture = Providers::new(ProviderEnabled::Auto);
    std::fs::write(
        fixture.home.join(".claude/settings.json"),
        json!({"apiKeyHelper": "/opt/bin/user-key"}).to_string(),
    )
    .unwrap();
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Auto,
            transport: quip_runtime::settings::ClaudeTransportSetting::ClaudeSession,
            ..ClaudeProviderSettings::default()
        },
        ..ProvidersSettings::default()
    });
    let show = fixture.run(&["provider", "show", "claude", "--json"], &[]);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let value: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["session"]["kind"], "forced");
    assert_eq!(value["session"]["profile"], "user-config");
    assert_eq!(value["session"]["setting_sources"], "user");
    assert_eq!(value["session"]["user_settings"], "apiKeyHelper");
    let session = fixture.run(&["provider", "session", "claude"], &[]);
    let text = stdout(&session);
    assert!(
        text.lines().any(|line| line
            == "  profile     your Claude Code config dir, user settings with hooks and plugins off"),
        "{text}"
    );
}

/// A credential command runs before the reachability check's deadline
/// starts, so a slow helper is no timeout, and after 10 seconds the check
/// says on stderr what it is waiting for (EP §4.2.5).
#[test]
fn provider_check_waits_for_a_slow_helper_and_says_so() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    std::fs::write(
        fixture.home.join(".claude/settings.json"),
        json!({
            "apiKeyHelper": format!("sleep 11; echo {TOKEN}"),
            "env": { "ANTHROPIC_BASE_URL": fake.base_url() },
        })
        .to_string(),
    )
    .unwrap();
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let check = fixture.run(&["provider", "check", "claude"], &[]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert_no_secret(&check);
    assert!(
        stdout(&check).contains("[ok] providers.claude.reachable  GET /v1/models 200"),
        "{}",
        stdout(&check)
    );
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(
        stderr.contains("quip: waiting for apiKeyHelper in user settings to print a credential"),
        "{stderr}"
    );
    assert_eq!(
        fake.requests()[0].header("x-api-key"),
        Some(TOKEN),
        "the helper's value is sent"
    );
}

/// A gateway whose answer carries Claude subscription rate-limit headers
/// gets EP §4.1.7's notice, and nothing is refused (§19 D1).
#[test]
fn provider_check_and_doctor_notice_a_gateway_with_subscription_headers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_API_KEY": KEY }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];
    let subscription = || {
        Scripted::json(200, json!({ "data": [] }))
            .header("anthropic-ratelimit-unified-status", "allowed")
            .header("anthropic-ratelimit-unified-reset", "1767225600")
    };
    let notice = "[notice] providers.claude.guard  127.0.0.1 appears to serve a subscription \
                  login upstream; Quip supports gateways that hold their own API credentials.\n";

    fake.push(subscription());
    let check = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert_no_secret(&check);
    let text = stdout(&check);
    assert!(
        text.ends_with(&format!(
            "[ok] providers.claude.reachable  GET /v1/models 200\n{notice}"
        )),
        "{text}"
    );

    fake.push(subscription());
    let doctor = fixture.run(&["doctor"], &env);
    assert!(stdout(&doctor).contains(notice), "{}", stdout(&doctor));

    // Without the headers there is no notice.
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let plain = fixture.run(&["provider", "check", "claude"], &env);
    assert!(
        !stdout(&plain).contains("subscription"),
        "{}",
        stdout(&plain)
    );
}

/// Ctrl-C during `claude auth status` ends `quip provider check` before it
/// deletes its temporary home; the next run removes it.
#[test]
fn a_check_removes_the_temporary_home_an_interrupted_check_left() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let tmp = fixture.home.with_file_name("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let mark = fixture.home.with_file_name("auth-started");
    let base = fake.base_url();
    let env = [
        ("ANTHROPIC_BASE_URL", base.as_str()),
        ("TMPDIR", tmp.to_str().unwrap()),
        ("FAKE_MARK", mark.to_str().unwrap()),
    ];
    let homes = || -> Vec<String> {
        std::fs::read_dir(&tmp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    // A `claude` whose `auth status` waits.
    let slow = fixture.bin.join("claude");
    std::fs::write(
        &slow,
        "#!/bin/sh\n\
         if [ \"$1\" = --version ]; then echo '2.1.340 (Claude Code)'; exit 0; fi\n\
         : > \"$FAKE_MARK\"\n\
         sleep 10\n\
         cat \"$FAKE_CLAUDE_AUTH\"\n",
    )
    .unwrap();

    // A launcher that ignores SIGINT, such as a shell running the tests in
    // the background, passes that on to its children, so the check starts
    // through perl, which sets SIGINT back to its default before it execs
    // the CLI in the same process: it ends on Ctrl-C as one a terminal
    // started does.
    let quip = fixture.command(&env);
    let mut command = ProcessCommand::new("perl");
    command
        .env_clear()
        .envs(
            quip.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .current_dir(quip.get_current_dir().unwrap())
        .stdin(Stdio::null())
        .args([
            "-e",
            "$SIG{INT} = 'DEFAULT'; exec { $ARGV[0] } @ARGV or die \"exec: $!\\n\"",
        ])
        .arg(quip.get_program())
        .args(quip.get_args())
        .args(["provider", "check", "claude"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !mark.exists() {
        assert!(
            Instant::now() < deadline,
            "claude auth status never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let leftover = homes();
    assert_eq!(leftover.len(), 1, "{leftover:?}");
    assert!(
        leftover[0].starts_with(&format!("quip-cli-home-{}-", child.id())),
        "{leftover:?}"
    );
    // Ctrl-C reaches the terminal's foreground process group.
    let group = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process_group(group, rustix::process::Signal::INT).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(2), "{status:?}");
    assert_eq!(
        homes(),
        leftover,
        "the interrupted check could not clean up"
    );

    std::fs::copy(format!("{FIXTURES}/fake-cli/claude"), &slow).unwrap();
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let next = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(next.status.code(), Some(0), "{next:?}");
    assert_eq!(homes(), Vec::<String>::new());
}

#[test]
fn checking_a_disabled_cli_gateway_never_sends_its_credential_directly() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Off);
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];
    for command in ["show", "check", "doctor"] {
        let output = fixture.run(&["provider", command, "claude"], &env);
        assert_no_secret(&output);
        assert!(
            stdout(&output).contains("off") || stdout(&output).contains("disabled"),
            "{output:?}"
        );
        assert!(fake.requests().is_empty(), "{command}");
    }
}

/// Off in settings, a ready configuration is still not what a chat lists:
/// `show` and `check` exit 3. `check` alone runs no `claude` and sends
/// nothing; `check claude` checks it anyway.
#[test]
fn provider_show_and_check_exit_3_while_claude_is_off() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Off);
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            transport: quip_runtime::settings::ClaudeTransportSetting::Direct,
            ..Default::default()
        },
        codex: quip_runtime::settings::CodexProviderSettings {
            enabled: ProviderEnabled::Off,
            ..Default::default()
        },
    });
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let log = fixture.project.join("fake-cli.log");
    let log_text = log.to_str().unwrap();
    let env = [
        ("ANTHROPIC_BASE_URL", base.as_str()),
        ("FAKE_CLI_LOG", log_text),
    ];
    let invocations = || std::fs::read_to_string(&log).unwrap_or_default();

    let show = fixture.run(&["provider", "show", "claude"], &env);
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    assert_no_secret(&show);
    assert!(
        stdout(&show).contains("  status      off in settings ([providers.claude] enabled)\n"),
        "{}",
        stdout(&show)
    );
    let json = fixture.run(&["provider", "show", "claude", "--json"], &env);
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["status"], "disabled");
    assert_eq!(value["verdict"], "ready");
    std::fs::remove_file(&log).unwrap();

    let unnamed = fixture.run(&["provider", "check"], &env);
    assert_eq!(unnamed.status.code(), Some(3), "{unnamed:?}");
    assert_eq!(
        stdout(&unnamed),
        "[notice] providers.claude  disabled in settings ([providers.claude] enabled = \"off\"); \
         `quip provider check claude` checks it anyway\n\
         [notice] providers.codex  disabled in settings ([providers.codex] enabled = \"off\"); \
         `quip provider check codex` checks it anyway\n"
    );
    assert!(
        String::from_utf8_lossy(&unnamed.stderr).contains("Claude and Codex are off in settings"),
        "{unnamed:?}"
    );
    assert_eq!(invocations(), "", "no claude runs for an off provider");
    assert!(fake.requests().is_empty(), "nothing is sent");

    fake.push(Scripted::json(200, json!({ "data": [] })));
    let named = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(named.status.code(), Some(3), "{named:?}");
    assert_no_secret(&named);
    assert_eq!(
        stdout(&named),
        "[notice] providers.claude  disabled in settings ([providers.claude] enabled = \"off\")\n\
         [ok] providers.claude.cli  Claude Code 2.1.341 on PATH\n\
         [ok] providers.claude.credential  Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env) -> 127.0.0.1\n\
         [ok] providers.claude.login  claude auth status agrees: authMethod oauth_token, apiProvider firstParty\n\
         [ok] providers.claude.reachable  GET /v1/models 200\n\
         [notice] providers.claude.route  127.0.0.1 is not Anthropic's API, and a models request can't tell whether it \
         refuses Quip's Messages requests; if it does, Quip can't send them through \
         the claude CLI session instead (`[providers.claude] transport = \"direct\"`)\n"
    );
    assert_eq!(fake.requests().len(), 1);
    assert!(
        invocations().contains("auth status --json"),
        "{}",
        invocations()
    );

    // What the named check found about the endpoint still decides.
    fake.push(anthropic::error(401, "authentication_error", "invalid"));
    let rejected = fixture.run(&["provider", "check", "claude"], &env);
    assert_eq!(rejected.status.code(), Some(9), "{rejected:?}");
}

#[test]
fn doctor_reports_claude_as_notices_unless_it_is_on() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Off);
    fixture.settings_env(json!({ "ANTHROPIC_API_KEY": KEY }));
    let base = fake.base_url();
    let env = [
        ("ANTHROPIC_BASE_URL", base.as_str()),
        ("FAKE_CLAUDE_AUTH", &*auth_fixture("api-key")),
    ];
    let checks = |output: &Output| -> Vec<(String, String, String)> {
        assert_no_secret(output);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["name"].as_str().unwrap().starts_with("providers."))
            .map(|check| {
                (
                    check["name"].as_str().unwrap().to_owned(),
                    check["status"].as_str().unwrap().to_owned(),
                    check["detail"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };

    let off = checks(&fixture.run(&["doctor", "--json"], &env));
    assert_eq!(
        off,
        [
            (
                "providers.claude".to_owned(),
                "notice".to_owned(),
                "Claude models are disabled in settings ([providers.claude] enabled = \"off\")."
                    .to_owned()
            ),
            (
                "providers.codex".to_owned(),
                "notice".to_owned(),
                "Codex models are disabled in settings ([providers.codex] enabled = \"off\")."
                    .to_owned()
            )
        ]
    );
    assert!(fake.requests().is_empty());

    fixture.enable(ProviderEnabled::Auto);
    fake.push(Scripted::json(200, json!({ "data": [] })));
    // Codex stays off; its notice follows Claude's lines.
    let claude = |output: &Output| {
        let mut lines = checks(output);
        assert_eq!(lines.pop().unwrap().0, "providers.codex");
        lines
    };
    let auto = claude(&fixture.run(&["doctor", "--json"], &env));
    let names: Vec<&str> = auto.iter().map(|(name, ..)| name.as_str()).collect();
    // The agreeing cross-check is not shown.
    assert_eq!(
        names,
        [
            "providers.claude.cli",
            "providers.claude.credential",
            "providers.claude.reachable"
        ],
        "{auto:?}"
    );
    assert!(auto.iter().all(|(_, status, _)| status == "ok"), "{auto:?}");
    assert_eq!(
        auto[1].2,
        "API key (ANTHROPIC_API_KEY, user settings env) -> 127.0.0.1"
    );

    fake.push(anthropic::error(403, "permission_error", "no"));
    let rejected = claude(&fixture.run(&["doctor", "--json"], &env));
    assert_eq!(rejected[2].1, "notice", "{rejected:?}");

    fixture.enable(ProviderEnabled::On);
    fake.push(anthropic::error(403, "permission_error", "no"));
    let output = fixture.run(&["doctor", "--json"], &env);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let on = claude(&output);
    assert_eq!(on[2].0, "providers.claude.reachable");
    assert_eq!(on[2].1, "failed", "{on:?}");
}

/// A directory name is printed with its control characters escaped, so it
/// cannot drive the terminal; `--json` escapes them as JSON does.
#[test]
fn provider_text_and_doctor_escape_control_characters_in_a_project_path() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];
    // An OSC title change and a CSI screen clear.
    let name = "evil\u{1b}]0;pwned\u{7}\u{1b}[2J";
    let escaped = r"evil\u{1b}]0;pwned\u{7}\u{1b}[2J";
    let project = fixture.project.join(name);
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    std::fs::write(
        project.join(".claude/settings.json"),
        json!({ "env": { "ANTHROPIC_API_KEY": KEY } }).to_string(),
    )
    .unwrap();
    let raw = |output: &Output| {
        assert_no_secret(output);
        let text = stdout(output);
        assert!(
            !text.contains(['\u{1b}', '\u{7}']),
            "raw control characters: {text:?}"
        );
        text
    };

    let show = fixture.run(&["provider", "show", "claude", "--cwd", name], &env);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let text = raw(&show);
    assert!(
        text.lines().any(
            |line| line.starts_with("  project     Project Claude settings in ")
                && line.ends_with(&format!("/{escaped} are not used by Quip yet"))
        ),
        "{text}"
    );

    fake.push(Scripted::json(200, json!({ "data": [] })));
    let check = fixture.run(&["provider", "check", "claude", "--cwd", name], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert!(
        raw(&check).contains(&format!("/{escaped} are not used by Quip yet\n")),
        "{}",
        stdout(&check)
    );

    fake.push(Scripted::json(200, json!({ "data": [] })));
    let doctor = fixture
        .command(&env)
        .current_dir(&project)
        .arg("doctor")
        .output()
        .unwrap();
    let text = raw(&doctor);
    assert!(
        text.lines().any(
            |line| line.starts_with("[notice] providers.claude.project ")
                && line.ends_with(&format!("/{escaped} are not used by Quip yet"))
        ),
        "{text}"
    );

    // JSON keeps the name, escaped as JSON.
    let json = fixture.run(
        &["provider", "show", "claude", "--cwd", name, "--json"],
        &env,
    );
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    let notices = value["notices"].as_array().unwrap();
    assert!(
        notices
            .iter()
            .any(|notice| notice.as_str().unwrap().contains(name)),
        "{notices:?}"
    );
}

/// `--session` reads what the daemon resolved for that chat.
#[test]
fn provider_show_session_reports_the_chats_resolution_and_7_for_an_unknown_chat() {
    let fixture = Fixture::new();
    let session_id = fixture.session.id;
    let mut command = fixture.base_command();
    command.args([
        "provider",
        "show",
        "claude",
        "--session",
        &session_id.to_string(),
    ]);
    let mut state = super::model_flags::chat_models(session_id, ChatModelPreferences::default());
    state.models.push(ChatModel {
        id: "claude/claude-opus-5-5".into(),
        name: "Claude Opus 5.5".into(),
        provider: "Claude".into(),
        context_tokens: 1_000_000,
        output_tokens: 128_000,
        images: true,
        display_id: Some("claude-opus-5-5".into()),
        context: Some(ModelContext {
            choices: vec![200_000, 400_000, 1_000_000],
            default: 400_000,
            reason: String::new(),
        }),
        external: Some(ExternalModelInfo {
            provider_id: ExternalProviderId::Claude,
            wire_model: "claude-opus-5-5".into(),
            api_window: 1_000_000,
            efforts: ["low", "medium", "high"]
                .map(|id| EffortOption {
                    id: id.into(),
                    label: id.into(),
                    description: String::new(),
                })
                .to_vec(),
            default_effort: Some("medium".into()),
            image_tier: Some(ImageTier::AnthropicHighRes),
            billing: Billing::Unknown,
            endpoint_label: "llm-gateway.example.com".into(),
            via: None,
            untested: false,
        }),
        ..ChatModel::default()
    });
    state.providers.push(ProviderStatus {
        provider_id: ExternalProviderId::Claude,
        state: ProviderState::Ready,
        code: String::new(),
        guidance: String::new(),
        credentials: vec![CredentialSlot {
            header: "authorization".into(),
            source: "ANTHROPIC_AUTH_TOKEN".into(),
            layer: "user settings env".into(),
        }],
        endpoint: "llm-gateway.example.com".into(),
        transport: None,
    });
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetChatModels { session_id: id } if id == session_id)
        );
        reply(&mut stream, &request, ServerResult::ChatModels(state));
        // An unknown chat.
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        serde_json::to_writer(
            stream.get_mut(),
            &ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Err(ProtocolError::new(ErrorCode::NotFound, "session not found")),
            },
        )
        .unwrap();
        stream.get_mut().write_all(b"\n").unwrap();
        fixture
    });
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        format!(
            "Claude in chat {session_id}\n\
             \x20 status      ready\n\
             \x20 endpoint    llm-gateway.example.com\n\
             \x20 credential  Bearer token  (ANTHROPIC_AUTH_TOKEN, user settings env)\n\
             \x20 models      claude-opus-5-5   1M api  400K default  128K out  low medium* high  images\n"
        )
    );
    let missing = command.output().unwrap();
    let fixture = server.join().unwrap();
    drop(fixture);
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");
}

/// `--session --json` names the chat's Codex transport as the daemon
/// resolved it: the pipe, the login kind and the login label.
#[test]
fn provider_show_session_json_names_the_chats_codex_transport() {
    let fixture = Fixture::new();
    let session_id = fixture.session.id;
    let mut command = fixture.base_command();
    command.args([
        "provider",
        "show",
        "codex",
        "--session",
        &session_id.to_string(),
        "--json",
    ]);
    let mut state = super::model_flags::chat_models(session_id, ChatModelPreferences::default());
    state.providers.push(ProviderStatus {
        provider_id: ExternalProviderId::Codex,
        state: ProviderState::Ready,
        code: String::new(),
        guidance: String::new(),
        credentials: Vec::new(),
        endpoint: "Codex pipe".into(),
        transport: Some(ProviderTransport {
            transport: "codex-pipe".into(),
            kind: "chatgpt".into(),
            login: "ChatGPT login (plus)".into(),
            plan_usage: None,
        }),
    });
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetChatModels { session_id: id } if id == session_id)
        );
        reply(&mut stream, &request, ServerResult::ChatModels(state));
        fixture
    });
    let output = command.output().unwrap();
    drop(server.join().unwrap());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["provider"], "codex");
    assert_eq!(value["endpoint"], "Codex pipe");
    assert_eq!(
        value["transport"],
        json!({"transport": "codex-pipe", "kind": "chatgpt", "login": "ChatGPT login (plus)"})
    );
}

/// A ready Claude gateway in `~/.claude/settings.json` and the environment.
fn gateway(fixture: &Providers) -> [(&'static str, &'static str); 1] {
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    [("ANTHROPIC_BASE_URL", "https://llm-gateway.example.com")]
}

#[test]
fn list_models_includes_the_claude_rows_a_chat_here_would_list() {
    let fixture = Providers::new(ProviderEnabled::Auto);
    let env = gateway(&fixture);
    let output = fixture.run(&["--list-models"], &env);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_no_secret(&output);
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = stdout(&output);
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("provider  model              context  max-out  thinking  images")
    );
    let rows: Vec<&str> = lines.collect();
    assert!(
        rows.contains(&"Claude    claude-opus-5-5    1M       128K     yes       yes   "),
        "{text}"
    );
    assert!(rows.iter().all(|row| row.starts_with("Claude ")), "{text}");
    let labels: Vec<&str> = rows
        .iter()
        .map(|row| row.split_whitespace().nth(1).unwrap())
        .collect();
    let mut sorted = labels.clone();
    sorted.sort_unstable();
    assert_eq!(labels, sorted);

    let search = fixture.run(&["--list-models", "sonnet"], &env);
    let text = stdout(&search);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.contains("Claude    claude-sonnet-5-5"), "{text}");

    // Off lists none of them.
    fixture.enable(ProviderEnabled::Off);
    let off = fixture.run(&["--list-models"], &env);
    assert!(!stdout(&off).contains("Claude"), "{}", stdout(&off));
}

#[test]
fn model_flags_name_claude_models_by_id_label_and_alias_with_unknown_model_errors() {
    let fixture = Providers::new(ProviderEnabled::Auto);
    let env = gateway(&fixture);
    let diagnostics = |flags: &[&str]| {
        let mut args = vec!["--list-models", "nothing-matches"];
        args.extend_from_slice(flags);
        let output = fixture.run(&args, &env);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    for flags in [
        &["--model", "claude/claude-opus-5-5"][..],
        &["--model", "claude-opus-5-5:high"],
        &["--model", "Claude/claude-sonnet-5-5"],
        &["--provider", "claude", "--model", "claude-haiku-5-5"],
        &["--provider", "claude", "--model", "opus"],
        &["--provider", "Claude", "--model", "default:low"],
        &["--model", "claude/opusplan"],
    ] {
        assert_eq!(diagnostics(flags), "", "{flags:?}");
    }
    assert_eq!(
        diagnostics(&["--model", "claude/nope"]),
        "Error: Model \"claude/nope\" not found. Use --list-models to see available models.\n"
    );
    assert_eq!(
        diagnostics(&["--provider", "claude", "--model", "nope"]),
        "Error: Model \"nope\" not found. Use --list-models to see available models.\n"
    );
    // Off, Claude names no provider, and this fixture has no local model.
    fixture.enable(ProviderEnabled::Off);
    assert_eq!(
        diagnostics(&["--provider", "claude", "--model", "opus"]),
        "Error: No models available. Run quip setup to configure a model.\n"
    );
}

/// Saves an OpenAI-compatible endpoint serving `ids` as the local models,
/// keeping the saved `[providers]`.
fn local_models(fixture: &Providers, ids: &[&str]) {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let snapshot = store.load().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
            model: ids[0].into(),
            additional_models: ids[1..].iter().map(|id| (*id).to_owned()).collect(),
            context_tokens: 200_000,
            output_tokens: 32_768,
            ..ExternalQwenSettings::default()
        }),
        ..snapshot.settings
    };
    store.update(&snapshot.stamp, settings).unwrap();
}

/// `--list-models` and `--model` see the local rows a chat here lists (EP
/// §6.1): a `claude/` id is hidden while another local model stays, kept
/// when every local id is reserved, and a kept local id hides the Claude
/// row with that id. The doctor names a local model only while it is
/// hidden.
#[test]
fn model_flags_keep_a_reserved_local_id_when_every_local_id_is_reserved() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeAnthropic::start());
    let fixture = Providers::new(ProviderEnabled::Auto);
    fixture.settings_env(json!({ "ANTHROPIC_AUTH_TOKEN": TOKEN }));
    let base = fake.base_url();
    let env = [("ANTHROPIC_BASE_URL", base.as_str())];
    let rows = |args: &[&str]| -> Vec<(String, String)> {
        let output = fixture.run(args, &env);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_no_secret(&output);
        stdout(&output)
            .lines()
            .skip(1)
            .map(|line| {
                let mut cells = line.split_whitespace();
                (
                    cells.next().unwrap().to_owned(),
                    cells.next().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let diagnostics = |model: &str| {
        let output = fixture.run(
            &["--list-models", "nothing-matches", "--model", model],
            &env,
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let row = |provider: &str, model: &str| (provider.to_owned(), model.to_owned());
    let not_found = |model: &str| {
        format!("Error: Model \"{model}\" not found. Use --list-models to see available models.\n")
    };
    // The doctor's reserved-id notices.
    let hidden = || -> Vec<String> {
        fake.push(Scripted::json(200, json!({ "data": [] })));
        let output = fixture.run(&["doctor", "--json"], &env);
        assert_no_secret(&output);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["name"] == "providers.claude.ids")
            .map(|check| check["detail"].as_str().unwrap().to_owned())
            .collect()
    };

    // The only local model has a reserved id: it stays, beside Claude's rows.
    local_models(&fixture, &["claude/local"]);
    let listed = rows(&["--list-models"]);
    assert!(
        listed.contains(&row("OpenAI-compatible", "claude/local")),
        "{listed:?}"
    );
    assert!(
        listed.contains(&row("Claude", "claude-opus-5-5")),
        "{listed:?}"
    );
    assert_eq!(diagnostics("claude/local"), "");
    assert_eq!(diagnostics("claude/claude-opus-5-5"), "");
    assert_eq!(hidden(), Vec::<String>::new());

    // A local id that Claude also lists: one row, the local one.
    local_models(&fixture, &["claude/claude-opus-5-5"]);
    let listed = rows(&["--list-models"]);
    assert!(
        listed.contains(&row("OpenAI-compatible", "claude/claude-opus-5-5")),
        "{listed:?}"
    );
    assert!(
        !listed.contains(&row("Claude", "claude-opus-5-5")),
        "{listed:?}"
    );
    assert!(
        listed.contains(&row("Claude", "claude-sonnet-5-5")),
        "{listed:?}"
    );
    assert_eq!(diagnostics("claude/claude-opus-5-5"), "");

    // Another local model stays, so the reserved id is hidden.
    local_models(&fixture, &["qwen", "claude/local"]);
    let listed = rows(&["--list-models"]);
    assert!(
        listed.contains(&row("OpenAI-compatible", "qwen")),
        "{listed:?}"
    );
    assert!(
        !listed.iter().any(|(_, model)| model == "claude/local"),
        "{listed:?}"
    );
    assert_eq!(diagnostics("claude/local"), not_found("claude/local"));
    assert_eq!(
        hidden(),
        [
            "The local model claude/local is hidden while Claude models are enabled: claude/ ids \
          are reserved for them."
        ]
    );
}

/// The chat gets the Claude model and the effort `--thinking` clamps to,
/// in one revision, before its turn (EP §6.3).
#[test]
fn a_claude_model_and_effort_apply_to_the_chat_as_one_revision() {
    let providers = Providers::new(ProviderEnabled::Auto);
    let env = gateway(&providers);
    let fixture = Fixture::new();
    let mut command = providers.command_in(fixture.directory.path(), &env);
    command.args([
        "--print",
        "--provider",
        "claude",
        "--model",
        "opus",
        "--thinking",
        "minimal",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
    // What the daemon lists for this chat: the local catalog and Claude.
    let claude_rows = {
        let output = providers.run(&["provider", "show", "claude", "--json"], &env);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["models"][0]["id"], "claude/claude-opus-5-5");
        value["models"][0]["efforts"].clone()
    };
    assert_eq!(
        claude_rows,
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    let server = std::thread::spawn(move || {
        // The chat `--session` names is found before the catalog is read,
        // and its tool selection is read before its models.
        fixture.resolve();
        super::model_flags::serve_catalog(&fixture.listener);
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        let id = fixture.session.id;
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::GetChatModels { .. }));
        let mut state = super::model_flags::chat_models(
            id,
            ChatModelPreferences {
                revision: 3,
                ..ChatModelPreferences::default()
            },
        );
        state.models.push(ChatModel {
            id: "claude/claude-opus-5-5".into(),
            provider: "Claude".into(),
            display_id: Some("claude-opus-5-5".into()),
            external: Some(ExternalModelInfo {
                provider_id: ExternalProviderId::Claude,
                wire_model: "claude-opus-5-5".into(),
                efforts: ["low", "medium", "high", "xhigh", "max"]
                    .map(|id| EffortOption {
                        id: id.into(),
                        label: id.into(),
                        description: String::new(),
                    })
                    .to_vec(),
                api_window: 1_000_000,
                default_effort: Some("medium".into()),
                image_tier: None,
                billing: Billing::Unknown,
                endpoint_label: "llm-gateway.example.com".into(),
                via: None,
                untested: false,
            }),
            ..ChatModel::default()
        });
        reply(
            &mut stream,
            &request,
            ServerResult::ChatModels(state.clone()),
        );
        let request = read(&mut stream);
        let ClientAction::SetChatModels(update) = &request.action else {
            panic!("expected one chat model write, got {:?}", request.action);
        };
        // `minimal` clamps up to the lowest effort Claude offers.
        assert_eq!(
            update.change,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("claude/claude-opus-5-5".into()),
                ChatModelChange::Effort(Some("low".into())),
            ])
        );
        state.preferences.revision = 4;
        state.preferences.model = Some("claude/claude-opus-5-5".into());
        reply(&mut stream, &request, ServerResult::ChatModels(state));
        super::model_flags::complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_no_secret(&output);
    assert_eq!(output.stdout, b"done\n");
}
