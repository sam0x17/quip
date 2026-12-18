//! `ModelProvider::ClaudeSession` (CT §0.1, §9): one request as one step.
//!
//! [`ClaudeSessionProvider::stream`] encodes the request as the step's
//! session file, system prompt and final user message, starts `claude` in
//! its own step directory, writes the `initialize` request and the user
//! frame, and returns the [`ClaudeSessionStream`] that reads the response.
//! The controls are the direct path's (CT §9): the chat's effort, else
//! `CLAUDE_CODE_EFFORT_LEVEL`'s, as `output_config.effort`, the request's
//! output limit capped by the model's, and the thinking display. Errors are
//! scrubbed with the snapshot's and the resolution's scrubbers.
//!
//! With a [`ClaudeSessionGate`] ([`ClaudeSessionProvider::with_gate`]),
//! every step first passes the gate: the binary and the model calibrated,
//! or the route blocked (CT §12.2, §12.3). The calibrated templates become
//! the step's context lines, the date patched and the texts Quip's, and the
//! step's audit goes back to the gate when the process ends (§12.4).
//! Without one, the settings' own context lines and version are used and
//! the audit is only reported: tests, and the calibration's own steps.
//!

use super::{
    Audit, ClaudeSessionHost, Controls, Launch, LaunchError, Limits, POST_STOP_GRACE, Profile,
    StepError,
    audit::{Expectations, js_normalized},
    context::{pinned_date, pinned_lines, utc_date},
    encode::{Encoded, SessionPlan, encode},
    gate::ClaudeSessionGate,
    protocol::{self, McpServer, RateLimitInfo},
    stream::{ClaudeSessionStream, StepAudit, step_error, step_scrub},
};
use crate::{
    CompletionRequest, ErrorKind, ModelError, Result, StreamLimits, TransientCause,
    external::http::EndpointKey,
    vision::ImageTokenProfile,
    wire::anthropic::{
        UNKNOWN_API_WINDOW,
        error::ProviderScrub,
        memory::SealMemory,
        model::{ModelTraits, Thinking, ThinkingDisplay},
        sse::EventMapper,
    },
};
use quip_external_config::claude::{credentials::ClaudeConfig, models::ONE_M_SUFFIX};
use quip_external_config::{
    EnvView,
    claude::{
        knobs::{EffortKnob, request_max_tokens},
        transport::{LoginKind, SettingSources},
    },
};
use quip_external_session::claude::write::AttachmentLine;
use serde_json::{Value, json};
use std::{borrow::Cow, fmt, io, path::PathBuf, sync::Arc, time::Duration};
use uuid::Uuid;

/// The per-route choices a claude-session provider is built with.
#[derive(Clone)]
pub struct ClaudeSessionSettings {
    /// The exact wire model id `--model` gets, never an alias (CT §9).
    pub model: String,
    pub traits: ModelTraits,
    /// The chat's effort, if it chose one.
    pub effort: Option<String>,
    /// `CLAUDE_CODE_EFFORT_LEVEL`, `None` when unset: the effort without a
    /// chat choice, as on the direct path. The step itself always gets
    /// `auto`, so this reaches Claude Code as `output_config.effort`.
    pub effort_knob: Option<EffortKnob>,
    /// `[providers.claude] thinking_display`, as `--thinking-display`.
    /// `summarized` is sent as on the direct path; `omitted`, "Claude
    /// Code's choice", leaves the display to Claude Code, and 2.1.341 then
    /// sends its own `updates`.
    pub display: ThinkingDisplay,
    /// `CLAUDE_CODE_MAX_OUTPUT_TOKENS` from the snapshot, capping the
    /// model's maximum.
    pub max_output_tokens: Option<u64>,
    /// The API window to size the output limit against; the traits'
    /// window, else [`UNKNOWN_API_WINDOW`], when `None`.
    pub api_window: Option<u64>,
    /// The `claude` binary ([`super::find_claude`]).
    pub program: PathBuf,
    pub profile: Profile,
    pub setting_sources: SettingSources,
    pub audit: Audit,
    /// The user's `cleanupPeriodDays`, kept in the overlay.
    pub cleanup_period_days: Option<u64>,
    /// The user's enabled plugins, which the overlay disables.
    pub enabled_plugins: Vec<String>,
    /// The chat's environment snapshot. Its credential values are scrubbed
    /// from every error.
    pub snapshot: Arc<EnvView>,
    /// The resolution's scrubber (CT §8.1), applied after the snapshot's
    /// to every error, the mapper's provider text and standard error. It
    /// knows what the snapshot doesn't: the credentials in the env blocks
    /// of Claude Code's settings, which a step loading user settings hands
    /// to `claude`, and a credential command's values. Milestone T3 fills
    /// it from the route's resolution; without it only the snapshot's
    /// values and the credential shapes are scrubbed.
    pub scrub: Option<ProviderScrub>,
    /// The Claude Code version the session lines record. With a gate, the
    /// calibrated version replaces it; a detected version older than the
    /// minimum is blocked before anything runs.
    pub version: Option<String>,
    /// The context lines that open each session (CT §4.3) without a gate;
    /// with one, they come from the calibrated templates.
    pub pinned: Vec<AttachmentLine>,
    /// What calibration recorded, for the audit, without a gate.
    pub calibrated: Option<Calibrated>,
    /// The date the chat started, `YYYY-MM-DD`, frozen in the context
    /// lines' text; today's UTC date when `None`. Milestone T3 fills it
    /// from the chat.
    pub started: Option<String>,
    /// Whether steps ask for the model's 1M window: `--model <id>[1m]`
    /// (CT §9). Claude Code sends the model without the suffix.
    pub one_m: bool,
    /// The credential kind Claude Code should report for the profile
    /// (`api-request-route`); another gives a notice. Milestone T3 fills
    /// it.
    pub credential_label: Option<String>,
    /// Whether a step's stream reports the gate's notices as its first
    /// events ([`crate::ModelEvent::Notice`]); off, they wait for
    /// [`ClaudeSessionGate::take_notices`].
    pub report_notices: bool,
    /// The transport's endpoint key ([`EndpointKey::claude_session`]), which
    /// binds its seals.
    pub endpoint: EndpointKey,
    pub limits: StreamLimits,
    /// The step's watchdogs and caps (CT §8.2).
    pub step_limits: Limits,
    /// How long Claude Code has to finish after `message_stop`.
    pub post_stop_grace: Duration,
    /// The id messages from this route carry; the wire model when `None`.
    pub id: Option<String>,
    /// The chat's rejected seals, never replayed.
    pub seals: Option<Arc<SealMemory>>,
    /// Hears each step's `rate_limit_event` and a step that failed because
    /// Claude Code isn't signed in (CT §3.1, §11.3).
    pub observer: Option<Arc<dyn StepObserver>>,
    /// The kind of login the route serves (CT §3.1): a step refused for a
    /// setup token or a forced credential says so instead of asking to sign
    /// in, and the observer hears it as signed out only for Claude Code's
    /// own login (and when `None`).
    pub login_kind: Option<LoginKind>,
}

/// What a route hears from its steps besides their events: the daemon
/// keeps the plan's usage for `/login` and `/model`, and runs `claude auth
/// status` again after a signed-out step (CT §3.1, §11.3).
pub trait StepObserver: Send + Sync {
    /// A `rate_limit_event`, labels only. Returns the notice the step shows
    /// for it, if any: the observer decides how often one is shown.
    /// `notify` is false for a step whose events reach no one, a summary or
    /// a compaction ([`ClaudeSessionSettings::report_notices`] off): the
    /// observer keeps the usage and leaves the warning for a step that
    /// shows it.
    fn rate_limit(&self, info: &RateLimitInfo, notify: bool) -> Option<String>;
    /// The step failed as `Authentication`: Claude Code isn't signed in for
    /// the profile's config dir, or its login was refused. Not heard for a
    /// setup token or a forced credential ([`ClaudeSessionSettings::login_kind`]),
    /// which `claude auth status` can't tell changed.
    fn signed_out(&self);
}

impl ClaudeSessionSettings {
    /// Settings with the design defaults: the user's config dir, no setting
    /// sources, Claude Code's request records as the audit, the default
    /// watchdogs and caps, and no calibrated context lines.
    pub fn new(
        model: impl Into<String>,
        traits: ModelTraits,
        program: impl Into<PathBuf>,
        endpoint: EndpointKey,
        snapshot: Arc<EnvView>,
    ) -> Self {
        Self {
            model: model.into(),
            traits,
            effort: None,
            effort_knob: None,
            display: ThinkingDisplay::Summarized,
            max_output_tokens: None,
            api_window: None,
            program: program.into(),
            profile: Profile::UserConfig,
            setting_sources: SettingSources::None,
            audit: Audit::Records,
            cleanup_period_days: None,
            enabled_plugins: Vec::new(),
            snapshot,
            scrub: None,
            version: None,
            pinned: Vec::new(),
            calibrated: None,
            started: None,
            one_m: false,
            credential_label: None,
            report_notices: false,
            endpoint,
            limits: StreamLimits::default(),
            step_limits: Limits::default(),
            post_stop_grace: POST_STOP_GRACE,
            id: None,
            seals: None,
            observer: None,
            login_kind: None,
        }
    }
}

impl fmt::Debug for ClaudeSessionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeSessionSettings")
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("effort_knob", &self.effort_knob)
            .field("display", &self.display)
            .field("program", &self.program)
            .field("profile", &self.profile)
            .field("setting_sources", &self.setting_sources)
            .field("audit", &self.audit)
            .field("scrub", &self.scrub.is_some())
            .field("version", &self.version)
            .field("pinned", &self.pinned.len())
            .field("one_m", &self.one_m)
            .field("endpoint", &self.endpoint)
            .field("step_limits", &self.step_limits)
            .field("id", &self.id)
            .field("observer", &self.observer.is_some())
            .field("login_kind", &self.login_kind)
            .finish_non_exhaustive()
    }
}

/// What calibration recorded for a binary and model, which the audit
/// expects (CT §12.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Calibrated {
    /// Claude Code's SDK identity line; the first system block isn't
    /// checked without it.
    pub sdk_line: Option<String>,
    pub thinking_type: Option<String>,
    pub context_management: Option<Value>,
}

/// Streams Claude through Claude Code, one `claude -p` per request. Clones
/// share the host's directories, the gate and the settings.
#[derive(Clone)]
pub struct ClaudeSessionProvider {
    host: ClaudeSessionHost,
    settings: Arc<ClaudeSessionSettings>,
    gate: Option<ClaudeSessionGate>,
    gateway: Option<Arc<ClaudeConfig>>,
}

impl fmt::Debug for ClaudeSessionProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeSessionProvider")
            .field("model", &self.settings.model)
            .field("profile", &self.settings.profile)
            .finish_non_exhaustive()
    }
}

impl ClaudeSessionProvider {
    pub fn new(host: ClaudeSessionHost, settings: ClaudeSessionSettings) -> Self {
        Self {
            host,
            settings: Arc::new(settings),
            gate: None,
            gateway: None,
        }
    }

    /// Every step passes `gate` first (CT §12.2-§12.4).
    pub fn with_gate(mut self, gate: ClaudeSessionGate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Keep the configuration approved for this gateway across the
    /// catalog cache, permit queue and CLI calibration.
    pub fn with_gateway(mut self, config: Arc<ClaudeConfig>) -> Self {
        self.gateway = Some(config);
        self
    }

    async fn check_gateway(&self) -> Result<()> {
        let Some(config) = self.gateway.clone() else {
            return Ok(());
        };
        let snapshot = Arc::clone(&self.settings.snapshot);
        let current = tokio::task::spawn_blocking(move || {
            use quip_external_config::{Platform, RealFs, claude};
            claude::config_dir(&snapshot).is_ok_and(|dir| {
                config.still_current(&RealFs, &dir.path, Platform::current(), &snapshot)
            })
        })
        .await
        .unwrap_or(false);
        if current {
            Ok(())
        } else {
            Err(ModelError {
                provider_code: Some("claude.gateway_changed".into()),
                ..ModelError::new(
                    ErrorKind::Refused,
                    "Claude gateway settings changed. Recheck the provider in /login before continuing.",
                )
            })
        }
    }

    /// The same host and gate with other per-route settings.
    pub fn with_settings(&self, settings: ClaudeSessionSettings) -> Self {
        Self {
            host: self.host.clone(),
            settings: Arc::new(settings),
            gate: self.gate.clone(),
            gateway: self.gateway.clone(),
        }
    }

    pub fn gate(&self) -> Option<&ClaudeSessionGate> {
        self.gate.as_ref()
    }

    /// The `--model` argument: the wire id, with `[1m]` when the step asks
    /// for the 1M window.
    pub fn model_arg(&self) -> Cow<'_, str> {
        let model = &self.settings.model;
        if self.settings.one_m && !model.ends_with(ONE_M_SUFFIX) {
            Cow::Owned(format!("{model}{ONE_M_SUFFIX}"))
        } else {
            Cow::Borrowed(model)
        }
    }

    /// Encodes `request` with the settings' own context lines and version,
    /// as a step without a gate does.
    pub fn encode(&self, request: &CompletionRequest) -> Result<Encoded> {
        let settings = &self.settings;
        self.encode_with(request, &settings.pinned, settings.version.as_deref())
    }

    fn encode_with(
        &self,
        request: &CompletionRequest,
        pinned: &[AttachmentLine],
        version: Option<&str>,
    ) -> Result<Encoded> {
        let settings = &self.settings;
        let started_at_ms = i64::try_from(crate::wire::common::now_ms()).unwrap_or(i64::MAX);
        encode(
            request,
            &SessionPlan {
                model: &settings.model,
                endpoint: &settings.endpoint,
                cwd: self.host.neutral_cwd(),
                version,
                pinned,
                images: settings.traits.images,
                seals: settings.seals.as_deref(),
                limits: &settings.limits,
                started_at_ms,
            },
        )
    }

    pub fn settings(&self) -> &ClaudeSessionSettings {
        &self.settings
    }

    pub fn host(&self) -> &ClaudeSessionHost {
        &self.host
    }

    pub fn model(&self) -> &str {
        &self.settings.model
    }

    pub fn endpoint_key(&self) -> &EndpointKey {
        &self.settings.endpoint
    }

    /// How the model's images are charged, as on the direct path.
    pub fn image_tokens(&self) -> ImageTokenProfile {
        ImageTokenProfile::for_image_tier(self.settings.traits.image_tier)
            .unwrap_or(ImageTokenProfile::AnthropicHighRes)
    }

    /// The most output one request may ask for: the model's maximum capped
    /// by `CLAUDE_CODE_MAX_OUTPUT_TOKENS`.
    pub fn output_limit(&self) -> u64 {
        let maximum = self.settings.traits.max_output;
        self.settings
            .max_output_tokens
            .map_or(maximum, |cap| cap.min(maximum))
    }

    /// A request's output limit for an estimated input (EP §5.7), as on the
    /// direct path; it reaches Claude Code as
    /// `CLAUDE_CODE_MAX_OUTPUT_TOKENS` (CT §9).
    pub fn request_max_tokens(&self, input_tokens: u64) -> u64 {
        let window = self
            .settings
            .api_window
            .or(self.settings.traits.api_window)
            .unwrap_or(UNKNOWN_API_WINDOW);
        request_max_tokens(self.output_limit(), window, input_tokens).max(1)
    }

    /// The step's controls (CT §9), as on the direct path: the chat's
    /// effort, else `CLAUDE_CODE_EFFORT_LEVEL`'s, else the model's default,
    /// where the model takes one; the request's output limit capped by the
    /// model's; and the thinking display.
    pub fn controls(&self, request: &CompletionRequest) -> Controls {
        let settings = &self.settings;
        let effort = match settings
            .traits
            .thinking(settings.effort.as_deref(), settings.effort_knob.as_ref())
        {
            Thinking::Adaptive { effort } => effort,
            Thinking::Off | Thinking::Budget { .. } => None,
        };
        let limit = self.output_limit().max(1);
        let tokens = request
            .max_output_tokens
            .map_or(limit, u64::from)
            .clamp(1, limit);
        Controls {
            effort,
            max_output_tokens: u32::try_from(tokens).unwrap_or(u32::MAX),
            thinking_display: settings.display,
        }
    }

    /// Starts one step for `request`. Dropping the returned stream, or this
    /// future, cancels it: the group is killed and the step directory
    /// removed.
    pub async fn stream(&self, request: CompletionRequest) -> Result<ClaudeSessionStream> {
        let settings = &self.settings;
        self.check_gateway().await?;
        let (encoded, audit_mode, calibrated, gated, date) = match &self.gate {
            Some(gate) => {
                let prepared = gate.prepare(&self.host, settings).await?;
                let today = utc_date(crate::wire::common::now_ms());
                let started = settings.started.clone().unwrap_or_else(|| today.clone());
                let pinned = pinned_lines(&prepared.templates, &settings.model, &started, &today)?;
                let encoded = self.encode_with(&request, &pinned, Some(&prepared.version))?;
                let date = pinned_date(&pinned);
                let calibrated = Calibrated {
                    sdk_line: prepared.sdk_line.clone(),
                    thinking_type: prepared.thinking_type.clone(),
                    context_management: prepared.context_management.clone(),
                };
                let mode = if prepared.debug_log {
                    Audit::DebugLog
                } else {
                    settings.audit
                };
                (
                    encoded,
                    mode,
                    Some(calibrated),
                    Some((gate.clone(), prepared)),
                    date,
                )
            }
            None => (
                self.encode(&request)?,
                settings.audit,
                settings.calibrated.clone(),
                None,
                pinned_date(&settings.pinned),
            ),
        };
        let controls = self.controls(&request);
        let mut expectations = self.expectations(&encoded, &controls, calibrated.as_ref());
        expectations.date = date;
        let model_arg = self.model_arg();
        let launch = Launch {
            program: &settings.program,
            session: &encoded.session,
            resume_at_final: encoded.final_in_file,
            system_prompt: &encoded.system_prompt,
            model: &model_arg,
            controls: &controls,
            profile: settings.profile.clone(),
            setting_sources: settings.setting_sources,
            audit: audit_mode,
            cleanup_period_days: settings.cleanup_period_days,
            enabled_plugins: &settings.enabled_plugins,
            snapshot: &settings.snapshot,
        };
        // The CLI can read a different settings file after a slow
        // calibration. Check again before it sees the chat.
        if self.gate.is_some() {
            self.check_gateway().await?;
        }
        let mut process = self
            .host
            .launch(launch, settings.step_limits)
            .await
            .map_err(launch_error)?;
        // The user frame's uuid is the session's last line's, so the
        // request Claude Code builds from stdin is the one the file holds;
        // with the final message in the file, stdin's empty message is
        // another line.
        let uuid = encoded
            .session
            .entry_uuids
            .last()
            .copied()
            .filter(|_| !encoded.final_in_file)
            .unwrap_or_else(Uuid::new_v4);
        for frame in [protocol::initialize(), protocol::user(&encoded.stdin, uuid)] {
            match process.send(&frame).await {
                Ok(()) => {}
                // A watchdog killed the group: nothing of the step remains.
                Err(error @ (StepError::StartupTimeout(_) | StepError::IdleTimeout(_))) => {
                    return Err(step_error(error, false));
                }
                // claude stopped reading, which usually means it exited: its
                // stdout and standard error say why.
                Err(_) => break,
            }
        }
        let mapper = EventMapper::new(
            &settings.model,
            settings.endpoint.clone(),
            settings.limits.clone(),
        )
        .with_scrub(step_scrub(&settings.snapshot, settings.scrub.as_ref()));
        let notices = match (&self.gate, settings.report_notices) {
            (Some(gate), true) => gate
                .take_notices()
                .into_iter()
                .map(|notice| notice.to_string())
                .collect(),
            _ => Vec::new(),
        };
        let audit = StepAudit {
            expectations,
            mode: audit_mode,
            written: encoded.session.entry_uuids.len(),
            session_file: encoded.session.file_name.clone(),
            gate: gated,
        };
        Ok(ClaudeSessionStream::new(
            process,
            mapper,
            McpServer::new(&encoded.tools),
            (Arc::clone(&settings.snapshot), settings.scrub.clone()),
            settings.limits.clone(),
            settings.post_stop_grace,
        )
        .with_audit(&settings.model, Some(audit))
        .with_notices(notices)
        .with_observer(settings.observer.clone(), settings.report_notices)
        .with_login(settings.login_kind))
    }

    /// What the step should send (CT §12.1).
    fn expectations(
        &self,
        encoded: &Encoded,
        controls: &Controls,
        calibrated: Option<&Calibrated>,
    ) -> Expectations {
        let calibrated = calibrated.cloned().unwrap_or_default();
        let thinking_display = (calibrated.thinking_type.is_some()
            && controls.thinking_display == ThinkingDisplay::Summarized)
            .then(|| "summarized".to_owned());
        Expectations {
            model: self.settings.model.clone(),
            max_tokens: Some(u64::from(controls.max_output_tokens)),
            thinking_type: calibrated.thinking_type,
            thinking_display,
            context_management: calibrated.context_management,
            sdk_line: calibrated.sdk_line,
            system_prompt: encoded.system_prompt.clone(),
            // As Claude Code holds them after reading the MCP server's list.
            tools: encoded
                .tools
                .iter()
                .map(|tool| {
                    json!({"name": tool.name, "description": tool.description,
                        "input_schema": js_normalized(&tool.parameters)})
                })
                .collect(),
            messages: encoded.request_messages(),
            credential: self.settings.credential_label.clone(),
            date: None,
        }
    }
}

/// A step that couldn't start, as a model error.
fn launch_error(error: LaunchError) -> ModelError {
    match error {
        LaunchError::NoResumePoint => ModelError::new(
            ErrorKind::InvalidRequest,
            "the conversation has no message before its last to resume Claude Code at",
        ),
        LaunchError::StepDir(_) => ModelError::new(
            ErrorKind::Transport,
            format!("Quip couldn't prepare the claude-session step: {error}"),
        ),
        LaunchError::Start(io::ErrorKind::NotFound) => ModelError {
            provider_code: Some("claude.cli_missing".into()),
            ..ModelError::new(
                ErrorKind::Unsupported,
                "Claude Code's claude command wasn't found",
            )
        },
        LaunchError::Start(_) => ModelError::transient(
            ErrorKind::Transport,
            format!("Quip couldn't start Claude Code: {error}"),
            TransientCause::Connect,
        ),
        LaunchError::ScratchTooLong(_) => ModelError::new(
            ErrorKind::Unsupported,
            format!("Quip can't run Claude Code here: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_failures_map_to_kinds_that_say_what_to_do() {
        let missing = launch_error(LaunchError::Start(io::ErrorKind::NotFound));
        assert_eq!(missing.kind, ErrorKind::Unsupported);
        assert_eq!(missing.provider_code.as_deref(), Some("claude.cli_missing"));
        let denied = launch_error(LaunchError::Start(io::ErrorKind::PermissionDenied));
        assert_eq!(denied.kind, ErrorKind::Transport);
        assert_eq!(denied.transient, Some(TransientCause::Connect));
        assert_eq!(
            launch_error(LaunchError::NoResumePoint).kind,
            ErrorKind::InvalidRequest
        );
        let dir = launch_error(LaunchError::StepDir(io::ErrorKind::StorageFull));
        assert_eq!(dir.kind, ErrorKind::Transport);
        assert_eq!(dir.transient, None, "a full disk isn't retried");
        assert_eq!(
            launch_error(LaunchError::ScratchTooLong(120)).kind,
            ErrorKind::Unsupported
        );
    }
}
