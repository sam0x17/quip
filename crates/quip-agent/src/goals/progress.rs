//! Durable, canonical progress inputs for one controller-owned work item.

use std::collections::{BTreeMap, BTreeSet};

use quip_types::Revision;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{ArtifactId, CriterionId, Digest};

/// The digest comes from normalized, settled tool evidence. It excludes
/// invocation IDs, timestamps, usage, and other telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "digest", rename_all = "snake_case")]
pub enum ToolObservation {
    Fact(Digest),
    Effect(Digest),
}

/// A consumed decision that changes the remaining work. The digest identifies
/// the decision's stable subject and meaning, without the mail ID or prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "source", content = "decision", rename_all = "snake_case")]
pub enum ConsumedDecision {
    User(Digest),
    Child {
        dependency: DependencyId,
        decision: Digest,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConsumedResult {
    /// The same delegated work keeps this identity if a child is replaced.
    pub dependency: DependencyId,
    /// A digest of the result's stable fields, such as artifact hashes and
    /// recorded verification outcomes.
    pub result: Digest,
}

/// A stable dependency identity assigned by the controller to the work item.
///
/// The controller's own dependencies lie below 2^62. A child's dependency is
/// the low 64 bits of its UUIDv7 ID, which RFC 4122's variant bits place at
/// or above 2^63, so the two ranges never meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DependencyId(pub u64);

impl DependencyId {
    /// The chat's working directory is missing. A change to the chat's
    /// directory or override re-evaluates the goal.
    pub const WORKING_DIRECTORY: Self = Self(2);
    /// The chat's environment snapshot cannot be used. A refresh of the
    /// chat's environment re-evaluates the goal.
    pub const ENVIRONMENT: Self = Self(3);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyState {
    Waiting,
    Ready,
    Complete,
    Failed,
    Disabled,
    Cancelled,
}

impl DependencyState {
    /// Explicit wire values keep the fingerprint separate from the serde form.
    fn fingerprint_code(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::Ready => 1,
            Self::Complete => 2,
            Self::Failed => 3,
            Self::Disabled => 4,
            Self::Cancelled => 5,
        }
    }
}

/// A consumed dependency status change that alters remaining work. Recording
/// each distinct transition once also deduplicates a dependency that flaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConsumedDependencyChange {
    pub dependency: DependencyId,
    pub from: DependencyState,
    pub to: DependencyState,
}

pub type ProgressFingerprint = Digest;

/// Build from trusted, committed observations for a single work item. Keep
/// previously accepted entries across retries and restarts. For a tracked
/// artifact that does not exist yet, record its ID with `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressSnapshot {
    pub artifacts: BTreeMap<ArtifactId, Option<Digest>>,
    pub tool_observations: BTreeSet<ToolObservation>,
    pub criteria_revision: Revision,
    /// Latest recorded acceptance per criterion. These are historical
    /// acceptances only. Completion rechecks current artifact validity.
    pub evidence_revisions: BTreeMap<CriterionId, Revision>,
    pub decisions: BTreeSet<ConsumedDecision>,
    pub results: BTreeSet<ConsumedResult>,
    pub dependency_changes: BTreeSet<ConsumedDependencyChange>,
}

/// The accepted differences that can justify resetting a no-progress streak.
/// Artifact and revision values are available in the corresponding snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressDelta {
    pub artifacts: BTreeSet<ArtifactId>,
    pub tool_observations: BTreeSet<ToolObservation>,
    pub criteria_revision: bool,
    pub evidence_revisions: BTreeSet<CriterionId>,
    pub decisions: BTreeSet<ConsumedDecision>,
    pub results: BTreeSet<ConsumedResult>,
    pub dependency_changes: BTreeSet<ConsumedDependencyChange>,
}

impl ProgressDelta {
    pub fn has_progress(&self) -> bool {
        self.criteria_revision
            || !self.artifacts.is_empty()
            || !self.tool_observations.is_empty()
            || !self.evidence_revisions.is_empty()
            || !self.decisions.is_empty()
            || !self.results.is_empty()
            || !self.dependency_changes.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProgressError {
    #[error("progress observations must compare the same tracked artifacts")]
    ArtifactSetChanged,
    #[error("accepted criteria revision regressed")]
    CriteriaRevisionRegressed,
    #[error("accepted evidence revision for criterion {0:?} regressed or disappeared")]
    EvidenceRevisionRegressed(CriterionId),
    #[error("previously consumed {0} disappeared from the progress snapshot")]
    ObservationRemoved(&'static str),
    #[error("dependency {0:?} has a progress record with identical before and after states")]
    UnchangedDependency(DependencyId),
}

impl ProgressSnapshot {
    pub fn validate(&self) -> Result<(), ProgressError> {
        if let Some(change) = self.dependency_changes.iter().find(|c| c.from == c.to) {
            return Err(ProgressError::UnchangedDependency(change.dependency));
        }
        Ok(())
    }

    /// SHA-256 of the versioned binary encoding in ordered set and map order.
    /// Each collection has a length prefix and elements are fixed-width or
    /// explicitly tagged. SHA input is independent of JSON and insertion order.
    pub fn fingerprint(&self) -> ProgressFingerprint {
        let mut sha = Sha256::new();
        sha.update(b"quip/goal-progress/v1\0");
        hash_items(&mut sha, self.artifacts.iter(), |sha, (id, digest)| {
            sha.update(id.0.to_be_bytes());
            match digest {
                Some(digest) => {
                    sha.update([1]);
                    sha.update(digest.0);
                }
                None => sha.update([0]),
            }
        });
        hash_items(
            &mut sha,
            self.tool_observations.iter(),
            |sha, observation| {
                let (tag, digest) = match observation {
                    ToolObservation::Fact(digest) => (0, digest),
                    ToolObservation::Effect(digest) => (1, digest),
                };
                sha.update([tag]);
                sha.update(digest.0);
            },
        );
        sha.update(self.criteria_revision.to_be_bytes());
        hash_items(
            &mut sha,
            self.evidence_revisions.iter(),
            |sha, (id, revision)| {
                sha.update(id.0.to_be_bytes());
                sha.update(revision.to_be_bytes());
            },
        );
        hash_items(
            &mut sha,
            self.decisions.iter(),
            |sha, decision| match decision {
                ConsumedDecision::User(digest) => {
                    sha.update([0]);
                    sha.update(digest.0);
                }
                ConsumedDecision::Child {
                    dependency,
                    decision,
                } => {
                    sha.update([1]);
                    sha.update(dependency.0.to_be_bytes());
                    sha.update(decision.0);
                }
            },
        );
        hash_items(&mut sha, self.results.iter(), |sha, result| {
            sha.update(result.dependency.0.to_be_bytes());
            sha.update(result.result.0);
        });
        hash_items(&mut sha, self.dependency_changes.iter(), |sha, change| {
            sha.update(change.dependency.0.to_be_bytes());
            sha.update([change.from.fingerprint_code(), change.to.fingerprint_code()]);
        });
        Digest(sha.finalize().into())
    }

    /// Compare snapshots before deciding whether to reset the streak. Accepted
    /// observations are append-only and accepted revisions never go backward.
    /// Tracking a different set of artifacts is bookkeeping. Rebase its inputs
    /// outside an attempt without crediting progress for the registration.
    pub fn delta_from(&self, baseline: &Self) -> Result<ProgressDelta, ProgressError> {
        self.validate()?;
        if self.criteria_revision < baseline.criteria_revision {
            return Err(ProgressError::CriteriaRevisionRegressed);
        }
        if self.artifacts.keys().ne(baseline.artifacts.keys()) {
            return Err(ProgressError::ArtifactSetChanged);
        }
        for (&id, &revision) in &baseline.evidence_revisions {
            if self
                .evidence_revisions
                .get(&id)
                .is_none_or(|new| *new < revision)
            {
                return Err(ProgressError::EvidenceRevisionRegressed(id));
            }
        }

        Ok(ProgressDelta {
            artifacts: self
                .artifacts
                .iter()
                .zip(baseline.artifacts.values())
                .filter_map(|((&id, current), previous)| (current != previous).then_some(id))
                .collect(),
            tool_observations: additions(
                &self.tool_observations,
                &baseline.tool_observations,
                "tool observations",
            )?,
            criteria_revision: self.criteria_revision > baseline.criteria_revision,
            evidence_revisions: self
                .evidence_revisions
                .iter()
                .filter_map(|(&id, revision)| {
                    (baseline.evidence_revisions.get(&id) != Some(revision)).then_some(id)
                })
                .collect(),
            decisions: additions(&self.decisions, &baseline.decisions, "decisions")?,
            results: additions(&self.results, &baseline.results, "results")?,
            dependency_changes: additions(
                &self.dependency_changes,
                &baseline.dependency_changes,
                "dependency changes",
            )?,
        })
    }
}

fn hash_items<T>(
    sha: &mut Sha256,
    items: impl ExactSizeIterator<Item = T>,
    mut write: impl FnMut(&mut Sha256, T),
) {
    sha.update((items.len() as u64).to_be_bytes());
    for item in items {
        write(sha, item);
    }
}

fn additions<T: Ord + Copy>(
    current: &BTreeSet<T>,
    baseline: &BTreeSet<T>,
    category: &'static str,
) -> Result<BTreeSet<T>, ProgressError> {
    if !baseline.is_subset(current) {
        return Err(ProgressError::ObservationRemoved(category));
    }
    Ok(current.difference(baseline).copied().collect())
}

#[cfg(test)]
#[path = "progress/tests.rs"]
mod tests;
