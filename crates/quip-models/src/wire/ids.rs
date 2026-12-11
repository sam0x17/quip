//! Call ids and tool names in history, as the hosted APIs take them (EP
//! §5.4.3, §7.3): an id or name an API would refuse becomes a stable hash,
//! so a call and its result always agree.

use sha2::{Digest, Sha256};
use std::borrow::Cow;

/// Whether both hosted APIs take `value` as a call id: the Messages API's
/// `tool_use` id pattern, `^[a-zA-Z0-9_-]+$`, at most 64 characters, which
/// also fits a Responses `call_id`.
pub fn valid_wire_call_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The call id on the wire: the id itself when the API takes it, else `q_`
/// and the first 26 characters of the base32 SHA-256 of the id (§5.4.3).
pub fn wire_call_id(id: &str) -> Cow<'_, str> {
    if valid_wire_call_id(id) {
        return Cow::Borrowed(id);
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut encoded = base32(&digest);
    encoded.truncate(26);
    Cow::Owned(format!("q_{encoded}"))
}

/// A history tool name on the wire: the name itself when the API takes it,
/// else `t_` and the first 16 hex characters of its SHA-256.
pub fn wire_tool_name(name: &str) -> Cow<'_, str> {
    if valid_wire_call_id(name) {
        return Cow::Borrowed(name);
    }
    let digest = Sha256::digest(name.as_bytes());
    let mut hex = String::with_capacity(18);
    hex.push_str("t_");
    for byte in &digest[..8] {
        hex.push_str(&format!("{byte:02x}"));
    }
    Cow::Owned(hex)
}

/// RFC 4648 base32, upper case, without padding.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}
