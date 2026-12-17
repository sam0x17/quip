//! The controller accepts the entire worker inventory at publication.
//! Until that point a stopped launch must leave measurements untouched.
use super::{CapacityTarget, validations::Earlier};
#[cfg(test)]
use crate::capacity::elastic::pair_check::Reviewed;
use crate::capacity::{HostFact, ReceiptGuard};
use std::{io, path::Path};

pub(in crate::engine) struct Pending {
    pub(in crate::engine) measurements: Vec<(CapacityTarget, Earlier)>,
    pub(super) facts: Vec<HostFact>,
    #[cfg(test)]
    pub(in crate::engine) review: Option<Reviewed>,
}

impl Pending {
    pub(super) fn check(&self, state: &Path) -> io::Result<ReceiptGuard> {
        let guard = ReceiptGuard::acquire(state)?;
        #[cfg(test)]
        if self.review.as_ref().is_some_and(|r| !r.approval(state)()) {
            return Err(io::Error::other(
                "the pair review changed before publication",
            ));
        }
        for (target, earlier) in &self.measurements {
            guard.check_earlier(target, &self.facts, earlier)?;
        }
        Ok(guard)
    }

    /// Return the writer lock to the synchronous publisher. No await,
    /// hardware inventory or process operation belongs under this guard.
    pub(in crate::engine) fn commit(&self, state: &Path) -> io::Result<ReceiptGuard> {
        let guard = self.check(state)?;
        guard.apply_inventory(&self.measurements, &self.facts)?;
        Ok(guard)
    }
}
