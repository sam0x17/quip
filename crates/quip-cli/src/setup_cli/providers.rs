//! `quip setup`'s external models step (EP §8.3). After the local engine
//! steps it lists Claude and Codex as a chat started here would find them
//! under `auto`, and in a terminal asks whether to show each one's models.
//!
//! Yes keeps `auto` or `on`, and turns `off` into `auto`; no turns `auto` or
//! `on` into `off`. Setup writes `enabled` only when the answer changes what
//! the saved setting does, never asks for a credential, and prints labels
//! only: variable names, settings layers and hosts.

use quip_runtime::{
    providers::{
        ClaudeReport, ClaudeVerdict, CodexReport, CodexVerdict, EnvView, ProcessSpawner,
        codex_credential, credential_label,
    },
    settings::{ProviderEnabled, ProvidersSettings},
};
use quip_types::ExternalProviderId;

/// The reasons an explicit login cross-check narrows (EP §4.7, §4.3.4).
const CLAUDE_NO_USABLE_CREDENTIAL: &str = "claude.no_usable_credential";
const CODEX_NEEDS_CODEX_LOGIN: &str = "codex.needs_codex_login";
const CODEX_PIPE_DAEMON_NOT_RUNNING: &str = "codex.pipe_daemon_not_running";
use std::{
    io::{self, BufRead, Write},
    path::Path,
};

/// One provider as `auto` would find it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Found {
    provider: ExternalProviderId,
    /// `Claude: ready, Bearer token (ANTHROPIC_AUTH_TOKEN, user settings
    /// env) via llm-gateway.example.com`.
    line: String,
    /// Why Quip can't use a configuration it found, or the Claude-session
    /// transport's one-time notice.
    guidance: Option<String>,
}

/// Resolves both providers for `env` in `cwd` under `auto`. Nothing runs
/// except `claude auth status --json` when an Anthropic profile on disk
/// needs Claude Code's answer, as a chat's resolution asks it, and, when
/// Quip found no credential Claude or Codex would let it use, `claude auth
/// status --json` or `codex login status`, whose answer narrows the reason
/// as `quip provider check` narrows it: a claude.ai or ChatGPT login is
/// named as such rather than as no credential, and a claude.ai login the
/// Claude-session transport serves is ready through it, unless its gate
/// would refuse every request: `claude --version` runs for such a login,
/// and the calibration records under `session_state` are read.
pub(super) fn survey(
    env: &EnvView,
    cwd: &Path,
    saved: &ProvidersSettings,
    session_state: &Path,
) -> [Found; 2] {
    let mut auto = saved.clone();
    auto.claude.enabled = ProviderEnabled::Auto;
    auto.codex.enabled = ProviderEnabled::Auto;
    let spawner = ProcessSpawner::new(std::env::temp_dir()).allow_explicit_queries();
    let mut claude = ClaudeReport::resolve(env.clone(), cwd, &auto, &spawner);
    if claude.code == Some(CLAUDE_NO_USABLE_CREDENTIAL) {
        claude.check_login(&spawner);
    }
    claude.set_session_state(session_state.to_owned());
    if claude.session_serves() {
        let cli = claude.cli(&spawner);
        claude.gate_session(cli.as_ref());
    }
    let mut codex = CodexReport::resolve_without_catalog(env.clone(), cwd, &auto);
    if codex.code == Some(CODEX_NEEDS_CODEX_LOGIN) {
        codex.check_login(&spawner);
    }
    let claude = match (claude.verdict, &claude.endpoint) {
        // A login only Claude Code can use, through the Claude-session
        // transport (CT §3.1), with the one-time notice's text, so the
        // terms consideration comes before the question.
        (ClaudeVerdict::Ready, _) if claude.session_serves() => {
            let session = claude.session.as_ref();
            Found {
                provider: ExternalProviderId::Claude,
                line: format!(
                    "Claude: ready, {} via Claude session",
                    session.map_or("", |session| session.kind.label())
                ),
                guidance: session.and_then(|session| session.notice.clone()),
            }
        }
        (ClaudeVerdict::Ready, Some(endpoint)) => Found {
            provider: ExternalProviderId::Claude,
            line: format!(
                "Claude: ready, {} via {}",
                credential_label(&claude.credentials),
                endpoint.host
            ),
            guidance: None,
        },
        (ClaudeVerdict::Unsupported | ClaudeVerdict::Refused, _) => unusable(
            ExternalProviderId::Claude,
            claude.code,
            claude.guidance.clone(),
        ),
        _ => not_configured(ExternalProviderId::Claude, claude.code),
    };
    let piped = codex.pipe.as_ref().and_then(|pipe| pipe.login.clone());
    let codex = match (codex.verdict, &codex.endpoint) {
        // Codex's own login, through the Codex pipe (CP §3.1).
        (CodexVerdict::Ready, _) if piped.is_some() => Found {
            provider: ExternalProviderId::Codex,
            line: format!("Codex: ready, {} via Codex pipe", piped.unwrap_or_default()),
            guidance: None,
        },
        (CodexVerdict::Ready, Some(endpoint)) => Found {
            provider: ExternalProviderId::Codex,
            line: format!(
                "Codex: ready, {} via {}",
                codex_credential(&codex),
                endpoint.host
            ),
            guidance: None,
        },
        (CodexVerdict::Unsupported | CodexVerdict::Refused, _) => unusable(
            ExternalProviderId::Codex,
            codex.code,
            codex.guidance.clone(),
        ),
        // The login the pipe would use, waiting on Codex's daemon.
        (CodexVerdict::NotConfigured, _) if codex.code == Some(CODEX_PIPE_DAEMON_NOT_RUNNING) => {
            Found {
                guidance: codex.guidance.clone(),
                ..not_configured(ExternalProviderId::Codex, codex.code)
            }
        }
        _ => not_configured(ExternalProviderId::Codex, codex.code),
    };
    [claude, codex]
}

fn not_configured(provider: ExternalProviderId, code: Option<&str>) -> Found {
    Found {
        provider,
        line: format!(
            "{}: not configured ({})",
            provider.label(),
            code.unwrap_or(provider.key())
        ),
        guidance: None,
    }
}

fn unusable(provider: ExternalProviderId, code: Option<&str>, guidance: Option<String>) -> Found {
    Found {
        provider,
        line: format!(
            "{}: can't be used ({})",
            provider.label(),
            code.unwrap_or(provider.key())
        ),
        guidance,
    }
}

/// Text from a settings file can hold terminal escapes; print it inert.
fn inert(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                character.escape_default().collect()
            } else {
                character.to_string()
            }
        })
        .collect()
}

fn enabled(settings: &mut ProvidersSettings, provider: ExternalProviderId) -> &mut ProviderEnabled {
    match provider {
        ExternalProviderId::Claude => &mut settings.claude.enabled,
        ExternalProviderId::Codex => &mut settings.codex.enabled,
    }
}

fn label(enabled: ProviderEnabled) -> &'static str {
    match enabled {
        ProviderEnabled::Auto => "auto",
        ProviderEnabled::On => "on",
        ProviderEnabled::Off => "off",
    }
}

/// Asks until the answer is yes or no; `None` at the end of the input.
fn ask(
    question: &str,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> io::Result<Option<bool>> {
    loop {
        write!(output, "{question} [Y/n] ")?;
        output.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            writeln!(output)?;
            return Ok(None);
        }
        match answer.trim().to_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(Some(true)),
            "n" | "no" => return Ok(Some(false)),
            _ => writeln!(output, "Answer y or n.")?,
        }
    }
}

/// Prints the step and returns the `[providers]` settings to save. Without
/// `input`, there is no terminal to ask in: the settings stay as saved and
/// the step says how to show a provider that is off.
pub(super) fn step(
    found: &[Found; 2],
    saved: &ProvidersSettings,
    input: Option<&mut dyn BufRead>,
    output: &mut dyn Write,
) -> io::Result<ProvidersSettings> {
    let mut settings = saved.clone();
    writeln!(output, "External models")?;
    for provider in found {
        writeln!(output, "  {}", inert(&provider.line))?;
        if let Some(guidance) = &provider.guidance {
            writeln!(output, "    {}", inert(guidance))?;
        }
    }
    let Some(input) = input else {
        for provider in found {
            if *enabled(&mut settings, provider.provider) == ProviderEnabled::Off {
                writeln!(
                    output,
                    "  {} models are off. To show them, run `quip settings set providers.{}.enabled auto`.",
                    provider.provider.label(),
                    provider.provider.key()
                )?;
            }
        }
        return Ok(settings);
    };
    for provider in found {
        let question = format!("Show {} models in Quip?", provider.provider.label());
        let Some(show) = ask(&question, input, output)? else {
            break;
        };
        let current = enabled(&mut settings, provider.provider);
        let next = match (show, *current) {
            (true, ProviderEnabled::Off) => ProviderEnabled::Auto,
            (false, ProviderEnabled::Auto | ProviderEnabled::On) => ProviderEnabled::Off,
            (_, unchanged) => unchanged,
        };
        if next != *current {
            *current = next;
            writeln!(
                output,
                "  Setting [providers.{}] enabled = \"{}\".",
                provider.provider.key(),
                label(next)
            )?;
        }
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::settings::{Settings, SettingsStore};
    use std::{ffi::OsString, fs};

    const TOKEN: &str = "quip-sentinel-setup-token-0001";
    const SETUP_TOKEN: &str = "sk-ant-oat01-quip-sentinel-setup-0002";

    struct Home {
        _root: tempfile::TempDir,
        home: std::path::PathBuf,
        config: std::path::PathBuf,
        state: std::path::PathBuf,
    }

    impl Home {
        fn new() -> Self {
            let root = tempfile::Builder::new()
                .prefix("quip-setup-providers-")
                .tempdir_in("/tmp")
                .unwrap();
            let home = root.path().join("home");
            let config = root.path().join("config");
            let state = root.path().join("state");
            // Quip's settings storage must be private.
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            for directory in [&home, &config, &state] {
                fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
            }
            fs::create_dir_all(home.join(".claude")).unwrap();
            Self {
                _root: root,
                home,
                config,
                state,
            }
        }

        fn env(&self, extra: &[(&str, &str)]) -> EnvView {
            let mut variables = vec![
                (OsString::from("HOME"), self.home.clone().into_os_string()),
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            ];
            for (name, value) in extra {
                variables.retain(|(known, _)| known != name);
                variables.push((OsString::from(name), OsString::from(value)));
            }
            EnvView::from_vars(variables)
        }

        fn session_state(&self) -> std::path::PathBuf {
            self.state.join("claude-session")
        }

        fn claude_settings(&self, env: serde_json::Value) {
            fs::write(
                self.home.join(".claude/settings.json"),
                serde_json::json!({ "env": env }).to_string(),
            )
            .unwrap();
        }
    }

    fn run(
        found: &[Found; 2],
        saved: &ProvidersSettings,
        answers: Option<&str>,
    ) -> (ProvidersSettings, String) {
        let mut output = Vec::new();
        let mut input = answers.map(|answers| io::Cursor::new(answers.as_bytes().to_vec()));
        let settings = step(
            found,
            saved,
            input.as_mut().map(|input| input as &mut dyn BufRead),
            &mut output,
        )
        .unwrap();
        (settings, String::from_utf8(output).unwrap())
    }

    fn saved(claude: ProviderEnabled, codex: ProviderEnabled) -> ProvidersSettings {
        let mut settings = ProvidersSettings::default();
        settings.claude.enabled = claude;
        settings.codex.enabled = codex;
        settings
    }

    #[test]
    fn the_step_lists_what_auto_finds_by_label() {
        let home = Home::new();
        home.claude_settings(serde_json::json!({
            "ANTHROPIC_BASE_URL": "https://llm-gateway.example.com",
            "ANTHROPIC_AUTH_TOKEN": TOKEN,
        }));
        // Off in settings, yet the step says what auto would find.
        let found = survey(
            &home.env(&[]),
            &home.state,
            &saved(ProviderEnabled::Off, ProviderEnabled::Off),
            &home.session_state(),
        );
        assert_eq!(
            found[0].line,
            "Claude: ready, Bearer token (ANTHROPIC_AUTH_TOKEN, user settings env) via \
             llm-gateway.example.com"
        );
        assert!(
            found[1].line.starts_with("Codex: not configured (codex."),
            "{found:?}"
        );
        let (_, output) = run(
            &found,
            &saved(ProviderEnabled::Off, ProviderEnabled::Off),
            None,
        );
        assert!(!output.contains(TOKEN), "{output}");
        assert_eq!(
            output,
            format!(
                "External models\n  {}\n  {}\n  Claude models are off. To show them, run `quip \
                 settings set providers.claude.enabled auto`.\n  Codex models are off. To show \
                 them, run `quip settings set providers.codex.enabled auto`.\n",
                found[0].line, found[1].line
            )
        );
        // Nothing to say about providers that are already shown.
        let (_, output) = run(
            &found,
            &saved(ProviderEnabled::Auto, ProviderEnabled::On),
            None,
        );
        assert!(!output.contains("To show them"), "{output}");
    }

    #[test]
    fn unusable_configurations_print_their_guidance_without_the_value() {
        let home = Home::new();
        let found = survey(
            &home.env(&[("CLAUDE_CODE_OAUTH_TOKEN", SETUP_TOKEN)]),
            &home.state,
            &ProvidersSettings::default(),
            &home.session_state(),
        );
        assert!(
            found[0].line.starts_with("Claude: can't be used (claude."),
            "{found:?}"
        );
        let guidance = found[0].guidance.as_deref().expect("guidance");
        let (_, output) = run(&found, &ProvidersSettings::default(), None);
        assert!(output.contains(&format!("\n    {guidance}\n")), "{output}");
        assert!(!output.contains(SETUP_TOKEN), "{output}");
    }

    /// A HOME whose `bin` holds the fake `claude` and `codex`, logging each
    /// run to `fake-cli.log`. `None` outside a Git checkout, such as from a
    /// package, which has no shared `fixtures/`.
    fn fake_clis(home: &Home) -> Option<Vec<(&'static str, String)>> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixtures = root.join("fixtures");
        if !fixtures.join("fake-cli").exists() && !root.join(".git").exists() {
            return None;
        }
        let bin = home.home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["claude", "codex"] {
            use std::os::unix::fs::PermissionsExt;
            let program = bin.join(name);
            fs::copy(fixtures.join("fake-cli").join(name), &program).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Some(vec![
            ("PATH", format!("{}:/usr/bin:/bin", bin.display())),
            (
                "FAKE_CLI_LOG",
                home.home.join("fake-cli.log").display().to_string(),
            ),
            (
                "FAKE_CLAUDE_AUTH",
                fixtures
                    .join("claude-2.1.341/auth-status/claude-ai.json")
                    .display()
                    .to_string(),
            ),
            ("FAKE_CODEX_LOGIN", "chatgpt".into()),
        ])
    }

    #[test]
    fn a_subscription_login_is_ready_through_the_claude_session_or_named_when_it_is_off() {
        let home = Home::new();
        let codex_home = home.home.join(".codex");
        fs::create_dir_all(&codex_home).unwrap();
        fs::write(codex_home.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();
        let Some(variables) = fake_clis(&home) else {
            return;
        };
        let env: Vec<(&str, &str)> = variables
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let found = survey(
            &home.env(&env),
            &home.state,
            &ProvidersSettings::default(),
            &home.session_state(),
        );
        // The Claude-session transport serves a claude.ai login by default,
        // and setup shows its one-time notice before the question.
        assert_eq!(
            found[0].line,
            "Claude: ready, Claude subscription via Claude session"
        );
        assert!(
            found[0].guidance.as_deref().is_some_and(|text| {
                text.starts_with("Quip is using your Claude Code login (Claude subscription, ")
                    && text.contains("[providers.claude.session] enabled = \"off\"")
            }),
            "{found:?}"
        );
        // A ChatGPT login goes through the Codex pipe, which waits on
        // Codex's daemon here.
        assert_eq!(
            found[1].line,
            "Codex: not configured (codex.pipe_daemon_not_running)"
        );
        assert!(
            found[1]
                .guidance
                .as_deref()
                .is_some_and(|text| text.contains("codex app-server daemon start")),
            "{found:?}"
        );
        let log = fs::read_to_string(home.home.join("fake-cli.log")).unwrap();
        let explicit: Vec<_> = log
            .lines()
            .filter(|line| line.ends_with("auth status --json") || line.ends_with("login status"))
            .collect();
        assert_eq!(explicit.len(), 2, "{log}");

        // With the transport off, the login is named with the kill switch.
        let mut off = ProvidersSettings::default();
        off.claude.session.enabled = quip_runtime::providers::ClaudeSessionEnabled::Off;
        let found = survey(&home.env(&env), &home.state, &off, &home.session_state());
        assert_eq!(found[0].line, "Claude: can't be used (claude.subscription)");
        assert!(
            found[0].guidance.as_deref().is_some_and(|text| {
                text.starts_with("Claude Code is signed in with a Claude subscription")
                    && text.contains("The Claude-session transport, which can use your Claude Code login, is off")
            }),
            "{found:?}"
        );

        // A Claude Code too old for the transport is named as blocked, not
        // ready, with no notice of a use that won't happen.
        let mut old = env.clone();
        old.push(("FAKE_CLAUDE_VERSION", "2.1.100"));
        let found = survey(
            &home.env(&old),
            &home.state,
            &ProvidersSettings::default(),
            &home.session_state(),
        );
        assert_eq!(
            found[0].line,
            "Claude: can't be used (claude.session_version)"
        );
        assert!(
            found[0]
                .guidance
                .as_deref()
                .is_some_and(|text| text.starts_with("Claude Code 2.1.100 is older than 2.1.299")),
            "{found:?}"
        );
    }

    #[test]
    fn answers_change_enabled_only_when_they_change_what_it_does() {
        let found = [
            not_configured(ExternalProviderId::Claude, Some("claude.none")),
            not_configured(ExternalProviderId::Codex, Some("codex.home_missing")),
        ];
        // Enter accepts yes: off becomes auto; no keeps off.
        let (settings, output) = run(
            &found,
            &saved(ProviderEnabled::Off, ProviderEnabled::Off),
            Some("\nn\n"),
        );
        assert_eq!(settings.claude.enabled, ProviderEnabled::Auto);
        assert_eq!(settings.codex.enabled, ProviderEnabled::Off);
        assert!(output.ends_with(
            "Show Claude models in Quip? [Y/n]   Setting [providers.claude] enabled = \
             \"auto\".\nShow Codex models in Quip? [Y/n] "
        ));
        // Yes keeps auto and on; no turns them off.
        let (settings, output) = run(
            &found,
            &saved(ProviderEnabled::On, ProviderEnabled::Auto),
            Some("YES\nNo\n"),
        );
        assert_eq!(settings.claude.enabled, ProviderEnabled::On);
        assert_eq!(settings.codex.enabled, ProviderEnabled::Off);
        assert!(!output.contains("[providers.claude]"), "{output}");
        assert!(output.contains("Setting [providers.codex] enabled = \"off\".\n"));
        // Anything else asks again; the end of input keeps the rest.
        let (settings, output) = run(
            &found,
            &saved(ProviderEnabled::Off, ProviderEnabled::Off),
            Some("maybe\ny\n"),
        );
        assert_eq!(
            output.matches("Show Claude models in Quip? [Y/n] ").count(),
            2
        );
        assert!(output.contains("Answer y or n.\n"));
        assert_eq!(settings.claude.enabled, ProviderEnabled::Auto);
        assert_eq!(settings.codex.enabled, ProviderEnabled::Off);
        let (settings, _) = run(
            &found,
            &saved(ProviderEnabled::Auto, ProviderEnabled::Auto),
            Some(""),
        );
        assert_eq!(
            settings,
            saved(ProviderEnabled::Auto, ProviderEnabled::Auto)
        );
    }

    #[test]
    fn the_chosen_settings_save_and_load_in_a_temporary_config() {
        let home = Home::new();
        home.claude_settings(serde_json::json!({ "ANTHROPIC_API_KEY": TOKEN }));
        let store = SettingsStore::open(&home.config).unwrap();
        store.initialize(Settings::default()).unwrap();
        let loaded = store.load().unwrap().settings;
        let found = survey(
            &home.env(&[]),
            &home.state,
            &loaded.providers,
            &home.session_state(),
        );
        assert!(
            found[0].line.starts_with("Claude: ready, API key"),
            "{found:?}"
        );
        // `auto` is the default, so a yes writes nothing; a no writes the
        // kill switch.
        assert_eq!(loaded.providers.claude.enabled, ProviderEnabled::Auto);
        let (providers, _) = run(&found, &loaded.providers, Some("y\ny\n"));
        assert_eq!(providers, loaded.providers);
        let (providers, _) = run(&found, &loaded.providers, Some("n\ny\n"));
        let mut settings = loaded.clone();
        settings.providers = providers;
        let document = settings.to_toml().unwrap();
        assert!(
            document.contains("[providers.claude]\nenabled = \"off\"\n"),
            "{document}"
        );
        assert!(!document.contains("[providers.codex]"), "{document}");
        assert!(!document.contains(TOKEN));
        let store = SettingsStore::open(&home.config).unwrap();
        let current = store.load().unwrap();
        store.update(&current.stamp, settings).unwrap();
        let reloaded = store.load().unwrap().settings;
        assert_eq!(reloaded.providers.claude.enabled, ProviderEnabled::Off);
        assert_eq!(reloaded.providers.codex.enabled, ProviderEnabled::Auto);
        assert!(
            !fs::read_to_string(home.config.join("settings.toml"))
                .unwrap()
                .contains(TOKEN)
        );
    }
}
