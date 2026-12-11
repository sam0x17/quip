//! `quip-perf live`: backend time against harness time with a real engine
//! (performance design 4.5, 4.12 and 4.13).
//!
//! A live run puts the recording proxy between an isolated daemon and an
//! engine that already listens on loopback, and never starts, stops or
//! reconfigures that engine. It
//!
//! 1. starts a daemon on a copy of `tail` against the proxy and reads the
//!    chat's effective context ceiling from `GetChatModels`;
//! 2. sizes `active@N` to 0.9 of the ceiling, kept 2% below that ceiling's
//!    compaction trigger with the fixed costs counted, as the build-time
//!    admission check requires ([`live_tokens`]), and on Linux within a
//!    quarter of the available memory. A ceiling too small for the smallest
//!    `active@N` runs the turns in a new chat with no history instead, so
//!    nothing larger than the ceiling runs;
//! 3. starts a traced daemon on a copy of that fixture, asks the engine's
//!    read-only status endpoints for its version, and runs one warm-up turn
//!    and the measured turns, each of one short prompt and each until it
//!    ends;
//! 4. stops the daemon and divides each turn's wall time with the daemon's
//!    spans and the proxy's timestamps, as the traced pass does with the
//!    fake backend's (`scenarios::timing`).
//!
//! A measured turn whose first model request took more than [`COLD_FACTOR`]
//! times the measured turns' median time to first delta is a cold load (the
//! engine can unload an idle model): it is left out and counted. Nothing in
//! a live report is gated or compared with a baseline. `--fake-engine` puts
//! the harness's fake backend behind the proxy in place of an engine, so
//! tests and CI run the mode with no model.

use super::{
    Auth, Bench, BenchOptions, Engine, Measured, Outcome, Recorder, Stamp, Upstream,
    check_measurement, file_label,
    timing::{self, Clock},
};
use crate::{
    Error,
    fake_backend::{BackendConfig, FakeBackend, Response},
    fixtures::{FixtureCache, admission},
    guard::Guard,
    hostinfo::{self, Platform},
    proxy::{HttpUrl, LlamaTimings, Outcome as Exchange, ProxyRecord, ProxyRoute, RecordingProxy},
    report::{self, Backend, EngineVersion, Live, Measurement, Mode, Report, redact::Redactor},
    synth::{MODEL_CONTEXT_TOKENS, Profile},
    trace_read,
};
use quip_agent::{compaction::CompactionPolicy, perf::Kind};
use quip_runtime::perf_trace::Span;
use quip_test_support::pty::Replies;
use quip_types::{
    BranchId, ClientAction, Command, CommandRequest, CommandResult, Message, NodeId, Role, RunId,
    RunState, ServerResult, SessionId,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// Measured turns after the warm-up unless the run asks for others.
pub const DEFAULT_TURNS: usize = 5;
/// The output limit the daemon is started with unless the run names one:
/// enough for a short answer and its reasoning, and a bound on a model that
/// does not stop.
pub const DEFAULT_OUTPUT_TOKENS: u32 = 4_096;
/// How long one turn may take unless the run says otherwise. The warm-up
/// turn may fill a cold cache with the whole fixture.
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(1_800);
/// `active@N` is sized to this share of the ceiling, in percent.
pub const CEILING_SHARE_PERCENT: u64 = 90;
/// A measured turn is cold when its time to first delta exceeds this many
/// times the median.
pub const COLD_FACTOR: f64 = 5.0;
/// The prompt of every turn.
pub const PROMPT: &str = "Answer in one short sentence and use no tools: \
which colour is the sky on a clear day?";
/// Room left below the admission limit for the generator, which may
/// overshoot a profile's nominal tokens a little, in percent.
pub const GENERATOR_SLACK_PERCENT: u64 = 1;
/// On Linux a fixture holds at most a quarter of the available memory at
/// this many bytes per nominal token: the journal, the daemon's projection
/// and request, and the copies a turn makes.
const MEMORY_BYTES_PER_TOKEN: u64 = 1_024;
const MEMORY_SHARE_DIVISOR: u64 = 4;
/// `active@N` is rounded down to a multiple of this.
const TOKEN_STEP: u64 = 1_000;
/// The niceness a live run on Linux runs at (design 4.13).
const NICENESS: i32 = 10;
/// No run active for this long counts as settled.
const SETTLED: Duration = Duration::from_millis(500);
/// How long the daemon may stay busy after a turn ends.
const SETTLE_LIMIT: Duration = Duration::from_secs(60);
/// How long one status query may take.
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
/// The largest status reply read.
const MAX_STATUS_BYTES: usize = 64 * 1024;
/// The longest engine version kept.
const MAX_VERSION_CHARS: usize = 128;
/// Answers the fake engine keeps queued, more than one turn makes.
const FAKE_QUEUED: usize = 4;
const FAKE_ANSWER: &str = "Blue.";
/// The proxy's routes: completions always, the tokenizer when there is one.
const COMPLETION_ROUTE: usize = 0;
const TOKENIZER_ROUTE: usize = 1;
const PROXY_COMPLETIONS: &str = "/v1/chat/completions";
const PROXY_TOKENIZE: &str = "/v1/tokenize";
/// How far a proxy exchange may lie outside its turn's `run` span on the
/// shared clock and still count as the turn's.
const TURN_SLACK_US: u64 = 1_000;
/// The span kinds every live turn records. Whether it counts tokens or calls
/// tools depends on the engine and the model.
const LIVE_KINDS: [Kind; 6] = [
    Kind::Run,
    Kind::LoadContext,
    Kind::Admission,
    Kind::PrepareRequest,
    Kind::Generate,
    Kind::Commit,
];

/// What the daemon talks to.
#[derive(Clone, Debug)]
pub enum LiveEngine {
    /// An engine already listening on loopback: its chat-completions URL
    /// and, if it has one, its tokenizer URL.
    Upstream {
        completions: String,
        tokenizer: Option<String>,
    },
    /// The harness's fake backend, behind the proxy as an engine would be.
    Fake,
}

/// Everything a live run needs.
#[derive(Clone, Debug)]
pub struct LiveOptions {
    pub quip_bin: PathBuf,
    /// This harness binary.
    pub quip_perf: PathBuf,
    /// The directory the run's own directory is created in.
    pub out: PathBuf,
    pub fixture_cache: PathBuf,
    pub profile_id: String,
    pub seed: u64,
    /// The command line, for the report.
    pub command: Vec<String>,
    /// The checkout the binaries were built from, if any.
    pub checkout: Option<PathBuf>,
    pub engine: LiveEngine,
    /// The daemon's `--model`, `--context-tokens` and `--output-tokens`.
    pub model: Option<String>,
    pub context_tokens: Option<u64>,
    pub output_tokens: u32,
    pub auth: Option<Auth>,
    /// Measured turns after the warm-up.
    pub turns: usize,
    pub turn_timeout: Duration,
    /// The operator runs on a shared Linux host in a coordinated window.
    pub allow_shared_host: bool,
}

/// The `host:port` of an `http://` URL on a loopback host. A live run
/// measures an engine on this machine and forwards plain HTTP only. The URL
/// is parsed as the proxy's routes parse it ([`HttpUrl`]), so the host
/// checked here is the host a route connects to, and the proxy connects
/// only to loopback addresses besides.
pub fn loopback_authority(url: &str) -> Result<String, String> {
    let parsed = HttpUrl::parse(url).map_err(|why| format!("{url:?} {why}"))?;
    if !parsed.is_loopback() {
        return Err(format!(
            "{url:?} is not on a loopback host; live runs measure an engine on this machine"
        ));
    }
    Ok(parsed.authority())
}

/// The longest credential file, and credential, the daemon reads.
const MAX_CREDENTIAL_FILE_BYTES: u64 = 8_194;
const MAX_CREDENTIAL_BYTES: usize = 8_192;

/// The credential in `path`, read under the rules the daemon applies to its
/// `--auth-file`: an absolute path to a regular file that is not a link, is
/// owned by this user, is closed to everyone else and has one name, holding
/// at most 8,192 bytes of UTF-8 after one final line break, with no control
/// character. A live run sends it only to the loopback engine's status
/// endpoints, as it sends an `--auth-env` value, and redacts it everywhere.
pub fn read_credential(path: &Path) -> Result<String, String> {
    use rustix::fs::{Mode, OFlags};
    use std::{io::Read, os::unix::fs::MetadataExt};
    let refused = || {
        format!(
            "--auth-file {}: cannot read a private, bounded credential file",
            path.display()
        )
    };
    if !path.is_absolute() {
        return Err(refused());
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut file =
        fs::File::from(rustix::fs::open(path, flags, Mode::empty()).map_err(|_| refused())?);
    let private = |metadata: &fs::Metadata| {
        metadata.is_file()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1
            && metadata.len() <= MAX_CREDENTIAL_FILE_BYTES
    };
    let metadata = file.metadata().map_err(|_| refused())?;
    if !private(&metadata) {
        return Err(refused());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_CREDENTIAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| refused())?;
    if bytes.len() as u64 != metadata.len() {
        return Err(refused());
    }
    let mut value = String::from_utf8(bytes).map_err(|_| refused())?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.is_empty() || value.len() > MAX_CREDENTIAL_BYTES || value.chars().any(char::is_control)
    {
        return Err(refused());
    }
    Ok(value)
}

/// The `N` of the `active@N` a live run measures at a `ceiling`-token
/// context: [`CEILING_SHARE_PERCENT`] of the ceiling, at most what stays
/// [`admission::MARGIN_PERCENT`]% below its compaction trigger with
/// `fixed_tokens` (the system prompt and tool schemas) counted, less
/// [`GENERATOR_SLACK_PERCENT`]%, and within a quarter of `available_memory`
/// when that is given. Rounded down to a multiple of 1,000. A ceiling that
/// cannot hold the smallest `active@N` is refused with the reason.
pub fn live_tokens(
    ceiling: u64,
    fixed_tokens: u64,
    available_memory: Option<u64>,
) -> Result<u64, String> {
    let policy =
        CompactionPolicy::for_capacity(ceiling, admission::OUTPUT_TOKENS).map_err(|error| {
            format!("a {ceiling}-token ceiling makes no compaction policy: {error}")
        })?;
    let trigger = policy.trigger_tokens();
    let limit = trigger - trigger * admission::MARGIN_PERCENT / 100;
    let room = limit.saturating_sub(fixed_tokens);
    let room = room - room * GENERATOR_SLACK_PERCENT / 100;
    let mut tokens = (ceiling / 100)
        .saturating_mul(CEILING_SHARE_PERCENT)
        .min(room)
        .min(Profile::MAX_ACTIVE);
    if let Some(bytes) = available_memory {
        tokens = tokens.min(bytes / MEMORY_SHARE_DIVISOR / MEMORY_BYTES_PER_TOKEN);
    }
    let tokens = tokens / TOKEN_STEP * TOKEN_STEP;
    if tokens < Profile::MIN_ACTIVE {
        let memory = match available_memory {
            Some(bytes) => format!(" and {} MiB of available memory", bytes >> 20),
            None => String::new(),
        };
        return Err(format!(
            "a {ceiling}-token ceiling{memory} leaves room for {tokens} tokens of history \
             below its {trigger}-token compaction trigger with {fixed_tokens} fixed tokens, \
             less than the smallest active@N ({})",
            Profile::MIN_ACTIVE
        ));
    }
    Ok(tokens)
}

/// Which measured turns were cold loads: those whose time to first delta
/// exceeds [`COLD_FACTOR`] times the median of the turns that have one.
pub fn cold(time_to_first_delta: &[Option<f64>]) -> Vec<bool> {
    let mut known: Vec<f64> = time_to_first_delta
        .iter()
        .flatten()
        .copied()
        .filter(|ms| ms.is_finite())
        .collect();
    known.sort_by(f64::total_cmp);
    let median = (!known.is_empty()).then(|| crate::stats::median(&known));
    time_to_first_delta
        .iter()
        .map(|ms| match (ms, median) {
            (Some(ms), Some(median)) => *ms > COLD_FACTOR * median,
            _ => false,
        })
        .collect()
}

/// One turn of a live run: its daemon run and the proxy's exchanges inside
/// it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveTurn {
    /// The run's number in the daemon's trace.
    pub run: u64,
    pub wall_ms: f64,
    /// The harness spans' share of the wall time.
    pub harness_ms: f64,
    /// The first completion request's time to its first delta.
    pub time_to_first_delta_ms: Option<f64>,
    /// Each completion request's backend time: arrival at the proxy to the
    /// end of its reply.
    pub request_ms: Vec<f64>,
    /// llama.cpp's own timings of its completion requests, where it sent
    /// them.
    pub engine_timings: Vec<LlamaTimings>,
    pub breakdown: timing::Breakdown,
}

/// The turns in `spans`, one per root `run` span in start order, with the
/// proxy's `records` placed on the trace clock by `clock`.
pub fn turns(spans: &[&Span], records: &[ProxyRecord], clock: Clock) -> Vec<LiveTurn> {
    let served = timing::served_by_proxy(records, COMPLETION_ROUTE, clock);
    let mut roots: Vec<&Span> = spans
        .iter()
        .copied()
        .filter(|span| span.run != 0 && span.parent.is_none() && span.name == Kind::Run.name())
        .collect();
    roots.sort_by_key(|span| (span.t_us, span.run));
    roots
        .into_iter()
        .map(|root| {
            let run: Vec<&Span> = spans
                .iter()
                .copied()
                .filter(|span| span.run == root.run)
                .collect();
            let breakdown =
                timing::breakdown_with(&format!("run.{}", root.run), &run, &served, &LIVE_KINDS);
            let from = root.t_us.saturating_sub(TURN_SLACK_US);
            let to = root.t_us + root.dur_us + TURN_SLACK_US;
            let mut completions: Vec<&ProxyRecord> = records
                .iter()
                .filter(|record| {
                    record.route == Some(COMPLETION_ROUTE)
                        && (from..=to).contains(&clock.at(record.received))
                })
                .collect();
            completions.sort_by_key(|record| record.received);
            let harness_ms = breakdown.timing.harness_ms.values().flatten().sum::<f64>();
            LiveTurn {
                run: root.run,
                wall_ms: report::tidy(root.dur_us as f64 / 1e3),
                harness_ms: report::tidy(harness_ms),
                time_to_first_delta_ms: completions
                    .first()
                    .and_then(|record| record.time_to_first_delta())
                    .map(|ttfd| report::tidy(ttfd.as_secs_f64() * 1e3)),
                request_ms: completions
                    .iter()
                    .map(|record| report::tidy(record.backend_time().as_secs_f64() * 1e3))
                    .collect(),
                engine_timings: completions
                    .iter()
                    .filter_map(|record| record.timings)
                    .collect(),
                breakdown,
            }
        })
        .collect()
}

/// Problems with the proxy's exchanges: any that did not complete, and any
/// the engine answered with an error status.
fn exchange_problems(records: &[ProxyRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| {
            let route = match record.route {
                Some(COMPLETION_ROUTE) => "completion",
                Some(TOKENIZER_ROUTE) => "tokenizer",
                _ => "unrouted",
            };
            match (record.outcome, record.status) {
                (Exchange::Complete, Some(status)) if status < 400 => None,
                (Exchange::Complete, status) => Some(format!(
                    "a {route} request got status {}",
                    status.map_or_else(|| "none".to_owned(), |status| status.to_string())
                )),
                (outcome, _) => Some(format!("a {route} request ended {outcome:?}")),
            }
        })
        .collect()
}

/// Prompt and decode rates of llama.cpp's timings, in tokens per second.
fn engine_rates(timings: &[LlamaTimings]) -> (Vec<f64>, Vec<f64>) {
    let rate =
        |tokens: u64, us: u64| (us > 0).then(|| report::tidy(tokens as f64 * 1e6 / us as f64));
    (
        timings
            .iter()
            .filter_map(|timing| rate(timing.prompt_n, timing.prompt_us))
            .collect(),
        timings
            .iter()
            .filter_map(|timing| rate(timing.predicted_n, timing.predicted_us))
            .collect(),
    )
}

/// Runs a live measurement and writes its report into `<out>/<report id>/`.
pub fn run(options: &LiveOptions) -> Result<Outcome, Error> {
    let platform = Platform::current();
    if platform == Platform::Linux && !options.allow_shared_host {
        return Err(Error::Fixture(
            "a live run on Linux shares its host with other work; run it in a coordinated \
             window and pass --allow-shared-host"
                .into(),
        ));
    }
    let authority = match &options.engine {
        LiveEngine::Upstream {
            completions,
            tokenizer,
        } => {
            if let Some(tokenizer) = tokenizer {
                loopback_authority(tokenizer).map_err(Error::Fixture)?;
            }
            Some(loopback_authority(completions).map_err(Error::Fixture)?)
        }
        LiveEngine::Fake => None,
    };
    // The engine credential, for the status queries and so that nothing
    // the run keeps can hold it.
    let credential = match &options.auth {
        Some(Auth::Environment { value, .. }) => value.to_str().map(str::to_owned),
        Some(Auth::File(path)) => Some(read_credential(path).map_err(Error::Fixture)?),
        None => None,
    };
    let guard = Guard::from_environment()?;
    let cache = FixtureCache::open(&options.fixture_cache, guard)?;
    let checkout = options
        .checkout
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    let stamp = Stamp::of(&options.quip_bin);
    let build = report::Build::collect(&checkout, "release", Some(&options.quip_bin));
    fs::create_dir_all(&options.out)?;
    let hardware = hostinfo::collect(&options.profile_id, &options.out);
    let mut report = Report::new(
        Mode::Live,
        time::OffsetDateTime::now_utc(),
        options.command.clone(),
        build,
        hardware,
    );
    let directory = options.out.join(&report.id);
    fs::create_dir_all(directory.join("samples"))?;
    let recorder = Recorder {
        directory: directory.clone(),
        redactor: credential
            .iter()
            .fold(Redactor::from_environment(), |redactor, secret| {
                redactor.with_secret(secret)
            }),
        keep_screens: false,
    };
    let mut notes = Vec::new();
    if platform == Platform::Linux {
        notes.push(lower_priority()?);
    }
    for reason in hostinfo::unqualified_reasons(
        platform,
        &report.hardware,
        &hostinfo::pressure(),
        hostinfo::free_disk_bytes(&options.out),
    ) {
        report.disqualify(reason);
    }
    let Some(started_hash) = report.build.quip_binary_sha256.clone() else {
        return Err(Error::Fixture(format!(
            "cannot read {}",
            options.quip_bin.display()
        )));
    };
    let mut measured = Measured::new(&options.quip_bin, started_hash, stamp);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (fake, completions, tokenizer) = match &options.engine {
        LiveEngine::Fake => {
            let fake = runtime.block_on(FakeBackend::start(BackendConfig {
                context_tokens: options.context_tokens.unwrap_or(MODEL_CONTEXT_TOKENS),
                ..BackendConfig::default()
            }));
            let completions = fake.endpoint();
            let tokenizer = fake.tokenizer_endpoint();
            (Some(fake), completions, Some(tokenizer))
        }
        LiveEngine::Upstream {
            completions,
            tokenizer,
        } => (None, completions.clone(), tokenizer.clone()),
    };
    let mut routes = vec![ProxyRoute::new(PROXY_COMPLETIONS, &completions)?];
    if let Some(tokenizer) = &tokenizer {
        routes.push(ProxyRoute::new(PROXY_TOKENIZE, tokenizer)?);
    }
    let proxy = runtime.block_on(RecordingProxy::start(routes))?;
    let top_up = || {
        if let Some(fake) = &fake {
            let missing = FAKE_QUEUED.saturating_sub(fake.remaining());
            fake.extend((0..missing).map(|_| Response::text(FAKE_ANSWER)));
        }
    };
    let mut bench_options = BenchOptions {
        quip_bin: options.quip_bin.clone(),
        quip_perf: options.quip_perf.clone(),
        replies: Replies::Dark,
        seed: options.seed,
        trace: None,
        upstream: Upstream::Engine(Engine {
            endpoint: proxy.url(COMPLETION_ROUTE),
            tokenizer: tokenizer.as_ref().map(|_| proxy.url(TOKENIZER_ROUTE)),
            model: options.model.clone(),
            context_tokens: options.context_tokens,
            output_tokens: Some(options.output_tokens),
            auth: options.auth.clone(),
        }),
    };
    let logs = directory.join("logs");

    // The chat's effective ceiling, from a daemon on a copy of `tail`.
    eprintln!("quip-perf: live: reading the context ceiling");
    top_up();
    let mut probe = Bench::start(&cache, Profile::Tail, &bench_options, true)?;
    let models = probe.request(ClientAction::GetChatModels {
        session_id: probe.target,
    });
    let fixed_tokens = probe
        .fixture
        .manifest
        .admission
        .as_ref()
        .map_or(0, |admission| admission.fixed_tokens);
    probe.stop();
    keep_log(
        &recorder,
        &logs,
        "probe-daemon.txt",
        &probe.daemon_log_tail(),
    )?;
    drop(probe);
    let state = match models? {
        ServerResult::ChatModels(state) => state,
        other => {
            return Err(Error::Fixture(format!("GetChatModels answered {other:?}")));
        }
    };
    if state.context_limit == 0 {
        return Err(Error::Fixture(
            "the daemon reported no context ceiling".into(),
        ));
    }
    let ceiling = state.context_limit;
    let available = match platform {
        Platform::Linux => hostinfo::available_memory(),
        _ => None,
    };
    let (profile, fixture) = match live_tokens(ceiling, fixed_tokens, available) {
        Ok(tokens) => {
            let profile = Profile::Active(tokens);
            eprintln!("quip-perf: live: building {profile} at a {ceiling}-token ceiling");
            (profile, cache.fixture_at(profile, options.seed, ceiling)?)
        }
        Err(reason) => {
            notes.push(format!(
                "Live: {reason}, so the turns ran in a new chat with no history."
            ));
            (
                Profile::Tail,
                cache.fixture_at(Profile::Tail, options.seed, MODEL_CONTEXT_TOKENS)?,
            )
        }
    };
    notes.push(
        "Live: the isolated daemon has no capacity receipt; its ceiling comes from \
         --context-tokens or the endpoint's default."
            .into(),
    );
    if let Some(change) = measured.changed() {
        return refuse(report, directory, &recorder, notes, change);
    }

    // The traced daemon and its turns.
    let label = file_label(profile);
    let traces = directory.join("trace").join(&label);
    crate::daemon::private_directory(&traces)?;
    let traces = fs::canonicalize(&traces)?;
    bench_options.trace = Some(traces.clone());
    top_up();
    let mut bench = Bench::start_on(fixture, profile, &bench_options, true)?;
    report
        .environment
        .fixtures
        .push((&bench.fixture.manifest).into());
    let session = match profile {
        Profile::Active(_) => bench.target,
        _ => new_chat(&bench)?,
    };
    let engines = match (&authority, &fake) {
        (_, Some(_)) => vec![EngineVersion {
            name: "quip-perf fake backend".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }],
        (Some(authority), None) => {
            let engines = runtime.block_on(engine_versions(authority, credential.as_deref()));
            if engines.is_empty() {
                notes.push(
                    "Live: the engine answered neither /props nor /api/status, so its version \
                     is not recorded."
                        .into(),
                );
            }
            engines
        }
        (None, None) => Vec::new(),
    };
    let mut problems = Vec::new();
    let mut states = Vec::new();
    let mut refused = None;
    for turn in 0..=options.turns {
        if let Some(change) = measured.changed() {
            refused = Some(change);
            break;
        }
        let name = if turn == 0 {
            "the warm-up turn".to_owned()
        } else {
            format!("turn {turn}")
        };
        eprintln!("quip-perf: live: {name}");
        top_up();
        let run = match start_turn(&bench, session) {
            Ok(run) => run,
            Err(error) => {
                problems.push(format!("{name} did not start: {error}"));
                break;
            }
        };
        let ended = bench.wait_run(run, options.turn_timeout)?;
        states.push(format!("{:?}", ended.state));
        if ended.state != RunState::Completed {
            problems.push(format!(
                "{name} ended {:?}{}",
                ended.state,
                ended
                    .reason
                    .as_deref()
                    .map(|reason| format!(": {reason}"))
                    .unwrap_or_default()
            ));
            if !ended.state.is_terminal() {
                break;
            }
        }
        if !settle(&bench, session)? {
            problems.push(format!(
                "a run was still active {} s after {name}",
                SETTLE_LIMIT.as_secs()
            ));
            break;
        }
    }
    bench.stop();
    let clock = Clock::now();
    let records = proxy.records();
    keep_log(
        &recorder,
        &logs,
        "live-daemon.txt",
        &bench.daemon_log_tail(),
    )?;
    let target = session.to_string();
    drop(bench);
    drop(proxy);
    if let Some(fake) = &fake {
        problems.extend(
            fake.http()
                .problems()
                .into_iter()
                .map(|problem| format!("fake engine: {problem}")),
        );
    }
    problems.extend(exchange_problems(&records));

    // The trace.
    let mut trace_problems = Vec::new();
    let files = trace_read::read_directory(&traces)?;
    let mut private = [trace_read::PRIVATE, &[("the chat's ID", target.as_str())]].concat();
    if let Some(credential) = &credential {
        private.push(("the engine credential", credential.as_str()));
    }
    for file in &files {
        trace_problems.extend(file.leaks(&private)?);
    }
    let daemons: Vec<&trace_read::TraceFile> =
        files.iter().filter(|file| file.role == "daemon").collect();
    let spans: Vec<&Span> = match daemons.as_slice() {
        [daemon] if daemon.complete() => daemon.spans().collect(),
        _ => {
            trace_problems.push("no complete daemon trace holds the turns' spans".into());
            Vec::new()
        }
    };
    let turns = turns(&spans, &records, clock);
    if refused.is_none() && turns.len() != states.len() {
        problems.push(format!(
            "the daemon traced {} runs for {} turns",
            turns.len(),
            states.len()
        ));
    }

    // Results.
    let measured_turns = turns.get(1..).unwrap_or_default();
    let colds = cold(
        &measured_turns
            .iter()
            .map(|turn| turn.time_to_first_delta_ms)
            .collect::<Vec<_>>(),
    );
    let warm: Vec<&LiveTurn> = measured_turns
        .iter()
        .zip(&colds)
        .filter(|(_, cold)| !**cold)
        .map(|(turn, _)| turn)
        .collect();
    let cold_samples = colds.iter().filter(|cold| **cold).count() as u64;
    if let Some(warmup) = turns.first() {
        report.results.push(Measurement::from_samples(
            "live.warmup_turn",
            "ms",
            &[warmup.wall_ms],
            None,
        ));
    }
    let series: [(&str, &str, Vec<f64>); 4] = [
        (
            "live.turn",
            "ms",
            warm.iter().map(|turn| turn.wall_ms).collect(),
        ),
        (
            "live.harness",
            "ms",
            warm.iter().map(|turn| turn.harness_ms).collect(),
        ),
        (
            "live.time_to_first_delta",
            "ms",
            warm.iter()
                .filter_map(|turn| turn.time_to_first_delta_ms)
                .collect(),
        ),
        (
            "live.request",
            "ms",
            warm.iter()
                .flat_map(|turn| turn.request_ms.iter().copied())
                .collect(),
        ),
    ];
    let engine_timings: Vec<LlamaTimings> = warm
        .iter()
        .flat_map(|turn| turn.engine_timings.iter().copied())
        .collect();
    let (prompt_rates, decode_rates) = engine_rates(&engine_timings);
    for (id, unit, values) in series.into_iter().chain([
        ("live.prompt_tokens_per_s", "tok/s", prompt_rates),
        ("live.decode_tokens_per_s", "tok/s", decode_rates),
    ]) {
        if !values.is_empty() {
            report
                .results
                .push(Measurement::from_samples(id, unit, &values, None));
        }
    }
    let warm_runs: Vec<u64> = warm.iter().map(|turn| turn.run).collect();
    let warm_spans: Vec<&Span> = spans
        .iter()
        .copied()
        .filter(|span| warm_runs.contains(&span.run))
        .collect();
    let mut breakdowns = Vec::new();
    if !warm_spans.is_empty() {
        breakdowns.push(timing::breakdown_with(
            &format!("turn.{label}"),
            &warm_spans,
            &timing::served_by_proxy(&records, COMPLETION_ROUTE, clock),
            &LIVE_KINDS,
        ));
    }
    let expected = usize::from(refused.is_none() && options.turns > 0);
    let (timings, results) = timing::results(&breakdowns, expected);
    if !timings.is_empty() {
        notes.push(timing::OVERLAP.into());
    }
    report.timings.extend(timings);
    report.results.extend(results);
    report
        .results
        .push(check_measurement("check.live", problems.len()));
    report
        .results
        .push(check_measurement("check.trace", trace_problems.len()));
    report.environment.daemon = Some("foreground-isolated".into());
    report.environment.backend = Some(Backend {
        kind: "proxy".into(),
        rate_tok_s: None,
        ttft_ms: None,
        context_tokens: Some(ceiling),
    });
    report.live = Some(Live {
        engines,
        context_limit: Some(ceiling),
        context_reason: Some(state.context_reason.clone()),
        receipt: None,
        capacity_plan: None,
        cold_samples,
    });

    let mut rows: Vec<Value> = turns
        .iter()
        .enumerate()
        .map(|(index, turn)| {
            json!({
                "turn": index,
                "warmup": index == 0,
                "cold": index > 0 && colds.get(index - 1).copied().unwrap_or(false),
                "state": states.get(index),
                "wall_ms": turn.wall_ms,
                "harness_ms": turn.harness_ms,
                "time_to_first_delta_ms": turn.time_to_first_delta_ms,
                "request_ms": turn.request_ms,
                "engine_timings": turn.engine_timings.iter().map(|timing| json!({
                    "prompt_n": timing.prompt_n,
                    "prompt_us": timing.prompt_us,
                    "predicted_n": timing.predicted_n,
                    "predicted_us": timing.predicted_us,
                })).collect::<Vec<_>>(),
                "timing": turn.breakdown.timing,
                "residual_pct": turn.breakdown.residual_pct,
                "generate_agreement": turn.breakdown.agreement,
            })
        })
        .collect();
    let timing_problems = breakdowns
        .iter()
        .flat_map(|breakdown| &breakdown.problems)
        .map(|problem| format!("timing: {problem}"));
    for problem in problems
        .iter()
        .chain(&trace_problems)
        .cloned()
        .chain(timing_problems)
    {
        eprintln!("quip-perf:   {problem}");
        rows.push(json!({"problem": recorder.redactor.text(&problem)}));
    }
    recorder.rows("live", &rows)?;
    let refused = match refused {
        Some(change) => Some(change),
        None => measured.changed_since_start(),
    };
    if let Some(change) = refused {
        return refuse(report, directory, &recorder, notes, change);
    }
    report.notes = notes.join("\n");
    report.settle();
    let report = recorder.redactor.report(&report);
    report.write_run(&directory)?;
    Ok(Outcome {
        report,
        directory,
        refused: None,
    })
}

/// Writes the report of a run that stopped because the measured binary
/// changed.
fn refuse(
    mut report: Report,
    directory: PathBuf,
    recorder: &Recorder,
    mut notes: Vec<String>,
    change: String,
) -> Result<Outcome, Error> {
    eprintln!("quip-perf: refused: {change}");
    notes.push(change.clone());
    report.disqualify(change.clone());
    report
        .results
        .push(check_measurement("check.quip_binary", 1));
    report.notes = notes.join("\n");
    report.settle();
    let report = recorder.redactor.report(&report);
    report.write_run(&directory)?;
    Ok(Outcome {
        report,
        directory,
        refused: Some(recorder.redactor.text(&change)),
    })
}

/// Keeps a daemon log's redacted end under `logs/`.
fn keep_log(recorder: &Recorder, logs: &Path, name: &str, tail: &str) -> Result<(), Error> {
    if tail.trim().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(logs)?;
    report::write_file(&logs.join(name), &recorder.redactor.text(tail))
}

/// Runs this process, and the daemons it starts, at [`NICENESS`] or lower
/// priority; returns a note saying so.
fn lower_priority() -> Result<String, Error> {
    let current = rustix::process::getpriority_process(None).map_err(std::io::Error::from)?;
    if current >= NICENESS {
        return Ok(format!("Live: ran at niceness {current}."));
    }
    rustix::process::setpriority_process(None, NICENESS).map_err(std::io::Error::from)?;
    Ok(format!(
        "Live: ran at niceness {NICENESS} (from {current})."
    ))
}

/// A new chat in the fixture's project directory, with the target chat's
/// captured environment, for a ceiling that holds no `active@N`.
fn new_chat(bench: &Bench) -> Result<SessionId, Error> {
    let environment = bench.session(bench.target)?.environment;
    let id = SessionId::new();
    let created = bench.request(ClientAction::Execute(Box::new(CommandRequest::new(
        Command::CreateSession {
            id,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: bench.project().display().to_string(),
            name: "Live".into(),
            environment,
        },
    ))))?;
    match created {
        ServerResult::Command(_) => Ok(id),
        other => Err(Error::Fixture(format!("CreateSession answered {other:?}"))),
    }
}

/// Starts a turn of [`PROMPT`] on the chat's active branch.
fn start_turn(bench: &Bench, session_id: SessionId) -> Result<RunId, Error> {
    let session = bench.session(session_id)?;
    let branch = match bench.request(ClientAction::GetBranch {
        branch_id: session.active_branch,
    })? {
        ServerResult::Branch(branch) => branch,
        other => return Err(Error::Fixture(format!("GetBranch answered {other:?}"))),
    };
    let reply = bench.request(ClientAction::StartTurn(Box::new(CommandRequest::new(
        Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, PROMPT),
        },
    ))))?;
    match reply {
        ServerResult::Command(receipt) => match receipt.result {
            CommandResult::Run(run) => Ok(run.id),
            other => Err(Error::Fixture(format!("BeginTurn answered {other:?}"))),
        },
        other => Err(Error::Fixture(format!("StartTurn answered {other:?}"))),
    }
}

/// Waits until the chat has had no active run for [`SETTLED`]; false when
/// one is still active after [`SETTLE_LIMIT`].
fn settle(bench: &Bench, session: SessionId) -> Result<bool, Error> {
    let deadline = Instant::now() + SETTLE_LIMIT;
    let mut idle_since = None;
    loop {
        let now = Instant::now();
        if bench.active_run(session)?.is_some() {
            idle_since = None;
        } else if idle_since.get_or_insert(now).elapsed() >= SETTLED {
            return Ok(true);
        }
        if now >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The engine's version from its read-only status endpoints: llama.cpp's
/// `/props` (`build_info`) and oMLX's `/api/status` (`version`). `bearer`
/// is the daemon's own credential, sent only to the loopback engine and
/// never kept.
async fn engine_versions(authority: &str, bearer: Option<&str>) -> Vec<EngineVersion> {
    let mut engines = Vec::new();
    for (path, field, name) in [
        ("/props", "build_info", "llama.cpp"),
        ("/api/status", "version", "oMLX"),
    ] {
        if let Some(version) = status_get(authority, path, bearer)
            .await
            .as_ref()
            .and_then(|status| version(status, field))
        {
            engines.push(EngineVersion {
                name: name.into(),
                version,
            });
        }
    }
    engines
}

/// `field` of a status reply, trimmed and at most [`MAX_VERSION_CHARS`].
fn version(status: &Value, field: &str) -> Option<String> {
    let text = status.get(field)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_VERSION_CHARS).collect())
}

/// `GET path` on `authority` over plain HTTP/1.1; the JSON of a `200` reply
/// of at most [`MAX_STATUS_BYTES`], or `None`.
async fn status_get(authority: &str, path: &str, bearer: Option<&str>) -> Option<Value> {
    let exchange = async {
        let mut stream = TcpStream::connect(authority).await.ok()?;
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\n\
             Connection: close\r\n"
        );
        if let Some(token) = bearer {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut reply = Vec::new();
        let mut buffer = [0_u8; 8 * 1024];
        loop {
            let read = stream.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            if reply.len() + read > MAX_STATUS_BYTES {
                return None;
            }
            reply.extend_from_slice(&buffer[..read]);
        }
        status_json(&reply)
    };
    tokio::time::timeout(STATUS_TIMEOUT, exchange)
        .await
        .ok()
        .flatten()
}

/// The JSON body of a whole HTTP/1.1 reply with status 200, chunked or not.
fn status_json(reply: &[u8]) -> Option<Value> {
    let split = reply.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&reply[..split]).ok()?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    if status != 200 {
        return None;
    }
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
        })
    });
    let body = &reply[split + 4..];
    let body = if chunked {
        dechunk(body)?
    } else {
        body.to_vec()
    };
    serde_json::from_slice(&body).ok()
}

/// The data of a chunked body.
fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    loop {
        let end = body.windows(2).position(|window| window == b"\r\n")?;
        let size = std::str::from_utf8(&body[..end]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        body = &body[end + 2..];
        if size == 0 {
            return Some(data);
        }
        if body.len() < size + 2 {
            return None;
        }
        data.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    #[test]
    fn upstreams_must_be_plain_http_on_loopback() {
        assert_eq!(
            loopback_authority("http://127.0.0.1:8000/v1/chat/completions").unwrap(),
            "127.0.0.1:8000"
        );
        assert_eq!(
            loopback_authority("http://localhost/v1/tokenize").unwrap(),
            "localhost:80"
        );
        assert_eq!(
            loopback_authority("http://[::1]:8080/v1").unwrap(),
            "[::1]:8080"
        );
        assert_eq!(
            loopback_authority("http://127.3.2.1:9?x=1").unwrap(),
            "127.3.2.1:9"
        );
        for (url, why) in [
            ("https://127.0.0.1:8000/v1", "not an http:// URL"),
            ("http://10.0.0.5:8000/v1", "not on a loopback host"),
            ("http://example.com/v1", "not on a loopback host"),
            ("http://[2001:db8::1]:80/v1", "not on a loopback host"),
            ("http://user:pass@127.0.0.1/v1", "user information"),
            ("http://127.0.0.1:port/v1", "invalid port"),
            ("http://127.0.0.1:+80/v1", "invalid port"),
            ("http://127.0.0.1:0/v1", "invalid port"),
            ("http://[::1/v1", "unclosed"),
            ("http://[::1]x/v1", "invalid port"),
            // A fragment cannot end the host here and leave a longer host
            // for the proxy to resolve.
            (
                "http://127.0.0.1#.example.invalid:80/v1/chat/completions",
                "fragment",
            ),
            ("http://127.0.0.1/v1#x", "fragment"),
            ("http://127.0.0.1 .example.invalid/v1", "whitespace"),
            ("http://127.0.0.1%2e.example.invalid/v1", "invalid host"),
            ("http://::1/v1", "invalid host"),
        ] {
            let error = loopback_authority(url).unwrap_err();
            assert!(error.contains(why), "{url}: {error}");
        }
        // The proxy's route to an accepted URL connects where the check
        // looked.
        for url in [
            "http://127.0.0.1:8000/v1/chat/completions",
            "http://localhost/v1/tokenize",
            "http://[::1]:8080/v1",
        ] {
            assert_eq!(
                ProxyRoute::new(PROXY_COMPLETIONS, url).unwrap().authority(),
                loopback_authority(url).unwrap()
            );
        }
    }

    #[test]
    fn credential_files_are_read_under_the_daemons_rules() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let write = |name: &str, bytes: &[u8], mode: u32| {
            let path = root.join(name);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let key = write("key", b"sk-test-1234\r\n", 0o600);
        assert_eq!(read_credential(&key).unwrap(), "sk-test-1234");
        assert_eq!(
            read_credential(&write("bare", b"sk-test", 0o400)).unwrap(),
            "sk-test"
        );
        let link = root.join("link");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        let hard = root.join("hard");
        fs::hard_link(write("shared", b"sk", 0o600), &hard).unwrap();
        let long = "k".repeat(MAX_CREDENTIAL_BYTES + 1);
        for path in [
            write("open", b"sk-test", 0o640),
            write("empty", b"", 0o600),
            write("newline", b"\n", 0o600),
            write("control", b"sk\ttest", 0o600),
            write("two-lines", b"sk\ntest\n", 0o600),
            write("binary", &[0xff, 0xfe], 0o600),
            write("long", long.as_bytes(), 0o600),
            link,
            hard,
            root.clone(),
            root.join("missing"),
            PathBuf::from("relative/key"),
        ] {
            let error = read_credential(&path).unwrap_err();
            assert!(
                error.contains("cannot read a private, bounded credential file"),
                "{}: {error}",
                path.display()
            );
        }
    }

    #[test]
    fn active_n_is_sized_from_the_ceiling_below_its_trigger() {
        // A 1M window: 90% of the ceiling is below the trigger's limit.
        assert_eq!(live_tokens(1_048_576, 5_000, None).unwrap(), 943_000);
        // 128K: the trigger (65,536 reserved) binds before 90%.
        let policy = CompactionPolicy::for_capacity(131_072, admission::OUTPUT_TOKENS).unwrap();
        let trigger = policy.trigger_tokens();
        assert_eq!(trigger, 98_304);
        let limit = trigger - trigger * 2 / 100;
        let tokens = live_tokens(131_072, 5_000, None).unwrap();
        assert_eq!(tokens, (limit - 5_000) * 99 / 100 / 1_000 * 1_000);
        assert!(tokens + 5_000 <= limit && tokens < 131_072 * 9 / 10);
        // Linux's default 32,768 holds no active@N: the tail alone is larger.
        let error = live_tokens(32_768, 5_000, None).unwrap_err();
        assert!(error.contains("smallest active@N (32000)"), "{error}");
        assert!(error.contains("24576-token compaction trigger"), "{error}");
        // A quarter of the available memory at 1 KiB per token bounds it.
        assert_eq!(
            live_tokens(1_048_576, 5_000, Some(400 << 20)).unwrap(),
            102_000
        );
        let error = live_tokens(1_048_576, 5_000, Some(64 << 20)).unwrap_err();
        assert!(error.contains("64 MiB of available memory"), "{error}");
        assert!(live_tokens(1, 0, None).is_err());
    }

    #[test]
    fn cold_turns_exceed_five_times_the_median() {
        assert_eq!(
            cold(&[Some(100.0), Some(120.0), Some(90.0), Some(2_000.0), None]),
            [false, false, false, true, false]
        );
        // Exactly five times is not cold.
        assert_eq!(
            cold(&[Some(100.0), Some(500.0), Some(100.0)]),
            [false, false, false]
        );
        assert_eq!(cold(&[Some(100.0)]), [false]);
        assert_eq!(cold(&[None, None]), [false, false]);
        assert!(cold(&[]).is_empty());
    }

    fn span(
        run: u64,
        name: &'static str,
        seq: u64,
        parent: Option<u64>,
        t_us: u64,
        dur_us: u64,
    ) -> Span {
        Span {
            t_us,
            name: Cow::Borrowed(name),
            run,
            seq,
            parent,
            dur_us,
            incomplete: false,
            items: 0,
            bytes: 0,
            open_us: None,
            first_us: None,
        }
    }

    /// An exchange `after_us` after `base`, the instant at trace time
    /// `clock.at(base)`.
    fn record(base: Instant, after_us: u64, ms: u64, ttfd_ms: u64) -> ProxyRecord {
        let received = base + Duration::from_micros(after_us);
        ProxyRecord {
            route: Some(COMPLETION_ROUTE),
            received,
            request_bytes: 100,
            forwarded: Some(received),
            upstream_headers: Some(received),
            status: Some(200),
            first_delta: Some(received + Duration::from_millis(ttfd_ms)),
            done: Some(received + Duration::from_millis(ms)),
            ended: received + Duration::from_millis(ms),
            response_bytes: 10,
            events: 3,
            timings: Some(LlamaTimings {
                prompt_n: 1_000,
                prompt_us: 500_000,
                predicted_n: 20,
                predicted_us: 400_000,
            }),
            outcome: Exchange::Complete,
        }
    }

    /// One turn: a run of 100 ms whose `generate` takes 80 ms from 10 ms in.
    fn run_spans(run: u64, start: u64) -> Vec<Span> {
        vec![
            span(run, "run", 1, None, start, 100_000),
            span(run, "load_context", 2, Some(1), start + 1_000, 4_000),
            span(run, "admission", 3, Some(1), start + 5_000, 1_000),
            span(run, "prepare_request", 4, Some(1), start + 6_000, 4_000),
            span(run, "generate", 5, Some(1), start + 10_000, 80_000),
            span(run, "request_send", 6, Some(5), start + 10_000, 1_000),
            span(run, "commit", 7, Some(1), start + 90_000, 5_000),
        ]
    }

    #[test]
    fn turns_divide_each_run_with_the_proxys_exchanges() {
        let clock = Clock::now();
        let base = Instant::now();
        let start = clock.at(base);
        let mut spans = run_spans(1, start);
        spans.extend(run_spans(2, start + 200_000));
        let spans: Vec<&Span> = spans.iter().collect();
        let records = [record(base, 11_000, 79, 30), record(base, 211_000, 79, 20)];
        let turns = turns(&spans, &records, clock);
        assert_eq!(turns.len(), 2);
        let turn = &turns[1];
        assert_eq!(turn.run, 2);
        assert_eq!(turn.wall_ms, 100.0);
        assert_eq!(turn.time_to_first_delta_ms, Some(20.0));
        assert_eq!(turn.request_ms, [79.0]);
        assert_eq!(turn.engine_timings.len(), 1);
        // load_context 4, prepare_request 4, request_send 1 and commit 5 ms.
        assert_eq!(turn.harness_ms, 14.0);
        assert_eq!(
            turn.breakdown.timing.backend_ms.get("generate"),
            Some(&Some(79.0))
        );
        assert!(
            turn.breakdown.problems.is_empty(),
            "{:?}",
            turn.breakdown.problems
        );
        assert_eq!(turn.breakdown.agreement.len(), 1);
        let (prompt, decode) = engine_rates(&turn.engine_timings);
        assert_eq!((prompt, decode), (vec![2_000.0], vec![50.0]));
        // A run without a generate span lacks a required kind.
        let lone = span(3, "run", 1, None, start + 400_000, 1_000);
        let turns = super::turns(&[&lone], &[], clock);
        assert!(
            turns[0]
                .breakdown
                .problems
                .iter()
                .any(|problem| problem.contains("no generate span")),
            "{:?}",
            turns[0].breakdown.problems
        );
    }

    #[test]
    fn failed_exchanges_are_problems() {
        let base = Instant::now();
        let mut failed = record(base, 0, 1, 1);
        failed.outcome = Exchange::UpstreamUnavailable;
        let mut refused = record(base, 0, 1, 1);
        refused.status = Some(503);
        refused.route = Some(TOKENIZER_ROUTE);
        let fine = record(base, 0, 1, 1);
        assert_eq!(
            exchange_problems(&[fine, failed, refused]),
            [
                "a completion request ended UpstreamUnavailable",
                "a tokenizer request got status 503"
            ]
        );
    }

    #[test]
    fn status_replies_give_engine_versions() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
                      {\"build_info\":\"b5120-4f3a2c1\",\"model_path\":\"/x\"}";
        let status = status_json(plain).unwrap();
        assert_eq!(
            version(&status, "build_info").as_deref(),
            Some("b5120-4f3a2c1")
        );
        let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n\
                        8\r\n{\"versio\r\n9;x=1\r\nn\":\"0.3\"}\r\n0\r\n\r\n";
        let status = status_json(chunked).unwrap();
        assert_eq!(version(&status, "version").as_deref(), Some("0.3"));
        assert!(status_json(b"HTTP/1.1 401 Unauthorized\r\n\r\n{\"version\":\"1\"}").is_none());
        assert!(status_json(b"HTTP/1.1 200 OK\r\n\r\nnot json").is_none());
        assert!(
            status_json(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nab").is_none()
        );
        let long = json!({"version": "v".repeat(500)});
        assert_eq!(version(&long, "version").unwrap().len(), MAX_VERSION_CHARS);
        assert_eq!(version(&json!({"version": "  "}), "version"), None);
        assert_eq!(version(&json!({"version": 3}), "version"), None);
    }

    #[test]
    fn engine_versions_come_from_a_loopback_engines_status_endpoints() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let authority = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move {
                let mut requests = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut head = Vec::new();
                    let mut byte = [0_u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        stream.read_exact(&mut byte).await.unwrap();
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8(head).unwrap();
                    let reply: &[u8] = if head.starts_with("GET /api/status ") {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n{\"version\":\"0.3\"}"
                    } else {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                    };
                    stream.write_all(reply).await.unwrap();
                    requests.push(head);
                }
                requests
            });
            let engines = engine_versions(&authority, Some("sk-test")).await;
            assert_eq!(
                engines,
                [EngineVersion {
                    name: "oMLX".into(),
                    version: "0.3".into(),
                }]
            );
            let requests = server.await.unwrap();
            assert!(requests[0].starts_with("GET /props HTTP/1.1\r\n"));
            assert!(
                requests
                    .iter()
                    .all(|head| head.contains("Authorization: Bearer sk-test\r\n"))
            );
            // Nothing listening: no version, and no wait beyond the timeout.
            drop(engines);
            let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let gone = closed.local_addr().unwrap().to_string();
            drop(closed);
            assert!(engine_versions(&gone, None).await.is_empty());
        });
    }
}
