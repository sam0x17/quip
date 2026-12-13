use super::{ServiceError, ServiceResult};
use std::{ffi::OsString, future::Future, path::PathBuf, pin::Pin, process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

/// A service-manager client invocation. Arguments are passed directly to exec.
/// Environment values never enter Debug output or an operation journal.
pub struct ManagerCommand {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub environment: Vec<(OsString, OsString)>,
    pub working_directory: PathBuf,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

#[derive(Clone, Debug)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub type CommandFuture<'a> =
    Pin<Box<dyn Future<Output = ServiceResult<CommandOutput>> + Send + 'a>>;

pub trait CommandRunner: Send + Sync {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_>;
}

#[derive(Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
        Box::pin(async move {
            if !command.program.is_absolute()
                || !command.working_directory.is_absolute()
                || command.timeout.is_zero()
                || command.timeout > Duration::from_secs(120)
                || command.max_output_bytes == 0
                || command.max_output_bytes > 1024 * 1024
            {
                return Err(ServiceError::Invalid(
                    "invalid manager command bounds".into(),
                ));
            }
            let mut child = quip_types::spawning::exclusive(|| {
                tokio::process::Command::new(command.program)
                    .args(command.arguments)
                    .current_dir(command.working_directory)
                    .env_clear()
                    .envs(command.environment)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .spawn()
            })?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ServiceError::Invalid("missing manager stdout pipe".into()))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| ServiceError::Invalid("missing manager stderr pipe".into()))?;
            let result = tokio::time::timeout(command.timeout, async {
                tokio::try_join!(
                    async { child.wait().await.map_err(ServiceError::from) },
                    read_bounded(stdout, command.max_output_bytes),
                    read_bounded(stderr, command.max_output_bytes),
                )
            })
            .await;
            match result {
                Ok(Ok((status, stdout, stderr))) => Ok(CommandOutput {
                    code: status.code(),
                    stdout,
                    stderr,
                }),
                result => {
                    // These are short-lived manager clients, never the managed
                    // daemon. An interrupted client may have applied its request;
                    // the controller retains intent for inspection and recovery.
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    match result {
                        Ok(Err(error)) => Err(error),
                        Err(_) => Err(ServiceError::ManagerTimeout),
                        Ok(Ok(_)) => unreachable!(),
                    }
                }
            }
        })
    }
}

async fn read_bounded(mut reader: impl AsyncRead + Unpin, limit: usize) -> ServiceResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let length = reader.read(&mut buffer).await?;
        if length == 0 {
            return Ok(result);
        }
        if result.len().saturating_add(length) > limit {
            return Err(ServiceError::ManagerOutputLimit);
        }
        result.extend_from_slice(&buffer[..length]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn command(program: &str, arguments: &[&str]) -> ManagerCommand {
        ManagerCommand {
            program: program.into(),
            arguments: arguments.iter().map(OsString::from).collect(),
            environment: Vec::new(),
            working_directory: "/".into(),
            timeout: Duration::from_secs(2),
            max_output_bytes: 4096,
        }
    }

    async fn run(command: ManagerCommand) -> ServiceResult<CommandOutput> {
        // This also bounds a regression in the runner's timeout/cleanup path.
        tokio::time::timeout(Duration::from_secs(5), SystemCommandRunner.run(command))
            .await
            .expect("the manager runner must terminate within five seconds")
    }

    #[tokio::test]
    async fn arguments_are_literal_and_the_captured_environment_replaces_ambient_values() {
        let arguments = [
            "space and \"quote\"",
            "'single' \\ % $HOME ${TOKEN}",
            "; exit 9",
            "*",
            "",
            "λ ☃",
        ];
        let mut invocation = command("/usr/bin/printf", &["%s\n"]);
        invocation.arguments.extend(arguments.map(OsString::from));
        let output = run(invocation).await.unwrap();
        assert_eq!(output.code, Some(0));
        assert_eq!(
            output.stdout,
            format!("{}\n", arguments.join("\n")).as_bytes()
        );
        assert!(output.stderr.is_empty());

        let mut invocation = command("/usr/bin/env", &[]);
        invocation.environment = vec![
            (
                "STRAPON_RUNNER_TEST_VALUE".into(),
                "literal $HOME % \\ \" λ".into(),
            ),
            ("EMPTY".into(), "".into()),
        ];
        let output = run(invocation).await.unwrap();
        assert_eq!(output.code, Some(0));
        let environment = String::from_utf8(output.stdout).unwrap();
        let mut lines = environment.lines().collect::<Vec<_>>();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                "EMPTY=",
                "STRAPON_RUNNER_TEST_VALUE=literal $HOME % \\ \" λ"
            ]
        );
        assert!(output.stderr.is_empty());
    }

    #[tokio::test]
    async fn working_directory_and_null_stdin_are_applied() {
        let directory = tempfile::Builder::new()
            .prefix("quip runner working directory ")
            .tempdir()
            .unwrap();
        let expected = std::fs::canonicalize(directory.path()).unwrap();
        let mut invocation = command("/bin/pwd", &[]);
        invocation.working_directory = expected.clone();
        let output = run(invocation).await.unwrap();
        assert_eq!(output.code, Some(0));
        let actual = String::from_utf8(output.stdout).unwrap();
        assert_eq!(Path::new(actual.strip_suffix('\n').unwrap()), expected);

        let output = run(command("/bin/cat", &[])).await.unwrap();
        assert_eq!(output.code, Some(0));
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    #[tokio::test]
    async fn output_limits_allow_exact_caps_on_each_stream_and_preserve_nonzero_status() {
        let mut invocation = command(
            "/bin/sh",
            &["-c", "printf 12345678; printf abcdefgh >&2; exit 7"],
        );
        invocation.max_output_bytes = 8;
        let output = run(invocation).await.unwrap();
        assert_eq!(output.code, Some(7));
        assert_eq!(output.stdout, b"12345678");
        assert_eq!(output.stderr, b"abcdefgh");

        for script in ["printf 123456789", "printf 123456789 >&2"] {
            let mut invocation = command("/bin/sh", &["-c", script]);
            invocation.max_output_bytes = 8;
            assert!(matches!(
                run(invocation).await,
                Err(ServiceError::ManagerOutputLimit)
            ));
        }
    }

    #[tokio::test]
    async fn timeout_and_output_overflow_terminate_live_clients() {
        let mut sleeping = command("/bin/sleep", &["60"]);
        sleeping.timeout = Duration::from_millis(30);
        assert!(matches!(
            run(sleeping).await,
            Err(ServiceError::ManagerTimeout)
        ));

        let mut noisy = command("/usr/bin/yes", &["bounded manager output"]);
        noisy.max_output_bytes = 1024;
        assert!(matches!(
            run(noisy).await,
            Err(ServiceError::ManagerOutputLimit)
        ));
    }

    #[tokio::test]
    async fn invalid_bounds_are_rejected_before_attempting_to_spawn() {
        for case in [
            "relative executable",
            "relative working directory",
            "zero timeout",
            "excessive timeout",
            "zero output limit",
            "excessive output limit",
        ] {
            // A spawn attempt would produce Io, so Invalid proves validation ran first.
            let mut invocation = command("/nonexistent-quip-test/never-executed", &[]);
            match case {
                "relative executable" => invocation.program = "relative".into(),
                "relative working directory" => invocation.working_directory = "relative".into(),
                "zero timeout" => invocation.timeout = Duration::ZERO,
                "excessive timeout" => invocation.timeout = Duration::from_secs(121),
                "zero output limit" => invocation.max_output_bytes = 0,
                "excessive output limit" => invocation.max_output_bytes = 1024 * 1024 + 1,
                _ => unreachable!(),
            }
            assert!(
                matches!(run(invocation).await, Err(ServiceError::Invalid(_))),
                "accepted {case}"
            );
        }
    }

    #[tokio::test]
    async fn nul_arguments_and_environment_are_rejected_without_running_a_child() {
        for case in ["argument", "environment name", "environment value"] {
            let mut invocation = command("/usr/bin/true", &[]);
            match case {
                "argument" => invocation.arguments.push("invalid\0argument".into()),
                "environment name" => invocation
                    .environment
                    .push(("INVALID\0NAME".into(), "value".into())),
                "environment value" => invocation
                    .environment
                    .push(("TOKEN".into(), "invalid\0value".into())),
                _ => unreachable!(),
            }
            assert!(
                matches!(run(invocation).await, Err(ServiceError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput),
                "accepted {case}",
            );
        }
    }
}
