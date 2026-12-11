//! Writes `quip-rpc` records to stdout: one compact JSON object and an LF
//! per record, from one writer task, flushed whenever nothing more waits.
//!
//! Responses and events wait in separate queues whose serialized bytes are
//! budgeted, so a host that stops reading applies backpressure instead of
//! growing memory: senders wait for room. A record larger than its whole
//! budget may still enter an empty queue. A response larger than the record
//! limit is replaced by a `too_large` failure. When stdout fails, as when the
//! host closed it, the writer stops and the process detaches.

use quip_types::rpc::{
    MAX_RPC_OUTPUT_RECORD_BYTES, RPC_EVENT_QUEUE_BYTES, RPC_EVENT_QUEUE_RECORDS,
    RPC_RESPONSE_QUEUE_BYTES, RpcError, RpcErrorCode, RpcResponse,
};
use std::sync::Arc;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};

/// The sizes [`Output`] enforces. Tests use small ones.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OutputLimits {
    pub max_record: usize,
    pub response_bytes: usize,
    pub event_records: usize,
    pub event_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_record: MAX_RPC_OUTPUT_RECORD_BYTES,
            response_bytes: RPC_RESPONSE_QUEUE_BYTES,
            event_records: RPC_EVENT_QUEUE_RECORDS,
            event_bytes: RPC_EVENT_QUEUE_BYTES,
        }
    }
}

/// A serialized record and the queue room it holds until it is written.
struct Record {
    line: Vec<u8>,
    _room: Vec<OwnedSemaphorePermit>,
}

/// A budget of serialized bytes in which one record larger than the whole
/// budget may still enter an empty queue.
struct Budget {
    room: Arc<Semaphore>,
    capacity: usize,
}

impl Budget {
    fn new(capacity: usize) -> Self {
        Self {
            room: Arc::new(Semaphore::new(capacity)),
            capacity,
        }
    }

    async fn reserve(&self, bytes: usize) -> OwnedSemaphorePermit {
        let cost = bytes.clamp(1, self.capacity).min(u32::MAX as usize) as u32;
        self.room
            .clone()
            .acquire_many_owned(cost)
            .await
            .expect("output budgets are never closed")
    }
}

/// The sending side of the writer. Clones share the queues.
#[derive(Clone)]
pub(crate) struct Output {
    shared: Arc<Shared>,
}

struct Shared {
    limits: OutputLimits,
    responses: mpsc::UnboundedSender<Record>,
    events: mpsc::UnboundedSender<Record>,
    response_room: Budget,
    event_slots: Budget,
    event_room: Budget,
    closed: watch::Receiver<bool>,
}

/// The writer task, which ends once every [`Output`] is dropped and the
/// queues are written, or when stdout fails.
pub(crate) struct Writer(JoinHandle<()>);

impl Writer {
    /// Waits up to `limit` for the queued records to be written and
    /// flushed, then stops the writer.
    pub async fn finish(mut self, limit: std::time::Duration) {
        if tokio::time::timeout(limit, &mut self.0).await.is_err() {
            self.0.abort();
        }
    }

    pub fn abort(&self) {
        self.0.abort();
    }
}

impl Output {
    /// Starts the writer. `first`, a record's JSON text, is written before
    /// anything else, as `rpc_ready` must be.
    pub fn start(
        writer: impl AsyncWrite + Unpin + Send + 'static,
        mut first: Vec<u8>,
        limits: OutputLimits,
    ) -> (Self, Writer) {
        first.push(b'\n');
        let (responses, response_queue) = mpsc::unbounded_channel();
        let (events, event_queue) = mpsc::unbounded_channel();
        let (closing, closed) = watch::channel(false);
        let task = tokio::spawn(write(writer, first, response_queue, event_queue, closing));
        let output = Self {
            shared: Arc::new(Shared {
                limits,
                responses,
                events,
                response_room: Budget::new(limits.response_bytes),
                event_slots: Budget::new(limits.event_records),
                event_room: Budget::new(limits.event_bytes),
                closed,
            }),
        };
        (output, Writer(task))
    }

    /// Queues a response, waiting for room. `raw` is the JSON text of its
    /// `data`, for results too deep to build as a value.
    pub async fn respond(&self, response: RpcResponse, raw: Option<String>) {
        let mut line = serialize(&response, raw.as_deref());
        if line.len() > self.shared.limits.max_record {
            let failure = RpcResponse::failure(
                response.id,
                response.command,
                RpcError::new(
                    RpcErrorCode::TooLarge,
                    format!(
                        "The result is larger than the {} MiB record limit; read it in pages with limit and offset, or with blobs \"ref\"",
                        self.shared.limits.max_record / (1024 * 1024)
                    ),
                ),
            );
            line = serialize(&failure, None);
        }
        line.push(b'\n');
        let room = self.shared.response_room.reserve(line.len()).await;
        let _ = self.shared.responses.send(Record {
            line,
            _room: vec![room],
        });
    }

    /// Queues one event record's JSON text, waiting for room.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the event stream is the queue's only writer")
    )]
    pub async fn event(&self, mut line: Vec<u8>) {
        line.push(b'\n');
        let slot = self.shared.event_slots.reserve(1).await;
        let room = self.shared.event_room.reserve(line.len()).await;
        let _ = self.shared.events.send(Record {
            line,
            _room: vec![slot, room],
        });
    }

    /// Resolves once stdout has failed.
    pub async fn closed(&self) {
        let mut closed = self.shared.closed.clone();
        let _ = closed.wait_for(|closed| *closed).await;
    }
}

/// The response's JSON text, with `raw` as its `data`.
fn serialize(response: &RpcResponse, raw: Option<&str>) -> Vec<u8> {
    let mut line = serde_json::to_vec(response).expect("responses serialize");
    if let Some(raw) = raw {
        debug_assert!(response.data.is_none());
        line.pop();
        line.extend_from_slice(b",\"data\":");
        line.extend_from_slice(raw.as_bytes());
        line.push(b'}');
    }
    line
}

async fn write(
    mut writer: impl AsyncWrite + Unpin,
    first: Vec<u8>,
    mut responses: mpsc::UnboundedReceiver<Record>,
    mut events: mpsc::UnboundedReceiver<Record>,
    closing: watch::Sender<bool>,
) {
    let result = async {
        // One write per record, its LF included.
        writer.write_all(&first).await?;
        writer.flush().await?;
        loop {
            let record = tokio::select! {
                biased;
                Some(record) = responses.recv() => record,
                Some(record) = events.recv() => record,
                else => break,
            };
            writer.write_all(&record.line).await?;
            drop(record);
            if responses.is_empty() && events.is_empty() {
                writer.flush().await?;
            }
        }
        writer.flush().await
    }
    .await;
    if result.is_err() {
        let _ = closing.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn limits() -> OutputLimits {
        OutputLimits {
            max_record: 1024,
            response_bytes: 256,
            event_records: 2,
            event_bytes: 128,
        }
    }

    fn response(id: &str, data: Value) -> RpcResponse {
        RpcResponse::success(Some(id.into()), "get_state", Some(data))
    }

    async fn read_line(reader: &mut (impl AsyncBufReadExt + Unpin)) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("a record arrives")
            .unwrap();
        assert!(line.ends_with('\n'), "{line:?}");
        serde_json::from_str(&line).unwrap()
    }

    async fn stalls(future: impl std::future::Future) -> bool {
        tokio::time::timeout(Duration::from_millis(50), future)
            .await
            .is_err()
    }

    #[tokio::test]
    async fn the_first_record_precedes_every_response_and_event() {
        let (stdout, host) = tokio::io::duplex(1 << 16);
        let (output, writer) =
            Output::start(stdout, b"{\"type\":\"rpc_ready\"}".to_vec(), limits());
        output.respond(response("r1", json!({})), None).await;
        output.event(b"{\"type\":\"notice\"}".to_vec()).await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
        let mut host = BufReader::new(host);
        assert_eq!(read_line(&mut host).await["type"], "rpc_ready");
        assert_eq!(read_line(&mut host).await["id"], "r1");
        assert_eq!(read_line(&mut host).await["type"], "notice");
    }

    #[tokio::test]
    async fn raw_data_is_written_as_the_responses_data() {
        let (stdout, host) = tokio::io::duplex(1 << 16);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        let response = RpcResponse::success(Some("t".into()), "get_tree", None);
        output
            .respond(response, Some("{\"tree\":[],\"leafId\":null}".into()))
            .await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
        let mut host = BufReader::new(host);
        read_line(&mut host).await;
        assert_eq!(
            read_line(&mut host).await,
            json!({"id":"t","type":"response","command":"get_tree","success":true,
                   "data":{"tree":[],"leafId":null}})
        );
    }

    #[tokio::test]
    async fn responses_over_the_record_limit_become_too_large_failures() {
        let (stdout, host) = tokio::io::duplex(1 << 16);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        output
            .respond(response("big", json!({"text": "x".repeat(2000)})), None)
            .await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
        let mut host = BufReader::new(host);
        read_line(&mut host).await;
        let failure = read_line(&mut host).await;
        assert_eq!(failure["id"], "big");
        assert_eq!(failure["command"], "get_state");
        assert_eq!(failure["success"], false);
        assert_eq!(failure["code"], "too_large");
        assert_eq!(failure["retryable"], false);
        assert!(
            failure["error"]
                .as_str()
                .unwrap()
                .contains("limit and offset")
        );
    }

    #[tokio::test]
    async fn a_stalled_host_fills_the_response_budget_and_then_holds_senders() {
        // The duplex holds 64 bytes, so the writer blocks on the second line.
        let (stdout, host) = tokio::io::duplex(64);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        let data = json!({});
        // Each response is 75 bytes: the first is taken by the blocked
        // writer, and three of them fit the 256-byte budget.
        for id in ["a", "b", "c"] {
            output.respond(response(id, data.clone()), None).await;
        }
        assert!(stalls(output.respond(response("d", data.clone()), None)).await);
        let mut host = BufReader::new(host);
        read_line(&mut host).await;
        let reader = tokio::spawn(async move {
            let mut ids = Vec::new();
            for _ in 0..4 {
                ids.push(
                    read_line(&mut host).await["id"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            }
            ids
        });
        output.respond(response("d", data), None).await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
        assert_eq!(reader.await.unwrap(), ["a", "b", "c", "d"]);
    }

    #[tokio::test]
    async fn one_response_larger_than_the_budget_enters_an_empty_queue() {
        let (stdout, host) = tokio::io::duplex(1 << 16);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        // 600 bytes is over the 256-byte budget but under the record limit.
        output
            .respond(response("wide", json!({"pad": "z".repeat(560)})), None)
            .await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
        let mut host = BufReader::new(host);
        read_line(&mut host).await;
        assert_eq!(read_line(&mut host).await["id"], "wide");
    }

    #[tokio::test]
    async fn the_event_queue_is_bounded_by_records_and_by_bytes() {
        let (stdout, host) = tokio::io::duplex(16);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        let event = |n: usize| format!("{{\"type\":\"e\",\"n\":{n}}}").into_bytes();
        // The first event is taken by the blocked writer and keeps its slot
        // until written; the second fills the other slot.
        for n in 0..2 {
            output.event(event(n)).await;
        }
        assert!(stalls(output.event(event(2))).await);
        let mut host = BufReader::new(host);
        read_line(&mut host).await;
        for n in 0..2 {
            assert_eq!(read_line(&mut host).await["n"], n);
        }
        output.event(event(2)).await;
        assert_eq!(read_line(&mut host).await["n"], 2);
        // Bytes: an event over the 128-byte budget enters only an empty queue.
        output
            .event(format!("{{\"pad\":\"{}\"}}", "p".repeat(200)).into_bytes())
            .await;
        assert!(read_line(&mut host).await["pad"].is_string());
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn a_closed_stdout_reports_that_the_host_left() {
        let (stdout, host) = tokio::io::duplex(64);
        drop(host);
        let (output, writer) = Output::start(stdout, b"{}".to_vec(), limits());
        tokio::time::timeout(Duration::from_secs(5), output.closed())
            .await
            .expect("the writer notices the closed pipe");
        // Responses after that are dropped without blocking.
        output.respond(response("late", json!({})), None).await;
        drop(output);
        writer.finish(Duration::from_secs(5)).await;
    }
}
