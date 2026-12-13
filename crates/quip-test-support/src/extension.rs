//! A fake native extension: [`ExtensionScript`], a generated POSIX shell
//! program that speaks the newline-delimited JSON protocol of
//! `quip_tools::extension` (hello, describe, tool invocations, commands,
//! cancellation and shutdown).
//!
//! The frames are literal JSON, so this module needs no Quip crate beyond
//! the base features; the self-tests decode every frame with the protocol's
//! own codec, so a protocol change fails those tests rather than a build.

use crate::{
    ledger::shell_quote,
    script::{self, Common, Entry},
};
use serde_json::{Value, json};
use std::path::PathBuf;

/// The protocol revision the fake selects unless told otherwise.
pub const PROTOCOL: u32 = 1;

/// The ledger entry the fake writes when the host asks it to shut down.
/// Tool and command entries cannot take this form: tool names allow only
/// letters, digits, `_` and `-`, and command entries start with `/`.
pub const SHUTDOWN_ENTRY: &str = "(shutdown)";

/// The description every fake tool and command advertises.
const DESCRIPTION: &str = "Fixture tool";

/// How the fake answers one tool invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum InvokeBehavior {
    /// A successful result with this output.
    Output(String),
    /// Exit with this status without answering.
    Exit(i32),
    /// Never answer, but keep reading, so a `cancel` is still acknowledged
    /// and the end of input still ends the fake.
    Hang,
    /// Stop reading input for a minute, so only a signal ends the fake within
    /// a test's bounds.
    Stall,
    /// Write the first half of a result line, then exit with status 0.
    TruncatedLine,
    /// Write a line that is not JSON, then keep reading.
    NonJson,
    /// A well-formed result whose output holds at least this many bytes.
    Oversized(usize),
    /// A well-formed result for another request ID.
    WrongId,
}

impl InvokeBehavior {
    fn shell(&self) -> String {
        let result = |output: &str| json!({"type": "tool_result", "output": output});
        match self {
            Self::Output(output) => script::print_with_id(&result(output)),
            Self::Exit(status) => format!("exit {status}\n"),
            Self::Hang => ":\n".into(),
            Self::Stall => script::STALL.into(),
            Self::TruncatedLine => script::print_truncated(&result("truncated")) + "exit 0\n",
            Self::NonJson => script::print_line(script::NOT_JSON),
            Self::Oversized(bytes) => {
                script::print_oversized(r#","type":"tool_result","output":""#, *bytes, r#""}"#)
            }
            Self::WrongId => {
                script::print_with_id_from("\"$((id + 1000000))\"", &result("misrouted"))
            }
        }
    }
}

/// The fake's answer to one command.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandReply {
    output: String,
    panel: Option<(String, Vec<String>)>,
}

impl CommandReply {
    /// A successful result with this output and no panel.
    pub fn new(output: &str) -> Self {
        Self {
            output: output.into(),
            panel: None,
        }
    }

    /// Adds lines for a panel, which the manifest need not declare.
    pub fn panel(mut self, name: &str, lines: &[&str]) -> Self {
        self.panel = Some((
            name.into(),
            lines.iter().map(|line| (*line).into()).collect(),
        ));
        self
    }

    fn shell(&self) -> String {
        let mut result = json!({"type": "command_result", "output": self.output});
        if let Some((panel, lines)) = &self.panel {
            result["panel"] = json!({"panel": panel, "lines": lines});
        }
        script::print_with_id(&result)
    }
}

/// A native extension generated as a POSIX shell script. It answers `hello`
/// with its protocol and the capabilities its manifest needs (plus
/// `cancellation` unless [`Self::without_cancellation`]), answers `describe`
/// with its tools, commands and panels, and answers each invocation and
/// command with that entry's scripted behaviors in turn. The last behavior
/// repeats; an entry with none answers with the output `ok`. It acknowledges
/// a `cancel` with a `cancelled` error, and exits on `shutdown`.
#[derive(Clone, Debug)]
pub struct ExtensionScript {
    name: String,
    protocol: u32,
    cancellation: bool,
    common: Common,
    tools: Vec<Entry<InvokeBehavior>>,
    schemas: Vec<Value>,
    commands: Vec<Entry<CommandReply>>,
    panels: Vec<(String, String)>,
    stop_reading_after_describe: bool,
}

impl ExtensionScript {
    /// An extension that names itself `name` and offers nothing yet.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            protocol: PROTOCOL,
            cancellation: true,
            common: Common::default(),
            tools: Vec::new(),
            schemas: Vec::new(),
            commands: Vec::new(),
            panels: Vec::new(),
            stop_reading_after_describe: false,
        }
    }

    /// Offers a tool with this parameter schema.
    pub fn tool(mut self, name: &str, schema: Value) -> Self {
        assert!(
            self.tools.iter().all(|tool| tool.name != name),
            "duplicate fake tool {name}"
        );
        self.tools.push(Entry::new(name));
        self.schemas.push(schema);
        self
    }

    /// Adds the behavior of the next invocation of `tool`, which must be
    /// offered.
    pub fn on_invoke(mut self, tool: &str, behavior: InvokeBehavior) -> Self {
        script::push(&mut self.tools, tool, behavior);
        self
    }

    /// Offers a command, typed as `/<name>`.
    pub fn slash_command(mut self, name: &str) -> Self {
        assert!(
            self.commands.iter().all(|command| command.name != name),
            "duplicate fake command {name}"
        );
        self.commands.push(Entry::new(name));
        self
    }

    /// Adds the reply to the next run of `command`, which must be offered.
    pub fn on_slash_command(mut self, command: &str, reply: CommandReply) -> Self {
        script::push(&mut self.commands, command, reply);
        self
    }

    /// Declares a panel that command replies may fill.
    pub fn panel(mut self, name: &str, title: &str) -> Self {
        self.panels.push((name.into(), title.into()));
        self
    }

    /// Selects this protocol revision in `hello`.
    pub fn protocol(mut self, protocol: u32) -> Self {
        self.protocol = protocol;
        self
    }

    /// Leaves `cancellation` out of the selected capabilities.
    pub fn without_cancellation(mut self) -> Self {
        self.cancellation = false;
        self
    }

    /// After answering `describe`, stops reading input for a minute, so a
    /// large request fills the pipe.
    pub fn stop_reading_after_describe(mut self) -> Self {
        self.stop_reading_after_describe = true;
        self
    }

    /// Appends an entry to this file before answering each request that can
    /// have an effect: the tool name for an invocation, `/<command>` for a
    /// command, and [`SHUTDOWN_ENTRY`] for `shutdown`. It reads as an
    /// [`EffectLedger`](crate::ledger::EffectLedger).
    pub fn ledger(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.ledger(path.into());
        self
    }

    /// Follows each ledger entry with a space and the value of this
    /// environment variable.
    pub fn ledger_tag(mut self, variable: &str) -> Self {
        self.common.ledger_tag(variable);
        self
    }

    /// Writes the environment to this file with `env -0` at startup; read it
    /// with [`script::environment`].
    pub fn env_dump(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.env_dump(path.into());
        self
    }

    /// Appends the fake's PID to this file at startup; read it with
    /// [`script::pids`].
    pub fn pid_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.common.pid_file(path.into());
        self
    }

    /// Passes this argument, and exits with [`script::START_REFUSED`] at
    /// startup unless the arguments arrive exactly as given.
    pub fn arg(mut self, value: &str) -> Self {
        self.common.arg(value);
        self
    }

    /// Exits with [`script::START_REFUSED`] at startup unless the variable
    /// holds exactly this value.
    pub fn require_env(mut self, name: &str, value: &str) -> Self {
        self.common.require_env(name, value);
        self
    }

    /// Exits with [`script::START_REFUSED`] at startup if the variable is set.
    pub fn forbid_env(mut self, name: &str) -> Self {
        self.common.forbid_env(name);
        self
    }

    /// The executable and arguments that run the extension.
    pub fn command(&self) -> (PathBuf, Vec<String>) {
        self.common.command(&self.name, self.script())
    }

    /// The `hello` reply.
    fn hello(&self) -> Value {
        let mut capabilities = Vec::new();
        for (needed, capability) in [
            (!self.tools.is_empty(), "tools"),
            (!self.commands.is_empty(), "commands"),
            (!self.panels.is_empty(), "panels"),
            (self.cancellation, "cancellation"),
        ] {
            if needed {
                capabilities.push(capability);
            }
        }
        json!({
            "type": "hello",
            "protocol": self.protocol,
            "extension": {"name": self.name, "version": "1"},
            "capabilities": capabilities,
        })
    }

    /// The `describe` reply, without its ID.
    fn manifest(&self) -> Value {
        let mut manifest = serde_json::Map::new();
        if !self.tools.is_empty() {
            let tools: Vec<Value> = self
                .tools
                .iter()
                .zip(&self.schemas)
                .map(|(tool, schema)| {
                    json!({"name": tool.name, "description": DESCRIPTION, "parameters": schema})
                })
                .collect();
            manifest.insert("tools".into(), tools.into());
        }
        if !self.commands.is_empty() {
            let commands: Vec<Value> = self
                .commands
                .iter()
                .map(|command| json!({"name": command.name, "description": DESCRIPTION}))
                .collect();
            manifest.insert("commands".into(), commands.into());
        }
        if !self.panels.is_empty() {
            let panels: Vec<Value> = self
                .panels
                .iter()
                .map(|(name, title)| json!({"name": name, "title": title}))
                .collect();
            manifest.insert("panels".into(), panels.into());
        }
        json!({"type": "manifest", "manifest": manifest})
    }

    /// The shell script.
    pub fn script(&self) -> String {
        let error = |code: &str, message: &str| {
            script::print_with_id(&json!({"type": "error", "code": code, "message": message}))
        };
        let mut script = self.common.preamble();
        script += &script::counters(&self.tools, "invokes");
        script += &script::counters(&self.commands, "runs");
        script += "while IFS= read -r line; do\n";
        script += script::READ_ID;
        script += "case $line in\n";

        // Requests serialize their "type" tag first.
        script += r#"'{"type":"hello"'*)"#;
        script += "\n";
        script += &script::print_line(&self.hello().to_string());
        script += ";;\n";

        script += r#"'{"type":"describe"'*)"#;
        script += "\n";
        script += &script::print_with_id(&self.manifest());
        if self.stop_reading_after_describe {
            script += script::STALL;
        }
        script += ";;\n";

        script += r#"'{"type":"invoke_tool"'*)"#;
        script += "\n";
        script += r#"tool=${line#*\"tool\":\"}; tool=${tool%%\"*}"#;
        script += "\n";
        script += &self.common.record("\"$tool\"");
        script += "case $tool in\n";
        script += &script::dispatch(
            &self.tools,
            "invokes",
            |_, behavior| behavior.shell(),
            &InvokeBehavior::Output("ok".into()).shell(),
            &error("unknown_tool", "unknown tool"),
        );
        script += "esac\n;;\n";

        script += r#"'{"type":"run_command"'*)"#;
        script += "\n";
        script += r#"slash=${line#*\"command\":\"}; slash=${slash%%\"*}"#;
        script += "\n";
        script += &self.common.record("\"/$slash\"");
        script += "case $slash in\n";
        script += &script::dispatch(
            &self.commands,
            "runs",
            |_, reply| reply.shell(),
            &CommandReply::new("ok").shell(),
            &error("unknown_command", "unknown command"),
        );
        script += "esac\n;;\n";

        script += r#"'{"type":"cancel"'*)"#;
        script += "\n";
        if self.cancellation {
            script += &error("cancelled", "stopped");
        } else {
            script += ":\n";
        }
        script += ";;\n";

        script += r#"'{"type":"shutdown"'*)"#;
        script += "\n";
        script += &self.common.record(&shell_quote(SHUTDOWN_ENTRY));
        script += "exit 0\n;;\nesac\ndone\n";
        script
    }
}
