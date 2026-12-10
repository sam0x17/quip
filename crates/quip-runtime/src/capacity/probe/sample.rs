//! Samplers: what the host and the probe engine use while a probe measures.
//!
//! A [`Sampler`] reads the host once per call and stamps the reading with
//! its [`Clock`](super::Clock). The probe samples every 250 ms on a Mac and
//! every second on Linux, where each sample runs `nvidia-smi`.
//!
//! - [`MacSampler`]: the probe engine's footprint and lifetime maximum
//!   through `proc_pid_rusage`, `kern.memorystatus_level`, `vm.swapusage`,
//!   and the status of another local oMLX backend such as qwen-pi's.
//! - [`LinuxSampler`]: the selected GPU's free memory, utilization and
//!   compute processes through a [`GpuInventory`](crate::capacity::host::GpuInventory),
//!   `/proc/meminfo`, memory pressure, `/proc/vmstat` swap counters, and the
//!   probe worker's file-backed RSS and storage reads.
//!
//! The start gates and abort rules that judge the samples are in
//! [`contract`](super::contract). Samples hold numbers, process IDs and
//! command names only, and a probe keeps them in bounded windows and step
//! summaries, never as traces.

mod linux;
mod mac;
#[cfg(test)]
pub(crate) mod tests;

pub use linux::{
    GpuProcess, GpuSample, LINUX_SAMPLE_INTERVAL, LinuxSample, LinuxSampler, WorkerSample,
};
pub use mac::{
    MAC_SAMPLE_INTERVAL, MacSample, MacSampler, Neighbor, NeighborStatus, NoNeighbor, Peak,
    PeakSource, StepPeak,
};

use std::{collections::VecDeque, time::Duration};

/// Reads the host for a probe.
pub trait Sampler: Send {
    type Sample: Timed + Clone + Send;

    /// How often the probe samples: 250 ms on a Mac and 1 s on Linux.
    fn interval(&self) -> Duration;

    /// Read the host now. It may block for up to the `nvidia-smi` timeout,
    /// so an async caller runs it on a blocking thread. A value that could
    /// not be read is `None` in the sample, never an error, so the rules can
    /// tell an unreadable host from a bad one.
    fn sample(&mut self) -> Self::Sample;
}

/// A reading taken at a known time.
pub trait Timed {
    /// The sampler clock's time of the reading.
    fn at(&self) -> Duration;
}

/// How many recent samples a watch keeps: 16 seconds on a Mac and 64 on
/// Linux, more than every rule's window.
pub const RECENT_SAMPLES: usize = 64;

/// The most recent samples, oldest first, at most [`RECENT_SAMPLES`].
#[derive(Clone, Debug)]
pub struct Recent<T> {
    samples: VecDeque<T>,
}

impl<T> Recent<T> {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(RECENT_SAMPLES),
        }
    }

    /// Add `sample`, dropping the oldest beyond the bound.
    pub fn push(&mut self, sample: T) {
        if self.samples.len() == RECENT_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// The samples, oldest first.
    pub fn as_slice(&mut self) -> &[T] {
        self.samples.make_contiguous()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.samples.iter()
    }

    pub fn latest(&self) -> Option<&T> {
        self.samples.back()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// One quantity over a step, as a report keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub start: u64,
    pub end: u64,
    pub min: u64,
    pub max: u64,
}

impl Summary {
    pub fn new(first: u64) -> Self {
        Self {
            start: first,
            end: first,
            min: first,
            max: first,
        }
    }

    pub fn observe(&mut self, value: u64) {
        self.end = value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    /// Track `value` in `summary`, starting it with the first known value.
    /// An unknown value leaves it unchanged.
    pub fn track(summary: &mut Option<Self>, value: Option<u64>) {
        match (summary.as_mut(), value) {
            (Some(summary), Some(value)) => summary.observe(value),
            (None, Some(value)) => *summary = Some(Self::new(value)),
            (_, None) => {}
        }
    }
}

/// Whether `readings`, taken after an abort and in time order, kept rising
/// through the last `window`: they span at least `window`, no reading in the
/// last `window` is below the one before it, and the last is above the
/// first reading of that window. A plateau that lasts the whole window has
/// stopped rising.
pub fn keeps_rising(readings: &[(Duration, u64)], window: Duration) -> bool {
    let (Some(first), Some(last)) = (readings.first(), readings.last()) else {
        return false;
    };
    if last.0.saturating_sub(first.0) < window {
        return false;
    }
    let start = last.0.saturating_sub(window);
    let recent: Vec<_> = readings.iter().skip_while(|(at, _)| *at < start).collect();
    recent.windows(2).all(|pair| pair[1].1 >= pair[0].1)
        && recent.first().is_some_and(|first| first.1 < last.1)
}
