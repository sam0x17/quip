use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

async fn read(stream: &mut BufReader<UnixStream>) -> ServerResponse {
    let mut line = Vec::new();
    bounded(stream.read_until(b'\n', &mut line)).await.unwrap();
    serde_json::from_slice(&line).unwrap()
}

async fn closed(stream: &mut BufReader<UnixStream>) {
    match bounded(stream.fill_buf()).await {
        Ok([]) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected malformed connection to close, got {other:?}"),
    }
}

#[tokio::test]
async fn malformed_client_frames_affect_only_their_connection() {
    let dirs = RuntimeDirs::new("frames");
    let paths = paths(&dirs);
    let (daemon, mut healthy) = DaemonFixture::start(&paths).await;
    for bytes in [
        b"broken\n".to_vec(),
        b"{\"version\":".to_vec(),
        vec![b'x'; MAX_FRAME_BYTES + 1],
    ] {
        let mut stream =
            BufReader::new(bounded(UnixStream::connect(paths.socket())).await.unwrap());
        let damage = async {
            bounded(stream.get_mut().write_all(&bytes)).await.unwrap();
            let _ = stream.get_mut().shutdown().await;
            closed(&mut stream).await;
        };
        let ((), sequence) = tokio::join!(damage, cursor(&mut healthy));
        assert_eq!(sequence, 0);
    }
    let mut stream = BufReader::new(bounded(UnixStream::connect(paths.socket())).await.unwrap());
    let unknown = CommandId::new();
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "version": PROTOCOL_VERSION, "request_id": unknown, "action": {"type": "unrecognized"},
    }))
    .unwrap();
    bytes.push(b'\n');
    let valid = CommandId::new();
    bytes.extend(
        serde_json::to_vec(&ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: valid,
            action: ClientAction::Status,
        })
        .unwrap(),
    );
    bytes.extend_from_slice(b"\nbroken\n");
    bounded(stream.get_mut().write_all(&bytes)).await.unwrap();
    let error = read(&mut stream).await;
    assert_eq!(error.request_id, unknown);
    assert_eq!(error.result.unwrap_err().code, ErrorCode::InvalidRequest);
    let status = read(&mut stream).await;
    assert_eq!(status.request_id, valid);
    assert!(matches!(
        status.result,
        Ok(ServerResult::Status { last_event: 0, .. })
    ));
    closed(&mut stream).await;
    assert_eq!(cursor(&mut healthy).await, 0);
    drop(healthy);
    daemon.stop().await;
    consistent(&paths.database());
}
