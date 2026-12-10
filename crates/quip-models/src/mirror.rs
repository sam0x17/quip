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
//! This module finds and checks the torrents ([`plan`]). It does not join a
//! swarm.

pub mod api;
pub mod bencode;
pub mod plan;
pub mod torrent;

#[cfg(test)]
mod tests;
