//! A daemon exits without dropping its child. Only the child inherits the
//! engine lease, exactly as stdin in both managed launches.

use quip_tools::process::{Liveness, identity, liveness};
use std::{
    fs::{self, File},
    io::Read,
    os::unix::net::UnixStream,
    path::Path,
    process::Stdio,
    time::Duration,
};

use tokio::{
    process::Command,
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(10);

// Re-execute only the named helper. Running the ignored tests directly
// must neither exit the test process nor open anything in its directory.
fn subprocess(test: &str) -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--ignored", "--exact", test])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    child
}

// The private socket closes on panic too. Never signal a discovered PID.
#[test]
#[ignore = "engine subprocess for the lease test"]
fn hold_stdin() {
    if std::env::var_os("QUIP_TEST_HOLD_LEASE").is_some() {
        let mut stop = UnixStream::connect("control").unwrap();
        stop.set_read_timeout(Some(WAIT)).unwrap();
        assert_eq!(stop.read(&mut [0]).unwrap(), 0);
    }
}

fn launch(root: &Path, lease: File) -> tokio::process::Child {
    subprocess("engine::generations::survivor::hold_stdin")
        .env("QUIP_TEST_HOLD_LEASE", "1")
        .current_dir(root)
        .stdin(Stdio::from(lease))
        .process_group(0)
        .spawn()
        .unwrap()
}

pub(in crate::engine) fn crash(lease: File) -> ! {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let worker = launch(Path::new("."), lease);
    let live = identity(worker.id().unwrap()).unwrap().unwrap();
    fs::write("identity", serde_json::to_vec(&live).unwrap()).unwrap();
    std::process::exit(86);
}

pub(in crate::engine) async fn check<E: std::fmt::Debug>(
    daemon: &str,
    take: fn(&Path) -> Result<File, E>,
    held: fn(&E) -> bool,
) {
    use std::os::unix::fs::DirBuilderExt;
    let fixture = tempfile::tempdir_in("/tmp").unwrap();
    let root = fixture.path().join("managed");
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let listener = tokio::net::UnixListener::bind(root.join("control")).unwrap();
    let mut owner = subprocess(daemon)
        .env("QUIP_TEST_CRASH_DAEMON", "1")
        .current_dir(&root)
        .spawn()
        .unwrap();
    let status = timeout(WAIT, owner.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(86));
    let (control, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let live = serde_json::from_slice(&fs::read(root.join("identity")).unwrap()).unwrap();
    assert_eq!(liveness(&live), Liveness::Running);
    let refusal = take(&root).unwrap_err();
    assert!(held(&refusal), "{refusal:?}");
    assert_eq!(liveness(&live), Liveness::Running);

    drop(control);
    timeout(WAIT, async {
        while liveness(&live) != Liveness::Exited {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("orphaned engine did not exit");
    let lease = super::settled_lease(|| take(&root), held).await.unwrap();
    let mut replacement = launch(&root, lease);
    let (control, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    assert!(held(&take(&root).unwrap_err()));
    drop(control);
    assert!(
        timeout(WAIT, replacement.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
