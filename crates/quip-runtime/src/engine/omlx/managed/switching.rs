//! Bind each switch to one engine and its own ledger. The backend may
//! acknowledge a cancelled request after another generation has started.

use super::*;
use crate::engine::{
    pool::{Ledger, MacCopy, Plan},
    residency::UnloadError,
};

/// Inputs from a checked variable layout, in the engine's alias order.
/// Binding is not a measurement or approval of this layout.
pub(super) struct VariablePlan {
    pub(super) pid: u32,
    pub(super) bytes: u64,
    pub(super) copies: Vec<VariableCopy>,
}

/// Keep both identifiers from the checked layout. Different catalog
/// models can serve the same default alias in successive generations.
pub(super) struct VariableCopy {
    pub(super) model_id: String,
    pub(super) alias: String,
    pub(super) capacity: MacCopy,
}

pub(super) fn bind(
    admission: &OmlxAdmission,
    idle: Option<Duration>,
    variable: Option<VariablePlan>,
) -> RuntimeResult<(Arc<Residency>, Option<Ledger>)> {
    let unloader = admission.unloader().map_err(engine_error)?;
    let Some(plan) = variable else {
        return Ok((Residency::new(Arc::new(unloader), idle), None));
    };
    let switch = Arc::new(Switch::new(unloader, plan)?);
    let ledger = switch.ledger.clone();
    Ok((Residency::new(switch, idle), Some(ledger)))
}

struct Switch {
    unloader: OmlxUnloader,
    pid: u32,
    ledger: Ledger,
}

impl Switch {
    fn new(unloader: OmlxUnloader, plan: VariablePlan) -> RuntimeResult<Self> {
        let state = &unloader.admission.0;
        // A catalog model identifies one variable copy. Never infer its
        // index from a directory name or a previous generation's order.
        let invalid = |ids: &[String]| {
            ids.len() != plan.copies.len()
                || ids
                    .iter()
                    .enumerate()
                    .any(|(i, id)| id.is_empty() || ids[..i].contains(id))
        };
        if !state.open.load(Ordering::Acquire)
            || plan.pid == 0
            || plan.pid != state.pid
            || plan.bytes > state.limits.budget
            || plan.copies.len() != state.limits.windows.len()
            || invalid(&state.models)
            || invalid(&state.aliases)
            || invalid(&state.directories)
            || plan.copies.iter().enumerate().any(|(i, copy)| {
                copy.model_id != state.models[i]
                    || copy.alias != state.aliases[i]
                    || copy.capacity.window != u64::from(state.limits.windows[i])
                    || copy.capacity.staged_sequences > state.limits.scheduler as usize
                    || (i == 0 && copy.capacity.staged_sequences != state.limits.scheduler as usize)
                    || (i != 0 && copy.capacity.sequences != 1)
            })
        {
            return Err(engine_error(
                "Mac pool does not match the running engine and its staged limits",
            ));
        }
        let ledger = Ledger::new(Plan::Mac {
            bytes: plan.bytes,
            copies: plan.copies.into_iter().map(|copy| copy.capacity).collect(),
        })
        .map_err(|_| engine_error("invalid Mac pool capacity"))?;
        Ok(Self {
            unloader,
            pid: plan.pid,
            ledger,
        })
    }

    async fn inspect(&self) -> Result<super::super::OmlxStatus, UnloadError> {
        let status = self
            .unloader
            .control
            .inspect(self.pid)
            .await
            .map_err(|error| UnloadError::Failed(error.to_string()))?;
        let state = &self.unloader.admission.0;
        if !state.open.load(Ordering::Acquire)
            || !self.ledger.admission_status().0
            || status.discovered_models as usize != state.aliases.len()
        {
            return Err(UnloadError::Failed("the Mac generation changed".into()));
        }
        Ok(status)
    }
}

impl Unload for Switch {
    fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a> {
        Box::pin(async move {
            let admission = &self.unloader.admission;
            let copy = admission
                .models()
                .iter()
                .position(|id| id == model)
                .ok_or_else(|| UnloadError::Failed("unknown Mac model".into()))?;
            let _lease = admission
                .try_acquire(copy)
                .map_err(|error| UnloadError::Failed(error.to_string()))?;
            if !self.ledger.activity().drained() {
                return Err(UnloadError::Pending("the Mac pool is draining".into()));
            }
            // A stopped listener counts as success on ordinary routes. For
            // memory accounting require this very child before and after
            // the unload, and its authenticated report of a free domain.
            self.inspect().await?;
            self.unloader.unload(model).await?;
            let status = self.inspect().await?;
            // Residency still excludes all admissions, even when the
            // waiter that started this switch has since been cancelled.
            if !status.is_idle()
                || status.loaded_models != 0
                || status.accounted_model_bytes != 0
                || !self.ledger.unloaded(copy)
            {
                return Err(UnloadError::Pending("the Mac model is still in use".into()));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        omlx::tests::start_mock,
        pool::{Activity, Drain, Request},
    };
    use std::task::{Context, Waker};

    fn plan(engine: &OmlxEngine) -> VariablePlan {
        let copies = [("a", "local-qwen4"), ("b", "local-qwen4-2")]
            .into_iter()
            .enumerate()
            .map(|(i, (model_id, alias))| {
                let sequences = if i == 0 { 2 } else { 1 };
                let capacity = MacCopy {
                    weights: 700_000,
                    sequences,
                    staged_sequences: sequences,
                    bytes_per_token: 10,
                    attention_bytes_per_token: 4,
                    bytes_per_row: 100,
                    window: 65_536,
                    store_fixed: Duration::from_secs(1),
                    store_per_token: Duration::from_micros(10),
                };
                VariableCopy {
                    model_id: model_id.into(),
                    alias: alias.into(),
                    capacity,
                }
            })
            .collect();
        VariablePlan {
            pid: engine.pid(),
            bytes: 1_360_000,
            copies,
        }
    }

    async fn fixture(root: &Path) -> OmlxEngine {
        let mut engine = start_mock(root).await.unwrap();
        // Give each of the fixture's two directories a separate catalog ID.
        let state = Arc::get_mut(&mut engine.admission.0).unwrap();
        state.models = vec!["a".into(), "b".into()];
        state.limits.scheduler = 2;
        state.limits.budget = 1_360_000;
        engine
    }

    async fn load(engine: &mut OmlxEngine, copy: usize) {
        // The fixture loads only the addressed directory, then returns a
        // synthetic error because it has no model server behind it.
        let state = &engine.admission.0;
        let request = serde_json::json!({"model": state.aliases[copy], "messages": []});
        let reply = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", state.address))
            .bearer_auth(&state.api_key)
            .body(request.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 503);
        assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);
    }

    fn gate(engine: &OmlxEngine) -> (Arc<Residency>, Ledger) {
        let unloader = engine.admission.unloader().unwrap();
        let switch = Arc::new(Switch::new(unloader, plan(engine)).unwrap());
        let ledger = switch.ledger.clone();
        let gate = Residency::with_bounds(switch, Duration::ZERO, Duration::ZERO);
        (gate, ledger)
    }

    fn request(copy: usize) -> Request {
        let session = SessionId::new();
        Request {
            copy,
            session,
            root: session,
            tokens: 65_536,
            exclusive: false,
        }
    }

    async fn cancel(gate: &Arc<Residency>, ledger: &Ledger) -> (Admission, Drain) {
        let a = request(0);
        let lease = gate.admit_window("a", a.session, false).await.unwrap();
        let mut slot = ledger.acquire(a).await.unwrap();
        slot.dispatched();
        (lease, slot.abandon())
    }

    #[tokio::test]
    async fn a_switch_waits_without_a_row_until_the_backend_frees_the_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = fixture(dir.path()).await;
        let (gate, ledger) = gate(&engine);
        load(&mut engine, 0).await;
        let (lease, old) = cancel(&gate, &ledger).await;
        let b = request(1);
        let mut waiting = Box::pin(gate.admit_window("b", b.session, false));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(ledger.activity().draining, 1);
        assert_eq!(ledger.activity().queued, 0);
        ledger.expire_orphans();
        drop(lease);

        // The old model is still loading, then its unload is refused.
        let mode = dir.path().join("unload-mode");
        fs::write(&mode, "loading 1").unwrap();
        assert!(waiting.await.err().unwrap().contains("still loading"));
        fs::write(&mode, "refused 403").unwrap();
        let refused = gate.admit_window("b", b.session, false).await;
        assert!(refused.err().unwrap().contains("HTTP 403"));
        assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 1);
        assert_eq!(gate.resident().as_deref(), Some("a"));
        assert_eq!(ledger.activity().orphaned, 1);

        fs::remove_file(mode).unwrap();
        let other = gate.admit_window("b", b.session, false).await.unwrap();
        assert_eq!(ledger.activity(), Activity::default());
        let slot = ledger.acquire_reporting(b, Some(&|_, _| {})).await.unwrap();
        load(&mut engine, 1).await;
        drop((slot, other));

        // The original slot is reusable. Its stale cancellation reply must
        // not uncharge the next request, even in the same generation.
        let (_again, fresh) = cancel(&gate, &ledger).await;
        assert_eq!(engine.status().await.unwrap().unwrap().loaded_models, 0);
        assert_eq!(fresh.slot, old.slot);
        ledger.confirm_idle(old);
        assert_eq!(ledger.drains(), [fresh]);
        ledger.confirm_idle(fresh);
        engine.stop(false).await.unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_waiter_cannot_readmit_the_old_alias_ahead_of_its_unload() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = fixture(dir.path()).await;
        let (gate, ledger) = gate(&engine);
        let (lease, _) = cancel(&gate, &ledger).await;
        ledger.expire_orphans();
        drop(lease);
        let mut waiting = Box::pin(gate.admit_window("b", SessionId::new(), false));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        drop(waiting);
        assert!(!gate.can_start("a"));
        assert!(!gate.can_start("b"));
        let mut next = Box::pin(gate.admit_window("a", SessionId::new(), false));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(next.await.unwrap());
        assert!(gate.can_start("a"));
        assert_eq!(ledger.activity(), Activity::default());
        engine.stop(false).await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_generation_and_inconsistent_status_never_release_the_charge() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = fixture(dir.path()).await;
        let (gate, ledger) = gate(&engine);
        let (lease, _) = cancel(&gate, &ledger).await;
        ledger.expire_orphans();
        drop(lease);
        let mode = dir.path().join("fixture-mode");
        for status in ["foreign", "resident"] {
            fs::write(&mode, status).unwrap();
            assert!(
                gate.admit_window("b", SessionId::new(), false)
                    .await
                    .is_err()
            );
            assert_eq!(ledger.activity().orphaned, 1);
        }
        fs::remove_file(mode).unwrap();
        engine.stop(false).await.unwrap();
        assert!(
            gate.admit_window("b", SessionId::new(), false)
                .await
                .is_err()
        );
        assert_eq!(ledger.activity().orphaned, 1);
    }

    #[tokio::test]
    async fn retiring_the_pool_fences_an_outstanding_unload_and_a_late_reply() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut old = fixture(first.path()).await;
        let mut new = fixture(second.path()).await;
        let (previous, retired) = gate(&old);
        let (current, live) = gate(&new);
        let (lease, stale) = cancel(&previous, &retired).await;
        retired.expire_orphans();
        drop(lease);

        // Poll once to start the detached switch, then retire its ledger
        // before the task can release any memory.
        let mut switch = Box::pin(previous.admit_window("b", SessionId::new(), false));
        assert!(
            switch
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        retired.close();
        let (_lease, fresh) = cancel(&current, &live).await;
        assert_eq!((stale.copy, stale.slot), (fresh.copy, fresh.slot));
        assert!(switch.await.err().unwrap().contains("generation changed"));
        assert_eq!(retired.activity().orphaned, 1);
        live.confirm_idle(stale);
        assert_eq!(live.drains(), [fresh]);
        live.confirm_idle(fresh);
        old.stop(false).await.unwrap();
        new.stop(false).await.unwrap();
    }

    #[tokio::test]
    async fn only_the_bound_alias_order_accepts_a_variable_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = fixture(dir.path()).await;
        let admission = engine.admission();
        assert!(bind(&admission, None, None).unwrap().1.is_none());
        assert!(
            bind(&admission, None, Some(plan(&engine)))
                .unwrap()
                .1
                .is_some()
        );
        let mut wrong = plan(&engine);
        wrong.bytes += 1;
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[1].capacity.window -= 1;
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[1].capacity.staged_sequences = 3;
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[1].model_id = "c".into();
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[0].model_id = "b".into();
        wrong.copies[1].model_id = "a".into();
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[0].alias = "local-qwen4-2".into();
        wrong.copies[1].alias = "local-qwen4".into();
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[0].capacity.sequences = 1;
        wrong.copies.reverse();
        assert!(bind(&admission, None, Some(wrong)).is_err());
        let mut wrong = plan(&engine);
        wrong.copies[1].capacity = wrong.copies[0].capacity.clone();
        assert!(bind(&admission, None, Some(wrong)).is_err());
        engine.stop(false).await.unwrap();
        assert!(bind(&admission, None, Some(plan(&engine))).is_err());
    }
}
