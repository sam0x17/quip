//! The login the pipe reads and the plan usage Codex reports, against
//! `quip-fake-codex-appserver` (CP §3.1, §11.3, §13): `account/read
//! {refreshToken: false}` is asked once per connection and kept, and asked
//! again after `account/updated`, an unauthorized step or a new connection;
//! `account/rateLimits/updated` keeps the plan's usage windows.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::wire::codex_pipe::{AccountKind, AccountSummary, LOGIN, PlanUsage};
use serde_json::Value;
use std::time::{Duration, Instant};

fn reads(record: &Value) -> u64 {
    record["account_reads"].as_u64().unwrap_or(0)
}

fn chatgpt(plan: &str) -> Option<AccountSummary> {
    Some(AccountSummary {
        kind: AccountKind::Chatgpt,
        plan_type: Some(plan.into()),
    })
}

/// Waits until `ready` holds, for state a connection's event task updates.
async fn eventually(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_login_is_read_once_per_connection_and_again_after_codex_says_it_changed() {
    let mut fake = Fake::start("text");
    let pipe = fake.pipe();
    assert_eq!(
        pipe.cached_account(),
        None,
        "nothing is read before a connect"
    );
    assert_eq!(pipe.connected_info(), None);
    assert_eq!(pipe.account().await.unwrap(), chatgpt("plus"));
    assert_eq!(pipe.account().await.unwrap(), chatgpt("plus"));
    assert_eq!(pipe.cached_account(), Some(chatgpt("plus")));
    let record = fake.record();
    no_violations(&record);
    assert_eq!(reads(&record), 1, "kept for the connection");
    // Only the type and the plan are kept; the email and the account id
    // the answer carried are not.
    let kept = format!("{:?}", pipe.cached_account());
    assert!(
        !kept.contains("fake-user") && !kept.contains("fake-account"),
        "{kept}"
    );
    let info = pipe.connected_info().expect("the open connection's info");
    assert!(info.user_agent.contains("(quip; "), "{}", info.user_agent);

    // Codex says the login changed: the kept answer goes, and the next
    // read asks again.
    fake.set_account("apiKey", None);
    eventually("the login is forgotten", || pipe.cached_account().is_none()).await;
    assert_eq!(
        pipe.account().await.unwrap(),
        Some(AccountSummary {
            kind: AccountKind::ApiKey,
            plan_type: None,
        })
    );
    assert_eq!(reads(&fake.record()), 2);

    // Signed out.
    fake.set_account("none", None);
    eventually("the login is forgotten", || pipe.cached_account().is_none()).await;
    assert_eq!(pipe.account().await.unwrap(), None);
    assert_eq!(pipe.cached_account(), Some(None));
    assert_eq!(reads(&fake.record()), 3);

    // A new connection asks again.
    fake.set_account("chatgpt", Some("pro"));
    fake.drop_connections();
    eventually("the connection's answers are forgotten", || {
        pipe.cached_account().is_none() && pipe.connected_info().is_none()
    })
    .await;
    assert_eq!(pipe.account().await.unwrap(), chatgpt("pro"));
    let record = fake.record();
    assert_eq!(reads(&record), 4);
    no_violations(&record);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_step_forgets_the_login() {
    let mut fake = Fake::start("upstream_unauthorized");
    let provider = fake.provider(fake.settings(PROVIDER));
    let pipe = provider.pipe();
    assert_eq!(pipe.account().await.unwrap(), chatgpt("plus"));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(
        error.expect("the turn failed").provider_code.as_deref(),
        Some(LOGIN)
    );
    assert_eq!(pipe.cached_account(), None);
    assert_eq!(pipe.account().await.unwrap(), chatgpt("plus"));
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(reads(&record), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_usage_codex_reports_is_kept_until_the_login_changes() {
    let mut fake = Fake::start("text");
    let pipe = fake.pipe();
    pipe.account().await.unwrap();
    assert_eq!(pipe.plan_usage(), None, "nothing until Codex reports it");
    fake.rate_limits(12, 140);
    eventually("the usage arrives", || pipe.plan_usage().is_some()).await;
    assert_eq!(
        pipe.plan_usage(),
        Some(PlanUsage {
            primary_percent: Some(12),
            secondary_percent: Some(100),
        })
    );
    fake.rate_limits(30, 41);
    eventually("the usage updates", || {
        pipe.plan_usage().and_then(|usage| usage.primary_percent) == Some(30)
    })
    .await;
    fake.set_account("chatgpt", Some("pro"));
    eventually("a login change forgets the usage", || {
        pipe.plan_usage().is_none()
    })
    .await;
    no_violations(&fake.record());
}
