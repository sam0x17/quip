//! `quip provider list|show|check|session` (EP §6.8, CT §3) and the
//! provider lines of `quip doctor` (EP §8.2).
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
        CLAUDE_SESSION_STATE_DIR, ClaudeReport, ClaudeSessionEnabled, ClaudeTransportChoice,
        ClaudeVerdict, CodexReport, CodexVerdict, EnabledProviders, EnvView, ProcessSpawner,
        SessionHint, Spawner, claude_gateway_lines, claude_gateway_route, claude_session_lines,
        codex_credential, credential_label, date_of, session_profile, wire_label,
        with_provider_rows,
    },
    settings::{ProviderEnabled, ProvidersSettings, SettingsError, SettingsStore},
};
use quip_types::{
    ChatModel, ChatModelCatalog, ClientAction, CredentialSlot, ErrorCode, ExternalProviderId,
    ProviderState, ProviderStatus, ServerResult, SessionId, ThinkingLevel,
};
use serde_json::{Value, json};
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
};

pub use quip_runtime::providers::{
    Level, Mode, Outcome, ProviderCheck, claude_checks, codex_checks,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The reserved id prefix of Claude models.
const CLAUDE_PREFIX: &str = "claude/";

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
    /// Show the Claude-session transport: whether it serves your Claude
    /// Code login, how, its calibration and notice, and how to turn it on
    /// or off.
    Session {
        #[arg(value_enum)]
        provider: ProviderName,
        /// Resolve as a chat started in this directory would.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Report what a provider leaves or changes outside Quip: for Codex,
    /// the Codex pipe's daemon, originator, AGENTS.md block, otel table
    /// and leftover threads.
    Doctor {
        #[arg(value_enum)]
        provider: ProviderName,
        /// Resolve as a chat started in this directory would.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Release the threads an ended Quip left in the Codex daemon.
        #[arg(long)]
        release: bool,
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
        ProviderAction::Session {
            provider: ProviderName::Claude,
            cwd,
            json,
        } => session(paths, cwd, json),
        ProviderAction::Session {
            provider: ProviderName::Codex,
            ..
        } => Err(CliExit::new(
            ExitCode::Usage,
            "`quip provider session` shows the Claude-session transport; `quip provider show \
             codex` shows the Codex pipe",
        )
        .into()),
        ProviderAction::Doctor {
            provider,
            cwd,
            release,
        } => doctor(paths, provider, cwd, release).await,
    }
}

/// `$QUIP_STATE/codex-pipe`, where the Codex pipe keeps its leases.
pub fn pipe_state(paths: &RuntimePaths) -> PathBuf {
    paths.state.join("codex-pipe")
}

/// `$QUIP_STATE/claude-session`, where the Claude-session transport keeps
/// its calibration records and step directories.
pub fn session_state(paths: &RuntimePaths) -> PathBuf {
    paths.state.join(CLAUDE_SESSION_STATE_DIR)
}

/// Names a login the Claude-session transport serves as blocked when its
/// gate would refuse every request (CT §12.3): a Claude Code older than the
/// minimum or a failed calibration of the binary. `cli` is the report's
/// `claude` and version when the caller has them; otherwise `claude
/// --version` runs here, only for a login the transport serves.
pub fn gate_session(
    report: &mut ClaudeReport,
    paths: &RuntimePaths,
    cli: Option<&quip_runtime::providers::ClaudeCli>,
) {
    report.set_session_state(session_state(paths));
    if !report.session_serves() {
        return;
    }
    match cli {
        Some(cli) => report.gate_session(Some(cli)),
        None => {
            let cli = report.cli(&spawner());
            report.gate_session(cli.as_ref())
        }
    };
}

/// `quip provider doctor <name> [--release]`: the provider's doctor lines.
/// For Codex, `--release` releases the threads an ended Quip left in the
/// daemon (CP §14.2) and lists what it released; it connects only through
/// the daemon's socket, and never to anything else.
async fn doctor(
    paths: &RuntimePaths,
    provider: ProviderName,
    cwd: Option<PathBuf>,
    release: bool,
) -> Result<()> {
    let settings = saved_providers(paths)?;
    let spawner = spawner();
    let mut text = String::new();
    match provider {
        ProviderName::Claude => {
            if release {
                return Err(CliExit::new(
                    ExitCode::Usage,
                    "--release applies to the Codex pipe only",
                )
                .into());
            }
            let mut report = resolve(&settings, cwd)?;
            report.set_session_state(session_state(paths));
            let (mut lines, _) = claude_checks(&mut report, &spawner, Mode::Doctor).await;
            lines.extend(claude_gateway_lines(&report, &paths.state, false));
            for line in &lines {
                text.push_str(&check_line(line));
            }
        }
        ProviderName::Codex => {
            let mut report = resolve_codex(&settings, cwd, &spawner)?;
            report.set_pipe_state(pipe_state(paths));
            let (lines, _) = codex_checks(&mut report, &spawner, Mode::Doctor).await;
            for line in &lines {
                if !(release && line.name == "providers.codex.leftovers") {
                    text.push_str(&check_line(line));
                }
            }
            if release {
                let line = match report.release().await {
                    Some(Ok(swept)) => ProviderCheck {
                        name: "providers.codex.release",
                        level: if swept.kept == 0 {
                            Level::Ok
                        } else {
                            Level::Notice
                        },
                        detail: format!(
                            "released {} leftover thread(s){}",
                            swept.released,
                            if swept.kept == 0 {
                                String::new()
                            } else {
                                format!("; {} kept for the next sweep", swept.kept)
                            }
                        ),
                    },
                    Some(Err(error)) => ProviderCheck {
                        name: "providers.codex.release",
                        level: Level::Failed,
                        detail: format!("Quip couldn't use the Codex daemon: {error}"),
                    },
                    None => ProviderCheck {
                        name: "providers.codex.release",
                        level: Level::Notice,
                        detail: if report.leftovers() {
                            "leftover threads remain, but the Codex daemon isn't running; they \
                             go when it runs and Quip connects"
                                .into()
                        } else {
                            "nothing to release: the Codex daemon isn't running".into()
                        },
                    },
                };
                text.push_str(&check_line(&line));
            }
        }
    }
    write_text(&text)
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

/// Codex as the model flags and `--list-models` see it: what a chat started
/// here would list. `None` when Codex is off or the settings can't be read.
pub fn flags_codex(paths: &RuntimePaths) -> Option<CodexReport> {
    let settings = saved_providers(paths).ok()?;
    if settings.codex.enabled == ProviderEnabled::Off {
        return None;
    }
    resolve_codex(&settings, None, &ProcessSpawner::new(std::env::temp_dir())).ok()
}

/// The daemon's local `catalog` with the Claude and Codex rows a chat
/// started here lists, under the rules a chat's own list follows (EP §6.1):
/// while a provider is enabled, local ids under its prefix are hidden
/// unless every local id is reserved, and a kept local id hides a provider
/// row with the same id. The default model stays the daemon's when it is
/// still listed, and is otherwise the first local row kept, which is the
/// model a chat without a saved choice gets.
pub fn with_providers(
    catalog: ChatModelCatalog,
    claude: Option<&ClaudeReport>,
    codex: Option<&CodexReport>,
) -> ChatModelCatalog {
    let claude = claude.filter(|claude| claude.state() != ProviderState::Disabled);
    let codex = codex.filter(|codex| codex.state() != ProviderState::Disabled);
    let enabled = EnabledProviders {
        claude: claude.is_some(),
        codex: codex.is_some(),
    };
    let local: Vec<ChatModel> = enabled.listed_local(&catalog.models).cloned().collect();
    let default_model = catalog.default_model.and_then(|default| {
        if local.iter().any(|model| model.id == default) {
            Some(default)
        } else {
            local.first().map(|model| model.id.clone())
        }
    });
    let rows = claude
        .map(ClaudeReport::listed_rows)
        .unwrap_or_default()
        .into_iter()
        .chain(codex.map(CodexReport::listed_rows).unwrap_or_default());
    ChatModelCatalog {
        models: with_provider_rows(local, rows),
        default_model,
    }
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
        Some((name, level)) if ThinkingLevel::parse(level).is_some() => (name, Some(level)),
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

fn list(paths: &RuntimePaths, json: bool) -> Result<()> {
    let settings = saved_providers(paths)?;
    let mut report = resolve(&settings, None)?;
    gate_session(&mut report, paths, None);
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
    // A gateway that refuses Quip's direct requests sends a chat started
    // here through the claude CLI session.
    let route = claude_gateway_route(&report, &paths.state);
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
                "transport": if report.session_serves() || route.is_some() { Some("claude-session") }
                    else if report.verdict == ClaudeVerdict::Ready { Some("direct") } else { None },
                "gateway_refused_since": route.as_ref().map(|route| date_of(route.since_ms)),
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
        (Some(host), ClaudeVerdict::Ready) if route.is_some() => {
            format!("claude CLI session via {host} (gateway refuses direct requests)")
        }
        (_, ClaudeVerdict::Ready) if report.session_serves() && report.credentials.is_empty() => {
            let kind = report.session.as_ref().map(|session| session.kind.label());
            format!("{} via Claude session", kind.unwrap_or_default())
        }
        (Some(host), ClaudeVerdict::Ready) if report.session_serves() => {
            format!(
                "Claude session via {host} ({})",
                credential_label(&report.credentials)
            )
        }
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
            "endpoint": external.map(|external| &external.endpoint_label),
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
    let mut report = resolve(&settings, cwd)?;
    let cli = report.cli(&spawner());
    gate_session(&mut report, paths, cli.as_ref());
    // The gateway route a chat started here takes, read only.
    let routes: Vec<String> = claude_gateway_lines(&report, &paths.state, false)
        .into_iter()
        .map(|line| line.detail)
        .collect();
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
            "session": session_json(&report),
            "route": routes,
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
        for line in report.provenance() {
            text.push_str(&field(&line.name, &line.value));
        }
        for route in &routes {
            text.push_str(&field("route", route));
        }
        if report.verdict == ClaudeVerdict::Ready {
            text.push_str(&model_lines(&models));
        }
        for notice in &report.notices {
            if notice.code != "claude.project_settings_ignored" {
                text.push_str(&field("notice", &notice.text));
            }
        }
        // The one-time notice, repeated on request (CT §3.3).
        if let Some(notice) = report
            .session
            .as_ref()
            .filter(|session| session.serves())
            .and_then(|session| session.notice.as_ref())
        {
            text.push_str(&field("notice", notice));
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

/// The Claude-session transport as `quip provider show claude --json` and
/// `quip provider session claude --json` give it (CT §3): the rule's
/// choice, the login kind, the profile, the binary and the notice; labels
/// only. `null` when the rule didn't run, as with Claude off.
fn session_json(report: &ClaudeReport) -> Value {
    let Some(session) = &report.session else {
        return Value::Null;
    };
    let plan = session.plan();
    json!({
        "choice": match session.choice {
            ClaudeTransportChoice::Direct => "direct",
            ClaudeTransportChoice::Session(_) => "claude-session",
            ClaudeTransportChoice::Refine => "refine",
            ClaudeTransportChoice::Guidance { .. } => "guidance",
        },
        "hint": match session.choice {
            ClaudeTransportChoice::Guidance { hint: Some(hint) } => Some(hint.guidance().code),
            _ => None,
        },
        "serves": session.serves(),
        "kind": session.kind.key(),
        "login": session.kind.label(),
        "profile": plan.map(|plan| plan.profile),
        "setting_sources": plan.map(|plan| plan.setting_sources),
        "user_settings": plan.and_then(|plan| plan.user_settings),
        "claude": session.program.as_ref().map(|program| program.display().to_string()),
        "notice": session.notice,
    })
}

/// `quip provider session claude`: the Claude-session transport for a chat
/// started here (CT §3, §16): whether it serves the login and how, the
/// binary's calibration, the one-time notice, and how to turn it off or
/// on. It sends nothing and runs only `claude --version` and, for a login
/// only Claude Code can name, `claude auth status --json`.
fn session(paths: &RuntimePaths, cwd: Option<PathBuf>, json: bool) -> Result<()> {
    let providers = saved_providers(paths)?;
    let settings = &providers.claude;
    let spawner = spawner();
    let mut report = resolve(&providers, cwd)?;
    let cli = report.cli(&spawner);
    gate_session(&mut report, paths, cli.as_ref());
    let lines = claude_session_lines(&report, &spawner);
    let enabled = match settings.session.enabled {
        ClaudeSessionEnabled::Auto => "auto",
        ClaudeSessionEnabled::On => "on",
        ClaudeSessionEnabled::Off => "off",
    };
    let transport = match settings.transport {
        quip_runtime::settings::ClaudeTransportSetting::Auto => "auto",
        quip_runtime::settings::ClaudeTransportSetting::Direct => "direct",
        quip_runtime::settings::ClaudeTransportSetting::ClaudeSession => "claude-session",
    };
    let permits = match settings.session.max_concurrent {
        0 => report
            .session
            .as_ref()
            .map_or(4, |session| session.kind.default_permits()),
        size => size,
    };
    let audit = match settings.session.audit {
        quip_runtime::settings::ClaudeSessionAudit::Records => "records",
        quip_runtime::settings::ClaudeSessionAudit::DebugLog => "debug-log",
    };
    if json {
        return print_json(&json!({
            "provider": "claude",
            "enabled": enabled_label(report.enabled),
            "session_enabled": enabled,
            "transport": transport,
            "status": state_label(report.state()),
            "reason": report.code.map(|code| json!({
                "code": code,
                "guidance": report.guidance,
            })),
            "session": session_json(&report),
            "cli_version": cli.as_ref().and_then(|cli| cli.version.as_deref()),
            "permits": permits,
            "audit": audit,
            "lines": lines.iter().map(|line| json!({
                "name": line.name,
                "level": match line.level {
                    Level::Ok => "ok",
                    Level::Notice => "notice",
                    Level::Failed => "failed",
                },
                "detail": line.detail,
            })).collect::<Vec<_>>(),
        }));
    }
    let mut text = String::from("Claude-session transport\n");
    let status = match &report.session {
        _ if report.enabled == ProviderEnabled::Off => {
            "not used: Claude models are off ([providers.claude] enabled = \"off\")".to_owned()
        }
        // The kill switch, whatever login Claude Code has: with it, Quip
        // doesn't ask Claude Code which login that is.
        _ if settings.session.enabled == ClaudeSessionEnabled::Off => {
            "off ([providers.claude.session] enabled = \"off\")".to_owned()
        }
        Some(session) if report.session_blocked() => format!(
            "blocked for {}: every request is refused ({})",
            session.kind.label(),
            report.code.unwrap_or_default()
        ),
        Some(session) if session.serves() => format!("in use for {}", session.kind.label()),
        Some(session) => match session.choice {
            ClaudeTransportChoice::Guidance {
                hint: Some(SessionHint::Off),
            } => "off ([providers.claude.session] enabled = \"off\")".to_owned(),
            ClaudeTransportChoice::Guidance {
                hint: Some(SessionHint::Available),
            } => format!(
                "available for {}: [providers.claude.session] enabled = \"on\" turns it on",
                session.kind.label()
            ),
            ClaudeTransportChoice::Direct => {
                "not used: Quip calls the Messages API with your credential".to_owned()
            }
            _ => format!("not used: {}", status_phrase(&report)),
        },
        None => format!("not used: {}", status_phrase(&report)),
    };
    text.push_str(&field("status", status));
    if let Some(guidance) = &report.guidance {
        text.push_str(&field("reason", guidance));
    }
    text.push_str(&field(
        "enabled",
        format!("{enabled}  ([providers.claude.session] enabled)"),
    ));
    if transport != "auto" {
        text.push_str(&field(
            "transport",
            format!("{transport}  ([providers.claude] transport)"),
        ));
    }
    if let Some(session) = &report.session
        && let Some(plan) = session.plan()
    {
        text.push_str(&field("login", session.kind.label()));
        text.push_str(&field(
            "profile",
            session_profile(plan.profile, plan.setting_sources),
        ));
        if let Some(program) = &session.program {
            let version = cli
                .as_ref()
                .and_then(|cli| cli.version.as_deref())
                .map_or_else(String::new, |version| format!("  (Claude Code {version})"));
            text.push_str(&field("claude", format!("{}{version}", program.display())));
        }
        text.push_str(&field(
            "permits",
            format!(
                "{permits}  ([providers.claude.session] max_concurrent = {})",
                settings.session.max_concurrent
            ),
        ));
        text.push_str(&field("audit", audit));
    }
    for line in &lines {
        if line.name == "providers.claude.session_notice" {
            text.push_str(&field("notice", &line.detail));
        } else if line.name != "providers.claude.transport" {
            text.push_str(&check_line(line));
        }
    }
    match settings.session.enabled {
        ClaudeSessionEnabled::Off => text.push_str(&field(
            "turn on",
            "set [providers.claude.session] enabled = \"auto\" to use subscription logins \
             again, or \"on\" to also serve an API key Claude Code keeps in its credential \
             store (for example with `quip settings edit`); it applies from the chat's next \
             model request",
        )),
        enabled => {
            text.push_str(&field(
                "turn off",
                "set [providers.claude.session] enabled = \"off\" (for example with `quip \
                 settings edit`); it applies from the chat's next model request",
            ));
            if enabled != ClaudeSessionEnabled::On {
                text.push_str(&field(
                    "turn on",
                    "[providers.claude.session] enabled = \"on\" also serves an API key Claude \
                     Code keeps in its credential store",
                ));
            }
        }
    }
    write_text(&text)
}

async fn show_session(
    paths: &RuntimePaths,
    provider: ExternalProviderId,
    session_id: SessionId,
    json: bool,
) -> Result<()> {
    let mut client = crate::exit::connect(paths).await?;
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
            transport: None,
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
            "transport": status.transport,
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
            "pipe": pipe_json(&report),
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
        for line in report.provenance() {
            text.push_str(&field(&line.name, &line.value));
        }
        if report.verdict == CodexVerdict::Ready {
            text.push_str(&model_lines(&models));
        }
        let missing_pipe = report
            .notices
            .iter()
            .any(|notice| notice.code == "codex.gateway_pipe")
            && !report.gateway_pipe;
        for slug in &report.not_drivable {
            let reason = if missing_pipe {
                "requires the Codex pipe"
            } else {
                "a Codex tool format Quip doesn't support yet; [providers.codex] untested_models = true lists it"
            };
            text.push_str(&field(
                "not yet",
                format!("{slug}  (codex.model_not_drivable: {reason})"),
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

/// The Codex pipe as `quip provider show codex --json` gives it (CP §3.2,
/// §9.3, §14.4): the transport rule's choice, the login kind, the daemon
/// socket, the login, and while the pipe is in play the AGENTS.md block and
/// the `[otel]` layer; labels only, from files. `null` when the rule
/// didn't run, as with Codex off.
fn pipe_json(report: &CodexReport) -> Value {
    let Some(pipe) = &report.pipe else {
        return Value::Null;
    };
    let in_play = report.pipe_in_play();
    json!({
        "choice": pipe.choice,
        "gateway_pipe": report.gateway_pipe,
        "kind": pipe.kind,
        "daemon": pipe.daemon,
        "login": pipe.login,
        "agents_md": pipe.agents.as_ref().filter(|_| in_play).map(|agents| json!({
            "path": agents.path,
            "bytes": agents.bytes,
            "sha256_prefix": agents.digest,
        })),
        "otel": pipe.otel.as_ref().filter(|_| in_play),
    })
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
                check_claude(
                    &settings,
                    cwd.clone(),
                    named.is_some(),
                    &spawner,
                    session_state(paths),
                    &paths.state,
                )
                .await?
            }
            ProviderName::Codex => {
                check_codex(
                    &settings,
                    cwd.clone(),
                    named.is_some(),
                    &spawner,
                    pipe_state(paths),
                )
                .await?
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
    session_state: PathBuf,
    state: &std::path::Path,
) -> Result<Checked> {
    let mut report = resolve(settings, cwd)?;
    report.set_session_state(session_state);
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
    // The configuration's gateway route, reported and reset: a gateway
    // that refused Quip's direct requests is tried directly again at the
    // next request, which goes to the claude CLI session again if it still
    // refuses.
    lines.extend(claude_gateway_lines(&report, state, true));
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
    pipe_state: PathBuf,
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
    report.set_pipe_state(pipe_state);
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

    /// The flags' catalog follows a chat's list: a `claude/` prefix hides
    /// local rows only while another local row stays, a kept local id hides
    /// the Claude row with that id, and the default moves to the first
    /// local row kept when the daemon's default is hidden.
    #[test]
    fn the_flags_catalog_keeps_the_local_rows_a_chat_keeps() {
        let home = tempfile::tempdir().unwrap();
        let env = EnvView::from_vars([
            ("HOME", home.path().to_str().unwrap()),
            ("PATH", "/nonexistent"),
            ("ANTHROPIC_API_KEY", "quip-sentinel-flags-key-0001"),
        ]);
        let claude = ClaudeReport::resolve(
            env,
            home.path(),
            &ProvidersSettings::default(),
            &ProcessSpawner::new(std::env::temp_dir()),
        );
        assert_eq!(claude.state(), ProviderState::Ready);
        let claude_rows: Vec<String> = claude.listed_rows().into_iter().map(|row| row.id).collect();
        assert!(!claude_rows.is_empty());
        let local = |ids: &[&str]| ChatModelCatalog {
            models: ids
                .iter()
                .map(|id| ChatModel {
                    id: (*id).into(),
                    provider: "oMLX".into(),
                    ..ChatModel::default()
                })
                .collect(),
            default_model: ids.first().map(|id| (*id).to_owned()),
        };
        let ids = |catalog: &ChatModelCatalog| -> Vec<(String, String)> {
            catalog
                .models
                .iter()
                .map(|model| (model.provider.clone(), model.id.clone()))
                .collect()
        };

        let mixed = with_providers(local(&["claude/local", "qwen"]), Some(&claude), None);
        assert_eq!(mixed.default_model.as_deref(), Some("qwen"));
        assert_eq!(mixed.models[0].id, "qwen");
        assert_eq!(mixed.models.len(), 1 + claude_rows.len());
        assert!(!mixed.models.iter().any(|model| model.id == "claude/local"));

        let reserved = with_providers(local(&["claude/local"]), Some(&claude), None);
        assert_eq!(reserved.default_model.as_deref(), Some("claude/local"));
        assert_eq!(reserved.models[0].id, "claude/local");
        assert_eq!(reserved.models.len(), 1 + claude_rows.len());

        let colliding = with_providers(local(&[&claude_rows[0]]), Some(&claude), None);
        let listed = ids(&colliding);
        assert_eq!(listed[0], ("oMLX".to_owned(), claude_rows[0].clone()));
        assert_eq!(
            listed
                .iter()
                .filter(|(_, id)| *id == claude_rows[0])
                .count(),
            1,
            "{listed:?}"
        );
        assert_eq!(listed.len(), claude_rows.len());

        // Without an enabled provider the catalog is the daemon's.
        let none = with_providers(local(&["claude/local", "qwen"]), None, None);
        assert_eq!(ids(&none), ids(&local(&["claude/local", "qwen"])));
        assert_eq!(none.default_model.as_deref(), Some("claude/local"));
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
