use super::*;
use quip_external_config::claude::credentials::Credential;

const TEST_ROOT: &[u8] = include_bytes!("../../../tests/fixtures/external/tls/test-root-ca.pem");

fn base(url: &str) -> BaseUrl {
    BaseUrl::parse(url).unwrap()
}

fn origin(variable: &'static str) -> Origin {
    Origin {
        variable,
        source: EnvSource::Shell,
    }
}

fn transport(values: &[(&'static str, &str)]) -> TransportEnv {
    TransportEnv {
        values: values
            .iter()
            .map(|(name, value)| (*name, Secret::new(value), EnvSource::UserSettings))
            .collect(),
    }
}

fn plan(bearer: Option<&str>, api_key: Option<&str>, headers: &[(&str, &str)]) -> HttpPlan {
    HttpPlan::claude(
        base("http://127.0.0.1:9/gw"),
        AuthPlan {
            bearer: bearer.map(|value| Credential {
                secret: Secret::new(value),
                origin: origin("ANTHROPIC_AUTH_TOKEN"),
            }),
            api_key: api_key.map(|value| Credential {
                secret: Secret::new(value),
                origin: origin("ANTHROPIC_API_KEY"),
            }),
        },
        headers
            .iter()
            .map(|(name, value)| CustomHeader {
                name: (*name).to_owned(),
                value: Secret::new(value),
            })
            .collect(),
        TransportEnv::default(),
    )
}

#[test]
fn endpoint_keys_hash_the_family_and_the_url_with_its_port() {
    let first_party = EndpointKey::new(Family::Anthropic, &base("https://api.anthropic.com"));
    // Python: sha256(b"quip-endpoint-v1\nanthropic\nhttps://api.anthropic.com:443").
    assert_eq!(first_party.as_str(), "e8069c6c4028c33e");
    assert_eq!(
        EndpointKey::new(Family::Anthropic, &base("https://API.anthropic.com:443/")),
        first_party,
        "the default port, case and a trailing slash change nothing"
    );
    assert_eq!(
        EndpointKey::new(Family::Anthropic, &base("http://127.0.0.1:8080/gw?key=x")).as_str(),
        "b85f4d86f19694c2",
        "no query"
    );
    assert_eq!(
        EndpointKey::new(Family::OpenAiResponses, &base("https://api.anthropic.com")).as_str(),
        "8a41be415da65d22"
    );
    assert_eq!(format!("{first_party:?}"), "EndpointKey(e8069c6c4028c33e)");
}

#[test]
fn oauth_shaped_values_are_refused_in_any_secret_header() {
    let token = "sk-ant-oat01-QUIP-UNIT-0123456789";
    for (plan, source) in [
        (
            plan(Some(token), None, &[]),
            "ANTHROPIC_AUTH_TOKEN from the environment",
        ),
        (
            plan(None, Some(&format!("  {token}")), &[]),
            "ANTHROPIC_API_KEY from the environment",
        ),
        (
            plan(Some("gateway-token-0123"), None, &[("x-upstream", token)]),
            "ANTHROPIC_CUSTOM_HEADERS (x-upstream)",
        ),
    ] {
        let error = plan.check_guards().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused);
        assert_eq!(
            error.provider_code.as_deref(),
            Some("claude.oauth_shaped_token")
        );
        assert!(error.message.contains(source), "{}", error.message);
        assert!(!error.message.contains("QUIP-UNIT"), "{}", error.message);
        assert!(!error.is_transient());
    }
    assert!(
        plan(Some("gateway-token-0123"), Some("api-key-0123"), &[])
            .check_guards()
            .is_ok()
    );
}

#[test]
fn the_scrubber_knows_every_secret_the_plan_holds() {
    let plan = HttpPlan::claude(
        base("https://gw.example"),
        AuthPlan {
            bearer: Some(Credential {
                secret: Secret::new("bearer-QUIP-UNIT-111111"),
                origin: origin("ANTHROPIC_AUTH_TOKEN"),
            }),
            api_key: None,
        },
        vec![CustomHeader {
            name: "x-gateway-key".into(),
            value: Secret::new("header-QUIP-UNIT-222222"),
        }],
        transport(&[(
            "HTTPS_PROXY",
            "http://user:proxy-QUIP-UNIT-333333@proxy.example:3128",
        )]),
    )
    .with_known_secrets([Secret::new("known-QUIP-UNIT-444444")]);
    let text = "bearer-QUIP-UNIT-111111 header-QUIP-UNIT-222222 proxy-QUIP-UNIT-333333 \
                known-QUIP-UNIT-444444 Bearer abc sk-ant-api03-abcdefghijkl";
    let scrubbed = plan.scrubber().scrub(text);
    assert!(!scrubbed.contains("QUIP-UNIT"), "{scrubbed}");
    assert!(!scrubbed.contains("abcdefghijkl"), "{scrubbed}");
    let debug = format!("{plan:?}");
    assert!(!debug.contains("QUIP-UNIT"), "{debug}");
    assert!(debug.contains("x-gateway-key") && debug.contains("HTTPS_PROXY"));
    // The redactor gets the credential slot and the credential header,
    // and no value comes back out of the set.
    let credentials = plan.redaction_credentials();
    assert_eq!(
        credentials.names().collect::<Vec<_>>(),
        ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_CUSTOM_HEADERS"]
    );
    assert!(!format!("{credentials:?}").contains("QUIP-UNIT"));
}

/// A routing or tag header's value would hit ordinary words in files the
/// model reads and edits, so only the error scrubber removes it.
#[test]
fn only_credential_headers_reach_the_tool_output_redactor() {
    let plan = HttpPlan::claude(
        base("https://gw.example"),
        AuthPlan {
            bearer: None,
            api_key: Some(Credential {
                secret: Secret::new("api-key-QUIP-UNIT-111111"),
                origin: origin("ANTHROPIC_API_KEY"),
            }),
        },
        vec![
            CustomHeader {
                name: "x-portkey-provider".into(),
                value: Secret::new("anthropic"),
            },
            CustomHeader {
                name: "x-request-tag".into(),
                value: Secret::new("team-platform"),
            },
            CustomHeader {
                name: "helicone-auth".into(),
                value: Secret::new("Bearer helicone-QUIP-UNIT-222222"),
            },
        ],
        TransportEnv::default(),
    );
    let secrets = quip_secrets::KnownSecrets::with_credentials(
        std::iter::empty::<(&str, &str)>(),
        &plan.redaction_credentials(),
    );
    assert_eq!(
        secrets.redact_values(
            "provider = \"anthropic\" tag team-platform key api-key-QUIP-UNIT-111111 \
             Bearer helicone-QUIP-UNIT-222222"
        ),
        "provider = \"anthropic\" tag team-platform key <redacted:ANTHROPIC_API_KEY> \
         <redacted:ANTHROPIC_CUSTOM_HEADERS>"
    );
    // Error text still loses the routing header's value.
    assert!(
        !plan
            .scrubber()
            .scrub("tag team-platform")
            .contains("team-platform")
    );
}

#[test]
fn lower_case_proxy_variables_win_and_empty_ones_are_ignored() {
    let env = transport(&[
        ("HTTPS_PROXY", "http://upper.example:1"),
        ("https_proxy", "http://lower.example:1"),
        ("HTTP_PROXY", "http://plain.example:1"),
        ("all_proxy", ""),
        ("ALL_PROXY", "http://all.example:1"),
    ]);
    let picked: Vec<_> = proxy_variables(&env)
        .into_iter()
        .map(|(scope, name, _)| (scope, name))
        .collect();
    assert_eq!(
        picked,
        [
            (ProxyScope::Https, "https_proxy"),
            (ProxyScope::Http, "HTTP_PROXY"),
            (ProxyScope::All, "ALL_PROXY"),
        ]
    );
    assert_eq!(proxies(&env).unwrap().len(), 3);
    let bad = transport(&[("HTTPS_PROXY", "::not a url QUIP-UNIT-555555")]);
    let error = proxies(&bad).unwrap_err();
    assert_eq!(error.message, "HTTPS_PROXY is not a usable proxy URL");
}

#[test]
fn only_http_and_https_proxies_are_used() {
    for (name, value) in [
        ("ALL_PROXY", "socks5://127.0.0.1:1080"),
        (
            "all_proxy",
            "socks5h://user:QUIP-UNIT-777777@tunnel.example",
        ),
        ("HTTPS_PROXY", "socks4://proxy.example:1080"),
        ("http_proxy", "ftp://proxy.example"),
    ] {
        let error = proxies(&transport(&[(name, value)])).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest, "{name}");
        assert!(!error.is_transient(), "{name}");
        assert!(
            error
                .message
                .starts_with(&format!("{name} is not an http:// or https:// proxy URL")),
            "{}",
            error.message
        );
        assert!(!error.message.contains("QUIP-UNIT"), "{}", error.message);
    }
    for value in [
        "http://proxy.example:3128",
        "HTTPS://proxy.example",
        "proxy.example:3128",
        "localhost:3128",
    ] {
        assert_eq!(
            proxies(&transport(&[("HTTPS_PROXY", value)]))
                .unwrap()
                .len(),
            1,
            "{value}"
        );
    }
}

#[test]
fn extra_roots_come_from_pem_files_and_bad_files_say_which_variable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root.pem");
    std::fs::write(&root, TEST_ROOT).unwrap();
    let garbage = dir.path().join("garbage.pem");
    std::fs::write(&garbage, "not a certificate").unwrap();
    let root = root.to_str().unwrap();
    let garbage = garbage.to_str().unwrap();
    let both = transport(&[("SSL_CERT_FILE", root), ("NODE_EXTRA_CA_CERTS", root)]);
    assert_eq!(extra_roots(&both).unwrap().len(), 2);
    let error = extra_roots(&transport(&[("NODE_EXTRA_CA_CERTS", garbage)])).unwrap_err();
    assert_eq!(
        error.message,
        "the file NODE_EXTRA_CA_CERTS names (from the env block of user settings) holds no PEM certificate"
    );
    let missing = dir.path().join("missing.pem");
    let error =
        extra_roots(&transport(&[("SSL_CERT_FILE", missing.to_str().unwrap())])).unwrap_err();
    assert!(error.message.contains("SSL_CERT_FILE"), "{}", error.message);
    // A certificate directory skips files that aren't PEM.
    let certs = tempfile::tempdir().unwrap();
    std::fs::write(certs.path().join("a1b2c3d4.0"), TEST_ROOT).unwrap();
    std::fs::write(certs.path().join("README"), "notes").unwrap();
    let dir_env = transport(&[("SSL_CERT_DIR", certs.path().to_str().unwrap())]);
    assert_eq!(extra_roots(&dir_env).unwrap().len(), 1);
    // A client builds with them.
    assert!(
        HttpClient::new(HttpPlan::claude(
            base("https://gw.example"),
            AuthPlan::default(),
            Vec::new(),
            both
        ))
        .is_ok()
    );
}

#[test]
fn a_client_certificate_needs_its_key_and_no_passphrase() {
    let dir = tempfile::tempdir().unwrap();
    let certificate = dir.path().join("client.pem");
    std::fs::write(&certificate, TEST_ROOT).unwrap();
    let certificate = certificate.to_str().unwrap();
    assert!(client_identity(&TransportEnv::default()).unwrap().is_none());
    let alone = client_identity(&transport(&[("CLAUDE_CODE_CLIENT_CERT", certificate)]));
    assert_eq!(
        alone.unwrap_err().message,
        "CLAUDE_CODE_CLIENT_CERT and CLAUDE_CODE_CLIENT_KEY must be set together"
    );
    let encrypted = client_identity(&transport(&[
        ("CLAUDE_CODE_CLIENT_CERT", certificate),
        ("CLAUDE_CODE_CLIENT_KEY", certificate),
        ("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "QUIP-UNIT-666666"),
    ]))
    .unwrap_err();
    assert_eq!(encrypted.kind, ErrorKind::Unsupported);
    assert!(!encrypted.message.contains("QUIP-UNIT"));
    // A certificate where the key belongs is not a key.
    let keyless = client_identity(&transport(&[
        ("CLAUDE_CODE_CLIENT_CERT", certificate),
        ("CLAUDE_CODE_CLIENT_KEY", certificate),
    ]))
    .unwrap_err();
    assert_eq!(keyless.kind, ErrorKind::InvalidRequest);
}

#[test]
fn response_signals_read_only_their_headers() {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("7"));
    headers.insert("x-should-retry", HeaderValue::from_static("False"));
    headers.insert("request-id", HeaderValue::from_static("req_011CSHoE"));
    headers.insert(
        "anthropic-ratelimit-unified-status",
        HeaderValue::from_static("allowed"),
    );
    let signals = ResponseSignals::read(&headers, false);
    assert_eq!(
        signals,
        ResponseSignals {
            retry_after_ms: Some(7_000),
            should_retry: Some(false),
            request_id: Some("req_011CSHoE".into()),
            subscription: true,
        }
    );
    assert!(
        !ResponseSignals::read(&headers, true).subscription,
        "the first-party host sends those headers itself"
    );
    let mut odd = HeaderMap::new();
    odd.insert("request-id", HeaderValue::from_static("req with spaces"));
    odd.insert("x-should-retry", HeaderValue::from_static("maybe"));
    assert_eq!(
        ResponseSignals::read(&odd, false),
        ResponseSignals::default()
    );
}

#[test]
fn provider_text_is_bounded() {
    assert_eq!(bound_chars("  short  ", 500), "short");
    let long = "é".repeat(600);
    let bounded = bound_chars(&long, 500);
    assert_eq!(bounded.chars().count(), 501);
    assert!(bounded.ends_with('…'));
    assert_eq!(
        provider_code("overloaded_error").as_deref(),
        Some("overloaded_error")
    );
    assert_eq!(provider_code("two words"), None);
    assert_eq!(provider_code(&"x".repeat(65)), None);
    assert_eq!(provider_code(""), None);
}
