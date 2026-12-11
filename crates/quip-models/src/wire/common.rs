//! What the hosted wire providers share in error handling: the scrubber
//! provider text passes through, and the time helpers for usage-limit
//! resets.

use quip_types::TimestampMs;
use serde_json::Value;
use std::{
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// Scrubs provider text before it is cut or shown. The direct provider's
/// scrubber knows the endpoint's secrets
/// ([`crate::external::http::HttpClient::scrub`]); [`ProviderScrub::patterns`]
/// knows only the credential shapes.
#[derive(Clone)]
pub struct ProviderScrub(Arc<dyn Fn(&str) -> String + Send + Sync>);

impl ProviderScrub {
    pub fn new(scrub: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self(Arc::new(scrub))
    }

    /// The credential-shape patterns alone.
    pub fn patterns() -> Self {
        Self::new(|text| quip_external_config::scrub::scrub(text, &[]))
    }

    pub fn scrub(&self, text: &str) -> String {
        (self.0)(text)
    }
}

impl Default for ProviderScrub {
    fn default() -> Self {
        Self::patterns()
    }
}

impl fmt::Debug for ProviderScrub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProviderScrub")
    }
}

/// A `resets_at` value: Unix seconds, or milliseconds when it is that large.
pub(crate) fn timestamp(value: &Value) -> Option<TimestampMs> {
    let number = value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    Some(if number > 100_000_000_000 {
        number
    } else {
        number.saturating_mul(1_000)
    })
}

pub(crate) fn now_ms() -> TimestampMs {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// "2 h 5 min", "40 min", "under a minute".
pub(crate) fn duration_words(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000);
    match (minutes / 60, minutes % 60) {
        (0, 0) => "under a minute".into(),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}
