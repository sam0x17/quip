//! Torrent validation before any BitTorrent code reads the bytes.
//!
//! A torrent comes from a community listing, so its content is untrusted.
//! [`Torrent::parse`] bounds every field that a BitTorrent library would use
//! for arithmetic or allocation, computes the v1 infohash itself, and keeps
//! the raw `info` bytes. [`Torrent::rebuild`] then writes new metainfo around
//! those bytes with only allowlisted trackers, so the infohash is unchanged and
//! nothing else from the original outer dictionary survives.

use super::bencode::{self, BencodeError, put_bytes};
use reqwest::Url;
use sha1::{Digest, Sha1};
use std::{collections::BTreeSet, fmt::Write as _};

/// Largest `.torrent` accepted, as the reference client caps it.
pub const MAX_TORRENT_BYTES: usize = bencode::MAX_INPUT_BYTES;
pub const MIN_PIECE_LENGTH: u64 = 16 * 1024;
pub const MAX_PIECE_LENGTH: u64 = 64 * 1024 * 1024;
/// Files plus pad entries.
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_TOTAL_LENGTH: u64 = 4 << 40;
pub const MAX_PIECES: u64 = 1 << 22;
pub const MAX_PATH_COMPONENTS: usize = 64;
pub const MAX_COMPONENT_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;
/// Trackers kept in a rebuilt torrent.
pub const MAX_TRACKERS: usize = 8;
/// Announce URLs read from a torrent; any beyond are ignored.
const MAX_ANNOUNCE_URLS: usize = 64;
const MAX_TRACKER_URL_BYTES: usize = 1024;
/// The tracker every Pirate Face torrent names. Other hosts are allowed only
/// when the site's `/api/trackers` answer names them.
pub const PIRATE_FACE_TRACKER_HOST: &str = "tracker.pirateface.co";

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TorrentError {
    #[error(transparent)]
    Bencode(#[from] BencodeError),
    #[error("{0}")]
    Invalid(&'static str),
}

fn invalid<T>(reason: &'static str) -> Result<T, TorrentError> {
    Err(TorrentError::Invalid(reason))
}

/// One entry of the v1 file list. A single-file torrent has one entry named
/// after the torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    /// Path components joined with `/`, relative to the torrent's directory.
    pub path: String,
    pub length: u64,
    /// Offset of the first byte in the torrent's concatenated data.
    pub offset: u64,
    /// A BEP 47 pad entry (`attr` exactly `p`).
    pub pad: bool,
    /// BEP 47 attributes of a non-pad file, if any.
    pub attributes: Option<String>,
    /// The entry carries a `symlink path`.
    pub symlink: bool,
}

/// A torrent that passed every limit.
#[derive(Clone, Debug)]
pub struct Torrent {
    infohash: String,
    piece_length: u64,
    total_length: u64,
    files: Vec<TorrentFile>,
    trackers: Vec<String>,
    info: Vec<u8>,
}

impl Torrent {
    pub fn parse(bytes: &[u8]) -> Result<Self, TorrentError> {
        if bytes.len() > MAX_TORRENT_BYTES {
            return invalid("torrent exceeds 4,000,000 bytes");
        }
        let root = bencode::parse(bytes)?;
        if !root.is_dict() {
            return invalid("torrent is not a dictionary");
        }
        let Some(info) = root.get(b"info").filter(|info| info.is_dict()) else {
            return invalid("torrent has no info dictionary");
        };
        let infohash = hex(&Sha1::digest(info.raw()));
        let trackers = announce_urls(&root);

        let mut piece_length = None;
        let mut pieces = None;
        let mut name = None;
        let mut length = None;
        let mut file_list = None;
        let mut attributes = None;
        let mut symlink = false;
        for (key, value) in info.dict().into_iter().flatten() {
            match key {
                b"piece length" => piece_length = Some(value),
                b"pieces" => pieces = Some(value),
                b"name" => name = Some(value),
                b"length" => length = Some(value),
                b"files" => file_list = Some(value),
                b"attr" => attributes = Some(value),
                b"symlink path" => symlink = true,
                // Hybrid torrents also carry `meta version` and `file tree`;
                // pieces are checked against v1 hashes only.
                _ => {}
            }
        }
        let Some(piece_length) = piece_length.and_then(|value| value.as_int()) else {
            return invalid("torrent has no integer piece length");
        };
        let piece_length = u64::try_from(piece_length).unwrap_or(0);
        if !(MIN_PIECE_LENGTH..=MAX_PIECE_LENGTH).contains(&piece_length)
            || !piece_length.is_power_of_two()
        {
            return invalid("piece length is not a power of two from 16 KiB to 64 MiB");
        }
        let Some(name) = name.and_then(|value| value.as_str()) else {
            return invalid("torrent name is missing or not UTF-8");
        };
        if !valid_component(name.as_bytes()) {
            return invalid("torrent name is not a safe path component");
        }

        let mut files = Vec::new();
        match (length, file_list) {
            (Some(length), None) => {
                let length = non_negative(length.as_int())?;
                let attributes = attributes.map(attribute).transpose()?;
                if attributes.as_deref().is_some_and(|attr| attr.contains('p')) {
                    return invalid("a single-file torrent cannot be a pad");
                }
                files.push(TorrentFile {
                    path: name.to_owned(),
                    length,
                    offset: 0,
                    pad: false,
                    attributes,
                    symlink,
                });
            }
            (None, Some(list)) => {
                let Some(entries) = list.list() else {
                    return invalid("torrent file list is not a list");
                };
                for entry in entries {
                    if files.len() == MAX_ENTRIES {
                        return invalid("torrent has more than 10,000 entries");
                    }
                    files.push(file_entry(&entry)?);
                }
            }
            (Some(_), Some(_)) => return invalid("torrent has both a length and a file list"),
            (None, None) => return invalid("torrent has no v1 file list"),
        }
        if files.is_empty() {
            return invalid("torrent has no files");
        }

        let mut total: u64 = 0;
        let mut paths = BTreeSet::new();
        for file in &mut files {
            if file.pad && (file.length == 0 || file.length >= piece_length) {
                return invalid("pad entry is empty or not shorter than a piece");
            }
            if !file.pad && !paths.insert(file.path.clone()) {
                return invalid("torrent repeats a file path");
            }
            file.offset = total;
            total = total
                .checked_add(file.length)
                .filter(|total| *total <= MAX_TOTAL_LENGTH)
                .ok_or(TorrentError::Invalid("torrent is larger than 4 TiB"))?;
        }
        if total == 0 {
            return invalid("torrent holds no data");
        }
        let piece_count = total.div_ceil(piece_length);
        if piece_count > MAX_PIECES {
            return invalid("torrent has more than 4,194,304 pieces");
        }
        let Some(pieces) = pieces.and_then(|value| value.as_bytes()) else {
            return invalid("torrent has no piece hashes");
        };
        if pieces.len() as u64 != piece_count * 20 {
            return invalid("piece hashes do not match the piece count");
        }
        Ok(Self {
            infohash,
            piece_length,
            total_length: total,
            files,
            trackers,
            info: info.raw().to_vec(),
        })
    }

    /// The v1 infohash as 40 lowercase hex digits.
    pub fn infohash(&self) -> &str {
        &self.infohash
    }

    pub fn piece_length(&self) -> u64 {
        self.piece_length
    }

    pub fn total_length(&self) -> u64 {
        self.total_length
    }

    pub fn files(&self) -> &[TorrentFile] {
        &self.files
    }

    /// Announce URLs from the original torrent, unfiltered.
    pub fn trackers(&self) -> &[String] {
        &self.trackers
    }

    /// The index of the one non-pad file at `path`.
    pub fn find(&self, path: &str) -> Option<usize> {
        self.files
            .iter()
            .position(|file| !file.pad && file.path == path)
    }

    /// Check that the file at `index` can be fetched on its own into a pin of
    /// `size` bytes: same length, a plain file, and no piece shared with the
    /// bytes of another non-pad file.
    pub fn check_selected(&self, index: usize, size: u64) -> Result<(), &'static str> {
        let file = self.files.get(index).ok_or("torrent has no such file")?;
        if file.pad {
            return Err("torrent entry is a pad");
        }
        if file.length != size {
            return Err("torrent file length differs from the pinned size");
        }
        if file
            .attributes
            .as_deref()
            .is_some_and(|attr| !attr.is_empty())
            || file.symlink
        {
            return Err("torrent file has attributes or is a symlink");
        }
        if file.offset % self.piece_length != 0 {
            return Err("torrent file does not start on a piece boundary");
        }
        let end = file.offset + file.length;
        let piece_end = end
            .div_ceil(self.piece_length)
            .saturating_mul(self.piece_length)
            .min(self.total_length);
        let shares_piece = self.files[index + 1..]
            .iter()
            .take_while(|next| next.offset < piece_end)
            .any(|next| !next.pad && next.length > 0);
        if shares_piece {
            return Err("torrent file does not end on a piece boundary");
        }
        Ok(())
    }

    /// New metainfo with the original `info` bytes and only `trackers`.
    /// Every other outer key is dropped. Without trackers the torrent runs
    /// on the DHT alone.
    pub fn rebuild(&self, trackers: &[String]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.info.len() + 64 + trackers.len() * 64);
        out.push(b'd');
        if let Some(first) = trackers.first() {
            put_bytes(&mut out, b"announce");
            put_bytes(&mut out, first.as_bytes());
            put_bytes(&mut out, b"announce-list");
            out.push(b'l');
            for tracker in trackers {
                out.push(b'l');
                put_bytes(&mut out, tracker.as_bytes());
                out.push(b'e');
            }
            out.push(b'e');
        }
        put_bytes(&mut out, b"info");
        out.extend_from_slice(&self.info);
        out.push(b'e');
        out
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}").expect("write to String");
    }
    encoded
}

fn non_negative(value: Option<i64>) -> Result<u64, TorrentError> {
    value
        .and_then(|value| u64::try_from(value).ok())
        .ok_or(TorrentError::Invalid("file length is missing or negative"))
}

fn attribute(value: bencode::Value<'_>) -> Result<String, TorrentError> {
    value
        .as_str()
        .filter(|attr| attr.len() <= 16)
        .map(str::to_owned)
        .ok_or(TorrentError::Invalid("file attributes are not text"))
}

fn file_entry(entry: &bencode::Value<'_>) -> Result<TorrentFile, TorrentError> {
    if !entry.is_dict() {
        return invalid("file entry is not a dictionary");
    }
    let mut length = None;
    let mut path = None;
    let mut attributes = None;
    let mut symlink = false;
    for (key, value) in entry.dict().into_iter().flatten() {
        match key {
            b"length" => length = Some(value),
            b"path" => path = Some(value),
            b"attr" => attributes = Some(attribute(value)?),
            b"symlink path" => symlink = true,
            _ => {}
        }
    }
    let length = non_negative(length.and_then(|value| value.as_int()))?;
    let Some(components) = path.and_then(|value| value.list()) else {
        return invalid("file path is not a list");
    };
    let mut joined = String::new();
    let mut count = 0;
    for component in components {
        count += 1;
        if count > MAX_PATH_COMPONENTS {
            return invalid("file path has more than 64 components");
        }
        let Some(bytes) = component.as_bytes().filter(|bytes| valid_component(bytes)) else {
            return invalid("file path has an unsafe component");
        };
        let text = std::str::from_utf8(bytes)
            .map_err(|_| TorrentError::Invalid("file path is not UTF-8"))?;
        if !joined.is_empty() {
            joined.push('/');
        }
        joined.push_str(text);
        if joined.len() > MAX_PATH_BYTES {
            return invalid("file path is longer than 4,096 bytes");
        }
    }
    if count == 0 {
        return invalid("file path is empty");
    }
    let pad = attributes.as_deref().is_some_and(|attr| attr.contains('p'));
    if pad && attributes.as_deref() != Some("p") {
        return invalid("pad entry has other attributes");
    }
    Ok(TorrentFile {
        path: joined,
        length,
        offset: 0,
        pad,
        attributes: attributes.filter(|_| !pad),
        symlink,
    })
}

fn valid_component(bytes: &[u8]) -> bool {
    (1..=MAX_COMPONENT_BYTES).contains(&bytes.len())
        && bytes != b"."
        && bytes != b".."
        && !bytes.iter().any(|byte| matches!(byte, b'/' | b'\\' | 0))
        && std::str::from_utf8(bytes).is_ok()
}

fn announce_urls(root: &bencode::Value<'_>) -> Vec<String> {
    let mut urls = Vec::new();
    let mut push = |value: bencode::Value<'_>| {
        if urls.len() < MAX_ANNOUNCE_URLS
            && let Some(url) = value
                .as_str()
                .filter(|url| url.len() <= MAX_TRACKER_URL_BYTES)
            && !urls.iter().any(|known| known == url)
        {
            urls.push(url.to_owned());
        }
    };
    if let Some(announce) = root.get(b"announce") {
        push(announce);
    }
    if let Some(tiers) = root.get(b"announce-list").and_then(|value| value.list()) {
        for tier in tiers {
            for url in tier.list().into_iter().flatten() {
                push(url);
            }
        }
    }
    urls
}

/// Tracker hosts Quip may announce to: Pirate Face's own tracker, plus hosts
/// the site's `/api/trackers` answer names that pass the same URL rules.
#[derive(Clone, Debug)]
pub struct TrackerAllowlist {
    hosts: BTreeSet<String>,
}

impl Default for TrackerAllowlist {
    fn default() -> Self {
        Self {
            hosts: BTreeSet::from([PIRATE_FACE_TRACKER_HOST.to_owned()]),
        }
    }
}

impl TrackerAllowlist {
    /// Allow the hosts of the site's tracker URLs that pass [`tracker_url`].
    pub fn extend_from_site(&mut self, urls: &[String]) {
        self.hosts.extend(
            urls.iter()
                .filter_map(|url| tracker_url(url).map(|(_, host)| host)),
        );
    }

    pub fn allows(&self, url: &str) -> bool {
        tracker_url(url).is_some_and(|(_, host)| self.hosts.contains(&host))
    }
}

/// The kept trackers for a rebuilt torrent: the torrent's allowed URLs, then
/// the site's, normalized and deduplicated, at most [`MAX_TRACKERS`].
pub fn select_trackers(
    torrent: &[String],
    site: &[String],
    allow: &TrackerAllowlist,
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for url in torrent.iter().chain(site) {
        if kept.len() == MAX_TRACKERS {
            break;
        }
        if let Some((normalized, host)) = tracker_url(url)
            && allow.hosts.contains(&host)
            && !kept.contains(&normalized)
        {
            kept.push(normalized);
        }
    }
    kept
}

/// A tracker URL Quip may contact, normalized, with its lowercase host. Only
/// `udp` and `https`: plain `http` can be redirected by anyone on the path,
/// and a tracker client follows redirects. The host must be a public-looking
/// DNS name: no IP literal, no numeric name that a resolver would read as an
/// address, and no `localhost` or other local-only name.
pub fn tracker_url(url: &str) -> Option<(String, String)> {
    if url.len() > MAX_TRACKER_URL_BYTES {
        return None;
    }
    let mut parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "udp" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.port() == Some(0)
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !public_dns_name(&host) {
        return None;
    }
    // Hosts of non-special schemes such as `udp` keep their case when parsed.
    parsed.set_host(Some(&host)).ok()?;
    Some((parsed.to_string(), host))
}

fn public_dns_name(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.bytes().any(|byte| byte.is_ascii_alphabetic()))
        && !["localhost", "local", "internal", "lan", "home", "arpa"]
            .iter()
            .any(|local| labels.last() == Some(local))
}
