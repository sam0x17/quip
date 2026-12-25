//! A chat owns its vault. Filters can be passed to memory writers and
//! executors without giving them a way to use, replace or retain a value.
use super::{Active, Cow, MAX_BYTES, Range, Unavailable, Zeroize, Zeroizing};
use std::io;
use std::sync::{Arc, RwLock, Weak};

/// Borrow only for the authorized command's stdin. Dropping a pending
/// command also wipes its input, including on cancellation.
pub struct ProtectedInput(Zeroizing<Vec<u8>>);

impl ProtectedInput {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// Measure the validated input without copying any of its contents.
struct Length(usize);

impl io::Write for Length {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("input too large"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Vault<K> {
    state: Arc<RwLock<Active<K>>>,
}

impl<K> Default for Vault<K> {
    fn default() -> Self {
        Self {
            state: Arc::default(),
        }
    }
}

impl<K> Vault<K> {
    pub fn filter(&self) -> Filter<K> {
        Filter {
            state: Some(Arc::downgrade(&self.state)),
        }
    }
}

impl<K> Drop for Vault<K> {
    fn drop(&mut self) {
        // A concurrent filter may have temporarily upgraded its weak
        // reference. Even then it cannot keep a dropped owner live.
        let mut active = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.revocations = None;
        // Run key destructors outside the lock.
        let entries = std::mem::take(&mut active.entries);
        drop(active);
        drop(entries);
    }
}

impl<K: Eq + AsRef<str>> Vault<K> {
    pub fn has_room(&self) -> bool {
        self.state
            .read()
            .is_ok_and(|active| active.entries.len() < super::CAPACITY)
    }

    pub fn insert(&self, key: K, value: Zeroizing<Vec<u8>>) -> Result<(), Unavailable> {
        self.state
            .write()
            .map_err(|_| Unavailable)?
            .insert(key, value)
    }

    /// Make a complete submission visible to readers under one write lock.
    /// A duplicate or malformed entry leaves the current filter unchanged.
    pub fn insert_batch(&self, batch: Vec<(K, super::ProtectedBytes)>) -> Result<(), Unavailable> {
        if batch.len() > super::CAPACITY {
            return Err(Unavailable);
        }
        let mut staged = Active::default();
        for (key, value) in batch {
            if value.contains(&0) {
                return Err(Unavailable);
            }
            staged.insert(key, value)?;
        }
        let mut active = self.state.write().map_err(|_| Unavailable)?;
        if active.revocations.is_none()
            || active.entries.len() + staged.entries.len() > super::CAPACITY
            || staged
                .entries
                .iter()
                .any(|value| active.contains(&value.key))
        {
            return Err(Unavailable);
        }
        active.entries.append(&mut staged.entries);
        Ok(())
    }

    /// Copy from an already protected capture buffer.
    pub fn insert_bytes(&self, key: K, bytes: &[u8]) -> Result<(), Unavailable> {
        if bytes.len() > MAX_BYTES {
            return Err(Unavailable);
        }
        self.insert(key, Zeroizing::new(bytes.to_vec()))
    }

    /// Expand the caller's parsed markers. Substitutions are literal bytes.
    /// The read lock pins one set of values for both passes. Drop the
    /// result promptly because clearing a key only prevents future uses.
    pub fn expand(
        &self,
        template: &str,
        markers: &[(Range<usize>, K)],
    ) -> Result<ProtectedInput, Unavailable> {
        let active = self.state.read().map_err(|_| Unavailable)?;
        let mut length = Length(0);
        active.write_checked(template, markers, &mut length)?;
        // A slice writer cannot grow the allocation or leave an earlier
        // copy behind. Even a failed write drops the zeroizing buffer.
        let mut input = ProtectedInput(Zeroizing::new(vec![0; length.0]));
        let mut remaining = input.0.as_mut_slice();
        active.write_checked(template, markers, &mut remaining)?;
        if !remaining.is_empty() {
            return Err(Unavailable);
        }
        Ok(input)
    }

    /// Revoke expansion immediately, keeping the matcher alive until the
    /// surrounding turn has finished filtering in-flight results. No new
    /// allocation or copy of the value. The slot remains capacity-limited.
    pub fn retire(&self, key: &K) -> bool {
        let mut active = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = active.entries.iter_mut().find(|e| &e.key == key) else {
            return false;
        };
        entry.redact_only = true;
        true
    }

    /// Called after all the assignments in the owning turn have stopped.
    /// Never keep retired entries for a later turn on this attachment.
    pub fn clear_retired(&self) {
        let mut active = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = active.entries.len();
        active.entries.retain(|entry| !entry.redact_only);
        let removed = before - active.entries.len();
        active.revocations = active
            .revocations
            .and_then(|n| n.checked_add(removed as u64));
    }

    pub fn clear(&self, key: &K) -> bool {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear(key)
    }
}

pub struct Filter<K> {
    state: Option<Weak<RwLock<Active<K>>>>,
}

impl<K> Clone for Filter<K> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
        }
    }
}

impl<K> Default for Filter<K> {
    fn default() -> Self {
        Self { state: None }
    }
}

impl<K> Filter<K> {
    /// This filter was issued by a vault. Unlike activity, the binding
    /// never changes, even after an empty vault has been dropped.
    pub fn is_bound(&self) -> bool {
        self.state.is_some()
    }

    /// Return (revocation generation, any active values) in one read.
    /// Compare generations only within this filter. An unbound default
    /// stays ordinary. Losing a bound vault or its lock fails closed.
    pub fn protection(&self) -> Option<(u64, bool)> {
        self.revision()
            .map(|(epoch, entries)| (epoch, entries != 0))
    }

    /// Within one binding, the entry count grows on every insertion
    /// until the next revocation. The pair detects every set change,
    /// including a replacement that restores the original count.
    pub fn revision(&self) -> Option<(u64, usize)> {
        let Some(owner) = &self.state else {
            return Some((0, 0));
        };
        let state = owner.upgrade()?;
        let active = state.read().ok()?;
        Some((active.revocations?, active.entries.len()))
    }

    pub fn is_empty(&self) -> bool {
        self.state
            .as_ref()
            .and_then(Weak::upgrade)
            .is_none_or(|v| v.read().is_ok_and(|s| s.is_empty()))
    }

    /// Structured numeric fields carry a whole scalar. A digit inside
    /// another quantity does not make that quantity the same value.
    pub fn matches_scalar(&self, number: &impl std::fmt::Display) -> bool {
        let Some(state) = self.state.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        let digits = Zeroizing::new(number.to_string());
        state.read().map_or(true, |active| {
            active
                .entries
                .iter()
                .any(|entry| entry.value.as_slice() == digits.as_bytes())
        })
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
        let Some(state) = self.state.as_ref().and_then(Weak::upgrade) else {
            return Cow::Borrowed(text);
        };
        match state.read() {
            Ok(active) => active.redact_excerpt(text, cut_start, cut_end),
            Err(_) => Cow::Owned("<redacted>".to_owned()),
        }
    }

    pub fn scrub(&self, text: &mut String) -> bool {
        self.scrub_excerpt(text, false, false)
    }

    pub fn scrub_excerpt(&self, text: &mut String, cut_start: bool, cut_end: bool) -> bool {
        if let Cow::Owned(safe) = self.redact_excerpt(text, cut_start, cut_end) {
            text.zeroize();
            *text = safe;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_batch_is_all_or_nothing_even_with_an_existing_entry() {
        let vault = Vault::default();
        let filter = vault.filter();
        let value = || Zeroizing::new(b"other".to_vec());
        vault.insert_bytes("a", b"first").unwrap();
        for last in [
            ("a", value()),
            ("b", value()),
            ("c", Zeroizing::new(vec![255])),
        ] {
            assert!(vault.insert_batch(vec![("b", value()), last]).is_err());
            assert_eq!(filter.redact("other"), "other");
            assert_ne!(filter.redact("first"), "first");
        }
        vault
            .insert_batch(vec![
                ("b", value()),
                ("c", Zeroizing::new(b"final".to_vec())),
            ])
            .unwrap();
        for marker in ["first", "other", "final"] {
            assert_ne!(filter.redact(marker), marker);
        }
    }

    #[test]
    fn expanded_input_is_literal_reusable_and_scoped_to_the_vault() {
        let vault = Vault::default();
        let first = "{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-1}}";
        let second = "{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-2}}";
        let template = format!("☂ {first}{second} {first}\n");
        let a = template.find(first).unwrap();
        let b = template.find(second).unwrap();
        let c = template.rfind(first).unwrap();
        let markers = [
            (a..b, first),
            (b..b + second.len(), second),
            (c..c + first.len(), first),
        ];
        vault.insert_bytes(first, second.as_bytes()).unwrap();
        assert!(vault.expand(&template, &markers).is_err());
        vault.insert_bytes(second, b"line\n' $()").unwrap();
        for _ in 0..2 {
            let input = vault.expand(&template, &markers).unwrap();
            assert_eq!(
                input.as_bytes(),
                format!("☂ {second}line\n' $() {second}\n").as_bytes()
            );
        }
        assert!(Vault::default().expand(&template, &markers).is_err());
        assert!(vault.clear(&second));
        assert!(vault.expand(&template, &markers).is_err());
    }

    #[test]
    fn expanded_input_rejects_incomplete_or_invalid_plans() {
        let vault = Vault::default();
        vault.insert_bytes("a", b"value").unwrap();
        for markers in [
            vec![],
            vec![(0..1, "a"), (0..1, "a")],
            vec![(0..1, "a"), (1..2, "a")],
            vec![(0..1, "a"), (1..4, "a")],
            vec![(0..1, "a"), (4..4, "a")],
            vec![(0..1, "a"), (4..usize::MAX, "a")],
            vec![(4..5, "a"), (0..1, "a")],
        ] {
            assert!(vault.expand("a☂a", &markers).is_err());
        }
    }

    #[test]
    fn expanded_input_bounds_the_template_and_each_substitution() {
        let vault = Vault::default();
        let value = vec![b'v'; MAX_BYTES];
        vault.insert_bytes("a", &value).unwrap();
        let mut template = "a".repeat(256);
        template.push_str(&"x".repeat(MAX_BYTES - template.len()));
        let mut markers: Vec<_> = (0..256).map(|i| (i..i + 1, "a")).collect();
        {
            let input = vault.expand(&template, &markers).unwrap();
            let (expanded, tail) = input.as_bytes().split_at(256 * MAX_BYTES);
            assert!(expanded.iter().all(|&byte| byte == b'v'));
            assert_eq!(tail, &template.as_bytes()[256..]);
        }
        template.push('x');
        assert!(vault.expand(&template, &markers).is_err());
        markers.push((256..257, "a"));
        assert!(vault.expand(&"a".repeat(257), &markers).is_err());
    }

    #[test]
    fn outstanding_filters_cannot_retain_revoked_values() {
        let vault = Vault::default();
        let watcher = vault.filter();
        let executor = watcher.clone();
        assert!(watcher.is_empty());
        vault.insert_bytes("a", b"private").unwrap();
        assert_eq!(watcher.redact("this is private"), "this is <redacted>");
        assert!(vault.clear(&"a"));
        assert_eq!(executor.redact("private"), "private");
        vault.insert_bytes("b", b"/x").unwrap();
        let mut note = String::from("/x");
        assert!(executor.scrub(&mut note));
        assert_eq!(note, "<redacted>");
        drop(vault);
        assert!(watcher.is_empty());
        assert!(executor.is_empty());
    }

    #[test]
    fn secret_temporary_reader_cannot_extend_the_owner_lifetime() {
        let vault = Vault::default();
        vault.insert_bytes("a", b"private").unwrap();
        let filter = vault.filter();
        // A reader upgraded its weak handle but has yet to take the lock.
        let reader = filter.state.as_ref().unwrap().upgrade().unwrap();
        drop(vault);
        assert!(filter.protection().is_none());
        assert!(reader.read().unwrap().is_empty());
    }

    #[test]
    fn excerpts_cut_inside_utf8_do_not_expose_the_remaining_value() {
        let vault = Vault::default();
        let value = "before🌐after".as_bytes();
        vault.insert_bytes("a", value).unwrap();
        let filter = vault.filter();
        for pos in 7..10 {
            for (bytes, left, right) in [(&value[pos..], true, false), (&value[..pos], false, true)]
            {
                let mut text = String::from_utf8_lossy(bytes).into_owned();
                assert_eq!(filter.redact(&text), text);
                assert!(filter.scrub_excerpt(&mut text, left, right));
                assert_eq!(text, "<redacted>");
            }
        }
        assert_eq!(filter.redact_excerpt("x�y", true, true), "x�y");
        assert!(vault.clear(&"a"));
        assert_eq!(filter.redact_excerpt("�after", true, false), "�after");
    }

    #[test]
    fn truncated_excerpts_cover_both_edges_and_a_middle_fragment() {
        let vault = Vault::default();
        vault.insert_bytes("a", b"abcDEFxyz").unwrap();
        let f = vault.filter();
        for (input, left, right, want) in [
            (
                "xyz message abc",
                true,
                true,
                "<redacted> message <redacted>",
            ),
            ("xyz message abc", false, false, "xyz message abc"),
            ("xyz abcDEFxyz", true, false, "<redacted> <redacted>"),
            ("DEF", true, true, "<redacted>"),
            ("DEF", true, false, "DEF"),
            ("a", false, true, "<redacted>"),
            ("", true, true, ""),
        ] {
            assert_eq!(f.redact_excerpt(input, left, right), want);
        }
    }
}
