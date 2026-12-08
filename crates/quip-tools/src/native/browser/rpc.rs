use super::BrowserError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Write};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_MESSAGES_PER_REQUEST: usize = 64;

pub(super) struct StdioRpc<In, Out> {
    input: In,
    output: Out,
    id: u64,
}

impl<In: AsyncWrite + Unpin, Out: AsyncBufRead + Unpin> StdioRpc<In, Out> {
    pub(super) fn new(input: In, output: Out) -> Self {
        Self {
            input,
            output,
            id: 0,
        }
    }

    pub(super) async fn request<R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: impl Serialize,
        response_limit: usize,
    ) -> Result<R, BrowserError> {
        self.request_if(method, params, response_limit, || true)
            .await
    }

    pub(super) async fn request_if<R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: impl Serialize,
        response_limit: usize,
        dispatch: impl FnOnce() -> bool,
    ) -> Result<R, BrowserError> {
        self.id = self
            .id
            .checked_add(1)
            .ok_or(BrowserError::Protocol("request ID exhausted"))?;
        self.send(method, Some(self.id), params, dispatch).await?;
        let mut bytes = Vec::new();
        let mut remaining = response_limit;
        for _ in 0..MAX_MESSAGES_PER_REQUEST {
            bytes.clear();
            read_line(&mut self.output, &mut bytes, remaining).await?;
            remaining -= bytes.len();
            let message: Incoming<R> = serde_json::from_slice(&bytes)
                .map_err(|_| BrowserError::Protocol("malformed response"))?;
            if message.jsonrpc != "2.0" {
                return Err(BrowserError::Protocol("unexpected JSON-RPC version"));
            }
            if message.id.is_none()
                && message.method.is_some()
                && message.result.is_none()
                && message.error.is_none()
            {
                continue;
            }
            if message.id != Some(self.id) || message.method.is_some() {
                return Err(BrowserError::Protocol(
                    "unexpected response ID or server request",
                ));
            }
            return match (message.result, message.error) {
                (Some(result), None) => Ok(result),
                (None, Some(error)) => Err(BrowserError::Remote(error.code)),
                _ => Err(BrowserError::Protocol("invalid response result")),
            };
        }
        Err(BrowserError::Protocol(
            "too many responses or notifications",
        ))
    }

    pub(super) async fn notify(&mut self, method: &str) -> Result<(), BrowserError> {
        self.send(method, None, None::<()>, || true).await
    }

    async fn send(
        &mut self,
        method: &str,
        id: Option<u64>,
        params: impl Serialize,
        dispatch: impl FnOnce() -> bool,
    ) -> Result<(), BrowserError> {
        let mut frame = RequestBuffer(Vec::new());
        let message = Outgoing {
            jsonrpc: "2.0",
            id,
            method,
            params: id.map(|_| params),
        };
        serde_json::to_writer(&mut frame, &message).map_err(|_| BrowserError::RequestLimit)?;
        frame.0.push(b'\n');
        if !dispatch() {
            return Err(BrowserError::Disabled);
        }
        self.input.write_all(&frame.0).await?;
        self.input.flush().await?;
        Ok(())
    }
}

#[derive(Serialize)]
struct Outgoing<'a, P> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<P>,
}

#[derive(Deserialize)]
struct Incoming<T> {
    jsonrpc: String,
    id: Option<u64>,
    method: Option<String>,
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
}

struct RequestBuffer(Vec<u8>);

impl Write for RequestBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_REQUEST_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other("request exceeds limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn read_line(
    output: &mut (impl AsyncBufRead + Unpin),
    bytes: &mut Vec<u8>,
    limit: usize,
) -> Result<(), BrowserError> {
    loop {
        let chunk = output.fill_buf().await?;
        if chunk.is_empty() {
            return Err(BrowserError::Protocol(
                "stdout closed before a complete response",
            ));
        }
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let count = end.map_or(chunk.len(), |end| end + 1);
        if count > limit.saturating_sub(bytes.len()) {
            return Err(BrowserError::ResponseLimit);
        }
        bytes.extend_from_slice(&chunk[..count]);
        output.consume(count);
        if end.is_some() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use tokio::io::{BufReader, duplex, empty, sink};

    #[tokio::test]
    async fn requests_match_their_id_after_notifications() {
        let (input, mut requests) = duplex(4096);
        let mut rpc = StdioRpc::new(
            input,
            &br#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}
{"jsonrpc":"2.0","id":1,"result":{"ok":true}}
"#[..],
        );
        let response: Value = rpc.request("test", json!({}), 4096).await.unwrap();
        assert_eq!(response, json!({"ok":true}));
        let mut request = String::new();
        BufReader::new(&mut requests)
            .read_line(&mut request)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap(),
            json!({"jsonrpc":"2.0", "id":1, "method":"test", "params":{}})
        );
    }

    #[tokio::test]
    async fn incomplete_and_oversized_lines_fail_before_json_decoding() {
        let mut bytes = Vec::new();
        let mut long = BufReader::with_capacity(3, &b"abcdefghi\n"[..]);
        assert!(matches!(
            read_line(&mut long, &mut bytes, 4).await,
            Err(BrowserError::ResponseLimit)
        ));
        assert!(bytes.len() <= 4);
        bytes.clear();
        assert!(matches!(
            read_line(&mut &b"abc"[..], &mut bytes, 10).await,
            Err(BrowserError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_requests_and_wrong_response_ids() {
        let mut rpc = StdioRpc::new(sink(), BufReader::new(empty()));
        assert!(matches!(
            rpc.request::<Value>("test", "x".repeat(MAX_REQUEST_BYTES), 4096)
                .await,
            Err(BrowserError::RequestLimit)
        ));
        let mut rpc = StdioRpc::new(
            sink(),
            &br#"{"jsonrpc":"2.0","id":2,"result":{}}
"#[..],
        );
        assert!(matches!(
            rpc.request::<Value>("test", json!({}), 4096).await,
            Err(BrowserError::Protocol(_))
        ));
    }
}
