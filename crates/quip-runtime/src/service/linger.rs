//! systemd user lingering. Without it, systemd stops the user manager, and the
//! Quip service with it, when the user's last login session ends. Quip only
//! reads this state. Enabling it is the user's decision and goes through
//! loginctl and the system's authorization policy.

use super::{CommandRunner, ManagerCommand};
use serde::Serialize;
use std::{path::Path, time::Duration};

pub const ENABLE_LINGER_COMMAND: &str = "loginctl enable-linger";
pub const SHOW_LINGER_COMMAND: &str = "loginctl show-user \"$USER\" --property=Linger";

const LOGINCTL: &str = "/usr/bin/loginctl";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Linger {
    Enabled,
    Disabled,
    Unknown,
}

impl Linger {
    /// Guidance for the user, or `None` when the service survives logout.
    pub fn notice(self) -> Option<String> {
        match self {
            Self::Enabled => None,
            Self::Disabled => Some(format!(
                "User lingering is off, so systemd stops the Quip daemon and its running chats \
                 when you log out. To keep Quip running after logout, run `{ENABLE_LINGER_COMMAND}`. \
                 The system may ask you to authorize it."
            )),
            Self::Unknown => Some(format!(
                "Could not read user lingering. Without it, systemd stops the Quip daemon and its \
                 running chats when you log out. Check with `{SHOW_LINGER_COMMAND}` and enable it \
                 with `{ENABLE_LINGER_COMMAND}`."
            )),
        }
    }
}

/// Read `Linger` for a user with `loginctl show-user UID --property=Linger`.
pub async fn linger(runner: &dyn CommandRunner, uid: u32, home: &Path) -> Linger {
    let working_directory = if home.is_absolute() {
        home.to_path_buf()
    } else {
        "/".into()
    };
    let command = ManagerCommand {
        program: LOGINCTL.into(),
        arguments: vec![
            "show-user".into(),
            uid.to_string().into(),
            "--property=Linger".into(),
        ],
        environment: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LC_ALL".into(), "C".into()),
        ],
        working_directory,
        timeout: Duration::from_secs(5),
        max_output_bytes: 4096,
    };
    match runner.run(command).await {
        Ok(output) if output.code == Some(0) => parse(&output.stdout),
        // logind lists every lingering user, so a missing user is not lingering.
        Ok(output)
            if String::from_utf8_lossy(&output.stderr).contains("not logged in or lingering") =>
        {
            Linger::Disabled
        }
        _ => Linger::Unknown,
    }
}

fn parse(stdout: &[u8]) -> Linger {
    match std::str::from_utf8(stdout).map(str::trim) {
        Ok("Linger=yes") => Linger::Enabled,
        Ok("Linger=no") => Linger::Disabled,
        _ => Linger::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{CommandFuture, CommandOutput, ServiceError};
    use std::{ffi::OsString, path::PathBuf, sync::Mutex};

    struct FakeLoginctl {
        reply: Option<(i32, &'static str, &'static str)>,
        seen: Mutex<Vec<(PathBuf, Vec<OsString>, PathBuf)>>,
    }

    impl FakeLoginctl {
        fn new(reply: Option<(i32, &'static str, &'static str)>) -> Self {
            Self {
                reply,
                seen: Mutex::default(),
            }
        }
    }

    impl CommandRunner for FakeLoginctl {
        fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
            self.seen.lock().unwrap().push((
                command.program,
                command.arguments,
                command.working_directory,
            ));
            let reply = self.reply;
            Box::pin(async move {
                let (code, stdout, stderr) =
                    reply.ok_or_else(|| ServiceError::Io(std::io::ErrorKind::NotFound.into()))?;
                Ok(CommandOutput {
                    code: Some(code),
                    stdout: stdout.into(),
                    stderr: stderr.into(),
                })
            })
        }
    }

    async fn read(reply: Option<(i32, &'static str, &'static str)>) -> Linger {
        linger(&FakeLoginctl::new(reply), 1000, Path::new("/home/fixture")).await
    }

    #[tokio::test]
    async fn linger_is_read_with_loginctl_for_the_numeric_user() {
        let runner = FakeLoginctl::new(Some((0, "Linger=yes\n", "")));
        assert_eq!(
            linger(&runner, 1000, Path::new("/home/fixture")).await,
            Linger::Enabled
        );
        assert_eq!(
            runner.seen.into_inner().unwrap(),
            [(
                PathBuf::from("/usr/bin/loginctl"),
                ["show-user", "1000", "--property=Linger"]
                    .map(OsString::from)
                    .to_vec(),
                PathBuf::from("/home/fixture"),
            )]
        );
        let runner = FakeLoginctl::new(Some((0, "Linger=no\n", "")));
        linger(&runner, 1000, Path::new("relative")).await;
        assert_eq!(runner.seen.into_inner().unwrap()[0].2, PathBuf::from("/"));
    }

    #[tokio::test]
    async fn disabled_missing_and_unreadable_linger_are_distinguished() {
        assert_eq!(read(Some((0, "Linger=no\n", ""))).await, Linger::Disabled);
        assert_eq!(
            read(Some((
                1,
                "",
                "Failed to get user: User ID 1000 is not logged in or lingering\n"
            )))
            .await,
            Linger::Disabled
        );
        for reply in [
            None,
            Some((
                1,
                "",
                "Failed to connect to bus: No such file or directory\n",
            )),
            Some((0, "Linger=maybe\n", "")),
            Some((0, "Linger=yes\nLinger=no\n", "")),
            Some((0, "", "")),
        ] {
            assert_eq!(read(reply).await, Linger::Unknown, "{reply:?}");
        }
    }

    #[test]
    fn notices_print_the_command_and_never_claim_to_enable_lingering() {
        assert_eq!(Linger::Enabled.notice(), None);
        for linger in [Linger::Disabled, Linger::Unknown] {
            let notice = linger.notice().unwrap();
            assert!(notice.contains("`loginctl enable-linger`"), "{notice}");
            assert!(notice.contains("log out"), "{notice}");
        }
        assert!(
            Linger::Unknown
                .notice()
                .unwrap()
                .contains("`loginctl show-user \"$USER\" --property=Linger`")
        );
    }
}
