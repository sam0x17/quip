//! Spans of the executor's work for the opt-in performance trace
//! (performance design 4.10 and 4.11). This module is unstable and exists
//! for the daemon's trace and the performance harness only.
//!
//! The runtime installs one process-wide [`SpanSink`] when the daemon starts
//! with `QUIP_PERF_TRACE`. Without a sink every hook costs a [`OnceLock`]
//! load and a branch, and nothing allocates.
//!
//! [`run`] makes a future one run's work: a root span covers it, and every
//! span started within it carries the run's number, its own number in start
//! order and the number of the innermost span that was open when it began.
//! Work moved to another task keeps its run through a [`Handoff`]. A span is
//! recorded when it ends. It is incomplete when its work did not succeed:
//! the work returned an error, was cancelled, or was dropped before it
//! finished, as when the executor returns early from a failure. Spans carry
//! kinds, times, counts and sizes, never content, names or IDs.
//!
//! The wrappers that await work ([`timed`], [`timed_with`], [`run`],
//! [`Handoff::scope`], [`Timer::send`] and [`Timer::poll`]) take a closure that starts the work and await the future
//! it returns in place. A wrapper that took the future itself would hold it
//! twice, once as its argument and once as the future it awaits, and every
//! task future around it would grow by that much whether or not a sink is
//! installed.

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Receives each span as it ends.
pub trait SpanSink: Send + Sync {
    /// Called once per span, from the task that ended it. It must return at
    /// once: no I/O, waiting or blocking lock.
    fn record(&self, span: &Span);
}

static SINK: OnceLock<Arc<dyn SpanSink>> = OnceLock::new();
static RUNS: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    static CONTEXT: Context;
}

/// Installs the process's sink. Only the first call installs one; it
/// returns whether this call did.
pub fn install(sink: Arc<dyn SpanSink>) -> bool {
    SINK.set(sink).is_ok()
}

/// Whether a sink is installed, so spans are recorded.
pub fn installed() -> bool {
    SINK.get().is_some()
}

#[inline]
fn sink() -> Option<&'static dyn SpanSink> {
    SINK.get().map(Arc::as_ref)
}

/// What a span measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// One execution of a run, from its start to its outcome. Every other
    /// span of the run is inside it.
    Run,
    /// Reading the branch and projecting its context. `items` counts the
    /// projected messages.
    LoadContext,
    /// Charging the context's fixed prompt and images.
    ContextCosts,
    /// Building the model request from the projection. `items` is the
    /// request's token estimate from its route's estimator (the conservative
    /// local one on a local route), which the executor compares with the
    /// compaction trigger when it does not count the request.
    PrepareRequest,
    /// A count of a request, by the local tokenizer or, for a Claude model
    /// without a usage anchor, by a Claude endpoint that counts; or the
    /// local tokenizer's count of the system prompt and tool schemas alone,
    /// where their estimate is large, leaves no room for a summary or plans
    /// a compaction, and no earlier count of them is kept. `items` is the
    /// count when it succeeded.
    CountTokens,
    /// Waiting for the model: the engine route, the inference gate, the
    /// admission permit and the dispatch check.
    Admission,
    /// A model request, from its start to the end of its stream. It records
    /// when the stream opened and when its first event arrived; `items`
    /// counts events and `bytes` their text, reasoning and argument bytes.
    /// Three sums lie inside it: [`RequestSend`](Kind::RequestSend),
    /// [`StreamCpu`](Kind::StreamCpu) and [`Preview`](Kind::Preview). Each
    /// begins with its request and lasts its total, so it is a sum, not an
    /// interval, and `items` counts its parts.
    Generate,
    /// Inside a [`Generate`](Kind::Generate) span: the executor's own time
    /// in the polls of its open stream, reading, decoding and assembling its
    /// events. `items` counts the polls.
    StreamCpu,
    /// Inside a [`Generate`](Kind::Generate) span: the executor's own time
    /// in the polls that start its request, serializing and writing it, up
    /// to the stream's opening. `items` counts the polls.
    RequestSend,
    /// Inside a [`Generate`](Kind::Generate) span: the executor's time
    /// updating and publishing the turn's preview from the stream's events.
    /// `items` counts the updates.
    Preview,
    /// A model retry's backoff.
    RetryWait,
    /// An in-turn compaction, its summary request included.
    Compaction,
    /// One journal write of the run: an appended node, a tool's preparation,
    /// start or settlement, a run state, a retry record, or an input boundary.
    Commit,
    /// A tool's preparation, its dispatch check and its start, up to its
    /// dispatch. A wait for settings that cannot be read lies outside it,
    /// as a model request's does: the span ends when the wait begins, and
    /// another begins after it. A call that settles without starting
    /// (refused, or settled already) and a turn that pauses or blocks
    /// before the start end the span incomplete; a refused call's
    /// settlement is inside it.
    ToolDispatch,
    /// A tool's execution.
    ToolExecute,
    /// Recording a tool's outcome.
    ToolSettle,
    /// A branch summary, outside any run: the runtime's root span.
    BranchSummary,
}

impl Kind {
    pub const ALL: [Kind; 17] = [
        Kind::Run,
        Kind::LoadContext,
        Kind::ContextCosts,
        Kind::PrepareRequest,
        Kind::CountTokens,
        Kind::Admission,
        Kind::Generate,
        Kind::StreamCpu,
        Kind::RequestSend,
        Kind::Preview,
        Kind::RetryWait,
        Kind::Compaction,
        Kind::Commit,
        Kind::ToolDispatch,
        Kind::ToolExecute,
        Kind::ToolSettle,
        Kind::BranchSummary,
    ];

    /// The kind's name in a trace.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Run => "run",
            Kind::LoadContext => "load_context",
            Kind::ContextCosts => "context_costs",
            Kind::PrepareRequest => "prepare_request",
            Kind::CountTokens => "count_tokens",
            Kind::Admission => "admission",
            Kind::Generate => "generate",
            Kind::StreamCpu => "stream_cpu",
            Kind::RequestSend => "request_send",
            Kind::Preview => "preview",
            Kind::RetryWait => "retry_wait",
            Kind::Compaction => "compaction",
            Kind::Commit => "commit",
            Kind::ToolDispatch => "tool_dispatch",
            Kind::ToolExecute => "tool_execute",
            Kind::ToolSettle => "tool_settle",
            Kind::BranchSummary => "branch_summary",
        }
    }

    /// The kind named `name`.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// One measured piece of work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub kind: Kind,
    /// The run's number in this process, counting from 1; 0 outside a run.
    pub run: u64,
    /// The span's number in its run, in start order: the root is 1. 0
    /// outside a run.
    pub seq: u64,
    /// The innermost span of the run that was open when this one began.
    pub parent: Option<u64>,
    pub start: Instant,
    pub end: Instant,
    /// The span's work did not succeed: it returned an error, was
    /// cancelled, or was dropped before it finished.
    pub incomplete: bool,
    /// A count, per [`Kind`].
    pub items: u64,
    /// A size in bytes, per [`Kind`].
    pub bytes: u64,
    /// A model request's stream opened (its response headers arrived).
    pub opened: Option<Instant>,
    /// A model request's first event arrived.
    pub first_event: Option<Instant>,
}

impl Span {
    pub fn duration(&self) -> Duration {
        self.end.saturating_duration_since(self.start)
    }
}

/// The run a task works for.
struct Context {
    run: u64,
    next: Arc<AtomicU64>,
    /// The innermost open span of this task; 0 for none.
    open: AtomicU64,
}

/// Starts a span of `kind` in the current run. It ends when the timer is
/// finished, or, incomplete, when it is dropped.
pub fn span(kind: Kind) -> Timer {
    Timer(sink().map(|sink| Open::new(sink, kind)))
}

/// Runs `work` as a span of `kind`, which is complete when `work` returns.
pub fn time<T>(kind: Kind, work: impl FnOnce() -> T) -> T {
    let timer = span(kind);
    let output = work();
    timer.finish();
    output
}

/// Awaits the work `start` begins as a span of `kind`. The span is
/// incomplete when the work returns an error or is dropped before it
/// returns.
pub async fn timed<F, T, E>(kind: Kind, start: impl FnOnce() -> F) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let timer = span(kind);
    let output = start().await;
    timer.end(output.is_ok());
    output
}

/// [`timed`], whose span counts what `items` reads from the work's output
/// when the work succeeds, such as the tokens a tokenizer counted.
pub async fn timed_with<F, T, E>(
    kind: Kind,
    start: impl FnOnce() -> F,
    items: impl FnOnce(&T) -> u64,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let mut timer = span(kind);
    let output = start().await;
    if let (Some(open), Ok(value)) = (&mut timer.0, &output) {
        open.span.items = items(value);
    }
    timer.end(output.is_ok());
    output
}

/// Awaits the work `start` begins as a new run, under a root span of `kind`:
/// `Run` for an execution, `BranchSummary` or `Compaction` for the runtime's
/// summaries. The root is incomplete as a [`timed`] span is.
pub async fn run<F, T, E>(kind: Kind, start: impl FnOnce() -> F) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    if sink().is_none() {
        return start().await;
    }
    let context = Context {
        run: RUNS.fetch_add(1, Ordering::Relaxed) + 1,
        next: Arc::new(AtomicU64::new(0)),
        open: AtomicU64::new(0),
    };
    CONTEXT.scope(context, timed(kind, start)).await
}

/// The current task's run and open span, carried to work on another task so
/// that its spans stay in the run, inside the span that was open here.
#[derive(Clone, Debug, Default)]
pub struct Handoff(Option<(u64, Arc<AtomicU64>, u64)>);

impl Handoff {
    /// The current task's run, if spans are recorded and it has one.
    pub fn current() -> Self {
        if sink().is_none() {
            return Self(None);
        }
        Self(
            CONTEXT
                .try_with(|context| {
                    (
                        context.run,
                        context.next.clone(),
                        context.open.load(Ordering::Relaxed),
                    )
                })
                .ok(),
        )
    }

    /// Awaits the work `start` begins in the carried run.
    pub async fn scope<F: Future>(self, start: impl FnOnce() -> F) -> F::Output {
        match self.0 {
            None => start().await,
            Some((run, next, open)) => {
                let context = Context {
                    run,
                    next,
                    open: AtomicU64::new(open),
                };
                CONTEXT.scope(context, start()).await
            }
        }
    }
}

/// An open span; see [`span`].
#[must_use = "a span ends, incomplete, when its timer is dropped"]
pub struct Timer(Option<Open>);

struct Open {
    sink: &'static dyn SpanSink,
    span: Span,
    /// A request's sums, in [`SUMS`] order, for its children.
    sums: [Option<Busy>; 3],
}

/// The children a request records as sums, in the order they are numbered.
const SUMS: [Kind; 3] = [Kind::RequestSend, Kind::StreamCpu, Kind::Preview];
const SEND: usize = 0;
const STREAM: usize = 1;
const PREVIEW: usize = 2;

/// The executor's time in one part of a request, and how many parts.
#[derive(Clone, Copy, Debug, Default)]
struct Busy {
    time: Duration,
    parts: u64,
}

impl Open {
    fn new(sink: &'static dyn SpanSink, kind: Kind) -> Self {
        let (run, seq, parent) = CONTEXT
            .try_with(|context| {
                let seq = context.next.fetch_add(1, Ordering::Relaxed) + 1;
                let parent = context.open.swap(seq, Ordering::Relaxed);
                (context.run, seq, (parent != 0).then_some(parent))
            })
            .unwrap_or((0, 0, None));
        let start = Instant::now();
        Self {
            sink,
            span: Span {
                kind,
                run,
                seq,
                parent,
                start,
                end: start,
                incomplete: false,
                items: 0,
                bytes: 0,
                opened: None,
                first_event: None,
            },
            sums: [None; 3],
        }
    }

    /// Adds `time` spent on one part to the request's sum `sum`.
    fn add(&mut self, sum: usize, time: Duration) {
        let busy = self.sums[sum].get_or_insert_default();
        busy.time += time;
        busy.parts += 1;
    }

    fn end(mut self, incomplete: bool) {
        self.span.end = Instant::now();
        self.span.incomplete = incomplete;
        let seq = self.span.seq;
        let mut sum_seqs = [0; 3];
        if seq != 0 {
            let _ = CONTEXT.try_with(|context| {
                // Spans of a task end in reverse order of their starts.
                let _ = context.open.compare_exchange(
                    seq,
                    self.span.parent.unwrap_or(0),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                for (sum_seq, _) in sum_seqs
                    .iter_mut()
                    .zip(self.sums)
                    .filter(|(_, sum)| sum.is_some())
                {
                    *sum_seq = context.next.fetch_add(1, Ordering::Relaxed) + 1;
                }
            });
        }
        for ((kind, sum), sum_seq) in SUMS.into_iter().zip(self.sums).zip(sum_seqs) {
            let Some(busy) = sum else {
                continue;
            };
            let start = self.span.start;
            self.sink.record(&Span {
                kind,
                run: self.span.run,
                seq: sum_seq,
                parent: (seq != 0).then_some(seq),
                start,
                end: start + busy.time.min(self.span.duration()),
                incomplete,
                items: busy.parts,
                bytes: 0,
                opened: None,
                first_event: None,
            });
        }
        self.sink.record(&self.span);
    }
}

impl Timer {
    /// Whether the span is recorded.
    pub fn is_recorded(&self) -> bool {
        self.0.is_some()
    }

    /// Sets the span's count.
    pub fn items(&mut self, items: usize) {
        if let Some(open) = &mut self.0 {
            open.span.items = items as u64;
        }
    }

    /// Sets the span's size.
    pub fn bytes(&mut self, bytes: usize) {
        if let Some(open) = &mut self.0 {
            open.span.bytes = bytes as u64;
        }
    }

    /// A model request's stream opened now.
    pub fn opened(&mut self) {
        if let Some(open) = &mut self.0 {
            open.span.opened = Some(Instant::now());
        }
    }

    /// A model request's event of `bytes` arrived now.
    pub fn event(&mut self, bytes: usize) {
        if let Some(open) = &mut self.0 {
            open.span.first_event.get_or_insert_with(Instant::now);
            open.span.items += 1;
            open.span.bytes = open.span.bytes.saturating_add(bytes as u64);
        }
    }

    /// Awaits the request's start, the work `start` begins, adding the time
    /// spent in its polls to the span's `request_send` child.
    pub fn send<F: Future>(
        &mut self,
        start: impl FnOnce() -> F,
    ) -> impl Future<Output = F::Output> {
        self.busy(SEND, start)
    }

    /// Awaits the work `start` begins on the open stream, adding the time
    /// spent in its polls to the span's `stream_cpu` child.
    pub fn poll<F: Future>(
        &mut self,
        start: impl FnOnce() -> F,
    ) -> impl Future<Output = F::Output> {
        self.busy(STREAM, start)
    }

    async fn busy<F: Future>(&mut self, sum: usize, start: impl FnOnce() -> F) -> F::Output {
        let mut future = pin!(start());
        let Some(open) = &mut self.0 else {
            return future.await;
        };
        std::future::poll_fn(|context| {
            let started = Instant::now();
            let poll = future.as_mut().poll(context);
            open.add(sum, started.elapsed());
            poll
        })
        .await
    }

    /// Runs `work`, an update of the turn's preview, adding its time to the
    /// span's `preview` child.
    pub fn preview<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let Some(open) = &mut self.0 else {
            return work();
        };
        let started = Instant::now();
        let output = work();
        open.add(PREVIEW, started.elapsed());
        output
    }

    /// Ends the span: its work finished.
    pub fn finish(self) {
        self.end(true);
    }

    /// Ends the span, complete or not.
    pub fn end(mut self, complete: bool) {
        if let Some(open) = self.0.take() {
            open.end(!complete);
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(open) = self.0.take() {
            open.end(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{hint::black_box, mem::size_of_val};

    /// The most a wrapper may add to the work it awaits: its timer, the
    /// run's context and their state (under 300 bytes), never another copy
    /// of the work.
    const OVERHEAD: usize = 512;

    /// Work that holds 10 KiB across an await.
    async fn large() -> Result<usize, ()> {
        let buffer = black_box([1_u8; 10_240]);
        tokio::task::yield_now().await;
        Ok(buffer.iter().map(|byte| usize::from(*byte)).sum())
    }

    #[test]
    fn wrappers_hold_their_work_once() {
        let work = size_of_val(&large());
        assert!(work >= 10_240, "{work}");
        let (mut sending, mut polling) = (span(Kind::Generate), span(Kind::Generate));
        let wrapped = [
            ("timed", size_of_val(&timed(Kind::Commit, large))),
            (
                "timed_with",
                size_of_val(&timed_with(Kind::CountTokens, large, |sum| *sum as u64)),
            ),
            ("run", size_of_val(&run(Kind::Run, large))),
            ("scope", size_of_val(&Handoff::default().scope(large))),
            ("send", size_of_val(&sending.send(large))),
            ("poll", size_of_val(&polling.poll(large))),
        ];
        for (wrapper, size) in wrapped {
            assert!(
                size <= work + OVERHEAD,
                "{wrapper} takes {size} bytes for {work} bytes of work"
            );
        }
    }
}
