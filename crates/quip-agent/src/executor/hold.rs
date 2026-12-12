//! A turn waits while the settings that bound its permissions cannot be read.
//!
//! An unreadable file is neither a narrowing nor a widening: the turn keeps
//! its tool list and its loaded skills, holds no inference slot, and goes on
//! within a quarter second of the file reading again, with the external tools
//! the fix allowed, enabled or switched off. Cancellation, a boundary pause
//! and an engine revoke end the wait as they end a wait for admission.

use super::*;

/// How often a held turn reads the settings again.
const RECHECK: std::time::Duration = std::time::Duration::from_millis(250);

/// The global permission ceiling, sampled before each model request and
/// each tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ceiling {
    /// The settings allow these permissions.
    Ready(AgentPermissions),
    /// Part of the settings cannot be read, named by `unread`, never by
    /// value. `permissions` are what the rest allows within the last
    /// settings read whole: a narrowing applies, a widening waits.
    Limited {
        permissions: AgentPermissions,
        unread: String,
    },
    /// The settings cannot be read, so nothing is granted or taken away
    /// until they can. `keys` names what is wrong, never a value.
    Held { keys: String },
}

/// An inference slot and the engine lease it was granted under.
pub(super) type Permit<'a> = (tokio::sync::SemaphorePermit<'a>, Option<Box<dyn Send>>);

/// What ends a hold: the run's cancellation, its boundary-pause token when
/// the hold is at a boundary, and its engine's revoke.
pub(super) type Signals<'a> = (
    &'a Cancellation,
    Option<&'a Cancellation>,
    Option<&'a Cancellation>,
);

/// The refusal for a call that found the settings unreadable as it started,
/// in the moment after the check before it passed. `keys` names what is
/// wrong, never a value.
pub fn settings_unreadable(keys: &str) -> String {
    format!(
        "Quip cannot read its settings file (settings.toml: {keys}), so this tool is \
         unavailable until the user fixes it. quip doctor shows the problem."
    )
}

impl Executor {
    /// Waits while the settings cannot be read, reading them again every
    /// 250 ms, in the phase that tells the user why. The caller holds no
    /// inference permit. `stop` is the run's boundary-pause token, when the
    /// wait is at a boundary: nothing has started that a pause would leave
    /// running. Returns how the turn ended when it was cancelled, paused at
    /// that boundary or its engine revoked first, and `None` once the
    /// settings read again.
    pub(super) async fn hold(
        &self,
        lease: RunLease,
        mut keys: String,
        (cancellation, stop, revoked): Signals<'_>,
        progress: &mut Progress,
    ) -> Result<Option<TurnOutcome>, ExecutorError> {
        loop {
            progress.waiting_for_settings(&keys);
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return self
                        .pause(lease, "turn cancelled while waiting for settings")
                        .await
                        .map(Some);
                }
                _ = wait_for_engine_revoke(stop) => {
                    return self.pause(lease, BOUNDARY_PAUSE).await.map(Some);
                }
                _ = wait_for_engine_revoke(revoked) => {
                    return self.block(lease, ENGINE_DISABLED_RUN_REASON).await.map(Some);
                }
                _ = tokio::time::sleep(RECHECK) => {}
            }
            match self.current_permissions() {
                Ok(_) => return Ok(None),
                Err(next) => keys = next,
            }
        }
    }

    /// Holds a request that already had its slot: waits for the settings
    /// without it, discovers the external tools the fix allowed, enabled or
    /// switched off as the loop top does, then queues for the slot again
    /// through the same gate, and passes the same dispatch check, as its
    /// first admission. Returns the new permit, or how the turn ended.
    pub(super) async fn hold_and_readmit<'a>(
        &self,
        lease: RunLease,
        mut keys: String,
        loaded: &mut LoadedContext,
        (gate, admission): (Option<&dyn InferenceGate>, &'a Semaphore),
        signals: Signals<'_>,
        progress: &mut Progress,
    ) -> Result<Result<Permit<'a>, TurnOutcome>, ExecutorError> {
        let (cancellation, stop, revoked) = signals;
        loop {
            if let Some(outcome) = self.hold(lease, keys, signals, progress).await? {
                return Ok(Err(outcome));
            }
            let permissions = match self.current_permissions() {
                Ok(permissions) => permissions,
                Err(next) => {
                    keys = next;
                    continue;
                }
            };
            let filter = match self.current_tool_filter(loaded.branch.session_id).await {
                Ok(filter) => filter,
                Err(ExecutorError::Invariant(reason)) => {
                    return self.block(lease, reason).await.map(Err);
                }
                Err(error) => return Err(error),
            };
            // Discovery can start processes, so it runs here, without the
            // slot, as at the loop top.
            let patch = self
                .external_tools_patch(&loaded.projection, cancellation, permissions, &filter)
                .await;
            if cancellation.is_cancelled() {
                return self
                    .pause(lease, "turn cancelled before model dispatch")
                    .await
                    .map(Err);
            }
            // Settings that broke again during discovery may have hidden
            // tools that are still allowed: nothing is patched.
            if let Err(next) = self.current_permissions() {
                keys = next;
                continue;
            }
            if let Some(patch) = patch {
                self.append(lease, &loaded.branch, NodePayload::SystemPatch(patch))
                    .await?;
                *loaded = self.load_context(loaded.branch.id).await?;
            }
            break;
        }
        progress.phase(TurnPhase::WaitingForModel);
        let engine = match gate.map(InferenceGate::acquire).transpose() {
            Ok(engine) => engine,
            Err(_) if cancellation.is_cancelled() => {
                return self
                    .pause(lease, "turn cancelled while waiting for model admission")
                    .await
                    .map(Err);
            }
            Err(_) if revoked.is_some_and(Cancellation::is_cancelled) => {
                return self.block(lease, ENGINE_DISABLED_RUN_REASON).await.map(Err);
            }
            Err(reason) => return self.block(lease, reason).await.map(Err),
        };
        let slot = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                drop(engine);
                return self
                    .pause(lease, "turn cancelled while waiting for model admission")
                    .await
                    .map(Err);
            }
            _ = wait_for_engine_revoke(stop) => {
                drop(engine);
                return self.pause(lease, BOUNDARY_PAUSE).await.map(Err);
            }
            _ = wait_for_engine_revoke(revoked) => {
                return self.block(lease, ENGINE_DISABLED_RUN_REASON).await.map(Err);
            }
            slot = waits::queued(progress, admission) => slot
                .map_err(|_| ExecutorError::Invariant("model admission closed".into()))?,
        };
        if let Some(gate) = gate {
            let dispatch = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return self.pause(lease, "turn cancelled before model dispatch").await.map(Err);
                }
                _ = wait_for_engine_revoke(stop) => {
                    return self.pause(lease, BOUNDARY_PAUSE).await.map(Err);
                }
                _ = wait_for_engine_revoke(revoked) => {
                    return self.block(lease, ENGINE_DISABLED_RUN_REASON).await.map(Err);
                }
                result = waits::named(progress, TurnWait::Model, gate.check_dispatch()) => result,
            };
            if let Err(reason) = dispatch {
                return self.block(lease, reason).await.map(Err);
            }
        }
        if stop.is_some_and(Cancellation::is_cancelled) {
            drop((slot, engine));
            return self.pause(lease, BOUNDARY_PAUSE).await.map(Err);
        }
        Ok(Ok((slot, engine)))
    }
}
