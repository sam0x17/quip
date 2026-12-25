//! Terminal-owned values. The editor receives only the projection. Copied
//! labels cannot manufacture a local key, and a key cannot read a value.

use super::{Buffer, Edit, MAX_VALUES, Part, Rejected, Syntax};
use quip_types::CommandId;
use std::{
    sync::{Arc, Weak},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub(super) mod access;

/// Keep references as distinct atoms even if ordinary text looks identical.
pub(super) enum Piece {
    Text(String),
    Reference(String),
}

pub(super) struct Projection {
    #[cfg(test)]
    pub(super) remove_before: usize,
    pub(super) parts: Vec<Piece>,
}

/// The slot owns the revocation token until it moves to an in-flight
/// operation. A weak key can still revoke that operation after the same
/// table index has been reused, without retaining the value.
pub(super) struct SlotKey {
    index: usize,
    owner: Weak<()>,
    identity: Weak<CancellationToken>,
}

/// A displayed choice can compare identities without owning a slot key.
#[derive(Clone)]
pub(super) struct SlotId {
    owner: Weak<()>,
    identity: Weak<CancellationToken>,
}

impl PartialEq for SlotId {
    fn eq(&self, other: &Self) -> bool {
        self.owner.ptr_eq(&other.owner) && self.identity.ptr_eq(&other.identity)
    }
}

impl Eq for SlotId {}

pub(super) struct Inserted {
    pub(super) projection: Projection,
    /// Retain locally in reference order, outside editor text and history.
    pub(super) keys: Vec<SlotKey>,
}

struct Slot {
    identity: Arc<CancellationToken>,
    #[cfg(test)]
    binding: Option<access::Binding>,
    label: String,
    // Terminal decoration only. The public projection carries just the label.
    syntax: Syntax,
    value: Buffer,
    expires: Instant,
}

pub(super) struct Slots {
    entries: Box<[Option<Slot>; MAX_VALUES]>,
    owner: Arc<()>,
    cleared: CancellationToken,
    namespace: CommandId,
    generation: u64,
}

impl Slots {
    /// Move only freshly submitted draft values into the attached table.
    /// While the draft was open the terminal kept sweeping older bindings.
    #[cfg(test)]
    pub(super) fn adopt(
        &mut self,
        mut draft: Self,
        expected: &Arc<()>,
        keys: &mut [SlotKey],
    ) -> Result<(), Rejected> {
        let now = Instant::now();
        draft.expire(now);
        self.expire(now);
        if !Arc::ptr_eq(expected, &draft.owner)
            || keys.is_empty()
            || keys.len() > self.entries.iter().filter(|r| r.is_none()).count()
            || keys.len() != draft.entries.iter().flatten().count()
            || keys.iter().enumerate().any(|(index, key)| {
                !draft.matches(key)
                    || draft.entries[key.index]
                        .as_ref()
                        .is_some_and(|s| s.binding.is_some())
                    || keys[..index].iter().any(|k| k.index == key.index)
            })
        {
            return Err(Rejected);
        }
        for key in keys {
            let index = self
                .entries
                .iter()
                .position(Option::is_none)
                .expect("checked capacity");
            *key = self.move_from(&mut draft, key, index);
        }
        Ok(())
    }

    /// Only an unbound, unexpired draft slot may be marked or selected.
    fn draft_slot(&self, key: &SlotKey, label: &str, now: Instant) -> Option<&Slot> {
        let slot = self.entries.get(key.index)?.as_ref()?;
        #[cfg(test)]
        if slot.binding.is_some() {
            return None;
        }
        (self.matches(key)
            && slot.label == label
            && slot.expires > now
            && !slot.identity.is_cancelled())
        .then_some(slot)
    }

    pub(super) fn draft_syntax(&self, key: &SlotKey, label: &str, now: Instant) -> Option<Syntax> {
        Some(self.draft_slot(key, label, now)?.syntax)
    }

    pub(super) fn draft_id(&self, key: &SlotKey, label: &str, now: Instant) -> Option<SlotId> {
        self.draft_slot(key, label, now)?;
        Some(SlotId {
            owner: key.owner.clone(),
            identity: key.identity.clone(),
        })
    }

    #[cfg(test)]
    pub(super) fn adopt_one(
        &mut self,
        draft: &mut Self,
        key: &SlotKey,
        label: &str,
        expected: &SlotId,
    ) -> Result<SlotKey, Rejected> {
        self.expire(Instant::now());
        let index = self
            .entries
            .iter()
            .position(Option::is_none)
            .ok_or(Rejected)?;
        if draft.draft_id(key, label, Instant::now()).as_ref() != Some(expected) {
            return Err(Rejected);
        }
        Ok(self.move_from(draft, key, index))
    }

    /// Move the original allocation and deadline. Neither the old key
    /// nor a later clear of the draft can cancel the new identity.
    #[cfg(test)]
    fn move_from(&mut self, draft: &mut Self, key: &SlotKey, index: usize) -> SlotKey {
        let mut slot = draft.entries[key.index].take().expect("checked draft key");
        slot.identity.cancel();
        slot.identity = Arc::new(self.cleared.child_token());
        let new_key = SlotKey {
            index,
            owner: Arc::downgrade(&self.owner),
            identity: Arc::downgrade(&slot.identity),
        };
        self.entries[index] = Some(slot);
        new_key
    }

    pub(super) fn new() -> Self {
        Self {
            entries: Box::new(std::array::from_fn(|_| None)),
            owner: Arc::new(()),
            cleared: CancellationToken::new(),
            namespace: CommandId::new(),
            generation: 0,
        }
    }

    /// The terminal should schedule a sweep at the earliest deadline even
    /// when no new input arrives.
    pub(super) fn next_expiry(&self) -> Option<Instant> {
        self.entries
            .iter()
            .flatten()
            .map(|s| {
                #[cfg(test)]
                if let Some(grant) = s.binding.as_ref().and_then(access::Binding::grant_expiry) {
                    return grant.min(s.expires);
                }
                s.expires
            })
            .min()
    }

    pub(super) fn expire(&mut self, now: Instant) {
        for slot in self.entries.iter_mut() {
            let Some(entry) = slot else { continue };
            let expired = entry.expires <= now;
            #[cfg(test)]
            let expired = expired || entry.binding.as_ref().is_some_and(|b| b.expired(now));
            if expired {
                entry.identity.cancel();
                *slot = None;
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.cleared.cancel();
        self.cleared = CancellationToken::new();
        self.entries.fill_with(|| None);
    }

    pub(super) fn matches(&self, key: &SlotKey) -> bool {
        key.owner.ptr_eq(&Arc::downgrade(&self.owner))
            && self
                .entries
                .get(key.index)
                .and_then(Option::as_ref)
                .is_some_and(|s| key.identity.ptr_eq(&Arc::downgrade(&s.identity)))
    }

    pub(super) fn revoke(&mut self, key: &SlotKey) -> bool {
        self.expire(Instant::now());
        if !key.owner.ptr_eq(&Arc::downgrade(&self.owner)) {
            return false;
        }
        let Some(active) = key.identity.upgrade().filter(|token| !token.is_cancelled()) else {
            return false;
        };
        active.cancel();
        if self.matches(key) {
            self.entries[key.index] = None;
        }
        true
    }

    /// Check the complete proposed edit, including the final draft size and
    /// current insertion target, before changing the draft or revoking any
    /// replaced keys. The caller applies only a successful projection.
    pub(super) fn insert(
        &mut self,
        edit: Edit,
        replaced: &[&SlotKey],
        expires: Instant,
        check: impl FnOnce(&Projection) -> Result<(), Rejected>,
    ) -> Result<Inserted, Rejected> {
        self.expire(Instant::now());
        let mut retiring = [false; MAX_VALUES];
        for key in replaced {
            if !self.matches(key) || retiring[key.index] {
                return Err(Rejected);
            }
            retiring[key.index] = true;
        }

        let mut vacant = (0..MAX_VALUES).filter(|&i| retiring[i] || self.entries[i].is_none());
        let mut projection = Projection {
            #[cfg(test)]
            remove_before: edit.remove_before,
            parts: Vec::with_capacity(edit.parts.len()),
        };
        let mut pending = Vec::new();
        let mut keys = Vec::new();
        for part in edit.parts {
            match part {
                Part::Text(text) => projection.parts.push(Piece::Text(text)),
                Part::Value(syntax, value) => {
                    if value.is_empty() {
                        return Err(Rejected);
                    }
                    let index = vacant.next().ok_or(Rejected)?;
                    // Burn even a rejected preview's label. Never reset on clear.
                    self.generation = self.generation.checked_add(1).ok_or(Rejected)?;
                    let label = quip_types::secret_use::Reference::new(
                        self.namespace,
                        std::num::NonZeroU64::new(self.generation).ok_or(Rejected)?,
                    )
                    .label()
                    .to_owned();
                    projection.parts.push(Piece::Reference(label.clone()));
                    let identity = Arc::new(self.cleared.child_token());
                    keys.push(SlotKey {
                        index,
                        owner: Arc::downgrade(&self.owner),
                        identity: Arc::downgrade(&identity),
                    });
                    pending.push(Slot {
                        identity,
                        #[cfg(test)]
                        binding: None,
                        label,
                        syntax,
                        value,
                        expires,
                    });
                }
            }
        }
        check(&projection)?;

        // Recheck lifetimes after validation. No fallible work follows.
        let now = Instant::now();
        self.expire(now);
        if (!pending.is_empty() && expires <= now) || replaced.iter().any(|key| !self.matches(key))
        {
            return Err(Rejected);
        }
        for key in replaced {
            if let Some(slot) = self.entries[key.index].take() {
                slot.identity.cancel();
            }
        }
        for (key, slot) in keys.iter().zip(pending) {
            self.entries[key.index] = Some(slot);
        }
        Ok(Inserted { projection, keys })
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        self.cleared.cancel();
    }
}

#[cfg(test)]
mod tests;
