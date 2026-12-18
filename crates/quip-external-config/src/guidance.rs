//! Reason codes and the exact guidance text every surface renders.
//!
//! `<…>` marks a substituted label (a path, a profile label, a directory, a
//! variable name or a host), never a value read from configuration. The
//! texts of the provider codes are EP §4.5's, word for word.

/// A reason code and its guidance template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guidance {
    pub code: &'static str,
    pub text: &'static str,
}

impl Guidance {
    /// Replaces each `<key>` with its label.
    pub fn render(&self, substitutions: &[(&str, &str)]) -> String {
        let mut text = self.text.to_owned();
        for (key, value) in substitutions {
            text = text.replace(&format!("<{key}>"), value);
        }
        text
    }
}

/// `CODEX_HOME` is set but names no directory.
pub const CODEX_HOME_MISSING: Guidance = Guidance {
    code: "codex.home_missing",
    text: "CODEX_HOME is set to <path>, which doesn't exist.",
};

/// A legacy Codex profile blocks Codex itself, so it blocks every Codex
/// target. Each surface appends its own sentence.
pub const CODEX_LEGACY_PROFILE: Guidance = Guidance {
    code: "codex.legacy_profile",
    text: "<file> sets profile = \"<name>\" (or a [profiles.<name>] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to <CODEX_HOME>/<name>.config.toml and remove the legacy line.",
};

/// The provider surface's sentence after [`CODEX_LEGACY_PROFILE`].
pub const CODEX_LEGACY_PROFILE_PROVIDER: &str =
    "To use it in Quip, set [providers.codex] profile = \"<name>\".";

/// The interchange export surface's sentence after [`CODEX_LEGACY_PROFILE`].
pub const CODEX_LEGACY_PROFILE_EXPORT: &str =
    "Export again after fixing it; until then `codex resume` would fail too.";

/// Claude Code is signed in with a claude.ai subscription. Shown only when
/// the Claude-session transport doesn't serve it, so it says how to use
/// Claude without that transport.
pub const CLAUDE_SUBSCRIPTION: Guidance = Guidance {
    code: "claude.subscription",
    text: "Claude Code is signed in with a Claude subscription, which Quip can use only through the Claude-session transport. To use Claude in Quip without it, set an API key (ANTHROPIC_API_KEY), sign in with `ant auth login` (Console billing), or point ANTHROPIC_BASE_URL at a gateway that holds its own API credentials.",
};

/// `CLAUDE_CODE_OAUTH_TOKEN` is the only credential. Shown only when the
/// Claude-session transport doesn't serve it.
pub const CLAUDE_SETUP_TOKEN: Guidance = Guidance {
    code: "claude.setup_token",
    text: "CLAUDE_CODE_OAUTH_TOKEN is a Claude subscription token, which Quip can use only through the Claude-session transport. To use Claude in Quip without it, set ANTHROPIC_API_KEY or sign in with `ant auth login`.",
};

/// A credential starts with `sk-ant-oat`.
pub const CLAUDE_OAUTH_SHAPED_TOKEN: Guidance = Guidance {
    code: "claude.oauth_shaped_token",
    text: "The credential from <source> looks like a Claude subscription token, and Quip doesn't send those anywhere. Use a Console API key or `ant auth login` instead.",
};

/// A Console key stored by Claude Code's `/login`.
pub const CLAUDE_KEYCHAIN_KEY: Guidance = Guidance {
    code: "claude.keychain_key",
    text: "Claude Code keeps this API key in its own credential store, which Quip doesn't read. Export it as ANTHROPIC_API_KEY or add it to the env block of <config dir>/settings.json.",
};

/// Bedrock, Vertex, Foundry or Claude Platform on AWS.
pub const CLAUDE_CLOUD_PROVIDER: Guidance = Guidance {
    code: "claude.cloud_provider",
    text: "Claude Code is set to use <Bedrock/Vertex/Foundry> (<variable>). Quip doesn't support that provider yet. Set ANTHROPIC_API_KEY or ANTHROPIC_BASE_URL to use Claude in Quip.",
};

/// No credential in the environment or the settings.
pub const CLAUDE_NO_USABLE_CREDENTIAL: Guidance = Guidance {
    code: "claude.no_usable_credential",
    text: "Quip found no Claude credential it can use in this chat's environment or your Claude settings. Set ANTHROPIC_API_KEY, or ANTHROPIC_BASE_URL with ANTHROPIC_AUTH_TOKEN for a gateway. Run `quip provider check claude` for details.",
};

/// `claude auth status` reports no credential either.
pub const CLAUDE_NONE: Guidance = Guidance {
    code: "claude.none",
    text: "Claude Code has no credentials Quip can use. Set ANTHROPIC_API_KEY, or ANTHROPIC_BASE_URL and ANTHROPIC_AUTH_TOKEN for a gateway.",
};

/// `apiKeyHelper` would fill a slot (slices 1-2). Since slice 3 Quip runs
/// the helper, and no resolution gives this code.
pub const CLAUDE_HELPER_NOT_YET: Guidance = Guidance {
    code: "claude.helper_not_yet",
    text: "Claude Code gets its key from apiKeyHelper (<layer>), which this version of Quip doesn't run yet. Set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN in this environment to use Claude in Quip.",
};

/// An Anthropic profile or federation (slices 1-2). Since slice 3 Quip takes
/// its token from `ant`, and no resolution gives this code.
pub const CLAUDE_PROFILE_NOT_YET: Guidance = Guidance {
    code: "claude.profile_not_yet",
    text: "Claude Code uses an Anthropic profile (<source>), which this version of Quip doesn't support yet. Set ANTHROPIC_API_KEY to use Claude in Quip.",
};

/// A relative `apiKeyHelper` (slice 3).
pub const CLAUDE_HELPER_RELATIVE: Guidance = Guidance {
    code: "claude.helper_relative",
    text: "apiKeyHelper in <layer> is a relative path. Quip runs helpers from your home directory; use an absolute path.",
};

/// An Anthropic profile without the `ant` CLI (slice 3).
pub const CLAUDE_ANT_MISSING: Guidance = Guidance {
    code: "claude.ant_missing",
    text: "Claude Code uses an Anthropic profile (<source>), but the `ant` CLI was not found on PATH. Install it or set ANTHROPIC_API_KEY.",
};

/// `ANTHROPIC_FEDERATION_RULE_ID` without the organization or the identity
/// token the SDKs also need for workload identity federation (slice 3).
pub const CLAUDE_FEDERATION_INCOMPLETE: Guidance = Guidance {
    code: "claude.federation_incomplete",
    text: "ANTHROPIC_FEDERATION_RULE_ID is set (<source>), but workload identity federation also needs <missing>, so Quip can't tell which credential Claude Code would use. Set <missing>, or remove ANTHROPIC_FEDERATION_RULE_ID.",
};

/// An Anthropic profile whose settings Quip can't read, so it can't tell
/// where the profile sends requests (slice 3, EP §4.4). `<file>` is the
/// settings file or how the profile was chosen; `<problem>` says what is
/// wrong, never what the file holds.
pub const CLAUDE_PROFILE_UNREADABLE: Guidance = Guidance {
    code: "claude.profile_unreadable",
    text: "Quip can't use the Anthropic profile settings in <file>: <problem>. Quip doesn't know where that profile sends requests; fix the profile, or set ANTHROPIC_BASE_URL to its endpoint.",
};

/// An Anthropic profile on disk while `claude auth status` gave no answer:
/// Claude Code uses its claude.ai login ahead of such a profile, so Quip
/// can't tell which one it would use (EP §4.2.4 step 3). `<detail>` is the
/// check's scrubbed error.
pub const CLAUDE_PROFILE_UNCONFIRMED: Guidance = Guidance {
    code: "claude.profile_unconfirmed",
    text: "Claude Code uses <source> only when it isn't signed in to claude.ai, and Quip couldn't ask it which login it uses (<detail>). Set ANTHROPIC_PROFILE to that profile's name to use it in both, or fix `claude auth status --json` and try again.",
};

/// `apiKeyHelper` or `ant` without an absolute `HOME` to run it in (slice
/// 3).
pub const CLAUDE_COMMAND_NO_HOME: Guidance = Guidance {
    code: "claude.command_no_home",
    text: "Quip runs <source> from your home directory, but HOME isn't set to an absolute path in this chat's environment.",
};

/// `apiKeyHelper` failed every run of one refresh (slice 3, EP §4.2.5).
/// `<detail>` is what went wrong and at most one scrubbed line of its
/// standard error.
pub const CLAUDE_HELPER_FAILED: Guidance = Guidance {
    code: "claude.helper_failed",
    text: "<source> failed <times> (<detail>). Quip runs it again on your next message; fix the helper, or set ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN in this environment.",
};

/// `ant auth print-credentials --access-token` failed (slice 3, EP §4.4).
pub const CLAUDE_ANT_FAILED: Guidance = Guidance {
    code: "claude.ant_failed",
    text: "`ant auth print-credentials --access-token` failed (<detail>). Run `ant auth login` to sign in again, or set ANTHROPIC_API_KEY.",
};

/// Project credential keys waiting for an approval (slice 4).
pub const CLAUDE_PROJECT_CREDENTIALS_PENDING: Guidance = Guidance {
    code: "claude.project_credentials_pending",
    text: "Project Claude settings in <dir> set <keys>. Approve them in the Quip TUI (/model) or with `quip provider approve claude --cwd <dir>` in a terminal.",
};

/// A non-first-party host answered with subscription headers (EP §4.1.7).
pub const CLAUDE_SUBSCRIPTION_GATEWAY: Guidance = Guidance {
    code: "claude.subscription_gateway",
    text: "<host> appears to serve a subscription login upstream; Quip supports gateways that hold their own API credentials.",
};

/// A Codex provider's URL is the ChatGPT backend (EP §4.1.7).
pub const CODEX_CHATGPT_BACKEND: Guidance = Guidance {
    code: "codex.chatgpt_backend",
    text: "The Codex provider <id> points at the ChatGPT backend (<host>), which only Codex may use. Point a provider at the OpenAI API or a gateway that holds its own API credentials.",
};

/// A Codex credential is a ChatGPT access token (EP §4.1.7).
pub const CODEX_CHATGPT_TOKEN: Guidance = Guidance {
    code: "codex.chatgpt_token",
    text: "The credential from <source> is a ChatGPT login token, which only Codex may use. Use an OpenAI API key instead.",
};

/// Codex is signed in with ChatGPT (an explicit `codex login status`).
pub const CODEX_CHATGPT: Guidance = Guidance {
    code: "codex.chatgpt",
    text: "Codex is signed in with ChatGPT. ChatGPT logins belong to Codex and can't be used by Quip. To use Codex models in Quip, set CODEX_API_KEY to an OpenAI API key, or configure a Codex provider with env_key.",
};

/// The provider needs the Codex login and Quip found no credential.
pub const CODEX_NEEDS_CODEX_LOGIN: Guidance = Guidance {
    code: "codex.needs_codex_login",
    text: "The Codex provider <id> uses your Codex login, which Quip can't use. Set CODEX_API_KEY to an OpenAI API key, or configure a provider with env_key. Run `quip provider check codex` for details.",
};

/// Codex keeps an API key in its own store (`codex login status`).
pub const CODEX_API_KEY_LOGIN: Guidance = Guidance {
    code: "codex.api_key_login",
    text: "Codex keeps its API key in its own credential store, which Quip doesn't read. Export the key as CODEX_API_KEY (Codex uses it too), or define a provider with env_key in <CODEX_HOME>/config.toml.",
};

/// Codex is signed in with an access token (`codex login status`).
pub const CODEX_TOKEN_LOGIN: Guidance = Guidance {
    code: "codex.token_login",
    text: "Codex is signed in with an access token that only Codex can use. Set CODEX_API_KEY or configure a provider with env_key.",
};

/// Codex isn't signed in (`codex login status` exits 1).
pub const CODEX_NOT_LOGGED_IN: Guidance = Guidance {
    code: "codex.not_logged_in",
    text: "Codex isn't signed in and the provider <id> needs an OpenAI login. Set CODEX_API_KEY or configure a provider with env_key.",
};

/// Amazon Bedrock or Google Cloud.
pub const CODEX_CLOUD_PROVIDER: Guidance = Guidance {
    code: "codex.cloud_provider",
    text: "The Codex provider <id> uses <Bedrock/GCP>, which Quip doesn't support yet.",
};

/// The provider's `env_key` is not set. `<env_key_instructions>` is the
/// provider's own text, cleaned of control characters.
pub const CODEX_MISSING_ENV_KEY: Guidance = Guidance {
    code: "codex.missing_env_key",
    text: "The Codex provider <id> reads its key from <VAR>, which isn't set in this chat's environment. <env_key_instructions>",
};

/// An `[auth]` command (slices 1-2). Since slice 3 Quip runs the command,
/// and no resolution gives this code.
pub const CODEX_AUTH_COMMAND_NOT_YET: Guidance = Guidance {
    code: "codex.auth_command_not_yet",
    text: "The Codex provider <id> gets its key from an auth command, which this version of Quip doesn't run yet. Set <env_key or CODEX_API_KEY> in this environment.",
};

/// A provider's `[auth]` command failed (slice 3, EP §4.3.4). Codex would
/// get no token from it either.
pub const CODEX_AUTH_COMMAND_FAILED: Guidance = Guidance {
    code: "codex.auth_command_failed",
    text: "<source> failed (<detail>), so Quip has no token to send. Codex would fail the same way; fix the command in your Codex configuration.",
};

/// A `wire_api` other than `responses`.
pub const CODEX_WIRE_API: Guidance = Guidance {
    code: "codex.wire_api",
    text: "The Codex provider <id> uses wire_api = <value>, which Quip doesn't support.",
};

/// A Responses Lite or code-mode-only model (EP §5.3.4).
pub const CODEX_MODEL_NOT_DRIVABLE: Guidance = Guidance {
    code: "codex.model_not_drivable",
    text: "<slug> uses a Codex tool format Quip doesn't support yet. Choose another model, or set [providers.codex] untested_models = true to try it.",
};

/// Codex 0.175 refuses to start with its configuration: a file it can't
/// read or parse, or a key of the wrong type (batch E7 review). `<error>`
/// is the labels-only `ConfigError`.
pub const CODEX_CONFIG_ERROR: Guidance = Guidance {
    code: "codex.config_error",
    text: "Quip can't use Codex's configuration: <error>. Codex refuses to start with a file it can't parse or a key of the wrong type, so Quip uses nothing from it until that is fixed.",
};

/// The selected provider id is neither built in nor defined by a readable
/// layer; Codex refuses it too (batch E7).
pub const CODEX_PROVIDER_NOT_FOUND: Guidance = Guidance {
    code: "codex.provider_not_found",
    text: "The Codex provider <id> is not defined in any Codex configuration Quip can read, and Codex refuses to start with it too. Define [model_providers.<id>] or choose another model_provider.",
};

/// A provider table Codex 0.175 refuses (batch E7).
pub const CODEX_PROVIDER_INVALID: Guidance = Guidance {
    code: "codex.provider_invalid",
    text: "Codex refuses the configuration of the provider <id>: <problem>. Quip can't use it either.",
};

/// A provider's base URL that is not an http or https URL (batch E7).
pub const CODEX_BASE_URL_INVALID: Guidance = Guidance {
    code: "codex.base_url_invalid",
    text: "The base URL of the Codex provider <id> (<source>) is not an http or https URL, so Quip can't use it.",
};

/// A credential would go to a non-loopback host without TLS (EP §5.1).
pub const CODEX_PLAIN_HTTP: Guidance = Guidance {
    code: "codex.plain_http",
    text: "credential sent without TLS to <host>",
};

/// Quip's `[providers.codex] profile` names a file that doesn't exist, which
/// Codex reads as empty (batch E7).
pub const CODEX_PROFILE_MISSING: Guidance = Guidance {
    code: "codex.profile_missing",
    text: "[providers.codex] profile = \"<name>\" selects <file>, which doesn't exist; Codex reads it as empty",
};

/// A non-first-party Responses host answered with Codex's subscription
/// rate-limit headers (EP §4.1.7).
pub const CODEX_SUBSCRIPTION_GATEWAY: Guidance = Guidance {
    code: "codex.subscription_gateway",
    text: "<host> appears to serve a subscription login upstream; Quip supports gateways that hold their own API credentials.",
};

/// The Codex pipe would serve the route, but the user's daemon isn't
/// running for this `CODEX_HOME` (CP §3.3). Quip never starts it.
pub const CODEX_PIPE_DAEMON_NOT_RUNNING: Guidance = Guidance {
    code: "codex.pipe_daemon_not_running",
    text: "Codex's app-server daemon isn't running for <CODEX_HOME>. Start it with `codex app-server daemon start`, then try again.",
};

/// The daemon's control socket failed the checks Codex's own clients make
/// (CP §3.3, §16). `<reason>` is the failed check, a label.
pub const CODEX_PIPE_SOCKET_UNTRUSTED: Guidance = Guidance {
    code: "codex.pipe_socket_untrusted",
    text: "Quip won't use the Codex daemon socket for <CODEX_HOME>: <reason>. Codex's own clients refuse such a socket too.",
};

/// The sentence after the guidance of a login the Codex pipe could serve
/// while `[providers.codex.pipe] enabled = false` (CP §3.4).
pub const CODEX_PIPE_AVAILABLE: Guidance = Guidance {
    code: "codex.pipe_available",
    text: "Quip can use your Codex login through the Codex pipe; set `[providers.codex.pipe] enabled = true` to allow it.",
};

/// `transport = "codex-pipe"` with the pipe turned off.
pub const CODEX_PIPE_OFF: Guidance = Guidance {
    code: "codex.pipe_off",
    text: "[providers.codex] transport = \"codex-pipe\" asks for the Codex pipe, but [providers.codex.pipe] enabled = false turns it off.",
};

/// The sentence after the guidance of a login the Codex pipe could serve
/// while Quip's `[providers.codex] profile` is set: Codex 0.175's
/// `thread/start` takes no profile, so the daemon's threads would ignore it.
pub const CODEX_PIPE_PROFILE_HINT: Guidance = Guidance {
    code: "codex.pipe_profile",
    text: "The Codex pipe can't apply [providers.codex] profile, since Codex's daemon takes no profile per thread; remove profile to let Quip use your Codex login through the pipe.",
};

/// `transport = "codex-pipe"` with Quip's `[providers.codex] profile` set.
pub const CODEX_PIPE_PROFILE: Guidance = Guidance {
    code: "codex.pipe_profile",
    text: "[providers.codex] transport = \"codex-pipe\" asks for the Codex pipe, but the pipe can't apply [providers.codex] profile, since Codex's daemon takes no profile per thread. Remove profile to use the pipe.",
};

/// The sentence after an opt-in kind's guidance when the Claude-session
/// transport could serve it but isn't turned on for it (CT §3.2).
pub const CLAUDE_SESSION_AVAILABLE: Guidance = Guidance {
    code: "claude.session_available",
    text: "Quip can use your Claude Code login through the Claude-session transport; see `quip provider session claude`.",
};

/// The sentence after an eligible kind's guidance when the kill switch
/// turned the Claude-session transport off (CT §3.2, §3.3).
pub const CLAUDE_SESSION_OFF: Guidance = Guidance {
    code: "claude.session_off",
    text: "The Claude-session transport, which can use your Claude Code login, is off: [providers.claude.session] enabled = \"off\". See `quip provider session claude` to turn it on.",
};

/// A Claude-session transport that loads user settings, which it doesn't by
/// default, because a credential, endpoint or transport variable comes from
/// their env block, or their `apiKeyHelper` fills a slot (CT §3.1, §3.4).
pub const CLAUDE_SESSION_USER_SETTINGS: Guidance = Guidance {
    code: "claude.session_user_settings",
    text: "<variable> comes from your Claude Code user settings, so the Claude-session transport loads them, with hooks and plugins turned off.",
};

/// The one-time notice of a subscription login on the Claude-session
/// transport (CT §3.3, §16): what the transport does, whose usage it draws
/// on, the terms consideration with its two policy links, and the switch.
/// It never blocks the request. `<usage>` is the kind's sentence.
pub const CLAUDE_SESSION_NOTICE: Guidance = Guidance {
    code: "claude.session_notice",
    text: "Quip is using your Claude Code login (<login>, <config dir>) through the Claude-session transport: each model request runs one `claude -p` with Quip's own prompt and tools, for inference only, and Claude Code runs no tools and keeps no history. <usage> Anthropic's Claude Code legal and compliance page says subscription sign-in \"is designed to support ordinary use of Claude Code and other native Anthropic applications\" and that third-party developers may not \"route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users\"; whether that covers your own use of Quip is for you to judge: https://code.claude.com/docs/en/legal-and-compliance and https://code.claude.com/docs/en/agent-sdk/overview. To turn it off, set [providers.claude.session] enabled = \"off\" (for example with `quip settings edit`); it applies from the chat's next model request.",
};

/// [`CLAUDE_SESSION_NOTICE`]'s `<usage>` for a claude.ai login.
pub const CLAUDE_SESSION_USAGE_SUBSCRIPTION: &str =
    "Its requests count against your Claude plan's usage limits.";

/// [`CLAUDE_SESSION_NOTICE`]'s `<usage>` for `CLAUDE_CODE_OAUTH_TOKEN`.
pub const CLAUDE_SESSION_USAGE_SETUP_TOKEN: &str = "Its requests count against the usage limits of the Claude plan CLAUDE_CODE_OAUTH_TOKEN belongs to.";

/// A Claude-session step was refused for its login (CT §11.1); the daemon
/// asks `claude auth status` again before the next route (CT §3.1).
pub const CLAUDE_SESSION_NOT_SIGNED_IN: Guidance = Guidance {
    code: "claude.session_not_signed_in",
    text: "Claude Code isn't signed in for this chat's config dir. Run `claude` in a terminal and sign in, then retry. Quip doesn't sign in for you.",
};

/// A Claude-session step with `CLAUDE_CODE_OAUTH_TOKEN` was refused for its
/// login (CT §11.1): signing in to Claude Code doesn't help, since the token
/// comes first.
pub const CLAUDE_SESSION_TOKEN_REFUSED: Guidance = Guidance {
    code: "claude.session_token_refused",
    text: "Claude refused CLAUDE_CODE_OAUTH_TOKEN, which may have expired or been revoked. Run `claude setup-token` for a new token and set it, or unset CLAUDE_CODE_OAUTH_TOKEN so Claude Code uses its own login, then retry.",
};

/// A step of a usable credential the Claude-session transport serves only
/// because `transport = "claude-session"` forces it was refused (CT §11.1).
pub const CLAUDE_SESSION_CREDENTIAL_REFUSED: Guidance = Guidance {
    code: "claude.session_credential_refused",
    text: "The endpoint refused the credential Claude Code sent for this chat, through the Claude-session transport that [providers.claude] transport = \"claude-session\" forces. Check that credential with `quip provider check claude`, then retry.",
};

/// A gateway rejected the credential the CLI selected for this chat.
pub const CLAUDE_SESSION_GATEWAY_REFUSED: Guidance = Guidance {
    code: CLAUDE_SESSION_CREDENTIAL_REFUSED.code,
    text: "The gateway refused the credential Claude Code sent for this chat. Check the gateway and credential source with `quip provider show claude`, then retry.",
};

/// The Claude-session transport would serve the login, but `claude` isn't
/// on the chat's `PATH`.
pub const CLAUDE_CLI_MISSING: Guidance = Guidance {
    code: "claude.cli_missing",
    text: "The Claude-session transport runs Claude Code's `claude` command, which isn't on this chat's PATH. Install Claude Code, or start Quip from a shell whose PATH finds it.",
};

/// `ANTHROPIC_BASE_URL` is not an http or https URL.
pub const CLAUDE_BASE_URL_INVALID: Guidance = Guidance {
    code: "claude.base_url_invalid",
    text: "ANTHROPIC_BASE_URL from <source> is not an http or https URL, so Quip can't use it.",
};

/// A credential would go to a non-loopback host without TLS (EP §5.1).
pub const CLAUDE_PLAIN_HTTP: Guidance = Guidance {
    code: "claude.plain_http",
    text: "credential sent without TLS to <host>",
};

/// `ANTHROPIC_CUSTOM_HEADERS` tries to set a credential or framing header.
pub const CLAUDE_HEADER_REFUSED: Guidance = Guidance {
    code: "claude.header_refused",
    text: "ANTHROPIC_CUSTOM_HEADERS may not set <name>; Quip ignores that header",
};

/// A malformed `ANTHROPIC_CUSTOM_HEADERS` line.
pub const CLAUDE_HEADER_INVALID: Guidance = Guidance {
    code: "claude.header_invalid",
    text: "line <line> of ANTHROPIC_CUSTOM_HEADERS is not a valid Name: value header; Quip ignores it",
};

/// Project `.claude/settings*.json` files hold keys Quip does not apply yet.
pub const CLAUDE_PROJECT_SETTINGS_IGNORED: Guidance = Guidance {
    code: "claude.project_settings_ignored",
    text: "Project Claude settings in <dir> are not used by Quip yet",
};

/// A `.codex/config.toml` project layer exists in a folder Codex does not
/// trust, so Codex ignores it too.
pub const CODEX_PROJECT_UNTRUSTED: Guidance = Guidance {
    code: "codex.project_untrusted",
    text: "<file> is ignored because Codex does not trust <dir>",
};

/// Codex configuration Quip cannot read may apply.
pub const CODEX_MANAGED_MAY_APPLY: Guidance = Guidance {
    code: "codex.managed_may_apply",
    text: "managed Codex configuration may apply",
};

/// macOS managed preferences or the managed-settings drop-in folder exist.
/// Quip reads neither.
pub const CLAUDE_MANAGED_MAY_APPLY: Guidance = Guidance {
    code: "claude.managed_may_apply",
    text: "<source> may hold managed Claude Code settings, which Quip can't read",
};

/// `forceLoginMethod` in a settings layer.
pub const CLAUDE_FORCE_LOGIN_METHOD: Guidance = Guidance {
    code: "claude.force_login_method",
    text: "<layer> sets forceLoginMethod = <value>, which limits how Claude Code signs in; Quip uses only the credentials it can read",
};

/// `allowedProviders` in a settings layer.
pub const CLAUDE_ALLOWED_PROVIDERS: Guidance = Guidance {
    code: "claude.allowed_providers",
    text: "<layer> sets allowedProviders = <list>, which Quip doesn't apply yet",
};

/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` is set.
pub const CLAUDE_MANAGED_BY_HOST: Guidance = Guidance {
    code: "claude.managed_by_host",
    text: "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST is set, so provider, credential and model-name settings from Claude settings files are ignored, as Claude Code ignores them",
};

/// A managed `availableModels` does not allow the requested model.
pub const CLAUDE_MODEL_NOT_AVAILABLE: Guidance = Guidance {
    code: "claude.model_not_available",
    text: "<model> is not in availableModels in managed settings, so Quip uses <fallback>",
};

/// `CLAUDE_CODE_DISABLE_1M_CONTEXT` lowered a chat's stored ceiling.
pub const CLAUDE_CONTEXT_LOWERED: Guidance = Guidance {
    code: "claude.context_lowered",
    text: "context lowered to 200K: CLAUDE_CODE_DISABLE_1M_CONTEXT is set",
};

/// A configuration layer could not be parsed and was skipped, as the CLIs
/// skip it.
pub const CONFIG_LAYER_IGNORED: Guidance = Guidance {
    code: "config.layer_ignored",
    text: "<error>; layer ignored.",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_substitutes_every_occurrence() {
        let text = CODEX_LEGACY_PROFILE.render(&[
            ("file", "~/.codex/config.toml"),
            ("name", "work"),
            ("CODEX_HOME", "~/.codex"),
        ]);
        assert_eq!(
            text,
            "~/.codex/config.toml sets profile = \"work\" (or a [profiles.work] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to ~/.codex/work.config.toml and remove the legacy line."
        );
        assert_eq!(
            CODEX_HOME_MISSING.render(&[("path", "/x")]),
            "CODEX_HOME is set to /x, which doesn't exist."
        );
    }
}
