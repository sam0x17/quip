//! `/login`'s Recheck (EP §6.5): the daemon resolves a chat's provider again
//! from its snapshot and runs the explicit cross-checks, with fake `claude`
//! and `codex` on the snapshot's PATH that refuse anything off the spawn
//! allowlist (EP §4.1.4).

use super::claude::fake_providers::{FakeAnthropic, FakeResponses, Scripted, anthropic};
use super::claude::{change, local_config, state, turn};
use super::*;
use quip_runtime::settings::ProviderEnabled;

const TOKEN: &str = "quip-sentinel-recheck-token-0001";
const BEARER: &str = "quip-sentinel-recheck-bearer-0002";
const HELPER_TOKEN: &str = "quip-sentinel-recheck-helper-0003";
const OPUS: &str = "claude/claude-opus-5-5";

/// A HOME whose `bin` holds the fake CLIs, with Claude Code's settings
/// directory present and empty.
fn home_with_clis(fixture: &Fixture, name: &str) -> PathBuf {
    let home = fixture._directory.path().join(name);
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(home.join(".claude")).unwrap();
    for (name, script) in [
        (
            "claude",
            include_str!("../../../../fixtures/fake-cli/claude"),
        ),
        ("codex", include_str!("../../../../fixtures/fake-cli/codex")),
    ] {
        use std::os::unix::fs::PermissionsExt;
        let program = bin.join(name);
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    home
}

/// Claude Code 2.1.340's recorded `claude auth status --json` answer.
fn auth_status(name: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/claude-2.1.341/auth-status")
        .join(name)
}

fn variables(home: &std::path::Path, extra: &[(&str, String)]) -> Vec<(OsString, OsString)> {
    variables_with(home, &auth_status("auth-token.json"), extra)
}

/// The chat's variables, with the fake `claude auth status --json`
/// printing `statuses`.
fn variables_with(
    home: &std::path::Path,
    statuses: &std::path::Path,
    extra: &[(&str, String)],
) -> Vec<(OsString, OsString)> {
    let mut variables = vec![
        (OsString::from("SHELL"), OsString::from("/bin/sh")),
        (
            OsString::from("PATH"),
            OsString::from(format!("{}:/usr/bin:/bin", home.join("bin").display())),
        ),
        (OsString::from("HOME"), home.as_os_str().to_owned()),
        (
            OsString::from("FAKE_CLI_LOG"),
            home.join("fake-cli.log").into_os_string(),
        ),
        (
            OsString::from("FAKE_CLAUDE_AUTH"),
            statuses.as_os_str().to_owned(),
        ),
    ];
    variables.extend(
        extra
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    variables
}

/// The argument lists `program` ran with, in order.
fn runs(home: &std::path::Path, program: &str) -> Vec<String> {
    fs::read_to_string(home.join("fake-cli.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with(&format!("{program}\t")))
        .map(|line| line.rsplit('\t').next().unwrap().to_owned())
        .collect()
}

async fn recheck(
    client: &mut Client,
    session_id: SessionId,
    provider: ExternalProviderId,
) -> ProviderCheckReport {
    match ask(
        client,
        ClientAction::CheckProvider {
            session_id,
            provider,
        },
    )
    .await
    {
        ServerResult::ProviderCheck(report) => *report,
        other => panic!("expected a provider check, got {other:?}"),
    }
}

fn lines(report: &ProviderCheckReport) -> Vec<(String, CheckLevel)> {
    report
        .checks
        .iter()
        .map(|line| (line.name.clone(), line.level))
        .collect()
}

fn line<'a>(report: &'a ProviderCheckReport, name: &str) -> &'a ProviderCheckLine {
    report
        .checks
        .iter()
        .find(|line| line.name == name)
        .unwrap_or_else(|| panic!("no {name} in {report:#?}"))
}

/// Writes Claude Code user settings whose `apiKeyHelper` logs each run to
/// `helper-runs.log` and prints [`HELPER_TOKEN`], with the endpoint.
fn helper_settings(home: &std::path::Path, base_url: &str) {
    let token_file = home.join("helper-token.txt");
    fs::write(&token_file, format!("{HELPER_TOKEN}\n")).unwrap();
    let helper = format!(
        "echo run >> '{}'; cat '{}'",
        home.join("helper-runs.log").display(),
        token_file.display()
    );
    fs::write(
        home.join(".claude/settings.json"),
        json!({
            "apiKeyHelper": helper,
            "env": {"ANTHROPIC_BASE_URL": base_url},
        })
        .to_string(),
    )
    .unwrap();
}

fn helper_runs(home: &std::path::Path) -> usize {
    fs::read_to_string(home.join("helper-runs.log"))
        .map(|log| log.lines().count())
        .unwrap_or(0)
}

fn field<'a>(report: &'a ProviderCheckReport, name: &str) -> &'a str {
    &report
        .provenance
        .iter()
        .find(|field| field.name == name)
        .unwrap_or_else(|| panic!("no {name} in {:?}", report.provenance))
        .value
}

#[tokio::test]
async fn recheck_resolves_claude_again_and_runs_only_the_allowlisted_queries() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = ProviderEnabled::Auto;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "claude home");
    let session = fixture
        .session_with_environment(
            &mut client,
            variables(&home, &[("ANTHROPIC_BASE_URL", claude.base_url())]),
        )
        .await;

    // Nothing configured: auto hides Claude, and says why rather than that
    // it is off. With no credential Quip can send, listing asks Claude Code
    // which login it uses, once, for the Claude-session transport (CT §3.1).
    let before = state(&mut client, session.id).await.providers[0].clone();
    assert_eq!(before.state, ProviderState::Disabled);
    assert_ne!(before.code, "claude.disabled");
    assert!(!before.off_in_settings());
    let listing = runs(&home, "claude");
    assert!(
        listing
            .iter()
            .all(|arguments| arguments == "--version" || arguments == "auth status --json"),
        "listing runs only allowlisted queries: {listing:?}"
    );
    assert_eq!(
        listing
            .iter()
            .filter(|arguments| *arguments == "auth status --json")
            .count(),
        1,
        "{listing:?}"
    );

    // A credential appears; the listing keeps its cached answer for a while.
    fs::write(
        home.join(".claude/settings.json"),
        json!({ "env": { "ANTHROPIC_AUTH_TOKEN": TOKEN } }).to_string(),
    )
    .unwrap();
    let cached = state(&mut client, session.id).await.providers[0].clone();
    assert_eq!(cached.state, ProviderState::Disabled, "still cached");

    // Recheck resolves again and runs the explicit cross-check once.
    claude.push(Scripted::json(
        200,
        json!({ "data": [], "has_more": false }),
    ));
    let report = recheck(&mut client, session.id, ExternalProviderId::Claude).await;
    assert_eq!(report.session_id, session.id);
    assert_eq!(report.provider, ExternalProviderId::Claude);
    assert_eq!(
        lines(&report),
        [
            ("providers.claude.cli".to_owned(), CheckLevel::Ok),
            ("providers.claude.credential".to_owned(), CheckLevel::Ok),
            ("providers.claude.login".to_owned(), CheckLevel::Ok),
            ("providers.claude.reachable".to_owned(), CheckLevel::Ok),
        ],
        "{report:#?}"
    );
    assert_eq!(
        report.checks[1].detail,
        "Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env) -> 127.0.0.1"
    );
    assert_eq!(
        report.checks[2].detail,
        "claude auth status agrees: authMethod oauth_token, apiProvider firstParty"
    );
    assert_eq!(
        field(&report, "credential"),
        "Bearer token  (ANTHROPIC_AUTH_TOKEN, user settings env)"
    );
    assert!(
        field(&report, "endpoint").starts_with("http://127.0.0.1:"),
        "{:?}",
        report.provenance
    );
    assert!(report.checked_at > 0);
    let wire = serde_json::to_string(&report).unwrap();
    assert!(!wire.contains(TOKEN), "{wire}");

    // Only the allowlisted rows ran: the explicit one once for the Recheck,
    // after the listing's one.
    let claude_runs = runs(&home, "claude");
    assert!(
        claude_runs
            .iter()
            .all(|arguments| arguments == "--version" || arguments == "auth status --json"),
        "{claude_runs:?}"
    );
    assert_eq!(
        claude_runs
            .iter()
            .filter(|arguments| *arguments == "auth status --json")
            .count(),
        2,
        "{claude_runs:?}"
    );
    assert!(runs(&home, "codex").is_empty());
    // The probe is the only request, and it is a listing.
    let requests = claude.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/v1/models?limit=1");
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );

    // The chat's listing now shows what Recheck found.
    let after = state(&mut client, session.id).await.providers[0].clone();
    assert_eq!(after.state, ProviderState::Ready, "{}", after.guidance);
    assert_eq!(after.auth(), Some(ProviderAuth::ApiKey));
    daemon.stop().await;
}

#[tokio::test]
async fn recheck_runs_the_codex_queries_with_the_chats_codex_home() {
    let (_listener, endpoint) = listener().await;
    let codex = FakeResponses::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.codex.enabled = ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "codex user");
    let codex_home = fixture._directory.path().join("codex home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"gpt-5.5\"\nmodel_provider = \"gateway\"\n\n\
             [model_providers.gateway]\nname = \"OpenAI\"\nbase_url = {:?}\n\
             wire_api = \"responses\"\nrequires_openai_auth = true\n\
             experimental_bearer_token = {BEARER:?}\n",
            format!("{}/backend-api/codex", codex.origin()),
        ),
    )
    .unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            variables(
                &home,
                &[("CODEX_HOME", codex_home.to_str().unwrap().to_owned())],
            ),
        )
        .await;

    codex.push(Scripted::json(200, json!({ "data": [] })));
    let report = recheck(&mut client, session.id, ExternalProviderId::Codex).await;
    assert_eq!(report.provider, ExternalProviderId::Codex);
    assert_eq!(
        lines(&report),
        [
            ("providers.codex.cli".to_owned(), CheckLevel::Ok),
            ("providers.codex.credential".to_owned(), CheckLevel::Ok),
            ("providers.codex.login".to_owned(), CheckLevel::Ok),
            ("providers.codex.transport".to_owned(), CheckLevel::Ok),
            ("providers.codex.reachable".to_owned(), CheckLevel::Ok),
        ],
        "{report:#?}"
    );
    assert_eq!(report.checks[3].detail, "direct to the provider's endpoint");
    assert_eq!(
        report.checks[2].detail,
        "codex login status reports Not logged in"
    );
    assert!(
        field(&report, "provider").starts_with("gateway  (model_provider in "),
        "{:?}",
        report.provenance
    );
    let wire = serde_json::to_string(&report).unwrap();
    assert!(!wire.contains(BEARER), "{wire}");

    let codex_runs = runs(&home, "codex");
    assert!(
        codex_runs.iter().all(|arguments| matches!(
            arguments.as_str(),
            "--version" | "debug models --bundled" | "login status"
        )),
        "{codex_runs:?}"
    );
    assert_eq!(
        codex_runs
            .iter()
            .filter(|arguments| *arguments == "login status")
            .count(),
        1,
        "{codex_runs:?}"
    );
    // The static queries ran in a temporary CODEX_HOME, never the chat's.
    let log = fs::read_to_string(home.join("fake-cli.log")).unwrap();
    assert!(
        log.lines()
            .filter(|line| line.starts_with("codex\t") && !line.ends_with("login status"))
            .all(|line| !line.contains(codex_home.to_str().unwrap())),
        "{log}"
    );
    assert!(
        runs(&home, "claude")
            .iter()
            .all(|arguments| arguments == "--version")
    );
    let requests = codex.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path(), "/backend-api/codex/models");
    daemon.stop().await;
}

/// Listing a chat whose providers are off runs nothing, not even a
/// configured helper. Only an explicit check of an off provider runs its
/// checks, as `quip provider check claude` does; `/login` sends one only
/// when the user presses Enter in that provider's panel (the TUI's tests).
#[tokio::test]
async fn an_off_provider_runs_nothing_until_a_check_is_asked_for() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = ProviderEnabled::Off;
    config.providers.codex.enabled = ProviderEnabled::Off;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "off home");
    helper_settings(&home, &claude.base_url());
    let session = fixture
        .session_with_environment(&mut client, variables(&home, &[]))
        .await;

    let listed = state(&mut client, session.id).await;
    for status in &listed.providers {
        assert_eq!(status.state, ProviderState::Disabled);
        assert_eq!(
            status.code,
            format!("{}.disabled", status.provider_id.key())
        );
        assert!(status.off_in_settings());
    }
    assert_eq!(helper_runs(&home), 0, "listing runs no helper");
    assert!(
        runs(&home, "claude").is_empty(),
        "{:?}",
        runs(&home, "claude")
    );
    assert!(
        runs(&home, "codex").is_empty(),
        "{:?}",
        runs(&home, "codex")
    );
    assert!(claude.requests().is_empty());

    // Asked for, the check resolves what the chat would use and probes it.
    claude.push(Scripted::json(
        200,
        json!({ "data": [], "has_more": false }),
    ));
    let report = recheck(&mut client, session.id, ExternalProviderId::Claude).await;
    assert_eq!(
        line(&report, "providers.claude.credential").level,
        CheckLevel::Ok,
        "{report:#?}"
    );
    assert_eq!(
        line(&report, "providers.claude.reachable").level,
        CheckLevel::Ok
    );
    assert_eq!(helper_runs(&home), 1);
    let requests = claude.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/v1/models?limit=1");
    assert_eq!(requests[0].header("x-api-key"), Some(HELPER_TOKEN));
    let wire = serde_json::to_string(&report).unwrap();
    assert!(!wire.contains(HELPER_TOKEN), "{wire}");
    // The chat still has Claude off.
    let after = state(&mut client, session.id).await.providers[0].clone();
    assert!(after.off_in_settings(), "{after:?}");

    let unknown = client
        .request(ClientAction::CheckProvider {
            session_id: SessionId::new(),
            provider: ExternalProviderId::Claude,
        })
        .await;
    assert!(
        matches!(&unknown, Err(RuntimeError::Remote(error)) if error.code == ErrorCode::NotFound),
        "{unknown:?}"
    );
    daemon.stop().await;
}

/// A Recheck runs a credential command through the daemon's cache: a fresh
/// value is not run again, and the chat's next request sends the value the
/// check probed with (EP §4.2.5, §6.5).
#[tokio::test]
async fn a_recheck_shares_the_chats_credential_command() {
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = ProviderEnabled::On;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "shared helper home");
    helper_settings(&home, &claude.base_url());
    let session = fixture
        .session_with_environment(
            &mut client,
            variables_with(&home, &auth_status("api-key-helper.json"), &[]),
        )
        .await;

    for _ in 0..2 {
        claude.push(Scripted::json(
            200,
            json!({ "data": [], "has_more": false }),
        ));
        let report = recheck(&mut client, session.id, ExternalProviderId::Claude).await;
        assert_eq!(
            line(&report, "providers.claude.reachable").level,
            CheckLevel::Ok,
            "{report:#?}"
        );
    }
    assert_eq!(helper_runs(&home), 1, "the second check reuses the value");

    let listed = state(&mut client, session.id).await;
    assert_eq!(listed.providers[0].state, ProviderState::Ready);
    change(&mut client, &listed, ChatModelChange::Model(OPUS.into()))
        .await
        .unwrap();
    claude.push(anthropic::text("claude-opus-5-5", "Hello."));
    let run = turn(&mut client, &session, "hello").await;
    let run = finished_run(&mut client, run.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    let requests = claude.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].method, "POST");
    for captured in &requests {
        assert_eq!(captured.header("x-api-key"), Some(HELPER_TOKEN));
    }
    assert_eq!(helper_runs(&home), 1, "the chat sends the checked value");
    daemon.stop().await;
}

/// What `claude auth status --json` and `codex login status` answer a
/// Recheck narrows the chat's reason until the next Recheck, so `/login`'s
/// rows, `/model` and a blocked turn say what the check found. With the
/// Claude-session transport off, listing never runs either query (CT §3.1).
#[tokio::test]
async fn a_recheck_narrows_the_chats_reason_with_the_login_it_found() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = ProviderEnabled::On;
    config.providers.claude.session.enabled = quip_runtime::settings::ClaudeSessionEnabled::Off;
    config.providers.codex.enabled = ProviderEnabled::Auto;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "subscription home");
    let codex_home = fixture._directory.path().join("chatgpt codex home");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(codex_home.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();
    // A copy, so the login can change between Rechecks.
    let answer = home.join("auth-status.json");
    fs::copy(auth_status("claude-ai.json"), &answer).unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            variables_with(
                &home,
                &answer,
                &[
                    ("CODEX_HOME", codex_home.to_str().unwrap().to_owned()),
                    ("FAKE_CODEX_LOGIN", "chatgpt".to_owned()),
                ],
            ),
        )
        .await;
    let provider = |state: &ChatModelState, id| {
        state
            .providers
            .iter()
            .find(|status| status.provider_id == id)
            .cloned()
            .unwrap()
    };

    let before = state(&mut client, session.id).await;
    let claude = provider(&before, ExternalProviderId::Claude);
    assert_eq!(claude.state, ProviderState::Unavailable);
    assert_eq!(claude.code, "claude.no_usable_credential");
    let codex = provider(&before, ExternalProviderId::Codex);
    assert_eq!(codex.state, ProviderState::Disabled, "auto hides it");
    assert_eq!(codex.code, "codex.needs_codex_login");
    assert_eq!(codex.auth(), Some(ProviderAuth::Subscription));

    let claude_report = recheck(&mut client, session.id, ExternalProviderId::Claude).await;
    assert_eq!(
        line(&claude_report, "providers.claude.login").detail,
        "claude auth status narrows the reason to claude.subscription"
    );
    let codex_report = recheck(&mut client, session.id, ExternalProviderId::Codex).await;
    assert_eq!(
        line(&codex_report, "providers.codex.login").detail,
        "codex login status narrows the reason to codex.chatgpt"
    );

    let after = state(&mut client, session.id).await;
    let claude = provider(&after, ExternalProviderId::Claude);
    assert_eq!(claude.state, ProviderState::Unavailable);
    assert_eq!(claude.code, "claude.subscription");
    assert_eq!(claude.auth(), Some(ProviderAuth::Subscription));
    assert!(
        claude.guidance.ends_with(
            "The Claude-session transport, which can use your Claude Code login, is off: \
             [providers.claude.session] enabled = \"off\". See `quip provider session claude` \
             to turn it on."
        ),
        "{}",
        claude.guidance
    );
    assert_eq!(
        line(&claude_report, "providers.claude.credential").detail,
        claude.guidance,
        "the row and the check give one reason"
    );
    // A ChatGPT login goes through the Codex pipe (CP §3.1); without its
    // daemon that route is not configured, which auto hides.
    let codex = provider(&after, ExternalProviderId::Codex);
    assert_eq!(codex.state, ProviderState::Disabled, "{codex:?}");
    assert_eq!(codex.code, "codex.pipe_daemon_not_running");
    assert!(
        codex
            .guidance
            .starts_with("Codex's app-server daemon isn't running for "),
        "{}",
        codex.guidance
    );
    assert_eq!(
        line(&codex_report, "providers.codex.credential").detail,
        codex.guidance
    );
    let explicit = |program| {
        runs(&home, program)
            .into_iter()
            .filter(|arguments| arguments == "auth status --json" || arguments == "login status")
            .count()
    };
    assert_eq!(explicit("claude"), 1, "one per Recheck, none listing");
    assert_eq!(explicit("codex"), 1);

    // The next Recheck replaces the answer.
    fs::copy(auth_status("none.json"), &answer).unwrap();
    recheck(&mut client, session.id, ExternalProviderId::Claude).await;
    let claude = provider(
        &state(&mut client, session.id).await,
        ExternalProviderId::Claude,
    );
    assert_eq!(claude.code, "claude.none");
    assert_eq!(explicit("claude"), 2);
    daemon.stop().await;
}
