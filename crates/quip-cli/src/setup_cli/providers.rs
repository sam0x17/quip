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
    /// Why Quip can't use a configuration it found.
    guidance: Option<String>,
}

/// Resolves both providers for `env` in `cwd` under `auto`. Nothing runs
/// except `claude auth status --json` when an Anthropic profile on disk
/// needs Claude Code's answer, as a chat's resolution asks it.
pub(super) fn survey(env: &EnvView, cwd: &Path, saved: &ProvidersSettings) -> [Found; 2] {
    let mut auto = saved.clone();
    auto.claude.enabled = ProviderEnabled::Auto;
    auto.codex.enabled = ProviderEnabled::Auto;
    let spawner = ProcessSpawner::new(std::env::temp_dir()).allow_explicit_queries();
    let claude = ClaudeReport::resolve(env.clone(), cwd, &auto, &spawner);
    let codex = CodexReport::resolve_without_catalog(env.clone(), cwd, &auto);
    let claude = match (claude.verdict, &claude.endpoint) {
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
    let codex = match (codex.verdict, &codex.endpoint) {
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
            variables.extend(
                extra
                    .iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            );
            EnvView::from_vars(variables)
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
        let found = survey(&home.env(&[]), &home.state, &loaded.providers);
        assert!(
            found[0].line.starts_with("Claude: ready, API key"),
            "{found:?}"
        );
        let (providers, _) = run(&found, &loaded.providers, Some("y\ny\n"));
        let mut settings = loaded.clone();
        settings.providers = providers;
        let document = settings.to_toml().unwrap();
        assert!(
            document.contains("[providers.claude]\nenabled = \"auto\"\n"),
            "{document}"
        );
        assert!(!document.contains(TOKEN));
        let store = SettingsStore::open(&home.config).unwrap();
        let current = store.load().unwrap();
        store.update(&current.stamp, settings).unwrap();
        let reloaded = store.load().unwrap().settings;
        assert_eq!(reloaded.providers.claude.enabled, ProviderEnabled::Auto);
        assert_eq!(reloaded.providers.codex.enabled, ProviderEnabled::Auto);
        assert!(
            !fs::read_to_string(home.config.join("settings.toml"))
                .unwrap()
                .contains(TOKEN)
        );
    }
}
