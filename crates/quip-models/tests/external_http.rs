//! The shared HTTP layer against the loopback fake: guards that send nothing,
//! credential placement and bounded error bodies (EP §5.1, §11.5).

mod support;

use quip_external_config::{
    Secret,
    claude::{
        credentials::{AuthPlan, BaseUrl, Credential, CustomHeader, Origin, TransportEnv},
        env::EnvSource,
    },
    command::CredentialValue,
};
use quip_models::{
    ErrorKind,
    external::{
        egress,
        http::{HttpClient, HttpPlan, HttpRequest, MAX_ERROR_BODY_BYTES, Sent, USER_AGENT},
    },
};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::json;
use support::{
    fake_providers::{FakeAnthropic, Scripted},
    sentinel::Sentinel,
};

fn credential(variable: &'static str, value: &str) -> Credential {
    Credential {
        value: CredentialValue::Fixed(Secret::new(value)),
        origin: Origin {
            variable,
            source: EnvSource::Shell,
        },
    }
}

fn client(base: &str, auth: AuthPlan, headers: Vec<CustomHeader>) -> HttpClient {
    HttpClient::new(HttpPlan::claude(
        BaseUrl::parse(base).unwrap(),
        auth,
        headers,
        TransportEnv::default(),
    ))
    .unwrap()
}

fn request() -> HttpRequest {
    let mut request = HttpRequest::post_json("/v1/messages", br#"{"model":"m"}"#.to_vec());
    request.headers.push((
        HeaderName::from_static("anthropic-version"),
        HeaderValue::from_static("2023-06-01"),
    ));
    request
}

#[tokio::test]
async fn an_oauth_shaped_credential_or_header_sends_nothing() {
    let fake = FakeAnthropic::start().await;
    let token = Sentinel::oauth_shaped();
    let cases = [
        AuthPlan {
            bearer: Some(credential("ANTHROPIC_AUTH_TOKEN", token.as_str())),
            api_key: None,
        },
        AuthPlan {
            bearer: None,
            api_key: Some(credential(
                "ANTHROPIC_API_KEY",
                &format!("Bearer {}", token.as_str()),
            )),
        },
    ];
    for auth in cases {
        let error = client(&fake.base_url(), auth, Vec::new())
            .send(request())
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused);
        assert_eq!(
            error.provider_code.as_deref(),
            Some("claude.oauth_shaped_token")
        );
        token.assert_absent("the refusal", &error.message);
    }
    let error = client(
        &fake.base_url(),
        AuthPlan {
            bearer: Some(credential("ANTHROPIC_AUTH_TOKEN", "gateway-token-0123")),
            api_key: None,
        },
        vec![CustomHeader {
            name: "x-forwarded-token".into(),
            value: Secret::new(token.as_str()),
        }],
    )
    .send(request())
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert!(
        fake.requests().is_empty(),
        "a refused request reaches no server"
    );
}

#[tokio::test]
async fn a_non_loopback_destination_is_refused_under_the_test_guard() {
    egress::deny_non_loopback();
    let error = client("https://api.anthropic.com", AuthPlan::default(), Vec::new())
        .send(request())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert!(error.message.contains("egress guard"), "{}", error.message);
    assert!(!error.is_transient());
}

#[tokio::test]
async fn each_credential_appears_only_in_its_own_header() {
    let fake = FakeAnthropic::start().await;
    fake.push(Scripted::json(200, json!({"ok": true})));
    let bearer = Sentinel::new();
    let key = Sentinel::new();
    let header = Sentinel::new();
    let client = client(
        &format!("{}/gateway", fake.base_url()),
        AuthPlan {
            bearer: Some(credential("ANTHROPIC_AUTH_TOKEN", bearer.as_str())),
            api_key: Some(credential("ANTHROPIC_API_KEY", key.as_str())),
        },
        vec![CustomHeader {
            name: "x-gateway-key".into(),
            value: Secret::new(header.as_str()),
        }],
    );
    let Sent::Success(response) = client.send(request()).await.unwrap() else {
        panic!("the fake answers 200");
    };
    assert_eq!(response.bytes(1024).await.unwrap(), br#"{"ok":true}"#);
    let captured = &fake.requests()[0];
    assert_eq!(captured.path(), "/gateway/v1/messages");
    assert_eq!(
        captured.header("authorization"),
        Some(format!("Bearer {}", bearer.as_str()).as_str())
    );
    assert_eq!(captured.header("x-api-key"), Some(key.as_str()));
    assert_eq!(captured.header("x-gateway-key"), Some(header.as_str()));
    assert_eq!(captured.header("user-agent"), Some(USER_AGENT));
    assert_eq!(captured.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(captured.header("content-type"), Some("application/json"));
    for (sentinel, own) in [
        (&bearer, "authorization"),
        (&key, "x-api-key"),
        (&header, "x-gateway-key"),
    ] {
        sentinel.assert_absent("the target", &captured.target);
        sentinel.assert_absent("the body", &captured.body);
        // Every sentinel starts `QUIP-SEN`, so another sentinel's header
        // holds that fragment; the whole value and its tail must not appear.
        let value = sentinel.as_str();
        let tail = &value[value.len() - 8..];
        for (name, header) in &captured.headers {
            if name != own {
                assert!(
                    !header.contains(value) && !header.contains(tail),
                    "{name} holds another header's credential"
                );
            }
        }
    }
    let debug = format!("{client:?}");
    for sentinel in [&bearer, &key, &header] {
        sentinel.assert_absent("the client's Debug", &debug);
    }
}

#[tokio::test]
async fn error_bodies_are_read_up_to_64_kib_with_their_signals() {
    let fake = FakeAnthropic::start().await;
    fake.push(
        Scripted::raw(503, vec![b'x'; 100 * 1024])
            .header("retry-after", "3")
            .header("x-should-retry", "true")
            .header("request-id", "req_abc"),
    );
    let client = client(&fake.base_url(), AuthPlan::default(), Vec::new());
    let Sent::Failure(failure) = client.send(request()).await.unwrap() else {
        panic!("the fake answers 503");
    };
    assert_eq!(failure.status, 503);
    assert_eq!(failure.body.len(), MAX_ERROR_BODY_BYTES);
    assert_eq!(failure.signals.retry_after_ms, Some(3_000));
    assert_eq!(failure.signals.should_retry, Some(true));
    assert_eq!(failure.signals.request_id.as_deref(), Some("req_abc"));
    assert!(!failure.signals.subscription);
}

#[tokio::test]
async fn an_error_response_never_debug_prints_its_body() {
    let fake = FakeAnthropic::start().await;
    let echoed = Sentinel::new();
    fake.push(Scripted::json(
        401,
        json!({"type": "error", "error": {"type": "authentication_error",
            "message": format!("invalid x-api-key {}", echoed.as_str())}}),
    ));
    let client = client(&fake.base_url(), AuthPlan::default(), Vec::new());
    let sent = client.send(request()).await.unwrap();
    let debug = format!("{sent:?}");
    echoed.assert_absent("the Debug of Sent", &debug);
    let Sent::Failure(failure) = sent else {
        panic!("the fake answers 401");
    };
    assert!(
        debug.contains(&format!("body_bytes: {}", failure.body.len())),
        "{debug}"
    );
    echoed.assert_absent("the Debug of ErrorResponse", format!("{failure:?}"));
}

/// A redirect is never followed, even between loopback URLs under the test
/// guard: it would carry the credential and custom headers to the host it
/// names. The 302 is the answer.
#[tokio::test]
async fn a_redirect_is_returned_and_never_followed() {
    let fake = FakeAnthropic::start().await;
    let key = Sentinel::new();
    fake.push(Scripted::raw(302, "").header("location", &format!("{}/elsewhere", fake.base_url())));
    fake.push(Scripted::json(200, json!({"followed": true})));
    let client = client(
        &fake.base_url(),
        AuthPlan {
            bearer: None,
            api_key: Some(credential("ANTHROPIC_API_KEY", key.as_str())),
        },
        Vec::new(),
    );
    let Sent::Failure(failure) = client.send(request()).await.unwrap() else {
        panic!("the redirect is the answer");
    };
    assert_eq!(failure.status, 302);
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path(), "/v1/messages");
    assert_eq!(fake.remaining(), 1);
}

/// A SOCKS `ALL_PROXY`, common for SSH tunnels, refuses the client with a
/// message naming the variable, as Claude Code refuses to send through it,
/// instead of a connect failure that model-retry would keep retrying.
#[tokio::test]
async fn a_socks_proxy_refuses_the_client_and_sends_nothing() {
    let fake = FakeAnthropic::start().await;
    let tunnel = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    tunnel.set_nonblocking(true).unwrap();
    let error = HttpClient::new(HttpPlan::claude(
        BaseUrl::parse(&fake.base_url()).unwrap(),
        AuthPlan::default(),
        Vec::new(),
        TransportEnv {
            values: vec![(
                "all_proxy",
                Secret::new(&format!("socks5://{}", tunnel.local_addr().unwrap())),
                EnvSource::Shell,
            )],
        },
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(!error.is_transient());
    assert!(
        error
            .message
            .starts_with("all_proxy is not an http:// or https:// proxy URL"),
        "{}",
        error.message
    );
    assert!(tunnel.accept().is_err(), "the tunnel got a connection");
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn a_refused_connection_is_a_transient_connect_failure() {
    // The listener is gone, so connecting is refused.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = client(&closed, AuthPlan::default(), Vec::new())
        .send(request())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(quip_models::TransientCause::Connect));
    assert!(
        error
            .message
            .starts_with("Quip couldn't connect to 127.0.0.1")
    );
}
