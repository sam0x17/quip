//! The Mac sampler.

use super::{Sampler, Timed};
use crate::capacity::{
    host::mac::{MacReader, ProcessFootprint},
    probe::Clock,
};
use std::{sync::Arc, time::Duration};

/// A Mac samples every 250 ms: a footprint and two sysctl reads cost
/// microseconds.
pub const MAC_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Another oMLX backend on this Mac that Quip does not own, such as the
/// legacy Qwen harness's service on port 8000 before Quip took it over. Its model and
/// requests take memory the probe would otherwise count as its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Neighbor {
    /// No such backend is registered, or Quip took over its service.
    Absent,
    /// It runs, with these models and requests.
    Running {
        loaded_models: u32,
        loading_models: u32,
        /// Active and queued requests.
        requests: u64,
    },
    /// Its status could not be read.
    Unreadable,
}

impl Neighbor {
    /// Absent, or running with no request and no model loading. A loaded
    /// model that serves nobody counts as idle; its memory shows in the free
    /// level.
    pub fn is_idle(self) -> bool {
        match self {
            Self::Absent => true,
            Self::Running {
                loading_models,
                requests,
                ..
            } => loading_models == 0 && requests == 0,
            Self::Unreadable => false,
        }
    }

    /// Loaded models, or 0 when absent or unreadable.
    pub fn loaded_models(self) -> u32 {
        match self {
            Self::Running { loaded_models, .. } => loaded_models,
            _ => 0,
        }
    }
}

impl std::fmt::Display for Neighbor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Absent => formatter.write_str("no other local backend runs"),
            Self::Running {
                loaded_models,
                loading_models,
                requests,
            } => {
                let plural = |count: u64, noun: &str| {
                    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
                };
                write!(
                    formatter,
                    "the legacy Qwen backend has {} loaded, {} loading and {} active or queued",
                    plural(loaded_models.into(), "model"),
                    plural(loading_models.into(), "model"),
                    plural(requests, "request")
                )
            }
            Self::Unreadable => {
                formatter.write_str("the legacy Qwen backend's status is unreadable")
            }
        }
    }
}

/// Reads the status of the neighbouring backend.
pub trait NeighborStatus: Send + Sync {
    fn status(&self) -> Neighbor;
}

/// No neighbouring backend: the legacy Qwen harness is not installed, or
/// Quip took over its service.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoNeighbor;

impl NeighborStatus for NoNeighbor {
    fn status(&self) -> Neighbor {
        Neighbor::Absent
    }
}

impl<F: Fn() -> Neighbor + Send + Sync> NeighborStatus for F {
    fn status(&self) -> Neighbor {
        self()
    }
}

/// One reading of a Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacSample {
    pub at: Duration,
    /// `kern.memorystatus_level`.
    pub free_percent: Option<u8>,
    /// Used swap from `vm.swapusage`.
    pub swap_used_bytes: Option<u64>,
    /// The probe engine the sampler watched, if any.
    pub engine: Option<u32>,
    /// Its footprint: `None` without an engine, when it was unreadable, or
    /// when another process now has the engine's PID.
    pub footprint: Option<ProcessFootprint>,
    pub neighbor: Neighbor,
}

impl Timed for MacSample {
    fn at(&self) -> Duration {
        self.at
    }
}

/// Samples a Mac and, once told its PID, the probe's oMLX engine.
pub struct MacSampler {
    reader: Arc<dyn MacReader>,
    neighbor: Arc<dyn NeighborStatus>,
    clock: Arc<dyn Clock>,
    engine: Option<Engine>,
}

/// The engine the sampler watches, known by the start time it had when the
/// sampler was told, or `None` when that could not be read.
#[derive(Clone, Copy, Debug)]
struct Engine {
    pid: u32,
    start: Option<u64>,
}

impl MacSampler {
    /// Read through `reader`, with no neighbouring backend.
    pub fn new(reader: Arc<dyn MacReader>, clock: Arc<dyn Clock>) -> Self {
        Self {
            reader,
            neighbor: Arc::new(NoNeighbor),
            clock,
            engine: None,
        }
    }

    /// This Mac.
    #[cfg(target_os = "macos")]
    pub fn system(clock: Arc<dyn Clock>) -> Self {
        Self::new(Arc::new(crate::capacity::host::mac::SystemMac), clock)
    }

    /// Read the neighbouring backend's status through `neighbor`.
    pub fn with_neighbor(mut self, neighbor: Arc<dyn NeighborStatus>) -> Self {
        self.neighbor = neighbor;
        self
    }

    /// Read the footprint of process `engine` in each sample, or of no
    /// process. The engine's start time is noted now, and a later process
    /// with the same PID is not read, nor is any when the start time cannot
    /// be read now; the footprint is then missing from each sample.
    pub fn watch_engine(&mut self, engine: Option<u32>) {
        self.engine = engine.map(|pid| Engine {
            pid,
            start: self
                .reader
                .rusage(pid)
                .ok()
                .map(|counters| counters.proc_start_abstime),
        });
    }

    fn footprint(&self) -> Option<ProcessFootprint> {
        let engine = self.engine?;
        let counters = self.reader.rusage(engine.pid).ok()?;
        (engine.start == Some(counters.proc_start_abstime)).then(|| {
            ProcessFootprint::from_counters(
                counters.phys_footprint,
                counters.lifetime_max_phys_footprint,
            )
        })
    }
}

impl Sampler for MacSampler {
    type Sample = MacSample;

    fn interval(&self) -> Duration {
        MAC_SAMPLE_INTERVAL
    }

    fn sample(&mut self) -> MacSample {
        let at = self.clock.now();
        MacSample {
            at,
            free_percent: self.reader.free_percent(),
            swap_used_bytes: self.reader.swap().map(|swap| swap.used_bytes),
            engine: self.engine.map(|engine| engine.pid),
            footprint: self.footprint(),
            neighbor: self.neighbor.status(),
        }
    }
}

/// Where a step's peak footprint comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeakSource {
    /// The kernel's lifetime maximum, which rose during the step, so it is
    /// the step's own peak and also catches a spike between two samples.
    LifetimeMaximum,
    /// The largest sampled footprint: the kernel keeps no lifetime maximum,
    /// or it did not rise during the step.
    Sampled,
}

/// A probe engine's peak footprint over one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peak {
    pub bytes: u64,
    pub source: PeakSource,
}

/// Tracks the probe engine's peak footprint over one step.
///
/// The lifetime maximum covers the engine's whole life, so it is a step's
/// peak only when it rose during that step; the probe runs its steps in
/// increasing size so that it does. When the kernel keeps no lifetime
/// maximum, or it did not rise, the peak is the largest sampled footprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepPeak {
    /// The lifetime maximum when the step began.
    start_lifetime: Option<u64>,
    lifetime: Option<u64>,
    sampled: Option<u64>,
    began: bool,
}

impl StepPeak {
    pub fn new() -> Self {
        Self::default()
    }

    /// Account for `sample`. The first sample with a footprint is the
    /// step's start.
    pub fn observe(&mut self, sample: &MacSample) {
        let Some(footprint) = sample.footprint else {
            return;
        };
        if !self.began {
            self.began = true;
            self.start_lifetime = footprint.lifetime_max_bytes;
        }
        self.sampled = self.sampled.max(Some(footprint.current_bytes));
        self.lifetime = self.lifetime.max(footprint.lifetime_max_bytes);
    }

    /// The peak so far, or `None` before any footprint.
    pub fn peak(&self) -> Option<Peak> {
        let sampled = self.sampled?;
        match (self.start_lifetime, self.lifetime) {
            (Some(start), Some(lifetime)) if lifetime > start => Some(Peak {
                bytes: lifetime.max(sampled),
                source: PeakSource::LifetimeMaximum,
            }),
            _ => Some(Peak {
                bytes: sampled,
                source: PeakSource::Sampled,
            }),
        }
    }
}
