//! Stream timing uses the daemon's monotonic clock and the arrival time
//! of each HTTP body chunk. Parsing many deltas from one buffered response
//! provides no evidence about the rate at which the model produced them.

use crate::ModelEvent;
use std::{future::poll_fn, time::Instant};

pub(crate) struct StreamTiming {
    dispatched: Instant,
    received: Instant,
    first: Option<Instant>,
    pub(super) finish: Option<Instant>,
    waited: bool,
    streamed: bool,
}

impl StreamTiming {
    pub(crate) fn new(dispatched: Instant) -> Self {
        Self {
            dispatched,
            received: dispatched,
            first: None,
            finish: None,
            waited: false,
            streamed: false,
        }
    }

    /// Observe the existing read, preserving its cancellation behavior.
    /// Several chunks can already be buffered together. Require a pending
    /// read between output events before reporting a decoding rate.
    pub(crate) async fn read<T>(&mut self, read: impl Future<Output = T>) -> T {
        let mut read = std::pin::pin!(read);
        let result = poll_fn(|cx| {
            let result = read.as_mut().poll(cx);
            self.waited |= result.is_pending();
            result
        })
        .await;
        self.received = Instant::now();
        result
    }

    pub(crate) fn observe(&mut self, event: &ModelEvent) {
        let output = match event {
            ModelEvent::Text(text) | ModelEvent::Thinking(text) => !text.is_empty(),
            ModelEvent::ToolCallFragment {
                name, arguments, ..
            } => !arguments.is_empty() || name.as_ref().is_some_and(|n| !n.is_empty()),
            ModelEvent::Finish(_) => {
                self.finish.get_or_insert(self.received);
                false
            }
            _ => false,
        };
        if output {
            if self.first.is_some() {
                self.streamed |= self.waited;
            } else {
                self.first = Some(self.received);
                self.waited = false;
            }
        }
    }

    pub(crate) fn times(&self, output: u64) -> (Option<u64>, Option<u64>) {
        let Some(first) = self.first else {
            return (None, None);
        };
        let first_ms = u64::try_from(first.duration_since(self.dispatched).as_millis()).ok();
        let decode_us = self
            .finish
            .filter(|_| self.streamed && output > 1)
            .and_then(|end| u64::try_from(end.duration_since(first).as_micros()).ok())
            .filter(|us| *us > 0);
        (first_ms, decode_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FinishReason;
    use std::time::Duration;

    #[tokio::test]
    async fn one_buffered_burst_and_a_late_finish_never_set_a_rate() {
        let mut timing = StreamTiming::new(Instant::now());
        timing.read(tokio::task::yield_now()).await;
        timing.observe(&ModelEvent::Text("one".into()));
        timing.read(std::future::ready(())).await;
        timing.observe(&ModelEvent::Thinking("two".into()));
        timing.read(tokio::task::yield_now()).await;
        timing.observe(&ModelEvent::Finish(FinishReason::Stop));
        let (first, decode) = timing.times(64);
        assert!(first.is_some());
        assert_eq!(decode, None);
    }

    #[tokio::test]
    async fn excludes_prefill_and_trailing_usage_and_requires_reported_tokens() {
        let start = Instant::now();
        let mut timing = StreamTiming::new(start);
        timing.observe(&ModelEvent::Notice("waiting".into()));
        timing.observe(&ModelEvent::Text(String::new()));
        timing.observe(&ModelEvent::Usage(Default::default()));
        assert_eq!(timing.times(10), (None, None));
        timing.received = start + Duration::from_millis(650);
        timing.observe(&ModelEvent::Thinking("first".into()));
        timing.read(tokio::task::yield_now()).await;
        timing.received = start + Duration::from_millis(850);
        timing.observe(&ModelEvent::ToolCallFragment {
            index: 0,
            id: None,
            name: Some("read".into()),
            arguments: String::new(),
        });
        assert_eq!(timing.times(10), (Some(650), None));
        timing.received = start + Duration::from_millis(900);
        timing.observe(&ModelEvent::Finish(FinishReason::ToolCalls));
        timing.received = start + Duration::from_secs(2);
        timing.observe(&ModelEvent::Usage(Default::default()));
        assert_eq!(timing.times(0), (Some(650), None));
        assert_eq!(timing.times(1), (Some(650), None));
        assert_eq!(timing.times(11), (Some(650), Some(250_000)));
    }
}
