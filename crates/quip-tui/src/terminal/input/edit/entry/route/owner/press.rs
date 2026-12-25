//! One expected CSI-u press in a trusted view. The owner handles framing,
//! wiping, cancellation and checking for further buffered bytes. Request
//! all keys as escape codes without requesting release or repeat reports.

/// Retain only the public challenge character and progress through its
/// canonical encoding. A completed or rejected attempt cannot be reused.
#[derive(Default)]
pub(super) struct Press {
    expected: Option<u8>,
    matched: usize,
    closed: bool,
}

impl Press {
    /// Accept the decimal CSI-u code followed by `u`, `;1u` or `;1:1u`.
    /// A release, a repeat or extra input in this read invalidates the key.
    pub(super) fn take(&mut self, expected: u8, bytes: &[u8]) -> Result<bool, ()> {
        if self.closed
            || !matches!(expected, b'0'..=b'9' | b'a'..=b'f' | b'\r')
            || *self.expected.get_or_insert(expected) != expected
        {
            self.closed = true;
            return Err(());
        }

        // Every allowed code has two or three digits. The optional
        // suffixes are prefixes of the explicit unmodified press.
        let digits = [
            b'0' + expected / 100,
            b'0' + expected / 10 % 10,
            b'0' + expected % 10,
        ];
        let code = &digits[usize::from(expected < 100)..];
        let mut pattern = b"\x1b["
            .iter()
            .chain(code)
            .chain(b";1:1")
            .skip(self.matched);
        for (i, byte) in bytes.iter().enumerate() {
            if *byte == b'u' {
                self.closed = true;
                let suffix_len = self.matched.checked_sub(2 + code.len());
                return (i + 1 == bytes.len() && matches!(suffix_len, Some(0 | 2 | 4)))
                    .then_some(true)
                    .ok_or(());
            }
            if pattern.next() != Some(byte) {
                self.closed = true;
                return Err(());
            }
            self.matched += 1;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
