//! Private foreground execution. The caller authorizes and records the public
//! command. Neither input nor output passes through an ordinary tool result.
use super::*;
use crate::native::gate;
use tokio::io::AsyncWrite;

const MAX_OUTPUT: usize = 16 * 1024;

fn refused() -> ToolError {
    ToolError::Refused("Private command was not started.".into())
}

fn uncertain() -> ToolError {
    ToolError::Uncertain(
        "Private command did not complete safely. Check for partial effects.".into(),
    )
}

/// Run one already authorized, audited shell command with optional private
/// stdin. The command itself is public. Use zeroizing buffers for both
/// streams. The final byte of `output` is reserved to detect overflow.
/// The caller validates the returned bytes before registering the value.
///
/// Only the process identity reaches the observer. Stderr is discarded.
/// Quip cannot constrain what the approved program does with its own data.
pub async fn private_command(
    command: &str,
    context: &ToolContext,
    cancellation: Cancellation,
    input: Option<&[u8]>,
    output: &mut [u8],
) -> Result<usize, ToolError> {
    output.fill(0);
    check_cancelled(&cancellation)?;
    if !(1..=MAX_OUTPUT + 1).contains(&output.len())
        || command.trim().is_empty()
        || !context.shell.is_file()
        || context.validate().is_err()
    {
        return Err(refused());
    }
    let deadline = Instant::now()
        .checked_add(context.limits.max_execution_time)
        .ok_or_else(refused)?;
    let cwd = gate_directory(context).map_err(|_| refused())?;
    let (frame, grant) = match input {
        Some(_) => (
            gate::encode_input_gate(&context.shell, command),
            gate::INPUT_GRANT,
        ),
        None => (
            gate::encode_exec_gate(&context.shell, command, true),
            gate::SHELL_GRANT,
        ),
    };
    let frame = frame.map_err(|_| refused())?;
    let guard = ShellGuard::start(&context.exec_helper, &cancellation, deadline)
        .await
        .map_err(|error| match error {
            ToolError::Cancelled => ToolError::Cancelled,
            _ => refused(),
        })?;
    let (mut process, stdout, _) =
        spawn_gate(context, cwd, Some(guard), true, ErrorPipe::Discard).map_err(|_| refused())?;
    let (_, stop, _) = send_gate_frame(
        &mut process,
        &frame,
        &*context.process_observer,
        &cancellation,
        deadline,
    )
    .await;
    match stop {
        Stop::Finished => {}
        Stop::Cancelled => return Err(ToolError::Cancelled),
        _ => return Err(refused()),
    }

    send_private_grant(
        process.gate.as_mut().ok_or_else(refused)?,
        grant,
        &*context.process_observer,
        &cancellation,
        deadline,
    )
    .await?;
    finish(
        process,
        stdout,
        input.unwrap_or_default(),
        output,
        &cancellation,
        deadline,
    )
    .await
}

// Both the public frame and the grant can encounter pipe backpressure.
// Poll the one-byte write in the same poll that revalidated the grant.
// A pending write sent nothing, so discard the check before yielding.
async fn send_private_grant(
    pipe: &mut (impl AsyncWrite + Unpin),
    grant: u8,
    observer: &dyn ProcessObserver,
    cancellation: &Cancellation,
    deadline: Instant,
) -> Result<(), ToolError> {
    use std::{
        pin::Pin,
        task::{Poll, ready},
    };

    let mut checking = None;
    let send = std::future::poll_fn(|cx| {
        let check = checking.get_or_insert_with(|| observer.before_private_grant());
        let allowed = ready!(check.as_mut().poll(cx));
        checking = None;
        // The check itself may have cancelled the operation or exhausted
        // the remaining time, even when it returned success.
        if cancellation.is_cancelled() || matches!(allowed, Err(ToolError::Cancelled)) {
            return Poll::Ready(Err(ToolError::Cancelled));
        }
        if allowed.is_err() || Instant::now() >= deadline {
            return Poll::Ready(Err(refused()));
        }
        Poll::Ready(
            match ready!(Pin::new(&mut *pipe).poll_write(cx, &[grant])) {
                Ok(1) => Ok(()),
                _ => Err(uncertain()),
            },
        )
    });
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(ToolError::Cancelled),
        () = sleep_until(deadline) => Err(refused()),
        result = send => result,
    }
}

// Keep partial output private, including when the enclosing future is
// dropped. The caller remains responsible for zeroizing the allocation.
struct Capture<'a> {
    bytes: &'a mut [u8],
    used: usize,
    complete: bool,
}

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.bytes.fill(0);
        }
    }
}

impl Capture<'_> {
    async fn read(&mut self, stdout: &mut ChildStdout) -> Result<bool, ToolError> {
        let n = stdout
            .read(&mut self.bytes[self.used..])
            .await
            .map_err(|_| uncertain())?;
        self.used += n;
        if self.used == self.bytes.len() {
            return Err(uncertain());
        }
        Ok(n == 0)
    }
}

async fn finish(
    mut process: OwnedProcess,
    mut stdout: ChildStdout,
    mut input: &[u8],
    output: &mut [u8],
    cancellation: &Cancellation,
    deadline: Instant,
) -> Result<usize, ToolError> {
    let mut capture = Capture {
        bytes: output,
        used: 0,
        complete: false,
    };
    // Keep ownership of the input pipe until the last byte has been
    // written. Pump both directions to avoid a full-pipe deadlock.
    if input.is_empty() {
        drop(process.gate.take());
    }
    let mut eof = false;
    let mut poll = interval(POLL_INTERVAL);
    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(uncertain()),
            () = sleep_until(deadline) => return Err(uncertain()),
            _ = poll.tick() => if process.exited().map_err(|_| uncertain())? { break; },
            result = capture.read(&mut stdout), if !eof => eof = result?,
            written = async {
                process.gate.as_mut().ok_or_else(uncertain)?
                    .write(input).await.map_err(|_| uncertain())
            }, if !input.is_empty() => {
                let n = written?;
                if n == 0 {
                    return Err(uncertain());
                }
                input = &input[n..];
                if input.is_empty() {
                    drop(process.gate.take());
                }
            }
        }
    }

    // The unreaped leader still reserves the group. A surviving writer,
    // a remaining child or an inconclusive cleanup invalidates the value.
    let cleanup = process.kill_group(false).map_err(|_| uncertain())?;
    if !input.is_empty() || cleanup.background_interrupted || cleanup.inspection_failed {
        return Err(uncertain());
    }
    let drain = deadline.min(Instant::now() + DRAIN_TIMEOUT);
    while !eof {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(uncertain()),
            () = sleep_until(drain) => return Err(uncertain()),
            result = capture.read(&mut stdout) => eof = result?,
        }
    }
    let status = process.reap().map_err(|_| uncertain())?;
    if !status.success() || cancellation.is_cancelled() || Instant::now() >= deadline {
        return Err(uncertain());
    }
    capture.complete = true;
    Ok(capture.used)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ObserverFuture;
    use std::sync::atomic::{AtomicBool, Ordering};

    enum Permission {
        Once(AtomicBool),
        Cancel(Cancellation),
        Pending,
    }

    impl ProcessObserver for Permission {
        fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
            unreachable!("the helper has already bound")
        }

        fn before_private_grant(&self) -> ObserverFuture<'_> {
            Box::pin(async move {
                match self {
                    Self::Once(used) if used.swap(true, Ordering::SeqCst) => return Err(refused()),
                    Self::Once(_) => {}
                    Self::Cancel(stop) => stop.cancel(),
                    Self::Pending => std::future::pending().await,
                }
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn private_command_rechecks_after_a_blocked_grant_write() {
        let (mut pipe, mut peer) = tokio::io::duplex(1);
        pipe.write_all(b"x").await.unwrap();
        let stop = Cancellation::new();
        let check = Permission::Once(AtomicBool::new(false));
        {
            let send = send_private_grant(
                &mut pipe,
                gate::INPUT_GRANT,
                &check,
                &stop,
                Instant::now() + Duration::from_secs(5),
            );
            tokio::pin!(send);
            tokio::select! {
                biased;
                _ = &mut send => panic!("the pipe should be full"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(peer.read_u8().await.unwrap(), b'x');
            assert!(matches!(send.await, Err(ToolError::Refused(_))));
        }
        drop(pipe);
        assert!(peer.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn private_command_deadline_and_same_poll_cancellation_win_before_the_grant() {
        let stop = Cancellation::new();
        for (check, limit) in [
            (Permission::Pending, Duration::from_millis(50)),
            (Permission::Cancel(stop.clone()), Duration::from_secs(5)),
        ] {
            let (mut pipe, mut peer) = tokio::io::duplex(1);
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                send_private_grant(
                    &mut pipe,
                    gate::SHELL_GRANT,
                    &check,
                    &stop,
                    Instant::now() + limit,
                ),
            )
            .await
            .unwrap();
            match check {
                Permission::Pending => assert!(matches!(result, Err(ToolError::Refused(_)))),
                _ => assert!(matches!(result, Err(ToolError::Cancelled))),
            }
            drop(pipe);
            assert!(peer.read_u8().await.is_err());
        }
    }

    // Run only the stream/cleanup phase against isolated synthetic fixtures.
    async fn collect(
        command: &str,
        input: &[u8],
        output: &mut [u8],
        cancellation: &Cancellation,
        limit: Duration,
    ) -> Result<usize, ToolError> {
        let mut process = OwnedProcess::start_tool(
            Command::new("/bin/sh")
                .env_clear()
                .arg("-c")
                .arg(command)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .unwrap();
        let (writer, reader) = process.take_pipes().unwrap();
        process.gate = Some(writer);
        finish(
            process,
            reader,
            input,
            output,
            cancellation,
            Instant::now() + limit,
        )
        .await
    }

    #[tokio::test]
    async fn private_command_accepts_exact_capacity_and_disposes_of_stderr() {
        let input = vec![b'x'; MAX_OUTPUT];
        let mut output = vec![0; MAX_OUTPUT + 1];
        let used = collect(
            "printf ignored >&2; exec /bin/cat",
            &input,
            &mut output,
            &Cancellation::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(used, MAX_OUTPUT);
        assert_eq!(&output[..used], &input[..]);
        assert_eq!(output[used], 0);
    }

    #[tokio::test]
    async fn private_command_discards_partial_results_without_error_details() {
        for command in [
            "printf synthetic",
            "printf test; exit 1",
            "printf test; exec /bin/sleep 30",
        ] {
            let mut output = [0u8; 5];
            let error = collect(
                command,
                &[],
                &mut output,
                &Cancellation::new(),
                Duration::from_millis(300),
            )
            .await
            .unwrap_err();
            assert_eq!(output, [0; 5]);
            assert_eq!(error.to_string(), uncertain().to_string());
        }
    }

    #[tokio::test]
    async fn private_command_cancellation_and_drop_reject_unfinished_output() {
        for cancel in [true, false] {
            let mut output = [1u8; 6];
            let token = Cancellation::new();
            {
                let run = collect(
                    "printf test; exec /bin/sleep 30",
                    &[],
                    &mut output,
                    &token,
                    Duration::from_secs(5),
                );
                tokio::pin!(run);
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), &mut run)
                        .await
                        .is_err()
                );
                if cancel {
                    token.cancel();
                    assert!(matches!(run.await, Err(ToolError::Uncertain(_))));
                }
            }
            assert_eq!(output, [0; 6]);
        }
    }
}
