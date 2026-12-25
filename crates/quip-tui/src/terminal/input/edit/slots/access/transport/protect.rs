//! The review socket must acknowledge its active filter before any
//! publication or use. Keep only public references here, never a second
//! terminal copy of the value. Each caller owns and drops the terminal
//! on failure, including a timeout after an uncertain acknowledgement.
use super::*;
use quip_types::secret_use::MAX_REFERENCES;

pub(super) struct Registration {
    pub(super) binding: Box<ReviewBinding>,
    acknowledged: Vec<Reference>,
}

impl Registration {
    pub(super) fn new(binding: ReviewBinding) -> Self {
        Self {
            binding: Box::new(binding),
            acknowledged: Vec::new(),
        }
    }
}

pub(super) enum Source<'a> {
    Publication(&'a [SlotKey]),
    Approved(&'a review::Consent),
}

impl Terminal {
    pub(super) async fn protect(&mut self, source: Source<'_>) -> Result<(), Rejected> {
        self.owner.sweep(&mut self.slots)?;
        let (keys, approval) = match source {
            Source::Publication(keys) => (keys, None),
            Source::Approved(consent) => {
                let pending = self.owner.pending.as_ref().ok_or(Rejected)?;
                let approval = &pending.approval;
                let request = &approval.request;
                if !consent.matches(pending)
                    || !approval.active()
                    || approval.attachment != self.owner.attachment
                    || !self.turn.accepts(request.from, request.recipient)
                    || !self.slots.matches(&pending.key)
                    || !self.slots.entries[pending.key.index]
                        .as_ref()
                        .is_some_and(|slot| slot.accepts(request, now()))
                {
                    return Err(Rejected);
                }
                (std::slice::from_ref(&pending.key), Some(approval))
            }
        };
        // A scripted peer has no verified primary. Advancing such a
        // peer to Started in a test cannot certify its socket.
        let registered = match (&self.turn, &mut self.protection) {
            #[cfg(test)]
            (start::Turn::Fixture, None) => return Ok(()),
            (start::Turn::Started(_), Some(record)) if record.binding.current(&self.socket) => {
                record
            }
            _ => return Err(Rejected),
        };
        let mut end = (now() + CLAIM_TIME).min(self.slots.next_expiry().ok_or(Rejected)?);
        if let Some(approval) = approval {
            // Selected, offer and redemption share the registration
            // installed before Publish. Never resend its private body.
            let reference = match &approval.request.purpose {
                Purpose::Entry => None,
                Purpose::Selected(reference)
                | Purpose::Offer(reference)
                | Purpose::Redeem { reference, .. } => Some(reference),
            };
            if let Some(reference) = reference {
                return registered
                    .acknowledged
                    .contains(reference)
                    .then_some(())
                    .ok_or(Rejected);
            }
            end = end.min(approval.end());
        }
        if keys.is_empty() || registered.acknowledged.len() + keys.len() > MAX_REFERENCES {
            return Err(Rejected);
        }
        for key in keys {
            if !self.slots.matches(key) || now() >= end {
                return Err(Rejected);
            }
            let slot = self.slots.entries[key.index].as_ref().ok_or(Rejected)?;
            let reference = Reference::try_from(slot.label.clone()).map_err(|_| Rejected)?;
            if registered.acknowledged.contains(&reference) {
                return Err(Rejected);
            }
            tokio::select! {
                biased;
                () = self.owner.cancelled.cancelled() => return Err(Rejected),
                () = slot.identity.cancelled() => return Err(Rejected),
                () = async {
                    match approval {
                        Some(approval) => approval.interrupted().await,
                        None => std::future::pending().await,
                    }
                } => return Err(Rejected),
                () = tokio::time::sleep_until(end.into()) => return Err(Rejected),
                result = async {
                    let inspection = registered.binding.checkpoint(&mut self.socket).await.ok_or(Rejected)?;
                    let active = || now() < end
                        && !self.owner.cancelled.is_cancelled()
                        && !slot.identity.is_cancelled()
                        && approval.is_none_or(|a| a.active());
                    if !active() {
                        return Err(Rejected);
                    }
                    self.socket.protect_review_value(
                        self.owner.attachment, &reference, slot.value.as_bytes(),
                        || async { active() && inspection.confirm().await && active() },
                    ).await.map_err(|_| Rejected)
                } => result?,
            }
            if now() >= end
                || self.owner.cancelled.is_cancelled()
                || slot.identity.is_cancelled()
                || approval.is_some_and(|a| !a.active())
                || !registered.binding.current(&self.socket)
            {
                return Err(Rejected);
            }
            registered.acknowledged.push(reference);
        }
        Ok(())
    }
}
