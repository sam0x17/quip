//! A poll retires stale selections even when no tool is waiting. Only the
//! journal owner can install a publication or grant on this attachment.
use super::*;
use quip_types::secret_use::{MAX_REFERENCES, Reference, Retained};

impl Terminal {
    pub(super) fn spend(&mut self, check: &Check) -> Option<()> {
        match &check.review()?.purpose {
            ReviewPurpose::Entry => (),
            ReviewPurpose::Selected(reference) | ReviewPurpose::Offer(reference) => {
                let record = self.published.get_mut(reference.label())?;
                if !Arc::ptr_eq(record.as_ref()?, check.publication.as_ref()?) {
                    return None;
                }
                *record = None;
            }
            ReviewPurpose::Redeem { reference, offer } => {
                let grant = &mut self.offers.get_mut(reference.label())?.active;
                let active = grant.as_ref()?;
                if !active.live()
                    || active.facts.invocation != *offer
                    || !check.facts.matches_grant(&active.facts)
                {
                    return None;
                }
                *grant = None;
            }
        }
        Some(())
    }

    fn retained(
        &mut self,
        valid: &[Arc<publication::Publication>],
        references: &[Reference],
    ) -> Option<Vec<Retained>> {
        let mut retained = Vec::new();
        let mut changed = false;
        let current = |label: &str, p: &Arc<_>| {
            references.iter().any(|r| r.label() == label) && valid.iter().any(|v| Arc::ptr_eq(v, p))
        };
        for (label, record) in &mut self.published {
            if let Some(p) = record {
                if current(label, p) && p.live() {
                    retained.push(Retained {
                        reference: Reference::try_from(label.clone()).ok()?,
                        selection: p.selection(),
                        offer: None,
                    });
                } else {
                    *record = None;
                    changed = true;
                }
            }
        }
        for (label, offer) in &mut self.offers {
            let record = &mut offer.active;
            if let Some(g) = record {
                if current(label, &g.publication) && g.live() {
                    retained.push(Retained {
                        reference: Reference::try_from(label.clone()).ok()?,
                        selection: g.publication.selection(),
                        offer: Some(g.facts.invocation),
                    });
                } else {
                    *record = None;
                    changed = true;
                }
            }
        }
        if changed {
            self.changed.send_replace(());
        }
        (retained.len() <= MAX_REFERENCES).then_some(retained)
    }
}

impl Coordination {
    pub(super) fn poll_reviews(
        &self,
        store: &Store,
        owner: Owner,
        references: &[Reference],
    ) -> Option<Reply> {
        if references.len() > MAX_REFERENCES
            || references
                .iter()
                .enumerate()
                .any(|(i, r)| references[..i].contains(r))
        {
            return None;
        }
        let (check, mut live) = {
            let mut state = self.reviews.lock()?;
            let terminal = state.terminal(owner)?;
            terminal.sweep();
            let live = terminal
                .published
                .values()
                .flatten()
                .chain(
                    terminal
                        .offers
                        .values()
                        .filter_map(|o| o.active.as_ref())
                        .map(|g| &g.publication),
                )
                .cloned()
                .collect::<Vec<_>>();
            (terminal.pending.as_ref().map(|p| p.check.clone()), live)
        };
        // A single selection can cover many labels. Read the settings
        // once and each actor at most once for the entire retained set.
        if !live.is_empty() {
            let policy = self.review_policy();
            let mut scopes = HashMap::new();
            live.retain(|p| {
                policy
                    .as_ref()
                    .is_some_and(|policy| p.current(store, policy, &mut scopes))
            });
        }
        let current = check.as_ref().is_some_and(|c| c.current(self, store));
        let mut state = self.reviews.lock()?;
        live.retain(|p| p.registered(&state));
        let terminal = state.terminal(owner)?;
        let retained = terminal.retained(&live, references)?;
        let mut review = None;
        if let Some(pending) = &terminal.pending {
            let check = check?;
            if !Arc::ptr_eq(&pending.check, &check) {
                return None;
            }
            if !current || !check.live() {
                terminal.pending = None;
            } else if pending.claim.is_none()
                && let Some(github) = check.review()
            {
                if matches!(github.purpose, ReviewPurpose::Entry)
                    || retained.iter().any(|r| r.matches(github))
                {
                    review = terminal.timed_review();
                } else {
                    terminal.pending.take()?.settle(SecretResult::Withdrawn);
                }
            }
        }
        Some(Reply::Pending { review, retained })
    }
}
