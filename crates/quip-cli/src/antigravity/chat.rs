//! Interactive access to one new session owned by the official agent.
//! No daemon connection, session replay, or automatic prompt submission.

use super::{
    CLOSED, CliExit, ClientProcess, ExitCode, Result, Workspace, client_command, refusal,
    setup::Setup, unsafe_character,
};
use quip_external_session::acp_options::Selection;
use quip_runtime::interchange_client::save_antigravity_session;
use std::{
    io::{IsTerminal, Write, stdin, stdout},
    path::Path,
};
use tokio::{
    io::BufReader,
    process::{ChildStdin, ChildStdout},
    signal::unix::{Signal, SignalKind, signal},
    sync::oneshot,
};

mod progress;

type Session<'a> = Setup<'a, BufReader<ChildStdout>, ChildStdin>;

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    async fn next(&mut self) -> ExitCode {
        tokio::select! {
            _ = self.interrupt.recv() => ExitCode::CtrlC,
            _ = self.terminate.recv() => ExitCode::Terminated,
            _ = self.hangup.recv() => ExitCode::HungUp,
        }
    }

    // During a prompt we must instead cancel and drain the original request.
    async fn until<T>(&mut self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            code = self.next() => Err(CliExit::new(code,
                "Interrupted. Check the Antigravity session list before retrying.").into()),
            result = operation => result,
        }
    }
}

pub(crate) async fn chat(cwd: &Path, config: &Path) -> Result<()> {
    if !stdin().is_terminal() || !stdout().is_terminal() {
        return Err(CliExit::new(
            ExitCode::ChoiceNeeded,
            "Use an interactive terminal to review Antigravity requests.",
        )
        .into());
    }
    let mut signals = Signals {
        interrupt: signal(SignalKind::interrupt())?,
        terminate: signal(SignalKind::terminate())?,
        hangup: signal(SignalKind::hangup())?,
    };
    let workspace = Workspace::open(cwd)?;
    let mut command = client_command(&std::env::var_os("PATH").unwrap_or_default())?;
    command.args(["acp", "--process-per-session"]);
    writeln!(
        stdout(),
        "Start a new Antigravity session with agy acp --process-per-session in {}?\n\
        Trust this folder and your installed agy before continuing. Hooks and preapproved tools \
        can run commands and change files. Antigravity may send project data to its service \
        and use your account quota.\n\
        Quip saves the folder and session ID privately and asks before each prompt.",
        workspace.path().display()
    )?;
    if !yes(&signals.until(line("Start session? [y/N] ")).await?) {
        return Ok(());
    }
    workspace.bind(&mut command)?;
    let mut process = ClientProcess::start(command)?;
    let reader = BufReader::new(process.child.stdout.take().ok_or(CLOSED)?);
    let writer = process.child.stdin.take().ok_or(CLOSED)?;
    let result = async {
        let mut session = signals.until(Setup::start(&workspace, reader, writer)).await?;
        let receipt = save_antigravity_session(config, workspace.path(), session.session_id())
            .map_err(|_| refusal("Could not save the private receipt. No prompt sent. Check the Antigravity session list."))?;
        writeln!(stdout(),
            "Receipt in the Quip config folder at antigravity-sessions/{}\n\
            To reopen, verify the ID in that file and use agy --conversation ID in this folder.\n\
            Enter one line, /settings to choose from available options, or /quit to leave.",
            receipt.file_name().ok_or(CLOSED)?.to_string_lossy())?;
        interact(&mut session, &workspace, &mut signals).await
    }.await;
    // The session and both pipes are gone before the grace period starts.
    process.close(true).await?;
    result
}

// One canonical read per decision. Discard pasted follow-on lines before
// displaying each question. A cancelled read is only abandoned on exit.
// A runtime blocking-pool thread would stall shutdown until another Enter.
async fn line(question: &str) -> Result<String> {
    use rustix::termios::{LocalModes, QueueSelector, tcflush, tcgetattr};
    if !tcgetattr(stdin())?.local_modes.contains(LocalModes::ICANON) {
        return Err(refusal("Use a terminal with line editing enabled."));
    }
    tcflush(stdin(), QueueSelector::IFlush)?;
    write!(stdout(), "{question}")?;
    stdout().flush()?;
    let (send, receive) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let mut data = vec![0u8; 64 * 1024 + 1];
        let result = rustix::io::read(stdin(), &mut data[..]).map(|n| {
            data.truncate(n);
            data
        });
        let _ = send.send(result);
    })?;
    let mut data = receive.await??;
    if data.pop() != Some(b'\n') {
        return Err(refusal("Terminal input ended before a complete line."));
    }
    String::from_utf8(data).map_err(|_| refusal("Enter a UTF-8 line."))
}

fn yes(answer: &str) -> bool {
    let answer = answer.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

fn index(answer: &str) -> Option<usize> {
    let number = answer.trim();
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse::<usize>().ok()?.checked_sub(1)
}

fn settings(session: &Session<'_>, expanded: bool) -> Result<Vec<Selection>> {
    let (controls, invalid) = session.screen()?;
    let mut items = vec![];
    if controls.is_empty() {
        writeln!(stdout(), "Antigravity did not report selectable settings.")?;
    }
    if invalid > 0 {
        writeln!(
            stdout(),
            "Unavailable settings with invalid choices: {invalid}"
        )?;
    }
    for control in controls {
        if expanded {
            writeln!(stdout(), "{}", control.name)?;
        }
        for group in &control.groups {
            if expanded && let Some(group) = &group.name {
                writeln!(stdout(), "  {group}")?;
            }
            for choice in &group.choices {
                if expanded {
                    items.push(choice.selection.clone());
                    let mark = if choice.current { " (current)" } else { "" };
                    writeln!(stdout(), "  {}. {}{mark}", items.len(), choice.name)?;
                } else if choice.current {
                    let prefix = group
                        .name
                        .as_ref()
                        .map(|s| format!("{s} / "))
                        .unwrap_or_default();
                    writeln!(stdout(), "{} · {prefix}{}", control.name, choice.name)?;
                }
            }
        }
    }
    Ok(items)
}

// Continue processing notifications while a user types. Never apply a
// choice or confirmation to a different configuration, even if IDs match.
async fn ask(session: &mut Session<'_>, question: &str) -> Result<Option<String>> {
    let answer = line(question);
    tokio::pin!(answer);
    let mut changed = false;
    loop {
        tokio::select! {
            biased;
            update = session.update() => {
                if update? && !changed {
                    changed = true;
                    writeln!(stdout(), "\nSettings changed. Press Enter to review them again.")?;
                    settings(session, false)?;
                }
            }
            result = &mut answer => return Ok((!changed).then_some(result?)),
        }
    }
}

async fn choose(session: &mut Session<'_>) -> Result<()> {
    let choices = settings(session, true)?;
    if choices.is_empty() {
        return Ok(());
    }
    writeln!(stdout(), "Choose a number or press Enter to go back.")?;
    if let Some(answer) = ask(session, "Choice> ").await?
        && !answer.trim().is_empty()
    {
        match index(&answer).and_then(|i| choices.get(i)) {
            Some(item) => session.choose(item).await?,
            None => writeln!(stdout(), "No such choice. Settings unchanged.")?,
        }
    }
    Ok(())
}

async fn interact(
    session: &mut Session<'_>,
    workspace: &Workspace,
    signals: &mut Signals,
) -> Result<()> {
    loop {
        settings(session, false)?;
        let Some(text) = signals.until(ask(session, "Prompt> ")).await? else {
            continue;
        };
        let result = match text.trim() {
            "/quit" => return Ok(()),
            "" => continue,
            "/settings" => signals.until(choose(session)).await,
            _ => {
                if text.chars().any(unsafe_character)
                    || workspace.secrets.redact_generated(&text) != text
                {
                    writeln!(
                        stdout(),
                        "Prompt withheld. Remove credentials and terminal controls."
                    )?;
                    continue;
                }
                workspace.verify()?;
                writeln!(
                    stdout(),
                    "Send to Antigravity in {}?",
                    workspace.path().display()
                )?;
                settings(session, false)?;
                writeln!(stdout(), "  {text}")?;
                if !signals
                    .until(ask(session, "Send prompt? [y/N] "))
                    .await?
                    .as_deref()
                    .is_some_and(yes)
                {
                    continue;
                }
                progress::turn(session, &text, signals).await
            }
        };
        if let Err(error) = result {
            let reviewable = error.is::<quip_external_session::acp_options::ConfigError>()
                || error
                    .downcast_ref::<CliExit>()
                    .is_some_and(|e| e.code() == ExitCode::Blocked);
            if !reviewable || session.screen().is_err() {
                return Err(error);
            }
            writeln!(stdout(), "{error}")?;
        }
    }
}
