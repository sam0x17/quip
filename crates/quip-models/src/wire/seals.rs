//! The seals a chat's endpoint rejected, shared by the hosted wire
//! providers (EP §5.4.3).

use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    sync::Mutex,
};

/// The longest seal kept; a longer one leaves its thinking unsealed (EP
/// §5.4.2).
pub const MAX_SEAL_BYTES: usize = 1024 * 1024;

/// The seals one chat's endpoint rejected (EP §5.4.3), for either family. After a
/// strip-and-retry, later requests of the chat leave out every seal the
/// rejected request carried and keep newer ones, and the epoch advances so
/// an estimate anchored on an earlier request is not reused. Held in memory
/// only: a restarted daemon tries the seals again, and the strip-and-retry
/// recovers once more if the endpoint still refuses them.
#[derive(Debug, Default)]
pub struct SealMemory {
    state: Mutex<SealState>,
}

#[derive(Debug, Default)]
struct SealState {
    epoch: u64,
    stale: HashSet<u64>,
}

impl SealMemory {
    fn state(&self) -> std::sync::MutexGuard<'_, SealState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many strip-and-retries this chat has had.
    pub fn epoch(&self) -> u64 {
        self.state().epoch
    }

    /// Whether a seal with this payload was in a rejected request.
    pub fn is_stale(&self, payload: &str) -> bool {
        self.state().stale.contains(&seal_key(payload))
    }

    /// Records a rejected request's seals, by `seal_key`, and advances the
    /// epoch.
    pub fn retire(&self, keys: &[u64]) {
        let mut state = self.state();
        state.stale.extend(keys.iter().copied());
        state.epoch = state.epoch.saturating_add(1);
    }
}

/// A seal's identity in [`SealMemory`]: a hash of its payload, so the memory
/// keeps no seal text.
pub(crate) fn seal_key(payload: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    payload.hash(&mut hasher);
    hasher.finish()
}
