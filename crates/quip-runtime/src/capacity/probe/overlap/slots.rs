//! One monitored burst on a single worker. The caller verifies the worker
//! before and after each poll and supplies the observations in that order.

use super::{MIN_JOINT, OUTPUT};
use serde::{Deserialize, de::IgnoredAny};
use std::time::{Duration, Instant};

const INVALID: &str = "invalid llama.cpp slot observation";
const CHANGED: &str = "the worker or a task changed during the overlap check";

// Flattening the other fields restricts the derived parser to objects. A
// positional array must not be accepted as a row or token. Repeated known
// fields are errors. Idle slots can have stale task and counter fields.
#[derive(Deserialize)]
struct Row {
    id: u64,
    n_ctx: u64,
    is_processing: bool,
    #[serde(default)]
    id_task: serde_json::Value,
    #[serde(default = "Reading::empty")]
    next_token: Reading,
    #[serde(flatten)]
    _other: IgnoredAny,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reading {
    Tokens(Vec<Token>),
    Stale(IgnoredAny),
}

impl Reading {
    fn empty() -> Self {
        Self::Tokens(Vec::new())
    }

    fn decoded(&self) -> Result<Option<u64>, &'static str> {
        let Self::Tokens(tokens) = self else {
            return Err(INVALID);
        };
        match tokens.as_slice() {
            [] => Ok(None),
            [token] => Ok(token.n_decoded),
            _ => Err(INVALID),
        }
    }
}

#[derive(Deserialize)]
struct Token {
    n_decoded: Option<u64>,
    #[serde(flatten)]
    _other: IgnoredAny,
}

#[derive(Default, Clone)]
struct Slot {
    task: Option<u64>,
    last: u64,
    ended: bool,
}

struct Interval {
    counters: Vec<u64>,
    // First and most recent reads. Missing or non-increasing timestamps
    // disable rates for this interval without changing the recall check.
    times: Option<(Instant, Instant)>,
}

struct Joint {
    tokens: Vec<u64>,
    elapsed: Option<Duration>,
}

pub(super) struct Monitor {
    worker: (u32, u64),
    window: u64,
    slots: Vec<Slot>,
    first: bool,
    start: Option<Interval>,
    proof: Option<Joint>,
    failure: Option<&'static str>,
}

impl Monitor {
    pub(super) fn new(slots: u8, backend_window: u64, worker: (u32, u64)) -> Option<Self> {
        if !(2..=16).contains(&slots)
            || backend_window <= OUTPUT
            || backend_window > quip_types::FULL_CONTEXT_TOKENS
            || worker.0 == 0
            || worker.1 == 0
        {
            return None;
        }
        Some(Self {
            worker,
            window: backend_window,
            slots: vec![Slot::default(); usize::from(slots)],
            first: false,
            start: None,
            proof: None,
            failure: None,
        })
    }

    pub(super) fn first_decoding(&self) -> bool {
        self.first
    }

    /// Includes prefill. A slot with no counter can still be busy.
    pub(super) fn all_busy(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| slot.task.is_some() && !slot.ended)
    }

    pub(super) fn active_slots(&self) -> u16 {
        self.slots.iter().enumerate().fold(0, |mask, (id, slot)| {
            if slot.task.is_some() && !slot.ended {
                mask | (1 << id)
            } else {
                mask
            }
        })
    }

    pub(super) fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// Only progress within a single interval common to every task counts.
    /// Normal completion preserves that proof. Invalid observations revoke it.
    pub(super) fn joint(&self) -> Option<Vec<u64>> {
        Some(self.proof.as_ref()?.tokens.clone())
    }

    pub(super) fn elapsed(&self) -> Option<Duration> {
        self.proof.as_ref()?.elapsed
    }

    pub(super) fn observe(
        &mut self,
        worker: (u32, u64),
        slots_json: &[u8],
        read_at: Option<Instant>,
    ) -> Result<(), &'static str> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        self.record(worker, slots_json, read_at)
            .map_err(|error| self.revoke(error))
    }

    fn revoke(&mut self, error: &'static str) -> &'static str {
        self.failure = Some(error);
        self.first = false;
        self.proof = None;
        error
    }

    pub(super) fn worker_changed(&mut self) -> &'static str {
        self.revoke(CHANGED)
    }

    fn record(
        &mut self,
        worker: (u32, u64),
        bytes: &[u8],
        read_at: Option<Instant>,
    ) -> Result<(), &'static str> {
        if self.worker != worker {
            return Err(CHANGED);
        }
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(INVALID);
        }
        let rows: Vec<Row> = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
        if rows.len() != self.slots.len() {
            return Err(INVALID);
        }
        let mut counts = Vec::with_capacity(rows.len());
        self.first = false;
        for (index, row) in rows.iter().enumerate() {
            if row.id != index as u64 || row.n_ctx != self.window {
                return Err(INVALID);
            }
            if !row.is_processing {
                let slot = &mut self.slots[index];
                slot.ended = slot.task.is_some();
                continue;
            }
            let task = row.id_task.as_u64().ok_or(INVALID)?;
            if self
                .slots
                .iter()
                .enumerate()
                .any(|(i, s)| i != index && s.task == Some(task))
            {
                return Err(CHANGED);
            }
            let slot = &mut self.slots[index];
            if slot.ended || *slot.task.get_or_insert(task) != task {
                return Err(CHANGED);
            }
            // A prefill can omit the counter. A gap ends the common
            // interval, but must not conceal a reset of the same task.
            let Some(count) = row.next_token.decoded()? else {
                continue;
            };
            if count < slot.last || count > OUTPUT {
                return Err(INVALID);
            }
            // A stalled slot breaks the common interval. Otherwise two
            // tasks taking turns can look like simultaneous decoding.
            if count == slot.last {
                self.start = None;
            }
            slot.last = count;
            if count > 0 {
                if index == 0 {
                    self.first = count < OUTPUT;
                }
                counts.push(count);
            }
        }
        if counts.len() != self.slots.len() {
            self.start = None;
        } else if let Some(start) = &mut self.start {
            start.times = start.times.and_then(|(first, last)| {
                let at = read_at?;
                (at > last).then_some((first, at))
            });
            for (count, base) in counts.iter_mut().zip(&start.counters) {
                *count -= *base;
            }
            let minimum = counts.iter().min();
            if minimum >= Some(&MIN_JOINT)
                && minimum
                    > self
                        .proof
                        .as_ref()
                        .and_then(|proof| proof.tokens.iter().min())
            {
                self.proof = Some(Joint {
                    tokens: counts,
                    elapsed: start.times.map(|(first, last)| last - first),
                });
            }
        } else {
            self.start = Some(Interval {
                counters: counts,
                times: read_at.map(|at| (at, at)),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
