//! Credential commands (EP §4.1.4, §4.2.5, §4.3.4, §4.4), behind the
//! `credentials` feature.
//!
//! Three kinds of command hand Quip a credential, each on the request path
//! only, never while a configuration is resolved or listed:
//!
//! | Kind | Program | `cwd` | Timeout | Reused for |
//! | --- | --- | --- | --- | --- |
//! | Claude Code's `apiKeyHelper` | `/bin/sh -c <helper>` | `$HOME` | 60 s | 5 minutes, or `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`, or until a JWT's `exp` |
//! | a Codex provider's `[auth]` command | `command` with `args` | the table's `cwd`, else `CODEX_HOME` | `timeout_ms` (5 s) | `refresh_interval_ms` (5 minutes; 0 for ever) |
//! | `ant auth print-credentials --access-token` | `ant` on `PATH` | `$HOME` | 30 s | 5 minutes, or until a JWT's `exp` |
//!
//! [`CommandSpec`] says how to run one; [`run`] runs it; a
//! [`CredentialCache`] keeps what it printed and runs it again when the
//! value is too old, its JWT has expired or an endpoint rejected it, one
//! process at a time per spec.
//!
//! Every run gets stdin from `/dev/null`, its own process group, which the
//! timeout kills whole, the snapshot's environment without the child-session
//! variables and with `PATH` cut to its absolute entries, and a cap of
//! 64 KiB on standard output, which is read straight into a buffer zeroed
//! on drop and becomes a [`Secret`]. Standard error is kept only for error
//! text: its first 4 KiB are scrubbed with the snapshot's secrets, the
//! resolution's and the command's own output, cut to 512 bytes, and one line
//! of that is shown. A process that exits calls [`stop_all`], which kills
//! the groups still running and refuses new runs, so a hung command can't
//! hold the exit.

mod cache;
mod run;

pub use cache::{Clock, CommandCredential, CredentialCache, Fresh, Runner, SystemClock};
pub use run::{CommandFailure, FailureKind, jwt_expiry, run, stop_all};

use crate::{EnvView, Secret, guidance, scrub::Scrubber};
use std::{
    collections::hash_map::RandomState,
    ffi::{OsStr, OsString},
    fmt,
    hash::{BuildHasher, Hash},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

/// The `ant` token's label in messages.
pub const ANT_LABEL: &str = "`ant auth print-credentials --access-token`";
/// Claude Code's default helper TTL.
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);
/// The variable that replaces [`DEFAULT_TTL`] for `apiKeyHelper`, in
/// milliseconds.
pub const HELPER_TTL_VARIABLE: &str = "CLAUDE_CODE_API_KEY_HELPER_TTL_MS";
/// A helper is stopped after this long [A: Claude Code documents only the
/// warning].
pub const HELPER_TIMEOUT: Duration = Duration::from_secs(60);
/// A request that waits this long for a helper says so.
pub const HELPER_WAIT_NOTICE: Duration = Duration::from_secs(10);
/// A refresh runs a helper at most this many times in a row before it gives
/// up (EP §4.2.5).
pub const HELPER_ATTEMPTS: u32 = 3;
/// Codex's default `timeout_ms`.
pub const CODEX_AUTH_TIMEOUT: Duration = Duration::from_millis(5_000);
/// Codex's default `refresh_interval_ms`.
pub const CODEX_AUTH_REFRESH: Duration = Duration::from_millis(300_000);
/// `ant` may refresh its token over the network first [A: the design gives
/// no figure].
pub const ANT_TIMEOUT: Duration = Duration::from_secs(30);
/// The `ant` arguments that print the current access token.
pub const ANT_ARGS: [&str; 3] = ["auth", "print-credentials", "--access-token"];
/// The most a credential command may print.
pub const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;
/// Standard error kept for error text, after scrubbing.
pub const MAX_STDERR_BYTES: usize = 512;
/// The `PATH` a command gets when the snapshot's has no absolute entry. An
/// empty `PATH` would search the working directory.
pub const FALLBACK_PATH: &str = "/usr/bin:/bin";

/// Which command a spec runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// Claude Code's `apiKeyHelper`.
    ClaudeHelper,
    /// A Codex provider's `[model_providers.<id>.auth]` command.
    CodexAuth,
    /// `ant auth print-credentials --access-token`, for an Anthropic
    /// profile.
    AntToken,
}

impl CommandKind {
    /// The name the chat's redactor gives the command's output.
    pub fn redaction_name(self) -> &'static str {
        match self {
            Self::ClaudeHelper => "apiKeyHelper",
            Self::CodexAuth => "auth.command",
            Self::AntToken => "ant",
        }
    }

    /// The response statuses that mean the endpoint rejected the value, so
    /// the command runs again and the request is sent once more: 401 and
    /// 403 for a helper, as in Claude Code, and 401 for the others, as in
    /// Codex.
    pub fn rerun_statuses(self) -> &'static [u16] {
        match self {
            Self::ClaudeHelper => &[401, 403],
            Self::CodexAuth | Self::AntToken => &[401],
        }
    }

    /// How many times a refresh runs the command in a row before it fails.
    pub fn attempts(self) -> u32 {
        match self {
            Self::ClaudeHelper => HELPER_ATTEMPTS,
            Self::CodexAuth | Self::AntToken => 1,
        }
    }

    /// Whether a value that is a JWT is refreshed once its `exp` passes.
    /// Codex refreshes by its interval only.
    pub fn honours_jwt_expiry(self) -> bool {
        matches!(self, Self::ClaudeHelper | Self::AntToken)
    }

    /// How long a request waits before saying it is waiting for the
    /// command, when it says so.
    pub fn wait_notice(self) -> Option<Duration> {
        (self == Self::ClaudeHelper).then_some(HELPER_WAIT_NOTICE)
    }
}

/// A spec's identity: two keyed digests of its kind, program, arguments,
/// working directory, environment, timeout and refresh, with keys drawn once
/// per process and never persisted. It holds no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandKey(u64, u64);

impl CommandKey {
    fn of(parts: &KeyParts<'_>) -> Self {
        static KEYS: OnceLock<(RandomState, RandomState)> = OnceLock::new();
        let (first, second) = KEYS.get_or_init(|| (RandomState::new(), RandomState::new()));
        Self(first.hash_one(parts), second.hash_one(parts))
    }
}

#[derive(Hash)]
struct KeyParts<'a> {
    kind: CommandKind,
    program: &'a str,
    args: Vec<&'a str>,
    cwd: &'a Path,
    env: Vec<(&'a OsStr, &'a OsStr)>,
    /// Two Codex providers can run one command with different
    /// `timeout_ms` and `refresh_interval_ms`; each keeps its own value.
    timeout: Duration,
    refresh: Option<Duration>,
}

/// How to run one credential command. Its `Debug` shows the kind and the
/// label only: the program, arguments and environment can hold secrets.
pub struct CommandSpec {
    kind: CommandKind,
    label: String,
    program: Secret,
    args: Vec<Secret>,
    cwd: PathBuf,
    env: EnvView,
    timeout: Duration,
    refresh: Option<Duration>,
    /// More values to scrub from standard error: the resolution's secrets.
    known: Vec<Secret>,
    key: CommandKey,
}

impl fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandSpec")
            .field("kind", &self.kind)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// Why a helper can't run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperRefusal {
    /// The helper's first word is a relative path with a `/`, which Quip,
    /// running helpers from `$HOME`, would resolve elsewhere than Claude
    /// Code does.
    Relative,
    /// The snapshot has no absolute `HOME` to run it in.
    NoHome,
}

impl CommandSpec {
    /// Claude Code's `apiKeyHelper` from `layer` (a label such as `user
    /// settings`), run as `/bin/sh -c <helper>` in `$HOME` (EP §4.2.5).
    /// `ttl` is [`helper_ttl`]'s. `known` are the resolution's secrets, for
    /// scrubbing.
    pub fn claude_helper(
        helper: &Secret,
        layer: &str,
        snapshot: &EnvView,
        ttl: Duration,
        known: &Scrubber<'_>,
    ) -> Result<Self, HelperRefusal> {
        if is_relative_helper(helper.value()) {
            return Err(HelperRefusal::Relative);
        }
        let home = crate::home_dir(snapshot).ok_or(HelperRefusal::NoHome)?;
        Ok(Self::new(
            CommandKind::ClaudeHelper,
            format!("apiKeyHelper in {layer}"),
            Secret::new("/bin/sh"),
            vec![Secret::new("-c"), helper.duplicate()],
            home,
            snapshot,
            HELPER_TIMEOUT,
            Some(ttl),
            known,
        ))
    }

    /// A Codex provider's `[auth]` command (EP §4.3.4), with Codex's
    /// program rule: an absolute path as it is, a path with a `/` under
    /// `cwd`, a bare name on `PATH`. `refresh` is `None` when
    /// `refresh_interval_ms` is 0.
    #[allow(clippy::too_many_arguments)]
    pub fn codex_auth(
        provider: &str,
        command: &Secret,
        args: &[Secret],
        cwd: PathBuf,
        timeout: Duration,
        refresh: Option<Duration>,
        snapshot: &EnvView,
        known: &Scrubber<'_>,
    ) -> Self {
        let path = Path::new(command.value());
        let program = if path.is_absolute() || path.components().count() <= 1 {
            command.duplicate()
        } else {
            Secret::from_string(cwd.join(path).to_string_lossy().into_owned())
        };
        Self::new(
            CommandKind::CodexAuth,
            format!("the auth command of model_providers.{provider}"),
            program,
            args.iter().map(Secret::duplicate).collect(),
            cwd,
            snapshot,
            timeout,
            refresh,
            known,
        )
    }

    /// `ant auth print-credentials --access-token` in `$HOME` (EP §4.4).
    /// `None` without an absolute `HOME`.
    pub fn ant(snapshot: &EnvView, known: &Scrubber<'_>) -> Option<Self> {
        let home = crate::home_dir(snapshot)?;
        Some(Self::new(
            CommandKind::AntToken,
            ANT_LABEL.to_owned(),
            Secret::new("ant"),
            ANT_ARGS.iter().map(|arg| Secret::new(arg)).collect(),
            home,
            snapshot,
            ANT_TIMEOUT,
            Some(DEFAULT_TTL),
            known,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        kind: CommandKind,
        label: String,
        program: Secret,
        args: Vec<Secret>,
        cwd: PathBuf,
        snapshot: &EnvView,
        timeout: Duration,
        refresh: Option<Duration>,
        known: &Scrubber<'_>,
    ) -> Self {
        Self {
            kind,
            label,
            program,
            args,
            cwd,
            env: child_env(snapshot),
            timeout,
            refresh,
            known: known
                .values()
                .iter()
                .map(|value| Secret::new(value))
                .collect(),
            key: CommandKey(0, 0),
        }
        .keyed()
    }

    /// `self` with its [`CommandKey`] computed from what it runs.
    fn keyed(mut self) -> Self {
        self.key = CommandKey::of(&KeyParts {
            kind: self.kind,
            program: self.program.value(),
            args: self.args.iter().map(Secret::value).collect(),
            cwd: &self.cwd,
            env: self.env.iter().collect(),
            timeout: self.timeout,
            refresh: self.refresh,
        });
        self
    }

    /// A copy with another timeout, for tests of the timeout itself.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.keyed()
    }

    pub fn kind(&self) -> CommandKind {
        self.kind
    }

    /// Where the command comes from, for messages: `apiKeyHelper in user
    /// settings`.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn key(&self) -> CommandKey {
        self.key
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The environment the command gets.
    pub fn env(&self) -> &EnvView {
        &self.env
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// How long a value is reused; `None` until an endpoint rejects it.
    pub fn refresh(&self) -> Option<Duration> {
        self.refresh
    }
}

/// A credential's value: fixed when the configuration was resolved, or
/// what a credential command prints when a request needs it.
pub enum CredentialValue {
    Fixed(Secret),
    Command(CommandCredential),
}

impl CredentialValue {
    /// The value when it is fixed.
    pub fn fixed(&self) -> Option<&Secret> {
        match self {
            Self::Fixed(secret) => Some(secret),
            Self::Command(_) => None,
        }
    }

    /// The command when one gives the value.
    pub fn command(&self) -> Option<&CommandCredential> {
        match self {
            Self::Fixed(_) => None,
            Self::Command(command) => Some(command),
        }
    }

    /// Moves a command onto `cache`'s shared entry, so every chat whose
    /// command is the same shares one value and one process.
    pub fn share(&mut self, cache: &CredentialCache) {
        if let Self::Command(command) = self {
            *command = cache.share(command);
        }
    }
}

impl fmt::Debug for CredentialValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fixed(_) => f.write_str("Fixed(..)"),
            Self::Command(command) => f.debug_tuple("Command").field(&command.label()).finish(),
        }
    }
}

/// The reason codes of a failed refresh, one per [`CommandKind`]: a request
/// error with one of them sent nothing.
pub const FAILURE_CODES: [&str; 3] = [
    guidance::CLAUDE_HELPER_FAILED.code,
    guidance::CODEX_AUTH_COMMAND_FAILED.code,
    guidance::CLAUDE_ANT_FAILED.code,
];

/// The reason code and guidance for a refresh that failed (EP §4.5): labels,
/// what went wrong and at most one scrubbed line of standard error.
pub fn failure_reason(spec: &CommandSpec, failure: &CommandFailure) -> (&'static str, String) {
    let detail = failure.to_string();
    let guidance = match spec.kind {
        CommandKind::ClaudeHelper => {
            let times = match failure.attempts {
                1 => "once".to_owned(),
                count => format!("{count} times in a row"),
            };
            return (
                guidance::CLAUDE_HELPER_FAILED.code,
                guidance::CLAUDE_HELPER_FAILED.render(&[
                    ("source", spec.label()),
                    ("times", &times),
                    ("detail", &detail),
                ]),
            );
        }
        CommandKind::CodexAuth => guidance::CODEX_AUTH_COMMAND_FAILED,
        CommandKind::AntToken => guidance::CLAUDE_ANT_FAILED,
    };
    // `the auth command of …` starts the sentence.
    let mut source = spec.label().to_owned();
    if let Some(first) = source.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    (
        guidance.code,
        guidance.render(&[("source", &source), ("detail", &detail)]),
    )
}

/// `apiKeyHelper`'s TTL: `CLAUDE_CODE_API_KEY_HELPER_TTL_MS` when it is a
/// whole number of milliseconds, else [`DEFAULT_TTL`]. 0 runs the helper
/// before every request.
pub fn helper_ttl(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(DEFAULT_TTL, Duration::from_millis)
}

/// Whether a helper's first word is a relative path with a `/`, such as
/// `./get-key` or `bin/key`. Quotes around it don't change that; `~/` and
/// `$VAR/` start a path the shell makes absolute.
pub fn is_relative_helper(helper: &str) -> bool {
    let word = helper
        .trim_start()
        .split(char::is_whitespace)
        .next()
        .unwrap_or_default()
        .trim_start_matches(['"', '\'']);
    word.contains('/') && !word.starts_with(['/', '~', '$'])
}

/// The snapshot without the child-session variables, with `PATH` cut to
/// its absolute entries ([`sanitized_path`]).
pub fn child_env(snapshot: &EnvView) -> EnvView {
    let mut env = EnvView::from_vars(
        snapshot
            .iter()
            .filter(|(name, _)| !crate::spawn::is_child_session_variable(name))
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let path = sanitized_path(snapshot.get_os("PATH").unwrap_or_default());
    env = env.with("PATH", path);
    env
}

/// `PATH` without empty, `.` and other relative entries, which would search
/// a folder a repository controls; [`FALLBACK_PATH`] when nothing is left.
pub fn sanitized_path(path: &OsStr) -> OsString {
    let kept: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|entry| entry.is_absolute())
        .collect();
    if kept.is_empty() {
        return OsString::from(FALLBACK_PATH);
    }
    std::env::join_paths(kept).unwrap_or_else(|_| OsString::from(FALLBACK_PATH))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_helpers_are_the_ones_with_a_slash_that_isnt_rooted() {
        for helper in ["./get-key", "bin/key --flag", "  \"./quoted\" x", "'../up'"] {
            assert!(is_relative_helper(helper), "{helper}");
        }
        for helper in [
            "/usr/local/bin/get-key",
            "get-key",
            "~/bin/key",
            "$HOME/bin/key",
            "echo a/b",
            "op read op://vault/item",
        ] {
            assert!(!is_relative_helper(helper), "{helper}");
        }
    }

    #[test]
    fn path_keeps_only_absolute_entries() {
        let path = |text: &str| sanitized_path(OsStr::new(text));
        assert_eq!(path("/a:.:/b::bin:./x:/c"), OsString::from("/a:/b:/c"));
        assert_eq!(path(""), OsString::from(FALLBACK_PATH));
        assert_eq!(path(".:bin:"), OsString::from(FALLBACK_PATH));
    }

    #[test]
    fn ttl_reads_whole_milliseconds() {
        assert_eq!(helper_ttl(None), DEFAULT_TTL);
        assert_eq!(helper_ttl(Some("1500")), Duration::from_millis(1500));
        assert_eq!(helper_ttl(Some("0")), Duration::ZERO);
        assert_eq!(helper_ttl(Some("soon")), DEFAULT_TTL);
        assert_eq!(helper_ttl(Some("-1")), DEFAULT_TTL);
    }

    #[test]
    fn the_key_follows_every_part_and_debug_shows_none() {
        let env = EnvView::from_vars([("HOME", "/home/u"), ("PATH", "/bin")]);
        let scrubber = Scrubber::default();
        let spec = |helper: &str, env: &EnvView| {
            CommandSpec::claude_helper(
                &Secret::new(helper),
                "user settings",
                env,
                DEFAULT_TTL,
                &scrubber,
            )
            .unwrap()
        };
        let a = spec("get-key QUIP-SECRET-ARG-123456", &env);
        assert_eq!(a.key(), spec("get-key QUIP-SECRET-ARG-123456", &env).key());
        assert_ne!(a.key(), spec("get-key other", &env).key());
        let other_env = env.clone().with("TOKEN", "x");
        assert_ne!(
            a.key(),
            spec("get-key QUIP-SECRET-ARG-123456", &other_env).key()
        );
        let debug = format!("{a:?}");
        assert!(!debug.contains("QUIP-SECRET-ARG"), "{debug}");
        assert!(debug.contains("apiKeyHelper in user settings"));
        assert_eq!(a.cwd(), Path::new("/home/u"));
        assert_eq!(a.timeout(), HELPER_TIMEOUT);
    }
}
