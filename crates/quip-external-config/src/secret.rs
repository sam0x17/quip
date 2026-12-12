//! The credential value type (EP §10.2).
//!
//! A [`Secret`] holds a credential in a buffer that is zeroed when it is
//! dropped. It has no `Clone`, `Display` or `Serialize`, and its `Debug`
//! prints `Secret(<redacted>)`. [`Secret::expose`] is public because the
//! external HTTP layer lives in another crate, and the workspace
//! `clippy.toml` forbids it everywhere else.

use std::fmt;
use zeroize::Zeroizing;

pub struct Secret(Zeroizing<Box<str>>);

impl Secret {
    pub fn new(value: &str) -> Self {
        Self(Zeroizing::new(Box::from(value)))
    }

    /// Takes `value` and zeroes its buffer after the copy.
    pub fn from_string(value: String) -> Self {
        let value = Zeroizing::new(value);
        Self::new(&value)
    }

    /// The value, for the one place that puts it on the wire:
    /// `quip-models`' external HTTP layer. Clippy refuses every other caller.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The value inside this crate: guards, header parsing and scrubbing.
    pub(crate) fn value(&self) -> &str {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn starts_with(&self, prefix: &str) -> bool {
        self.0.starts_with(prefix)
    }

    /// Whether the value equals `candidate`, without handing it out.
    pub fn matches(&self, candidate: &str) -> bool {
        &**self.0 == candidate
    }

    /// A second copy, for a value that fills more than one slot.
    pub(crate) fn duplicate(&self) -> Self {
        Self::new(&self.0)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_value() {
        let secret = Secret::from_string("QUIP-SECRET-UNIT-0123456789".to_owned());
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        assert_eq!(format!("{:?}", Some(&secret)), "Some(Secret(<redacted>))");
        assert!(secret.matches("QUIP-SECRET-UNIT-0123456789"));
        assert!(!secret.matches("QUIP-SECRET-UNIT"));
        assert!(secret.starts_with("QUIP-"));
        assert_eq!(secret.len(), 27);
        assert_eq!(secret.duplicate().value(), secret.value());
    }
}
