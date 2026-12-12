use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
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
                value: CredentialValue::Fixed(Secret::new(value)),
                origin: origin("ANTHROPIC_AUTH_TOKEN"),
            }),
            api_key: api_key.map(|value| Credential {
                value: CredentialValue::Fixed(Secret::new(value)),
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
fn codex_pipe_keys_hash_the_home_and_the_provider() {
    let home = Path::new("/nonexistent-quip-home");
    // Python: home = sha256(b"/nonexistent-quip-home")[:16 hex], then
    // sha256(b"quip-endpoint-v1\nopenai_responses\ncodex-pipe://" + home + b"/gw").
    let key = EndpointKey::codex_pipe(home, "gw");
    assert_eq!(key.as_str(), "dd17a17eb7e6312d");
    assert_eq!(
        EndpointKey::codex_pipe(home, "openai").as_str(),
        "809f771ce2ff78ef"
    );
    assert_eq!(
        EndpointKey::codex_pipe(Path::new("/nonexistent-quip-other"), "gw").as_str(),
        "3fa69bee16e2c4db"
    );
    // A home reached through a symlink keys as its real path.
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("home");
    std::fs::create_dir(&real).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        EndpointKey::codex_pipe(&link, "gw"),
        EndpointKey::codex_pipe(&real, "gw")
    );
    assert_ne!(
        EndpointKey::codex_pipe(&real, "gw"),
        EndpointKey::new(Family::OpenAiResponses, &base("https://gw.example/v1"))
    );
}

#[test]
fn claude_session_keys_hash_the_config_dir_the_profile_and_the_host() {
    let config = Path::new("/nonexistent-quip-config");
    // Python: dir = sha256(b"/nonexistent-quip-config")[:16 hex], then
    // sha256(b"quip-endpoint-v1\nanthropic\nclaude-session://" + dir +
    // b"/user-config/default")[:16 hex].
    let key = EndpointKey::claude_session(config, "user-config", None);
    assert_eq!(key.as_str(), "84e3fcdec5012525");
    assert_eq!(
        EndpointKey::claude_session(config, "isolated", None).as_str(),
        "78313b900131c027"
    );
    assert_eq!(
        EndpointKey::claude_session(config, "user-config", Some("gateway.example")).as_str(),
        "fc14dd9fbc68b404"
    );
    // A config dir reached through a symlink keys as its real path.
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("config");
    std::fs::create_dir(&real).unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        EndpointKey::claude_session(&link, "user-config", None),
        EndpointKey::claude_session(&real, "user-config", None)
    );
    assert_ne!(
        EndpointKey::claude_session(&real, "user-config", Some("api.anthropic.com")),
        EndpointKey::new(Family::Anthropic, &base("https://api.anthropic.com"))
    );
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
        let error = plan.check_guards(&Vec::new()).unwrap_err();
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
            .check_guards(&Vec::new())
            .is_ok()
    );
}

#[test]
fn the_scrubber_knows_every_secret_the_plan_holds() {
    let plan = HttpPlan::claude(
        base("https://gw.example"),
        AuthPlan {
            bearer: Some(Credential {
                value: CredentialValue::Fixed(Secret::new("bearer-QUIP-UNIT-111111")),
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
    let scrubbed = plan.scrub(text);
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
                value: CredentialValue::Fixed(Secret::new("api-key-QUIP-UNIT-111111")),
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
    assert!(!plan.scrub("tag team-platform").contains("team-platform"));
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
    let signals = ResponseSignals::read(&headers, Family::Anthropic, false);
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
        !ResponseSignals::read(&headers, Family::Anthropic, true).subscription,
        "the first-party host sends those headers itself"
    );
    let mut odd = HeaderMap::new();
    odd.insert("request-id", HeaderValue::from_static("req with spaces"));
    odd.insert("x-should-retry", HeaderValue::from_static("maybe"));
    assert_eq!(
        ResponseSignals::read(&odd, Family::Anthropic, false),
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

/// A JWT whose payload is `claims`, with a dummy signature.
fn jwt(claims: serde_json::Value) -> String {
    let segment = |value: serde_json::Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!(
        "{}.{}.c2lnbmF0dXJl",
        segment(serde_json::json!({"alg": "RS256", "typ": "JWT"})),
        segment(claims)
    )
}

fn chatgpt_jwt() -> String {
    jwt(serde_json::json!({
        "https://api.openai.com/auth": {"chatgpt_plan_type": "plus"},
        "exp": 1,
    }))
}

fn responses_plan(
    url: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    query: &[(&str, &str)],
    chatgpt_host: Option<&str>,
) -> HttpPlan {
    HttpPlan::responses(ResponsesEndpoint {
        provider_id: "gateway".into(),
        base_url: base(url),
        bearer: bearer.map(|value| Bearer {
            value: CredentialValue::Fixed(Secret::new(value)),
            variable: "CODEX_API_KEY".into(),
            source: "CODEX_API_KEY from the environment".into(),
        }),
        headers: headers
            .iter()
            .map(|(name, value)| ProviderHeader {
                name: (*name).to_owned(),
                value: Secret::new(value),
                source: "http_headers of model_providers.gateway".into(),
            })
            .collect(),
        query: query
            .iter()
            .map(|(name, value)| ((*name).to_owned(), Secret::new(value)))
            .collect(),
        transport: TransportEnv::default(),
        chatgpt_host: chatgpt_host.map(str::to_owned),
    })
}

#[test]
fn responses_endpoint_keys_hash_their_own_family() {
    // Python: sha256(b"quip-endpoint-v1\nopenai_responses\nhttps://api.openai.com:443/v1").
    let plan = responses_plan("https://api.openai.com/v1", None, &[], &[], None);
    assert_eq!(plan.key().as_str(), "a2025cf37224f9ea");
    assert_eq!(plan.family(), Family::OpenAiResponses);
    assert!(plan.is_first_party());
    // Codex's FedRAMP endpoint is OpenAI's own too.
    assert!(responses_plan("https://gov.api.openai.com/v1", None, &[], &[], None).is_first_party());
    let plan = responses_plan(
        "http://127.0.0.1:8080/v1/",
        None,
        &[],
        &[("api-version", "2025-04-01")],
        None,
    );
    assert_eq!(plan.key().as_str(), "de8b3900f6f00ddd", "no query");
    assert!(!plan.is_first_party());
    for url in [
        "http://api.openai.com/v1",
        "https://api.openai.com:8443/v1",
        "https://api.anthropic.com/v1",
    ] {
        assert!(
            !responses_plan(url, None, &[], &[], None).is_first_party(),
            "{url}"
        );
    }
    assert!(plan_at("https://api.anthropic.com").is_first_party());
}

fn plan_at(url: &str) -> HttpPlan {
    HttpPlan::claude(
        base(url),
        AuthPlan::default(),
        Vec::new(),
        TransportEnv::default(),
    )
}

#[test]
fn the_chatgpt_backend_is_refused_by_host() {
    for (url, extra) in [
        ("https://chatgpt.com/backend-api/codex", None),
        ("https://CHATGPT.com./backend-api", None),
        ("https://ab.chatgpt.com/backend-api/codex", None),
        ("https://chat.openai.com/backend-api", None),
        ("https://chatgpt-staging.com/backend-api/codex", None),
        ("https://api.chatgpt-staging.com/backend-api/codex", None),
        ("https://backend.example/codex", Some("Backend.Example.")),
    ] {
        let plan = responses_plan(url, Some("sk-test-0123456789"), &[], &[], extra);
        let error = plan.check_guards(&Vec::new()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused, "{url}");
        assert_eq!(
            error.provider_code.as_deref(),
            Some("codex.chatgpt_backend")
        );
        assert!(!error.is_transient());
        assert!(
            error
                .message
                .starts_with("The Codex provider gateway points at the ChatGPT backend ("),
            "{}",
            error.message
        );
    }
    // A gateway on another host, even on a `backend-api` path, is the direct
    // path (EP §4.1.7, revision 4).
    for url in [
        "https://api.openai.com/v1",
        "https://notchatgpt.com/v1",
        "https://chatgpt.com.example/v1",
        "http://127.0.0.1:2455/backend-api/codex",
        "https://chat.openai.com.example/v1",
        "https://notchatgpt-staging.com/v1",
    ] {
        assert!(
            responses_plan(url, Some("sk-test-0123456789"), &[], &[], None)
                .check_guards(&Vec::new())
                .is_ok(),
            "{url}"
        );
    }
}

#[test]
fn a_chatgpt_access_token_is_refused_in_any_header_or_query_value() {
    let token = chatgpt_jwt();
    let bearer_token = format!("Bearer {token}");
    let url = "https://gw.example/v1";
    for (plan, source) in [
        (
            responses_plan(url, Some(&token), &[], &[], None),
            "CODEX_API_KEY from the environment",
        ),
        (
            responses_plan(
                url,
                Some("sk-test-0123456789"),
                &[("x-upstream", &bearer_token)],
                &[],
                None,
            ),
            "http_headers of model_providers.gateway (x-upstream)",
        ),
        (
            responses_plan(url, None, &[], &[("token", &token)], None),
            "query_params (token)",
        ),
    ] {
        let error = plan.check_guards(&Vec::new()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused);
        assert_eq!(error.provider_code.as_deref(), Some("codex.chatgpt_token"));
        assert_eq!(
            error.message,
            format!(
                "The credential from {source} is a ChatGPT login token, which only Codex may \
                 use. Use an OpenAI API key instead."
            )
        );
    }
    // A JWT without the claim, or a dotted value that isn't one, is sent.
    let other = jwt(serde_json::json!({"sub": "user", "aud": "gateway"}));
    for value in [
        other.as_str(),
        "a.b.c",
        "eyJhbGciOiJub25lIn0.bm90IGpzb24.",
        "sk-proj-0123456789",
        "not.a.jwt.at.all",
    ] {
        assert!(
            responses_plan(url, Some(value), &[("x-key", value)], &[("k", value)], None)
                .check_guards(&Vec::new())
                .is_ok(),
            "{value}"
        );
    }
    // The token shape is a Codex guard: a Claude plan doesn't apply it.
    assert!(
        plan(Some(&token), None, &[])
            .check_guards(&Vec::new())
            .is_ok()
    );
}

#[test]
fn a_responses_plan_scrubs_and_redacts_its_query_and_headers() {
    let plan = responses_plan(
        "https://gw.example/v1",
        Some("bearer-QUIP-UNIT-111111"),
        &[
            ("x-gateway-key", "header-QUIP-UNIT-222222"),
            ("x-route", "codex"),
        ],
        &[
            ("api-key", "query-QUIP-UNIT-333333"),
            ("api-version", "2025-04-01"),
        ],
        None,
    );
    let scrubbed =
        plan.scrub("bearer-QUIP-UNIT-111111 header-QUIP-UNIT-222222 query-QUIP-UNIT-333333");
    assert!(!scrubbed.contains("QUIP-UNIT"), "{scrubbed}");
    let debug = format!("{plan:?}");
    assert!(!debug.contains("QUIP-UNIT"), "{debug}");
    assert!(debug.contains("api-key") && debug.contains("x-gateway-key"));
    assert_eq!(
        plan.credential_label().as_deref(),
        Some("the Bearer token from CODEX_API_KEY from the environment")
    );
    let credentials = plan.redaction_credentials();
    assert_eq!(
        credentials.names().collect::<Vec<_>>(),
        [
            "CODEX_API_KEY",
            "http_headers of model_providers.gateway",
            "query_params"
        ]
    );
    // The query parameters follow the request's own, encoded.
    let url = plan.url("/responses", Some("beta=true")).unwrap();
    assert_eq!(url.path(), "/v1/responses");
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("beta".to_owned(), "true".to_owned()),
            ("api-key".to_owned(), "query-QUIP-UNIT-333333".to_owned()),
            ("api-version".to_owned(), "2025-04-01".to_owned()),
        ]
    );
    let encoded = responses_plan(
        "https://gw.example/v1",
        None,
        &[],
        &[("key", "a b&c=d")],
        None,
    )
    .url("/responses", None)
    .unwrap();
    assert_eq!(encoded.query(), Some("key=a+b%26c%3Dd"));
}

/// A gateway's 400 or 404 body can echo the request URL, where a query
/// value is form-encoded: that form is a secret too.
#[test]
fn an_encoded_query_value_is_scrubbed_and_redacted_like_the_raw_one() {
    let raw = "Zx9+Qw/Lm3=Pt7Rv8Sx QUIP";
    let plan = responses_plan(
        "https://gw.example/v1",
        None,
        &[],
        &[("deployment-auth", raw), ("api-version", "2025-04-01")],
        None,
    );
    let url = plan.url("/responses", None).unwrap();
    let encoded = url
        .query()
        .unwrap()
        .split('&')
        .find_map(|pair| pair.strip_prefix("deployment-auth="))
        .unwrap()
        .to_owned();
    assert_eq!(encoded, "Zx9%2BQw%2FLm3%3DPt7Rv8Sx+QUIP");
    let echoed = format!(
        "No deployment at https://gw.example/v1/responses?{}",
        url.query().unwrap()
    );
    for text in [
        echoed.clone(),
        format!("for value {encoded}"),
        format!("for value {raw}"),
    ] {
        let scrubbed = plan.scrub(&text);
        assert!(!scrubbed.contains("Zx9"), "{scrubbed}");
        assert!(!scrubbed.contains("Pt7Rv8Sx"), "{scrubbed}");
    }
    // Every query value is a secret in error text.
    assert_eq!(
        plan.scrub(&echoed),
        "No deployment at https://gw.example/v1/responses?deployment-auth=<redacted>\
         &api-version=<redacted>"
    );
    let secrets = quip_secrets::KnownSecrets::with_credentials(
        std::iter::empty::<(&str, &str)>(),
        &plan.redaction_credentials(),
    );
    assert_eq!(
        secrets.redact_values(&format!("raw {raw} encoded {encoded} version 2025-04-01")),
        "raw <redacted:query_params> encoded <redacted:query_params> version 2025-04-01"
    );
    // A value the encoding leaves alone is held once.
    assert_eq!(form_encoded("query-QUIP-UNIT-333333"), None);
    assert_eq!(form_encoded("a b&c=d").as_deref(), Some("a+b%26c%3Dd"));
}

#[test]
fn codex_subscription_headers_signal_only_from_another_host() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-primary-used-percent",
        HeaderValue::from_static("12"),
    );
    headers.insert("x-request-id", HeaderValue::from_static("req_abc123"));
    let signals = ResponseSignals::read(&headers, Family::OpenAiResponses, false);
    assert!(signals.subscription);
    assert_eq!(signals.request_id.as_deref(), Some("req_abc123"));
    assert!(!ResponseSignals::read(&headers, Family::OpenAiResponses, true).subscription);
    assert!(
        !ResponseSignals::read(&headers, Family::Anthropic, false).subscription,
        "Codex's headers are not Claude's signal"
    );
    let mut secondary = HeaderMap::new();
    secondary.insert("x-codex-secondary-reset-at", HeaderValue::from_static("1"));
    assert!(ResponseSignals::read(&secondary, Family::OpenAiResponses, false).subscription);
    let mut claude = HeaderMap::new();
    claude.insert(
        "anthropic-ratelimit-unified-status",
        HeaderValue::from_static("allowed"),
    );
    assert!(!ResponseSignals::read(&claude, Family::OpenAiResponses, false).subscription);
}
