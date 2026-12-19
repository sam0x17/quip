//! The provider checks of EP §8.2 and the provenance of EP §6.8, shared by
//! `quip provider check`, `quip doctor`, `quip provider show` and `/login`'s
//! Recheck (EP §6.5), which the daemon runs with a chat's environment
//! snapshot and working directory.
//!
//! Everything here is a label: variable and header names, settings layers,
//! paths and hosts. The explicit `claude auth status --json` and `codex
//! login status` cross-checks run only through a spawner that allows
//! explicit queries, and only from these explicit actions (EP §4.1.4).

use super::codex_report::{CodexLoginCheck, CodexReport, CodexVerdict};
use super::report::{ClaudeReport, ClaudeVerdict, LoginCheck, SessionReport};
use super::{ChatEnvironment, LoginAnswer};
use crate::settings::ProvidersSettings;
use quip_external_config::claude::transport::{
    LoginKind, SessionHint, SessionProfile, SettingSources, TransportChoice as ClaudeChoice,
};
use quip_external_config::codex::transport::{PipeHint, TransportChoice};
use quip_external_config::{ProcessSpawner, Spawner};
use quip_models::wire::anthropic::Reachability;
use quip_types::{
    Billing, CheckLevel, CredentialSlot, ExternalProviderId, ProviderCheckLine,
    ProviderCheckReport, ProviderField, SessionId,
};
use std::sync::Arc;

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

impl From<&ProviderCheck> for ProviderCheckLine {
    fn from(check: &ProviderCheck) -> Self {
        Self {
            name: check.name.to_owned(),
            level: match check.level {
                Level::Ok => CheckLevel::Ok,
                Level::Notice => CheckLevel::Notice,
                Level::Failed => CheckLevel::Failed,
            },
            detail: check.detail.clone(),
        }
    }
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
    /// `quip provider check` and `/login`'s Recheck: every line.
    Check,
    /// `quip doctor`: the login cross-check only when it disagrees.
    Doctor,
}

pub fn credential_label(slots: &[CredentialSlot]) -> String {
    slots
        .iter()
        .map(CredentialSlot::label)
        .collect::<Vec<_>>()
        .join(" and ")
}

/// `Bearer token (experimental_bearer_token, ~/.codex/config.toml)`, or
/// `no credential` for a provider that needs none.
pub fn codex_credential(report: &CodexReport) -> String {
    if report.credentials.is_empty() {
        "no credential".into()
    } else {
        credential_label(&report.credentials)
    }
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
    // A login the Claude-session transport serves, but whose every request
    // its gate refuses, is named as served; the session's lines say why it
    // is blocked, and the check fails.
    let blocked = report.gate_session(cli.as_ref()) || report.session_blocked();
    let ready = report.verdict == ClaudeVerdict::Ready;
    let session = report.session.clone().filter(SessionReport::serves);
    match (&report.endpoint, ready || blocked) {
        (_, true)
            if session
                .as_ref()
                .is_some_and(|session| session.kind.on_by_default()) =>
        {
            push(
                credential_name,
                Level::Ok,
                format!(
                    "Claude Code's own login ({}) -> Claude session",
                    session.as_ref().map_or("", |session| session.kind.label())
                ),
            )
        }
        (Some(endpoint), true) if session.is_some() => push(
            credential_name,
            Level::Ok,
            format!(
                "{} -> Claude session ({}), as Claude Code sends it to {}",
                credential_label(&report.credentials),
                if session
                    .as_ref()
                    .is_some_and(|session| session.kind == LoginKind::Gateway)
                {
                    "gateway"
                } else {
                    "forced"
                },
                endpoint.host
            ),
        ),
        (_, true) if session.is_some() => push(
            credential_name,
            Level::Ok,
            format!(
                "Claude Code's own login ({}) -> Claude session",
                session.as_ref().map_or("", |session| session.kind.label())
            ),
        ),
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
        LoginCheck::Session(label) => Some((
            Level::Ok,
            format!(
                "claude auth status reports {label}; Quip uses this login through the \
                 Claude-session transport"
            ),
        )),
        LoginCheck::NoCli => None,
        LoginCheck::Failed(text) => Some((Level::Notice, text)),
    };
    if let Some((level, detail)) = login_line {
        push("providers.claude.login", level, detail);
    }
    for (name, level, detail) in session_lines(report, cli.as_ref(), mode) {
        push(name, level, detail);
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

/// The Claude-session transport's lines (CT §3, §12, §14): the transport,
/// then while it serves the login the calibration record of the binary,
/// an untested or blocked version, managed hooks, and in doctor the
/// one-time notice again; and leftovers of an ended daemon, whatever the
/// settings say, since the next daemon start removes them whatever they
/// say.
fn session_lines(
    report: &ClaudeReport,
    cli: Option<&super::report::ClaudeCli>,
    mode: Mode,
) -> Vec<(&'static str, Level, String)> {
    let mut lines = served_lines(report, cli, mode);
    if report
        .session_state()
        .is_some_and(quip_models::wire::claude_session::has_leftovers)
    {
        lines.push((
            "providers.claude.leftovers",
            Level::Notice,
            "an ended Quip daemon left `claude -p` steps; the next daemon start removes them"
                .into(),
        ));
    }
    lines
}

/// [`session_lines`] but the leftovers.
fn served_lines(
    report: &ClaudeReport,
    cli: Option<&super::report::ClaudeCli>,
    mode: Mode,
) -> Vec<(&'static str, Level, String)> {
    use quip_models::wire::claude_session as wire;
    let mut lines = Vec::new();
    let Some(session) = &report.session else {
        return lines;
    };
    match session.choice {
        ClaudeChoice::Session(plan) if session.program.is_some() => lines.push((
            "providers.claude.transport",
            Level::Ok,
            format!(
                "Claude session: one `claude -p` per model request with Quip's prompt and \
                 tools; {}",
                session_profile(plan.profile, plan.setting_sources)
            ),
        )),
        ClaudeChoice::Guidance { hint: Some(hint) } if mode == Mode::Check => lines.push((
            "providers.claude.transport",
            Level::Notice,
            match hint {
                SessionHint::Available => "the Claude-session transport could use this login; \
                     [providers.claude.session] enabled = \"on\" turns it on for it"
                    .into(),
                SessionHint::Off => "the Claude-session transport is off \
                     ([providers.claude.session] enabled = \"off\")"
                    .into(),
            },
        )),
        _ => {}
    }
    let Some(program) = session.program.as_ref().filter(|_| session.serves()) else {
        return lines;
    };
    let version = cli.and_then(|cli| cli.version.clone());
    let too_old = version.as_deref().is_some_and(wire::too_old);
    if let Some(version) = &version {
        if too_old {
            lines.push((
                "providers.claude.session_version",
                Level::Failed,
                format!(
                    "Claude Code {version} is older than {}, the oldest the Claude-session \
                     transport runs on ({})",
                    wire::MIN_CLAUDE_SESSION,
                    wire::VERSION_BLOCKED
                ),
            ));
        } else if !wire::tested(version) {
            lines.push((
                "providers.claude.session_version",
                Level::Notice,
                format!(
                    "Claude Code {version} isn't tested with the Claude-session transport \
                     (tested: {}); it is calibrated once and every request is audited",
                    wire::TESTED_CLAUDE_SESSION.join(", ")
                ),
            ));
        }
    }
    if let Some(state) = report.session_state() {
        let record = wire::BinaryIdentity::of(program).ok().and_then(|identity| {
            wire::CalibrationStore::new(state).load(&identity.hash, env!("CARGO_PKG_VERSION"))
        });
        // As the gate decides it (CT §12.3): a failed record blocks until
        // another version calibrates, and a version too old to run is never
        // calibrated.
        let replaced = |record: &wire::CalibrationRecord| {
            version
                .as_deref()
                .is_some_and(|version| wire::compare_versions(version, &record.version).is_ne())
        };
        match record {
            Some(record) if record.passed => lines.push((
                "providers.claude.calibration",
                Level::Ok,
                format!(
                    "calibrated for Claude Code {} ({} model setting(s))",
                    record.version,
                    record.models.len()
                ),
            )),
            Some(record) if replaced(&record) && !too_old => lines.push((
                "providers.claude.calibration",
                Level::Notice,
                format!(
                    "calibration of Claude Code {} failed; Claude Code {} calibrates again \
                     before its first request",
                    record.version,
                    version.as_deref().unwrap_or_default()
                ),
            )),
            Some(record) => lines.push((
                "providers.claude.calibration",
                Level::Failed,
                format!(
                    "calibration of Claude Code {} failed, so its requests are blocked ({}); \
                     a new Claude Code calibrates again",
                    record.version,
                    wire::CALIBRATION_FAILED
                ),
            )),
            None if too_old => {}
            None => lines.push((
                "providers.claude.calibration",
                Level::Notice,
                "not calibrated yet: the first request calibrates this binary against a \
                 loopback server, with no tokens"
                    .into(),
            )),
        }
    }
    if report
        .config()
        .is_some_and(|config| config.settings.managed_hooks())
    {
        lines.push((
            "providers.claude.hooks",
            Level::Notice,
            "managed settings define hooks, which Claude Code runs in every claude-session \
             step: Quip turns off only the hooks it can"
                .into(),
        ));
    }
    if mode == Mode::Doctor
        && let Some(notice) = &session.notice
    {
        lines.push((
            "providers.claude.session_notice",
            Level::Notice,
            notice.clone(),
        ));
    }
    lines
}

/// The Claude-session transport's lines for `quip provider session claude`
/// (CT §3, §12, §14), as doctor gives them, with the one-time notice.
pub fn claude_session_lines(report: &ClaudeReport, spawner: &dyn Spawner) -> Vec<ProviderCheck> {
    let cli = report.cli(spawner);
    session_lines(report, cli.as_ref(), Mode::Doctor)
        .into_iter()
        .map(|(name, level, detail)| ProviderCheck {
            name,
            level,
            detail,
        })
        .collect()
}

/// The session's profile and setting sources, as the lines name them.
pub fn session_profile(profile: SessionProfile, sources: SettingSources) -> &'static str {
    match (profile, sources) {
        (SessionProfile::UserConfig, SettingSources::None) => {
            "your Claude Code config dir, no setting sources"
        }
        (SessionProfile::UserConfig, SettingSources::User) => {
            "your Claude Code config dir, user settings with hooks and plugins off"
        }
        (SessionProfile::Isolated, _) => "a config dir of Quip's own, no setting sources",
    }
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
    // Then the Codex pipe's connection, which can refine it too.
    let connected = if report.pipe_in_play() {
        report.check_pipe(spawner).await
    } else {
        None
    };
    let credential_name = if report.verdict == CodexVerdict::Refused {
        "providers.codex.guard"
    } else {
        "providers.codex.credential"
    };
    let ready = report.verdict == CodexVerdict::Ready;
    let piped = report.pipe.as_ref().and_then(|pipe| pipe.login.clone());
    match (&report.endpoint, ready) {
        (_, true) if piped.is_some() => push(
            credential_name,
            Level::Ok,
            format!(
                "Codex's own login ({}) -> Codex pipe",
                piped.as_deref().unwrap_or_default()
            ),
        ),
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
    if let Some(Err(text)) = &connected {
        if ready && !report.mixed_gateway {
            outcome = Outcome::Unreachable;
        }
        push(
            "providers.codex.daemon",
            if report.mixed_gateway {
                Level::Notice
            } else {
                Level::Failed
            },
            format!("Quip couldn't use the Codex daemon: {text}"),
        );
    }
    for (name, level, detail) in pipe_lines(report, mode) {
        push(name, level, detail);
    }
    // The pipe refuses every request when it cannot verify the minimum
    // daemon version (CP §12.3).
    if ready
        && (piped.is_some() || (report.gateway_pipe && !report.mixed_gateway))
        && report
            .pipe
            .as_ref()
            .and_then(|pipe| pipe.server.as_ref())
            .is_some_and(|server| server.too_old || server.version.is_none())
    {
        outcome = Outcome::Unusable;
    }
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
        // A working direct route is enough for doctor. Keep optional
        // model requirements in provider show and provider check.
        if mode == Mode::Doctor
            && ready
            && !report.gateway_pipe
            && notice.code == "codex.gateway_pipe"
        {
            continue;
        }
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

/// The Codex pipe's lines (CP §3.2, §9.3, §14): the transport, the daemon's
/// version and originator once a check connected, the AGENTS.md block and
/// the `[otel]` table that reach its threads, and leftover threads.
fn pipe_lines(report: &CodexReport, mode: Mode) -> Vec<(&'static str, Level, String)> {
    let mut lines = Vec::new();
    let Some(pipe) = &report.pipe else {
        return lines;
    };
    let in_play = report.pipe_in_play();
    match pipe.choice {
        TransportChoice::Pipe { .. } => lines.push((
            "providers.codex.transport",
            Level::Ok,
            "Codex pipe: Quip's prompt and tools, Codex's login and model call".into(),
        )),
        TransportChoice::Refine => lines.push((
            "providers.codex.transport",
            Level::Notice,
            "Codex pipe once Quip reads Codex's login through the daemon".into(),
        )),
        TransportChoice::Direct if report.gateway_pipe => lines.push((
            "providers.codex.transport",
            Level::Ok,
            "Codex pipe for models requiring Responses Lite or code-only tools, direct for ordinary Responses".into(),
        )),
        TransportChoice::Direct if mode == Mode::Check => lines.push((
            "providers.codex.transport",
            Level::Ok,
            "direct to the provider's endpoint".into(),
        )),
        TransportChoice::Direct | TransportChoice::Blocked { .. } => {}
        TransportChoice::Guidance { hint } if mode == Mode::Check => {
            let detail = match hint {
                Some(PipeHint::Available) => {
                    Some("the Codex pipe is off ([providers.codex.pipe] enabled = false)")
                }
                Some(PipeHint::Profile) => {
                    Some("the Codex pipe can't apply [providers.codex] profile")
                }
                None => None,
            };
            if let Some(detail) = detail {
                lines.push(("providers.codex.transport", Level::Notice, detail.into()));
            }
        }
        TransportChoice::Guidance { .. } => {}
    }
    if let Some(server) = &pipe.server {
        let blocked = if report.mixed_gateway {
            Level::Notice
        } else {
            Level::Failed
        };
        let (level, detail) = match server.version.as_deref() {
            None => (
                blocked,
                format!(
                    "The Codex pipe could not read the daemon version ({})",
                    quip_models::wire::codex_pipe::VERSION_BLOCKED
                ),
            ),
            Some(version) if server.too_old => (
                blocked,
                format!(
                    "Codex {version} is older than {}, the oldest the Codex pipe runs on ({})",
                    quip_models::wire::codex_pipe::MIN_CODEX_PIPE,
                    quip_models::wire::codex_pipe::VERSION_BLOCKED
                ),
            ),
            Some(version) if server.tested => (
                Level::Ok,
                format!("Codex {version} answers on the daemon socket"),
            ),
            Some(version) => (
                Level::Notice,
                format!(
                    "Codex {version} answers on the daemon socket but isn't tested with the \
                     Codex pipe; it is calibrated once and every request is checked"
                ),
            ),
        };
        lines.push(("providers.codex.daemon", level, detail));
        match server.originator.as_deref() {
            Some(originator) if originator.contains("quip") => lines.push((
                "providers.codex.originator",
                Level::Notice,
                format!(
                    "Quip is the daemon's originator ({originator}): every request the daemon \
                     sends carries it until the daemon restarts"
                ),
            )),
            Some(originator) if mode == Mode::Check => lines.push((
                "providers.codex.originator",
                Level::Ok,
                format!("the daemon's originator is {originator}"),
            )),
            _ => {}
        }
    }
    if in_play {
        if let Some(agents) = &pipe.agents {
            lines.push((
                "providers.codex.agents",
                Level::Notice,
                format!(
                    "{} ({} bytes, sha256 {}) reaches the model on every Codex pipe thread",
                    agents.path, agents.bytes, agents.digest
                ),
            ));
        }
        if let Some(layer) = &pipe.otel {
            lines.push((
                "providers.codex.otel",
                Level::Notice,
                format!("the [otel] table in {layer} observes Codex pipe threads like your own"),
            ));
        }
    }
    if report.leftovers() {
        lines.push((
            "providers.codex.leftovers",
            Level::Notice,
            "threads an ended Quip left in the Codex daemon remain; `quip provider doctor codex \
             --release` releases them"
                .into(),
        ));
    }
    lines
}

/// `claude-opus-5-5` for `claude/claude-opus-5-5`, and the slug for a Codex
/// id.
pub fn wire_label(id: &str) -> &str {
    id.strip_prefix(super::CLAUDE_PREFIX)
        .or_else(|| id.strip_prefix(super::codex::CODEX_PREFIX))
        .unwrap_or(id)
}

/// How a Claude endpoint bills, as `quip provider show` says it.
pub fn claude_billing_label(billing: Billing) -> &'static str {
    match billing {
        Billing::Metered => "metered (Anthropic API)",
        Billing::Unknown => "unknown (custom endpoint)",
        Billing::Free => "free",
    }
}

/// How a Codex endpoint bills, as `quip provider show codex` says it.
pub fn codex_billing_label(billing: Billing) -> &'static str {
    match billing {
        Billing::Metered => "metered (OpenAI API)",
        Billing::Unknown => "unknown (custom endpoint)",
        Billing::Free => "free (local provider)",
    }
}

/// Where Codex's model catalog came from.
pub fn catalog_label(source: quip_external_config::codex::catalog::CatalogSource) -> &'static str {
    use quip_external_config::codex::catalog::CatalogSource;
    match source {
        CatalogSource::ModelCatalogJson => "model_catalog_json",
        CatalogSource::ModelsCache => "models_cache.json",
        CatalogSource::Bundled => "codex debug models --bundled",
        CatalogSource::Unavailable => "none (no catalog file and no codex on PATH)",
    }
}

fn field(fields: &mut Vec<ProviderField>, name: &str, value: impl Into<String>) {
    fields.push(ProviderField {
        name: name.to_owned(),
        value: value.into(),
    });
}

impl ClaudeReport {
    /// Where the configuration, endpoint, credential, custom headers and
    /// default model come from, the project notice and the billing, as
    /// `quip provider show claude` prints them between its status and its
    /// models.
    pub fn provenance(&self) -> Vec<ProviderField> {
        let mut fields = Vec::new();
        if let Some(dir) = &self.config_dir {
            field(&mut fields, "config", dir);
        }
        if let Some(endpoint) = &self.endpoint {
            let source = endpoint.source.as_ref().map_or_else(
                || "default".to_owned(),
                |(variable, layer)| format!("{variable}, {layer}"),
            );
            field(
                &mut fields,
                "endpoint",
                format!("{}  ({source})", endpoint.url),
            );
        }
        let session = self.session.as_ref().filter(|session| session.serves());
        if let Some(session) = session.filter(|_| self.credentials.is_empty()) {
            field(
                &mut fields,
                "credential",
                format!(
                    "Claude Code's own login  ({}, through the Claude-session transport)",
                    session.kind.label()
                ),
            );
        }
        for (index, slot) in self.credentials.iter().enumerate() {
            let name = if index == 0 { "credential" } else { "" };
            field(
                &mut fields,
                name,
                format!("{}  ({}, {})", slot.kind(), slot.source, slot.layer),
            );
        }
        if let Some(session) = &self.session {
            let transport = match session.choice {
                ClaudeChoice::Session(plan) if session.program.is_some() => Some(format!(
                    "Claude session  ({})",
                    session_profile(plan.profile, plan.setting_sources)
                )),
                ClaudeChoice::Guidance {
                    hint: Some(SessionHint::Off),
                } => Some(
                    "none  (the Claude-session transport is off: [providers.claude.session] \
                     enabled = \"off\")"
                        .into(),
                ),
                ClaudeChoice::Guidance {
                    hint: Some(SessionHint::Available),
                } => Some(
                    "none  (the Claude-session transport could use this login: \
                     [providers.claude.session] enabled = \"on\")"
                        .into(),
                ),
                _ => None,
            };
            if let Some(transport) = transport {
                field(&mut fields, "transport", transport);
            }
            if let Some(program) = session.program.as_ref().filter(|_| session.serves()) {
                field(
                    &mut fields,
                    "claude",
                    quip_external_config::label(program, self.env())
                        .as_str()
                        .to_owned(),
                );
            }
        }
        if !self.headers.is_empty() {
            field(
                &mut fields,
                "headers",
                format!("{}  (ANTHROPIC_CUSTOM_HEADERS)", self.headers.join(", ")),
            );
        }
        for notice in &self.notices {
            if notice.code == "claude.project_settings_ignored" {
                field(&mut fields, "project", &notice.text);
            }
        }
        if let Some((id, source)) = &self.default_model {
            field(
                &mut fields,
                "default",
                format!("{}  ({source})", wire_label(id)),
            );
        }
        if let Some(billing) = self.billing {
            let label = match session {
                Some(session) if session.kind.on_by_default() => {
                    "your Claude plan's usage limits (Claude session)"
                }
                _ => claude_billing_label(billing),
            };
            field(&mut fields, "billing", label);
        }
        fields
    }
}

impl CodexReport {
    /// Where `CODEX_HOME`, the profile, the provider, its endpoint, its
    /// credential, headers, query parameters, default model and catalog come
    /// from, and the billing, as `quip provider show codex` prints them
    /// between its status and its models.
    pub fn provenance(&self) -> Vec<ProviderField> {
        let mut fields = Vec::new();
        if let Some(home) = &self.codex_home {
            field(&mut fields, "home", home);
        }
        if let Some(profile) = &self.profile {
            field(&mut fields, "profile", profile);
        }
        if let Some(provider) = &self.provider {
            field(
                &mut fields,
                "provider",
                format!("{}  ({})", provider.id, provider.source),
            );
        }
        if let Some(endpoint) = &self.endpoint {
            field(
                &mut fields,
                "endpoint",
                format!("{}  ({})", endpoint.url, endpoint.source),
            );
        }
        let pipe = self.pipe.as_ref();
        let piped = pipe.and_then(|pipe| pipe.kind).is_some();
        if self.verdict == CodexVerdict::Ready {
            let credential = match &self.credential {
                _ if piped => "Codex's own login  (through the Codex pipe)".into(),
                Some(source) => format!("Bearer token  ({source})"),
                None => "none  (requires_openai_auth = false)".into(),
            };
            field(&mut fields, "credential", credential);
        }
        if let Some(pipe) = pipe {
            let transport = match pipe.choice {
                TransportChoice::Direct if self.gateway_pipe => {
                    Some("direct and Codex pipe, by model")
                }
                TransportChoice::Direct => Some("direct"),
                TransportChoice::Pipe { .. } => Some("Codex pipe"),
                TransportChoice::Refine => Some("Codex pipe, once it reads Codex's login"),
                TransportChoice::Blocked { .. } => Some("Codex pipe (unavailable)"),
                TransportChoice::Guidance {
                    hint: Some(PipeHint::Available),
                } => Some("none  (the Codex pipe is off: [providers.codex.pipe] enabled = false)"),
                TransportChoice::Guidance {
                    hint: Some(PipeHint::Profile),
                } => Some("none  (the Codex pipe can't apply [providers.codex] profile)"),
                TransportChoice::Guidance { hint: None } => None,
            };
            if let Some(transport) = transport {
                field(&mut fields, "transport", transport);
            }
            if let Some(daemon) = &pipe.daemon {
                let version = pipe
                    .server
                    .as_ref()
                    .and_then(|server| server.version.as_deref())
                    .map_or_else(String::new, |version| format!(", Codex {version}"));
                field(&mut fields, "daemon", format!("{daemon}{version}"));
            }
            if let Some(login) = &pipe.login {
                field(&mut fields, "login", login);
            }
            if self.pipe_in_play() {
                if let Some(agents) = &pipe.agents {
                    field(
                        &mut fields,
                        "AGENTS.md",
                        format!(
                            "{}  ({} bytes, sha256 {})",
                            agents.path, agents.bytes, agents.digest
                        ),
                    );
                }
                if let Some(layer) = &pipe.otel {
                    field(&mut fields, "otel", format!("[otel] in {layer}"));
                }
            }
        }
        if !self.headers.is_empty() {
            field(&mut fields, "headers", self.headers.join(", "));
        }
        if !self.query.is_empty() {
            field(&mut fields, "query", self.query.join(", "));
        }
        if let Some((id, source)) = &self.default_model {
            field(
                &mut fields,
                "default",
                format!("{}  ({source})", wire_label(id)),
            );
        }
        if let Some(billing) = self.billing {
            field(&mut fields, "billing", codex_billing_label(billing));
        }
        if let Some(catalog) = self.catalog {
            field(&mut fields, "catalog", catalog_label(catalog));
        }
        fields
    }
}

/// `/login`'s Recheck for one chat (EP §6.5): the chat's cached resolutions
/// and Claude Code login answers go, then the provider resolves with the
/// chat's snapshot and directory, as `quip provider check` resolves with a
/// shell's, and runs the same checks. The spawns, the credential commands
/// and the reachability request run on a blocking thread, never on a
/// runtime worker; a credential command runs through the daemon's cache, so
/// the probe sends what the chat's next request sends.
///
/// What `claude auth status --json` or `codex login status` answered is
/// kept for the chat's environment until its next Recheck, and the chat's
/// next resolution narrows its reason with it, so `/login`'s rows, `/model`
/// and a blocked turn give the reason the check found.
///
/// A provider that is off is checked too, as `quip provider check <name>`
/// checks it: this request is explicit, and `/login` sends it for an off
/// provider only when the user presses Enter in its panel.
pub(crate) async fn recheck(
    providers: Arc<super::ExternalProviders>,
    environment: &ChatEnvironment,
    settings: ProvidersSettings,
    session_id: SessionId,
    provider: ExternalProviderId,
) -> ProviderCheckReport {
    providers.forget_environment(environment);
    let env = environment.view();
    let cwd = environment.key.cwd.clone();
    let handle = tokio::runtime::Handle::current();
    let shared = Arc::clone(&providers);
    let run = move || {
        let spawner = ProcessSpawner::new(std::env::temp_dir()).allow_explicit_queries();
        let commands = &shared.commands;
        handle.block_on(async {
            match provider {
                ExternalProviderId::Claude => {
                    let mut report =
                        ClaudeReport::resolve_sharing(env, &cwd, &settings, &spawner, commands);
                    if let Some(state) = shared.sessions.root() {
                        report.set_session_state(state.to_owned());
                    }
                    let (mut checks, _) = claude_checks(&mut report, &spawner, Mode::Check).await;
                    // A failed CLI check must not clear a remembered route
                    // and make the next message try a direct request.
                    checks.extend(shared.gateway.lines(&report, true));
                    let login = (!report.gateway_blocked())
                        .then(|| LoginAnswer::Claude(report.login().cloned()));
                    (report.provenance(), checks, login)
                }
                ExternalProviderId::Codex => {
                    let mut report =
                        CodexReport::resolve_sharing(env, &cwd, &settings, &spawner, commands);
                    if let Some(state) = shared.pipes.state() {
                        report.set_pipe_state(state.to_owned());
                    }
                    let (checks, _) = codex_checks(&mut report, &spawner, Mode::Check).await;
                    let login = LoginAnswer::Codex(report.login());
                    (report.provenance(), checks, Some(login))
                }
            }
        })
    };
    let (provenance, checks, login) = match tokio::task::spawn_blocking(run).await {
        Ok(found) => found,
        Err(_) => (
            Vec::new(),
            vec![ProviderCheck {
                name: match provider {
                    ExternalProviderId::Claude => "providers.claude",
                    ExternalProviderId::Codex => "providers.codex",
                },
                level: Level::Failed,
                detail: "the check stopped before it finished".into(),
            }],
            None,
        ),
    };
    if let Some(login) = login {
        providers.record_login(environment, login);
    }
    // A request that resolved while the checks ran may hold an answer from
    // before them, so the chat's next request resolves again.
    providers.forget_environment(environment);
    ProviderCheckReport {
        session_id,
        provider,
        provenance,
        checks: checks.iter().map(ProviderCheckLine::from).collect(),
        checked_at: crate::now_ms(),
    }
}
