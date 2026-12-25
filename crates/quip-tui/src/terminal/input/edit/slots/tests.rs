use super::super::{Syntax, Transaction};
use super::*;
use std::time::Duration;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(300)
}

fn values(count: usize) -> Edit {
    let mut parts = Vec::new();
    for _ in 0..count {
        let mut buffer = Buffer::new();
        assert!(buffer.push(b"synthetic"));
        parts.push(Part::Value(Syntax::Inline, buffer));
    }
    Edit {
        remove_before: 0,
        parts,
    }
}

fn first_label(projection: &Projection) -> &str {
    let Piece::Reference(label) = &projection.parts[0] else {
        panic!("expected a reference");
    };
    label
}

fn insert(slots: &mut Slots, count: usize) -> Inserted {
    slots
        .insert(values(count), &[], deadline(), |_| Ok(()))
        .unwrap()
}

#[test]
fn moves_original_allocations_and_preserves_only_public_text_and_overlap() {
    let mut tx = Transaction::new("before sec", true);
    tx.feed("ret`synthetic` and secret```\nsynthetic\n``` after")
        .unwrap();
    let edit = tx.finish("").unwrap();
    let addresses: Vec<_> = edit
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::Text(_) => None,
            Part::Value(_, value) => Some(value.as_bytes().as_ptr()),
        })
        .collect();
    let mut slots = Slots::new();
    let inserted = slots
        .insert(edit, &[], deadline(), |projection| {
            assert!(projection.remove_before == 3);
            let [
                Piece::Reference(first),
                Piece::Text(middle),
                Piece::Reference(second),
                Piece::Text(end),
            ] = projection.parts.as_slice()
            else {
                panic!("unexpected projection");
            };
            assert!(middle == " and " && end == " after");
            assert!(first != second);
            assert!(!first.contains("synthetic") && !second.contains("synthetic"));
            Ok(())
        })
        .unwrap();
    assert!(inserted.keys.len() == 2 && addresses.len() == 2);
    for (key, address) in inserted.keys.iter().zip(addresses) {
        assert!(slots.matches(key));
        let slot = slots.entries[key.index].as_ref().unwrap();
        assert!(slot.value.as_bytes().as_ptr() == address);
    }
}

#[test]
fn keys_are_local_and_revocation_and_clear_are_permanent() {
    let mut first = Slots::new();
    let mut other = Slots::new();
    let original = insert(&mut first, 2);
    let foreign = insert(&mut other, 1);
    let old = &original.keys[0];
    assert!(first_label(&original.projection) != first_label(&foreign.projection));
    assert!(!other.revoke(old));
    assert!(
        other
            .insert(values(1), &[old], deadline(), |_| Ok(()))
            .is_err()
    );
    assert!(other.matches(&foreign.keys[0]));
    assert!(first.revoke(old));
    assert!(!first.revoke(old));
    assert!(first.matches(&original.keys[1]));
    first.clear();
    assert!(first.next_expiry().is_none());
    let fresh = insert(&mut first, 2);
    assert!(first_label(&fresh.projection) != first_label(&original.projection));
    assert!(original.keys.iter().all(|k| !first.revoke(k)));
    assert!(fresh.keys.iter().all(|k| first.matches(k)));
    drop(first);
    let mut reopened = Slots::new();
    let next = insert(&mut reopened, 1);
    assert!(!reopened.revoke(&fresh.keys[0]));
    assert!(reopened.matches(&next.keys[0]));
}

#[test]
fn only_the_original_draft_can_move_values_into_the_remaining_capacity() {
    let mut attached = Slots::new();
    let prior = insert(&mut attached, MAX_VALUES - 2);
    for (count, same) in [(3, true), (2, false), (2, true)] {
        let mut draft = Slots::new();
        let owner = if same {
            draft.owner.clone()
        } else {
            Arc::new(())
        };
        let mut keys = insert(&mut draft, count).keys;
        let identities: Vec<_> = keys.iter().map(|k| k.identity.clone()).collect();
        let result = attached.adopt(draft, &owner, &mut keys);
        assert_eq!(result.is_ok(), count == 2 && same);
        assert!(prior.keys.iter().all(|key| attached.matches(key)));
        assert!(identities.iter().all(|id| id.upgrade().is_none()));
        assert!(keys.iter().all(|k| attached.matches(k) == result.is_ok()));
    }
}

#[test]
fn moving_one_value_at_capacity_preserves_storage_and_rotates_revocation() {
    let mut draft = Slots::new();
    let mut target = Slots::new();
    let prior = insert(&mut target, MAX_VALUES);
    let added = insert(&mut draft, 2);
    let key = &added.keys[0];
    let label = first_label(&added.projection);
    let id = draft.draft_id(key, label, Instant::now()).unwrap();
    let old = key.identity.upgrade().unwrap();
    let original = draft.entries[key.index].as_ref().unwrap();
    let address = original.value.as_bytes().as_ptr();
    let expires = original.expires;
    assert!(target.adopt_one(&mut draft, key, label, &id).is_err());
    assert!(!old.is_cancelled());
    assert!(prior.keys.iter().all(|k| target.matches(k)));
    assert!(target.revoke(&prior.keys[1]));
    let foreign = target
        .draft_id(
            &prior.keys[0],
            first_label(&prior.projection),
            Instant::now(),
        )
        .unwrap();
    assert!(target.adopt_one(&mut draft, key, label, &foreign).is_err());
    assert!(target.adopt_one(&mut draft, key, "copied", &id).is_err());
    assert!(draft.matches(key));
    let fresh = target.adopt_one(&mut draft, key, label, &id).unwrap();
    assert!(old.is_cancelled());
    assert!(!draft.matches(key) && !target.matches(key));
    assert!(!target.revoke(key) && !draft.revoke(&fresh));
    assert!(draft.matches(&added.keys[1]));
    draft.clear();
    assert!(target.matches(&fresh));
    let moved = target.entries[fresh.index].as_ref().unwrap();
    assert!(moved.value.as_bytes().as_ptr() == address);
    assert_eq!(moved.label, label);
    assert_eq!(moved.expires, expires);
    assert!(!moved.identity.is_cancelled());
    assert!(target.revoke(&fresh));
    assert!(target.adopt_one(&mut draft, key, label, &id).is_err());
}

#[test]
fn a_candidate_expires_even_if_the_idle_sweep_has_not_run_yet() {
    let mut draft = Slots::new();
    let mut target = Slots::new();
    let added = insert(&mut draft, 1);
    let key = &added.keys[0];
    let label = first_label(&added.projection);
    let id = draft.draft_id(key, label, Instant::now()).unwrap();
    let now = Instant::now();
    draft.entries[key.index].as_mut().unwrap().expires = now;
    assert!(draft.draft_id(key, label, now).is_none());
    assert!(target.adopt_one(&mut draft, key, label, &id).is_err());
    assert!(target.next_expiry().is_none());
}

#[test]
fn a_replacement_at_capacity_revokes_exactly_the_selected_keys() {
    let mut slots = Slots::new();
    let full = insert(&mut slots, MAX_VALUES);
    let old = &full.keys[0];
    for remove in [&[][..], &[old][..], &[old, old][..]] {
        assert!(
            slots
                .insert(values(2), remove, deadline(), |_| Ok(()))
                .is_err()
        );
        assert!(full.keys.iter().all(|k| slots.matches(k)));
    }
    let fresh = slots
        .insert(values(2), &[old, &full.keys[1]], deadline(), |_| Ok(()))
        .unwrap();
    assert!(first_label(&fresh.projection) != first_label(&full.projection));
    assert!(full.keys[..2].iter().all(|k| !slots.revoke(k)));
    assert!(full.keys[2..].iter().all(|k| slots.matches(k)));
    assert!(fresh.keys.iter().all(|k| slots.matches(k)));
    assert!(slots.entries.iter().flatten().count() == MAX_VALUES);
}

#[test]
fn failed_size_and_stale_target_checks_leave_no_slots_or_reusable_previews() {
    let mut slots = Slots::new();
    let prior = insert(&mut slots, 1);
    let mut previews = Vec::new();
    for (space, current) in [(0, true), (usize::MAX, false)] {
        let result = slots.insert(values(2), &[&prior.keys[0]], deadline(), |proposed| {
            previews.push(first_label(proposed).to_owned());
            let bytes: usize = proposed
                .parts
                .iter()
                .map(|part| match part {
                    Piece::Reference(label) | Piece::Text(label) => label.len(),
                })
                .sum();
            (bytes <= space && current).then_some(()).ok_or(Rejected)
        });
        assert!(result.is_err());
        assert!(slots.matches(&prior.keys[0]));
        assert!(slots.entries.iter().flatten().count() == 1);
    }
    let accepted = insert(&mut slots, 1);
    assert!(previews.len() == 2 && previews[0] != previews[1]);
    assert!(
        previews
            .iter()
            .all(|label| label != first_label(&accepted.projection))
    );
}

#[test]
fn expiry_is_inclusive_and_releases_storage_without_reusing_keys() {
    let mut slots = Slots::new();
    let early = deadline();
    let late = early + Duration::from_secs(300);
    let first = slots.insert(values(1), &[], early, |_| Ok(())).unwrap();
    let second = slots.insert(values(1), &[], late, |_| Ok(())).unwrap();
    assert!(slots.next_expiry() == Some(early));
    slots.expire(early);
    assert!(slots.next_expiry() == Some(late));
    assert!(!slots.matches(&first.keys[0]) && slots.matches(&second.keys[0]));
    assert!(
        slots
            .insert(values(1), &[&second.keys[0]], Instant::now(), |_| Ok(()))
            .is_err()
    );
    assert!(slots.matches(&second.keys[0]));
    let fresh = slots.insert(values(1), &[], late, |_| Ok(())).unwrap();
    assert!(!slots.revoke(&first.keys[0]));
    assert!(slots.matches(&fresh.keys[0]));
    slots.expire(late);
    assert!(slots.next_expiry().is_none());
}

#[test]
fn a_failed_batch_cannot_wrap_the_generation_or_publish_an_earlier_slot() {
    let mut slots = Slots::new();
    slots.generation = u64::MAX - 1;
    assert!(
        slots
            .insert(values(2), &[], deadline(), |_| Ok(()))
            .is_err()
    );
    assert!(slots.next_expiry().is_none());
    slots.clear();
    assert!(
        slots
            .insert(values(1), &[], deadline(), |_| Ok(()))
            .is_err()
    );
}

#[test]
fn copied_labels_stay_ordinary_text_and_deletion_retires_only_the_original() {
    let mut slots = Slots::new();
    let prior = insert(&mut slots, 1);
    let label = first_label(&prior.projection);
    let mut tx = Transaction::new("", true);
    tx.feed(label).unwrap();
    let copied = slots
        .insert(
            tx.finish("").unwrap(),
            &[&prior.keys[0]],
            deadline(),
            |_| Ok(()),
        )
        .unwrap();
    assert!(matches!(copied.projection.parts.as_slice(), [Piece::Text(s)] if s == label));
    assert!(copied.keys.is_empty());
    assert!(slots.next_expiry().is_none());
}
