//! Compare a regular launcher, a symlink and the staged test image on
//! private sockets. The service manager and lifecycle are synthetic.
use super::*;
use std::{fs, os::unix::fs::symlink, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

#[cfg(all(
    feature = "review-fixtures",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) mod mounted;

const SERVER: &str = "service::review::client::tests::installed::server";
const CLIENT: &str = "service::review::client::tests::installed::client";
const LAUNCHER: &str = "service::review::client::tests::installed::launcher";

struct Actor {
    task: Child,
    output: BufReader<ChildStdout>,
}

impl Actor {
    fn spawn(path: &Path, directory: &Path, name: &str) -> Self {
        let mut task = Command::new(path)
            .env_clear()
            .env("HOME", directory)
            .current_dir(directory)
            .args(["--ignored", "--exact", "--nocapture", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = BufReader::new(task.stdout.take().unwrap());
        Self { task, output }
    }

    async fn send(&mut self, bytes: &[u8]) {
        self.task
            .stdin
            .as_mut()
            .unwrap()
            .write_all(bytes)
            .await
            .unwrap();
    }

    async fn wait_for(&mut self, expected: &str) {
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                self.output.read_line(&mut line).await.unwrap(),
                0,
                "missing {expected}"
            );
            if line.trim() == expected {
                return;
            }
        }
    }
}

#[tokio::test]
#[ignore = "runs two isolated copies of the test executable without debug sections"]
async fn installed_peers_reject_replacement_of_the_staged_image() {
    timeout(Duration::from_secs(100), async {
        let exe = std::env::current_exe().unwrap();
        let fixture = update::tests::Fixture::running_copy(&exe).await;
        let mut status = fixture.daemon.inspect().await.unwrap().unwrap();
        let image = status.identity.executable.clone();
        let paths = &fixture.manager.spec.paths;
        let dir = tempfile::tempdir().unwrap();
        let mut server = Actor::spawn(&image, dir.path(), SERVER);
        status.identity.pid = server.task.id().unwrap();
        applied(paths, &status.identity);
        let mut input = serde_json::to_vec(&status).unwrap();
        input.push(b'\n');
        server.send(&input).await;
        server.wait_for("listening").await;
        // Setup stages a copy of Cargo's regular executable. The update
        // helper can verify that launcher's digest without changing the
        // file mapped by a running terminal. Exercise both launch forms.
        let home = &fixture.manager.spec.home;
        let bin = home.join(".cargo/bin");
        fs::create_dir_all(&bin).unwrap();
        let launcher = bin.join("quip");
        fs::rename(&fixture.manager.spec.executable, &launcher).unwrap();
        for linked in [false, true] {
            if linked {
                let next = bin.join("next");
                symlink(&image, &next).unwrap();
                fs::rename(next, &launcher).unwrap();
            }
            let spec = ServiceSpec::for_current_user(paths.clone(), launcher.clone(), home.clone())
                .unwrap();
            assert_eq!(spec.registered_client().unwrap(), linked);
            if !linked {
                assert_eq!(spec.registered_launcher().unwrap().as_ref(), Some(&image));
            }
            let mut probe = Actor::spawn(&launcher, dir.path(), LAUNCHER);
            probe.send(&input).await;
            assert!(probe.task.wait().await.unwrap().success());
        }
        let mut client = Actor::spawn(&image, dir.path(), CLIENT);
        client.send(&input).await;
        server.wait_for("verified").await;
        client.wait_for("verified").await;
        // Identical bytes at the same registered path, different inode.
        let other = image.with_file_name("replacement");
        fs::copy(&image, &other).unwrap();
        fs::rename(other, &image).unwrap();
        server.send(b"check\n").await;
        client.send(b"check\n").await;
        for mut actor in [server, client] {
            actor.wait_for("rejected").await;
            assert!(actor.task.wait().await.unwrap().success());
        }
    })
    .await
    .expect("installed peers timed out");
}

fn read_status() -> LifecycleStatus {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn setup() -> (LifecycleStatus, RuntimePaths, Arc<dyn CommandRunner>) {
    let status = read_status();
    let daemon = &status.identity;
    assert_eq!(daemon.executable, std::env::current_exe().unwrap());
    let paths = RuntimePaths::new(&daemon.state_dir, &daemon.config_dir).unwrap();
    let manager = runner(&paths, &status);
    (status, paths, manager)
}

pub(crate) fn applied(paths: &RuntimePaths, identity: &DaemonIdentity) {
    SettingsStore::open(&paths.config)
        .unwrap()
        .record_applied(
            &paths.state,
            None,
            &crate::settings::Settings::default(),
            identity,
            1,
        )
        .unwrap();
}

pub(crate) fn runner(paths: &RuntimePaths, status: &LifecycleStatus) -> Arc<dyn CommandRunner> {
    let daemon = &status.identity;
    let owner = ownership::candidate(paths).unwrap();
    let spec = ServiceSpec {
        platform: ServicePlatform::current(),
        executable: daemon.executable.clone(),
        home: owner.identity.home,
        paths: paths.clone(),
        uid: rustix::process::geteuid().as_raw(),
    };
    let layout = ownership::paths(&spec, false).unwrap();
    let runner = update::tests::FakeDaemon::reporting(layout, status.clone());
    Arc::new(runner)
}

fn pid(socket: &UnixStream) -> u32 {
    let cred = socket.peer_cred().unwrap();
    assert_eq!(cred.uid(), rustix::process::geteuid().as_raw());
    u32::try_from(cred.pid().unwrap()).unwrap()
}

fn replacement() {
    println!("verified");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line, "check\n");
}

#[tokio::test]
#[ignore = "subprocess of the installed peer check"]
async fn launcher() {
    let status = read_status();
    let mut socket = UnixStream::connect("review.sock").await.unwrap();
    assert_eq!(pid(&socket), status.identity.pid);
    // Keep the process alive until the server has checked its mapping.
    assert_eq!(socket.read_u8().await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "subprocess of the installed peer check"]
async fn server() {
    let (status, paths, manager) = setup();
    assert_eq!(status.identity.pid, std::process::id());
    let service = UnixListener::bind("review.sock").unwrap();
    println!("listening");
    for linked in [false, true] {
        let (mut socket, _) = service.accept().await.unwrap();
        let inspector = SystemInspector::default();
        let peer = inspector.identity(pid(&socket)).unwrap().unwrap();
        require_peer(&peer, &inspector).unwrap();
        let proof = InstalledClient::verify_with(&paths, &peer, &status, manager.clone()).await;
        assert_eq!(proof.is_ok(), linked);
        assert_eq!(pid(&socket), peer.pid);
        socket.write_u8(1).await.unwrap();
    }
    let (mut socket, _) = service.accept().await.unwrap();
    let peer = SystemInspector::default()
        .identity(pid(&socket))
        .unwrap()
        .unwrap();
    let proof = InstalledClient::verify_with(&paths, &peer, &status, manager.clone())
        .await
        .unwrap();
    proof.recheck(&paths, &peer, &status).await.unwrap();
    let mut changed = status.clone();
    changed.generation += 1;
    assert!(proof.recheck(&paths, &peer, &changed).await.is_err());
    replacement();
    assert!(proof.recheck(&paths, &peer, &status).await.is_err());
    assert!(
        InstalledClient::verify_with(&paths, &peer, &status, manager)
            .await
            .is_err()
    );
    assert_eq!(pid(&socket), peer.pid);
    socket.write_u8(1).await.unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 1);
    println!("rejected");
}

#[tokio::test]
#[ignore = "subprocess of the installed peer check"]
async fn client() {
    let (status, paths, manager) = setup();
    let mut socket = UnixStream::connect("review.sock").await.unwrap();
    let peer = pid(&socket);
    assert_eq!(peer, status.identity.pid);
    let proof = InstalledDaemon::verify_with(&paths, peer, &status, manager.clone())
        .await
        .unwrap();
    assert_eq!(proof.process.pid, peer);
    replacement();
    assert!(
        InstalledDaemon::verify_with(&paths, peer, &status, manager)
            .await
            .is_err()
    );
    assert_eq!(pid(&socket), peer);
    socket.write_u8(1).await.unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 1);
    println!("rejected");
}
