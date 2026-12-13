//! The control socket checks (CP §3.3, §16), on temporary homes laid out as
//! Codex's daemon lays them out, under a temporary stand-in for `/tmp`, and
//! on layouts it never makes.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use quip_codex_pipe::socket::{self, CONTROL_SOCKET};
use quip_codex_pipe::{ConnectOptions, Error, Untrusted};

struct Layout {
    home: tempfile::TempDir,
    root: tempfile::TempDir,
    listener: UnixListener,
    socket: PathBuf,
}

impl Layout {
    /// A daemon's layout with a bound socket.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = support::temporary_root();
        let (listener, socket) = support::bind(home.path(), root.path());
        Self {
            home,
            root,
            listener,
            socket,
        }
    }

    fn verify(&self) -> Result<socket::TrustedSocket, Error> {
        self.verify_home(self.home.path())
    }

    fn verify_home(&self, home: &Path) -> Result<socket::TrustedSocket, Error> {
        support::verify(home, self.root.path())
    }

    fn directory(&self) -> PathBuf {
        self.socket.parent().unwrap().to_owned()
    }

    fn nothing_connected(&self) -> bool {
        self.listener.set_nonblocking(true).unwrap();
        self.listener.accept().is_err()
    }
}

fn untrusted(result: Result<socket::TrustedSocket, Error>) -> Untrusted {
    match result {
        Err(Error::SocketUntrusted(reason)) => reason,
        other => panic!("not untrusted: {other:?}"),
    }
}

fn link(home: &Path) -> PathBuf {
    socket::control_socket(home)
}

#[test]
fn the_daemons_own_layout_is_trusted() {
    let layout = Layout::new();
    let trusted = layout.verify().unwrap();
    assert_eq!(trusted.path(), layout.socket);
    let directory = std::fs::canonicalize(layout.root.path())
        .unwrap()
        .join(format!("codex-daemon-{}", support::uid(layout.root.path())));
    assert_eq!(trusted.path().parent().unwrap(), directory);
    assert_eq!(trusted.path().file_name().unwrap().len(), 64);
    assert_eq!(
        socket::control_socket(layout.home.path()),
        layout.home.path().join(CONTROL_SOCKET)
    );
}

#[test]
fn a_codex_home_reached_through_a_symlink_names_the_same_socket() {
    let layout = Layout::new();
    let aliases = tempfile::tempdir().unwrap();
    let alias = aliases.path().join("home");
    std::os::unix::fs::symlink(layout.home.path(), &alias).unwrap();
    assert_eq!(layout.verify_home(&alias).unwrap().path(), layout.socket);
}

#[test]
fn a_link_from_another_home_is_refused_without_connecting() {
    // A CODEX_HOME copied or restored from another home keeps a link to the
    // other home's daemon, which is running in the same directory.
    let layout = Layout::new();
    let copy = tempfile::tempdir().unwrap();
    support::publish(copy.path(), &layout.socket);
    assert_eq!(
        untrusted(layout.verify_home(copy.path())),
        Untrusted::WrongTarget
    );
    assert!(layout.nothing_connected());
}

#[tokio::test]
async fn connect_refuses_a_link_from_another_home_before_the_handshake() {
    let fake = support::FakeDaemon::start(support::Script::default()).await;
    let copy = tempfile::tempdir().unwrap();
    let target = std::fs::read_link(link(fake.codex_home())).unwrap();
    support::publish(copy.path(), &target);
    let error = support::connect_in(copy.path(), fake.root(), ConnectOptions::new("0.1.0"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::SocketUntrusted(Untrusted::WrongTarget)),
        "{error:?}"
    );
    assert!(fake.frames().is_empty(), "nothing reached the daemon");
    assert!(fake.upgrade_paths().is_empty());
}

#[test]
fn a_link_anywhere_else_the_user_owns_is_refused() {
    let layout = Layout::new();

    // Another owner-only directory with a socket in it, as an agent's.
    let other = support::temporary_root();
    std::fs::set_permissions(other.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let _agent = UnixListener::bind(other.path().join("s")).unwrap();
    let home = tempfile::tempdir().unwrap();
    support::publish(home.path(), &other.path().join("s"));
    assert_eq!(
        untrusted(layout.verify_home(home.path())),
        Untrusted::WrongTarget
    );
}

#[test]
fn a_relative_link_to_the_daemons_socket_is_refused() {
    // Codex compares the link as written (by path components, as Quip does),
    // and writes it absolute.
    let layout = Layout::new();
    let control = layout.home.path().join("app-server-control");
    let mut relative = PathBuf::new();
    for _ in std::fs::canonicalize(&control).unwrap().components() {
        relative.push("..");
    }
    let relative = relative.join(layout.socket.strip_prefix("/").unwrap());
    std::fs::remove_file(link(layout.home.path())).unwrap();
    std::os::unix::fs::symlink(&relative, link(layout.home.path())).unwrap();
    assert_eq!(
        std::fs::canonicalize(link(layout.home.path())).unwrap(),
        layout.socket,
        "the relative link names the socket"
    );
    assert_eq!(untrusted(layout.verify()), Untrusted::WrongTarget);
}

#[test]
fn a_symlinked_daemon_directory_is_refused() {
    let layout = Layout::new();
    let real = layout.root.path().join("real");
    std::fs::rename(layout.directory(), &real).unwrap();
    std::os::unix::fs::symlink(&real, layout.directory()).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::DirNotDirectory);
}

#[test]
fn a_socket_that_is_a_symlink_is_refused() {
    let layout = Layout::new();
    let elsewhere = support::temporary_root();
    let moved = elsewhere.path().join("s");
    std::fs::rename(&layout.socket, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &layout.socket).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::NotSocket);
}

#[test]
fn no_symlink_or_a_stale_one_means_the_daemon_is_not_running() {
    let layout = Layout::new();
    let home = tempfile::tempdir().unwrap();
    let error = layout.verify_home(home.path()).unwrap_err();
    assert!(matches!(error, Error::DaemonNotRunning), "{error:?}");
    assert_eq!(error.code(), Some("codex.pipe_daemon_not_running"));

    // The daemon exited and left its link.
    std::fs::remove_file(&layout.socket).unwrap();
    assert!(matches!(layout.verify(), Err(Error::DaemonNotRunning)));

    // `/tmp` was cleared, as after a reboot.
    std::fs::remove_dir(layout.directory()).unwrap();
    assert!(matches!(layout.verify(), Err(Error::DaemonNotRunning)));
}

#[test]
fn a_socket_bound_at_the_published_path_is_refused() {
    let root = support::temporary_root();
    let short = support::temporary_root();
    let control = short.path().join("app-server-control");
    std::fs::create_dir(&control).unwrap();
    let _listener = UnixListener::bind(control.join("app-server-control.sock")).unwrap();
    assert_eq!(
        untrusted(support::verify(short.path(), root.path())),
        Untrusted::NotSymlink
    );

    // A plain file there is refused the same way.
    let home = tempfile::tempdir().unwrap();
    let control = home.path().join("app-server-control");
    std::fs::create_dir(&control).unwrap();
    std::fs::write(control.join("app-server-control.sock"), b"").unwrap();
    let error = support::verify(home.path(), root.path()).unwrap_err();
    assert_eq!(error.code(), Some("codex.pipe_socket_untrusted"));
}

#[test]
fn a_directory_others_can_enter_is_refused() {
    for mode in [0o750, 0o755, 0o777, 0o711, 0o701, 0o1777, 0o500] {
        let layout = Layout::new();
        std::fs::set_permissions(layout.directory(), std::fs::Permissions::from_mode(mode))
            .unwrap();
        assert_eq!(
            untrusted(layout.verify()),
            Untrusted::DirMode,
            "mode {mode:o}"
        );
        std::fs::set_permissions(layout.directory(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }
}

#[test]
fn a_directory_owned_by_someone_else_is_refused() {
    // For another uid, Codex's directory is `codex-daemon-<that uid>`. Laid
    // out for it by the current user, the link matches and the owner doesn't.
    let home = tempfile::tempdir().unwrap();
    let root = support::temporary_root();
    let me = support::uid(root.path());
    let other = me.wrapping_add(1);
    let canonical = std::fs::canonicalize(root.path()).unwrap();
    let directory = canonical.join(format!("codex-daemon-{other}"));
    std::fs::create_dir(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(home.path().join("app-server-control")).unwrap();
    let path = socket::protected_path(&link(home.path()), &canonical, other).unwrap();
    let _listener = UnixListener::bind(&path).unwrap();
    support::publish(home.path(), &path);
    assert_eq!(
        untrusted(socket::verify_in(home.path(), root.path(), other)),
        Untrusted::DirOwner
    );
}

#[test]
fn a_directory_or_socket_chowned_to_someone_else_is_refused() {
    // Changing owners needs root: the Linux container run covers these, and
    // the socket module's unit tests check the comparisons without it.
    let layout = Layout::new();
    if support::uid(layout.root.path()) != 0 {
        eprintln!("skipping the chown cases: not root");
        return;
    }
    std::os::unix::fs::chown(layout.directory(), Some(1), None).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::DirOwner);

    let layout = Layout::new();
    std::os::unix::fs::chown(&layout.socket, Some(1), None).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::SocketOwner);
}

#[test]
fn a_target_that_is_not_a_socket_is_refused() {
    let layout = Layout::new();
    std::fs::remove_file(&layout.socket).unwrap();
    std::fs::write(&layout.socket, b"").unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::NotSocket);

    std::fs::remove_file(&layout.socket).unwrap();
    std::fs::create_dir(&layout.socket).unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::NotSocket);
}

#[test]
fn a_daemon_directory_that_is_a_file_is_refused() {
    let layout = Layout::new();
    let directory = layout.directory();
    std::fs::remove_file(&layout.socket).unwrap();
    std::fs::remove_dir(&directory).unwrap();
    std::fs::write(&directory, b"").unwrap();
    assert_eq!(untrusted(layout.verify()), Untrusted::DirNotDirectory);
}

#[tokio::test]
async fn connect_refuses_an_untrusted_socket_without_connecting() {
    let layout = Layout::new();
    std::fs::set_permissions(layout.directory(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let error = support::connect_in(
        layout.home.path(),
        layout.root.path(),
        ConnectOptions::new("0.1.0"),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, Error::SocketUntrusted(Untrusted::DirMode)),
        "{error:?}"
    );
    assert!(layout.nothing_connected());
}

#[tokio::test]
async fn a_socket_nobody_listens_on_means_the_daemon_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let root = support::temporary_root();
    let (listener, _) = support::bind(home.path(), root.path());
    drop(listener);
    support::verify(home.path(), root.path()).unwrap();
    let error = support::connect_in(home.path(), root.path(), ConnectOptions::new("0.1.0"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::DaemonNotRunning), "{error:?}");
}
