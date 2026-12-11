//! `/login`'s Recheck (EP §6.5): the daemon resolves a chat's provider again
//! from its snapshot and runs the explicit cross-checks, with fake `claude`
//! and `codex` on the snapshot's PATH that refuse anything off the spawn
//! allowlist (EP §4.1.4).

use super::claude::fake_providers::{FakeAnthropic, FakeResponses, Scripted};
use super::claude::{environment, local_config, state};
use super::*;
use quip_runtime::settings::ProviderEnabled;

const TOKEN: &str = "quip-sentinel-recheck-token-0001";
const BEARER: &str = "quip-sentinel-recheck-bearer-0002";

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

fn variables(home: &std::path::Path, extra: &[(&str, String)]) -> Vec<(OsString, OsString)> {
    let statuses = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/claude-2.1.340/auth-status/auth-token.json");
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
            statuses.into_os_string(),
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
    // it is off.
    let before = state(&mut client, session.id).await.providers[0].clone();
    assert_eq!(before.state, ProviderState::Disabled);
    assert_ne!(before.code, "claude.disabled");
    assert!(!before.off_in_settings());
    assert!(
        runs(&home, "claude")
            .iter()
            .all(|arguments| arguments == "--version"),
        "listing runs only static queries: {:?}",
        runs(&home, "claude")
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

    // Only the allowlisted rows ran, and the explicit one exactly once.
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
        1,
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
            ("providers.codex.reachable".to_owned(), CheckLevel::Ok),
        ],
        "{report:#?}"
    );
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

#[tokio::test]
async fn recheck_reports_a_provider_that_is_off_and_refuses_unknown_chats() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let mut config = local_config(&endpoint);
    config.providers.claude.enabled = ProviderEnabled::Off;
    config.providers.codex.enabled = ProviderEnabled::Off;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = home_with_clis(&fixture, "off home");
    let session = fixture
        .session_with_environment(&mut client, environment(&home, &[]))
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

    // Off still reports what the chat would use, without probing anything.
    let report = recheck(&mut client, session.id, ExternalProviderId::Claude).await;
    let credential = report
        .checks
        .iter()
        .find(|line| line.name == "providers.claude.credential")
        .expect("a credential line");
    assert_eq!(credential.level, CheckLevel::Failed);
    assert!(
        report
            .checks
            .iter()
            .all(|line| line.name != "providers.claude.reachable"),
        "{report:#?}"
    );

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
