//! What Quip learns about one Claude endpoint for the daemon's lifetime.
//!
//! Provider clones share one [`EndpointMemory`], and the runtime can share
//! one per endpoint key across providers (EP §5.6.1, §15 Q1): whether
//! requests need `?beta=true`, whether `count_tokens` answers, the Models
//! API's listing for ten minutes, and whether the endpoint sent a
//! subscription signal not yet shown.

use super::discovery::DiscoveredModel;
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a Models API answer is reused.
pub const MODELS_TTL: Duration = Duration::from_secs(600);

/// Whether a custom base URL needs `?beta=true` on its Messages paths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BetaQuery {
    /// Not learned yet: a 404 retries once with the query.
    #[default]
    Unknown,
    /// The query made a 404 go away; every request sends it.
    Needed,
    /// Requests work without it, or it didn't help.
    NotNeeded,
}

/// Whether the endpoint answers `POST /v1/messages/count_tokens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CountTokensSupport {
    #[default]
    Unknown,
    Supported,
    /// It answered 404, 405 or 501.
    Unsupported,
}

/// A Models API answer: the listing, or `None` when the endpoint has none.
type Listing = Option<Vec<DiscoveredModel>>;

#[derive(Debug, Default)]
struct State {
    beta: BetaQuery,
    count_tokens: CountTokensSupport,
    models: Option<(Instant, Listing)>,
    subscription_seen: bool,
    subscription_shown: bool,
}

/// One endpoint's memory.
#[derive(Debug, Default)]
pub struct EndpointMemory {
    state: Mutex<State>,
}

impl EndpointMemory {
    /// A memory that already knows whether the endpoint answers
    /// `count_tokens`, as one that has answered before would.
    pub fn with_count_tokens(count_tokens: CountTokensSupport) -> Self {
        Self {
            state: Mutex::new(State {
                count_tokens,
                ..State::default()
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn beta_query(&self) -> BetaQuery {
        self.state().beta
    }

    pub(crate) fn set_beta_query(&self, value: BetaQuery) {
        self.state().beta = value;
    }

    pub fn count_tokens(&self) -> CountTokensSupport {
        self.state().count_tokens
    }

    /// Records a `count_tokens` answer. Once unsupported, the endpoint stays
    /// so for the daemon's lifetime.
    pub(crate) fn set_count_tokens(&self, value: CountTokensSupport) {
        let mut state = self.state();
        if state.count_tokens != CountTokensSupport::Unsupported {
            state.count_tokens = value;
        }
    }

    /// The cached Models API answer while it is fresh: `Some(None)` when the
    /// endpoint has no Models API.
    pub fn models(&self) -> Option<Listing> {
        let state = self.state();
        let (at, models) = state.models.as_ref()?;
        (at.elapsed() < MODELS_TTL).then(|| models.clone())
    }

    pub(crate) fn set_models(&self, models: Listing) {
        self.state().models = Some((Instant::now(), models));
    }

    pub(crate) fn note_subscription(&self) {
        self.state().subscription_seen = true;
    }

    /// True once after a non-first-party response carried subscription
    /// rate-limit headers: the runtime shows its one notice
    /// (`claude.subscription_gateway`) then.
    pub fn take_subscription_notice(&self) -> bool {
        let mut state = self.state();
        if state.subscription_seen && !state.subscription_shown {
            state.subscription_shown = true;
            true
        } else {
            false
        }
    }
}

/// The seals one chat's endpoint rejected (EP §5.4.3). After a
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
