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
//! Nothing routes here yet: selection, the one-time notice and the settings
//! are milestone T3's; the calibrated context lines, the version and the
//! projection profile come with milestone T2.

use super::{
    Audit, ClaudeSessionHost, Controls, Launch, LaunchError, Limits, POST_STOP_GRACE, Profile,
    StepError,
    encode::{SessionPlan, encode},
    protocol::{self, McpServer},
    stream::{ClaudeSessionStream, step_error, step_scrub},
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
use quip_external_config::{
    EnvView,
    claude::{
        knobs::{EffortKnob, request_max_tokens},
        transport::SettingSources,
    },
};
use quip_external_session::claude::write::AttachmentLine;
use std::{fmt, io, path::PathBuf, sync::Arc, time::Duration};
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
    /// The calibrated Claude Code version the session lines record.
    pub version: Option<String>,
    /// The calibrated context lines that open each session (CT §4.3).
    pub pinned: Vec<AttachmentLine>,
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
            endpoint,
            limits: StreamLimits::default(),
            step_limits: Limits::default(),
            post_stop_grace: POST_STOP_GRACE,
            id: None,
            seals: None,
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
            .field("endpoint", &self.endpoint)
            .field("step_limits", &self.step_limits)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Streams Claude through Claude Code, one `claude -p` per request. Clones
/// share the host's directories and the settings.
#[derive(Clone)]
pub struct ClaudeSessionProvider {
    host: ClaudeSessionHost,
    settings: Arc<ClaudeSessionSettings>,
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
        }
    }

    /// The same host with other per-route settings.
    pub fn with_settings(&self, settings: ClaudeSessionSettings) -> Self {
        Self::new(self.host.clone(), settings)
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
        let started_at_ms = i64::try_from(crate::wire::common::now_ms()).unwrap_or(i64::MAX);
        let encoded = encode(
            &request,
            &SessionPlan {
                model: &settings.model,
                endpoint: &settings.endpoint,
                cwd: self.host.neutral_cwd(),
                version: settings.version.as_deref(),
                pinned: &settings.pinned,
                images: settings.traits.images,
                seals: settings.seals.as_deref(),
                limits: &settings.limits,
                started_at_ms,
            },
        )?;
        let controls = self.controls(&request);
        let launch = Launch {
            program: &settings.program,
            session: &encoded.session,
            system_prompt: &encoded.system_prompt,
            model: &settings.model,
            controls: &controls,
            profile: settings.profile.clone(),
            setting_sources: settings.setting_sources,
            audit: settings.audit,
            cleanup_period_days: settings.cleanup_period_days,
            enabled_plugins: &settings.enabled_plugins,
            snapshot: &settings.snapshot,
        };
        let mut process = self
            .host
            .launch(launch, settings.step_limits)
            .await
            .map_err(launch_error)?;
        // The user frame's uuid is the session's last line's, so the
        // request Claude Code builds from stdin is the one the file holds.
        let uuid = encoded
            .session
            .entry_uuids
            .last()
            .copied()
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
        Ok(ClaudeSessionStream::new(
            process,
            mapper,
            McpServer::new(&encoded.tools),
            (Arc::clone(&settings.snapshot), settings.scrub.clone()),
            settings.limits.clone(),
            settings.post_stop_grace,
        )
        .with_model(&settings.model))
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
