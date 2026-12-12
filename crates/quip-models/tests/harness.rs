//! Self-tests of the external providers' test harness: the loopback fake,
//! the egress guard and the privacy sentinels.

mod support;

use quip_models::external::egress::{self, EgressDenied};
use reqwest::{Client, Url, redirect::Policy};
use serde_json::{Value, json};
use std::{error::Error, time::Duration};
use support::{
    fake_providers::{FakeAnthropic, Scripted, SseFrame, anthropic},
    sentinel::Sentinel,
};

fn client() -> Client {
    egress::guard(
        Client::builder().timeout(Duration::from_secs(5)),
        Policy::default(),
    )
    .build()
    .unwrap()
}

/// Sends through the guard, as the external HTTP layer's `send()` does.
async fn send(
    client: &Client,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    let request = request.build().map_err(|error| chain(&error))?;
    egress::check_request(&request).map_err(|error| error.to_string())?;
    client.execute(request).await.map_err(|error| chain(&error))
}

fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    text
}

async fn body_text(response: reqwest::Response) -> Result<String, String> {
    let mut response = response;
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => return Ok(String::from_utf8(bytes).unwrap()),
            Err(error) => return Err(chain(&error)),
        }
    }
}

fn events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter_map(|frame| {
            let name = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?;
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            Some((name.to_owned(), serde_json::from_str(data).unwrap()))
        })
        .collect()
}

#[tokio::test]
async fn the_fake_serves_scripted_streams_in_order_and_captures_requests() {
    let fake = FakeAnthropic::start().await;
    fake.push(anthropic::text("claude-opus-5-5", "Hello there"))
        .push(anthropic::error(
            401,
            "authentication_error",
            "invalid x-api-key",
        ));
    let client = client();
    let body = json!({"model": "claude-opus-5-5", "max_tokens": 16, "stream": true,
                      "messages": [{"role": "user", "content": "hi"}]});
    let response = send(
        &client,
        client
            .post(format!("{}/v1/messages", fake.base_url()))
            .header("x-api-key", "synthetic")
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .body(body.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let events = events(&body_text(response).await.unwrap());
    let names: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"));
    assert_eq!(names.last(), Some(&"message_stop"));
    let text: String = events
        .iter()
        .filter_map(|(_, data)| data["delta"]["text"].as_str())
        .collect();
    assert_eq!(text, "Hello there");

    let response = send(
        &client,
        client.get(format!("{}/v1/models?limit=5", fake.base_url())),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(response.headers()["request-id"], "req_fake");
    let error: Value = serde_json::from_str(&body_text(response).await.unwrap()).unwrap();
    assert_eq!(error["error"]["type"], "authentication_error");

    // Unscripted requests fail loudly instead of hanging.
    let response = send(&client, client.get(fake.base_url())).await.unwrap();
    assert_eq!(response.status(), 500);
    assert!(
        body_text(response)
            .await
            .unwrap()
            .contains("no scripted response")
    );

    let requests = fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path(), "/v1/messages");
    assert_eq!(requests[0].query(), None);
    assert_eq!(requests[0].header("X-Api-Key"), Some("synthetic"));
    assert_eq!(requests[0].json(), body);
    assert_eq!(requests[1].path(), "/v1/models");
    assert_eq!(requests[1].query(), Some("limit=5"));
    assert_eq!(fake.remaining(), 0);
}

#[tokio::test]
async fn streams_can_be_delayed_cut_off_or_left_idle() {
    let fake = FakeAnthropic::start().await;
    fake.push(
        Scripted::sse(vec![
            SseFrame::comment("keepalive"),
            SseFrame::event("ping", json!({"type": "ping"})).after(Duration::from_millis(50)),
        ])
        .after(Duration::from_millis(50)),
    )
    .push(anthropic::overloaded_after_text("claude-opus-5-5", "partial").disconnected())
    .push(Scripted {
        status: 200,
        headers: Vec::new(),
        body: support::fake_providers::Body::Idle,
        delay: Duration::ZERO,
    });
    let client = client();
    let started = std::time::Instant::now();
    let response = send(
        &client,
        client.post(format!("{}/v1/messages", fake.base_url())),
    )
    .await
    .unwrap();
    let text = body_text(response).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert!(text.starts_with(": keepalive\n\n"), "{text}");

    // A stream cut off without its final chunk is an incomplete body.
    let response = send(
        &client,
        client.post(format!("{}/v1/messages", fake.base_url())),
    )
    .await
    .unwrap();
    let error = body_text(response).await.unwrap_err();
    assert!(!error.is_empty());

    // An idle stream sends headers and then nothing.
    let response = send(
        &client,
        client.post(format!("{}/v1/messages", fake.base_url())),
    )
    .await
    .unwrap();
    let mut response = response;
    let waited = tokio::time::timeout(Duration::from_millis(200), response.chunk()).await;
    assert!(waited.is_err(), "the idle stream sent a chunk");
}

#[test]
fn the_anthropic_scenarios_are_well_formed_streams() {
    for scripted in [
        anthropic::text("m", "a b c"),
        anthropic::thinking("m", "think", "sig", "answer"),
        anthropic::tool_use("m", "toolu_1", "read", json!({"path": "/tmp/x", "n": 1})),
    ] {
        let events: Vec<_> = scripted
            .frames()
            .iter()
            .filter_map(SseFrame::parsed)
            .collect();
        assert_eq!(events.len(), scripted.frames().len());
        assert_eq!(events[0].0, "message_start");
        assert_eq!(events.last().unwrap().0, "message_stop");
        for (name, data) in &events {
            assert_eq!(data["type"], name.as_str());
        }
        let starts = events
            .iter()
            .filter(|(name, _)| name == "content_block_start")
            .count();
        let stops = events
            .iter()
            .filter(|(name, _)| name == "content_block_stop")
            .count();
        assert_eq!(starts, stops);
    }
    let tool = anthropic::tool_use("m", "toolu_1", "read", json!({"path": "/tmp/x"}));
    let input: String = tool
        .frames()
        .iter()
        .filter_map(SseFrame::parsed)
        .filter_map(|(_, data)| data["delta"]["partial_json"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&input).unwrap(),
        json!({"path": "/tmp/x"})
    );
    let failing = anthropic::overloaded_after_text("m", "x");
    let last = failing.frames().last().and_then(SseFrame::parsed).unwrap();
    assert_eq!(last.1["error"]["type"], "overloaded_error");
    assert_eq!(
        anthropic::rate_limited(7).headers,
        [("retry-after".to_owned(), "7".to_owned())]
    );
}

/// Once a fake has started, any non-loopback destination fails the request
/// before a connection or a DNS query is made.
#[tokio::test]
async fn non_loopback_destinations_fail() {
    let fake = FakeAnthropic::start().await;
    assert!(egress::non_loopback_denied());
    for refused in [
        "https://api.anthropic.com/v1/messages",
        "http://192.0.2.1/",
        "http://[2001:db8::1]:8080/",
        "http://localhost.example.com/",
        "http://0.0.0.0:1/",
    ] {
        assert_eq!(
            egress::check_url(&Url::parse(refused).unwrap()),
            Err(EgressDenied),
            "{refused}"
        );
    }
    for allowed in [
        "http://127.0.0.1:1/",
        "http://[::1]:1/",
        "http://localhost:1/",
    ] {
        assert_eq!(egress::check_url(&Url::parse(allowed).unwrap()), Ok(()));
    }
    let client = client();
    let started = std::time::Instant::now();
    let error = send(&client, client.get("http://192.0.2.1/"))
        .await
        .unwrap_err();
    assert!(error.contains("egress guard"), "{error}");
    // A host name never reaches DNS: the guarded resolver refuses it.
    let error = client
        .execute(
            client
                .get("https://api.anthropic.invalid/")
                .build()
                .unwrap(),
        )
        .await
        .map_err(|error| chain(&error))
        .unwrap_err();
    assert!(error.contains("egress guard"), "{error}");
    // A redirect to a non-loopback address is refused too.
    fake.push(Scripted::raw(302, "").header("location", "http://192.0.2.1/next"));
    let error = send(&client, client.get(format!("{}/redirect", fake.base_url())))
        .await
        .unwrap_err();
    assert!(error.contains("egress guard"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a refusal waited on the network"
    );
    // A loopback redirect follows the client's own policy: followed by
    // reqwest's default, not by a client that follows none.
    fake.push(Scripted::raw(302, "").header("location", "/next"));
    fake.push(Scripted::raw(204, ""));
    let response = send(&client, client.get(format!("{}/start", fake.base_url())))
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let strict = egress::guard(Client::builder(), Policy::none())
        .build()
        .unwrap();
    fake.push(Scripted::raw(302, "").header("location", "/next"));
    let response = send(&strict, strict.get(format!("{}/start", fake.base_url())))
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(fake.remaining(), 0);
    // localhost names resolve to loopback without a lookup.
    fake.push(anthropic::error(404, "not_found_error", "x"));
    let port = fake.base_url().rsplit(':').next().unwrap().to_owned();
    let response = send(&client, client.get(format!("http://localhost:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[test]
fn sentinels_are_unique_and_detect_every_fragment() {
    let sentinel = Sentinel::new();
    let other = Sentinel::new();
    assert_ne!(sentinel, other);
    assert!(sentinel.as_str().starts_with("QUIP-SENTINEL-"));
    assert_eq!(sentinel.as_str().len(), "QUIP-SENTINEL-".len() + 36);
    assert!(
        Sentinel::oauth_shaped()
            .as_str()
            .starts_with("sk-ant-oat01-")
    );
    let value = sentinel.as_str().to_owned();
    for leak in [
        format!("token={value}"),
        format!("key {}…", &value[..8]),
        format!("…{}", &value[value.len() - 8..]),
    ] {
        assert!(sentinel.find_in(leak.as_bytes()).is_some(), "{leak}");
    }
    assert_eq!(sentinel.find_in(b"nothing to see"), None);
    sentinel.assert_absent("clean text", "Bearer <redacted>");
    let leaked =
        std::panic::catch_unwind(|| sentinel.assert_absent("leaky text", value.as_bytes()));
    let message = leaked.unwrap_err();
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(message.contains("leaky text"), "{message}");
    assert!(
        sentinel.find_in(message.as_bytes()).is_none(),
        "the panic leaked it"
    );
    assert_eq!(format!("{sentinel:?}"), "Sentinel(..)");

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    std::fs::write(dir.path().join("clean.txt"), "nothing").unwrap();
    sentinel.assert_absent_in_dir(dir.path());
    std::fs::write(dir.path().join("nested/journal.db"), format!("x{value}x")).unwrap();
    let leaked = std::panic::catch_unwind(|| sentinel.assert_absent_in_dir(dir.path()));
    assert!(leaked.is_err());
}

#[tokio::test]
async fn captured_requests_expose_sentinels_for_checks() {
    let fake = FakeAnthropic::start().await;
    let sentinel = Sentinel::new();
    fake.push(anthropic::text("m", "ok"));
    let client = client();
    let response = send(
        &client,
        client
            .post(format!("{}/v1/messages", fake.base_url()))
            .header("authorization", format!("Bearer {}", sentinel.as_str()))
            .body("{}"),
    )
    .await
    .unwrap();
    body_text(response).await.unwrap();
    let request = &fake.requests()[0];
    assert!(sentinel.find_in(request.text().as_bytes()).is_some());
    let leaked = std::panic::catch_unwind(|| sentinel.assert_absent("request", request.text()));
    assert!(leaked.is_err());
}
