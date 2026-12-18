//! Admission for a validated fixed-row launch. One model, one alias,
//! one ledger. Charge a whole row across counting, summaries and the final
//! answer. The measured layout permits no automatic enlargement.

use super::*;
use crate::capacity::health::PoolEventKind;
use std::sync::OnceLock;

type Observer = Box<dyn Fn(PoolEventKind) + Send + Sync>;
use crate::engine::{
    omlx::http::Control,
    pool::{Ledger, ORPHAN_AFTER, Position, Request, Reservation},
};
use quip_agent::executor::{PoolAdmission, PoolRetry, name_route_wait};
use quip_models::ErrorKind;
use quip_types::TurnWait;

pub(super) struct StoreGate {
    ledger: Ledger,
    observer: OnceLock<Observer>,
    pub(super) rows: Rows,
    pub(super) writer: Arc<Semaphore>,
    pub(super) hold: Duration,
    control: Control,
    pid: u32,
    admission: OmlxAdmission,
}

pub(super) struct Row {
    gate: Arc<StoreGate>,
    reservation: Reservation,
    state: Stream,
    prepared: bool,
}

enum Stream {
    Unused,
    Sent,
    Ended,
}

impl StoreGate {
    pub(super) fn new(
        (rows, hold, pid): (Rows, Duration, u32),
        admission: OmlxAdmission,
    ) -> RuntimeResult<Arc<Self>> {
        // A check measures one alias. A different resident model must
        // never wait for or consume one of these reservations.
        if admission.aliases().len() != 1 {
            return Err(engine_error("the checked Mac rows require one alias"));
        }
        let rows = Rows::new(rows.count, rows.window).map_err(engine_error)?;
        let ledger =
            Ledger::new(rows.pool()).map_err(|_| engine_error("invalid Mac row capacity"))?;
        let control = admission.unloader().map_err(engine_error)?.control;
        Ok(Arc::new(Self {
            ledger,
            observer: OnceLock::new(),
            rows,
            writer: Arc::new(Semaphore::new(1)),
            hold,
            control,
            pid,
            admission,
        }))
    }

    pub(super) fn observe(&self, observer: Observer) {
        // Only the publisher of this generation installs an observer.
        self.observer.get_or_init(|| observer);
    }

    fn report(&self, kind: PoolEventKind) {
        if let Some(observer) = self.observer.get() {
            observer(kind);
        }
    }

    pub(super) fn pool_status(&self) -> quip_types::PoolStatus {
        self.ledger.pool_status()
    }

    /// Use the checked limit even when all slots are occupied. A pressure
    /// cap bounds new work, and a lost stream suspends the extra fan-out
    /// until the engine confirms it has stopped.
    pub(super) fn agent_sequences(&self) -> u32 {
        let status = self.pool_status();
        if status.waiting_for_idle {
            return 1;
        }
        let checked = usize::from(self.rows.count);
        status.max_requests.unwrap_or(checked).min(checked) as u32
    }

    pub(super) fn has_orphans(&self) -> bool {
        self.ledger.activity().orphaned > 0
    }

    pub(super) fn activity(
        &self,
        include_orphans: bool,
        slots: Option<&mut crate::engine::pool::SlotSnapshot>,
    ) -> (u64, u64) {
        let activity = match slots {
            Some(rows) => {
                let activity = self.ledger.snapshot(rows);
                // The worker may have exited before its routes are revoked.
                if !self.admission.0.open.load(Ordering::Acquire) {
                    rows.pool = None;
                }
                activity
            }
            None => self.ledger.activity(),
        };
        let orphans = if include_orphans {
            activity.orphaned
        } else {
            0
        };
        (
            (activity.in_flight + activity.draining + activity.storing + orphans) as u64,
            activity.in_flight as u64,
        )
    }

    pub(super) async fn reserve(
        self: &Arc<Self>,
        root: SessionId,
        session: SessionId,
        alone: bool,
        position: Option<Position>,
    ) -> Result<Row, String> {
        let request = Request {
            root,
            session,
            copy: 0,
            tokens: self.rows.window,
            exclusive: alone,
        };
        let report = |ahead| name_route_wait(TurnWait::Queued { ahead });
        let reservation = self
            .ledger
            .acquire_at(request, position, Some(&report))
            .await
            .map_err(|_| "The Mac row could not be admitted. Check the engine status.")?;
        name_route_wait(TurnWait::Model);
        Ok(Row {
            gate: self.clone(),
            reservation,
            state: Stream::Unused,
            prepared: false,
        })
    }

    /// Reuse the generation's authenticated, identity-checked status path.
    /// The server exposes aggregate counts. Waiting for *all* rows to go
    /// idle avoids mistaking a sibling's finish for this cancellation.
    async fn idle(&self) -> bool {
        while self.admission.0.open.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if !self.admission.0.open.load(Ordering::Acquire) {
                break;
            }
            if self
                .control
                .inspect(self.pid)
                .await
                .is_ok_and(|status| status.discovered_models == 1 && status.is_idle())
            {
                return true;
            }
        }
        false
    }

    async fn store(&self) {
        let _writer = self
            .writer
            .acquire()
            .await
            .expect("store writer stays open");
        tokio::time::sleep(self.hold).await;
    }
}

impl Row {
    pub(super) fn release(mut self, dispatch: Dispatch) {
        match self.state {
            Stream::Unused => {}
            Stream::Ended => {
                self.reservation.writing();
                tokio::spawn(async move {
                    self.gate.store().await;
                    drop(dispatch);
                    drop(self.reservation);
                });
            }
            Stream::Sent => {
                let drain = self.reservation.abandon();
                let gate = self.gate;
                tokio::spawn(async move {
                    // Release residency at the orphan deadline. Keep the original
                    // engine lease until the writer finishes. A graceful stop can
                    // otherwise observe idle before the next poll and skip the hold.
                    // A forced stop closes admission without waiting on this lease.
                    let mut residency = Some(dispatch.admission);
                    let idle = match tokio::time::timeout(ORPHAN_AFTER, gate.idle()).await {
                        Ok(idle) => idle,
                        Err(_) => {
                            gate.ledger.activity();
                            drop(residency.take());
                            gate.report(PoolEventKind::Orphaned);
                            gate.idle().await
                        }
                    };
                    if idle && gate.admission.0.open.load(Ordering::Acquire) {
                        gate.ledger.drain_writing(drain);
                        gate.store().await;
                    }
                    drop((residency, dispatch.engine));
                    gate.ledger.confirm_idle(drain);
                });
            }
        }
    }
}

impl PoolAdmission for ResidencyGate {
    fn prepare(&self, root: SessionId, exclusive: bool) {
        *self.request.lock().expect("row request mutex") = (root, exclusive, None);
    }

    fn prepare_retry(&self, root: SessionId, prior: &PoolRetry) {
        *self.request.lock().expect("row request mutex") =
            (root, true, prior.position::<Position>().cloned());
    }

    fn summary_retry(&self) -> Option<quip_agent::compaction::SummaryRetry> {
        self.admission
            .lock()
            .expect("residency admission mutex")
            .as_ref()
            .and_then(|dispatch| dispatch.row.as_ref())
            .map(|row| row.reservation.summary.clone())
    }

    fn retry_position(&self) -> PoolRetry {
        self.admission
            .lock()
            .expect("residency admission mutex")
            .as_ref()
            .and_then(|dispatch| dispatch.row.as_ref())
            .map(|row| PoolRetry::new(row.reservation.position()))
            .unwrap_or_default()
    }

    fn begin_count(&self) {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        if let Some(row) = dispatch.as_mut().and_then(|dispatch| dispatch.row.as_mut()) {
            row.reservation.begin_count();
        }
    }

    fn end_count(&self, error: Option<&mut ModelError>) {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let Some(row) = dispatch.as_mut().and_then(|dispatch| dispatch.row.as_mut()) else {
            return;
        };
        let memory = error.filter(|error| error.kind == ErrorKind::MemoryAdmission);
        if row.reservation.end_count(memory.is_some())
            && let Some(error) = memory
        {
            error.kind = ErrorKind::PoolPressure;
            let gate = row.gate.clone();
            drop(dispatch);
            gate.report(PoolEventKind::Pressure);
        }
    }

    fn begin(&self, prompt: u64, output: u64) -> Result<(), ModelError> {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let row = dispatch
            .as_mut()
            .and_then(|dispatch| dispatch.row.as_mut())
            .ok_or_else(|| ModelError::new(ErrorKind::Backend, "Mac row admission expired"))?;
        if row.prepared || matches!(row.state, Stream::Sent) {
            return Err(ModelError::new(
                ErrorKind::Backend,
                "the previous Mac request is still active",
            ));
        }
        if output == 0 || prompt.saturating_add(output) > row.gate.rows.window {
            return Err(ModelError::new(
                ErrorKind::ContextOverflow,
                "the request exceeds the checked Mac row window",
            ));
        }
        row.prepared = true;
        Ok(())
    }

    fn dispatched(&self) -> Result<(), ModelError> {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let row = dispatch
            .as_mut()
            .and_then(|current| current.row.as_mut())
            .filter(|row| row.prepared)
            .ok_or_else(|| {
                ModelError::new(ErrorKind::Backend, "Mac row dispatch was not prepared")
            })?;
        row.prepared = false;
        row.reservation.dispatched();
        row.state = Stream::Sent;
        Ok(())
    }

    fn end(&self, error: Option<&mut ModelError>) {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let Some(row) = dispatch.as_mut().and_then(|dispatch| dispatch.row.as_mut()) else {
            return;
        };
        // A provider-side encoding refusal can end a request before
        // sending. Preserve an earlier store and its original accounting.
        if std::mem::take(&mut row.prepared) {
            return;
        }
        let overlap = row
            .reservation
            .stream_ended(error.as_deref().map(|e| e.kind));
        row.state = Stream::Ended;
        if overlap && let Some(error) = error.filter(|e| e.kind == ErrorKind::MemoryAdmission) {
            error.kind = ErrorKind::PoolPressure;
            let gate = row.gate.clone();
            drop(dispatch);
            gate.report(PoolEventKind::Pressure);
        }
    }
}
