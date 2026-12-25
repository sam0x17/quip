//! Exercise both ends of a pathname socket across a real process boundary.
//! The executable and listener are disposable. No service is opened.
use super::*;
use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

fn same_user(socket: &UnixStream, expected: u32) {
    let peer = socket.peer_cred().unwrap();
    assert_eq!(peer.pid(), Some(i32::try_from(expected).unwrap()));
    assert_eq!(peer.uid(), rustix::process::geteuid().as_raw());
}

#[tokio::test]
#[ignore = "started by the paired process test"]
async fn mapping_client() {
    let parent = std::env::var("QUIP_TEST_MAPPING_PARENT")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let mut socket = UnixStream::connect("peer.sock").await.unwrap();
    same_user(&socket, parent);
    socket.write_u8(1).await.unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 2);
    same_user(&socket, parent);
}

#[tokio::test]
async fn verify_private_process_on_a_pathname_socket() {
    let tree = tempfile::tempdir().unwrap();
    let directory = tree.path().canonicalize().unwrap();
    let selected = directory.join("test-client");
    fs::copy(std::env::current_exe().unwrap(), &selected).unwrap();
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(directory.join("peer.sock")).unwrap();
    let fixture = update::tests::Fixture::new(true).await;
    let mut client = evidence(&fixture).await;
    client.server.daemon.executable = selected.clone();
    client.server.image = Image::from_metadata(&fs::metadata(&selected).unwrap());
    let mut child = tokio::process::Command::new(&selected)
        .args([
            "--ignored",
            "--exact",
            "service::review::client::tests::mapping::mapping_client",
        ])
        .env_clear()
        .current_dir(&directory)
        .env("QUIP_TEST_MAPPING_PARENT", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        let (mut socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            status = child.wait() => panic!("mapping client exited early {status:?}"),
        };
        same_user(&socket, pid);
        assert_eq!(socket.read_u8().await.unwrap(), 1);
        let inspector = SystemInspector::default();
        let peer = inspector.identity(pid).unwrap().unwrap();
        require_peer(&peer, &inspector).unwrap();
        #[cfg(target_os = "linux")]
        {
            require_linux_mapping(Path::new("/proc"), pid, &client.server).unwrap();
            assert!(
                require_linux_mapping(Path::new("/proc"), std::process::id(), &client.server)
                    .is_err()
            );
        }
        #[cfg(target_os = "macos")]
        {
            require_pidpath(pid, &selected).unwrap();
            client
                .server
                .image
                .check_mapping(pid, &selected)
                .await
                .unwrap();
            assert!(require_pidpath(std::process::id(), &selected).is_err());
            assert!(
                client
                    .server
                    .image
                    .check_mapping(std::process::id(), &selected)
                    .await
                    .is_err()
            );
        }
        same_user(&socket, pid);
        socket.write_u8(2).await.unwrap();
        assert!(child.wait().await.unwrap().success());
        assert!(require_peer(&peer, &inspector).is_err());
    })
    .await
    .expect("local mapping probe timed out");
}
