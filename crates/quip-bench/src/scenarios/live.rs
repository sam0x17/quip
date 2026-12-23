//! `quip-perf live`: backend time against harness time with a real engine
//! (performance design 4.5, 4.12 and 4.13).
//!
//! A live run puts the recording proxy between an isolated daemon and an
//! engine that already listens on loopback, and never starts, stops or
//! reconfigures that engine. It
//!
//! 1. starts a daemon on a copy of `tail` against the proxy, reads the
//!    chat's effective context ceiling from `GetChatModels`, and counts
//!    `tail`'s context as the daemon does: it starts a turn while the proxy
//!    refuses completions, so the daemon counts its first request, with the
//!    engine's tokenizer or else its own byte estimate, and sends no model
//!    request ([`first_count`]). That count is the number the daemon
//!    compares with the compaction trigger, and over `tail`'s nominal tokens
//!    it gives the daemon's density ([`Density`]);
//! 2. sizes `active@N` to 0.9 of the ceiling, kept 2% below that ceiling's
//!    compaction trigger with the fixed costs counted, as the build-time
//!    admission check requires, and at the daemon's density at least
//!    [`turn_reserve`] below the trigger, room for each turn's prompt and
//!    longest answer ([`live_tokens`]); on Linux, also within a quarter of
//!    the available memory. It builds that fixture and counts its context
//!    the same way; a count that leaves less than the reserve is sized
//!    again, smaller, at the fixture's own density. A ceiling or density
//!    that holds no `active@N` runs the turns in a new chat with no history
//!    instead, so nothing larger than the ceiling runs;
//! 3. starts a traced daemon on a copy of that fixture, asks the engine's
//!    read-only status endpoints for its version, and runs one warm-up turn
//!    and the measured turns, each of one short prompt and each until it
//!    ends, blocks or pauses;
//! 4. stops the daemon and divides each turn's wall time with the daemon's
//!    spans and the proxy's timestamps, as the traced pass does with the
//!    fake backend's (`scenarios::timing`). `check.live` counts any
//!    compaction, any turn the daemon did not count, and any turn whose
//!    count fell below the turn's before it ([`context_problems`]), since
//!    each means the turns did not run on the fixture's context.
//!
//! A measured turn whose first model request took more than [`COLD_FACTOR`]
//! times the measured turns' median time to first delta is a cold load (the
//! engine can unload an idle model): it is left out and counted. Nothing in
//! a live report is gated or compared with a baseline. `--fake-engine` puts
//! the harness's fake backend behind the proxy in place of an engine, so
//! tests and CI run the mode with no model.

use super::{
    Auth, Bench, BenchOptions, Engine, Measured, Outcome, Recorder, Stamp, Upstream,
    bench::{deadline, passed},
    check_measurement, file_label,
    timing::{self, Clock},
};
use crate::{
    Error,
    fake_backend::{BackendConfig, FakeBackend, Response},
    fixtures::{Fixture, FixtureCache, admission},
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
    BranchId, ChatModelState, ClientAction, Command, CommandRequest, CommandResult, Message,
    NodeId, Role, Run, RunId, RunState, ServerResult, SessionId,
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
/// Room kept below the compaction trigger for each turn's prompt and its
/// framing, in tokens: more than [`PROMPT`] takes in any tokenizer.
pub const PROMPT_RESERVE_TOKENS: u64 = 64;
/// How many sizes of `active@N` a run builds and counts before it gives up
/// and runs in a new chat.
const SIZING_ATTEMPTS: usize = 3;
/// How often a count waits for its daemon.
const COUNT_POLL: Duration = Duration::from_millis(20);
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

/// How densely the daemon counts the synthetic mix: `counted` of its
/// tokens for `nominal` nominal ones, from its count of a context whose
/// nominal tokens are known. The nominal side is the fixture's nominal
/// active tokens, its fixed costs as the admission check estimates them and
/// the prompt's nominal tokens ([`context_nominal_tokens`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Density {
    pub counted: u64,
    pub nominal: u64,
}

impl Density {
    /// One counted token per nominal token, as the fake tokenizer counts.
    pub const NOMINAL: Self = Self {
        counted: 1,
        nominal: 1,
    };

    /// Counted tokens per nominal token.
    pub fn ratio(self) -> f64 {
        self.counted as f64 / self.nominal.max(1) as f64
    }

    /// The most nominal tokens the daemon counts as at most `counted`. A
    /// density below one is taken as one, since the admission check holds
    /// the nominal tokens to the trigger in any case.
    pub fn nominal_within(self, counted: u64) -> u64 {
        if self.counted <= self.nominal {
            return counted;
        }
        let nominal = u128::from(counted) * u128::from(self.nominal) / u128::from(self.counted);
        u64::try_from(nominal).unwrap_or(u64::MAX)
    }
}

/// The automatic compaction trigger of a `ceiling`-token context, which the
/// daemon compares its count of each request's context with.
pub fn trigger_tokens(ceiling: u64) -> Result<u64, String> {
    CompactionPolicy::for_capacity(ceiling, admission::OUTPUT_TOKENS)
        .map(|policy| policy.trigger_tokens())
        .map_err(|error| format!("a {ceiling}-token ceiling makes no compaction policy: {error}"))
}

/// The room a run keeps below the compaction trigger, beyond the context
/// the daemon counted before the warm-up, for its `turns` measured turns:
/// each adds the answer before it, up to `output_tokens`, and its own
/// prompt, and the warm-up's prompt is counted with the context.
pub fn turn_reserve(turns: usize, output_tokens: u32) -> u64 {
    let turns = turns as u64;
    turns
        .saturating_mul(u64::from(output_tokens))
        .saturating_add((turns + 1).saturating_mul(PROMPT_RESERVE_TOKENS))
}

/// The nominal tokens of a fixture's warm-up context: its target's nominal
/// active tokens and fixed costs from the admission check, and the prompt.
pub fn context_nominal_tokens(admission: &admission::Admission) -> u64 {
    admission.nominal_tokens + admission.fixed_tokens + crate::synth::nominal_tokens(PROMPT)
}

/// The `N` of the `active@N` a live run measures at a `ceiling`-token
/// context: [`CEILING_SHARE_PERCENT`] of the ceiling, at most what the
/// build-time admission check accepts ([`admission::MARGIN_PERCENT`]% below
/// the ceiling's compaction trigger with `fixed_tokens`, the system prompt
/// and tool schemas, counted), and at most what the daemon, counting at
/// `density`, counts as `reserve` tokens below the trigger ([`turn_reserve`]),
/// each less [`GENERATOR_SLACK_PERCENT`]%, and within a quarter of
/// `available_memory` when that is given. Rounded down to a multiple of
/// 1,000. A ceiling that cannot hold the smallest `active@N` is refused with
/// the reason.
pub fn live_tokens(
    ceiling: u64,
    fixed_tokens: u64,
    available_memory: Option<u64>,
    reserve: u64,
    density: Density,
) -> Result<u64, String> {
    let trigger = trigger_tokens(ceiling)?;
    let limit = trigger - trigger * admission::MARGIN_PERCENT / 100;
    let counted = density.nominal_within(trigger.saturating_sub(reserve));
    let room = limit.min(counted).saturating_sub(fixed_tokens);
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
        let mut kept = String::new();
        if density != Density::NOMINAL {
            kept.push_str(&format!(
                ", {:.3} counted tokens per nominal token",
                density.ratio()
            ));
        }
        if reserve > 0 {
            kept.push_str(&format!(" and {reserve} tokens kept for the turns"));
        }
        return Err(format!(
            "a {ceiling}-token ceiling{memory} leaves room for {tokens} tokens of history \
             below its {trigger}-token compaction trigger with {fixed_tokens} fixed tokens{kept}, \
             less than the smallest active@N ({})",
            Profile::MIN_ACTIVE
        ));
    }
    Ok(tokens)
}

/// Where the daemon's count of a context came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountSource {
    /// The engine's tokenizer, through the proxy: real tokens.
    Tokenizer,
    /// The daemon's own conservative estimate (9 tokens for every 8 bytes),
    /// which it uses when it has no tokenizer.
    Estimate,
}

impl CountSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CountSource::Tokenizer => "tokenizer",
            CountSource::Estimate => "estimate",
        }
    }
}

/// The daemon's count of the context of a run's first model request: the
/// number it compared with the compaction trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextCount {
    pub tokens: u64,
    pub source: CountSource,
}

/// The daemon's count of the context of the first model request in `run`,
/// the spans of one run: the first `prepare_request` span's estimate, or,
/// with a `tokenizer`, the count of the first `count_tokens` span after it
/// (`quip_agent::perf::Kind`). A count before that request counts only the
/// system prompt and tool schemas, which the daemon does where their
/// estimate is large or leaves no room for a summary. `None` when the span
/// is missing or did not complete.
pub fn first_count(run: &[&Span], tokenizer: bool) -> Option<ContextCount> {
    let first = |kind: Kind, after: u64| {
        run.iter()
            .filter(|span| span.name == kind.name() && span.seq > after)
            .min_by_key(|span| span.seq)
    };
    let prepared = first(Kind::PrepareRequest, 0)?;
    let (span, source) = if tokenizer {
        (
            first(Kind::CountTokens, prepared.seq)?,
            CountSource::Tokenizer,
        )
    } else {
        (prepared, CountSource::Estimate)
    };
    (!span.incomplete && span.items > 0).then_some(ContextCount {
        tokens: span.items,
        source,
    })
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
    /// The daemon's count of the turn's context ([`first_count`]).
    pub input: Option<ContextCount>,
    pub breakdown: timing::Breakdown,
}

/// The turns in `spans`, one per root `run` span in start order, with the
/// proxy's `records` placed on the trace clock by `clock`. `tokenizer` says
/// whether the daemon counts with a tokenizer.
pub fn turns(
    spans: &[&Span],
    records: &[ProxyRecord],
    clock: Clock,
    tokenizer: bool,
) -> Vec<LiveTurn> {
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
                input: first_count(&run, tokenizer),
                breakdown,
            }
        })
        .collect()
}

/// "the warm-up turn" or "turn N".
fn turn_name(index: usize) -> String {
    if index == 0 {
        "the warm-up turn".into()
    } else {
        format!("turn {index}")
    }
}

/// Problems with the context the turns ran on: a compaction anywhere in the
/// daemon's `spans`, a turn the daemon did not count, and a turn whose
/// count fell below the turn's before it, which only a lost context
/// explains. Each would leave the measured turns on a chat other than the
/// fixture the report names.
pub fn context_problems(turns: &[LiveTurn], spans: &[&Span]) -> Vec<String> {
    let mut problems = Vec::new();
    let compactions = spans
        .iter()
        .filter(|span| span.name == Kind::Compaction.name())
        .count();
    if compactions > 0 {
        problems.push(format!(
            "the daemon compacted the chat {compactions} time(s), so the turns after it ran \
             on a shorter context than the fixture's"
        ));
    }
    let mut previous: Option<(usize, u64)> = None;
    for (index, turn) in turns.iter().enumerate() {
        let Some(count) = turn.input else {
            problems.push(format!("{} has no count of its context", turn_name(index)));
            continue;
        };
        if let Some((before, tokens)) = previous
            && count.tokens < tokens
        {
            problems.push(format!(
                "{}'s context counted {} tokens, fewer than the {tokens} of {}",
                turn_name(index),
                count.tokens,
                turn_name(before)
            ));
        }
        previous = Some((index, count.tokens));
    }
    problems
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
    let directory = super::reserve_run(&options.out, &report.id)?;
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

    // The chat's effective ceiling, and the daemon's count of `tail`'s
    // context, from a daemon on a copy of `tail`.
    eprintln!("quip-perf: live: reading the context ceiling");
    top_up();
    let counting = Counting {
        proxy: &proxy,
        options: &bench_options,
        tokenizer: tokenizer.is_some(),
        timeout: options.turn_timeout,
        recorder: &recorder,
        directory: &directory,
    };
    let reserve = turn_reserve(options.turns, options.output_tokens);
    let available = match platform {
        Platform::Linux => hostinfo::available_memory(),
        _ => None,
    };
    let mut count_traces = Vec::new();
    let probed = probe(&cache, &counting, reserve, available, &mut count_traces)?;
    let ceiling = probed.state.context_limit;
    let fixed_tokens = probed.fixed_tokens;
    let sized = match probed.tail {
        Some(tail) => size(
            &cache,
            options.seed,
            &counting,
            Sizing {
                ceiling,
                fixed_tokens,
                available,
                reserve,
            },
            tail,
            &mut count_traces,
        )?,
        None => Err(probed.unfit.unwrap_or_default()),
    };
    let (profile, fixture, context) = match sized {
        Ok(sized) => {
            let density = Density {
                counted: sized.count.tokens,
                nominal: sized.nominal,
            };
            let trigger = trigger_tokens(ceiling).map_err(Error::Fixture)?;
            notes.push(match sized.count.source {
                CountSource::Tokenizer => format!(
                    "Live: before the warm-up the daemon's tokenizer counted the measured \
                     context at {} tokens, {:.3} times its {} nominal tokens; active@N was \
                     sized from the daemon's counts so that this count stays {reserve} \
                     tokens, room for every turn's prompt and longest answer, below the \
                     {trigger}-token compaction trigger.",
                    sized.count.tokens,
                    density.ratio(),
                    sized.nominal
                ),
                CountSource::Estimate => format!(
                    "Live: the daemon has no tokenizer, so it compares its own estimate, 9 \
                     tokens for every 8 bytes ({} for this context, {:.3} times its {} \
                     nominal tokens), with the {trigger}-token compaction trigger, and \
                     active@N was sized to that estimate. The report holds no real token \
                     counts; pass --upstream-tokenizer for them.",
                    sized.count.tokens,
                    density.ratio(),
                    sized.nominal
                ),
            });
            (
                Profile::Active(sized.tokens),
                sized.fixture,
                Some((sized.count, sized.nominal)),
            )
        }
        Err(reason) => {
            notes.push(format!(
                "Live: {reason}, so the turns ran in a new chat with no history."
            ));
            (
                Profile::Tail,
                cache.fixture_at(Profile::Tail, options.seed, MODEL_CONTEXT_TOKENS)?,
                None,
            )
        }
    };
    let state = probed.state;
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
    let traces = trace_directory(&directory, &label)?;
    bench_options.trace = Some(traces.clone());
    top_up();
    // The counts' exchanges, and the completions refused while they ran,
    // are not the turns'.
    let measured_from = Instant::now();
    let mut bench = Bench::start_on(fixture, profile, &bench_options, true)?;
    report
        .environment
        .fixtures
        .push((&bench.fixture.manifest).into());
    let session = match profile {
        Profile::Active(_) => current_chat(&bench)?,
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
        let name = turn_name(turn);
        eprintln!("quip-perf: live: {name}");
        top_up();
        let run = match start_turn(&bench, session) {
            Ok(run) => run,
            Err(error) => {
                problems.push(format!("{name} did not start: {error}"));
                break;
            }
        };
        let ended = wait_settled(&bench, run, options.turn_timeout)?;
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
                // Blocked, paused, interrupted or still running at the
                // timeout: the chat cannot take another turn as it is.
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
    let records: Vec<ProxyRecord> = proxy
        .records()
        .into_iter()
        .filter(|record| record.received >= measured_from)
        .collect();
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
    for directory in &count_traces {
        for file in trace_read::read_directory(directory)? {
            trace_problems.extend(file.leaks(&private)?);
        }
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
    let turns = turns(&spans, &records, clock, tokenizer.is_some());
    if refused.is_none() && turns.len() != states.len() {
        problems.push(format!(
            "the daemon traced {} runs for {} turns",
            turns.len(),
            states.len()
        ));
    }
    problems.extend(context_problems(&turns, &spans));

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
    let input_tokens: Vec<f64> = turns
        .iter()
        .filter_map(|turn| turn.input)
        .map(|count| count.tokens as f64)
        .collect();
    if !input_tokens.is_empty() {
        report.results.push(Measurement::from_samples(
            "live.input_tokens",
            "tokens",
            &input_tokens,
            None,
        ));
    }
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
        count_source: context.map(|(count, _)| count.source.as_str().to_owned()),
        nominal_tokens: context.map(|(_, nominal)| nominal),
        counted_tokens: context.map(|(count, _)| count.tokens),
        count_ratio: context.map(|(count, nominal)| {
            report::tidy(
                Density {
                    counted: count.tokens,
                    nominal,
                }
                .ratio(),
            )
        }),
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
                "input_tokens": turn.input.map(|count| count.tokens),
                "input_source": turn.input.map(|count| count.source.as_str()),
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

/// What counting a fixture's context takes: the proxy, which refuses
/// completions while a count runs; the daemon's flags; whether the daemon
/// counts with a tokenizer; how long a count may take; and the run's
/// recorder and directory, for the counting daemons' logs and traces.
struct Counting<'a> {
    proxy: &'a RecordingProxy,
    options: &'a BenchOptions,
    tokenizer: bool,
    timeout: Duration,
    recorder: &'a Recorder,
    directory: &'a Path,
}

/// What sizes `active@N` besides the daemon's density: see [`live_tokens`].
#[derive(Clone, Copy, Debug)]
struct Sizing {
    ceiling: u64,
    fixed_tokens: u64,
    available: Option<u64>,
    reserve: u64,
}

/// What the daemon on a copy of `tail` found.
struct Probed {
    state: ChatModelState,
    fixed_tokens: u64,
    /// The daemon's count of `tail`'s warm-up context and that context's
    /// nominal tokens, when the ceiling holds an `active@N` at all.
    tail: Option<(ContextCount, u64)>,
    /// Why the ceiling holds no `active@N`, when it does not.
    unfit: Option<String>,
}

/// Starts a daemon on a copy of `tail`, reads the chat's effective ceiling
/// from `GetChatModels` and, when the ceiling holds an `active@N` at one
/// counted token per nominal token, counts `tail`'s context
/// ([`count_context`]), whose nominal tokens the admission check knows.
fn probe(
    cache: &FixtureCache,
    counting: &Counting,
    reserve: u64,
    available: Option<u64>,
    count_traces: &mut Vec<PathBuf>,
) -> Result<Probed, Error> {
    let traces = trace_directory(counting.directory, "count-tail")?;
    count_traces.push(traces.clone());
    let options = BenchOptions {
        trace: Some(traces.clone()),
        ..counting.options.clone()
    };
    let mut bench = Bench::start(cache, Profile::Tail, &options, true)?;
    let probed = probe_on(&mut bench, &traces, counting, reserve, available);
    bench.stop();
    keep_log(
        counting.recorder,
        &counting.directory.join("logs"),
        "probe-daemon.txt",
        &bench.daemon_log_tail(),
    )?;
    probed
}

fn probe_on(
    bench: &mut Bench,
    traces: &Path,
    counting: &Counting,
    reserve: u64,
    available: Option<u64>,
) -> Result<Probed, Error> {
    let state = match bench.request(ClientAction::GetChatModels {
        session_id: bench.target,
    })? {
        ServerResult::ChatModels(state) => state,
        other => return Err(Error::Fixture(format!("GetChatModels answered {other:?}"))),
    };
    if state.context_limit == 0 {
        return Err(Error::Fixture(
            "the daemon reported no context ceiling".into(),
        ));
    }
    let admission = bench.fixture.manifest.admission.clone();
    let fixed_tokens = admission
        .as_ref()
        .map_or(0, |admission| admission.fixed_tokens);
    let fits = live_tokens(
        state.context_limit,
        fixed_tokens,
        available,
        reserve,
        Density::NOMINAL,
    );
    let (tail, unfit) = match (fits, admission) {
        (Err(reason), _) => (None, Some(reason)),
        (Ok(_), None) => {
            return Err(Error::Fixture(
                "tail's fixture has no admission check to give its nominal tokens".into(),
            ));
        }
        (Ok(_), Some(admission)) => {
            eprintln!("quip-perf: live: counting tail's context");
            let count = count_context(bench, traces, counting)?;
            (Some((count, context_nominal_tokens(&admission))), None)
        }
    };
    Ok(Probed {
        state,
        fixed_tokens,
        tail,
        unfit,
    })
}

/// A fixture sized and counted for the measured turns.
struct Sized {
    tokens: u64,
    fixture: Fixture,
    /// The daemon's count of its warm-up context, and that context's
    /// nominal tokens.
    count: ContextCount,
    nominal: u64,
}

/// Sizes `active@N` at the density of the daemon's count of `tail`, builds
/// it and counts its context. A fixture whose count leaves less than the
/// reserve below the compaction trigger is sized again, smaller, at its own
/// density, up to [`SIZING_ATTEMPTS`] sizes in all. `Err` holds why no
/// `active@N` fits, and the turns then run in a new chat.
fn size(
    cache: &FixtureCache,
    seed: u64,
    counting: &Counting,
    sizing: Sizing,
    tail: (ContextCount, u64),
    count_traces: &mut Vec<PathBuf>,
) -> Result<Result<Sized, String>, Error> {
    let trigger = trigger_tokens(sizing.ceiling).map_err(Error::Fixture)?;
    let mut density = Density {
        counted: tail.0.tokens,
        nominal: tail.1,
    };
    let mut previous: Option<(u64, u64)> = None;
    for _ in 0..SIZING_ATTEMPTS {
        let tokens = match live_tokens(
            sizing.ceiling,
            sizing.fixed_tokens,
            sizing.available,
            sizing.reserve,
            density,
        ) {
            Ok(tokens) => tokens,
            Err(reason) => return Ok(Err(reason)),
        };
        let tokens = match previous {
            Some((before, _)) => tokens.min(before.saturating_sub(TOKEN_STEP)),
            None => tokens,
        };
        if tokens < Profile::MIN_ACTIVE {
            break;
        }
        let profile = Profile::Active(tokens);
        let label = file_label(profile);
        eprintln!(
            "quip-perf: live: building {profile} at a {}-token ceiling",
            sizing.ceiling
        );
        let fixture = cache.fixture_at(profile, seed, sizing.ceiling)?;
        let nominal = fixture
            .manifest
            .admission
            .as_ref()
            .map_or(tokens, context_nominal_tokens);
        let traces = trace_directory(counting.directory, &format!("count-{label}"))?;
        count_traces.push(traces.clone());
        eprintln!("quip-perf: live: counting {profile}'s context");
        let options = BenchOptions {
            trace: Some(traces.clone()),
            ..counting.options.clone()
        };
        let mut bench = Bench::start_on(fixture, profile, &options, true)?;
        let counted = count_context(&mut bench, &traces, counting);
        keep_log(
            counting.recorder,
            &counting.directory.join("logs"),
            &format!("count-{label}-daemon.txt"),
            &bench.daemon_log_tail(),
        )?;
        drop(bench);
        let count = counted?;
        if count.tokens.saturating_add(sizing.reserve) <= trigger {
            let fixture = cache.fixture_at(profile, seed, sizing.ceiling)?;
            return Ok(Ok(Sized {
                tokens,
                fixture,
                count,
                nominal,
            }));
        }
        density = Density {
            counted: count.tokens,
            nominal,
        };
        previous = Some((tokens, count.tokens));
    }
    let (tokens, counted) = previous.unwrap_or_default();
    Ok(Err(format!(
        "the daemon counted active@{tokens}'s context at {counted} tokens, less than {} \
         below the {trigger}-token compaction trigger, and no smaller active@N fitted in \
         {SIZING_ATTEMPTS} sizes",
        sizing.reserve
    )))
}

/// Refuses one of the proxy's routes until dropped.
struct Refusal<'a> {
    proxy: &'a RecordingProxy,
    route: usize,
}

impl<'a> Refusal<'a> {
    fn new(proxy: &'a RecordingProxy, route: usize) -> Self {
        proxy.refuse(route, true);
        Self { proxy, route }
    }
}

impl Drop for Refusal<'_> {
    fn drop(&mut self) {
        self.proxy.refuse(self.route, false);
    }
}

/// The daemon's count of the context of a turn on `bench`'s target chat,
/// as it counts before its first model request ([`first_count`]). The proxy
/// refuses completions meanwhile, so no model request reaches the engine:
/// the wait ends at the first refused completion, which follows the count
/// (as a generation or as a compaction's summary), or as soon as the turn
/// stops running, as it does to retry a count that failed. The daemon is
/// stopped before its trace in `traces` is read.
fn count_context(
    bench: &mut Bench,
    traces: &Path,
    counting: &Counting,
) -> Result<ContextCount, Error> {
    let refusal = Refusal::new(counting.proxy, COMPLETION_ROUTE);
    let since = Instant::now();
    let run = start_turn(bench, current_chat(bench)?)?;
    let deadline = deadline(counting.timeout);
    let state = loop {
        let refused = counting.proxy.records().iter().any(|record| {
            record.route == Some(COMPLETION_ROUTE)
                && record.outcome == Exchange::Refused
                && record.received >= since
        });
        let state = bench.run(run)?.state;
        if refused || state != RunState::Running {
            break state;
        }
        if passed(deadline) {
            return Err(Error::Fixture(format!(
                "the daemon did not count {}'s context within {} s",
                bench.profile,
                counting.timeout.as_secs()
            )));
        }
        std::thread::sleep(COUNT_POLL);
    };
    bench.stop();
    drop(refusal);
    let files = trace_read::read_directory(traces)?;
    let spans: Vec<&Span> = files
        .iter()
        .filter(|file| file.role == "daemon")
        .flat_map(|file| file.spans())
        .collect();
    // The daemon ran one turn; its root span may be missing if it had to
    // be killed.
    let first = spans
        .iter()
        .filter(|span| span.run != 0)
        .map(|span| span.run)
        .min();
    let run: Vec<&Span> = spans
        .iter()
        .copied()
        .filter(|span| Some(span.run) == first)
        .collect();
    first_count(&run, counting.tokenizer).ok_or_else(|| {
        let what = if counting.tokenizer {
            "tokenizer count"
        } else {
            "estimate"
        };
        let hint = if counting.tokenizer {
            "; an engine whose tokenizer the daemon cannot use is measured without \
             --upstream-tokenizer"
        } else {
            ""
        };
        Error::Fixture(format!(
            "the daemon recorded no {what} of {}'s context (its turn was {state:?}); see \
             {}{hint}",
            bench.profile,
            counting.directory.join("logs").display()
        ))
    })
}

/// `<directory>/trace/<name>`, private and canonical, for one daemon's
/// trace.
fn trace_directory(directory: &Path, name: &str) -> Result<PathBuf, Error> {
    let traces = directory.join("trace").join(name);
    crate::daemon::private_directory(&traces)?;
    Ok(fs::canonicalize(&traces)?)
}

/// Whether a run in `state` is still working: running, or waiting out a
/// model retry.
fn active(state: RunState) -> bool {
    matches!(state, RunState::Running | RunState::Waiting)
}

/// Waits up to `timeout` until the run stops working, as it completes, is
/// cancelled, blocks, pauses or is interrupted, and returns it as last
/// seen.
fn wait_settled(bench: &Bench, run_id: RunId, timeout: Duration) -> Result<Run, Error> {
    let deadline = deadline(timeout);
    loop {
        let run = bench.run(run_id)?;
        if !active(run.state) || passed(deadline) {
            return Ok(run);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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

/// Treat a synthetic history as a current installation. Otherwise the
/// one-time upgrade notice is charged during sizing and warm-up, but
/// disappears on turn one and looks like lost context. Apply the receipt
/// to each disposable daemon copy, including those from existing caches.
fn current_chat(bench: &Bench) -> Result<SessionId, Error> {
    let session = bench.session(bench.target)?;
    let branch = match bench.request(ClientAction::GetBranch {
        branch_id: session.active_branch,
    })? {
        ServerResult::Branch(branch) => branch,
        other => return Err(Error::Fixture(format!("GetBranch answered {other:?}"))),
    };
    let receipt = quip_types::SystemPatch {
        sections: vec![(quip_types::HANDOFF_UPDATE_RECEIPT.into(), Some("".into()))],
        ..Default::default()
    };
    let cmd = Command::AppendNode {
        session_id: bench.target,
        branch_id: branch.id,
        expected_revision: branch.context_revision,
        id: NodeId::new(),
        payload: quip_types::NodePayload::SystemPatch(receipt),
        lease: None,
        consume_mail: None,
    };
    match bench.request(ClientAction::Execute(Box::new(CommandRequest::new(cmd))))? {
        ServerResult::Command(r) if matches!(r.result, CommandResult::Node { .. }) => {
            Ok(bench.target)
        }
        other => Err(Error::Fixture(format!("AppendNode answered {other:?}"))),
    }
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
            tools: None,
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
            from_queue: None,
            supersede: None,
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
        assert_eq!(
            live_tokens(1_048_576, 5_000, None, 0, Density::NOMINAL).unwrap(),
            943_000
        );
        // 128K: the trigger (65,536 reserved) binds before 90%.
        let policy = CompactionPolicy::for_capacity(131_072, admission::OUTPUT_TOKENS).unwrap();
        let trigger = policy.trigger_tokens();
        assert_eq!(trigger, 98_304);
        let limit = trigger - trigger * 2 / 100;
        let tokens = live_tokens(131_072, 5_000, None, 0, Density::NOMINAL).unwrap();
        assert_eq!(tokens, (limit - 5_000) * 99 / 100 / 1_000 * 1_000);
        assert!(tokens + 5_000 <= limit && tokens < 131_072 * 9 / 10);
        // Linux's default 32,768 holds no active@N: the tail alone is larger.
        let error = live_tokens(32_768, 5_000, None, 0, Density::NOMINAL).unwrap_err();
        assert!(error.contains("smallest active@N (32000)"), "{error}");
        assert!(error.contains("24576-token compaction trigger"), "{error}");
        // A quarter of the available memory at 1 KiB per token bounds it.
        assert_eq!(
            live_tokens(1_048_576, 5_000, Some(400 << 20), 0, Density::NOMINAL).unwrap(),
            102_000
        );
        let error = live_tokens(1_048_576, 5_000, Some(64 << 20), 0, Density::NOMINAL).unwrap_err();
        assert!(error.contains("64 MiB of available memory"), "{error}");
        assert!(live_tokens(1, 0, None, 0, Density::NOMINAL).is_err());
    }

    #[test]
    fn active_n_leaves_the_turns_room_below_the_trigger_at_the_daemons_density() {
        // One measured turn of up to 1,024 tokens, and two prompts.
        assert_eq!(turn_reserve(1, 1_024), 1_152);
        assert_eq!(turn_reserve(3, 1_024), 3 * 1_024 + 4 * 64);
        assert_eq!(turn_reserve(0, 1_024), 64);
        assert_eq!(trigger_tokens(65_536).unwrap(), 49_152);
        // At one counted token per nominal token only the admission limit
        // binds: 2% below the 49,152-token trigger, less the fixed tokens.
        assert_eq!(
            live_tokens(65_536, 2_902, None, 0, Density::NOMINAL).unwrap(),
            44_000
        );
        // A tokenizer counting 10% more leaves less room: the counted
        // context and the reserve stay below the trigger.
        let dense = Density {
            counted: 110,
            nominal: 100,
        };
        let tokens = live_tokens(65_536, 2_902, None, 1_152, dense).unwrap();
        assert_eq!(tokens, 40_000);
        assert!((tokens + 2_902) * 110 / 100 + 1_152 <= 49_152);
        // A density below one is taken as one.
        let sparse = Density {
            counted: 90,
            nominal: 100,
        };
        assert_eq!(sparse.nominal_within(1_000), 1_000);
        assert_eq!(dense.nominal_within(1_100), 1_000);
        assert_eq!(dense.ratio(), 1.1);
        assert_eq!(Density::NOMINAL.ratio(), 1.0);
        assert_eq!(live_tokens(65_536, 2_902, None, 0, sparse).unwrap(), 44_000);
        // Twice as dense, nothing fits, and the reason says why.
        let doubled = Density {
            counted: 2,
            nominal: 1,
        };
        let error = live_tokens(65_536, 2_902, None, 1_152, doubled).unwrap_err();
        assert!(
            error.contains("2.000 counted tokens per nominal token"),
            "{error}"
        );
        assert!(error.contains("1152 tokens kept for the turns"), "{error}");
        assert!(trigger_tokens(1).is_err());
    }

    #[test]
    fn a_runs_first_count_is_the_one_it_compared_with_the_trigger() {
        let counted = |seq: u64, name: &'static str, items: u64| {
            let mut span = span(1, name, seq, Some(1), seq * 1_000, 500);
            span.items = items;
            span
        };
        let spans = [
            counted(5, "count_tokens", 600),
            counted(3, "count_tokens", 500),
            counted(2, "prepare_request", 900),
            counted(4, "prepare_request", 950),
        ];
        let run: Vec<&Span> = spans.iter().collect();
        assert_eq!(
            first_count(&run, true),
            Some(ContextCount {
                tokens: 500,
                source: CountSource::Tokenizer
            })
        );
        assert_eq!(
            first_count(&run, false),
            Some(ContextCount {
                tokens: 900,
                source: CountSource::Estimate
            })
        );
        // A count of the system prompt and tool schemas alone, before the
        // first request, is not the request's.
        let fixed = counted(2, "count_tokens", 300);
        let request = [
            &fixed,
            &counted(3, "prepare_request", 900),
            &counted(4, "count_tokens", 700),
        ];
        assert_eq!(
            first_count(&request, true).map(|count| count.tokens),
            Some(700)
        );
        // A failed count, or none, gives no count.
        let mut failed = counted(3, "count_tokens", 500);
        failed.incomplete = true;
        assert_eq!(first_count(&[&spans[2], &failed, &spans[0]], true), None);
        assert_eq!(
            first_count(&[&spans[2], &counted(3, "count_tokens", 0)], true),
            None
        );
        assert_eq!(first_count(&[&spans[2]], true), None);
        assert_eq!(first_count(&[&fixed, request[1]], true), None);
        assert_eq!(first_count(&[&spans[0], &spans[1]], true), None);
        assert_eq!(CountSource::Tokenizer.as_str(), "tokenizer");
        assert_eq!(CountSource::Estimate.as_str(), "estimate");
    }

    #[test]
    fn a_compaction_or_a_lost_context_is_a_problem() {
        let turn = |tokens: Option<u64>| LiveTurn {
            input: tokens.map(|tokens| ContextCount {
                tokens,
                source: CountSource::Tokenizer,
            }),
            ..LiveTurn::default()
        };
        let healthy = [turn(Some(40_000)), turn(Some(40_100)), turn(Some(40_100))];
        let run = span(1, "run", 1, None, 0, 1_000);
        assert!(context_problems(&healthy, &[&run]).is_empty());
        let compaction = span(1, "compaction", 4, Some(1), 100, 800);
        let lost = [
            turn(Some(40_000)),
            turn(Some(40_100)),
            turn(Some(4_100)),
            turn(None),
        ];
        assert_eq!(
            context_problems(&lost, &[&run, &compaction]),
            [
                "the daemon compacted the chat 1 time(s), so the turns after it ran on a \
                 shorter context than the fixture's",
                "turn 2's context counted 4100 tokens, fewer than the 40100 of turn 1",
                "turn 3 has no count of its context",
            ]
        );
        // A compaction alone is a problem, whatever the counts.
        assert_eq!(context_problems(&healthy, &[&compaction]).len(), 1);
        assert_eq!(
            context_problems(&[turn(None)], &[]),
            ["the warm-up turn has no count of its context"]
        );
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
            Span {
                items: 4_000 + run,
                ..span(run, "prepare_request", 4, Some(1), start + 6_000, 4_000)
            },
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
        let turns = turns(&spans, &records, clock, false);
        assert_eq!(turns.len(), 2);
        let turn = &turns[1];
        assert_eq!(turn.run, 2);
        assert_eq!(turn.wall_ms, 100.0);
        assert_eq!(turn.time_to_first_delta_ms, Some(20.0));
        assert_eq!(turn.request_ms, [79.0]);
        assert_eq!(turn.engine_timings.len(), 1);
        // Without a tokenizer the daemon's count is its estimate.
        assert_eq!(
            turn.input,
            Some(ContextCount {
                tokens: 4_002,
                source: CountSource::Estimate
            })
        );
        assert_eq!(super::turns(&spans, &records, clock, true)[1].input, None);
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
        let turns = super::turns(&[&lone], &[], clock, false);
        assert_eq!(turns[0].input, None);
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
