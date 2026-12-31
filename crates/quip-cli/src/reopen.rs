//! Replace an obsolete terminal with the verified local service generation.
//! No original argv (prompts, --new, approvals), daemon-supplied paths,
//! environment payloads or named draft files cross this boundary.
use super::{RuntimePaths, connect_cli, settings_tui};
use quip_runtime::settings::update_notes;
use quip_tui::{ClientOptions, Drafts, TerminalMode, TuiError};
use quip_types::LaunchResources;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions, Permissions},
    io::{self, BufWriter, IsTerminal, Seek, Write},
    os::fd::AsFd,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::Duration,
};

pub(super) const FLAG: &str = "--resume-after-update-v1";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer<D = Option<Drafts>> {
    state: PathBuf,
    config: PathBuf,
    launch: LaunchResources,
    remote: Option<connect_cli::Options>,
    fullscreen: Option<bool>,
    // Early v1 transfers predate the flag. Keep ordinary handoffs
    // readable by a predecessor during recovery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    offline: bool,
    drafts: D,
}

fn restore_paths(
    state: PathBuf,
    config: PathBuf,
    launch: LaunchResources,
    remote: bool,
) -> Result<RuntimePaths> {
    let mut paths = RuntimePaths::new(state, config)?;
    if !remote {
        launch.validate()?;
        paths.launch = launch.into();
    }
    Ok(paths)
}

fn official_launcher(path: &Path, image: &std::fs::Metadata) -> bool {
    path.symlink_metadata()
        .is_ok_and(|file| file.is_file() && file.dev() == image.dev() && file.ino() == image.ino())
        && crate::source_update::follows_main(path).unwrap_or(false)
}

// After the first Git update the launcher already resolves into the
// generation store. For the original Cargo file, pin its registered copy
// once, before an updater can replace that file. Never follow a new PATH
// entry to identify an old terminal.
pub(super) fn running(paths: &RuntimePaths) -> Option<&'static Path> {
    static RUNNING: OnceLock<Option<PathBuf>> = OnceLock::new();
    RUNNING
        .get_or_init(|| {
            let path = std::env::current_exe().ok()?.canonicalize().ok()?;
            if crate::cargo_install::root_of(&path).is_none() {
                return Some(path);
            }
            #[cfg(target_os = "linux")]
            let image = std::fs::metadata("/proc/self/exe").ok()?;
            #[cfg(not(target_os = "linux"))]
            let image = path.metadata().ok()?;
            if !official_launcher(&path, &image) {
                return None;
            }
            let home = std::env::var_os("HOME")?;
            let spec = quip_runtime::service::ServiceSpec::for_current_user(
                paths.clone(),
                path.clone(),
                home.into(),
            )
            .ok()?;
            if spec.executable != path {
                return None;
            }
            let pinned = spec.registered_launcher().ok()??;
            official_launcher(&path, &image).then_some(pinned)
        })
        .as_deref()
}

pub(super) fn replacement(paths: &RuntimePaths) -> Option<PathBuf> {
    quip_runtime::service::updated_client(paths, running(paths)?)
        .ok()
        .flatten()
}

struct LocalUpdateNotes(PathBuf);

impl quip_tui::UpdateNotesStore for LocalUpdateNotes {
    fn dismissed_through(&self) -> std::result::Result<u64, String> {
        update_notes::dismissed_through(&self.0)
            .map_err(|_| "Could not check which update notes you dismissed.".to_owned())
    }

    fn dismiss_through(&self, edition: u64) -> std::result::Result<(), String> {
        update_notes::dismiss_through(&self.0, edition)
            .map_err(|_| "Could not save your dismissal of the update notes.".to_owned())
    }
}

pub(super) fn options(paths: &RuntimePaths, drafts: Option<Drafts>) -> ClientOptions {
    let local = paths.clone();
    // Keep verification available for an older running generation, but
    // only offer to release a preview from the current installation.
    let registered_client = running(paths)
        .and_then(|path| {
            let home = std::env::var_os("HOME")?;
            let spec = quip_runtime::service::ServiceSpec::for_current_user(
                paths.clone(),
                path.to_owned(),
                home.into(),
            )
            .ok()?;
            spec.registered_client().ok()
        })
        .unwrap_or(false);
    ClientOptions {
        drafts,
        registered_client,
        update_notes: Some(Arc::new(LocalUpdateNotes(paths.config.clone()))),
        updated_client: running(paths).map(|_| {
            Arc::new(move || replacement(&local)) as Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>
        }),
        ..Default::default()
    }
}

pub(super) fn finish(
    paths: &RuntimePaths,
    remote: Option<connect_cli::Options>,
    offline: bool,
    outcome: std::result::Result<(), TuiError>,
) -> Result<()> {
    let Err(TuiError::Reopen(change)) = outcome else {
        return outcome.map_err(crate::chat_error);
    };
    replace(paths, remote, change.terminal, offline, &change.drafts)
}

// Linux can create an unnamed temporary file with the shell's normal
// file permissions. The replacement client requires an owner-only file.
// Check unlinking and set the mode before writing any draft bytes.
fn prepare_handoff(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 0
        || metadata.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::other(
            "could not create a private terminal handoff",
        ));
    }
    file.set_permissions(Permissions::from_mode(0o600))
}

pub(super) fn replace(
    paths: &RuntimePaths,
    mut remote: Option<connect_cli::Options>,
    terminal: TerminalMode,
    offline: bool,
    drafts: &Drafts,
) -> Result<()> {
    if let Some(options) = &mut remote {
        options.resume(drafts.session());
    }
    handoff(paths, remote, Some(terminal), offline, Some(drafts), None)
}

/// A verified upgrade can precede the first remote selection. In that
/// case the unopened target belongs to the new client. Once the editor
/// exists, only its exact session ID or picker may ever cross this boundary.
pub(super) fn connect(
    paths: &RuntimePaths,
    options: connect_cli::Options,
    terminal: Option<TerminalMode>,
    drafts: Option<&Drafts>,
) -> Result<()> {
    if let Some(drafts) = drafts {
        return replace(
            paths,
            Some(options),
            terminal.unwrap_or_default(),
            false,
            drafts,
        );
    }
    handoff(paths, Some(options), terminal, false, None, None)
}

/// Voluntary SSH refresh. The caller retains the draft and can reconnect
/// in the current process if activation changed or writing the handoff failed.
pub(super) fn refresh(
    paths: &RuntimePaths,
    options: connect_cli::Options,
    change: &quip_tui::Reopen,
) -> Result<()> {
    handoff(
        paths,
        Some(options),
        Some(change.terminal),
        false,
        Some(&change.drafts),
        Some(&change.executable),
    )
}

fn check_target(expected: Option<&Path>, installed: Option<&Path>) -> Result<()> {
    if expected.is_some() && expected != installed {
        return Err("The verified client changed during reconnect.".into());
    }
    Ok(())
}

fn handoff(
    paths: &RuntimePaths,
    remote: Option<connect_cli::Options>,
    terminal: Option<TerminalMode>,
    offline: bool,
    drafts: Option<&Drafts>,
    expected: Option<&Path>,
) -> Result<()> {
    // A terminal descriptor alone does not establish a controlling tty.
    // Fail while the current client can still recover its draft.
    drop(terminal_input()?);
    let transfer = Transfer {
        state: paths.state.clone(),
        config: paths.config.clone(),
        launch: if remote.is_some() {
            LaunchResources::default()
        } else {
            (*paths.launch).clone()
        },
        remote,
        fullscreen: terminal.map(|mode| mode == TerminalMode::Fullscreen),
        offline,
        drafts,
    };
    // An unlinked file has no reusable pathname. Large pasted files cannot
    // overflow the environment or deadlock a pipe during exec.
    let mut file = tempfile::tempfile()?;
    prepare_handoff(&file)?;
    {
        let mut writer = BufWriter::new(&mut file);
        serde_json::to_writer(&mut writer, &transfer)?;
        writer.flush()?;
    }
    if drafts.is_none() {
        eprintln!("Local Quip updated. Connecting with the verified client…");
    } else {
        eprintln!("Quip updated. Reopening this chat…");
    }
    // The SSH tunnel and terminal have been released, and a large paste
    // could have taken time to encode. Never exec the earlier path on
    // trust. A later activation may now be pending or complete.
    // A failed exec can overwrite fd 0. Keep the original terminal, including
    // its file status flags, until exec succeeds.
    let tty = io::stdin().as_fd().try_clone_to_owned()?;
    let mut waiting = false;
    loop {
        file.rewind()?;
        let installed = replacement(paths);
        check_target(expected, installed.as_deref())?;
        if let Some(executable) = installed {
            let error = Command::new(executable)
                .arg(FLAG)
                .stdin(file.try_clone()?)
                .exec();
            // A failed exec may already have replaced descriptor zero.
            rustix::stdio::dup2_stdin(&tty)?;
            if drafts.is_none() || expected.is_some() {
                return Err(error.into());
            }
            eprintln!("Could not start the installed Quip client ({error}).");
        }
        if drafts.is_none() {
            return Err(
                "The updated Quip client is no longer available. Try connecting again.".into(),
            );
        }
        if !waiting {
            eprintln!(
                "Waiting for the verified Quip client. Draft retained. Ctrl+C to discard and close."
            );
            waiting = true;
        }
        if !tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(retry_after(Duration::from_secs(2)))
        })? {
            return Ok(());
        }
    }
}

pub(super) async fn retry_after(delay: Duration) -> io::Result<bool> {
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal.map(|_| false),
        _ = tokio::time::sleep(delay) => Ok(true),
    }
}

/// Keep the transfer intact until the local daemon answers. A second
/// activation could already be draining it by the time exec completes.
async fn local_ready(paths: &RuntimePaths) -> Result<()> {
    let mut client = quip_runtime::Client::connect(paths).await?;
    let reply = client
        .request(quip_types::ClientAction::GetDisplayProfile)
        .await?;
    if !matches!(reply, quip_types::ServerResult::DisplayProfile(_)) {
        return Err("The daemon did not confirm the terminal connection.".into());
    }
    Ok(())
}

/// The handoff occupies fd 0. Reopen the actual terminal device for the
/// event reader. On macOS, /dev/tty accepts reads but kqueue rejects it.
/// Derive the name from the output descriptor, never from the transfer.
fn terminal_input() -> io::Result<File> {
    use rustix::{
        fs::{Mode, OFlags, fstat, open},
        termios::{tcgetpgrp, ttyname},
    };
    let output = io::stdout();
    let name = ttyname(&output, Vec::new())?;
    let control = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let input = open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    if fstat(&input)?.st_rdev != fstat(&output)?.st_rdev
        || tcgetpgrp(&input)? != tcgetpgrp(&control)?
    {
        return Err(io::Error::other(
            "the terminal changed while reopening Quip",
        ));
    }
    Ok(File::from(input))
}

/// Before argument normalization or any reads of piped prompts. Require
/// Quip's private, unlinked descriptor and the controlling terminal.
pub(super) fn resume() -> Result<()> {
    let input = io::stdin();
    let stat = rustix::fs::fstat(&input)?;
    if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file()
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o077 != 0
        || stat.st_nlink != 0
        || !io::stdout().is_terminal()
    {
        return Err("missing private Quip terminal handoff".into());
    }
    let tty = terminal_input()?;
    let transfer: Transfer = serde_json::from_reader(input.lock())
        .map_err(|_| "could not restore the updated terminal's draft")?;
    rustix::stdio::dup2_stdin(&tty)?;
    let paths = restore_paths(
        transfer.state,
        transfer.config,
        transfer.launch,
        transfer.remote.is_some(),
    )?;
    let mode = transfer.fullscreen.map(|fullscreen| {
        if fullscreen {
            TerminalMode::Fullscreen
        } else {
            TerminalMode::Regular
        }
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(async {
        if let Some(remote) = transfer.remote {
            return connect_cli::run(&paths, remote, mode, transfer.drafts).await;
        }
        let drafts = transfer.drafts.ok_or("missing local terminal draft")?;
        let mode = mode.ok_or("missing local terminal mode")?;
        // A local re-exec bypasses the regular launch path. Restore its
        // update timer without replaying any launch prompt.
        let _updates = (!transfer.offline).then(|| crate::update_cli::automatic::watch(&paths));
        let mut waiting = false;
        while !matches!(
            tokio::time::timeout(Duration::from_secs(5), local_ready(&paths)).await,
            Ok(Ok(()))
        ) {
            if !waiting {
                eprintln!(
                    "Waiting for the updated daemon. Draft retained. Ctrl+C to discard and close."
                );
                waiting = true;
            }
            if !retry_after(Duration::from_secs(2)).await? {
                return Ok(());
            }
            if replacement(&paths).is_some() {
                return replace(&paths, None, mode, transfer.offline, &drafts);
            }
        }
        let launch = drafts.launch().into();
        let mut client = options(&paths, Some(drafts));
        if !transfer.offline {
            client.manual_update = Some(crate::update_cli::manual::check(&paths, None));
        }
        client.source = Some(Arc::new(settings_tui::SettingsSource));
        let outcome = client.open(paths.clone(), launch, Some(mode)).await;
        finish(&paths, None, transfer.offline, outcome)
    });
    quip_runtime::providers::stop_credential_commands();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ClientAction, LaunchExtensions, ServerResult};

    #[test]
    fn ssh_refresh_only_executes_the_generation_that_passed_the_protocol_check() {
        let checked = Some(Path::new("/store/checked/quip"));
        let later = Some(Path::new("/store/later/quip"));
        assert!(check_target(checked, checked).is_ok());
        assert!(check_target(checked, later).is_err());
        assert!(check_target(checked, None).is_err());
        // Mandatory recovery negotiates again and may cross several versions.
        assert!(check_target(None, later).is_ok());
    }

    #[test]
    fn terminal_handoff_restores_the_actual_device_for_input() {
        use rustix::{
            fs::{Mode, OFlags, open},
            pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        };
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = open(
            ptsname(&master, Vec::new()).unwrap().as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).unwrap();
        rustix::fs::fcntl_setfl(
            &master,
            rustix::fs::fcntl_getfl(&master).unwrap() | OFlags::NONBLOCK,
        )
        .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::restored_device_fixture"),
                "--ignored",
            ])
            .env_clear()
            .env("QUIP_TEST_RESTORE_TTY", "1")
            .stdin(tempfile::tempfile().unwrap())
            .stdout(slave)
            .spawn()
            .unwrap();
        // Darwin waits for the terminal's output queue to drain on exit.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        let mut buf = [0; 2048];
        loop {
            let status = child.try_wait().unwrap();
            if let Ok(n) = rustix::io::read(&master, &mut buf[..]) {
                output.extend_from_slice(&buf[..n]);
            }
            if let Some(status) = status {
                assert!(status.success(), "{}", String::from_utf8_lossy(&output));
                break;
            }
            if std::time::Instant::now() >= end {
                drop(master);
                let _ = child.kill();
                let _ = child.wait();
                panic!("terminal restore timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(String::from_utf8_lossy(&output).contains("running 1 test"));
    }

    #[test]
    #[ignore = "subprocess of terminal_handoff_restores_the_actual_device_for_input"]
    fn restored_device_fixture() {
        if std::env::var_os("QUIP_TEST_RESTORE_TTY").is_none() {
            return;
        }
        rustix::process::setsid().unwrap();
        assert!(terminal_input().is_err());
        rustix::process::ioctl_tiocsctty(io::stdout()).unwrap();
        assert!(!io::stdin().is_terminal());
        rustix::stdio::dup2_stdin(terminal_input().unwrap()).unwrap();
        assert_eq!(
            rustix::termios::ttyname(io::stdin(), Vec::new()).unwrap(),
            rustix::termios::ttyname(io::stdout(), Vec::new()).unwrap()
        );
    }

    #[test]
    fn terminal_handoff_is_private_even_with_ordinary_shell_permissions() {
        // Exercise the Linux unnamed-file modes without changing the
        // process-wide umask underneath other tests.
        for mode in [0o666, 0o664, 0o644, 0o600] {
            let file = tempfile::tempfile().unwrap();
            file.set_permissions(Permissions::from_mode(mode)).unwrap();
            prepare_handoff(&file).unwrap();
            let metadata = file.metadata().unwrap();
            assert_eq!(metadata.mode() & 0o777, 0o600);
            assert_eq!(metadata.nlink(), 0);
        }
    }

    #[test]
    fn terminal_handoff_refuses_a_file_that_still_has_a_name() {
        let named = tempfile::NamedTempFile::new().unwrap();
        assert!(prepare_handoff(named.as_file()).is_err());
        assert_eq!(named.as_file().metadata().unwrap().len(), 0);
    }

    #[test]
    fn regular_launcher_must_be_the_same_official_git_executable() {
        use crate::cargo_install::tests::write_tracker;
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("bin/quip");
        std::fs::create_dir(launcher.parent().unwrap()).unwrap();
        std::fs::write(&launcher, "original").unwrap();
        let image = launcher.metadata().unwrap();
        assert!(!official_launcher(&launcher, &image));
        let record = |query: &str| {
            let id = format!(
                "quip-cli 0.1.0 (git+https://github.com/sam0x17/quip{query}#{})",
                "a".repeat(40)
            );
            write_tracker(root.path(), &[(&id, serde_json::json!({"bins": ["quip"]}))]);
        };
        record("?branch=other");
        assert!(!official_launcher(&launcher, &image));
        record("");
        assert!(official_launcher(&launcher, &image));
        let copy = root.path().join("copy");
        std::fs::copy(&launcher, &copy).unwrap();
        std::fs::rename(copy, &launcher).unwrap();
        assert!(!official_launcher(&launcher, &image));
    }

    #[tokio::test]
    async fn reopening_checks_the_local_daemon_with_the_original_launch_restrictions() {
        let (_root, paths) = crate::fake_daemon::paths();
        let launch = LaunchResources {
            exact_session: true,
            no_context_files: true,
            no_skills: true,
            no_prompt_templates: true,
            extensions: LaunchExtensions {
                no_extensions: true,
                paths: Vec::new(),
            },
            system_prompt: Some("resolved at launch".into()),
            ..Default::default()
        };
        let restored = restore_paths(
            paths.state.clone(),
            paths.config.clone(),
            launch.clone(),
            false,
        )
        .unwrap();
        assert!(local_ready(&restored).await.is_err());
        let remote = restore_paths(
            paths.state.clone(),
            paths.config.clone(),
            launch.clone(),
            true,
        )
        .unwrap();
        assert_eq!(*remote.launch, LaunchResources::default());
        let daemon = crate::fake_daemon::serve(&paths, move |action| match action {
            ClientAction::SetLaunchResources(resources) if **resources == launch => {
                Ok(ServerResult::LaunchResourcesSet)
            }
            ClientAction::GetDisplayProfile => Ok(ServerResult::DisplayProfile(None)),
            _ => panic!("unexpected request during terminal recovery"),
        });
        local_ready(&restored).await.unwrap();
        assert!(matches!(
            daemon.await.unwrap().as_slice(),
            [
                ClientAction::SetLaunchResources(_),
                ClientAction::GetDisplayProfile
            ]
        ));
    }

    #[test]
    fn an_unopened_connection_preserves_the_typed_target_and_default_screen_mode() {
        let remote = serde_json::json!({
            "host": "sam@server",
            "target": ["~/work/test space", "new project"],
            "dir": null,
            "chat": null,
            "new": true,
            "port": 2222,
            "identity": "/private/local-key"
        });
        let transfer: Transfer = Transfer {
            state: "/state".into(),
            config: "/config".into(),
            launch: LaunchResources::default(),
            remote: Some(serde_json::from_value(remote.clone()).unwrap()),
            fullscreen: None,
            offline: false,
            drafts: None,
        };
        let bytes = serde_json::to_vec(&transfer).unwrap();
        let restored: Transfer = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_value(restored.remote).unwrap(), remote);
        assert_eq!(restored.fullscreen, None);
        assert!(restored.drafts.is_none());
    }

    #[test]
    fn offline_survives_reopening_and_earlier_v1_transfers_stay_readable() {
        for offline in [false, true] {
            let transfer = Transfer {
                state: "/state".into(),
                config: "/config".into(),
                launch: LaunchResources::default(),
                remote: None,
                fullscreen: Some(false),
                offline,
                drafts: (),
            };
            let value = serde_json::to_value(&transfer).unwrap();
            assert_eq!(value.get("offline").is_some(), offline);
            let restored: Transfer<()> = serde_json::from_value(value).unwrap();
            assert_eq!(restored.offline, offline);
        }
    }

    #[test]
    fn invalid_launch_resources_cannot_silently_be_replaced_with_defaults() {
        let (_root, paths) = crate::fake_daemon::paths();
        let launch = LaunchResources {
            skills: vec!["relative".into()],
            ..Default::default()
        };
        assert!(restore_paths(paths.state, paths.config, launch, false).is_err());
    }
}
