//! systemd user lingering lets enabled services start at boot and survive
//! logout. Only the first installation requests it, through loginctl and
//! the system's authorization policy. Diagnostics remain read-only.

use super::{CommandRunner, ManagerCommand, ServiceManager};
use serde::Serialize;
use std::{ffi::OsString, path::Path, time::Duration};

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
                "User lingering is off. Enabled services start at login and stop when you log out. \
                 To start them at boot and keep them running, run `{ENABLE_LINGER_COMMAND}`. \
                 The system may ask you to authorize it."
            )),
            Self::Unknown => Some(format!(
                "Could not verify user lingering. Enabled services may wait for login after boot \
                 and stop when you log out. Check with `{SHOW_LINGER_COMMAND}` and enable it with \
                 `{ENABLE_LINGER_COMMAND}`."
            )),
        }
    }
}

fn loginctl(home: &Path, arguments: Vec<OsString>) -> ManagerCommand {
    let working_directory = if home.is_absolute() {
        home.to_path_buf()
    } else {
        "/".into()
    };
    ManagerCommand {
        program: LOGINCTL.into(),
        arguments,
        environment: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LC_ALL".into(), "C".into()),
        ],
        working_directory,
        timeout: Duration::from_secs(5),
        max_output_bytes: 4096,
    }
}

/// Read `Linger` for a user with `loginctl show-user UID --property=Linger`.
pub async fn linger(runner: &dyn CommandRunner, uid: u32, home: &Path) -> Linger {
    let command = loginctl(
        home,
        vec![
            "show-user".into(),
            uid.to_string().into(),
            "--property=Linger".into(),
        ],
    );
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

impl ServiceManager {
    /// A timeout can mean the request reached logind. Always check the
    /// result, including after a refusal, and never retry the mutation.
    pub(super) async fn install_linger(&self, first_install: bool) -> Option<Linger> {
        let current = self.linger().await?;
        if !first_install || current != Linger::Disabled {
            return Some(current);
        }
        let mut command = loginctl(
            &self.spec.home,
            vec!["enable-linger".into(), self.spec.uid.to_string().into()],
        );
        command.timeout = Duration::from_secs(30);
        let _ = self.runner.run(command).await;
        self.linger().await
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
    use crate::service::{
        CommandFuture, CommandOutput, ServiceError, ServicePlatform, ServiceSpec, ownership,
        update::tests::FakeDaemon,
    };
    use crate::settings::{Settings, SettingsStore};
    use std::{
        collections::VecDeque,
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    type Reply = Option<(i32, &'static str, &'static str)>;

    struct FakeLoginctl {
        replies: Mutex<VecDeque<Reply>>,
        seen: Mutex<Vec<(PathBuf, Vec<OsString>, PathBuf)>>,
    }

    impl FakeLoginctl {
        fn new(reply: Reply) -> Self {
            Self::script([reply])
        }

        fn script(replies: impl IntoIterator<Item = Reply>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().collect()),
                seen: Mutex::default(),
            }
        }
    }

    impl CommandRunner for FakeLoginctl {
        fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
            assert_eq!(command.program, Path::new(LOGINCTL));
            assert!(command.timeout <= Duration::from_secs(30));
            assert_eq!(command.max_output_bytes, 4096);
            self.seen.lock().unwrap().push((
                command.program,
                command.arguments,
                command.working_directory,
            ));
            let reply = self.replies.lock().unwrap().pop_front().unwrap();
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

    async fn read(reply: Reply) -> Linger {
        linger(&FakeLoginctl::new(reply), 1000, Path::new("/home/fixture")).await
    }

    struct InstallRunner {
        daemon: Arc<FakeDaemon>,
        loginctl: FakeLoginctl,
    }

    impl CommandRunner for InstallRunner {
        fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
            if command.program == Path::new(LOGINCTL) {
                self.loginctl.run(command)
            } else {
                self.daemon.run(command)
            }
        }
    }

    fn installation(
        home: &Path,
        replies: impl IntoIterator<Item = Reply>,
    ) -> (ServiceManager, Arc<InstallRunner>) {
        let executable = home.join("quip");
        fs::write(&executable, b"fixture").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let spec = ServiceSpec {
            platform: ServicePlatform::Systemd,
            executable,
            home: home.to_owned(),
            paths: crate::RuntimePaths::new(home.join("state"), home.join("config")).unwrap(),
            uid: rustix::process::geteuid().as_raw(),
        };
        let daemon = Arc::new(FakeDaemon {
            layout: ownership::paths(&spec, true).unwrap(),
            state: Mutex::default(),
        });
        let runner = Arc::new(InstallRunner {
            daemon: daemon.clone(),
            loginctl: FakeLoginctl::script(replies),
        });
        let manager = ServiceManager::new(spec, runner.clone())
            .unwrap()
            .with_lifecycle(daemon);
        (manager, runner)
    }

    const OFF: Reply = Some((0, "Linger=no\n", ""));
    const ON: Reply = Some((0, "Linger=yes\n", ""));

    #[tokio::test]
    async fn first_setup_enables_linger_and_respects_a_later_opt_out() {
        let root = tempfile::tempdir().unwrap();
        let (manager, runner) = installation(root.path(), [OFF, Some((0, "", "")), ON, OFF]);
        let (started, linger) = manager
            .activate_setup_with_linger(None, Settings::default())
            .await
            .unwrap();
        assert!(started.enabled && !started.inhibited && started.daemon.is_some());
        assert_eq!(linger, Some(Linger::Enabled));
        let saved = SettingsStore::open(&manager.spec.paths.config)
            .unwrap()
            .load()
            .unwrap();
        let (again, linger) = manager
            .activate_setup_with_linger(Some(&saved.stamp), saved.settings)
            .await
            .unwrap();
        assert_eq!(again.daemon, started.daemon);
        assert_eq!(linger, Some(Linger::Disabled));
        let seen = runner.loginctl.seen.lock().unwrap();
        let uid = manager.spec.uid.to_string();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[1].1, ["enable-linger", uid.as_str()]);
        for index in [0, 2, 3] {
            assert_eq!(
                seen[index].1,
                ["show-user", uid.as_str(), "--property=Linger"]
            );
        }
    }

    #[tokio::test]
    async fn daemon_install_checks_linger_once_without_starting_a_stopped_unit() {
        let root = tempfile::tempdir().unwrap();
        let (manager, runner) = installation(root.path(), [OFF, Some((1, "", "")), OFF, OFF]);
        for expected_calls in [3, 4] {
            let (status, linger) = manager.install_with_linger().await.unwrap();
            assert!(status.installed && !status.enabled && status.inhibited);
            assert!(status.daemon.is_none());
            assert_eq!(linger, Some(Linger::Disabled));
            assert_eq!(runner.loginctl.seen.lock().unwrap().len(), expected_calls);
        }
    }

    #[tokio::test]
    async fn only_a_known_disabled_setting_gets_an_enable_request_and_readback() {
        for (replies, expected) in [
            (vec![ON], Linger::Enabled),
            (vec![None], Linger::Unknown),
            (vec![OFF, Some((1, "", "denied")), OFF], Linger::Disabled),
            (vec![OFF, Some((0, "", "")), OFF], Linger::Disabled),
            (vec![OFF, Some((0, "", "")), None], Linger::Unknown),
            (vec![OFF, None, ON], Linger::Enabled),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (manager, runner) = installation(root.path(), replies);
            assert_eq!(manager.install_linger(true).await, Some(expected));
            assert!(runner.loginctl.replies.lock().unwrap().is_empty());
        }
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
