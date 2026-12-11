//! The Pirate Face fallback for model downloads.
//!
//! Hugging Face stays the primary source. When it is unreachable or refuses a
//! download (see [`crate::download::DownloadError::fallback_reason`]), the
//! pinned files can come from Pirate Face, a mirror that publishes model
//! repositories as BitTorrent torrents. Nothing Pirate Face says is trusted for
//! integrity: files are matched to Quip's pins by SHA-256, and every byte is
//! checked against the same pinned size and SHA-256 as an HTTP download before
//! it is installed.
//!
//! [`fetch_model`] is the entry point: it downloads from Hugging Face, decides
//! whether the run may fall back, asks the caller's notice gate, and only then
//! joins the swarm. [`plan`] finds and checks the torrents; [`swarm`] fetches
//! their files into the destination's partial slots through [`storage`] and
//! publishes each file once it matches its pin.

pub mod api;
pub mod bencode;
pub mod fetch;
pub mod plan;
pub mod storage;
pub mod swarm;
pub mod torrent;

pub use fetch::{
    Fallback, FetchError, FetchNotice, FetchOptions, FetchSummary, FetchUpdate, NoGate,
    NoticeDecision, NoticeTorrent, SwarmNotice, fetch_model,
};

#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub mod testing;
#[cfg(test)]
mod tests;
