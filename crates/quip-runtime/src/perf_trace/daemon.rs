//! The daemon's trace hooks: one `ipc` record per request a connection
//! handles and one `journal` record per job a journal thread runs.
//!
//! While a traced connection handles a request, a task-local slot holds the
//! request's action and counters. A journal job queued from that task is
//! tagged with the action and adds the bytes of stored records it read
//! (`quip_store::record_bytes_read` on the journal thread) to the
//! request's count before it replies, so the request's record holds the
//! reads it waited for. A request that another task answers, such as an
//! execution control the supervisor handles, carries its slot there as a
//! [`Caller`]. Jobs queued from any other task, such as a turn's, are tagged
//! [`EXECUTOR`].
//!
//! The executor's spans (`quip_agent::perf`) reach the trace through
//! [`install_spans`], one `span` record each, placed on the trace clock
//! from one reading of both clocks taken when the sink is installed.

use super::{EXECUTOR, Ipc, JournalJob, Record, Span, Trace, action_of, get, micros, now_us};
use quip_agent::perf;
use std::{
    cell::RefCell,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

tokio::task_local! {
    pub(super) static REQUEST: RefCell<Option<Arc<Context>>>;
}

/// The request a connection is handling.
#[derive(Debug)]
pub(super) struct Context {
    action: String,
    record_bytes: AtomicU64,
    jobs: AtomicU64,
}

/// Runs the connection `start` begins with a slot for its current request,
/// when tracing. As with `quip_agent::perf`'s wrappers, starting the work
/// here holds its future once, where taking the future would hold it twice.
pub(crate) async fn connection<F: Future>(start: impl FnOnce() -> F) -> F::Output {
    if get().is_some() {
        REQUEST.scope(RefCell::new(None), start()).await
    } else {
        start().await
    }
}

/// The request the current task handles, if any.
fn handling() -> Option<Arc<Context>> {
    REQUEST
        .try_with(|slot| slot.borrow().clone())
        .ok()
        .flatten()
}

/// The request a connection is handling, carried to the task that answers
/// it, so the journal jobs that task queues for it count toward the
/// request. Empty when the process does not trace or the task handles no
/// request.
#[derive(Clone, Debug, Default)]
pub(crate) struct Caller(Option<Arc<Context>>);

impl Caller {
    /// The request the current task's connection is handling.
    pub(crate) fn current() -> Self {
        if get().is_none() {
            return Self::default();
        }
        Self(handling())
    }

    /// Runs the work `start` begins as the caller's.
    pub(crate) async fn scope<F: Future>(self, start: impl FnOnce() -> F) -> F::Output {
        match self.0 {
            Some(context) => REQUEST.scope(RefCell::new(Some(context)), start()).await,
            None => start().await,
        }
    }
}

/// A request from the read of its frame to the encoding of its response.
pub(crate) struct Request {
    trace: &'static Trace,
    context: Arc<Context>,
    t_us: u64,
    read: Instant,
    decoded: Option<Instant>,
    handled: Option<Instant>,
}

impl Request {
    /// Starts the record of a request whose frame was just read; `None`
    /// when this process does not trace.
    pub(crate) fn begin(frame: &[u8]) -> Option<Self> {
        Some(Self::begin_with(get()?, frame))
    }

    pub(crate) fn begin_with(trace: &'static Trace, frame: &[u8]) -> Self {
        let context = Arc::new(Context {
            action: action_of(frame),
            record_bytes: AtomicU64::new(0),
            jobs: AtomicU64::new(0),
        });
        let _ = REQUEST.try_with(|slot| *slot.borrow_mut() = Some(context.clone()));
        Self {
            trace,
            context,
            t_us: now_us(),
            read: Instant::now(),
            decoded: None,
            handled: None,
        }
    }

    /// The request is decoded.
    pub(crate) fn decoded(&mut self) {
        self.decoded = Some(Instant::now());
    }

    /// The response is ready to encode.
    pub(crate) fn handled(&mut self) {
        self.handled = Some(Instant::now());
    }

    /// Records the request once its response is encoded into
    /// `response_bytes`, newline excluded.
    pub(crate) fn finish(self, response_bytes: usize) {
        let now = Instant::now();
        let decoded = self.decoded.unwrap_or(self.read);
        let handled = self.handled.unwrap_or(now);
        self.trace.record(Record::Ipc(Ipc {
            t_us: self.t_us,
            action: self.context.action.clone(),
            decode_us: Some(micros(decoded.saturating_duration_since(self.read))),
            handle_us: Some(micros(handled.saturating_duration_since(decoded))),
            encode_us: Some(micros(now.saturating_duration_since(handled))),
            resp_bytes: response_bytes as u64,
            record_bytes: Some(self.context.record_bytes.load(Ordering::Acquire)),
            jobs: Some(self.context.jobs.load(Ordering::Acquire)),
            ..Ipc::default()
        }));
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let _ = REQUEST.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &self.context))
            {
                *slot = None;
            }
        });
    }
}

/// A journal job from its queueing to its reply.
pub(crate) struct Job {
    trace: &'static Trace,
    context: Option<Arc<Context>>,
    queued: Instant,
}

impl Job {
    /// Starts the record of a job about to be queued; `None` when this
    /// process does not trace.
    pub(crate) fn begin() -> Option<Self> {
        Some(Self::begin_with(get()?))
    }

    pub(crate) fn begin_with(trace: &'static Trace) -> Self {
        Self {
            trace,
            context: handling(),
            queued: Instant::now(),
        }
    }

    /// Runs `work` on the journal thread, recording the job when `job` is
    /// set. Call it before replying, so the request's count includes the
    /// job when its caller wakes.
    pub(crate) fn run<T>(job: Option<Self>, work: impl FnOnce() -> T) -> T {
        let Some(job) = job else {
            return work();
        };
        let t_us = now_us();
        let started = Instant::now();
        let before = quip_store::record_bytes_read();
        let output = work();
        let record_bytes = quip_store::record_bytes_read().wrapping_sub(before);
        let run_us = micros(started.elapsed());
        if let Some(context) = &job.context {
            context
                .record_bytes
                .fetch_add(record_bytes, Ordering::AcqRel);
            context.jobs.fetch_add(1, Ordering::AcqRel);
        }
        job.trace.record(Record::Journal(JournalJob {
            t_us,
            action: job
                .context
                .as_ref()
                .map_or_else(|| EXECUTOR.into(), |context| context.action.clone()),
            queue_us: micros(started.saturating_duration_since(job.queued)),
            run_us,
            record_bytes,
        }));
        output
    }
}

/// Sends the executor's spans to this process's trace. The daemon calls it
/// once, when its trace opens.
pub(super) fn install_spans() {
    perf::install(Arc::new(Spans {
        anchor: Anchor::now(),
    }));
}

/// The executor's span sink: each span becomes a `span` record.
struct Spans {
    anchor: Anchor,
}

impl perf::SpanSink for Spans {
    fn record(&self, span: &perf::Span) {
        if let Some(trace) = get() {
            trace.record(span_record(span, self.anchor));
        }
    }
}

/// An instant and the trace time at it, from which every span of the
/// process is placed. Spans are recorded as they end, a run's root seconds
/// after its first children. Placed from a reading of both clocks at each
/// record, a span would move by the time between the two reads and, if the
/// clocks ran at different rates, by their drift since it began, so a run
/// could begin after its first child. Placed from one anchor, spans keep
/// the order and nesting of their instants.
#[derive(Clone, Copy, Debug)]
struct Anchor {
    instant: Instant,
    t_us: u64,
}

impl Anchor {
    /// The tightest of a few readings of both clocks.
    fn now() -> Self {
        let read = || {
            let before = Instant::now();
            let t_us = now_us();
            let gap = before.elapsed();
            let instant = before + gap / 2;
            (gap, Self { instant, t_us })
        };
        let (_, anchor) = (0..8)
            .map(|_| read())
            .min_by_key(|&(gap, _)| gap)
            .unwrap_or_else(read);
        anchor
    }

    /// `instant` on the trace clock.
    fn at(self, instant: Instant) -> u64 {
        if instant >= self.instant {
            self.t_us.saturating_add(micros(instant - self.instant))
        } else {
            self.t_us.saturating_sub(micros(self.instant - instant))
        }
    }
}

/// The record of `span`, placed on the trace's clock from `anchor`.
fn span_record(span: &perf::Span, anchor: Anchor) -> Record {
    let since = |at: Instant| micros(at.saturating_duration_since(span.start));
    Record::Span(Span {
        t_us: anchor.at(span.start),
        name: span.kind.name().into(),
        run: span.run,
        seq: span.seq,
        parent: span.parent,
        dur_us: micros(span.duration()),
        incomplete: span.incomplete,
        items: span.items,
        bytes: span.bytes,
        open_us: span.opened.map(since),
        first_us: span.first_event.map(since),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_span_record_is_placed_on_the_trace_clock() {
        let start = Instant::now();
        let span = perf::Span {
            kind: perf::Kind::Generate,
            run: 3,
            seq: 7,
            parent: Some(2),
            start,
            end: start + Duration::from_micros(900),
            incomplete: false,
            items: 4,
            bytes: 120,
            opened: Some(start + Duration::from_micros(100)),
            first_event: Some(start + Duration::from_micros(250)),
        };
        let anchor = Anchor {
            instant: start + Duration::from_micros(1_000),
            t_us: 50_000,
        };
        let record = span_record(&span, anchor);
        assert_eq!(
            record,
            Record::Span(Span {
                t_us: 49_000,
                name: "generate".into(),
                run: 3,
                seq: 7,
                parent: Some(2),
                dur_us: 900,
                incomplete: false,
                items: 4,
                bytes: 120,
                open_us: Some(100),
                first_us: Some(250),
            })
        );
        let line = serde_json::to_string(&record).unwrap();
        assert_eq!(
            line,
            r#"{"kind":"span","t_us":49000,"name":"generate","run":3,"seq":7,"parent":2,"dur_us":900,"items":4,"bytes":120,"open_us":100,"first_us":250}"#
        );
        assert_eq!(serde_json::from_str::<Record>(&line).unwrap(), record);
        let root = span_record(
            &perf::Span {
                kind: perf::Kind::Run,
                parent: None,
                incomplete: true,
                items: 0,
                bytes: 0,
                opened: None,
                first_event: None,
                ..span
            },
            anchor,
        );
        assert_eq!(
            serde_json::to_string(&root).unwrap(),
            r#"{"kind":"span","t_us":49000,"name":"run","run":3,"seq":7,"dur_us":900,"incomplete":true}"#
        );
    }

    #[test]
    fn a_run_recorded_seconds_after_its_first_child_still_holds_it() {
        // The hosted macOS turn that failed: its first `load_context` took
        // 169,152 µs and the run 9,870,693 µs, while the trace clock of the
        // time gained about 500 µs a second on `Instant`, the slope of its
        // `generate` spans' displacement against their lengths. At that rate
        // the child began 3,251 µs into the run.
        let start = Instant::now();
        let span = |kind, seq, parent, from: u64, to: u64| perf::Span {
            kind,
            run: 1,
            seq,
            parent,
            start: start + Duration::from_micros(from),
            end: start + Duration::from_micros(to),
            incomplete: false,
            items: 0,
            bytes: 0,
            opened: None,
            first_event: None,
        };
        let run = span(perf::Kind::Run, 1, None, 0, 9_870_693);
        let load = span(perf::Kind::LoadContext, 2, Some(1), 3_251, 172_403);
        let placed = |span: &perf::Span, anchor: Anchor| match span_record(span, anchor) {
            Record::Span(record) => (record.t_us, record.t_us + record.dur_us),
            other => panic!("not a span: {other:?}"),
        };
        let drifting = |instant: Instant| {
            let elapsed = micros(instant - start);
            Anchor {
                instant,
                t_us: 1_000_000 + elapsed + elapsed * 500 / 1_000_000,
            }
        };
        // Placed from a reading of that clock as each span ended, the run
        // began 1,598 µs after its child, as in the runner's trace.
        let (run_from, _) = placed(&run, drifting(run.end));
        let (load_from, _) = placed(&load, drifting(load.end));
        assert_eq!(run_from - load_from, 1_598);
        // From one anchor, on any clock, the run holds its child.
        for anchor in [drifting(start), Anchor::now()] {
            let (run_from, run_to) = placed(&run, anchor);
            let (load_from, load_to) = placed(&load, anchor);
            assert!(
                run_from <= load_from && load_to <= run_to,
                "{load_from}..{load_to} outside {run_from}..{run_to}"
            );
        }
        let (run_from, _) = placed(&run, drifting(start));
        let (load_from, _) = placed(&load, drifting(start));
        assert_eq!(load_from - run_from, 3_251);
    }

    #[test]
    fn the_anchor_is_a_reading_of_the_trace_clock() {
        let before = now_us();
        let anchor = Anchor::now();
        let after = now_us();
        assert!((before..=after).contains(&anchor.t_us));
        assert_eq!(anchor.at(anchor.instant), anchor.t_us);
        let later = anchor.instant + Duration::from_micros(2_500);
        assert_eq!(anchor.at(later), anchor.t_us + 2_500);
        let earlier = anchor.instant - Duration::from_micros(2_500);
        assert_eq!(anchor.at(earlier), anchor.t_us - 2_500);
    }
}
