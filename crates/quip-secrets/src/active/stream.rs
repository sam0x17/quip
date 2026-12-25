//! Delay only a possible prefix. A match can overlap another one, even
//! across chunks. Record each covered interval at its start in the ring.
//! A short completed match cannot release bytes of a longer pending match.
use super::{Active, Zeroize, Zeroizing};

pub struct Stream<'a, K> {
    active: &'a Active<K>,
    prefixes: Zeroizing<Vec<usize>>,
    bytes: Zeroizing<Vec<u8>>,
    spans: Zeroizing<Vec<usize>>,
    first: usize,
    len: usize,
    covered: usize,
    changed: bool,
}

impl<'a, K> Stream<'a, K> {
    pub(super) fn new(active: &'a Active<K>) -> Self {
        let size = active
            .entries
            .iter()
            .map(|entry| entry.value.len())
            .max()
            .unwrap_or(0);
        Self {
            active,
            prefixes: Zeroizing::new(vec![0; active.entries.len()]),
            bytes: Zeroizing::new(vec![0; size]),
            spans: Zeroizing::new(vec![0; size]),
            first: 0,
            len: 0,
            covered: 0,
            changed: false,
        }
    }

    /// A copied excerpt may start part way through a value. Match the
    /// longest suffix at its opening, without materializing a secret.
    pub(super) fn protect_start(&mut self, text: &str, cut_end: bool) {
        let bytes = text.as_bytes();
        let n = bytes.len().min(self.bytes.len());
        let mut failure = Zeroizing::new(vec![0usize; n]);
        for i in 1..n {
            let mut j = failure[i - 1];
            while j > 0 && bytes[i] != bytes[j] {
                j = failure[j - 1];
            }
            failure[i] = j + usize::from(bytes[i] == bytes[j]);
        }
        for entry in &self.active.entries {
            let mut length = 0;
            for &b in entry.value.iter() {
                while length > 0 && (length == n || b != bytes[length]) {
                    length = failure[length - 1];
                }
                length += usize::from(bytes[length] == b);
                if cut_end && length == bytes.len() {
                    break;
                }
            }
            self.spans[0] = self.spans[0].max(length);
        }
    }

    /// Forward only these sanitized bytes to previews and durable output.
    /// Call this before splitting into lines, truncation or UTF-8 decoding.
    pub fn push(&mut self, input: &[u8], out: &mut Vec<u8>) {
        if self.bytes.is_empty() {
            out.extend_from_slice(input);
            return;
        }
        let size = self.bytes.len();
        for &b in input {
            let index = (self.first + self.len) % size;
            self.bytes[index] = b;
            self.len += 1;
            let mut keep = 0;
            for (entry, matched) in self.active.entries.iter().zip(self.prefixes.iter_mut()) {
                *matched = entry.advance(*matched, b);
                if *matched == entry.value.len() {
                    let start = (self.first + self.len - *matched) % size;
                    self.spans[start] = self.spans[start].max(*matched);
                    *matched = entry.failure[*matched - 1];
                }
                keep = keep.max(*matched);
            }
            self.release(keep, out);
        }
    }

    fn release(&mut self, keep: usize, out: &mut Vec<u8>) {
        while self.len > keep {
            let span = std::mem::take(&mut self.spans[self.first]);
            if self.covered == 0 {
                if span > 0 {
                    out.extend_from_slice(b"<redacted>");
                    self.changed = true;
                } else {
                    out.push(self.bytes[self.first]);
                }
            }
            self.covered = self.covered.max(span).saturating_sub(1);
            self.bytes[self.first].zeroize();
            self.first = (self.first + 1) % self.bytes.len();
            self.len -= 1;
        }
    }

    /// Only for confirmed EOF. For truncated or interrupted output,
    /// discard the stream instead of releasing its unverified tail.
    pub fn finish(self, out: &mut Vec<u8>) -> bool {
        self.end(out, false)
    }

    pub(super) fn end(mut self, out: &mut Vec<u8>, cut_end: bool) -> bool {
        if cut_end && self.len > 0 {
            self.spans[self.first] = self.spans[self.first].max(self.len);
        }
        self.release(0, out);
        self.changed
    }
}
