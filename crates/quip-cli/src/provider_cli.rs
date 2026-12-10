//! `quip provider list|show|check` (EP §6.8) and the provider lines of
//! `quip doctor` (EP §8.2).
//!
//! Without `--session`, Claude and Codex resolve in this process with the
//! invoking shell's environment and working directory, which is what a chat
//! started there sees. With `--session`, the daemon reports what that chat
//! resolved. Output holds labels only: variable and header names, settings
//! layers, paths and hosts, never a value. Text output escapes control
//! characters, since a path or a settings error can carry them.

use crate::exit::{CliExit, ExitCode};
use clap::{Subcommand, ValueEnum};
use quip_runtime::{
    RuntimeError, RuntimePaths,
    chat_setup::ModelRequest,
    providers::{
        ClaudeReport, ClaudeVerdict, CodexLoginCheck, CodexReport, CodexVerdict, EnvView,
        LoginCheck, ProcessSpawner, Reachability, Spawner,
    },
    settings::{ProviderEnabled, ProvidersSettings, SettingsError, SettingsStore},
};
use quip_types::{
    Billing, ChatModel, ClientAction, CredentialSlot, ErrorCode, ExternalProviderId,
    PiThinkingLevel, ProviderState, ProviderStatus, ServerResult, SessionId,
};
use serde_json::{Value, json};
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The reserved id prefix of Claude models.
const CLAUDE_PREFIX: &str = "claude/";
/// The reserved id prefix of Codex models.
const CODEX_PREFIX: &str = "codex/";

#[derive(Subcommand)]
pub enum ProviderAction {
    /// List the external model providers: enabled, status and credential.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show where a provider's endpoint, credential and models come from.
    Show {
        #[arg(value_enum)]
        provider: ProviderName,
        /// Resolve as a chat started in this directory would.
        #[arg(long, value_name = "DIR", conflicts_with = "session")]
        cwd: Option<PathBuf>,
        /// Show what this chat resolved, from the daemon.
        #[arg(long, value_name = "ID")]
        session: Option<SessionId>,
        #[arg(long)]
        json: bool,
    },
    /// Check that a provider's endpoint answers and accepts its credential,
    /// and compare with what its CLI reports. Without a name, a provider
    /// that is off in settings is not checked.
    Check {
        #[arg(value_enum)]
        provider: Option<ProviderName>,
        /// Resolve as a chat started in this directory would.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ProviderName {
    Claude,
    Codex,
}

impl ProviderName {
    fn id(self) -> ExternalProviderId {
        match self {
            Self::Claude => ExternalProviderId::Claude,
            Self::Codex => ExternalProviderId::Codex,
        }
    }
}

pub async fn run(paths: &RuntimePaths, action: ProviderAction) -> Result<()> {
    match action {
        ProviderAction::List { json } => list(paths, json),
        ProviderAction::Show {
            provider,
            session: Some(session),
            json,
            ..
        } => show_session(paths, provider.id(), session, json).await,
        ProviderAction::Show {
            provider: ProviderName::Claude,
            cwd,
            json,
            ..
        } => show(paths, cwd, json),
        ProviderAction::Show {
            provider: ProviderName::Codex,
            cwd,
            json,
            ..
        } => show_codex(paths, cwd, json),
        ProviderAction::Check { provider, cwd } => check(paths, cwd, provider).await,
    }
}

/// `[providers]` from the saved settings; the defaults without a settings
/// file.
pub fn saved_providers(paths: &RuntimePaths) -> std::result::Result<ProvidersSettings, CliExit> {
    match SettingsStore::open(&paths.config).and_then(|store| store.load()) {
        Ok(snapshot) => Ok(snapshot.settings.providers),
        Err(SettingsError::Missing) => Ok(ProvidersSettings::default()),
        Err(error) => Err(CliExit::new(
            ExitCode::Error,
            format!("could not read the settings: {error}"),
        )),
    }
}

/// `cwd` under the current directory, or the current directory; exit 7
/// when it is not a directory.
fn directory(cwd: Option<PathBuf>) -> std::result::Result<PathBuf, Box<dyn Error>> {
    let current = std::env::current_dir()?;
    let cwd = cwd.map_or_else(|| current.clone(), |dir| current.join(dir));
    if !cwd.is_dir() {
        return Err(CliExit::new(
            ExitCode::NotFound,
            format!("{} is not a directory", cwd.display()),
        )
        .into());
    }
    Ok(cwd)
}

/// Claude for this process's environment, in `cwd` or the current
/// directory. An Anthropic profile on disk is settled with `claude auth
/// status --json`, as the daemon settles it (EP §4.2.4 step 3).
pub fn resolve(
    settings: &ProvidersSettings,
    cwd: Option<PathBuf>,
) -> std::result::Result<ClaudeReport, Box<dyn Error>> {
    let cwd = directory(cwd)?;
    Ok(ClaudeReport::resolve(
        EnvView::from_vars(std::env::vars_os()),
        &cwd,
        settings,
        &spawner(),
    ))
}

/// Codex for this process's environment, in `cwd` or the current
/// directory. `spawner` runs `codex --version` and `codex debug models
/// --bundled` for the catalog, with fresh, empty homes.
pub fn resolve_codex(
    settings: &ProvidersSettings,
    cwd: Option<PathBuf>,
    spawner: &dyn Spawner,
) -> std::result::Result<CodexReport, Box<dyn Error>> {
    let cwd = directory(cwd)?;
    Ok(CodexReport::resolve(
        EnvView::from_vars(std::env::vars_os()),
        &cwd,
        settings,
        spawner,
    ))
}

/// [`resolve_codex`] without the catalog, so nothing runs: for `quip
/// provider list` while Codex is off.
fn resolve_codex_without_catalog(
    settings: &ProvidersSettings,
    cwd: Option<PathBuf>,
) -> std::result::Result<CodexReport, Box<dyn Error>> {
    let cwd = directory(cwd)?;
    Ok(CodexReport::resolve_without_catalog(
        EnvView::from_vars(std::env::vars_os()),
        &cwd,
        settings,
    ))
}

/// Claude as the model flags and `--list-models` see it: what a chat
/// started here would list. `None` when Claude is off or the settings can't
/// be read, which the caller reports on its own.
pub fn flags_claude(paths: &RuntimePaths) -> Option<ClaudeReport> {
    let settings = saved_providers(paths).ok()?;
    if settings.claude.enabled == ProviderEnabled::Off {
        return None;
    }
    resolve(&settings, None).ok()
}

/// `models` with the Claude rows a chat started here lists. While Claude is
/// enabled, local ids under the reserved `claude/` prefix are hidden, as the
/// daemon hides them in a chat (EP §6.1).
pub fn with_claude(mut models: Vec<ChatModel>, claude: Option<&ClaudeReport>) -> Vec<ChatModel> {
    let Some(claude) = claude.filter(|claude| claude.state() != ProviderState::Disabled) else {
        return models;
    };
    models.retain(|model| !model.id.starts_with(CLAUDE_PREFIX));
    models.extend(claude.listed_rows());
    models
}

/// Codex as the model flags and `--list-models` see it: what a chat started
/// here would list. `None` when Codex is off or the settings can't be read.
pub fn flags_codex(paths: &RuntimePaths) -> Option<CodexReport> {
    let settings = saved_providers(paths).ok()?;
    if settings.codex.enabled == ProviderEnabled::Off {
        return None;
    }
    resolve_codex(&settings, None, &ProcessSpawner::new(std::env::temp_dir())).ok()
}

/// `models` with the Codex rows a chat started here lists. While Codex is
/// enabled, local ids under the reserved `codex/` prefix are hidden (EP
/// §6.1).
pub fn with_codex(mut models: Vec<ChatModel>, codex: Option<&CodexReport>) -> Vec<ChatModel> {
    let Some(codex) = codex.filter(|codex| codex.state() != ProviderState::Disabled) else {
        return models;
    };
    models.retain(|model| !model.id.starts_with(CODEX_PREFIX));
    models.extend(codex.listed_rows());
    models
}

/// `--provider claude --model opus` and `--model claude/opus` name the model
/// Claude Code's alias resolves to (EP §6.1): `default`, `opus`,
/// `opusplan`, `sonnet`, `haiku` and `fable`, with an optional `:<level>`.
pub fn resolve_aliases(request: &ModelRequest, claude: Option<&ClaudeReport>) -> ModelRequest {
    let mut request = request.clone();
    let (Some(claude), Some(text)) = (claude, request.model.as_deref()) else {
        return request;
    };
    let (name, level) = match text.rsplit_once(':') {
        Some((name, level)) if PiThinkingLevel::parse(level).is_some() => (name, Some(level)),
        _ => (text, None),
    };
    let for_claude = request
        .provider
        .as_deref()
        .is_some_and(|provider| provider.eq_ignore_ascii_case("claude"));
    let alias = match name.get(..CLAUDE_PREFIX.len()) {
        Some(prefix) if prefix.eq_ignore_ascii_case(CLAUDE_PREFIX) => {
            claude.alias(&name[CLAUDE_PREFIX.len()..])
        }
        _ if for_claude => claude.alias(name),
        _ => None,
    };
    if let Some(id) = alias {
        request.model = Some(match level {
            Some(level) => format!("{id}:{level}"),
            None => id.to_owned(),
        });
    }
    request
}

/// A spawner for the static queries and the explicit `claude auth status`
/// and `codex login status` cross-checks.
fn spawner() -> ProcessSpawner {
    ProcessSpawner::new(std::env::temp_dir()).allow_explicit_queries()
}

fn enabled_label(enabled: ProviderEnabled) -> &'static str {
    match enabled {
        ProviderEnabled::Auto => "auto",
        ProviderEnabled::On => "on",
        ProviderEnabled::Off => "off",
    }
}

fn state_label(state: ProviderState) -> &'static str {
    match state {
        ProviderState::Ready => "ready",
        ProviderState::Unavailable => "unavailable",
        ProviderState::Disabled => "disabled",
        ProviderState::Unknown => "unknown",
    }
}

fn verdict_label(verdict: ClaudeVerdict) -> &'static str {
    match verdict {
        ClaudeVerdict::Ready => "ready",
        ClaudeVerdict::NotConfigured => "not_configured",
        ClaudeVerdict::Unsupported => "unsupported",
        ClaudeVerdict::Refused => "refused",
    }
}

fn codex_verdict_label(verdict: CodexVerdict) -> &'static str {
    match verdict {
        CodexVerdict::Ready => "ready",
        CodexVerdict::NotConfigured => "not_configured",
        CodexVerdict::Unsupported => "unsupported",
        CodexVerdict::Refused => "refused",
    }
}

/// `api_key`, `auth_token` or `both`, from the slots a request fills.
fn credential_kind(slots: &[CredentialSlot]) -> Option<&'static str> {
    let bearer = slots.iter().any(|slot| slot.header == "authorization");
    let key = slots.iter().any(|slot| slot.header == "x-api-key");
    match (bearer, key) {
        (true, true) => Some("both"),
        (true, false) => Some("auth_token"),
        (false, true) => Some("api_key"),
        (false, false) => None,
    }
}

fn credential_label(slots: &[CredentialSlot]) -> String {
    slots
        .iter()
        .map(CredentialSlot::label)
        .collect::<Vec<_>>()
        .join(" and ")
}

/// What a chat started here shows, in one phrase.
fn status_phrase(report: &ClaudeReport) -> String {
    phrase("claude", report.state(), report.enabled, report.code)
}

fn codex_phrase(report: &CodexReport) -> String {
    phrase("codex", report.state(), report.enabled, report.code)
}

fn phrase(key: &str, state: ProviderState, enabled: ProviderEnabled, code: Option<&str>) -> String {
    let code = code.unwrap_or(key);
    match state {
        ProviderState::Ready => "ready".into(),
        ProviderState::Disabled if enabled == ProviderEnabled::Off => {
            format!("off in settings ([providers.{key}] enabled)")
        }
        ProviderState::Disabled => format!("not configured ({code})"),
        ProviderState::Unavailable | ProviderState::Unknown => format!("unavailable ({code})"),
    }
}

/// `Bearer token (experimental_bearer_token, ~/.codex/config.toml)`, or
/// `no credential` for a provider that needs none.
fn codex_credential(report: &CodexReport) -> String {
    if report.credentials.is_empty() {
        "no credential".into()
    } else {
        credential_label(&report.credentials)
    }
}

fn list(paths: &RuntimePaths, json: bool) -> Result<()> {
    let settings = saved_providers(paths)?;
    let report = resolve(&settings, None)?;
    // Off hides Codex everywhere, so its catalog, which may run `codex`, is
    // not read for it.
    let codex = if settings.codex.enabled == ProviderEnabled::Off {
        resolve_codex_without_catalog(&settings, None)?
    } else {
        resolve_codex(&settings, None, &ProcessSpawner::new(std::env::temp_dir()))?
    };
    let host = report
        .endpoint
        .as_ref()
        .map(|endpoint| endpoint.host.clone());
    let codex_host = codex
        .endpoint
        .as_ref()
        .map(|endpoint| endpoint.host.clone());
    if json {
        return print_json(&json!({"providers": [
            {
                "provider": "claude",
                "enabled": enabled_label(report.enabled),
                "status": state_label(report.state()),
                "verdict": verdict_label(report.verdict),
                "code": report.code,
                "credential": credential_kind(&report.credentials),
                "endpoint": host,
            },
            {
                "provider": "codex",
                "enabled": enabled_label(codex.enabled),
                "status": state_label(codex.state()),
                "verdict": codex_verdict_label(codex.verdict),
                "code": codex.code,
                "credential": (codex.verdict == CodexVerdict::Ready)
                    .then_some(if codex.credentials.is_empty() { "none" } else { "bearer" }),
                "endpoint": codex_host,
            },
        ]}));
    }
    let codex_detail = match (&codex_host, codex.verdict) {
        (Some(host), CodexVerdict::Ready) => format!("{} via {host}", codex_credential(&codex)),
        _ => codex_phrase(&codex),
    };
    let claude_detail = match (&host, report.verdict) {
        (Some(host), ClaudeVerdict::Ready) => {
            format!("{} via {host}", credential_label(&report.credentials))
        }
        _ => status_phrase(&report),
    };
    let rows = [
        ["provider", "enabled", "status", "detail"].map(String::from),
        [
            "claude".into(),
            enabled_label(report.enabled).into(),
            state_label(report.state()).into(),
            claude_detail,
        ],
        [
            "codex".into(),
            enabled_label(codex.enabled).into(),
            state_label(codex.state()).into(),
            codex_detail,
        ],
    ];
    write_text(&table(&rows))
}

/// Columns separated by two spaces, the last unpadded. Cells are escaped
/// before they are measured.
fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let rows: Vec<[String; N]> = rows
        .iter()
        .map(|row| row.clone().map(|cell| crate::terminal_safe(&cell)))
        .collect();
    let mut widths = [0; N];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    for row in &rows {
        let mut line = String::new();
        for (index, (cell, width)) in row.iter().zip(widths).enumerate() {
            if index + 1 == N {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}  "));
            }
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

/// `1M`, `400K` and `128K`, as Claude Code's labels.
fn short(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn wire_label(id: &str) -> &str {
    id.strip_prefix(CLAUDE_PREFIX)
        .or_else(|| id.strip_prefix(CODEX_PREFIX))
        .unwrap_or(id)
}

/// One model in `quip provider show` and its `--json`.
struct ModelLine<'a> {
    row: &'a ChatModel,
    max_output_tokens: Option<u64>,
    compaction_trigger: Option<u64>,
}

impl ModelLine<'_> {
    fn json(&self) -> Value {
        let external = self.row.external.as_ref();
        let context = self.row.context.as_ref();
        json!({
            "id": self.row.id,
            "name": self.row.name,
            "wire_model": external.map(|external| &external.wire_model),
            "api_window": external.map(|external| external.api_window),
            "context_choices": context.map(|context| &context.choices),
            "context_default": context.map(|context| context.default),
            "compaction_trigger": self.compaction_trigger,
            "max_output_tokens": self.max_output_tokens,
            "output_tokens": self.row.output_tokens,
            "efforts": external.map(|external| {
                external.efforts.iter().map(|effort| effort.id.as_str()).collect::<Vec<_>>()
            }),
            "default_effort": external.and_then(|external| external.default_effort.as_deref()),
            "image_tier": external.and_then(|external| external.image_tier),
            "untested": external.is_some_and(|external| external.untested),
        })
    }

    fn cells(&self) -> [String; 6] {
        let external = self.row.external.as_ref();
        let context = self.row.context.as_ref();
        let efforts = external
            .map(|external| {
                external
                    .efforts
                    .iter()
                    .map(|effort| {
                        if external.default_effort.as_deref() == Some(effort.id.as_str()) {
                            format!("{}*", effort.id)
                        } else {
                            effort.id.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|efforts| !efforts.is_empty())
            .unwrap_or_else(|| "no effort".into());
        [
            self.row.label().to_owned(),
            format!(
                "{} api",
                short(external.map_or(self.row.context_tokens, |external| external.api_window))
            ),
            format!(
                "{} default",
                short(context.map_or(self.row.context_tokens, |context| context.default))
            ),
            format!(
                "{} out",
                short(
                    self.max_output_tokens
                        .unwrap_or(u64::from(self.row.output_tokens))
                )
            ),
            efforts,
            // An untested Codex model says so after its images cell (EP
            // §6.1, D3).
            format!(
                "{}{}",
                if self.row.images {
                    "images"
                } else {
                    "no images"
                },
                if external.is_some_and(|external| external.untested) {
                    "  untested"
                } else {
                    ""
                }
            ),
        ]
    }
}

/// The `models` lines, aligned, after a 14-column label.
fn model_lines(models: &[ModelLine<'_>]) -> String {
    if models.is_empty() {
        return "  models      none\n".into();
    }
    let rows: Vec<[String; 6]> = models
        .iter()
        .map(|model| model.cells().map(|cell| crate::terminal_safe(&cell)))
        .collect();
    let mut widths = [0; 6];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    for (index, row) in rows.iter().enumerate() {
        let lead = if index == 0 { "models" } else { "" };
        let mut line = format!("  {lead:<10}  ");
        for (column, (cell, width)) in row.iter().zip(widths).enumerate() {
            let gap = if column == 0 { "   " } else { "  " };
            if column + 1 == row.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}{gap}"));
            }
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

fn field(name: &str, value: impl std::fmt::Display) -> String {
    format!("  {name:<10}  {value}\n")
}

fn heading(cli: Option<&quip_runtime::providers::ClaudeCli>) -> String {
    match cli {
        Some(cli) => match &cli.version {
            Some(version) => format!("Claude (Claude Code {version})\n"),
            None => "Claude (Claude Code, version unknown)\n".into(),
        },
        None => "Claude (Claude Code not on PATH)\n".into(),
    }
}

fn show(paths: &RuntimePaths, cwd: Option<PathBuf>, json: bool) -> Result<()> {
    let settings = saved_providers(paths)?;
    let report = resolve(&settings, cwd)?;
    let cli = report.cli(&spawner());
    let models: Vec<ModelLine<'_>> = report
        .models
        .iter()
        .map(|model| ModelLine {
            row: &model.row,
            max_output_tokens: Some(model.max_output_tokens),
            compaction_trigger: model.compaction_trigger,
        })
        .collect();
    if json {
        print_json(&json!({
            "provider": "claude",
            "enabled": enabled_label(report.enabled),
            "status": state_label(report.state()),
            "verdict": verdict_label(report.verdict),
            "reason": report.code.map(|code| json!({
                "code": code,
                "guidance": report.guidance,
            })),
            "cli_version": cli.as_ref().and_then(|cli| cli.version.as_deref()),
            "config_dir": report.config_dir,
            "endpoint": report.endpoint.as_ref().map(|endpoint| &endpoint.host),
            "base_url": report.endpoint.as_ref().map(|endpoint| &endpoint.url),
            "base_url_source": report.endpoint.as_ref().and_then(|endpoint| {
                endpoint.source.as_ref().map(|(variable, layer)| {
                    json!({"variable": variable, "layer": layer})
                })
            }),
            "credential": {"slots": report.credentials},
            "headers": report.headers,
            "billing": report.billing,
            "default_model": report.default_model.as_ref().map(|(id, _)| id),
            "default_model_source": report.default_model.as_ref().map(|(_, source)| source),
            "models": models.iter().map(ModelLine::json).collect::<Vec<_>>(),
            "notices": report.notices.iter().map(|notice| &notice.text).collect::<Vec<_>>(),
        }))?;
    } else {
        let mut text = heading(cli.as_ref());
        text.push_str(&field("status", status_phrase(&report)));
        if let Some(guidance) = &report.guidance {
            text.push_str(&field("reason", guidance));
        }
        if report.enabled != ProviderEnabled::Off {
            text.push_str(&field("enabled", enabled_label(report.enabled)));
        }
        if let Some(dir) = &report.config_dir {
            text.push_str(&field("config", dir));
        }
        if let Some(endpoint) = &report.endpoint {
            let source = endpoint.source.as_ref().map_or_else(
                || "default".to_owned(),
                |(variable, layer)| format!("{variable}, {layer}"),
            );
            text.push_str(&field("endpoint", format!("{}  ({source})", endpoint.url)));
        }
        for (index, slot) in report.credentials.iter().enumerate() {
            let name = if index == 0 { "credential" } else { "" };
            text.push_str(&field(
                name,
                format!("{}  ({}, {})", slot.kind(), slot.source, slot.layer),
            ));
        }
        if !report.headers.is_empty() {
            text.push_str(&field(
                "headers",
                format!("{}  (ANTHROPIC_CUSTOM_HEADERS)", report.headers.join(", ")),
            ));
        }
        for notice in &report.notices {
            if notice.code == "claude.project_settings_ignored" {
                text.push_str(&field("project", &notice.text));
            }
        }
        if let Some((id, source)) = &report.default_model {
            text.push_str(&field("default", format!("{}  ({source})", wire_label(id))));
        }
        if let Some(billing) = report.billing {
            text.push_str(&field("billing", billing_label(billing)));
        }
        if report.verdict == ClaudeVerdict::Ready {
            text.push_str(&model_lines(&models));
        }
        for notice in &report.notices {
            if notice.code != "claude.project_settings_ignored" {
                text.push_str(&field("notice", &notice.text));
            }
        }
        write_text(&text)?;
    }
    // What a chat started here sees: off in settings is not ready either.
    if report.state() == ProviderState::Ready {
        Ok(())
    } else {
        Err(CliExit::new(ExitCode::Blocked, status_phrase(&report)).into())
    }
}

fn billing_label(billing: Billing) -> &'static str {
    match billing {
        Billing::Metered => "metered (Anthropic API)",
        Billing::Unknown => "unknown (custom endpoint)",
        Billing::Free => "free",
    }
}

async fn show_session(
    paths: &RuntimePaths,
    provider: ExternalProviderId,
    session_id: SessionId,
    json: bool,
) -> Result<()> {
    let mut client = crate::print::connect(paths).await?;
    let state = match client
        .request(ClientAction::GetChatModels { session_id })
        .await
    {
        Ok(ServerResult::ChatModels(state)) => state,
        Ok(_) => return Err("the daemon sent an unexpected reply".into()),
        Err(RuntimeError::Remote(error)) if error.code == ErrorCode::NotFound => {
            return Err(CliExit::new(ExitCode::NotFound, format!("no chat {session_id}")).into());
        }
        Err(error) => return Err(error.into()),
    };
    let status = state
        .providers
        .iter()
        .find(|status| status.provider_id == provider)
        .cloned()
        .unwrap_or(ProviderStatus {
            provider_id: provider,
            state: ProviderState::Disabled,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: String::new(),
        });
    let rows: Vec<&ChatModel> = state
        .models
        .iter()
        .filter(|model| {
            model
                .external
                .as_ref()
                .is_some_and(|external| external.provider_id == provider)
        })
        .collect();
    let models: Vec<ModelLine<'_>> = rows
        .iter()
        .map(|row| ModelLine {
            row,
            max_output_tokens: None,
            compaction_trigger: None,
        })
        .collect();
    let prefix = format!("{}/", provider.key());
    let current = state
        .preferences
        .model
        .as_deref()
        .filter(|id| id.starts_with(&prefix));
    if json {
        print_json(&json!({
            "provider": provider.key(),
            "session": session_id,
            "status": state_label(status.state),
            "reason": (!status.code.is_empty()).then(|| json!({
                "code": status.code,
                "guidance": status.guidance,
            })),
            "endpoint": (!status.endpoint.is_empty()).then_some(&status.endpoint),
            "credential": {"slots": status.credentials},
            "billing": rows.first().and_then(|row| row.external.as_ref()).map(|external| external.billing),
            "model": current,
            "models": models.iter().map(ModelLine::json).collect::<Vec<_>>(),
        }))?;
    } else {
        let mut text = format!("{} in chat {session_id}\n", provider.label());
        let phrase = match status.state {
            ProviderState::Unavailable | ProviderState::Disabled if !status.code.is_empty() => {
                format!("{} ({})", state_label(status.state), status.code)
            }
            state => state_label(state).to_owned(),
        };
        text.push_str(&field("status", phrase));
        if !status.guidance.is_empty() {
            text.push_str(&field("reason", &status.guidance));
        }
        if !status.endpoint.is_empty() {
            text.push_str(&field("endpoint", &status.endpoint));
        }
        for (index, slot) in status.credentials.iter().enumerate() {
            let name = if index == 0 { "credential" } else { "" };
            text.push_str(&field(
                name,
                format!("{}  ({}, {})", slot.kind(), slot.source, slot.layer),
            ));
        }
        if let Some(model) = current {
            text.push_str(&field("model", wire_label(model)));
        }
        if status.state == ProviderState::Ready {
            text.push_str(&model_lines(&models));
        }
        write_text(&text)?;
    }
    if status.state == ProviderState::Ready {
        Ok(())
    } else {
        Err(CliExit::new(
            ExitCode::Blocked,
            format!("{} is {}", provider.label(), state_label(status.state)),
        )
        .into())
    }
}

fn codex_heading(cli: Option<&quip_runtime::providers::CodexCli>) -> String {
    match cli {
        Some(cli) => match &cli.version {
            Some(version) => format!("Codex (Codex {version})\n"),
            None => "Codex (Codex, version unknown)\n".into(),
        },
        None => "Codex (Codex not on PATH)\n".into(),
    }
}

fn catalog_label(source: quip_runtime::providers::CatalogSource) -> &'static str {
    use quip_runtime::providers::CatalogSource;
    match source {
        CatalogSource::ModelCatalogJson => "model_catalog_json",
        CatalogSource::ModelsCache => "models_cache.json",
        CatalogSource::Bundled => "codex debug models --bundled",
        CatalogSource::Unavailable => "none (no catalog file and no codex on PATH)",
    }
}

fn codex_billing_label(billing: Billing) -> &'static str {
    match billing {
        Billing::Metered => "metered (OpenAI API)",
        Billing::Unknown => "unknown (custom endpoint)",
        Billing::Free => "free (local provider)",
    }
}

/// `quip provider show codex`: provenance, models and guidance (EP §6.8).
fn show_codex(paths: &RuntimePaths, cwd: Option<PathBuf>, json: bool) -> Result<()> {
    let settings = saved_providers(paths)?;
    let spawner = spawner();
    let report = resolve_codex(&settings, cwd, &spawner)?;
    let cli = report.cli(&spawner);
    let models: Vec<ModelLine<'_>> = report
        .models
        .iter()
        .map(|model| ModelLine {
            row: &model.row,
            max_output_tokens: Some(model.max_output_tokens),
            compaction_trigger: model.compaction_trigger,
        })
        .collect();
    if json {
        print_json(&json!({
            "provider": "codex",
            "enabled": enabled_label(report.enabled),
            "status": state_label(report.state()),
            "verdict": codex_verdict_label(report.verdict),
            "reason": report.code.map(|code| json!({
                "code": code,
                "guidance": report.guidance,
            })),
            "cli_version": cli.as_ref().and_then(|cli| cli.version.as_deref()),
            "codex_home": report.codex_home,
            "profile": report.profile,
            "model_provider": report.provider.as_ref().map(|provider| json!({
                "id": provider.id,
                "source": provider.source,
            })),
            "endpoint": report.endpoint.as_ref().map(|endpoint| &endpoint.host),
            "base_url": report.endpoint.as_ref().map(|endpoint| &endpoint.url),
            "base_url_source": report.endpoint.as_ref().map(|endpoint| &endpoint.source),
            "credential": {"slots": report.credentials, "source": report.credential},
            "headers": report.headers,
            "query": report.query,
            "billing": report.billing,
            "catalog": report.catalog,
            "default_model": report.default_model.as_ref().map(|(id, _)| id),
            "default_model_source": report.default_model.as_ref().map(|(_, source)| source),
            "models": models.iter().map(ModelLine::json).collect::<Vec<_>>(),
            "not_drivable": report.not_drivable,
            "notices": report.notices.iter().map(|notice| &notice.text).collect::<Vec<_>>(),
        }))?;
    } else {
        let mut text = codex_heading(cli.as_ref());
        text.push_str(&field("status", codex_phrase(&report)));
        if let Some(guidance) = &report.guidance {
            text.push_str(&field("reason", guidance));
        }
        if report.enabled != ProviderEnabled::Off {
            text.push_str(&field("enabled", enabled_label(report.enabled)));
        }
        if let Some(home) = &report.codex_home {
            text.push_str(&field("home", home));
        }
        if let Some(profile) = &report.profile {
            text.push_str(&field("profile", profile));
        }
        if let Some(provider) = &report.provider {
            text.push_str(&field(
                "provider",
                format!("{}  ({})", provider.id, provider.source),
            ));
        }
        if let Some(endpoint) = &report.endpoint {
            text.push_str(&field(
                "endpoint",
                format!("{}  ({})", endpoint.url, endpoint.source),
            ));
        }
        if report.verdict == CodexVerdict::Ready {
            let credential = match &report.credential {
                Some(source) => format!("Bearer token  ({source})"),
                None => "none  (requires_openai_auth = false)".into(),
            };
            text.push_str(&field("credential", credential));
        }
        if !report.headers.is_empty() {
            text.push_str(&field("headers", report.headers.join(", ")));
        }
        if !report.query.is_empty() {
            text.push_str(&field("query", report.query.join(", ")));
        }
        if let Some((id, source)) = &report.default_model {
            text.push_str(&field("default", format!("{}  ({source})", wire_label(id))));
        }
        if let Some(billing) = report.billing {
            text.push_str(&field("billing", codex_billing_label(billing)));
        }
        if let Some(catalog) = report.catalog {
            text.push_str(&field("catalog", catalog_label(catalog)));
        }
        if report.verdict == CodexVerdict::Ready {
            text.push_str(&model_lines(&models));
        }
        for slug in &report.not_drivable {
            text.push_str(&field(
                "not yet",
                format!(
                    "{slug}  (codex.model_not_drivable: a Codex tool format Quip doesn't support \
                     yet; [providers.codex] untested_models = true lists it)"
                ),
            ));
        }
        for notice in &report.notices {
            text.push_str(&field("notice", &notice.text));
        }
        write_text(&text)?;
    }
    if report.state() == ProviderState::Ready {
        Ok(())
    } else {
        Err(CliExit::new(ExitCode::Blocked, codex_phrase(&report)).into())
    }
}

/// How bad a check line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Notice,
    Failed,
}

/// One `[status] name  detail` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCheck {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
}

/// What `quip provider check` exits with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// Not configured, unsupported or refused: 3.
    Unusable,
    /// The endpoint did not answer: 8.
    Unreachable,
    /// The endpoint rejected the credential: 9.
    Rejected,
}

/// Which command the checks are for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `quip provider check`: every line.
    Check,
    /// `quip doctor`: the login cross-check only when it disagrees.
    Doctor,
}

/// The provider checks of EP §8.2, in order: `cli`, `version`,
/// `credential` (or `guard` for a refused destination), `login`,
/// `reachable` (only with a usable credential), then the notices: `project`,
/// `managed`, `tls`, `guard` for a gateway that answered with subscription
/// headers (EP §4.1.7), and `config`.
pub async fn claude_checks(
    report: &mut ClaudeReport,
    spawner: &dyn Spawner,
    mode: Mode,
) -> (Vec<ProviderCheck>, Outcome) {
    let mut checks = Vec::new();
    let mut push = |name, level, detail: String| {
        checks.push(ProviderCheck {
            name,
            level,
            detail,
        });
    };
    let cli = report.cli(spawner);
    match &cli {
        Some(cli) => match &cli.version {
            Some(version) => push(
                "providers.claude.cli",
                Level::Ok,
                format!("Claude Code {version} on PATH"),
            ),
            None => push(
                "providers.claude.cli",
                Level::Notice,
                "claude is on PATH, but `claude --version` failed".into(),
            ),
        },
        None => push(
            "providers.claude.cli",
            Level::Notice,
            "Claude Code is not on PATH; Quip reads its configuration without it".into(),
        ),
    }
    if let Some(drift) = cli.as_ref().and_then(|cli| cli.drift()) {
        push("providers.claude.version", Level::Notice, drift);
    }
    // The cross-check runs first: it can refine the credential verdict.
    let login = report.check_login(spawner);
    let credential_name = if report.verdict == ClaudeVerdict::Refused {
        "providers.claude.guard"
    } else {
        "providers.claude.credential"
    };
    let ready = report.verdict == ClaudeVerdict::Ready;
    match (&report.endpoint, ready) {
        (Some(endpoint), true) => push(
            credential_name,
            Level::Ok,
            format!(
                "{} -> {}",
                credential_label(&report.credentials),
                endpoint.host
            ),
        ),
        _ => push(
            credential_name,
            Level::Failed,
            report.guidance.clone().unwrap_or_default(),
        ),
    }
    let login_line = match login {
        LoginCheck::Agrees(label) => (mode == Mode::Check)
            .then(|| (Level::Ok, format!("claude auth status agrees: {label}"))),
        LoginCheck::Differs { reported, quip } => Some((
            Level::Notice,
            format!("claude auth status reports {reported}; Quip uses {quip}"),
        )),
        LoginCheck::Refined(code) => Some((
            Level::Notice,
            format!("claude auth status narrows the reason to {code}"),
        )),
        LoginCheck::Reported(label) => (mode == Mode::Check)
            .then(|| (Level::Ok, format!("claude auth status reports {label}"))),
        LoginCheck::UsesProfile { reported, profile } => Some((
            Level::Notice,
            format!(
                "claude auth status reports {reported}, no claude.ai login, so Quip uses \
                 {profile}"
            ),
        )),
        LoginCheck::NoCli => None,
        LoginCheck::Failed(text) => Some((Level::Notice, text)),
    };
    if let Some((level, detail)) = login_line {
        push("providers.claude.login", level, detail);
    }
    let mut outcome = if ready {
        Outcome::Ok
    } else {
        Outcome::Unusable
    };
    if let Some(probe) = report.probe().await {
        let host = report
            .endpoint
            .as_ref()
            .map_or("the endpoint", |endpoint| endpoint.host.as_str());
        match probe {
            Ok(Reachability::Listed(status)) => push(
                "providers.claude.reachable",
                Level::Ok,
                format!("GET /v1/models {status}"),
            ),
            Ok(Reachability::NoModelsApi) => push(
                "providers.claude.reachable",
                Level::Ok,
                "GET /v1/models 404 (reachable, without a Models API)".into(),
            ),
            Ok(Reachability::Rejected(status)) => {
                outcome = Outcome::Rejected;
                push(
                    "providers.claude.reachable",
                    Level::Failed,
                    format!(
                        "GET /v1/models {status}: {host} rejected the {}",
                        credential_label(&report.credentials)
                    ),
                );
            }
            Ok(Reachability::Status(status)) => push(
                "providers.claude.reachable",
                Level::Notice,
                format!("GET /v1/models {status}"),
            ),
            Err(message) => {
                outcome = Outcome::Unreachable;
                push(
                    "providers.claude.reachable",
                    Level::Failed,
                    format!("{host} did not answer GET /v1/models: {message}"),
                );
            }
        }
    }
    for notice in &report.notices {
        let name = match notice.code {
            "claude.project_settings_ignored" => "providers.claude.project",
            "claude.managed_may_apply"
            | "claude.managed_by_host"
            | "claude.force_login_method"
            | "claude.allowed_providers"
            | "claude.model_not_available" => "providers.claude.managed",
            "claude.plain_http" => "providers.claude.tls",
            "claude.subscription_gateway" => "providers.claude.guard",
            _ => "providers.claude.config",
        };
        push(name, Level::Notice, notice.text.clone());
    }
    (checks, outcome)
}

/// The Codex checks of EP §8.2, in order: `cli`, `version`, `credential`
/// (or `guard` for a refused destination), `login`, `reachable` (only with
/// a usable provider), then the notices: `project`, `managed`, `tls`,
/// `guard` for a gateway that answered with subscription headers, and
/// `config`.
pub async fn codex_checks(
    report: &mut CodexReport,
    spawner: &dyn Spawner,
    mode: Mode,
) -> (Vec<ProviderCheck>, Outcome) {
    let mut checks = Vec::new();
    let mut push = |name, level, detail: String| {
        checks.push(ProviderCheck {
            name,
            level,
            detail,
        });
    };
    let cli = report.cli(spawner);
    match &cli {
        Some(cli) => match &cli.version {
            Some(version) => push(
                "providers.codex.cli",
                Level::Ok,
                format!("Codex {version} on PATH"),
            ),
            None => push(
                "providers.codex.cli",
                Level::Notice,
                "codex is on PATH, but `codex --version` failed".into(),
            ),
        },
        None => push(
            "providers.codex.cli",
            Level::Notice,
            "Codex is not on PATH; Quip reads its configuration without it".into(),
        ),
    }
    if let Some(drift) = cli.as_ref().and_then(|cli| cli.drift()) {
        push("providers.codex.version", Level::Notice, drift);
    }
    // The cross-check runs first: it can refine the credential verdict.
    let login = report.check_login(spawner);
    let credential_name = if report.verdict == CodexVerdict::Refused {
        "providers.codex.guard"
    } else {
        "providers.codex.credential"
    };
    let ready = report.verdict == CodexVerdict::Ready;
    match (&report.endpoint, ready) {
        (Some(endpoint), true) => push(
            credential_name,
            Level::Ok,
            format!(
                "{} -> {}",
                report
                    .credential
                    .clone()
                    .unwrap_or_else(|| "no credential (requires_openai_auth = false)".into()),
                endpoint.host
            ),
        ),
        _ => push(
            credential_name,
            Level::Failed,
            report.guidance.clone().unwrap_or_default(),
        ),
    }
    let login_line = match login {
        CodexLoginCheck::Refined(code) => Some((
            Level::Notice,
            format!("codex login status narrows the reason to {code}"),
        )),
        CodexLoginCheck::Reported(phrase) => (mode == Mode::Check).then(|| {
            let said = if phrase.is_empty() {
                "names no login Quip knows".to_owned()
            } else {
                format!("reports {phrase}")
            };
            (Level::Ok, format!("codex login status {said}"))
        }),
        CodexLoginCheck::NoCli => None,
        CodexLoginCheck::Failed(text) => Some((Level::Notice, text)),
    };
    if let Some((level, detail)) = login_line {
        push("providers.codex.login", level, detail);
    }
    let mut outcome = if ready {
        Outcome::Ok
    } else {
        Outcome::Unusable
    };
    if let Some(probe) = report.probe().await {
        let host = report
            .endpoint
            .as_ref()
            .map_or("the endpoint", |endpoint| endpoint.host.as_str());
        match probe {
            Ok(Reachability::Listed(status)) => push(
                "providers.codex.reachable",
                Level::Ok,
                format!("GET /models {status}"),
            ),
            Ok(Reachability::NoModelsApi) => push(
                "providers.codex.reachable",
                Level::Ok,
                "GET /models 404 (reachable, without a models list)".into(),
            ),
            Ok(Reachability::Rejected(status)) => {
                outcome = Outcome::Rejected;
                push(
                    "providers.codex.reachable",
                    Level::Failed,
                    format!(
                        "GET /models {status}: {host} rejected the {}",
                        codex_credential(report)
                    ),
                );
            }
            Ok(Reachability::Status(status)) => push(
                "providers.codex.reachable",
                Level::Notice,
                format!("GET /models {status}"),
            ),
            Err(message) => {
                outcome = Outcome::Unreachable;
                push(
                    "providers.codex.reachable",
                    Level::Failed,
                    format!("{host} did not answer GET /models: {message}"),
                );
            }
        }
    }
    for notice in &report.notices {
        let name = match notice.code {
            "codex.project_untrusted" => "providers.codex.project",
            "codex.managed_may_apply" => "providers.codex.managed",
            "codex.plain_http" => "providers.codex.tls",
            "codex.subscription_gateway" => "providers.codex.guard",
            _ => "providers.codex.config",
        };
        push(name, Level::Notice, notice.text.clone());
    }
    (checks, outcome)
}

/// One provider's lines and what it makes `quip provider check` exit with.
struct Checked {
    lines: Vec<ProviderCheck>,
    /// `None` when the provider was off and not named, so not checked.
    exit: Option<std::result::Result<(), (ExitCode, String)>>,
}

/// `quip provider check [claude|codex]`. A provider that is off in settings
/// is checked only when named: `quip provider check` alone runs no CLI and
/// sends nothing for it, as doctor does. A named provider exits 3 unless a
/// chat started here would list it, or 8 or 9 when its endpoint was
/// unreachable or rejected the credential. Unnamed, the first provider
/// that fails decides, and 3 when every provider is off.
async fn check(
    paths: &RuntimePaths,
    cwd: Option<PathBuf>,
    named: Option<ProviderName>,
) -> Result<()> {
    let settings = saved_providers(paths)?;
    let names = match named {
        Some(name) => vec![name],
        None => vec![ProviderName::Claude, ProviderName::Codex],
    };
    let spawner = spawner();
    let mut text = String::new();
    let mut failure = None;
    let mut checked = false;
    for name in names {
        let result = match name {
            ProviderName::Claude => {
                check_claude(&settings, cwd.clone(), named.is_some(), &spawner).await?
            }
            ProviderName::Codex => {
                check_codex(&settings, cwd.clone(), named.is_some(), &spawner).await?
            }
        };
        for line in &result.lines {
            text.push_str(&check_line(line));
        }
        if let Some(exit) = result.exit {
            checked = true;
            if let (Err(error), None) = (exit, &failure) {
                failure = Some(error);
            }
        }
    }
    write_text(&text)?;
    if !checked {
        failure = Some((
            ExitCode::Blocked,
            "Claude and Codex are off in settings ([providers] enabled = \"off\")".into(),
        ));
    }
    match failure {
        None => Ok(()),
        Some((code, message)) => Err(CliExit::new(code, message).into()),
    }
}

/// The off-in-settings notice, and whether to check anyway.
fn off_notice(key: &str, named: bool) -> ProviderCheck {
    ProviderCheck {
        name: if key == "claude" {
            "providers.claude"
        } else {
            "providers.codex"
        },
        level: Level::Notice,
        detail: if named {
            format!("disabled in settings ([providers.{key}] enabled = \"off\")")
        } else {
            format!(
                "disabled in settings ([providers.{key}] enabled = \"off\"); \
                 `quip provider check {key}` checks it anyway"
            )
        },
    }
}

fn exit_for(
    outcome: Outcome,
    off: bool,
    ready: bool,
    name: &str,
    key: &str,
) -> std::result::Result<(), (ExitCode, String)> {
    match outcome {
        Outcome::Ok | Outcome::Unusable if off => Err((
            ExitCode::Blocked,
            format!("{name} is off in settings ([providers.{key}] enabled = \"off\")"),
        )),
        Outcome::Ok if ready => Ok(()),
        Outcome::Ok | Outcome::Unusable => {
            Err((ExitCode::Blocked, format!("{name} is not usable")))
        }
        Outcome::Unreachable => Err((
            ExitCode::Unreachable,
            format!("the {name} endpoint did not answer"),
        )),
        Outcome::Rejected => Err((
            ExitCode::AuthRejected,
            format!("the {name} endpoint rejected the credential"),
        )),
    }
}

async fn check_claude(
    settings: &ProvidersSettings,
    cwd: Option<PathBuf>,
    named: bool,
    spawner: &dyn Spawner,
) -> Result<Checked> {
    let mut report = resolve(settings, cwd)?;
    let off = report.enabled == ProviderEnabled::Off;
    let mut lines = Vec::new();
    if off {
        lines.push(off_notice("claude", named));
        if !named {
            return Ok(Checked { lines, exit: None });
        }
    }
    let (more, outcome) = claude_checks(&mut report, spawner, Mode::Check).await;
    lines.extend(more);
    let ready = report.state() == ProviderState::Ready;
    Ok(Checked {
        lines,
        exit: Some(exit_for(outcome, off, ready, "Claude", "claude")),
    })
}

async fn check_codex(
    settings: &ProvidersSettings,
    cwd: Option<PathBuf>,
    named: bool,
    spawner: &dyn Spawner,
) -> Result<Checked> {
    let off = settings.codex.enabled == ProviderEnabled::Off;
    let mut lines = Vec::new();
    if off {
        lines.push(off_notice("codex", named));
        if !named {
            return Ok(Checked { lines, exit: None });
        }
    }
    let mut report = resolve_codex(settings, cwd, spawner)?;
    let (more, outcome) = codex_checks(&mut report, spawner, Mode::Check).await;
    lines.extend(more);
    let ready = report.state() == ProviderState::Ready;
    Ok(Checked {
        lines,
        exit: Some(exit_for(outcome, off, ready, "Codex", "codex")),
    })
}

/// Doctor's line format.
pub fn check_line(check: &ProviderCheck) -> String {
    let status = match check.level {
        Level::Ok => "ok",
        Level::Notice => "notice",
        Level::Failed => "failed",
    };
    format!("[{status}] {}  {}\n", check.name, check.detail)
}

fn print_json(value: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    write_stdout(&text)
}

/// Human output, with control characters escaped (`crate::terminal_safe`):
/// a path, a settings error or a daemon's label must not drive the terminal.
fn write_text(text: &str) -> Result<()> {
    write_stdout(&crate::terminal_safe(text))
}

fn write_stdout(text: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => Ok(()),
        // A reader that hangs up early, such as `head`, is not an error.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_shorten_as_claude_code_does() {
        assert_eq!(short(1_000_000), "1M");
        assert_eq!(short(400_000), "400K");
        assert_eq!(short(128_000), "128K");
        assert_eq!(short(512), "512");
    }

    #[test]
    fn tables_pad_every_column_but_the_last() {
        let rows = [
            ["provider", "status", "detail"].map(String::from),
            ["claude", "ready", "API key"].map(String::from),
        ];
        assert_eq!(
            table(&rows),
            "provider  status  detail\nclaude    ready   API key\n"
        );
        // A control character is escaped, and the column fits the escape.
        let rows = [
            ["a\u{1b}b", "c"].map(String::from),
            ["d", "e"].map(String::from),
        ];
        assert_eq!(table(&rows), "a\\u{1b}b  c\nd         e\n");
    }

    #[test]
    fn credential_kinds_follow_the_filled_headers() {
        let slot = |header: &str| CredentialSlot {
            header: header.into(),
            source: "X".into(),
            layer: "environment".into(),
        };
        assert_eq!(credential_kind(&[]), None);
        assert_eq!(credential_kind(&[slot("x-api-key")]), Some("api_key"));
        assert_eq!(
            credential_kind(&[slot("authorization")]),
            Some("auth_token")
        );
        assert_eq!(
            credential_kind(&[slot("authorization"), slot("x-api-key")]),
            Some("both")
        );
    }
}
