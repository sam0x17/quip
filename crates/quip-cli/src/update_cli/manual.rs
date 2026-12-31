//! Explicit checks in the terminal. Only the host running the updater
//! chooses its executable, profile and source.
use quip_runtime::{RuntimePaths, binding, service::ServiceSpec, update_queue::UpdateQueue};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, pin::Pin, process::Stdio, sync::Arc};
use tokio::{io::AsyncReadExt, sync::watch};

pub(crate) type Remote =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Outcome> + Send>> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Current,
    Updated,
    Installed,
    Unsupported,
    Failed,
    Unconfirmed,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Current => "up to date",
            Self::Updated => "updated",
            Self::Installed => "installed, reopen Quip to use the new version",
            Self::Unsupported => "no supported installation",
            Self::Failed => "update failed, run quip update for details",
            Self::Unconfirmed => "update unconfirmed, check with quip update --wait",
        }
    }
}

pub(crate) fn check(paths: &RuntimePaths, remote: Option<Remote>) -> quip_tui::UpdateCheck {
    let paths = paths.clone();
    Arc::new(move || {
        let paths = paths.clone();
        let remote = remote.clone();
        let target = if remote.is_some() {
            "local and remote Quip"
        } else {
            "Quip"
        };
        let (tx, rx) = watch::channel(format!(
            "Checking {target} now. Updates wait for active turns and jobs to finish."
        ));
        tokio::spawn(async move {
            let Some(remote) = remote else {
                tx.send_replace(format!("Quip · {}.", run(&paths).await.label()));
                return;
            };
            report_both(&tx, run(&paths), remote()).await;
        });
        rx
    })
}

// Let each side finish independently. An old or disconnected host cannot
// suppress the local check, and no remote text reaches the terminal.
async fn report_both(
    tx: &watch::Sender<String>,
    local: impl Future<Output = Outcome>,
    remote: impl Future<Output = Outcome>,
) {
    tokio::pin!(local, remote);
    let (local, remote) = tokio::select! {
        result = &mut local => {
            tx.send_replace(format!("Local {} · Remote checking…", result.label()));
            (result, remote.await)
        }
        result = &mut remote => {
            tx.send_replace(format!("Local checking… · Remote {}", result.label()));
            (local.await, result)
        }
    };
    tx.send_replace(format!(
        "Local {} · Remote {}.",
        local.label(),
        remote.label()
    ));
}

// A standalone build can share a socket with an unrelated installation.
// Check the launcher's identity off the keyboard thread, before starting
// the ordinary updater, which rechecks the target under its own locks.
fn target(paths: &RuntimePaths) -> Result<(PathBuf, bool), Outcome> {
    if paths.is_remote() || binding::check(paths) != binding::BindingCheck::Bound {
        return Err(Outcome::Unsupported);
    }
    let current = std::env::current_exe().map_err(|_| Outcome::Failed)?;
    if crate::release_update::is_release(&current) {
        return Ok((current, true));
    }
    let path = crate::reopen::running(paths).ok_or(Outcome::Unsupported)?;
    let home = std::env::var_os("HOME").ok_or(Outcome::Failed)?;
    let service = ServiceSpec::for_current_user(paths.clone(), path.to_owned(), home.into())
        .map_err(|_| Outcome::Failed)?;
    if !service.registered_client().map_err(|_| Outcome::Failed)?
        && crate::reopen::replacement(paths).is_none()
    {
        return Err(Outcome::Unsupported);
    }
    let queue = UpdateQueue::open(paths)
        .map_err(|_| Outcome::Failed)?
        .ok_or(Outcome::Unsupported)?;
    if !queue.has_pending().map_err(|_| Outcome::Failed)? {
        let launcher = super::local_launcher(paths).map_err(|_| Outcome::Failed)?;
        if crate::source_update::Installation::detect(&launcher, &paths.config)
            .map_err(|_| Outcome::Failed)?
            .is_none()
        {
            return Err(Outcome::Unsupported);
        }
    }
    Ok((path.to_owned(), false))
}

pub(crate) async fn run(paths: &RuntimePaths) -> Outcome {
    let profile = paths.clone();
    let (executable, release) = match tokio::task::spawn_blocking(move || target(&profile)).await {
        Ok(Ok(target)) => target,
        Ok(Err(outcome)) => return outcome,
        Err(_) => return Outcome::Failed,
    };
    observe(super::worker(paths, &executable), release).await
}

async fn observe(mut command: tokio::process::Command, release: bool) -> Outcome {
    let Ok(mut child) = command.stdout(Stdio::piped()).spawn() else {
        return Outcome::Failed;
    };
    // Drop an oversized pipe before reaping. Closing the terminal does
    // not kill the updater, which writes its receipt only after finishing.
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    let receipt = child
        .stdout
        .take()
        .expect("piped updater stdout")
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .await;
    match child.wait().await {
        Ok(status) if !status.success() => return Outcome::Failed,
        Ok(_) if receipt.is_ok() && bytes.len() as u64 <= LIMIT => {}
        _ => return Outcome::Unconfirmed,
    }
    let Ok(reply) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Outcome::Unconfirmed;
    };
    match reply["state"].as_str() {
        Some("up_to_date") => Outcome::Current,
        Some("installed") => Outcome::Installed,
        None if reply["installed"] == true && reply["generation"].is_u64() => {
            if release {
                Outcome::Installed
            } else {
                Outcome::Updated
            }
        }
        _ => Outcome::Unconfirmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::process::Command;

    #[tokio::test]
    async fn an_explicit_worker_uses_the_bound_profile_and_waits_without_the_timer_flag() {
        let paths = RuntimePaths::new("/state path", "/config path").unwrap();
        let command = super::super::worker(&paths, Path::new("/verified/quip"));
        let invocation = command.as_std();
        assert_eq!(invocation.get_program(), "/verified/quip");
        assert_eq!(
            invocation.get_args().collect::<Vec<_>>(),
            [
                "--state-dir",
                "/state path",
                "--config-dir",
                "/config path",
                "update",
                "--wait"
            ]
        );
        use clap::Parser;
        let args = std::iter::once(invocation.get_program()).chain(invocation.get_args());
        let Some(crate::Action::Update(options)) =
            crate::Arguments::try_parse_from(args).unwrap().command
        else {
            panic!("expected an update");
        };
        assert!(options.wait_between_turns());
        let (_root, profile) = crate::fake_daemon::paths();
        drop(quip_runtime::StateGuard::acquire(&profile).unwrap());
        let queue = UpdateQueue::open(&profile).unwrap().unwrap();
        let now = quip_runtime::now_ms();
        drop(queue.begin_source_check(true, now).unwrap().unwrap());
        assert!(!queue.source_check_due(now).unwrap());
        assert!(
            queue
                .begin_source_check(options.automatic, now)
                .unwrap()
                .is_some()
        );

        let mut remote = paths;
        remote.remote = true;
        assert_eq!(run(&remote).await, Outcome::Unsupported);
    }

    #[tokio::test]
    async fn only_known_successful_receipts_become_update_notices() {
        async fn receipt(text: &str, code: &str, release: bool) -> Outcome {
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                r#"printf '%s' "$1"; exit "$2""#,
                "fixture",
                text,
                code,
            ]);
            observe(command, release).await
        }
        let json = r#"{"state":"up_to_date"}"#;
        assert_eq!(receipt(json, "0", false).await, Outcome::Current);
        assert_eq!(receipt(json, "1", false).await, Outcome::Failed);
        assert_eq!(
            receipt("service output", "0", false).await,
            Outcome::Unconfirmed
        );
        assert_eq!(
            receipt(r#"{"state":"installed"}"#, "0", true).await,
            Outcome::Installed
        );
        let service = r#"{"installed":true,"generation":2,"registration":"/private/path"}"#;
        assert_eq!(receipt(service, "0", false).await, Outcome::Updated);
        assert_eq!(receipt(service, "0", true).await, Outcome::Installed);
    }

    #[tokio::test]
    async fn one_host_can_finish_while_the_other_is_still_waiting() {
        let (tx, mut rx) = watch::channel(String::new());
        let (ready, wait) = tokio::sync::oneshot::channel();
        let check = report_both(&tx, async { wait.await.unwrap() }, async {
            Outcome::Unconfirmed
        });
        let view = async {
            rx.changed().await.unwrap();
            assert!(rx.borrow_and_update().contains("Remote update unconfirmed"));
            ready.send(Outcome::Current).unwrap();
            rx.changed().await.unwrap();
            let final_notice = rx.borrow();
            assert!(final_notice.contains("Local up to date"));
            assert!(final_notice.contains("Remote update unconfirmed"));
        };
        tokio::join!(check, view);
    }
}
