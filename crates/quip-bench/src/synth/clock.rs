//! Deterministic identifiers with the same layout as production IDs.

use super::rng::SplitMix64;
use quip_types::TimestampMs;
use uuid::Uuid;

/// 2026-01-01T00:00:00Z, where every generated history starts.
pub const EPOCH_MS: TimestampMs = 1_767_225_600_000;
/// The clock advances this far for each node, so a history of N nodes spans
/// N seconds.
pub const NODE_STEP_MS: TimestampMs = 1_000;
const DAY_MS: TimestampMs = 24 * 60 * 60 * 1_000;
/// The shared tail starts 30 days after the epoch, later than the last node of
/// any prefix, so its node IDs sort after every prefix node in every profile.
pub const TAIL_EPOCH_MS: TimestampMs = EPOCH_MS + 30 * DAY_MS;
/// Sessions newer than a host's target start a day after the tail.
pub const NEWER_EPOCH_MS: TimestampMs = TAIL_EPOCH_MS + DAY_MS;

/// UUIDv7 values from a deterministic millisecond clock, with the 74 random
/// bits drawn from a seeded stream. IDs from one clock sort by creation like
/// production IDs (`Uuid::now_v7`).
#[derive(Clone, Debug)]
pub struct IdClock {
    now: TimestampMs,
    rng: SplitMix64,
}

impl IdClock {
    pub fn new(start: TimestampMs, rng: SplitMix64) -> Self {
        Self { now: start, rng }
    }

    pub fn now(&self) -> TimestampMs {
        self.now
    }

    /// Advance one node step and return the new time.
    pub fn tick(&mut self) -> TimestampMs {
        self.now += NODE_STEP_MS;
        self.now
    }

    /// A UUIDv7 stamped with the current time.
    pub fn uuid(&mut self) -> Uuid {
        let mut random = [0_u8; 10];
        self.rng.fill(&mut random);
        uuid::Builder::from_unix_timestamp_millis(self.now, &random).into_uuid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_the_v7_layout_and_the_clock_time() {
        let mut clock = IdClock::new(EPOCH_MS, SplitMix64::new(3));
        let first = clock.uuid();
        assert_eq!(first.get_version_num(), 7);
        let (seconds, nanos) = first.get_timestamp().unwrap().to_unix();
        assert_eq!(seconds * 1_000 + u64::from(nanos) / 1_000_000, EPOCH_MS);
        clock.tick();
        let second = clock.uuid();
        assert!(second > first);
        let mut again = IdClock::new(EPOCH_MS, SplitMix64::new(3));
        assert_eq!(again.uuid(), first);
    }
}
