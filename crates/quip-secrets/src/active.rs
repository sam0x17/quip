//! Volatile, scoped exact matches for explicitly entered secrets. Unlike
//! environment discovery, every nonempty value counts, even a short path.
//! The caller owns the chat boundary and issues fresh, non-recycled keys.
//! Keep these out of the long-lived provider credential cache.
use std::{borrow::Cow, io::Write, ops::Range};
use zeroize::{Zeroize, Zeroizing};

mod stream;
mod vault;
pub use stream::Stream;
pub use vault::{Filter, ProtectedInput, Vault};
#[cfg(test)]
mod tests;

const CAPACITY: usize = 16;
const MAX_MARKERS: usize = 256;
pub const MAX_BYTES: usize = 16 * 1024;
/// Read an incoming value directly into its final, zeroizing allocation.
pub type ProtectedBytes = Zeroizing<Vec<u8>>;

#[derive(Debug, PartialEq, Eq)]
pub struct Unavailable;

/// No Clone, serde or Debug implementation. The matching table contains
/// only prefix lengths, and is also wiped with its value.
struct Entry<K> {
    key: K,
    redact_only: bool,
    value: Zeroizing<Vec<u8>>,
    failure: Zeroizing<Vec<usize>>,
}

impl<K> Entry<K> {
    fn advance(&self, mut matched: usize, byte: u8) -> usize {
        while matched > 0 && self.value[matched] != byte {
            matched = self.failure[matched - 1];
        }
        matched + usize::from(self.value[matched] == byte)
    }

    fn new(key: K, value: Zeroizing<Vec<u8>>) -> Self {
        let mut entry = Self {
            key,
            redact_only: false,
            failure: Zeroizing::new(vec![0; value.len()]),
            value,
        };
        for i in 1..entry.value.len() {
            entry.failure[i] = entry.advance(entry.failure[i - 1], entry.value[i]);
        }
        entry
    }
}

/// Each value has a single owner. Give readers only the scrubber and
/// resolve an approved action at the final input pipe, after journaling
/// the public template. Revocation drops the entry and its match table.
pub struct Active<K> {
    entries: Vec<Entry<K>>,
    // Sampled alongside entries under the vault lock. Never reuse an
    // earlier generation on overflow or after the owner goes away.
    revocations: Option<u64>,
}

impl<K> Default for Active<K> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            revocations: Some(0),
        }
    }
}

impl<K: Eq + AsRef<str>> Active<K> {
    pub fn insert(&mut self, key: K, value: Zeroizing<Vec<u8>>) -> Result<(), Unavailable> {
        if !(1..=MAX_BYTES).contains(&value.len())
            || std::str::from_utf8(&value).is_err()
            || self.entries.len() >= CAPACITY
            || self.contains(&key)
        {
            return Err(Unavailable);
        }
        self.entries.push(Entry::new(key, value));
        Ok(())
    }

    pub fn contains(&self, key: &K) -> bool {
        self.entries.iter().any(|entry| &entry.key == key)
    }

    pub fn clear(&mut self, key: &K) -> bool {
        if let Some(index) = self.entries.iter().position(|entry| &entry.key == key) {
            self.revocations = self.revocations.and_then(|n| n.checked_add(1));
            self.entries.swap_remove(index);
            true
        } else {
            false
        }
    }

    /// Check the entire plan, including the final reference, before
    /// writing a byte. Neither the command nor its environment is expanded.
    /// A pipe error after the first write has an unknown effect.
    pub fn write_input(
        &self,
        template: &str,
        markers: &[(Range<usize>, K)],
        sink: &mut std::process::ChildStdin,
    ) -> Result<(), Unavailable> {
        self.write_checked(template, markers, sink)
    }

    fn write_checked(
        &self,
        template: &str,
        markers: &[(Range<usize>, K)],
        sink: &mut impl Write,
    ) -> Result<(), Unavailable> {
        if template.len() > MAX_BYTES || !(1..=MAX_MARKERS).contains(&markers.len()) {
            return Err(Unavailable);
        }
        let mut cursor = 0;
        let mut pieces = Vec::with_capacity(markers.len());
        for (range, key) in markers {
            if range.start < cursor
                || range.is_empty()
                || template.get(range.clone()) != Some(key.as_ref())
            {
                return Err(Unavailable);
            }
            let entry = self
                .entries
                .iter()
                .find(|entry| !entry.redact_only && &entry.key == key)
                .ok_or(Unavailable)?;
            pieces.push((
                &template.as_bytes()[cursor..range.start],
                entry.value.as_slice(),
            ));
            cursor = range.end;
        }
        for (public, value) in pieces {
            sink.write_all(public).map_err(|_| Unavailable)?;
            sink.write_all(value).map_err(|_| Unavailable)?;
        }
        sink.write_all(&template.as_bytes()[cursor..])
            .map_err(|_| Unavailable)
    }
}

impl<K> Active<K> {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The borrow pins the exact set for this operation. Drop an unfinished
    /// stream on cancellation, without publishing its withheld suffix.
    pub fn stream(&self) -> Stream<'_, K> {
        Stream::new(self)
    }

    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_excerpt(text, false, false)
    }

    pub fn redact_excerpt<'a>(
        &self,
        text: &'a str,
        cut_start: bool,
        cut_end: bool,
    ) -> Cow<'a, str> {
        if self.is_empty() || text.is_empty() {
            return Cow::Borrowed(text);
        }
        // A byte cut inside a UTF-8 character can leave replacement
        // characters ahead of a suffix or after a prefix. The original
        // bytes are gone, so withhold an ambiguous excerpt as a unit.
        if (cut_start && text.starts_with(char::REPLACEMENT_CHARACTER))
            || (cut_end && text.ends_with(char::REPLACEMENT_CHARACTER))
        {
            return Cow::Owned("<redacted>".into());
        }
        let mut stream = self.stream();
        if cut_start {
            stream.protect_start(text, cut_end);
        }
        let mut out = Vec::with_capacity(text.len());
        stream.push(text.as_bytes(), &mut out);
        let changed = stream.end(&mut out, cut_end);
        if changed {
            Cow::Owned(String::from_utf8(out).expect("matched complete UTF-8 values"))
        } else {
            Cow::Borrowed(text)
        }
    }

    /// For an owned input wipe the original allocation before replacing it.
    pub fn scrub(&self, text: &mut String) -> bool {
        if let Cow::Owned(safe) = self.redact(text) {
            text.zeroize();
            *text = safe;
            return true;
        }
        false
    }
}
