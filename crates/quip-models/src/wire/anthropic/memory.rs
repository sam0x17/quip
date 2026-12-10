//! What Quip learns about one Claude endpoint for the daemon's lifetime.
//!
//! Provider clones share one [`EndpointMemory`], and the runtime can share
//! one per endpoint key across providers (EP §5.6.1, §15 Q1): whether
//! requests need `?beta=true`, whether `count_tokens` answers, the Models
//! API's listing for ten minutes, and whether the endpoint sent a
//! subscription signal not yet shown.

use std::sync::Mutex;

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

#[derive(Debug, Default)]
struct State {
    beta: BetaQuery,
    count_tokens: CountTokensSupport,
    subscription_seen: bool,
    subscription_shown: bool,
}

/// One endpoint's memory.
#[derive(Debug, Default)]
pub struct EndpointMemory {
    state: Mutex<State>,
}

impl EndpointMemory {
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
