//! A parent's footer uses the union of decode intervals. Adding individual
//! averages would double the reported speed when one worker alternates chats.

use super::*;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_REPLIES: usize = 32;

#[derive(Clone, Copy)]
struct Decode {
    start: Instant,
    finish: Instant,
    tokens: u64,
}

pub(super) struct Recent {
    since: Instant,
    profile: Option<(String, GenerationSample)>,
    replies: VecDeque<Decode>,
}

impl Recent {
    pub(super) fn new() -> Self {
        Self {
            since: Instant::now(),
            profile: None,
            replies: VecDeque::new(),
        }
    }

    pub(super) fn record(&mut self, model: &str, usage: &TokenUsage, finish: Option<Instant>) {
        let Some(sample) = usage.generation.as_deref() else {
            return;
        };
        if !self.profile.as_ref().is_some_and(|(name, old)| {
            name == model
                && old.backend == sample.backend
                && old.hardware == sample.hardware
                && old.context_tokens == sample.context_tokens
                && old.effort == sample.effort
        }) {
            self.replies.clear();
            self.profile = Some((model.to_owned(), sample.clone()));
        }
        let (Some(finish), Some(us)) = (finish, sample.decode_us) else {
            return;
        };
        let Some(start) = finish.checked_sub(Duration::from_micros(us)) else {
            return;
        };
        // Match DecodeSpeed: the first token arrived at the start of the interval.
        if usage.output <= 1 || us == 0 || start < self.since {
            return;
        }
        if self.replies.len() == MAX_REPLIES {
            self.replies.pop_front();
        }
        self.replies.push_back(Decode {
            start,
            finish,
            tokens: usage.output - 1,
        });
    }
}

impl LivePreviews {
    /// Only the current leases of children already in this mailbox may
    /// contribute. No text, historical scans or client clocks are involved.
    pub(crate) fn combined_rate(
        &self,
        session: SessionId,
        children: &[ActiveAgent],
    ) -> Option<u64> {
        if children.is_empty() {
            return None;
        }
        let mut intervals = Vec::new();
        {
            let state = self.0.lock().ok()?;
            let mut since = None;
            for child in children {
                let Some(slot) = child.run_id.and_then(|id| state.slots.get(&id)) else {
                    continue;
                };
                if slot.session_id != child.agent_id || slot.completed_at.is_some() {
                    continue;
                }
                since = Some(slot.speed.since.min(since.unwrap_or(slot.speed.since)));
                intervals.extend(slot.speed.replies.iter().copied());
            }
            // Keep the solo rate until a child has actually produced output.
            if intervals.is_empty() {
                return None;
            }
            let since = since?;
            for slot in state.slots.values() {
                if slot.session_id == session && slot.completed_at.is_none() {
                    intervals.extend(
                        slot.speed
                            .replies
                            .iter()
                            .copied()
                            .filter(|r| r.start >= since),
                    );
                }
            }
        }
        milli_tokens_per_second(&mut intervals)
    }
}

fn milli_tokens_per_second(intervals: &mut [Decode]) -> Option<u64> {
    intervals.sort_unstable_by_key(|r| r.start);
    let mut end = intervals.first()?.start;
    let mut micros = 0u128;
    let mut tokens = 0u128;
    for reply in intervals {
        tokens += u128::from(reply.tokens);
        micros += reply
            .finish
            .saturating_duration_since(end.max(reply.start))
            .as_micros();
        end = end.max(reply.finish);
    }
    u64::try_from((tokens * 1_000_000_000 + micros / 2).checked_div(micros)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_speed_excludes_gaps_and_counts_nested_and_partial_overlap_once() {
        let base = Instant::now();
        let interval = |from, to, tokens| Decode {
            start: base + Duration::from_secs(from),
            finish: base + Duration::from_secs(to),
            tokens,
        };
        let rate = milli_tokens_per_second;
        assert_eq!(rate(&mut []), None);
        assert_eq!(
            rate(&mut [interval(0, 1, 100), interval(2, 5, 300)]),
            Some(100_000)
        );
        assert_eq!(
            rate(&mut [interval(0, 1, 100), interval(0, 1, 100)]),
            Some(200_000)
        );
        assert_eq!(
            rate(&mut [
                interval(3, 5, 200),
                interval(1, 2, 100),
                interval(0, 4, 400)
            ]),
            Some(140_000)
        );
    }

    fn usage(output: u64, seconds: u64) -> TokenUsage {
        TokenUsage {
            output,
            generation: Some(Box::new(GenerationSample {
                decode_us: Some(seconds * 1_000_000),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn combined_speed_requires_a_measured_child_and_its_current_lease() {
        let previews = LivePreviews::default();
        let parent = SessionId::new();
        let lease = || RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        let root = previews.begin_for(parent, lease(), None);
        let id = SessionId::new();
        let first = lease();
        let child = previews.begin_for(id, first, None);
        let agent = ActiveAgent {
            agent_id: id,
            assignment_event: None,
            name: "Scout".into(),
            model: None,
            effort: None,
            context_tokens: None,
            run_id: Some(first.run_id),
            started_at_ms: 0,
            model_wait_started_at_ms: None,
            phase: None,
            state: AgentState::Running,
        };
        let rate = || previews.combined_rate(parent, std::slice::from_ref(&agent));
        let end = Some(Instant::now() + Duration::from_secs(5));
        root.observe_decode("model", &usage(101, 1), end);
        child.observe_decode("model", &usage(1, 1), end);
        child.observe_decode("model", &usage(101, 0), end);
        child.observe_decode("model", &usage(101, 1), None);
        assert_eq!(rate(), None);
        let unrelated = previews.begin(lease());
        unrelated.observe_decode("model", &usage(5001, 1), end);
        child.observe_decode("model", &usage(51, 1), end);
        assert_eq!(rate(), Some(150_000));
        assert_eq!(previews.combined_rate(parent, &[]), None);
        assert_eq!(
            previews.combined_rate(
                parent,
                &[ActiveAgent {
                    agent_id: SessionId::new(),
                    ..agent.clone()
                }]
            ),
            None
        );
        let next = RunLease { epoch: 2, ..first };
        let current = previews.begin_for(id, next, None);
        child.observe_decode("model", &usage(101, 1), end);
        assert_eq!(rate(), None);
        let later = Some(Instant::now() + Duration::from_secs(10));
        current.observe_decode("model", &usage(401, 1), later);
        assert_eq!(rate(), Some(250_000));
        current.observe_decode("next", &usage(201, 1), later);
        assert_eq!(rate(), Some(150_000));
        previews.finish(next);
        current.observe_decode("next", &usage(501, 1), end);
        assert_eq!(rate(), None);
    }

    #[test]
    fn combined_speed_bounds_the_window_and_resets_after_a_profile_change() {
        let mut recent = Recent::new();
        let start = recent.since;
        for i in 1..=MAX_REPLIES + 1 {
            recent.record(
                "local",
                &usage(11, 1),
                Some(start + Duration::from_secs(i as u64)),
            );
        }
        assert_eq!(recent.replies.len(), MAX_REPLIES);
        assert_eq!(recent.replies[0].start, start + Duration::from_secs(1));
        let mut changed = usage(101, 1);
        changed.generation.as_mut().unwrap().context_tokens = 262_144;
        recent.record("local", &changed, Some(start + Duration::from_secs(60)));
        assert_eq!(recent.replies.len(), 1);
        assert_eq!(recent.replies[0].tokens, 100);
    }
}
