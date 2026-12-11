//! One step's command line, environment and settings overlay (CT §5.2,
//! §5.3).
//!
//! Everything here is a pure function of its inputs. Nothing secret or
//! large goes on the command line: the system prompt and the overlay are
//! files in the step directory, the session is a path, and the only other
//! values are the model id, a uuid and fixed flags. Credentials reach
//! `claude` only through the environment it inherits from the chat's
//! snapshot, never through a file or an argument Quip writes.

use crate::wire::anthropic::model::ThinkingDisplay;
use quip_external_config::{EnvView, claude::transport::SettingSources};
use serde_json::{Map, Value, json};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// The name of Quip's in-process MCP server, which serves Quip's tools over
/// the control protocol (CT §5.4, §7).
pub const MCP_SERVER: &str = "quip";

/// `--mcp-config`'s value: one `sdk` server, so no second process starts.
pub const MCP_CONFIG: &str = r#"{"mcpServers":{"quip":{"type":"sdk","name":"quip"}}}"#;

/// Variables never passed to a step (CT §5.3): the ones a Claude Code
/// session sets for the processes it starts, which would make `claude`
/// think it runs inside that session, and the ones that change its
/// protocol. The design's list, plus the session variables Claude Code
/// 2.1.341 sets for its children that the spike's driver also removed.
pub const REMOVED_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
    "CLAUDE_EFFORT",
    "CLAUDE_PLUGIN_DATA",
    "CLAUDE_PLUGIN_ROOT",
    "CLAUDE_PROJECT_DIR",
    "CLAUDE_ENV_FILE",
    "CLAUDE_CODE_SIMPLE",
];

/// Prefixes of further removed variables: `CLAUDE_CODE_CHILD_*`, and
/// Strap's unattended-retry mode, `CLAUDE_CODE_RETRY_WATCHDOG*`.
pub const REMOVED_PREFIXES: &[&str] = &["CLAUDE_CODE_CHILD_", "CLAUDE_CODE_RETRY_WATCHDOG"];

/// Whether `name` is never passed to a step.
pub fn is_removed(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        REMOVED_VARIABLES.contains(&name)
            || REMOVED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
    })
}

/// The snapshot variables a calibration step keeps (CT §12.2). Everything
/// else, every credential variable among it, is left out.
/// `CLAUDE_CODE_SHELL` overrides the shell Claude Code detects, which its
/// `environment` line names.
pub const CALIBRATION_KEPT: &[&str] = &["PATH", "SHELL", "LANG", "CLAUDE_CODE_SHELL"];

/// The snapshot variables Claude Code's `environment` line depends on:
/// a model's calibration is kept per their values ([`super::calibration_key`]).
pub const SHELL_VARIABLES: &[&str] = &["SHELL", "CLAUDE_CODE_SHELL"];

/// The key a calibration step sends to Quip's loopback server: a dummy,
/// never a credential.
pub const CALIBRATION_API_KEY: &str = "quip-calibration-not-a-key";

/// How Claude Code's own request records are kept for the audit (CT §12.1,
/// `[providers.claude.session] audit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Audit {
    /// Persistence on: Claude Code appends its request records to the
    /// session file it resumed.
    #[default]
    Records,
    /// `--no-session-persistence --debug-file <step>/debug.log`.
    DebugLog,
}

/// Where Claude Code finds its configuration and login (CT §3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Profile {
    /// The user's own config dir: the snapshot's `CLAUDE_CONFIG_DIR`, or
    /// none, with the real `HOME`. Claude Code finds its own login there.
    UserConfig,
    /// A Quip-owned config dir under Quip's state, with the real `HOME`.
    Isolated { config_dir: PathBuf },
    /// A fresh config dir and `HOME`, a dummy key and Quip's loopback
    /// Messages server; only [`CALIBRATION_KEPT`] of the snapshot.
    Calibration {
        home: PathBuf,
        config_dir: PathBuf,
        base_url: String,
    },
}

/// The per-request controls (CT §5.3, §9): the effort and the output limit
/// reach Claude Code through variables, the thinking display as
/// `--thinking-display`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Controls {
    /// The effort sent as `output_config.effort`: the chat's, else
    /// `CLAUDE_CODE_EFFORT_LEVEL`'s, else the model's default, as on the
    /// direct path. `None` sends no effort.
    pub effort: Option<String>,
    /// EP §5.7's `request_output_tokens`, Claude Code's `max_tokens`.
    pub max_output_tokens: u32,
    /// `[providers.claude] thinking_display`. With `omitted` Claude Code
    /// 2.1.341 sends its own display, `updates`.
    pub thinking_display: ThinkingDisplay,
}

/// The step's control variables (CT §5.3), in a fixed order. They go both
/// in the overlay's `env` block and in the process environment, because
/// some may be read before settings load. `cc_tmp` is the step's scratch
/// directory, its `CLAUDE_CODE_TMPDIR` and its `XDG_RUNTIME_DIR`: Claude
/// Code 2.1.341 binds its messaging socket in `$XDG_RUNTIME_DIR/cc-socks/`
/// when that is set, ahead of `CLAUDE_CODE_TMPDIR`, so a Linux session's
/// runtime directory would otherwise get it.
pub fn control_variables(controls: &Controls, cc_tmp: &Path) -> Vec<(&'static str, String)> {
    let mut variables = vec![("CLAUDE_CODE_EFFORT_LEVEL", "auto".to_owned())];
    if let Some(effort) = &controls.effort {
        variables.push((
            "CLAUDE_CODE_EXTRA_BODY",
            json!({"output_config": {"effort": effort}}).to_string(),
        ));
    }
    variables.push((
        "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
        controls.max_output_tokens.to_string(),
    ));
    for (name, value) in [
        ("ENABLE_TOOL_SEARCH", "false"),
        ("DISABLE_AUTO_COMPACT", "1"),
        ("DISABLE_COMPACT", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ("DISABLE_AUTOUPDATER", "1"),
        ("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1"),
        ("CLAUDE_CODE_MAX_RETRIES", "0"),
        ("CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH", "100000"),
        ("CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS", "1"),
        ("CLAUDE_AGENT_SDK_MCP_NO_PREFIX", "1"),
        ("CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK", "1"),
        ("CLAUDE_CODE_DISABLE_REFUSAL_RETRY", "1"),
        ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
        ("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1"),
        ("CLAUDE_CODE_DISABLE_POLICY_SKILLS", "1"),
        ("CLAUDE_CODE_STARTUP_FAILURE_RESULTS", "1"),
        // No `<total_tokens>N tokens left</total_tokens>` budget line, which
        // 2.1.341 adds for Haiku 5.5 and the 4.6 models after the context
        // lines, each user turn and each tool result: Quip's conversation
        // carries no budget, and the line would change the messages.
        ("CLAUDE_CODE_TOTAL_TOKENS_REMINDER", "off"),
        // The date Claude Code compares with the pinned date line is the
        // local one; in UTC it is the date Quip writes (CT §4.3).
        ("TZ", "UTC"),
    ] {
        variables.push((name, value.to_owned()));
    }
    variables.push(("CLAUDE_CODE_TMPDIR", cc_tmp.display().to_string()));
    variables.push(("XDG_RUNTIME_DIR", cc_tmp.display().to_string()));
    variables
}

/// The step's whole environment: the profile's base, with every removed
/// variable gone, then the profile's own variables, then `control`. The
/// child gets exactly this, nothing inherited from Quip's daemon.
pub fn environment(
    snapshot: &EnvView,
    profile: &Profile,
    control: &[(&'static str, String)],
) -> Vec<(OsString, OsString)> {
    let mut variables: Vec<(OsString, OsString)> = match profile {
        Profile::UserConfig | Profile::Isolated { .. } => snapshot
            .iter()
            .filter(|(name, _)| !is_removed(name))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        Profile::Calibration { .. } => CALIBRATION_KEPT
            .iter()
            .filter_map(|&name| {
                snapshot
                    .get_os(name)
                    .map(|value| (OsString::from(name), value.to_owned()))
            })
            .collect(),
    };
    let mut set = |name: &str, value: OsString| {
        variables.retain(|(existing, _)| existing != name);
        variables.push((name.into(), value));
    };
    match profile {
        Profile::UserConfig => {}
        Profile::Isolated { config_dir } => {
            set("CLAUDE_CONFIG_DIR", config_dir.into());
        }
        Profile::Calibration {
            home,
            config_dir,
            base_url,
        } => {
            set("HOME", home.into());
            set("CLAUDE_CONFIG_DIR", config_dir.into());
            set("ANTHROPIC_BASE_URL", base_url.into());
            set("ANTHROPIC_API_KEY", CALIBRATION_API_KEY.into());
        }
    }
    for (name, value) in control {
        set(name, value.into());
    }
    variables
}

/// The settings overlay, `--settings <step>/overlay.json` (CT §5.3). It
/// never holds a credential: its `env` block is the control variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overlay {
    /// The user's effective `cleanupPeriodDays`, from managed and user
    /// settings; left out when unset.
    pub cleanup_period_days: Option<u64>,
    /// The plugins the user's settings enable, each set to `false`. Only a
    /// step that loads user settings lists any.
    pub disabled_plugins: Vec<String>,
    /// The control variables.
    pub env: Vec<(&'static str, String)>,
}

impl Overlay {
    pub fn to_json(&self) -> Value {
        let mut overlay = Map::new();
        overlay.insert("disableAllHooks".into(), Value::Bool(true));
        overlay.insert("autoMemoryEnabled".into(), Value::Bool(false));
        if let Some(days) = self.cleanup_period_days {
            overlay.insert("cleanupPeriodDays".into(), days.into());
        }
        if !self.disabled_plugins.is_empty() {
            let plugins: Map<String, Value> = self
                .disabled_plugins
                .iter()
                .map(|plugin| (plugin.clone(), Value::Bool(false)))
                .collect();
            overlay.insert("enabledPlugins".into(), Value::Object(plugins));
        }
        let env: Map<String, Value> = self
            .env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), Value::String(value.clone())))
            .collect();
        overlay.insert("env".into(), Value::Object(env));
        Value::Object(overlay)
    }

    /// The file's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(&self.to_json()).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }
}

/// The files and values one step's command line names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepArgs<'a> {
    /// The session file in the step directory.
    pub session_file: &'a Path,
    /// The uuid of the line before the final user line.
    pub resume_at: Uuid,
    pub overlay_file: &'a Path,
    pub system_file: &'a Path,
    /// Where `--debug-file` points with [`Audit::DebugLog`].
    pub debug_file: &'a Path,
    /// The exact wire id, never an alias.
    pub model: &'a str,
    pub thinking_display: ThinkingDisplay,
    pub setting_sources: SettingSources,
    pub audit: Audit,
}

/// The arguments after the program (CT §5.2): fixed flags, three paths in
/// the step directory, a uuid and the model id.
pub fn args(step: &StepArgs<'_>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::with_capacity(40);
    let mut push = |values: &[&OsStr]| args.extend(values.iter().map(|value| value.to_os_string()));
    push(&[
        "-p".as_ref(),
        "--input-format".as_ref(),
        "stream-json".as_ref(),
        "--output-format".as_ref(),
        "stream-json".as_ref(),
        "--verbose".as_ref(),
        "--include-partial-messages".as_ref(),
        "--resume".as_ref(),
        step.session_file.as_os_str(),
        "--resume-session-at".as_ref(),
        step.resume_at.to_string().as_ref(),
        "--setting-sources".as_ref(),
        match step.setting_sources {
            SettingSources::None => "",
            SettingSources::User => "user",
        }
        .as_ref(),
        "--settings".as_ref(),
        step.overlay_file.as_os_str(),
        "--strict-mcp-config".as_ref(),
        "--mcp-config".as_ref(),
        MCP_CONFIG.as_ref(),
        "--tools".as_ref(),
        "".as_ref(),
        "--permission-mode".as_ref(),
        "default".as_ref(),
        "--permission-prompt-tool".as_ref(),
        "stdio".as_ref(),
        "--max-turns".as_ref(),
        "1".as_ref(),
        "--system-prompt-file".as_ref(),
        step.system_file.as_os_str(),
        "--model".as_ref(),
        step.model.as_ref(),
        "--thinking-display".as_ref(),
        step.thinking_display.as_str().as_ref(),
        "--disable-slash-commands".as_ref(),
    ]);
    if step.audit == Audit::DebugLog {
        push(&[
            "--no-session-persistence".as_ref(),
            "--debug-file".as_ref(),
            step.debug_file.as_os_str(),
        ]);
    }
    args
}

/// Every literal flag and value [`args`] writes; the rest of a command line
/// is the model, a uuid and paths in the step directory.
#[cfg(test)]
pub(crate) const FIXED_ARGUMENTS: &[&str] = &[
    "-p",
    "--input-format",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--resume",
    "--resume-session-at",
    "--setting-sources",
    "",
    "user",
    "--settings",
    "--strict-mcp-config",
    "--mcp-config",
    MCP_CONFIG,
    "--tools",
    "--permission-mode",
    "default",
    "--permission-prompt-tool",
    "stdio",
    "--max-turns",
    "1",
    "--system-prompt-file",
    "--model",
    "--thinking-display",
    "summarized",
    "omitted",
    "--disable-slash-commands",
    "--no-session-persistence",
    "--debug-file",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn names(variables: &[(OsString, OsString)]) -> Vec<String> {
        let mut names: Vec<String> = variables
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn value<'a>(variables: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
        variables
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.as_os_str())
    }

    fn step_args<'a>(audit: Audit, sources: SettingSources) -> StepArgs<'a> {
        StepArgs {
            session_file: Path::new(
                "/s/claude-session/run/i/step-1/s/0b6e1f9e-1f5e-4c45-9d36-8a3a1d0f3e01.jsonl",
            ),
            resume_at: Uuid::parse_str("5d1f0a0e-5b54-4f3f-8b0a-1f1d0b9c2a77").unwrap(),
            overlay_file: Path::new("/s/claude-session/run/i/step-1/overlay.json"),
            system_file: Path::new("/s/claude-session/run/i/step-1/system.txt"),
            debug_file: Path::new("/s/claude-session/run/i/step-1/debug.log"),
            model: "claude-opus-5-5",
            thinking_display: ThinkingDisplay::Summarized,
            setting_sources: sources,
            audit,
        }
    }

    #[test]
    fn the_command_line_is_the_designs_fixed_flag_set() {
        let args = args(&step_args(Audit::Records, SettingSources::None));
        let golden = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--resume",
            "/s/claude-session/run/i/step-1/s/0b6e1f9e-1f5e-4c45-9d36-8a3a1d0f3e01.jsonl",
            "--resume-session-at",
            "5d1f0a0e-5b54-4f3f-8b0a-1f1d0b9c2a77",
            "--setting-sources",
            "",
            "--settings",
            "/s/claude-session/run/i/step-1/overlay.json",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{"quip":{"type":"sdk","name":"quip"}}}"#,
            "--tools",
            "",
            "--permission-mode",
            "default",
            "--permission-prompt-tool",
            "stdio",
            "--max-turns",
            "1",
            "--system-prompt-file",
            "/s/claude-session/run/i/step-1/system.txt",
            "--model",
            "claude-opus-5-5",
            "--thinking-display",
            "summarized",
            "--disable-slash-commands",
        ];
        assert_eq!(args, golden.map(OsString::from));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--bare" || arg == "--safe-mode")
        );
    }

    /// User settings, the debug log and the thinking display change only
    /// their own flags.
    #[test]
    fn user_sources_and_the_debug_log_change_only_their_flags() {
        let records = args(&step_args(Audit::Records, SettingSources::None));
        let user = args(&step_args(Audit::Records, SettingSources::User));
        let at = records
            .iter()
            .position(|arg| arg == "--setting-sources")
            .unwrap()
            + 1;
        assert_eq!(user[at], "user");
        let mut expected = records.clone();
        expected[at] = "user".into();
        assert_eq!(user, expected);

        let omitted = args(&StepArgs {
            thinking_display: ThinkingDisplay::Omitted,
            ..step_args(Audit::Records, SettingSources::None)
        });
        let at = records
            .iter()
            .position(|arg| arg == "--thinking-display")
            .unwrap()
            + 1;
        assert_eq!(records[at], "summarized");
        let mut expected = records.clone();
        expected[at] = "omitted".into();
        assert_eq!(omitted, expected);

        let debug = args(&step_args(Audit::DebugLog, SettingSources::None));
        assert_eq!(debug[..records.len()], records[..]);
        assert_eq!(
            debug[records.len()..],
            [
                "--no-session-persistence",
                "--debug-file",
                "/s/claude-session/run/i/step-1/debug.log"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn the_control_variables_are_the_designs_table() {
        let controls = Controls {
            effort: Some("high".into()),
            max_output_tokens: 32_000,
            ..Controls::default()
        };
        let variables = control_variables(&controls, Path::new("/step/cc-tmp"));
        let rendered: Vec<String> = variables
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        assert_eq!(
            rendered,
            [
                "CLAUDE_CODE_EFFORT_LEVEL=auto",
                r#"CLAUDE_CODE_EXTRA_BODY={"output_config":{"effort":"high"}}"#,
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS=32000",
                "ENABLE_TOOL_SEARCH=false",
                "DISABLE_AUTO_COMPACT=1",
                "DISABLE_COMPACT=1",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1",
                "DISABLE_AUTOUPDATER=1",
                "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK=1",
                "CLAUDE_CODE_MAX_RETRIES=0",
                "CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH=100000",
                "CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS=1",
                "CLAUDE_AGENT_SDK_MCP_NO_PREFIX=1",
                "CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK=1",
                "CLAUDE_CODE_DISABLE_REFUSAL_RETRY=1",
                "CLAUDE_CODE_DISABLE_CLAUDE_MDS=1",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1",
                "CLAUDE_CODE_DISABLE_FILE_MENTIONS=1",
                "CLAUDE_CODE_DISABLE_POLICY_SKILLS=1",
                "CLAUDE_CODE_STARTUP_FAILURE_RESULTS=1",
                "CLAUDE_CODE_TOTAL_TOKENS_REMINDER=off",
                "TZ=UTC",
                "CLAUDE_CODE_TMPDIR=/step/cc-tmp",
                "XDG_RUNTIME_DIR=/step/cc-tmp",
            ]
        );
        let without = control_variables(&Controls::default(), Path::new("/t"));
        assert!(
            !without
                .iter()
                .any(|(name, _)| *name == "CLAUDE_CODE_EXTRA_BODY")
        );
    }

    /// A chat snapshot as Quip's daemon might capture it inside a Claude Code
    /// session, with sentinel values.
    fn snapshot() -> EnvView {
        EnvView::from_vars([
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/u"),
            ("SHELL", "/bin/zsh"),
            ("LANG", "en_US.UTF-8"),
            ("TERM", "xterm"),
            ("ANTHROPIC_API_KEY", "sk-ant-api03-SENTINEL-not-a-key"),
            ("ANTHROPIC_AUTH_TOKEN", "SENTINEL-bearer"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-SENTINEL"),
            ("ANTHROPIC_BASE_URL", "https://gateway.example/anthropic"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude-work"),
            ("CLAUDE_CODE_MAX_RETRIES", "7"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_SESSION_ID", "x"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CLAUDE_CODE_MESSAGING_SOCKET", "/tmp/s"),
            ("CLAUDE_CODE_MESSAGING_TOKEN", "SENTINEL-messaging"),
            ("CLAUDE_CODE_EXECPATH", "/x"),
            ("CLAUDE_PID", "1"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CODE_CHILD_NOTES_DIR", "/n"),
            ("CLAUDE_CODE_SESSION_ATTENDED", "1"),
            ("CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", "1"),
            ("CLAUDE_EFFORT", "max"),
            ("CLAUDE_PLUGIN_DATA", "/p"),
            ("CLAUDE_PLUGIN_ROOT", "/p"),
            ("CLAUDE_PROJECT_DIR", "/repo"),
            ("CLAUDE_ENV_FILE", "/e"),
            ("CLAUDE_CODE_SIMPLE", "1"),
            ("CLAUDE_CODE_RETRY_WATCHDOG", "1"),
            ("CLAUDE_CODE_RETRY_WATCHDOG_MS", "5"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ])
    }

    fn controls() -> Vec<(&'static str, String)> {
        control_variables(
            &Controls {
                effort: Some("low".into()),
                max_output_tokens: 4096,
                ..Controls::default()
            },
            Path::new("/state/claude-session/run/i/step-1/cc-tmp"),
        )
    }

    fn control_names() -> Vec<String> {
        controls()
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect()
    }

    #[test]
    fn the_user_config_profile_keeps_the_snapshot_without_session_variables() {
        let env = environment(&snapshot(), &Profile::UserConfig, &controls());
        let mut expected: Vec<String> = [
            "PATH",
            "HOME",
            "SHELL",
            "LANG",
            "TERM",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CONFIG_DIR",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain(control_names())
        .collect();
        expected.sort();
        assert_eq!(names(&env), expected);
        // The user's own config dir and credentials pass unchanged; Quip's
        // control values win over the snapshot's, the session's runtime
        // directory included.
        assert_eq!(
            value(&env, "CLAUDE_CONFIG_DIR").unwrap(),
            "/home/u/.claude-work"
        );
        assert_eq!(value(&env, "HOME").unwrap(), "/home/u");
        assert_eq!(value(&env, "CLAUDE_CODE_MAX_RETRIES").unwrap(), "0");
        assert_eq!(
            value(&env, "CLAUDE_CODE_TMPDIR").unwrap(),
            "/state/claude-session/run/i/step-1/cc-tmp"
        );
        assert_eq!(
            value(&env, "XDG_RUNTIME_DIR").unwrap(),
            "/state/claude-session/run/i/step-1/cc-tmp"
        );
    }

    #[test]
    fn the_isolated_profile_points_claude_at_quips_config_dir() {
        let config = PathBuf::from("/state/claude-session/config");
        let env = environment(
            &snapshot(),
            &Profile::Isolated {
                config_dir: config.clone(),
            },
            &controls(),
        );
        assert_eq!(
            names(&env),
            names(&environment(&snapshot(), &Profile::UserConfig, &controls()))
        );
        assert_eq!(value(&env, "CLAUDE_CONFIG_DIR").unwrap(), config);
        assert_eq!(value(&env, "HOME").unwrap(), "/home/u");
        assert_eq!(
            value(&env, "CLAUDE_CODE_OAUTH_TOKEN").unwrap(),
            "sk-ant-oat01-SENTINEL",
            "a setup token reaches claude through the inherited environment"
        );
    }

    #[test]
    fn the_calibration_profile_keeps_no_credential_and_names_the_loopback() {
        let env = environment(
            &snapshot(),
            &Profile::Calibration {
                home: "/cal/home".into(),
                config_dir: "/cal/config".into(),
                base_url: "http://127.0.0.1:4242".into(),
            },
            &controls(),
        );
        let mut expected: Vec<String> = [
            "PATH",
            "SHELL",
            "LANG",
            "HOME",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_KEY",
        ]
        .map(str::to_owned)
        .into_iter()
        .chain(control_names())
        .collect();
        expected.sort();
        assert_eq!(names(&env), expected);
        assert_eq!(value(&env, "HOME").unwrap(), "/cal/home");
        assert_eq!(value(&env, "CLAUDE_CONFIG_DIR").unwrap(), "/cal/config");
        assert_eq!(
            value(&env, "ANTHROPIC_BASE_URL").unwrap(),
            "http://127.0.0.1:4242"
        );
        assert_eq!(
            value(&env, "ANTHROPIC_API_KEY").unwrap(),
            CALIBRATION_API_KEY
        );
        assert!(
            env.iter()
                .all(|(_, value)| !value.to_string_lossy().contains("SENTINEL")),
            "no snapshot credential reaches calibration"
        );
        // A shell override reaches calibration, as Claude Code's
        // environment line names the shell it picks.
        let env = environment(
            &snapshot().with("CLAUDE_CODE_SHELL", "/opt/bin/bash"),
            &Profile::Calibration {
                home: "/cal/home".into(),
                config_dir: "/cal/config".into(),
                base_url: "http://127.0.0.1:4242".into(),
            },
            &controls(),
        );
        assert_eq!(value(&env, "CLAUDE_CODE_SHELL").unwrap(), "/opt/bin/bash");
    }

    #[test]
    fn no_removed_variable_survives_any_profile() {
        for profile in [
            Profile::UserConfig,
            Profile::Isolated {
                config_dir: "/c".into(),
            },
            Profile::Calibration {
                home: "/h".into(),
                config_dir: "/c".into(),
                base_url: "http://127.0.0.1:1".into(),
            },
        ] {
            let env = environment(&snapshot(), &profile, &controls());
            for (name, _) in &env {
                assert!(!is_removed(name), "{profile:?} keeps {name:?}");
            }
            let mut unique = names(&env);
            unique.dedup();
            assert_eq!(unique.len(), env.len(), "each variable once");
        }
    }

    #[test]
    fn the_overlay_holds_the_controls_and_never_a_credential() {
        let overlay = Overlay {
            cleanup_period_days: Some(90),
            disabled_plugins: vec!["formatter@market".into(), "linter@market".into()],
            env: controls(),
        };
        let value = overlay.to_json();
        assert_eq!(value["disableAllHooks"], true);
        assert_eq!(value["autoMemoryEnabled"], false);
        assert_eq!(value["cleanupPeriodDays"], 90);
        assert_eq!(
            value["enabledPlugins"],
            json!({"formatter@market": false, "linter@market": false})
        );
        let env = value["env"].as_object().unwrap();
        assert_eq!(env.len(), controls().len());
        for (name, setting) in controls() {
            assert_eq!(env[name], setting);
        }
        let bare = Overlay {
            env: controls(),
            ..Overlay::default()
        }
        .to_json();
        assert!(bare.get("cleanupPeriodDays").is_none());
        assert!(bare.get("enabledPlugins").is_none());
        let text = String::from_utf8(overlay.to_bytes()).unwrap();
        assert!(!text.contains("SENTINEL") && !text.contains("sk-ant"));
    }

    /// Nothing secret or large goes on the command line: every value is a
    /// fixed flag, a path in the step directory, the uuid or the model id,
    /// whatever the system prompt, the environment or the overlay hold.
    /// Every argument is a fixed flag or value, the model, the uuid, or one
    /// of the four step paths, so nothing else can reach the command line
    /// however long the paths are; the fixed part stays under 1 KiB. The
    /// same check runs on a prepared command under a long home in
    /// `process::tests`.
    #[test]
    fn no_secret_or_large_value_goes_on_the_command_line() {
        let step = step_args(Audit::DebugLog, SettingSources::User);
        let args = args(&step);
        let env = environment(&snapshot(), &Profile::UserConfig, &controls());
        let paths = [
            step.session_file,
            step.overlay_file,
            step.system_file,
            step.debug_file,
        ];
        let resume_at = step.resume_at.to_string();
        let fixed = args
            .iter()
            .filter(|arg| !paths.contains(&Path::new(arg)))
            .map(|arg| arg.len())
            .sum::<usize>();
        assert!(fixed < 1024, "the fixed command line is {fixed} bytes");
        for arg in &args {
            assert!(
                FIXED_ARGUMENTS.contains(&arg.to_str().unwrap())
                    || arg == step.model
                    || *arg == *resume_at
                    || paths.contains(&Path::new(arg)),
                "{arg:?} is not a fixed flag, the model, the uuid or a step path"
            );
            let arg = arg.to_string_lossy();
            for (name, value) in &env {
                let value = value.to_string_lossy();
                if value.len() >= 8 && name != "PATH" {
                    assert!(!arg.contains(&*value), "{name:?} is on the command line");
                }
            }
            assert!(!arg.contains("SENTINEL") && !arg.contains("sk-ant"));
            assert!(!arg.contains("output_config") && !arg.contains("disableAllHooks"));
        }
    }
}
