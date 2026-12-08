#![cfg(feature = "client")]

use std::{io::ErrorKind, time::Duration};
use strapon_runtime::{Client, RuntimeError, RuntimePaths};
use strapon_types::{ClientAction, ClientRequest, CommandId, PROTOCOL_VERSION};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::oneshot,
    time::timeout,
};

#[tokio::test]
async fn cancelling_exchange_closes_connection_and_prevents_reuse() {
    timeout(Duration::from_secs(10), async {
        // macOS limits Unix socket paths; its default temporary root can be long.
        let directory = tempfile::Builder::new()
            .prefix("strapon-client-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let request_id = CommandId::new();
        let (reply_started, reply_received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut frame = Vec::new();
            assert!(stream.read_until(b'\n', &mut frame).await.unwrap() > 0);
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            assert_eq!(request.request_id, request_id);
            assert!(matches!(request.action, ClientAction::Status));

            // The response remains incomplete, so exchange cannot finish normally.
            stream.get_mut().write_all(b"{\"version\":").await.unwrap();
            reply_started.send(()).unwrap();

            let mut next_byte = [0];
            match stream.read(&mut next_byte).await {
                Ok(0) => {}
                // Closing with unread incoming data may reset the peer instead.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                result => panic!("expected connection closure without another request: {result:?}"),
            }
        });

        let mut client = Client::connect(&paths).await.unwrap();
        let mut exchange = Box::pin(client.exchange(ClientRequest {
            version: PROTOCOL_VERSION,
            request_id,
            action: ClientAction::Status,
        }));
        tokio::select! {
            result = &mut exchange => panic!("incomplete response completed exchange: {result:?}"),
            result = reply_received => result.unwrap(),
        }
        drop(exchange);

        let error = client.request(ClientAction::Status).await.unwrap_err();
        assert!(matches!(error, RuntimeError::State(_)));
        server.await.unwrap();
    })
    .await
    .expect("cancelled exchange must close promptly and reject reuse without blocking");
}
