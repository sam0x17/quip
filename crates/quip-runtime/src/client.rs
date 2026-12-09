use crate::{Result, RuntimeError, RuntimePaths, framing};
use quip_types::*;
use tokio::{io::BufReader, net::UnixStream};

pub struct Client {
    stream: Option<BufReader<UnixStream>>,
}

impl Client {
    pub async fn connect(paths: &RuntimePaths) -> Result<Self> {
        let stream = UnixStream::connect(paths.socket()).await?;
        if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
            return Err(RuntimeError::ForeignPeer);
        }
        Ok(Self {
            stream: Some(BufReader::new(stream)),
        })
    }

    pub async fn request(&mut self, action: ClientAction) -> Result<ServerResult> {
        let request = ClientRequest {
            version: if matches!(action, ClientAction::Lifecycle(_)) {
                LIFECYCLE_PROTOCOL_VERSION
            } else {
                PROTOCOL_VERSION
            },
            request_id: CommandId::new(),
            action,
        };
        self.exchange(request)
            .await?
            .result
            .map_err(RuntimeError::Remote)
    }

    pub async fn exchange(&mut self, request: ClientRequest) -> Result<ServerResponse> {
        // Taking ownership makes cancellation close the stream. A partial reply
        // must never be interpreted as the next request's response.
        let mut stream = self.stream.take().ok_or_else(|| {
            RuntimeError::State(
                "connection was interrupted; reconnect and retry the same command ID".into(),
            )
        })?;
        framing::write_frame(stream.get_mut(), &request).await?;
        // A daemon older than this client cannot decode requests it does not
        // know and closes the connection without a reply.
        let frame = framing::read_frame(&mut stream).await?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "daemon closed the connection without a reply; if Quip was updated, run `quip restart` so the daemon matches this client",
            )
        })?;
        let response: ServerResponse = serde_json::from_slice(&frame)?;
        let version_mismatch = response
            .result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::VersionMismatch);
        if response.request_id != request.request_id
            || (response.version != request.version && !version_mismatch)
        {
            return Err(RuntimeError::State(
                "daemon returned an incompatible or uncorrelated response".into(),
            ));
        }
        self.stream = Some(stream);
        Ok(response)
    }
}

/// Proxies bounded newline-framed requests without mixing diagnostics into stdout.
pub async fn proxy_rpc(
    client: &mut Client,
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    while let Some(frame) = framing::read_frame(reader).await? {
        let request: ClientRequest = serde_json::from_slice(&frame)?;
        let response = client.exchange(request).await?;
        framing::write_frame(writer, &response).await?;
    }
    Ok(())
}
