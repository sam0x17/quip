//! `quip provider list|show|check codex`, doctor's Codex lines and the
//! Codex rows of `--list-models` (EP §6.8, §8.2), with a temporary HOME
//! whose `~/.codex` is synthetic, the fake `codex` on `PATH` and
//! FakeResponses on loopback. No test reads the real `CODEX_HOME`, and
//! credentials are sentinels no output may hold.

use super::fake_providers::{FakeResponses, Scripted};
use super::providers::{Providers, stdout};
use quip_runtime::settings::{
    ClaudeProviderSettings, CodexProviderSettings, ProviderEnabled, ProvidersSettings,
};
use serde_json::{Value, json};
use std::process::Output;

const BEARER: &str = "quip-sentinel-codex-bearer-0001";
const API_KEY: &str = "quip-sentinel-codex-key-0002";
const MASKED: &str = "quip-sentinel-masked-0004";
/// A synthetic ChatGPT access token: a JWT whose payload carries the
/// `https://api.openai.com/auth` claim, with a sentinel account id.
const JWT: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.\
    eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoicXVpcC1zZW50aW5lbC1jb2RleC1qd3QtMDAwMyJ9fQ.\
    c2lnbmF0dXJl";

/// No Codex sentinel in stdout or stderr.
fn assert_clean(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        for secret in [BEARER, API_KEY, MASKED, JWT, "quip-sentinel-codex-jwt"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

/// A catalog shaped like Codex 0.175's: one drivable model and one that
/// uses the code-mode tool format.
fn catalog() -> Value {
    let level = |effort: &str| json!({"effort": effort, "description": format!("{effort} effort")});
    json!({"models": [
        {
            "slug": "gpt-5.5", "display_name": "GPT-5.5", "context_window": 272_000,
            "max_context_window": 272_000, "effective_context_window_percent": 95,
            "visibility": "list", "priority": 2, "supported_in_api": true,
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [level("low"), level("medium"), level("high")],
            "input_modalities": ["text", "image"],
        },
        {
            "slug": "gpt-lite", "display_name": "GPT Lite", "context_window": 128_000,
            "visibility": "list", "priority": 1, "supported_in_api": true,
            "supported_reasoning_levels": [level("low")],
            "use_responses_lite": true, "tool_mode": "code_mode_only",
        },
    ]})
}

/// Claude off, Codex `enabled` with `untested_models`, the fake `codex` on
/// `PATH`, and a synthetic `~/.codex` in the temporary HOME.
fn codex_fixture(enabled: ProviderEnabled, untested: bool) -> Providers {
    let fixture = Providers::new(ProviderEnabled::Off);
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            ..ClaudeProviderSettings::default()
        },
        codex: CodexProviderSettings {
            enabled,
            untested_models: untested,
            ..CodexProviderSettings::default()
        },
    });
    fixture.install("codex");
    std::fs::create_dir_all(fixture.home.join(".codex")).unwrap();
    fixture
}

/// `~/.codex/config.toml`: the catalog, `gpt-5.5`, and `body` after it.
fn config(fixture: &Providers, body: &str) {
    let catalog_path = fixture.home.join(".codex/catalog.json");
    std::fs::write(&catalog_path, catalog().to_string()).unwrap();
    std::fs::write(
        fixture.home.join(".codex/config.toml"),
        format!(
            "model_catalog_json = {:?}\nmodel = \"gpt-5.5\"\n{body}",
            catalog_path.to_str().unwrap()
        ),
    )
    .unwrap();
}

/// A bearer gateway as a codex-lb style block configures one: OpenAI's
/// name, a `/backend-api/codex` path on its own host, and
/// `experimental_bearer_token`.
fn gateway(fixture: &Providers, base: &str) {
    config(
        fixture,
        &format!(
            "model_provider = \"gateway\"\n\n[model_providers.gateway]\nname = \"OpenAI\"\n\
             base_url = {base:?}\nwire_api = \"responses\"\nrequires_openai_auth = true\n\
             experimental_bearer_token = {BEARER:?}\n"
        ),
    );
}

/// `FAKE_CLI_LOG` in the project directory, and a reader for it.
fn cli_log(fixture: &Providers) -> (String, impl Fn() -> String) {
    let log = fixture.project.join("fake-cli.log");
    let text = log.to_str().unwrap().to_owned();
    (text, move || {
        std::fs::read_to_string(&log).unwrap_or_default()
    })
}

fn field<'a>(value: &'a Value, name: &str) -> &'a Value {
    &value[name]
}

#[test]
fn provider_show_list_and_check_reach_a_bearer_gateway_directly_by_labels() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeResponses::start());
    let fixture = codex_fixture(ProviderEnabled::Auto, false);
    // A `/backend-api/codex` path on a gateway's own host is direct: only
    // the ChatGPT hosts are refused.
    let base = format!("{}/backend-api/codex", fake.origin());
    gateway(&fixture, &base);
    let (log, invocations) = cli_log(&fixture);
    let env = [("FAKE_CLI_LOG", log.as_str())];

    let show = fixture.run(&["provider", "show", "codex"], &env);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    assert_clean(&show);
    let text = stdout(&show);
    let source = "model_providers.gateway in ~/.codex/config.toml";
    for line in [
        "Codex (Codex 0.175.0)\n  status      ready\n  enabled     auto\n  home        ~/.codex\n"
            .to_owned(),
        "  provider    gateway  (model_provider in ~/.codex/config.toml)\n".to_owned(),
        format!("  endpoint    {base}  (base_url of {source})\n"),
        format!("  credential  Bearer token  (experimental_bearer_token of {source})\n"),
        "  transport   direct\n  default     gpt-5.5  (model in ~/.codex/config.toml)\n".to_owned(),
        "  billing     unknown (custom endpoint)\n  catalog     model_catalog_json\n".to_owned(),
        "  models      gpt-5.5   272K api  258K default  128K out  low medium* high  images\n"
            .to_owned(),
        "  not yet     gpt-lite  (codex.model_not_drivable: requires the Codex pipe)\n".to_owned(),
    ] {
        assert!(text.contains(&line), "{line}\n{text}");
    }
    assert!(
        !invocations().contains("login status"),
        "show is not explicit"
    );

    let json = fixture.run(&["provider", "show", "codex", "--json"], &env);
    assert_clean(&json);
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["verdict"], "ready");
    assert_eq!(value["endpoint"], "127.0.0.1");
    assert_eq!(
        value["credential"]["slots"],
        json!([{
            "header": "authorization",
            "source": "experimental_bearer_token",
            "layer": "~/.codex/config.toml",
        }])
    );
    assert_eq!(value["billing"], "unknown");
    assert_eq!(value["default_model"], "codex/gpt-5.5");
    assert_eq!(value["not_drivable"], json!(["gpt-lite"]));
    let model = &value["models"][0];
    assert_eq!(field(model, "wire_model"), "gpt-5.5");
    assert_eq!(field(model, "api_window"), 272_000);
    assert_eq!(
        field(model, "context_choices"),
        &json!([65_536, 131_072, 258_400])
    );
    // gpt-5.5's 258,400 window less 32,300 of output space.
    assert_eq!(field(model, "compaction_trigger"), 226_100);
    assert_eq!(field(model, "max_output_tokens"), 128_000);
    assert_eq!(field(model, "default_effort"), "medium");
    assert_eq!(field(model, "image_tier"), "openai");
    assert_eq!(value["models"].as_array().unwrap().len(), 1);

    let list = fixture.run(&["provider", "list"], &env);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    assert_clean(&list);
    assert_eq!(
        stdout(&list),
        "provider  enabled  status    detail\n\
         claude    off      disabled  off in settings ([providers.claude] enabled)\n\
         codex     auto     ready     Bearer token (experimental_bearer_token, ~/.codex/config.toml) via 127.0.0.1\n"
    );
    let list = fixture.run(&["provider", "list", "--json"], &env);
    let value: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(value["providers"][1]["status"], "ready");
    assert_eq!(value["providers"][1]["credential"], "bearer");
    assert!(fake.requests().is_empty(), "show and list send nothing");

    fake.push(Scripted::json(200, json!({ "data": [] })));
    let check = fixture.run(&["provider", "check", "codex"], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    assert_clean(&check);
    assert_eq!(
        stdout(&check),
        format!(
            "[ok] providers.codex.cli  Codex 0.175.0 on PATH\n\
             [ok] providers.codex.credential  experimental_bearer_token of {source} -> 127.0.0.1\n\
             [ok] providers.codex.login  codex login status reports Not logged in\n\
             [ok] providers.codex.transport  direct to the provider's endpoint\n\
             [ok] providers.codex.reachable  GET /models 200\n\
             [notice] providers.codex.config  codex.pipe_daemon_not_running. Start the Codex \
             daemon for this home with `codex app-server daemon start`.\n"
        )
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path(), "/backend-api/codex/models");
    assert!(
        requests[0].header("authorization") == Some(&*format!("Bearer {BEARER}")),
        "the gateway gets its bearer"
    );
    // Static queries ran in a temporary home; only the explicit login row
    // ran with the user's.
    let lines = invocations();
    assert!(
        lines
            .lines()
            .filter(|line| line.ends_with("--version"))
            .all(|line| line.contains("CODEX_HOME=/tmp/quip-cli-home-")),
        "{lines}"
    );
    assert_eq!(lines.matches("login status").count(), 1, "{lines}");

    // Unnamed, an off Claude is a notice and Codex decides.
    fake.push(Scripted::json(401, json!({"error": {"message": "no"}})));
    let rejected = fixture.run(&["provider", "check"], &env);
    assert_eq!(rejected.status.code(), Some(9), "{rejected:?}");
    let text = stdout(&rejected);
    assert!(
        text.starts_with("[notice] providers.claude  disabled"),
        "{text}"
    );
    assert!(
        text.contains(
            "[failed] providers.codex.reachable  GET /models 401: 127.0.0.1 rejected the Bearer token"
        ),
        "{text}"
    );

    // A gateway that doesn't answer is 8.
    gateway(&fixture, "http://127.0.0.1:9/backend-api/codex");
    let unreachable = fixture.run(&["provider", "check", "codex"], &env);
    assert_eq!(unreachable.status.code(), Some(8), "{unreachable:?}");
    assert_clean(&unreachable);
}

#[test]
fn the_chatgpt_backend_its_tokens_and_a_legacy_profile_exit_3_before_any_byte() {
    let fixture = codex_fixture(ProviderEnabled::Auto, false);
    let (log, invocations) = cli_log(&fixture);
    let env = [("FAKE_CLI_LOG", log.as_str())];
    let reason = |args: &[&str], env: &[(&str, &str)]| -> (String, String) {
        let output = fixture.run(args, env);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert_clean(&output);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        (
            value["verdict"].as_str().unwrap().to_owned(),
            value["reason"]["code"].as_str().unwrap().to_owned(),
        )
    };
    let show = ["provider", "show", "codex", "--json"];

    for base in [
        "https://chatgpt.com/backend-api/codex",
        "https://CHATGPT.com./backend-api/codex",
        "https://ab.chatgpt.com/v1",
        "https://chat.openai.com/backend-api/codex",
    ] {
        gateway(&fixture, base);
        assert_eq!(
            reason(&show, &env),
            ("refused".to_owned(), "codex.chatgpt_backend".to_owned()),
            "{base}"
        );
    }
    // The check names the guard and sends nothing: egress is denied, and
    // no reachable line follows.
    let check = fixture.run(&["provider", "check", "codex"], &env);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(text.contains("[failed] providers.codex.guard  "), "{text}");
    assert!(!text.contains("reachable"), "{text}");

    // A ChatGPT access token in a gateway's credential is refused, and its
    // value never shown.
    config(
        &fixture,
        "model_provider = \"gateway\"\n\n[model_providers.gateway]\nname = \"Gateway\"\n\
         base_url = \"https://gateway.example.test/v1\"\nenv_key = \"GATEWAY_KEY\"\n",
    );
    let jwt = [("FAKE_CLI_LOG", log.as_str()), ("GATEWAY_KEY", JWT)];
    assert_eq!(
        reason(&show, &jwt),
        ("refused".to_owned(), "codex.chatgpt_token".to_owned())
    );
    let check = fixture.run(&["provider", "check", "codex"], &jwt);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    assert_clean(&check);

    // Codex refuses a legacy top-level profile, and so does Quip.
    config(&fixture, "profile = \"work\"\n");
    assert_eq!(
        reason(&show, &env),
        ("unsupported".to_owned(), "codex.legacy_profile".to_owned())
    );
    assert!(!invocations().contains("debug models"), "{}", invocations());
}

#[test]
fn codex_login_status_narrows_the_reason_and_codex_api_key_reaches_openai_base_url() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeResponses::start());
    let fixture = codex_fixture(ProviderEnabled::Auto, false);
    // Codex's default provider, `openai`, with only the Codex login.
    config(&fixture, "");
    let (log, invocations) = cli_log(&fixture);
    let with = |login: &str| {
        vec![
            ("FAKE_CLI_LOG", log.clone()),
            ("FAKE_CODEX_LOGIN", login.to_owned()),
            ("FAKE_CODEX_MASKED_KEY", MASKED.to_owned()),
        ]
    };
    let run = |args: &[&str], env: &[(&str, String)]| {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let output = fixture.run(args, &env);
        assert_clean(&output);
        output
    };

    let show = run(&["provider", "show", "codex", "--json"], &with("chatgpt"));
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    let value: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["reason"]["code"], "codex.needs_codex_login");
    assert!(!invocations().contains("login status"), "{}", invocations());

    let check = run(&["provider", "check", "codex"], &with("chatgpt"));
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    assert!(
        text.contains(
            "[notice] providers.codex.login  codex login status narrows the reason to codex.chatgpt\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("[failed] providers.codex.credential  "),
        "{text}"
    );
    assert_eq!(invocations().matches("login status").count(), 1);

    // An API-key login: only the leading phrase survives, never the
    // masked key after it.
    let check = run(&["provider", "check", "codex"], &with("apikey"));
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    assert!(
        stdout(&check).contains("narrows the reason to codex.api_key_login"),
        "{}",
        stdout(&check)
    );
    // Doctor shows the cross-check only when it narrows the reason.
    let doctor = run(&["doctor"], &with("error"));
    assert!(
        !stdout(&doctor).contains("providers.codex.login"),
        "{}",
        stdout(&doctor)
    );

    // CODEX_API_KEY is the openai provider's credential; openai_base_url
    // moves it to the fake.
    config(
        &fixture,
        &format!("openai_base_url = \"{}\"\n", fake.base_url()),
    );
    let mut env = with("chatgpt");
    env.push(("CODEX_API_KEY", API_KEY.to_owned()));
    let show = run(&["provider", "show", "codex", "--json"], &env);
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let value: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["credential"]["slots"][0]["source"], "CODEX_API_KEY");
    assert_eq!(
        value["base_url_source"],
        "openai_base_url in ~/.codex/config.toml"
    );
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let check = run(&["provider", "check", "codex"], &env);
    assert_eq!(check.status.code(), Some(0), "{check:?}");
    // A login that disagrees with a resolved credential is only reported.
    assert!(
        stdout(&check).contains(
            "[ok] providers.codex.login  codex login status reports Logged in using ChatGPT\n"
        ),
        "{}",
        stdout(&check)
    );
    let requests = fake.requests();
    assert_eq!(requests[0].path(), "/v1/models");
    assert!(requests[0].header("authorization") == Some(&*format!("Bearer {API_KEY}")));
}

#[test]
fn provider_list_runs_no_codex_while_codex_is_off() {
    let fixture = codex_fixture(ProviderEnabled::Off, false);
    // Without model_catalog_json, reading the catalog runs `codex --version`
    // and `codex debug models --bundled`.
    std::fs::write(
        fixture.home.join(".codex/config.toml"),
        format!(
            "model_provider = \"gateway\"\n[model_providers.gateway]\nname = \"OpenAI\"\n\
             base_url = \"https://gateway.example.test/backend-api/codex\"\n\
             experimental_bearer_token = {BEARER:?}\n"
        ),
    )
    .unwrap();
    let (log, invocations) = cli_log(&fixture);
    let env = [("FAKE_CLI_LOG", log.as_str())];
    let list = fixture.run(&["provider", "list"], &env);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    assert_clean(&list);
    assert_eq!(
        stdout(&list),
        "provider  enabled  status    detail\n\
         claude    off      disabled  off in settings ([providers.claude] enabled)\n\
         codex     off      disabled  Bearer token (experimental_bearer_token, ~/.codex/config.toml) via gateway.example.test\n"
    );
    let json = fixture.run(&["provider", "list", "--json"], &env);
    assert_clean(&json);
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["providers"][1]["status"], "disabled");
    assert_eq!(value["providers"][1]["verdict"], "ready");
    assert_eq!(value["providers"][1]["endpoint"], "gateway.example.test");
    assert_eq!(invocations(), "", "no codex runs for an off provider");

    // Enabled, the list reads the catalog as a chat would.
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            ..ClaudeProviderSettings::default()
        },
        codex: CodexProviderSettings {
            enabled: ProviderEnabled::Auto,
            ..CodexProviderSettings::default()
        },
    });
    let list = fixture.run(&["provider", "list"], &env);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    let lines = invocations();
    assert!(lines.contains("--version"), "{lines}");
    assert!(lines.contains("debug models --bundled"), "{lines}");
}

#[test]
fn doctor_reports_codex_as_notices_unless_it_is_on() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeResponses::start());
    let fixture = codex_fixture(ProviderEnabled::Off, false);
    gateway(&fixture, &fake.base_url());
    let (log, invocations) = cli_log(&fixture);
    let env = [("FAKE_CLI_LOG", log.as_str())];
    let checks = |output: &Output| -> Vec<(String, String, String)> {
        assert_clean(output);
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| {
                check["name"]
                    .as_str()
                    .unwrap()
                    .starts_with("providers.codex")
            })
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
        [(
            "providers.codex".to_owned(),
            "notice".to_owned(),
            "Codex models are disabled in settings ([providers.codex] enabled = \"off\")."
                .to_owned()
        )]
    );
    assert_eq!(invocations(), "", "no codex runs for an off provider");
    assert!(fake.requests().is_empty());

    let enable = |enabled| {
        fixture.set_providers(ProvidersSettings {
            claude: ClaudeProviderSettings {
                enabled: ProviderEnabled::Off,
                ..ClaudeProviderSettings::default()
            },
            codex: CodexProviderSettings {
                enabled,
                ..CodexProviderSettings::default()
            },
        });
    };
    enable(ProviderEnabled::Auto);
    fake.push(Scripted::json(200, json!({ "data": [] })));
    let auto = checks(&fixture.run(&["doctor", "--json"], &env));
    let names: Vec<&str> = auto.iter().map(|(name, ..)| name.as_str()).collect();
    // The reported login is not shown.
    assert_eq!(
        names,
        [
            "providers.codex.cli",
            "providers.codex.credential",
            "providers.codex.reachable"
        ],
        "{auto:?}"
    );
    assert!(auto.iter().all(|(_, status, _)| status == "ok"), "{auto:?}");

    fake.push(Scripted::json(403, json!({"error": {"message": "no"}})));
    let rejected = checks(&fixture.run(&["doctor", "--json"], &env));
    assert_eq!(rejected[2].1, "notice", "{rejected:?}");

    enable(ProviderEnabled::On);
    fake.push(Scripted::json(403, json!({"error": {"message": "no"}})));
    let output = fixture.run(&["doctor", "--json"], &env);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let on = checks(&output);
    assert_eq!(on[2].0, "providers.codex.reachable");
    assert_eq!(on[2].1, "failed", "{on:?}");
}

#[test]
fn list_models_and_show_include_untested_codex_models_only_when_asked() {
    let fixture = codex_fixture(ProviderEnabled::Auto, false);
    gateway(&fixture, "https://gateway.example.test/backend-api/codex");
    let output = fixture.run(&["--list-models"], &[]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_clean(&output);
    assert_eq!(
        stdout(&output),
        "provider  model    context  max-out  thinking  images\n\
         Codex     gpt-5.5  258.4K   128K     yes       yes   \n"
    );

    let fixture_untested = codex_fixture(ProviderEnabled::Auto, true);
    gateway(
        &fixture_untested,
        "https://gateway.example.test/backend-api/codex",
    );
    let output = fixture_untested.run(&["--list-models", "gpt"], &[]);
    let text = stdout(&output);
    assert!(text.contains("Codex     gpt-lite"), "{text}");
    let show = fixture_untested.run(&["provider", "show", "codex"], &[]);
    let text = stdout(&show);
    assert!(text.contains("  untested\n"), "{text}");
    assert!(!text.contains("not yet"), "{text}");
    let json = fixture_untested.run(&["provider", "show", "codex", "--json"], &[]);
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    // Codex orders models by priority: the Lite model comes first.
    let untested: Vec<(&str, bool)> = value["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            (
                model["wire_model"].as_str().unwrap(),
                model["untested"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(untested, [("gpt-lite", true), ("gpt-5.5", false)]);

    // Off lists none of them.
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            ..ClaudeProviderSettings::default()
        },
        codex: CodexProviderSettings {
            enabled: ProviderEnabled::Off,
            ..CodexProviderSettings::default()
        },
    });
    let off = fixture.run(&["--list-models"], &[]);
    assert!(!stdout(&off).contains("Codex"), "{}", stdout(&off));
}

/// The Codex pipe's lines in `quip provider show|check|doctor codex`, with
/// a temporary HOME and Quip state and no daemon: nothing connects, the
/// socket is only looked for under the synthetic `~/.codex`.
#[test]
fn provider_show_check_and_doctor_name_the_codex_pipe_without_a_daemon() {
    use quip_runtime::settings::{CodexPipeSettings, CodexTransportSetting};
    let fixture = codex_fixture(ProviderEnabled::Auto, false);
    config(&fixture, "\n[otel]\nexporter = \"none\"\n");
    std::fs::write(fixture.home.join(".codex/AGENTS.md"), "be brief\n").unwrap();
    let forced = |enabled: bool| {
        fixture.set_providers(ProvidersSettings {
            claude: ClaudeProviderSettings {
                enabled: ProviderEnabled::Off,
                ..ClaudeProviderSettings::default()
            },
            codex: CodexProviderSettings {
                enabled: ProviderEnabled::Auto,
                transport: CodexTransportSetting::CodexPipe,
                pipe: CodexPipeSettings {
                    enabled,
                    ..CodexPipeSettings::default()
                },
                ..CodexProviderSettings::default()
            },
        });
    };
    let (log, invocations) = cli_log(&fixture);
    let env = [
        ("FAKE_CLI_LOG", log.as_str()),
        ("FAKE_CODEX_LOGIN", "chatgpt"),
    ];
    let run = |args: &[&str]| {
        let output = fixture.run(args, &env);
        assert_clean(&output);
        output
    };

    // Forced onto the pipe, with no daemon: unavailable for the daemon,
    // and the pipe's surroundings are named from files.
    forced(true);
    let show = run(&["provider", "show", "codex"]);
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    let text = stdout(&show);
    for part in [
        "not configured (codex.pipe_daemon_not_running)",
        "Codex's app-server daemon isn't running for ~/.codex.",
        "Codex pipe (unavailable)",
        "not running",
        "~/.codex/AGENTS.md  (9 bytes, sha256 ",
        "[otel] in ~/.codex/config.toml",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("be brief"), "{text}");

    let check = run(&["provider", "check", "codex"]);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    let text = stdout(&check);
    // The daemon's absence decides before the login can narrow anything.
    assert!(
        text.contains(
            "[ok] providers.codex.login  codex login status reports Logged in using ChatGPT"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "[failed] providers.codex.credential  Codex's app-server daemon isn't running"
        ),
        "{text}"
    );
    assert!(
        text.contains("[notice] providers.codex.agents  ~/.codex/AGENTS.md (9 bytes, sha256 "),
        "{text}"
    );
    assert!(text.contains("[notice] providers.codex.otel  "), "{text}");
    assert!(!text.contains("providers.codex.daemon"), "{text}");

    let doctor = run(&["provider", "doctor", "codex", "--release"]);
    assert_eq!(doctor.status.code(), Some(0), "{doctor:?}");
    let text = stdout(&doctor);
    assert!(
        text.contains(
            "[notice] providers.codex.release  nothing to release: the Codex daemon isn't running\n"
        ),
        "{text}"
    );
    assert!(text.contains("providers.codex.agents"), "{text}");
    let claude = run(&["provider", "doctor", "claude", "--release"]);
    assert_eq!(claude.status.code(), Some(2), "{claude:?}");

    // The kill switch under auto: EP's reason, with the pipe's sentence.
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            ..ClaudeProviderSettings::default()
        },
        codex: CodexProviderSettings {
            enabled: ProviderEnabled::Auto,
            pipe: CodexPipeSettings {
                enabled: false,
                ..CodexPipeSettings::default()
            },
            ..CodexProviderSettings::default()
        },
    });
    let check = run(&["provider", "check", "codex"]);
    let text = stdout(&check);
    assert!(
        text.contains("set `[providers.codex.pipe] enabled = true` to allow it."),
        "{text}"
    );
    assert!(
        text.contains("[notice] providers.codex.transport  the Codex pipe is off"),
        "{text}"
    );
    // Forced with the switch off names both settings.
    forced(false);
    let show = run(&["provider", "show", "codex", "--json"]);
    let value: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["reason"]["code"], "codex.pipe_off");
    assert_eq!(
        value["pipe"]["choice"],
        json!({"transport": "blocked", "block": "off"})
    );
    // JSON names what the text does: the pipe's choice, the daemon, the
    // AGENTS.md block and the otel layer.
    forced(true);
    let show = run(&["provider", "show", "codex", "--json"]);
    let value: Value = serde_json::from_slice(&show.stdout).unwrap();
    let pipe = &value["pipe"];
    assert_eq!(
        pipe["choice"],
        json!({"transport": "blocked", "block": "daemon_not_running"})
    );
    assert_eq!(pipe["daemon"], "not running");
    assert_eq!(pipe["login"], Value::Null);
    assert_eq!(pipe["agents_md"]["path"], "~/.codex/AGENTS.md");
    assert_eq!(pipe["agents_md"]["bytes"], 9);
    assert_eq!(
        pipe["agents_md"]["sha256_prefix"].as_str().unwrap().len(),
        12
    );
    assert_eq!(pipe["otel"], "~/.codex/config.toml");
    assert!(!String::from_utf8_lossy(&show.stdout).contains("be brief"));
    // Nothing but the explicit login check ran.
    assert!(
        invocations()
            .lines()
            .all(|line| line.contains("login status")
                || line.contains("--version")
                || line.contains("debug models")),
        "{}",
        invocations()
    );
}

/// `transport = "codex-pipe"` over a bearer gateway with no daemon: `quip
/// provider show` and `check` report what a chat gets,
/// `codex.pipe_daemon_not_running`, never the direct endpoint or its
/// credential as the route, and nothing reaches the gateway.
#[test]
fn a_forced_pipe_over_a_bearer_gateway_reports_the_missing_daemon_and_sends_nothing() {
    use quip_runtime::settings::CodexTransportSetting;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = runtime.block_on(FakeResponses::start());
    let fixture = codex_fixture(ProviderEnabled::On, false);
    gateway(&fixture, &format!("{}/v1", fake.origin()));
    fixture.set_providers(ProvidersSettings {
        claude: ClaudeProviderSettings {
            enabled: ProviderEnabled::Off,
            ..ClaudeProviderSettings::default()
        },
        codex: CodexProviderSettings {
            enabled: ProviderEnabled::On,
            transport: CodexTransportSetting::CodexPipe,
            ..CodexProviderSettings::default()
        },
    });
    let (log, _) = cli_log(&fixture);
    let env = [("FAKE_CLI_LOG", log.as_str())];

    let show = fixture.run(&["provider", "show", "codex"], &env);
    assert_eq!(show.status.code(), Some(3), "{show:?}");
    assert_clean(&show);
    let text = stdout(&show);
    for part in [
        "status      unavailable (codex.pipe_daemon_not_running)",
        "Codex's app-server daemon isn't running for ~/.codex.",
        "transport   Codex pipe (unavailable)",
        "daemon      not running",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    for absent in ["credential", "endpoint", "Bearer token", "models  "] {
        assert!(!text.contains(absent), "{absent}: {text}");
    }
    let json = fixture.run(&["provider", "show", "codex", "--json"], &env);
    assert_clean(&json);
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["reason"]["code"], "codex.pipe_daemon_not_running");
    assert_eq!(value["endpoint"], Value::Null);
    assert_eq!(value["credential"]["slots"], json!([]));

    let check = fixture.run(&["provider", "check", "codex"], &env);
    assert_eq!(check.status.code(), Some(3), "{check:?}");
    assert_clean(&check);
    let text = stdout(&check);
    assert!(
        text.contains(
            "[failed] providers.codex.credential  Codex's app-server daemon isn't running"
        ),
        "{text}"
    );
    assert!(!text.contains("providers.codex.reachable"), "{text}");
    assert!(fake.requests().is_empty(), "nothing reaches the gateway");
}
