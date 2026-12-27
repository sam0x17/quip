//! Test only. Stage one Mac settings edit, then abort or record the
//! decision to publish a specific verified generation. This fixture
//! never launches an engine or publishes a route.

use super::{
    Directory, MAX_SETTINGS_BYTES, Settings, SettingsActivation, SettingsError, SettingsResult,
    SettingsStamp, SettingsStore, SetupSettings, digest, merge_settings, require_stamp,
    require_writable, snapshot, snapshot_from_document,
};
use crate::{
    capacity::{
        AppliedCapacity, CapacityReceipt, CapacityTarget, ReceiptGuard, ReceiptLookup,
        elastic::{CapacityPlanSettings, rows_check::Rows},
        host::HostFacts,
    },
    settings::{ExecutionSettings, ManagedOmlxSettings},
};
use quip_types::CommandId;
use serde::{Deserialize, Serialize};
use std::path::Path;

mod tests;

const PENDING: &str = "plan-apply.json";
// One exact settings document, worst-case JSON escaping and a bounded header.
const LIMIT: usize = 6 * MAX_SETTINGS_BYTES + 4096;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Automatic,
    Fixed(Rows),
}

impl Choice {
    fn edit(self, source: &Settings) -> SettingsResult<Settings> {
        let ExecutionSettings::ManagedOmlx(mac) = &source.execution else {
            return Err(SettingsError::Invalid("this change requires managed oMLX"));
        };
        if mac.instances.is_some() || mac.context_tokens.is_some() || mac.qwen4_ple_ssd_offload {
            return Err(SettingsError::Invalid(
                "review the existing execution pins first",
            ));
        }
        let mut next = source.clone();
        next.capacity.plan = match self {
            Self::Automatic => None,
            Self::Fixed(rows) => {
                let mut proposed = CapacityPlanSettings::rows(rows.count, rows.window);
                // Both an explicit resident pin and an omitted value are valid.
                if let Some(current) = &source.capacity.plan {
                    current
                        .validate_rows(&source.execution)
                        .map_err(SettingsError::Invalid)?;
                    proposed.copies[0].memory = current.copies[0].memory;
                }
                Some(proposed)
            }
        };
        next.validate()?;
        if next == *source {
            return Err(SettingsError::Invalid("the saved plan is unchanged"));
        }
        Ok(next)
    }
}

/// These inputs must come from the controller at the drain boundary.
/// A client may specify a choice and stamp, never the hardware evidence.
struct Review<'a> {
    managed: &'a ManagedOmlxSettings,
    host: &'a HostFacts,
    base: &'a CapacityReceipt,
    other_models: bool,
}

impl Review<'_> {
    fn verify(
        &self,
        state: &Path,
        settings: &Settings,
        choice: Choice,
    ) -> SettingsResult<CapacityReceipt> {
        if !matches!(&settings.execution, ExecutionSettings::ManagedOmlx(mac) if mac == self.managed)
            || self.host.mac().is_none()
            || self.other_models
        {
            return Err(SettingsError::Conflict);
        }
        let target =
            CapacityTarget::omlx(self.managed, self.host).ok_or(SettingsError::Conflict)?;
        let lookup = target.lookup(state);
        if !matches!(&lookup, ReceiptLookup::Matched(current) if current == self.base) {
            return Err(SettingsError::Conflict);
        }
        match choice {
            Choice::Automatic => Ok(self.base.clone()),
            Choice::Fixed(rows) => rows
                .resolve(state, &lookup, self.other_models)
                .map(|checked| checked.receipt)
                .map_err(SettingsError::Invalid),
        }
    }
}

// A stopped preview is a decision about saved settings only.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Target {
    Running,
    Stopped,
}

// Synthetic controller identities. The owner must reserve a unique generation
// for this operation and hold its approval through the decision.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    target: Target,
    operation: CommandId,
    owner: CommandId,
    approval: CommandId,
    generation: CommandId,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    scope: Scope,
    location_digest: String,
    expected: SettingsStamp,
    desired: SettingsStamp,
    choice: Choice,
    base_digest: String,
    effective_digest: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Staged,
    Publish,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    schema: u32,
    binding: Binding,
    phase: Phase,
    checksum: String,
    before: String,
}

fn location_digest(lock: &SettingsActivation, directory: &Directory) -> String {
    let config = lock.directory.path().as_os_str().as_encoded_bytes();
    let capacity = directory.path().as_os_str().as_encoded_bytes();
    digest(&[config, b"\0", capacity].concat())
}

fn invalid() -> SettingsError {
    SettingsError::Invalid("invalid Mac plan record")
}

// A larger revision number can make rollback exceed the byte limit.
// Check recovered documents independently, even when both stamps match.
fn check_rollback(edit: &SetupSettings) -> SettingsResult<()> {
    let restored = edit.restored()?.ok_or_else(invalid)?;
    Settings::from_toml(&restored)?;
    Ok(())
}

fn require_intent(directory: &Directory, expected: &[u8]) -> SettingsResult<()> {
    if directory.read(PENDING, LIMIT)?.as_deref() != Some(expected) {
        return Err(SettingsError::Conflict);
    }
    Ok(())
}

impl Pending {
    // Detect corruption including a phase flip. The expected stamp covers
    // the original bytes. Authentication remains a controller concern.
    fn checksum(&self) -> SettingsResult<String> {
        let plan = &self.binding;
        let scope = plan.scope;
        let ids = [
            scope.operation,
            scope.owner,
            scope.approval,
            scope.generation,
        ];
        if ids
            .iter()
            .enumerate()
            .any(|(i, id)| id.0.is_nil() || ids[..i].contains(id))
            || [&plan.base_digest, &plan.effective_digest]
                .iter()
                .any(|value| {
                    !value
                        .strip_prefix("sha256:")
                        .is_some_and(super::valid_digest)
                })
            || (plan.base_digest == plan.effective_digest)
                != matches!(plan.choice, Choice::Automatic)
        {
            return Err(invalid());
        }
        serde_json::to_vec(&(self.schema, self.phase, plan))
            .map(|bytes| digest(&bytes))
            .map_err(|_| invalid())
    }

    fn encode(&mut self, phase: Phase) -> SettingsResult<Vec<u8>> {
        self.phase = phase;
        self.checksum = self.checksum()?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid())?;
        if bytes.len() > LIMIT {
            return Err(invalid());
        }
        Ok(bytes)
    }

    fn documents(
        &self,
        lock: &SettingsActivation,
        directory: &Directory,
    ) -> SettingsResult<SetupSettings> {
        let plan = &self.binding;
        if self.schema != 2
            || self.checksum != self.checksum()?
            || plan.location_digest != location_digest(lock, directory)
        {
            return Err(invalid());
        }
        let before = snapshot_from_document(lock.directory.path(), self.before.clone())?;
        require_stamp(&before.stamp, &plan.expected)?;
        let next = plan.choice.edit(&before.settings)?;
        let desired = merge_settings(&before, next)?;
        let documents = SetupSettings {
            before: Some(before.toml),
            desired,
        };
        require_stamp(&lock.desired_stamp(&documents)?, &plan.desired)?;
        check_rollback(&documents)?;
        Ok(documents)
    }
}

// Match the publication lock order. Neither lock spans a drain or launch.
fn lock(store: &SettingsStore, state: &Path) -> SettingsResult<(SettingsActivation, ReceiptGuard)> {
    let settings = store.lock_activation()?;
    require_writable(&settings.directory)?;
    let receipts = ReceiptGuard::acquire(state)?;
    Ok((settings, receipts))
}

fn stage(
    store: &SettingsStore,
    state: &Path,
    scope: Scope,
    expected: &SettingsStamp,
    choice: Choice,
    review: &Review<'_>,
) -> SettingsResult<Binding> {
    let (settings, receipts) = lock(store, state)?;
    let directory = receipts.plan_directory();
    let current = snapshot(&settings.directory)?;
    require_stamp(&current.stamp, expected)?;
    let mut next = choice.edit(&current.settings)?;
    let effective = review.verify(state, &current.settings, choice)?;
    let edit = settings.prepare(Some(expected), next.clone())?;
    let prepared = settings.desired_snapshot(&edit)?;
    next.revision = prepared.stamp.revision;
    if prepared.settings != next {
        return Err(invalid());
    }
    check_rollback(&edit)?;
    let mut pending = Pending {
        schema: 2,
        binding: Binding {
            scope,
            location_digest: location_digest(&settings, directory),
            expected: current.stamp,
            desired: prepared.stamp,
            choice,
            base_digest: review.base.digest(),
            effective_digest: effective.digest(),
        },
        before: current.toml,
        phase: Phase::Staged,
        checksum: String::new(),
    };
    let bytes = pending.encode(Phase::Staged)?;
    directory.write(PENDING, &bytes, || {
        if directory.read(PENDING, LIMIT)?.is_some() {
            return Err(SettingsError::Conflict);
        }
        require_stamp(&snapshot(&settings.directory)?.stamp, expected)
    })?;
    // Either rename can succeed before its directory sync fails. Leave
    // the record in place on any error and inspect it during recovery.
    require_intent(directory, &bytes)?;
    settings.apply(&edit)?;
    Ok(pending.binding)
}

// The candidate retains the original binding in memory. The other fields
// describe its actual configuration, independent of the intended launch.
#[derive(Clone, Copy)]
enum Evidence {
    Launch {
        generation: CommandId,
    },
    Preview {
        generation: CommandId,
        inhibited: bool,
    },
}

impl Evidence {
    fn confirms(self, scope: Scope) -> bool {
        match self {
            Self::Launch { generation } => {
                scope.target == Target::Running && scope.generation == generation
            }
            Self::Preview {
                generation,
                inhibited,
            } => scope.target == Target::Stopped && inhibited && scope.generation == generation,
        }
    }
}

#[derive(Clone)]
struct Candidate {
    evidence: Evidence,
    // Count entries in the execution config too. Preview receipts exclude
    // other models, and launches can omit aliases without a receipt.
    other_capacity: usize,
    binding: Binding,
    stamp: SettingsStamp,
    rows: Option<Rows>,
    applied: AppliedCapacity,
}

// The caller holds the live approval and both locks through publication.
// On error, keep routes closed and reconcile under fresh locks. The
// decision may have already replaced the intent.
fn decide_locked(
    settings: &SettingsActivation,
    receipts: &ReceiptGuard,
    live: Scope,
    review: &Review<'_>,
    candidate: &Candidate,
) -> SettingsResult<()> {
    let directory = receipts.plan_directory();
    let state = directory.path().parent().ok_or_else(invalid)?;
    let bytes = directory
        .read(PENDING, LIMIT)?
        .ok_or(SettingsError::Conflict)?;
    let mut pending: Pending = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let plan = &candidate.binding;
    if live != plan.scope
        || !candidate.evidence.confirms(live)
        || candidate.other_capacity != 0
        || pending.phase != Phase::Staged
        || pending.binding != *plan
    {
        return Err(SettingsError::Conflict);
    }
    let edit = pending.documents(settings, directory)?;
    require_stamp(&candidate.stamp, &plan.desired)?;
    let decision = pending.encode(Phase::Publish)?;
    directory.write(PENDING, &decision, || {
        let current = snapshot(&settings.directory)?;
        require_stamp(&current.stamp, &plan.desired)?;
        let effective = review.verify(state, &current.settings, plan.choice)?;
        let rows = match plan.choice {
            Choice::Automatic => None,
            Choice::Fixed(rows) => Some(rows),
        };
        let actual = &candidate.applied;
        if review.base.digest() != plan.base_digest
            || effective.digest() != plan.effective_digest
            || candidate.rows != rows
            || actual.backend != effective.profile.backend
            || actual.model != effective.profile.model
            || actual.context_tokens != effective.context_tokens
            || actual.automatic != matches!(plan.choice, Choice::Automatic)
            || actual.instances != 1
            || actual.worker.is_some()
            || !actual.gpus.is_empty()
            || !actual.models.is_empty()
            || actual.receipt_digest.as_ref() != Some(&plan.effective_digest)
            || !settings.applied(&edit)?
        {
            return Err(SettingsError::Conflict);
        }
        require_intent(directory, &bytes)
    })
}

enum Recovery {
    Cancel(Scope),
    Startup,
}

fn recover(store: &SettingsStore, state: &Path, reason: Recovery) -> SettingsResult<bool> {
    let (settings, receipts) = lock(store, state)?;
    recover_locked(&settings, &receipts, reason)
}

fn recover_locked(
    settings: &SettingsActivation,
    receipts: &ReceiptGuard,
    reason: Recovery,
) -> SettingsResult<bool> {
    let directory = receipts.plan_directory();
    let Some(bytes) = directory.read(PENDING, LIMIT)? else {
        return Ok(false);
    };
    let pending: Pending = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if let Recovery::Cancel(scope) = reason
        && (scope != pending.binding.scope || pending.phase != Phase::Staged)
    {
        return Err(SettingsError::Conflict);
    }
    let edit = pending.documents(settings, directory)?;
    if pending.phase == Phase::Staged {
        settings.verify_recoverable(&edit)?;
        require_intent(directory, &bytes)?;
        settings.restore(&edit)?;
    }
    // A decision chooses the desired file. It confers no launch authority
    // on a restarted daemon and never licenses rewriting a changed file.
    directory.remove(PENDING, || {
        let matches = match pending.phase {
            Phase::Staged => settings.restored_stamp(&edit)?.is_some(),
            Phase::Publish => settings.applied(&edit)?,
        };
        if !matches {
            return Err(SettingsError::Conflict);
        }
        require_intent(directory, &bytes)
    })?;
    Ok(true)
}
