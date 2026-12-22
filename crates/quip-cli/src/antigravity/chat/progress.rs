use super::{CliExit, ExitCode, Result, Session, Signals, index, line};
use crate::antigravity::setup::turn::{Choice, Event, Permission, Scope, Stop, ToolState};
use std::{
    cell::Cell,
    io::{Write, stdout},
};
use tokio::sync::{mpsc, oneshot};

pub(super) async fn turn(
    session: &mut Session<'_>,
    text: &str,
    signals: &mut Signals,
) -> Result<()> {
    writeln!(
        stdout(),
        "Waiting for Antigravity. Ctrl+C cancels and exits. Changes may remain."
    )?;
    let (cancel, cancelled) = oneshot::channel();
    // The protocol bounds the number of frames and pending permissions.
    // Keep polling it even while the terminal waits for an answer.
    let (send, receive) = mpsc::unbounded_channel();
    let request = session.prompt(text, cancelled, move |event| {
        let _ = send.send(event);
    });
    let shown = Cell::new(0);
    let display = events(receive, &shown);
    tokio::pin!(request, display);
    let mut interrupted = None;
    let mut input_failed = false;
    let result = tokio::select! {
        biased;
        code = signals.next() => {
            interrupted = Some(code);
            let _ = cancel.send(());
            let _ = writeln!(stdout(), "\nCancelling. Waiting for Antigravity to confirm…");
            request.await
        }
        result = &mut request => {
            if let Ok(outcome) = &result && !outcome.cancel_sent && outcome.stop != Stop::Cancelled {
                display.await?;
            }
            result
        }
        rendered = &mut display => {
            // A terminal failure during an approval must also drain the
            // prompt. A normal channel close means the sender finished.
            if rendered.is_err() {
                input_failed = true;
                let _ = cancel.send(());
            }
            request.await
        }
    };
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            return Err(match interrupted {
                Some(code) => CliExit::new(code, error.to_string()).into(),
                None => error,
            });
        }
    };
    show_lines(outcome.text.get(shown.get()..).unwrap_or(&outcome.text))?;
    let status = match outcome.stop {
        Stop::EndTurn if interrupted.is_some() || outcome.cancel_sent || input_failed => {
            "Antigravity finished before cancellation."
        }
        Stop::EndTurn => "Turn complete.",
        Stop::Length => "Antigravity reached its output limit. Review the partial answer.",
        Stop::TurnBudget => "Antigravity reached its turn limit. Review any changes.",
        Stop::Refusal => "Antigravity declined the request.",
        Stop::Cancelled => "Antigravity confirmed cancellation. Earlier changes may remain.",
    };
    // A cancelled permission read may still own stdin. Never ask another
    // question in this process after cancellation.
    if input_failed {
        return Err(
            CliExit::new(ExitCode::Error, format!("Terminal unavailable. {status}")).into(),
        );
    }
    if let Some(code) = interrupted
        .or((outcome.cancel_sent || outcome.stop == Stop::Cancelled).then_some(ExitCode::Cancelled))
    {
        return Err(CliExit::new(code, status).into());
    }
    writeln!(stdout(), "{status}")?;
    Ok(())
}

fn show_lines(text: &str) -> Result<()> {
    for line in text.lines() {
        writeln!(stdout(), "│ {line}")?;
    }
    Ok(())
}

async fn events(mut receive: mpsc::UnboundedReceiver<Event>, shown: &Cell<usize>) -> Result<()> {
    let mut omitted = false;
    while let Some(event) = receive.recv().await {
        match event {
            Event::Lines(text) => {
                show_lines(&text)?;
                shown.set(shown.get() + text.len());
            }
            Event::Permission(permission) => review(permission).await?,
            Event::PermissionWithheld => {
                writeln!(
                    stdout(),
                    "Cancelled a permission request that could not be verified."
                )?;
            }
            Event::SettingsChanged => {
                writeln!(stdout(), "Antigravity changed the session settings.")?
            }
            Event::ContentOmitted if !omitted => {
                omitted = true;
                writeln!(stdout(), "Some content cannot be shown in this text view.")?;
            }
            Event::ContentOmitted => {}
            Event::TextProgress { bytes } => {
                writeln!(stdout(), "Receiving answer · {bytes} bytes")?
            }
            Event::Usage { used, size } => writeln!(stdout(), "Context · {used} of {size} tokens")?,
            Event::Tool { number, state } => {
                let state = match state {
                    ToolState::Pending => "pending",
                    ToolState::Running => "running",
                    ToolState::Completed => "completed",
                    ToolState::Failed => "failed",
                };
                writeln!(stdout(), "Tool {number} · {state}")?;
            }
        }
    }
    Ok(())
}

async fn review(permission: Permission) -> Result<()> {
    writeln!(
        stdout(),
        "Antigravity requests permission for {:?}",
        permission.title()
    )?;
    for (i, Choice { name, scope }) in permission.choices().iter().enumerate() {
        let scope = match scope {
            Scope::AllowOnce => "Allow once",
            Scope::AllowAlways => "Always allow",
            Scope::RejectOnce => "Reject once",
            Scope::RejectAlways => "Always reject",
        };
        writeln!(stdout(), "  {}. {scope} · {name:?}", i + 1)?;
    }
    writeln!(
        stdout(),
        "Choose a number. Any other answer cancels this request."
    )?;
    if !index(&line("Permission> ").await?).is_some_and(|i| permission.select(i)) {
        writeln!(stdout(), "Permission request cancelled.")?;
    }
    Ok(())
}
