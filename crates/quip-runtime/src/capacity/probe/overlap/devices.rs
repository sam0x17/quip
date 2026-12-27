//! Diagnostic VRAM changes across two consecutive simultaneous recall
//! trials. These readings never feed the validation or receipt.

use crate::capacity::host::gpu::valid_uuid;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// One GPU in launch order. All values are MiB. The minimum physical
/// free memory includes the effects of unrelated graphics allocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuGrowth {
    pub previous_peak_mib: u64,
    pub current_peak_mib: u64,
    pub minimum_free_mib: u64,
}

impl GpuGrowth {
    /// A lower peak on one card cannot offset growth on another.
    pub fn growth_mib(&self) -> u64 {
        self.current_peak_mib.saturating_sub(self.previous_peak_mib)
    }
}

/// Created once per load. A failed, cancelled or concurrent poll must
/// break adjacency even when no observation made it into a proof.
#[derive(Default)]
pub(crate) struct Polls(Arc<AtomicU64>);

pub(crate) struct Poll {
    source: Arc<AtomicU64>,
    number: u64,
}

impl Polls {
    pub(crate) fn begin(&self) -> Poll {
        Poll {
            source: self.0.clone(),
            number: self.0.fetch_add(1, Ordering::Relaxed),
        }
    }
}

pub(crate) struct Reading {
    pub uuid: String,
    pub total_mib: u64,
    pub limit_mib: Option<u64>,
    pub worker_mib: u64,
    pub free_mib: u64,
}

impl Reading {
    pub(crate) fn valid(&self) -> bool {
        valid_uuid(&self.uuid)
            && self.worker_mib > 0
            && self.limit_mib.is_none_or(|limit| self.worker_mib <= limit)
            && self
                .worker_mib
                .checked_add(self.free_mib)
                .is_some_and(|sum| sum <= self.total_mib)
    }

    pub(crate) fn same_device(&self, other: &Self) -> bool {
        self.uuid.eq_ignore_ascii_case(&other.uuid)
            && self.total_mib == other.total_mib
            && self.limit_mib == other.limit_mib
    }
}

#[derive(Default)]
pub(super) struct Track {
    sequence: Option<Sequence>,
    pending: Option<(bool, Vec<Reading>)>,
    peak: Vec<Reading>,
}

struct Sequence {
    worker: (u32, u64),
    first: u64,
    last: Poll,
}

impl Track {
    /// Only a second busy observation of the same tasks can confirm a
    /// reading. The caller has checked the worker around both polls.
    pub(super) fn observe(
        &mut self,
        worker: (u32, u64),
        busy: bool,
        poll: Poll,
        readings: Vec<Reading>,
    ) -> Option<()> {
        if readings.is_empty()
            || readings.iter().enumerate().any(|(i, gpu)| {
                !gpu.valid()
                    || readings[..i]
                        .iter()
                        .any(|prev| prev.uuid.eq_ignore_ascii_case(&gpu.uuid))
            })
        {
            return None;
        }
        match &mut self.sequence {
            None => {
                self.sequence = Some(Sequence {
                    worker,
                    first: poll.number,
                    last: poll,
                });
            }
            Some(sequence) => {
                if sequence.worker != worker
                    || !Arc::ptr_eq(&sequence.last.source, &poll.source)
                    || sequence.last.number.checked_add(1)? != poll.number
                {
                    return None;
                }
                sequence.last = poll;
            }
        }

        if let Some((was_busy, previous)) = self.pending.take() {
            if previous.len() != readings.len()
                || !previous
                    .iter()
                    .zip(&readings)
                    .all(|(a, b)| a.same_device(b))
            {
                return None;
            }
            if busy && was_busy {
                if self.peak.is_empty() {
                    self.peak = previous;
                } else {
                    for (peak, sample) in self.peak.iter_mut().zip(previous) {
                        peak.worker_mib = peak.worker_mib.max(sample.worker_mib);
                        peak.free_mib = peak.free_mib.min(sample.free_mib);
                    }
                }
            }
        }
        self.pending = Some((busy, readings));
        Some(())
    }

    pub(super) fn finish(self) -> Option<Observed> {
        let sequence = self.sequence?;
        if self.peak.is_empty()
            || sequence.last.source.load(Ordering::Relaxed)
                != sequence.last.number.checked_add(1)?
        {
            return None;
        }
        Some(Observed {
            sequence,
            peak: self.peak,
        })
    }
}

pub(super) struct Observed {
    sequence: Sequence,
    peak: Vec<Reading>,
}

impl Observed {
    pub(super) fn since(&self, previous: &Self) -> Option<Vec<GpuGrowth>> {
        let before = &previous.sequence;
        if before.worker != self.sequence.worker
            || !Arc::ptr_eq(&before.last.source, &self.sequence.last.source)
            || before.last.number.checked_add(1)? != self.sequence.first
            || previous.peak.len() != self.peak.len()
        {
            return None;
        }
        previous
            .peak
            .iter()
            .zip(&self.peak)
            .map(|(old, new)| {
                old.same_device(new).then_some(GpuGrowth {
                    previous_peak_mib: old.worker_mib,
                    current_peak_mib: new.worker_mib,
                    minimum_free_mib: old.free_mib.min(new.free_mib),
                })
            })
            .collect()
    }
}
