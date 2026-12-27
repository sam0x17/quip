//! An in-process fake of the pinned llama.cpp router's control API for unit
//! tests. A real `sleep` process stands in for the model's worker, so tests
//! observe that an unload ends a process rather than only changing a status
//! string. Model states, `/models/load` failures, the `/models/sse` stream
//! and the worker's `/proc` entries follow the b13085 router as recorded on
//! the RTX 4090 qualification host. Like the managed router, it runs without
//! autoload: only `/models/load` starts a worker.

use super::{
    Control, GpuRead, Router,
    gpu::{ComputeApp, DeviceState, GpuState},
};
use serde_json::{Value, json};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{broadcast, watch},
    time::{sleep, timeout},
};

pub(super) const KEY: &str = "fixture-api-key";
pub(super) const MODEL: &str = "local-qwen4";
/// The router process ID that fake worker `/proc` entries name as parent.
pub(super) const ROUTER_PID: u32 = 424_242;

/// What `POST /models/load` does.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum LoadScript {
    /// The worker reports ready after the delay.
    #[default]
    Succeed,
    /// The worker exits with this code after the delay, as when a CUDA
    /// allocation fails with full offload.
    Fail(i32),
    /// The model stays loading.
    Stuck,
    /// The router answers with this HTTP status line.
    Refuse(&'static str),
}

/// What `GET /metrics` returns for the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MetricsScript {
    /// Request gauges and the worker's token counters, in the pinned server's
    /// format.
    #[default]
    Counters,
    /// Request gauges only, as an older server reports them.
    RequestsOnly,
    /// A response Quip cannot read.
    Unreadable,
}

/// What a streamed chat request answers on its first line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RecallScript {
    /// The prompt's markers in order.
    #[default]
    Echo,
    /// The prompt's first two markers swapped.
    Reorder,
    /// Even the short, bounded reply hits the generation limit.
    Truncate,
    /// No cache-read counter in the reply.
    MissingCacheUsage,
    /// The worker reused a prefix of the prompt.
    WarmCache,
}

/// Prompt tokens the fake charges: a token per four characters of message
/// text and tool schemas, and each image at the pinned projector's maximum.
pub(super) fn prompt_tokens(body: &Value) -> u64 {
    let (mut chars, mut images) = (0, 0);
    for message in body["messages"].as_array().into_iter().flatten() {
        match &message["content"] {
            Value::String(text) => chars += text.len(),
            Value::Array(parts) => {
                for part in parts {
                    match part["type"].as_str() {
                        Some("text") => chars += part["text"].as_str().unwrap_or("").len(),
                        Some("image_url") => images += 1,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tools) = body.get("tools") {
        chars += tools.to_string().len();
    }
    chars.div_ceil(4) as u64 + images * 2_118
}

/// The four codes after `Marker A: ` to `Marker D: ` in the request.
fn markers(body: &Value) -> Vec<String> {
    let text = body["messages"].to_string();
    ['A', 'B', 'C', 'D']
        .iter()
        .filter_map(|label| {
            let prefix = format!("Marker {label}: ");
            let start = text.find(&prefix)? + prefix.len();
            text.get(start..start + 9).map(str::to_owned)
        })
        .collect()
}

/// The streamed answer to a recall request: the marker line and then the
/// numbers from 1, one token each, until `max_tokens`.
pub(super) fn recall_stream(body: &Value, script: RecallScript) -> String {
    let mut markers = markers(body);
    if script == RecallScript::Reorder && markers.len() >= 2 {
        markers.swap(0, 1);
    }
    let limit = body["max_tokens"].as_u64().unwrap_or(16);
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let delay = body["messages"].to_string().contains("Only after 180,")
        && script != RecallScript::Truncate;
    let marker_line = format!("{}\n", markers.join(" "));
    let mut stream = chunk(
        json!({"role": "assistant", "content": if delay { "" } else { &marker_line }}),
        Value::Null,
    );
    let bounded = body["messages"]
        .to_string()
        .contains("Stop after the fourth code.");
    let generated = if bounded { 26 } else { limit };
    for number in 1..if bounded { 1 } else { limit } {
        stream.push_str(&chunk(
            json!({"content": format!("{number}\n")}),
            Value::Null,
        ));
        if delay && number == 180 {
            stream.push_str(&chunk(json!({"content": marker_line}), Value::Null));
        }
    }
    let finish = if bounded && script != RecallScript::Truncate {
        "stop"
    } else {
        "length"
    };
    stream.push_str(&chunk(json!({}), json!(finish)));
    let mut usage = json!({
        "prompt_tokens": prompt_tokens(body),
        "completion_tokens": generated,
    });
    if script != RecallScript::MissingCacheUsage {
        usage["prompt_tokens_details"] =
            json!({"cached_tokens": if script == RecallScript::WarmCache { 64 } else { 0 }});
    }
    stream.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [], "usage": usage})
    ));
    stream
}

/// Loading progress the fake worker reports while a load runs, after the
/// router's first 0% report.
#[derive(Clone, Copy, Debug)]
pub(super) struct ProgressScript {
    pub interval: Duration,
    /// Reports to send before the worker goes silent, still loading.
    pub reports: u32,
    /// Report the same value each time, which is not progress.
    pub repeat: bool,
}

/// A `/proc` tree holding only the fake worker's `stat` and `status` files.
pub(super) struct FakeProc {
    pub root: PathBuf,
    /// `RssFile` of the next worker, in KiB.
    pub rss_file_kib: u64,
}

/// What `nvidia-smi` and `/proc/meminfo` report on the fake host. The worker
/// holds its VRAM from the start of a load until it exits.
#[derive(Clone, Debug)]
pub(super) struct FakeGpu {
    pub uuid: String,
    /// The index `nvidia-smi` shows.
    pub index: Option<u32>,
    /// The driver no longer lists the GPU.
    pub unlisted: bool,
    /// Free GPU memory with no worker and no other user.
    pub idle_free_mib: u64,
    /// The VRAM of every worker, or `None` when the driver does not report
    /// it.
    pub worker_mib: Option<u64>,
    pub limit_mib: Option<u64>,
    /// Compute processes outside the router's process group.
    pub foreign: Vec<ComputeApp>,
    /// Memory held outside any compute process, such as a display.
    pub non_compute_mib: u64,
    /// `memory.total`, when the driver reports it.
    pub total_mib: Option<u64>,
    /// The host's available memory; only the first GPU's counts.
    pub available_ram_kib: u64,
    /// Fail every reading, as when `nvidia-smi` is missing; only the first
    /// GPU's counts.
    pub unreadable: bool,
}

impl FakeGpu {
    /// The GPU `nvidia-smi` lists at `index`, whose UUID starts
    /// `GPU-0000000<index>`, idle as [`FakeGpu::default`].
    pub fn at(index: u32) -> Self {
        Self {
            uuid: format!("GPU-{index:08x}-2345-6789-abcd-ef0123456789"),
            index: Some(index),
            ..Self::default()
        }
    }

    /// This GPU as one reading shows it, with the model's worker, when it
    /// runs, as process `worker`.
    fn device(&self, worker: Option<u32>) -> DeviceState {
        if self.unlisted {
            return DeviceState {
                uuid: self.uuid.clone(),
                index: self.index,
                unlisted: true,
                ..DeviceState::default()
            };
        }
        let owned: Vec<_> = worker
            .map(|pid| ComputeApp {
                pid,
                name: Some("llama-server".into()),
                used_mib: self.worker_mib,
            })
            .into_iter()
            .collect();
        let held = owned
            .iter()
            .chain(&self.foreign)
            .filter_map(|app| app.used_mib)
            .sum::<u64>()
            + self.non_compute_mib;
        DeviceState {
            uuid: self.uuid.clone(),
            index: self.index,
            unlisted: false,
            free_mib: self.idle_free_mib.saturating_sub(held),
            total_mib: self.total_mib,
            limit_mib: self.limit_mib,
            owned,
            foreign: self.foreign.clone(),
        }
    }
}

/// The 184,320-token full load on the RTX 4090: the worker held 22,944 MiB
/// and left 1,122 MiB free.
pub(super) const WORKER_MIB: u64 = 22_944;
pub(super) const FREE_AFTER_MIB: u64 = 1_122;

impl Default for FakeGpu {
    fn default() -> Self {
        Self {
            uuid: "GPU-00000000-2345-6789-abcd-ef0123456789".into(),
            index: Some(0),
            unlisted: false,
            idle_free_mib: WORKER_MIB + FREE_AFTER_MIB,
            worker_mib: Some(WORKER_MIB),
            limit_mib: None,
            foreign: Vec::new(),
            non_compute_mib: 0,
            total_mib: Some(24_564),
            available_ram_kib: 64 * 1024 * 1024,
            unreadable: false,
        }
    }
}

/// Hold a test completion until its caller supplies an override or accepts the normal response.
pub(super) struct PendingChat {
    pub request: Value,
    pub respond: tokio::sync::oneshot::Sender<Option<String>>,
}

pub(super) struct RouterState {
    pub status: &'static str,
    pub failed_exit: Option<i32>,
    pub processing: u64,
    pub deferred: u64,
    pub metrics: MetricsScript,
    pub metric_reads: usize,
    pub tokenizer_requests: usize,
    pub fail_metric_read: Option<usize>,
    pub pause_metric_read: Option<(usize, tokio::sync::oneshot::Receiver<()>)>,
    pub properties: Value,
    pub slots: Value,
    pub slot_reads: usize,
    /// Coordinate scripted streams with the actual observations sent to the probe.
    pub observed_slots: Option<tokio::sync::mpsc::UnboundedSender<Value>>,
    /// A sibling changes state between the slot and metric reads.
    pub after_slots: Option<(Value, u64)>,
    /// The worker's work counters. A new worker starts at zero, and each
    /// request it answers adds to all of them.
    pub prompt_tokens: u64,
    pub predicted_tokens: u64,
    pub prompt_seconds: f64,
    pub predicted_seconds: f64,
    pub decodes: u64,
    pub unload_requests: usize,
    pub unload_delay: Duration,
    pub ignore_unload: bool,
    pub load_requests: usize,
    pub measurement_delay: Duration,
    pub load: LoadScript,
    pub load_delay: Duration,
    /// The `memory` object of the next `status_change` event for a load.
    pub memory: Option<Value>,
    pub progress: Option<ProgressScript>,
    /// Close `GET /v1/models` connections without a response.
    pub drop_status: bool,
    /// The `min` and `effective` figures of the router's `memory` object, as
    /// a router started with `--models-memory-margin` reports them. The
    /// effective figure is reported only while the model is loaded.
    pub margin: Option<(Value, Value)>,
    pub recall: RecallScript,
    /// The `ignore_eos` and `max_tokens` of each streamed chat request.
    pub chats: Vec<(Option<bool>, Option<u64>)>,
    pub chat_markers: Vec<String>,
    pub chat_slots: Vec<Option<u64>>,
    pub hold_chats: Option<tokio::sync::mpsc::UnboundedSender<PendingChat>>,
    pub model: Option<Child>,
    /// Process IDs of every worker a load started.
    pub workers: Vec<u32>,
    pub proc: Option<FakeProc>,
    pub sse_connections: usize,
    /// The first GPU, `CUDA0`, and the host.
    pub gpu: FakeGpu,
    /// The other GPUs of a split, in CUDA order.
    pub more_gpus: Vec<FakeGpu>,
    /// GPU readings taken so far.
    pub gpu_reads: usize,
}

impl RouterState {
    fn gpu_state(&self) -> Result<GpuState, String> {
        let gpu = &self.gpu;
        if gpu.unreadable {
            return Err("nvidia-smi is unavailable".into());
        }
        let worker = self.model.as_ref().and_then(Child::id);
        Ok(GpuState {
            available_ram_kib: gpu.available_ram_kib,
            devices: std::iter::once(gpu)
                .chain(&self.more_gpus)
                .map(|gpu| gpu.device(worker))
                .collect(),
        })
    }
}

impl Default for RouterState {
    fn default() -> Self {
        Self {
            status: "unloaded",
            failed_exit: None,
            processing: 0,
            deferred: 0,
            metrics: MetricsScript::Counters,
            metric_reads: 0,
            tokenizer_requests: 0,
            fail_metric_read: None,
            pause_metric_read: None,
            properties: Value::Null,
            slots: Value::Null,
            slot_reads: 0,
            observed_slots: None,
            after_slots: None,
            prompt_tokens: 0,
            predicted_tokens: 0,
            prompt_seconds: 0.0,
            predicted_seconds: 0.0,
            decodes: 0,
            unload_requests: 0,
            unload_delay: Duration::ZERO,
            ignore_unload: false,
            load_requests: 0,
            measurement_delay: Duration::ZERO,
            load: LoadScript::Succeed,
            load_delay: Duration::from_millis(50),
            memory: None,
            progress: None,
            drop_status: false,
            margin: None,
            recall: RecallScript::Echo,
            chats: Vec::new(),
            chat_markers: Vec::new(),
            chat_slots: Vec::new(),
            hold_chats: None,
            model: None,
            workers: Vec::new(),
            proc: None,
            sse_connections: 0,
            gpu: FakeGpu::default(),
            more_gpus: Vec::new(),
            gpu_reads: 0,
        }
    }
}

#[derive(Clone)]
pub(super) struct FakeRouter {
    pub address: SocketAddrV4,
    state: Arc<Mutex<RouterState>>,
    events: broadcast::Sender<String>,
    /// Incremented to close every open `/models/sse` stream.
    disconnect: watch::Sender<u64>,
}

/// The `memory` object the pinned router sent for a full 184,320-token load
/// of either Q3_K_M variant on the RTX 4090.
pub(super) fn full_offload_memory() -> Value {
    memory(17_157_376_512, 12_060_602_368)
}

pub(super) fn memory(gpu_model: u64, host_model: u64) -> Value {
    json!({
        "n_ctx": 184_320,
        "devices": [
            {
                "kind": "device", "name": "CUDA0", "model": gpu_model,
                "context": 4_784_750_592_u64, "compute": 417_836_672,
                "total": 25_252_724_736_u64, "free": 1_237_057_536,
            },
            {"kind": "host", "name": "Host", "model": host_model, "context": 0, "compute": 71_056_704},
        ],
    })
}

/// The pinned Q3_K_M weights' layer layout.
pub(super) fn q3_layout() -> &'static quip_models::catalog::LayerLayout {
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    quip_models::catalog::linux_model_files(entry)
        .weights_bytes
        .layer_layout
        .unwrap()
}

/// The weight bytes each GPU of a Q3_K_M split into `counts` slots holds
/// after a full load: its blocks, and the output layer on the last.
pub(super) fn split_shares(counts: &[u32]) -> Vec<u64> {
    split_shares_for(q3_layout(), counts)
}

fn split_shares_for(layout: &quip_models::catalog::LayerLayout, counts: &[u32]) -> Vec<u64> {
    let mut start = 0;
    counts
        .iter()
        .map(|&count| {
            let bytes = (start..start + count)
                .map(|slot| layout.slot_bytes(slot))
                .sum();
            start += count;
            bytes
        })
        .collect()
}

/// Each GPU's part of a Q3_K_M split into `counts` slots with full
/// offload in Quip's pipeline mode, as the split planner gives it.
pub(super) fn split_loads(counts: &[u32]) -> Vec<crate::capacity::plan::vram::DeviceLoad> {
    split_loads_in(counts, crate::capacity::plan::split::PIPELINE_MODE)
}

/// [`split_loads`] in pipeline mode `mode`.
pub(super) fn split_loads_in(
    counts: &[u32],
    mode: crate::capacity::plan::split::PipelineMode,
) -> Vec<crate::capacity::plan::vram::DeviceLoad> {
    let layout = q3_layout();
    let slots = layout.slots();
    let mut start = 0;
    counts
        .iter()
        .enumerate()
        .map(|(index, &count)| {
            let run = start..start + count;
            start += count;
            crate::capacity::plan::vram::DeviceLoad {
                block_bytes: run
                    .clone()
                    .filter(|slot| slot + 1 < slots)
                    .map(|slot| layout.slot_bytes(slot))
                    .sum(),
                attention_blocks: run.clone().filter(|slot| layout.holds_kv(*slot)).count() as u32,
                projector: index == 0,
                output: run.end == slots,
                split: Some(mode),
            }
        })
        .collect()
}

/// The `memory` object a full load of the Q3_K_M weights split into
/// `counts` slots at `context` tokens reports: a row per GPU with its share
/// of the weights, the KV cache of its attention blocks and a compute
/// buffer, and the `Host` row with the host-side weights and the compute
/// bytes the two-GPU qualification measured for `copies` copies of the
/// graph inputs, four with pipeline parallelism and one without it.
pub(super) fn split_memory(counts: &[u32], context: u64, copies: u64) -> Value {
    split_memory_for(q3_layout(), 12_060_602_368, counts, context, copies)
}

/// Model the worker's own tier even when the preceding load used another.
pub(super) fn split_memory_for(
    layout: &quip_models::catalog::LayerLayout,
    host_model: u64,
    counts: &[u32],
    context: u64,
    copies: u64,
) -> Value {
    use crate::capacity::plan::split::{
        HOST_COPY_BYTES_PER_TOKEN, HOST_COPY_FIXED_BYTES, HOST_INPUT_FIXED_BYTES,
    };
    let mut start = 0;
    let mut devices: Vec<Value> = counts
        .iter()
        .zip(split_shares_for(layout, counts))
        .enumerate()
        .map(|(index, (&count, model))| {
            let attention = (start..start + count)
                .filter(|slot| layout.holds_kv(*slot))
                .count() as u64;
            start += count;
            json!({
                "kind": "device", "name": format!("CUDA{index}"), "model": model,
                "context": attention * 2_560 * context, "compute": 417_836_672,
            })
        })
        .collect();
    devices.push(json!({
        "kind": "host", "name": "Host", "model": host_model, "context": 0,
        "compute": copies * HOST_COPY_BYTES_PER_TOKEN * context
            + HOST_INPUT_FIXED_BYTES
            + (copies - 1) * HOST_COPY_FIXED_BYTES,
    }));
    json!({"n_ctx": context, "devices": devices})
}

impl FakeRouter {
    pub async fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!("bound an IPv4 listener")
        };
        let router = Self {
            address,
            state: Arc::default(),
            events: broadcast::channel(64).0,
            disconnect: watch::channel(0).0,
        };
        let serving = router.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serving.clone().serve(stream));
            }
        });
        router
    }

    pub fn control(&self) -> Arc<Control> {
        Arc::new(Control::new(self.address, KEY.into()).unwrap())
    }

    pub fn router(&self, owned: bool) -> Router {
        Router {
            control: self.control(),
            model_id: MODEL.into(),
            owned: Arc::new(move || owned),
        }
    }

    pub fn with<T>(&self, change: impl FnOnce(&mut RouterState) -> T) -> T {
        change(&mut self.state.lock().unwrap())
    }

    pub fn status(&self) -> &'static str {
        self.with(|state| state.status)
    }

    pub fn unload_requests(&self) -> usize {
        self.with(|state| state.unload_requests)
    }

    pub fn load_requests(&self) -> usize {
        self.with(|state| state.load_requests)
    }

    pub fn sse_connections(&self) -> usize {
        self.with(|state| state.sse_connections)
    }

    pub fn model_pid(&self) -> Option<u32> {
        self.with(|state| state.model.as_ref().and_then(Child::id))
    }

    /// Reads the fake GPU for any router process ID.
    pub fn gpu_read(&self) -> GpuRead {
        let router = self.clone();
        Arc::new(move |_| {
            router.with(|state| {
                state.gpu_reads += 1;
                state.gpu_state()
            })
        })
    }

    /// Send a `/models/sse` event to every open stream.
    pub fn event(&self, event: &str, data: Value) {
        let _ = self
            .events
            .send(json!({"model": MODEL, "event": event, "data": data}).to_string());
    }

    /// Send a raw `data:` payload to every open stream.
    pub fn raw_event(&self, payload: String) {
        let _ = self.events.send(payload);
    }

    /// A loading progress report of the text model, as the b13085 router
    /// forwards it from the worker.
    pub fn progress(&self, value: f64) {
        self.event(
            "status_change",
            json!({
                "status": "loading",
                "progress": {
                    "stages": ["text_model", "mmproj_model"],
                    "current": "text_model",
                    "value": value,
                },
            }),
        );
    }

    /// Close every open `/models/sse` stream, as a router restart would.
    pub fn drop_streams(&self) {
        self.disconnect.send_modify(|generation| *generation += 1);
    }

    /// Load the model as the dispatch check would, unless it is loaded.
    pub async fn load(&self) {
        if self.status() == "unloaded" {
            self.control().load(MODEL).await.unwrap();
        }
        self.wait_for("loaded").await;
    }

    /// Send an inference request directly, as the provider would after dispatch.
    pub async fn request(&self) {
        let response = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", self.address))
            .bearer_auth(KEY)
            .body(json!({"model": MODEL}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    pub async fn wait_for(&self, status: &str) {
        timeout(Duration::from_secs(10), async {
            while self.status() != status {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("router never reported {status}"));
    }

    async fn serve(self, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let mut request = line.split_whitespace();
        let method = request.next().unwrap_or_default().to_owned();
        let path = request.next().unwrap_or_default().to_owned();
        let (mut length, mut authorized) = (0, false);
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse().unwrap();
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorized = value == format!("Bearer {KEY}");
                }
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        if !authorized {
            return reply(stream, "401 Unauthorized", "{}").await;
        }
        if method == "GET" && path == "/models/sse" {
            return self.stream(stream).await;
        }
        if method == "GET" && path == "/v1/models" && self.with(|state| state.drop_status) {
            // Drop the connection without an answer.
            return;
        }
        if method == "GET"
            && path.starts_with("/metrics?")
            && let Some((_, resume)) = self.with(|state| {
                let next = state.metric_reads + 1;
                state.pause_metric_read.take_if(|(read, _)| *read == next)
            })
        {
            let _ = resume.await;
        }
        if method == "POST" && path == "/models/load" {
            let delay = self.with(|state| state.measurement_delay);
            if !delay.is_zero() {
                sleep(delay).await;
            }
        }
        if method == "POST" && path == "/v1/chat/completions/input_tokens" {
            self.with(|state| state.tokenizer_requests += 1);
            // Like chat requests, b13085 without autoload refuses a count for
            // a model that is not loaded, with HTTP 400 "model is not loaded",
            // and starts no worker (checked on the RTX 4090 host).
            match self.with(|state| state.status) {
                "unloaded" => {
                    let refusal = json!({"error": {
                        "code": 400,
                        "message": "model is not loaded",
                        "type": "invalid_request_error",
                    }});
                    return reply(stream, "400 Bad Request", &refusal.to_string()).await;
                }
                "loading" => return reply(stream, "503 Service Unavailable", "{}").await,
                _ => {}
            }
            let request: Value = serde_json::from_slice(&body).unwrap();
            let count =
                json!({"object": "response.input_tokens", "input_tokens": prompt_tokens(&request)});
            return reply(stream, "200 OK", &count.to_string()).await;
        }
        if method == "POST" && path == "/v1/chat/completions" {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let offers_tools = request["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty());
            if self.with(|state| state.status) == "loaded"
                && request["ignore_eos"] == true
                && offers_tools
                && request["tool_choice"] != "none"
            {
                // b13085 builds a tool-call grammar for a request that offers
                // tools unless its tool choice is none, and refuses to ban
                // end-of-generation tokens beside a grammar (checked on the
                // RTX 4090 host).
                let refusal = json!({"error": {
                    "code": 400,
                    "message": "Failed to initialize samplers: \
                                EOG tokens cannot be banned when a grammar is set",
                    "type": "invalid_request_error",
                }});
                return reply(stream, "400 Bad Request", &refusal.to_string()).await;
            }
            if request["stream"] == true {
                let answer = self.with(|state| {
                    (state.status == "loaded").then(|| {
                        state.chat_markers.push(markers(&request).join(" "));
                        state.chat_slots.push(request["id_slot"].as_u64());
                        state.chats.push((
                            request["ignore_eos"].as_bool(),
                            request["max_tokens"].as_u64(),
                        ));
                        recall_stream(&request, state.recall)
                    })
                });
                if let Some(mut answer) = answer {
                    if let Some(hold) = self.with(|state| state.hold_chats.clone()) {
                        let (respond, response) = tokio::sync::oneshot::channel();
                        if hold.send(PendingChat { request, respond }).is_err() {
                            return;
                        }
                        let Ok(replacement) = response.await else {
                            return;
                        };
                        if let Some(stream) = replacement {
                            answer = stream;
                        }
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        answer.len()
                    );
                    let _ = stream.get_mut().write_all(head.as_bytes()).await;
                    let _ = stream.get_mut().write_all(answer.as_bytes()).await;
                    let _ = stream.get_mut().shutdown().await;
                    return;
                }
            }
        }
        let (status, response) = self.respond(&method, &path, &body);
        reply(stream, status, &response).await;
    }

    async fn stream(self, mut stream: BufReader<TcpStream>) {
        let mut events = self.events.subscribe();
        let mut disconnect = self.disconnect.subscribe();
        disconnect.borrow_and_update();
        self.with(|state| state.sse_connections += 1);
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        if stream.get_mut().write_all(head.as_bytes()).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Ok(event) = event else { return };
                    let frame = format!("data: {event}\n\n");
                    if stream.get_mut().write_all(frame.as_bytes()).await.is_err() {
                        return;
                    }
                }
                _ = disconnect.changed() => {
                    let _ = stream.get_mut().shutdown().await;
                    return;
                }
            }
        }
    }

    fn respond(&self, method: &str, path: &str, body: &[u8]) -> (&'static str, String) {
        let mut state = self.state.lock().unwrap();
        match (method, path) {
            ("GET", "/v1/models") => {
                let mut status = json!({"value": state.status, "args": ["--ctx-size", "184320"]});
                if let Some(code) = state.failed_exit {
                    status["exit_code"] = json!(code);
                    status["failed"] = json!(true);
                }
                let mut model = json!({"id": MODEL, "status": status});
                if let Some((min, effective)) = &state.margin {
                    let loaded = state.status == "loaded";
                    model["memory"] = json!({
                        "status": "measured",
                        "min": min,
                        "max": min,
                        "effective": if loaded { effective.clone() } else { Value::Null },
                    });
                }
                (
                    "200 OK",
                    json!({"data": [model], "object": "list"}).to_string(),
                )
            }
            ("GET", "/slots?model=local-qwen4&autoload=false") => {
                state.slot_reads += 1;
                let observed = state.slots.to_string();
                if let Some(observer) = &state.observed_slots {
                    let _ = observer.send(state.slots.clone());
                }
                if let Some((slots, processing)) = state.after_slots.take() {
                    state.slots = slots;
                    state.processing = processing;
                }
                ("200 OK", observed)
            }
            ("GET", "/props?model=local-qwen4&autoload=false") => {
                ("200 OK", state.properties.to_string())
            }
            ("GET", "/metrics?model=local-qwen4&autoload=false") => {
                let requests = format!(
                    "llamacpp:requests_processing {}\nllamacpp:requests_deferred {}\n",
                    state.processing, state.deferred
                );
                state.metric_reads += 1;
                let script = if state.fail_metric_read == Some(state.metric_reads) {
                    MetricsScript::Unreadable
                } else {
                    state.metrics
                };
                match script {
                    MetricsScript::Counters => {
                        let counters = [
                            ("prompt_tokens_total", state.prompt_tokens as f64),
                            ("prompt_seconds_total", state.prompt_seconds),
                            ("tokens_predicted_total", state.predicted_tokens as f64),
                            ("tokens_predicted_seconds_total", state.predicted_seconds),
                            ("n_decode_total", state.decodes as f64),
                        ];
                        let counters: String = counters
                            .iter()
                            .map(|(name, value)| {
                                format!(
                                    "# HELP llamacpp:{name} A total.\n\
                                     # TYPE llamacpp:{name} counter\n\
                                     llamacpp:{name} {}\n",
                                    stream_double(*value)
                                )
                            })
                            .collect();
                        ("200 OK", format!("{counters}{requests}"))
                    }
                    MetricsScript::RequestsOnly => ("200 OK", requests),
                    MetricsScript::Unreadable => {
                        ("500 Internal Server Error", r#"{"error":"busy"}"#.into())
                    }
                }
            }
            ("POST", "/models/load") => {
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap(),
                    json!({"model": MODEL})
                );
                if let LoadScript::Refuse(status) = state.load {
                    return (status, r#"{"error":{"message":"refused"}}"#.into());
                }
                if matches!(state.status, "loading" | "loaded" | "sleeping") {
                    return (
                        "400 Bad Request",
                        r#"{"error":{"message":"model is already running"}}"#.into(),
                    );
                }
                state.load_requests += 1;
                self.begin_load(&mut state);
                ("200 OK", r#"{"success":true}"#.into())
            }
            ("POST", "/models/unload") => {
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap(),
                    json!({"model": MODEL})
                );
                if !matches!(state.status, "loaded" | "sleeping" | "loading") {
                    return ("400 Bad Request", r#"{"error":"not running"}"#.into());
                }
                state.unload_requests += 1;
                if state.ignore_unload {
                    return ("200 OK", r#"{"success":true}"#.into());
                }
                // Like llama.cpp, keep reporting the model until its child exits.
                let model = state.model.take();
                let delay = state.unload_delay;
                let router = self.clone();
                tokio::spawn(async move {
                    sleep(delay).await;
                    if let Some(mut model) = model {
                        if let Some(pid) = model.id() {
                            router.with(|state| remove_worker(state, pid));
                        }
                        model.kill().await.unwrap();
                    }
                    router.with(|state| state.status = "unloaded");
                    router.event(
                        "status_change",
                        json!({"status": "unloaded", "exit_code": 0}),
                    );
                });
                ("200 OK", r#"{"success":true}"#.into())
            }
            // Without autoload the router refuses a request for a model that
            // is not running, and a loading worker is not ready yet.
            ("POST", "/v1/chat/completions") => match state.status {
                "unloaded" => (
                    "400 Bad Request",
                    json!({"error": {
                        "code": 400,
                        "message": "model is not loaded",
                        "type": "invalid_request_error",
                    }})
                    .to_string(),
                ),
                "loading" => ("503 Service Unavailable", "{}".into()),
                _ => {
                    // A short request with a cached prompt: 12 new prompt
                    // tokens in 2 ms and 3 generated tokens in 27 ms.
                    state.prompt_tokens += 12;
                    state.predicted_tokens += 3;
                    state.prompt_seconds += 0.002;
                    state.predicted_seconds += 0.027;
                    state.decodes += 4;
                    ("200 OK", "{}".into())
                }
            },
            _ => ("404 Not Found", "{}".into()),
        }
    }

    fn begin_load(&self, state: &mut RouterState) {
        state.status = "loading";
        state.failed_exit = None;
        self.event("model_status", json!({"status": "loading"}));
        self.event("status_change", json!({"status": "loading"}));
        self.progress(0.0);
        if let Some(progress) = state.progress {
            let (router, load) = (self.clone(), state.load_requests);
            tokio::spawn(async move {
                for report in 0..progress.reports {
                    sleep(progress.interval).await;
                    if router.with(|state| state.status != "loading" || state.load_requests != load)
                    {
                        return;
                    }
                    let report = f64::from(report);
                    router.progress(if progress.repeat {
                        0.5
                    } else {
                        (report + 1.0) / (report + 2.0)
                    });
                }
            });
        }
        let (script, delay, memory) = (state.load, state.load_delay, state.memory.clone());
        let router = self.clone();
        tokio::spawn(async move {
            sleep(delay).await;
            match script {
                LoadScript::Succeed => {
                    let model = spawn_model();
                    let pid = model.id().unwrap();
                    router.with(|state| {
                        write_worker(state, pid);
                        state.workers.push(pid);
                        state.model = Some(model);
                        state.status = "loaded";
                        (state.prompt_tokens, state.predicted_tokens) = (0, 0);
                        (state.prompt_seconds, state.predicted_seconds) = (0.0, 0.0);
                        state.decodes = 0;
                    });
                    let mut data = json!({
                        "status": "loaded",
                        "info": {"model": "weights/model.gguf", "notes": "free text the reader drops"},
                    });
                    if let Some(memory) = memory {
                        data["memory"] = memory;
                    }
                    router.event("status_change", data);
                }
                LoadScript::Fail(code) => {
                    router.with(|state| {
                        state.status = "unloaded";
                        state.failed_exit = Some(code);
                    });
                    router.event(
                        "status_change",
                        json!({"status": "unloaded", "exit_code": code}),
                    );
                }
                LoadScript::Stuck | LoadScript::Refuse(_) => {}
            }
        });
    }
}

/// A `double` as a default `std::stringstream` prints it: six significant
/// digits, in exponent notation from a million up.
pub(super) fn stream_double(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let trim = |number: &str| {
        if number.contains('.') {
            number
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
        } else {
            number.to_owned()
        }
    };
    if (-5..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        trim(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    }
}

async fn reply(mut stream: BufReader<TcpStream>, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.get_mut().write_all(response.as_bytes()).await;
    let _ = stream.get_mut().shutdown().await;
}

fn write_worker(state: &RouterState, pid: u32) {
    let Some(proc) = &state.proc else { return };
    let directory = proc.root.join(pid.to_string());
    fs::create_dir_all(&directory).unwrap();
    // Field 4 is the parent and field 22 the start time, as in /proc/<pid>/stat.
    fs::write(
        directory.join("stat"),
        format!(
            "{pid} (llama-server) S {ROUTER_PID} {ROUTER_PID} {ROUTER_PID} 0 -1 4194560 \
             0 0 0 0 0 0 0 0 20 0 1 0 {pid}77 1000 100 18446744073709551615\n"
        ),
    )
    .unwrap();
    fs::write(
        directory.join("status"),
        format!(
            "Name:\tllama-server\nVmRSS:\t  {} kB\nRssAnon:\t  390484 kB\nRssFile:\t  {} kB\n",
            proc.rss_file_kib + 390_484,
            proc.rss_file_kib
        ),
    )
    .unwrap();
}

fn remove_worker(state: &RouterState, pid: u32) {
    if let Some(proc) = &state.proc {
        let _ = fs::remove_dir_all(proc.root.join(pid.to_string()));
    }
}

pub(super) fn spawn_model() -> Child {
    Command::new("/bin/sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

pub(super) fn alive(pid: u32) -> bool {
    use rustix::process::{Pid, test_kill_process};
    test_kill_process(Pid::from_raw(pid as i32).unwrap()).is_ok()
}
