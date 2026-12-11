//! The control socket checks (CP §16), on temporary homes laid out as Codex's
//! daemon lays them out, and on layouts it never makes.

mod support;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;

use quip_codex_pipe::socket::{self, CONTROL_SOCKET};
use quip_codex_pipe::{ConnectOptions, Connection, Error, Untrusted};

/// The current effective uid: the owner of whatever the test creates.
fn uid(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().uid()
}

struct Layout {
    home: tempfile::TempDir,
    dir: tempfile::TempDir,
    listener: UnixListener,
}

impl Layout {
    /// A daemon's layout with a bound socket.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let dir = support::daemon_dir();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        support::publish(home.path(), &socket);
        Self {
            home,
            dir,
            listener,
        }
    }

    fn verify(&self) -> Result<socket::TrustedSocket, Error> {
        socket::verify(self.home.path())
    }
}

fn untrusted(result: Result<socket::TrustedSocket, Error>) -> Untrusted {
    match result {
        Err(Error::SocketUntrusted(reason)) => reason,
        other => panic!("not untrusted: {other:?}"),
    }
}

#[test]
fn the_daemons_own_layout_is_trusted() {
    let layout = Layout::new();
    let trusted = layout.verify().unwrap();
    let expected = std::fs::canonicalize(layout.dir.path()).unwrap().join("s");
    assert_eq!(trusted.path(), expected);
    assert_eq!(
        socket::control_socket(layout.home.path()),
        layout.home.path().join(CONTROL_SOCKET)
    );
}

#[test]
fn a_relative_symlink_resolves_against_its_directory() {
    // A short home under /tmp keeps the socket path within `sun_path`.
    let home = support::daemon_dir();
    let control = home.path().join("app-server-control");
    std::fs::create_dir_all(control.join("d")).unwrap();
    std::fs::set_permissions(control.join("d"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let _listener = UnixListener::bind(control.join("d/s")).unwrap();
    std::os::unix::fs::symlink("d/s", control.join("app-server-control.sock")).unwrap();
    let trusted = socket::verify(home.path()).unwrap();
    assert_eq!(
        trusted.path(),
        std::fs::canonicalize(control.join("d")).unwrap().join("s")
    );
}

#[test]
fn a_symlink_to_a_symlink_is_refused() {
    let layout = Layout::new();
    let home = tempfile::tempdir().unwrap();
    let hop = support::daemon_dir();
    std::os::unix::fs::symlink(layout.dir.path().join("s"), hop.path().join("s")).unwrap();
    support::publish(home.path(), &hop.path().join("s"));
    assert_eq!(untrusted(socket::verify(home.path())), Untrusted::NotSocket);
}

#[test]
fn no_symlink_or_a_stale_one_means_the_daemon_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let error = socket::verify(home.path()).unwrap_err();
    assert!(matches!(error, Error::DaemonNotRunning), "{error:?}");
    assert_eq!(error.code(), Some("codex.pipe_daemon_not_running"));

    let layout = Layout::new();
    std::fs::remove_file(layout.dir.path().join("s")).unwrap();
    assert!(matches!(layout.verify(), Err(Error::DaemonNotRunning)));

    let gone = tempfile::tempdir().unwrap();
    support::publish(gone.path(), Path::new("/nonexistent-quip-daemon-dir/s"));
    assert!(matches!(
        socket::verify(gone.path()),
        Err(Error::DaemonNotRunning)
    ));
}

#[test]
fn a_socket_bound_at_the_published_path_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let short = support::daemon_dir();
    let control = short.path().join("app-server-control");
    std::fs::create_dir(&control).unwrap();
    let _listener = UnixListener::bind(control.join("app-server-control.sock")).unwrap();
    assert_eq!(
        untrusted(socket::verify(short.path())),
        Untrusted::NotSymlink
    );

    // A plain file there is refused the same way.
    let control = home.path().join("app-server-control");
    std::fs::create_dir(&control).unwrap();
    std::fs::write(control.join("app-server-control.sock"), b"").unwrap();
    let error = socket::verify(home.path()).unwrap_err();
    assert_eq!(error.code(), Some("codex.pipe_socket_untrusted"));
}

#[test]
fn a_directory_others_can_enter_is_refused() {
    for mode in [0o750, 0o755, 0o777, 0o711, 0o701, 0o1777, 0o500] {
        let layout = Layout::new();
        std::fs::set_permissions(layout.dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            untrusted(layout.verify()),
            Untrusted::DirMode,
            "mode {mode:o}"
        );
        std::fs::set_permissions(layout.dir.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }
}

#[test]
fn a_directory_or_socket_owned_by_someone_else_is_refused() {
    let layout = Layout::new();
    let me = uid(layout.dir.path());
    assert_eq!(
        untrusted(socket::verify_for(layout.home.path(), me.wrapping_add(1))),
        Untrusted::DirOwner
    );

    // Changing owners needs root: the Linux container run covers these.
    if me != 0 {
        eprintln!("skipping the chown cases: not root");
        return;
    }
    let layout = Layout::new();
    std::os::unix::fs::chown(layout.dir.path(), Some(1), None).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::DirOwner);

    let layout = Layout::new();
    std::os::unix::fs::chown(layout.dir.path().join("s"), Some(1), None).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::SocketOwner);
}

#[test]
fn a_target_that_is_not_a_socket_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let dir = support::daemon_dir();
    std::fs::write(dir.path().join("s"), b"").unwrap();
    support::publish(home.path(), &dir.path().join("s"));
    assert_eq!(untrusted(socket::verify(home.path())), Untrusted::NotSocket);

    let other = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("d")).unwrap();
    support::publish(other.path(), &dir.path().join("d"));
    assert_eq!(
        untrusted(socket::verify(other.path())),
        Untrusted::NotSocket
    );
}

#[test]
fn a_target_whose_directory_is_a_file_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let dir = support::daemon_dir();
    let file = dir.path().join("f");
    std::fs::write(&file, b"").unwrap();
    support::publish(home.path(), &file.join("s"));
    assert_eq!(
        untrusted(socket::verify(home.path())),
        Untrusted::DirNotDirectory
    );
}

#[tokio::test]
async fn connect_refuses_an_untrusted_socket_without_connecting() {
    let layout = Layout::new();
    std::fs::set_permissions(layout.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = Connection::connect(layout.home.path(), ConnectOptions::new("0.1.0"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::SocketUntrusted(Untrusted::DirMode)),
        "{error:?}"
    );
    layout.listener.set_nonblocking(true).unwrap();
    assert!(layout.listener.accept().is_err(), "nothing connected");
}

#[tokio::test]
async fn a_socket_nobody_listens_on_means_the_daemon_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let dir = support::daemon_dir();
    let socket = dir.path().join("s");
    drop(UnixListener::bind(&socket).unwrap());
    support::publish(home.path(), &socket);
    socket::verify(home.path()).unwrap();
    let error = Connection::connect(home.path(), ConnectOptions::new("0.1.0"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::DaemonNotRunning), "{error:?}");
}
