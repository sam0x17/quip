//! Validate a model's completion proposal against durable, trusted observations.
//!
//! The caller loads the current criteria, inspections, artifact revisions, last
//! check outcomes, and blockers for one goal from the same journal snapshot.
//! A proposal identifies those records without supplying their contents.

use super::{ArtifactId, CheckId, CriterionId, Digest, EvidenceId};
use quip_types::{Revision, SessionId, ToolInvocationId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_CRITERIA: usize = 128;
const MAX_CRITERIA_DESCRIPTION_BYTES: usize = 32 * 1024;
const MAX_ARTIFACTS_PER_CRITERION: usize = 64;
const MAX_CHECKS_PER_CRITERION: usize = 16;
const MAX_EVIDENCE_PER_CRITERION: usize = 16;
const MAX_ASSESSMENT_BYTES: usize = 4 * 1024;
const MAX_LIMITATIONS: usize = 32;
const MAX_LIMITATION_BYTES: usize = 4 * 1024;
const MAX_LIMITATIONS_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalCriteria {
    pub revision: Revision,
    pub criteria: BTreeMap<CriterionId, Criterion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Criterion {
    pub description: String,
    /// Artifacts whose current versions must be covered by evidence.
    pub artifacts: BTreeSet<ArtifactId>,
    /// Each required check lists the artifacts it must verify.
    pub required_checks: BTreeMap<CheckId, BTreeSet<ArtifactId>>,
}

impl GoalCriteria {
    pub fn validate(&self) -> Result<(), CompletionError> {
        if self.revision == 0 {
            return Err(CompletionError::InvalidCriteria(
                "revision must be positive",
            ));
        }
        if self.criteria.is_empty() || self.criteria.len() > MAX_CRITERIA {
            return Err(CompletionError::InvalidCriteria(
                "criteria count is outside the supported range",
            ));
        }
        let mut description_bytes = 0;
        let mut check_scopes = BTreeMap::new();
        for criterion in self.criteria.values() {
            if criterion.description.trim().is_empty() {
                return Err(CompletionError::InvalidCriteria("description is blank"));
            }
            description_bytes += criterion
                .description
                .len()
                .min(MAX_CRITERIA_DESCRIPTION_BYTES + 1);
            if description_bytes > MAX_CRITERIA_DESCRIPTION_BYTES {
                return Err(CompletionError::InvalidCriteria(
                    "descriptions exceed the byte limit",
                ));
            }
            if criterion.artifacts.len() > MAX_ARTIFACTS_PER_CRITERION
                || criterion.required_checks.len() > MAX_CHECKS_PER_CRITERION
            {
                return Err(CompletionError::InvalidCriteria(
                    "criterion references too many artifacts or checks",
                ));
            }
            for (id, scope) in &criterion.required_checks {
                if scope.is_empty() || !scope.is_subset(&criterion.artifacts) {
                    return Err(CompletionError::InvalidCheckScope(*id));
                }
                if let Some(previous) = check_scopes.insert(id, scope)
                    && previous != scope
                {
                    return Err(CompletionError::InvalidCheckScope(*id));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVersion {
    /// Revision of the logical artifact in its owning workspace. Keeping this
    /// with the digest rejects stale inspections even if bytes were reverted.
    pub revision: Revision,
    pub digest: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionEvidence {
    pub criteria_revision: Revision,
    pub criterion: CriterionId,
    pub met: bool,
    pub basis: EvidenceBasis,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceBasis {
    ArtifactInspection {
        artifacts: BTreeMap<ArtifactId, ArtifactVersion>,
    },
    Verification {
        check: CheckId,
        outcome: EvidenceId,
    },
    AgentAssessment {
        statement: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationOutcome {
    pub check: CheckId,
    pub record: EvidenceId,
    pub criteria_revision: Revision,
    pub passed: bool,
    pub artifacts: BTreeMap<ArtifactId, ArtifactVersion>,
}

/// Controller projection of current observations, scoped to the one goal under
/// review. Observations must come from the journal or trusted verifiers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionContext {
    pub artifacts: BTreeMap<ArtifactId, ArtifactVersion>,
    /// Current accepted evidence. Omit superseded observations.
    pub evidence: BTreeMap<EvidenceId, CriterionEvidence>,
    /// Latest outcome for each required check, even when the outcome failed.
    pub checks: BTreeMap<CheckId, VerificationOutcome>,
    pub unresolved_required_children: BTreeSet<SessionId>,
    /// Prepared, started, or unreconciled effects relevant to this goal.
    pub unsettled_effects: BTreeSet<ToolInvocationId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionProposal {
    pub criteria_revision: Revision,
    pub criteria: BTreeMap<CriterionId, CriterionCompletion>,
    #[serde(default)]
    pub limitations: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionCompletion {
    pub evidence: BTreeSet<EvidenceId>,
    pub checks: BTreeMap<CheckId, EvidenceId>,
}

/// Completion evidence accepted by the goal controller. Referenced observations
/// are immutable and remain available in the journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CompletionRecord(CompletionProposal);

impl CompletionRecord {
    pub fn criteria_revision(&self) -> Revision {
        self.0.criteria_revision
    }

    pub fn criteria(&self) -> &BTreeMap<CriterionId, CriterionCompletion> {
        &self.0.criteria
    }

    pub fn limitations(&self) -> &[String] {
        &self.0.limitations
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CompletionError {
    #[error("invalid goal criteria: {0}")]
    InvalidCriteria(&'static str),
    #[error("invalid or conflicting artifact scope for check {0:?}")]
    InvalidCheckScope(CheckId),
    #[error("completion used criteria revision {proposed}, current revision is {current}")]
    StaleCriteria {
        proposed: Revision,
        current: Revision,
    },
    #[error("required child {0} has unresolved work")]
    UnresolvedChild(SessionId),
    #[error("tool effect {0} is unsettled")]
    UnsettledEffect(ToolInvocationId),
    #[error("completion limitations exceed the supported count or byte limit")]
    InvalidLimitations,
    #[error("missing completion evidence for criterion {0:?}")]
    MissingCriterion(CriterionId),
    #[error("completion refers to unknown criterion {0:?}")]
    UnknownCriterion(CriterionId),
    #[error("criterion {0:?} references too many evidence records")]
    TooMuchEvidence(CriterionId),
    #[error("evidence record {0:?} is missing or no longer accepted")]
    MissingEvidence(EvidenceId),
    #[error("evidence record {0:?} targets another criterion or criteria revision")]
    StaleEvidence(EvidenceId),
    #[error("evidence record {0:?} does not establish that its criterion is met")]
    EvidenceNotMet(EvidenceId),
    #[error("evidence record {0:?} has an invalid or insufficient basis")]
    InvalidEvidence(EvidenceId),
    #[error("artifact {0:?} is missing or changed since verification")]
    StaleArtifact(ArtifactId),
    #[error("missing evidence for artifact {artifact:?} and criterion {criterion:?}")]
    MissingArtifactEvidence {
        criterion: CriterionId,
        artifact: ArtifactId,
    },
    #[error("missing required check {0:?}")]
    MissingCheck(CheckId),
    #[error("unknown check {0:?} in completion")]
    UnknownCheck(CheckId),
    #[error("check {0:?} does not reference its current outcome for these criteria")]
    StaleCheck(CheckId),
    #[error("required check {0:?} failed")]
    FailedCheck(CheckId),
}

/// Check a completion proposal without updating the goal. The journal owner
/// must ensure these observations remain current when committing the transition.
pub fn validate_completion(
    criteria: &GoalCriteria,
    proposal: &CompletionProposal,
    context: &CompletionContext,
) -> Result<CompletionRecord, CompletionError> {
    criteria.validate()?;
    if proposal.criteria_revision != criteria.revision {
        return Err(CompletionError::StaleCriteria {
            proposed: proposal.criteria_revision,
            current: criteria.revision,
        });
    }
    if let Some(&child) = context.unresolved_required_children.first() {
        return Err(CompletionError::UnresolvedChild(child));
    }
    if let Some(&effect) = context.unsettled_effects.first() {
        return Err(CompletionError::UnsettledEffect(effect));
    }
    validate_limitations(&proposal.limitations)?;
    for (id, criterion) in &criteria.criteria {
        let proof = proposal
            .criteria
            .get(id)
            .ok_or(CompletionError::MissingCriterion(*id))?;
        validate_criterion(*id, criteria.revision, criterion, proof, context)?;
    }
    if let Some(&id) = proposal
        .criteria
        .keys()
        .find(|id| !criteria.criteria.contains_key(id))
    {
        return Err(CompletionError::UnknownCriterion(id));
    }
    Ok(CompletionRecord(proposal.clone()))
}

fn validate_limitations(limitations: &[String]) -> Result<(), CompletionError> {
    if limitations.len() > MAX_LIMITATIONS {
        return Err(CompletionError::InvalidLimitations);
    }
    let mut total_bytes = 0;
    for note in limitations {
        if note.len() > MAX_LIMITATION_BYTES || note.trim().is_empty() {
            return Err(CompletionError::InvalidLimitations);
        }
        total_bytes += note.len();
    }
    if total_bytes > MAX_LIMITATIONS_BYTES {
        return Err(CompletionError::InvalidLimitations);
    }
    Ok(())
}

fn validate_criterion(
    id: CriterionId,
    revision: Revision,
    criterion: &Criterion,
    proof: &CriterionCompletion,
    context: &CompletionContext,
) -> Result<(), CompletionError> {
    if proof.evidence.is_empty() {
        return Err(CompletionError::MissingCriterion(id));
    }
    if proof.evidence.len() > MAX_EVIDENCE_PER_CRITERION {
        return Err(CompletionError::TooMuchEvidence(id));
    }
    validate_checks(revision, criterion, proof, context)?;
    let mut covered = BTreeSet::new();
    for &evidence_id in &proof.evidence {
        let evidence = context
            .evidence
            .get(&evidence_id)
            .ok_or(CompletionError::MissingEvidence(evidence_id))?;
        if evidence.criterion != id || evidence.criteria_revision != revision {
            return Err(CompletionError::StaleEvidence(evidence_id));
        }
        if !evidence.met {
            return Err(CompletionError::EvidenceNotMet(evidence_id));
        }
        match &evidence.basis {
            EvidenceBasis::ArtifactInspection { artifacts }
                if !artifacts.is_empty() && artifacts.len() <= MAX_ARTIFACTS_PER_CRITERION =>
            {
                validate_artifacts(artifacts, &context.artifacts)?;
                covered.extend(artifacts.keys().copied());
            }
            EvidenceBasis::Verification { check, outcome }
                if proof.checks.get(check) == Some(outcome) =>
            {
                let verification = context
                    .checks
                    .get(check)
                    .ok_or(CompletionError::MissingCheck(*check))?;
                covered.extend(verification.artifacts.keys().copied());
            }
            EvidenceBasis::AgentAssessment { statement }
                if criterion.artifacts.is_empty()
                    && criterion.required_checks.is_empty()
                    && statement.len() <= MAX_ASSESSMENT_BYTES
                    && !statement.trim().is_empty() => {}
            _ => return Err(CompletionError::InvalidEvidence(evidence_id)),
        }
    }
    if let Some(&artifact) = criterion.artifacts.difference(&covered).next() {
        return Err(CompletionError::MissingArtifactEvidence {
            criterion: id,
            artifact,
        });
    }
    Ok(())
}

fn validate_checks(
    revision: Revision,
    criterion: &Criterion,
    proof: &CriterionCompletion,
    context: &CompletionContext,
) -> Result<(), CompletionError> {
    for (&check, scope) in &criterion.required_checks {
        let record = proof
            .checks
            .get(&check)
            .ok_or(CompletionError::MissingCheck(check))?;
        let outcome = context
            .checks
            .get(&check)
            .ok_or(CompletionError::MissingCheck(check))?;
        if outcome.check != check
            || outcome.record != *record
            || outcome.criteria_revision != revision
        {
            return Err(CompletionError::StaleCheck(check));
        }
        if !outcome.passed {
            return Err(CompletionError::FailedCheck(check));
        }
        if !scope.iter().eq(outcome.artifacts.keys()) {
            return Err(CompletionError::InvalidCheckScope(check));
        }
        validate_artifacts(&outcome.artifacts, &context.artifacts)?;
    }
    if let Some(&check) = proof
        .checks
        .keys()
        .find(|id| !criterion.required_checks.contains_key(id))
    {
        return Err(CompletionError::UnknownCheck(check));
    }
    Ok(())
}

fn validate_artifacts(
    observed: &BTreeMap<ArtifactId, ArtifactVersion>,
    current: &BTreeMap<ArtifactId, ArtifactVersion>,
) -> Result<(), CompletionError> {
    for (&id, version) in observed {
        if current.get(&id) != Some(version) {
            return Err(CompletionError::StaleArtifact(id));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
