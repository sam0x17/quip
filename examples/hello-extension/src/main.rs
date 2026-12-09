//! A small native Quip extension: one tool, one command, and one panel.
//!
//! Quip starts this binary once per chat, in the chat's working directory, and
//! talks to it over standard input and output. Never print to standard output
//! from an extension; write diagnostics to standard error, which Quip discards.

use quip_tools::extension::{
    CommandCall, CommandOutput, CommandSpec, Extension, ExtensionError, Identity, Manifest,
    PanelOutput, PanelSpec, ToolCall, ToolOutput, ToolSpec, serve,
};
use serde_json::{Value, json};
use std::{
    io::Write,
    process::ExitCode,
    time::{Duration, Instant},
};

/// Failure modes for exercising a host. Quip's tests select one with
/// `--fault=<mode>`; normal configurations pass no arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    /// Exit while handling a tool call.
    CrashOnTool,
    /// Never answer a tool call, even after cancellation.
    HangOnTool,
    /// Write a line that is not a protocol message.
    MalformedOnTool,
    /// Return a panel the manifest does not declare.
    UndeclaredPanel,
    /// Never answer a command, even after cancellation.
    HangOnCommand,
}

struct Hello {
    fault: Fault,
    greetings: u64,
    last_name: Option<String>,
}

impl Hello {
    fn greeting(&mut self, name: &str) -> String {
        self.greetings += 1;
        self.last_name = Some(name.to_owned());
        format!(
            "Hello, {name}!\nThis process has greeted {} time(s).",
            self.greetings
        )
    }
}

impl Extension for Hello {
    fn identity(&self) -> Identity {
        Identity {
            name: "quip-hello-extension".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            tools: vec![ToolSpec {
                name: "greet".into(),
                description: "Greet someone by name and report how many greetings this chat's extension process has made.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "Who to greet"},
                        "delay_ms": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 60000,
                            "description": "Optional cancellable delay before answering"
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            }],
            commands: vec![CommandSpec {
                name: "hello".into(),
                description: "Greet someone and show the hello status panel".into(),
                argument_hint: Some("[name]".into()),
            }],
            panels: vec![PanelSpec {
                name: "status".into(),
                title: "Hello extension".into(),
            }],
        }
    }

    fn invoke_tool(&mut self, call: ToolCall<'_>) -> Result<ToolOutput, ExtensionError> {
        match self.fault {
            Fault::CrashOnTool => std::process::exit(3),
            Fault::HangOnTool => loop {
                std::thread::sleep(Duration::from_secs(1));
            },
            Fault::MalformedOnTool => {
                // Corrupt the protocol stream on purpose.
                let mut stdout = std::io::stdout();
                let _ = stdout.write_all(b"this is not a protocol message\n");
                let _ = stdout.flush();
            }
            Fault::None | Fault::UndeclaredPanel | Fault::HangOnCommand => {}
        }
        let name = call
            .arguments
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| ExtensionError::invalid_arguments("name must be a nonempty string"))?;
        if let Some(delay) = call.arguments.get("delay_ms").and_then(Value::as_u64) {
            let deadline = Instant::now() + Duration::from_millis(delay.min(60_000));
            while Instant::now() < deadline {
                if call.cancellation.is_cancelled() {
                    return Err(ExtensionError::cancelled());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(ToolOutput::text(self.greeting(name.trim())))
    }

    fn run_command(&mut self, call: CommandCall<'_>) -> Result<CommandOutput, ExtensionError> {
        if self.fault == Fault::HangOnCommand {
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let name = call.arguments.trim();
        let name = if name.is_empty() { "world" } else { name };
        let text = self.greeting(name);
        let cwd = std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "unavailable".into());
        let panel = if self.fault == Fault::UndeclaredPanel {
            "secret"
        } else {
            "status"
        };
        Ok(CommandOutput::text(text).with_panel(PanelOutput::new(
            panel,
            [
                format!("Greetings: {}", self.greetings),
                format!("Last name: {}", self.last_name.as_deref().unwrap_or("none")),
                format!("Working directory: {cwd}"),
            ],
        )))
    }
}

fn main() -> ExitCode {
    let mut fault = Fault::None;
    for argument in std::env::args().skip(1) {
        fault = match argument.as_str() {
            "--fault=crash-on-tool" => Fault::CrashOnTool,
            "--fault=hang-on-tool" => Fault::HangOnTool,
            "--fault=malformed-on-tool" => Fault::MalformedOnTool,
            "--fault=undeclared-panel" => Fault::UndeclaredPanel,
            "--fault=hang-on-command" => Fault::HangOnCommand,
            other => {
                eprintln!("quip-hello-extension: unknown argument {other}");
                return ExitCode::from(2);
            }
        };
    }
    let extension = Hello {
        fault,
        greetings: 0,
        last_name: None,
    };
    match serve(extension) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("quip-hello-extension: {error}");
            ExitCode::FAILURE
        }
    }
}
