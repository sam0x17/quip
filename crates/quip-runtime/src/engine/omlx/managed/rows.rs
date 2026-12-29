//! One cache writer and one memory ledger per Mac generation.
//! Fixed rows stay charged for the full window. Only a variable
//! layout can settle counts between successive model calls.

use super::*;
use crate::capacity::health::PoolEventKind;
use std::sync::OnceLock;

type Observer = Box<dyn Fn(PoolEventKind) + Send + Sync>;
use crate::engine::{
    omlx::http::Control,
    pool::{Ledger, MacCopy, ORPHAN_AFTER, Position, Refusal, Request, Reservation},
};
use quip_agent::executor::{PoolAdmission, PoolRetry, name_route_wait};
use quip_models::ErrorKind;
use quip_types::TurnWait;

enum Budget {
    Fixed(Rows),
    Variable(Vec<MacCopy>),
}

pub(super) struct StoreGate {
    ledger: Ledger,
    observer: OnceLock<Observer>,
    budget: Budget,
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
    writes_cache: bool,
    prepared: bool,
    settled: Option<(u64, u64)>,
    copy: usize,
    hold: Duration,
}

enum Stream {
    Unused,
    Sent,
    Ended,
}

impl StoreGate {
    pub(super) fn bind(
        admission: &OmlxAdmission,
        idle: Option<Duration>,
        rows: Option<(Rows, Duration, u32)>,
        variable: Option<switching::VariablePlan>,
    ) -> RuntimeResult<(Arc<Residency>, Option<Arc<Self>>)> {
        let (budget, hold, pid) = match (rows, &variable) {
            (None, None) => {
                // An ordinary route has no shared cache writer. Only the
                // single-request scheduler can safely run without a ledger.
                if admission.0.limits.scheduler != 1 {
                    return Err(engine_error(
                        "the Mac scheduler requires a checked row layout",
                    ));
                }
                return Ok((switching::bind(admission, idle, None)?.0, None));
            }
            (Some((rows, hold, pid)), None) => {
                let rows = Rows::new(rows.count, rows.window).map_err(engine_error)?;
                if !admission.matches_rows(pid, rows) {
                    return Err(engine_error(
                        "the checked Mac rows do not match the running engine",
                    ));
                }
                (Budget::Fixed(rows), hold, pid)
            }
            (None, Some(plan)) => {
                if !plan
                    .copies
                    .iter()
                    .any(|copy| copy.capacity.staged_sequences > 1)
                {
                    return Err(engine_error("the variable Mac pool requires staged rows"));
                }
                let copies = plan
                    .copies
                    .iter()
                    .map(|copy| copy.capacity.clone())
                    .collect();
                (Budget::Variable(copies), Duration::ZERO, plan.pid)
            }
            _ => return Err(engine_error("conflicting Mac row layouts")),
        };
        let (residency, variable) = switching::bind(admission, idle, variable)?;
        let ledger = match (&budget, variable) {
            (Budget::Fixed(rows), None) => {
                // matches_rows proved this is the only model in the generation.
                Ledger::new(rows.pool(&admission.models()[0]))
                    .map_err(|_| engine_error("invalid Mac row capacity"))?
            }
            (Budget::Variable(_), Some(ledger)) => ledger,
            _ => return Err(engine_error("missing Mac pool binding")),
        };
        let gate = Arc::new(Self {
            budget,
            ledger,
            observer: OnceLock::new(),
            writer: Arc::new(Semaphore::new(1)),
            hold,
            control: admission.unloader().map_err(engine_error)?.control,
            pid,
            admission: admission.clone(),
        });
        Ok((residency, Some(gate)))
    }

    pub(super) fn fixed_rows(&self) -> Option<Rows> {
        match self.budget {
            Budget::Fixed(rows) => Some(rows),
            Budget::Variable(_) => None,
        }
    }

    pub(super) fn variable(&self) -> bool {
        self.fixed_rows().is_none()
    }

    pub(super) fn limit(&self, index: usize) -> usize {
        match &self.budget {
            Budget::Fixed(rows) => rows.count.into(),
            Budget::Variable(copies) => copies[index].sequences,
        }
    }

    fn index(&self, model: &str) -> Option<usize> {
        self.admission.models().iter().position(|id| id == model)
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

    pub(super) fn pool_status(&self) -> Option<quip_types::PoolStatus> {
        let (accepting, status) = self.ledger.admission_status();
        (accepting && self.admission.0.open.load(Ordering::Acquire)).then_some(status)
    }

    /// Include occupied slots, but only report a limit while the ledger
    /// accepts work and no lost stream is waiting for idle confirmation.
    pub(super) fn live_sequences(&self, model: &str) -> Option<u32> {
        let status = self
            .pool_status()
            .filter(|status| !status.waiting_for_idle)?;
        let checked = self.limit(self.index(model)?);
        Some(status.max_requests.unwrap_or(checked).min(checked) as u32)
    }

    pub(super) fn variable_child_load(
        &self,
        model: &str,
        assigned: u64,
        child: Option<(SessionId, u64)>,
    ) -> Option<(ChildLoad, Option<u16>)> {
        let (activity, limit, room) = self.ledger.mac_child_load(self.index(model)?, child);
        let limit = limit.filter(|_| self.admission.0.open.load(Ordering::Acquire));
        let waiting = assigned.saturating_sub(activity.in_flight as u64);
        let running = (activity.in_flight + activity.draining + activity.storing) as u64;
        Some((
            ChildLoad {
                fixed_row_window: None,
                current_copy_window_tokens: None,
                pool_tokens: None,
                limit_confirmed: limit.is_some(),
                chats_at_once: limit.unwrap_or(1),
                running,
                waiting,
            },
            room.filter(|_| limit.is_some() && waiting == 0),
        ))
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
        model: &str,
        requested: Option<u64>,
    ) -> Result<Row, String> {
        let copy = self.index(model).ok_or("unknown Mac model")?;
        let window = match &self.budget {
            Budget::Fixed(rows) => rows.window,
            Budget::Variable(copies) => {
                let limit = copies[copy].window;
                match requested {
                    None => limit,
                    Some(n) if n != 0 && n <= limit => n,
                    _ => return Err("the requested window exceeds the Mac pool".into()),
                }
            }
        };
        let request = Request {
            root,
            session,
            copy,
            tokens: window,
            exclusive: alone,
        };
        let report = |ahead, waiting_for: Option<quip_types::PoolWait>| {
            name_route_wait(TurnWait::Queued { ahead, waiting_for })
        };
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
            writes_cache: false,
            prepared: false,
            settled: None,
            copy,
            hold: self.hold,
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
            if self.control.inspect(self.pid).await.is_ok_and(|status| {
                status.discovered_models as usize == self.admission.aliases().len()
                    && status.is_idle()
            }) {
                return true;
            }
        }
        false
    }

    async fn store(&self, hold: Duration) {
        let _writer = self
            .writer
            .acquire()
            .await
            .expect("store writer stays open");
        tokio::time::sleep(hold).await;
    }
}

impl Row {
    fn needs_writer(&self) -> bool {
        matches!(self.state, Stream::Ended) && (self.writes_cache || self.gate.variable())
    }

    pub(super) fn release(mut self, dispatch: Dispatch) {
        match self.state {
            Stream::Unused => {}
            Stream::Ended => {
                // Retain the conservative final hold even on private
                // routes. Only a completed intermediate wait clears it.
                self.reservation.writing();
                tokio::spawn(async move {
                    self.gate.store(self.hold).await;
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
                    let wait = async {
                        match tokio::time::timeout(ORPHAN_AFTER, gate.idle()).await {
                            Ok(idle) => idle,
                            Err(_) => {
                                gate.ledger.activity();
                                drop(residency.take());
                                gate.report(PoolEventKind::Orphaned);
                                gate.idle().await
                            }
                        }
                    };
                    // A confirmed switch retired this exact orphan. Do not
                    // wait for another alias or take its writer afterward.
                    let idle = tokio::select! {
                        biased;
                        () = gate.ledger.drain_removed(drain), if gate.variable() => return,
                        idle = wait => idle,
                    };
                    if idle
                        && gate.admission.0.open.load(Ordering::Acquire)
                        && gate.ledger.drain_writing(drain)
                    {
                        gate.store(self.hold).await;
                    }
                    drop((residency, dispatch.engine));
                    gate.ledger.confirm_idle(drain);
                });
            }
        }
    }
}

fn stale() -> ModelError {
    ModelError::new(ErrorKind::Backend, "Mac row admission expired")
}

impl StoreGate {
    fn open(&self) -> bool {
        self.admission.0.open.load(Ordering::Acquire) && self.ledger.admission_status().0
    }
}

impl ResidencyGate {
    pub(super) fn send_row(&self, writes_cache: bool) -> Result<(), ModelError> {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let row = dispatch
            .as_mut()
            .and_then(|current| current.row.as_mut())
            .filter(|row| row.prepared)
            .ok_or_else(|| {
                ModelError::new(ErrorKind::Backend, "Mac row dispatch was not prepared")
            })?;
        if !row.gate.open() {
            return Err(stale());
        }
        row.prepared = false;
        row.reservation.dispatched();
        row.state = Stream::Sent;
        row.writes_cache = writes_cache;
        Ok(())
    }

    async fn adjust(&self, prompt: u64, output: u64) -> Result<(), ModelError> {
        let gate = self.stores.as_ref().ok_or_else(stale)?;
        let Budget::Variable(copies) = &gate.budget else {
            return Err(stale());
        };
        let marker = Arc::new(());
        let (tokens, pending) = {
            let mut lock = self.admission.lock().expect("residency admission mutex");
            let dispatch = lock.as_mut().ok_or_else(stale)?;
            let row = dispatch.row.as_ref().ok_or_else(stale)?;
            if !gate.open()
                || dispatch.settling.is_some()
                || row.prepared
                || row.settled.is_some()
                || matches!(row.state, Stream::Sent)
            {
                return Err(stale());
            }
            let total = prompt
                .checked_add(output)
                .filter(|n| output != 0 && *n <= row.reservation.window())
                .ok_or_else(|| {
                    ModelError::new(
                        ErrorKind::ContextOverflow,
                        "the request exceeds the checked Mac row window",
                    )
                })?;
            dispatch.settling = Some(marker.clone());
            let pending = matches!(row.state, Stream::Ended).then_some(row.hold);
            (
                MacCopy::settled_tokens(total, row.reservation.window()),
                pending,
            )
        };
        // Until this wait finishes the original lease still owns the row.
        // Dropping the future lets release run the full hold on its behalf.
        if let Some(hold) = pending {
            gate.store(hold).await;
        }
        let current = |dispatch: &&mut Dispatch| {
            gate.open()
                && dispatch
                    .settling
                    .as_ref()
                    .is_some_and(|id| Arc::ptr_eq(id, &marker))
        };
        let mut row = self
            .admission
            .lock()
            .expect("residency admission mutex")
            .as_mut()
            .filter(current)
            .and_then(|dispatch| dispatch.row.take())
            .ok_or_else(stale)?;
        if pending.is_some() {
            row.reservation.stored();
            row.state = Stream::Unused;
        }
        // No stream or pending store remains. The reservation itself
        // cleans up its queue ticket on cancellation, including after grant.
        let report = |ahead, waiting_for: Option<quip_types::PoolWait>| {
            name_route_wait(TurnWait::Queued { ahead, waiting_for })
        };
        row.reservation = row
            .reservation
            .settle_reporting(tokens, Some(&report))
            .await
            .map_err(|error| match error {
                Refusal::ContextOverflow => ModelError::new(
                    ErrorKind::ContextOverflow,
                    "the request exceeds the checked Mac row window",
                ),
                _ => stale(),
            })?;
        name_route_wait(TurnWait::Model);
        row.hold = copies[row.copy].store_time(tokens);
        row.settled = Some((prompt, output));
        let mut lock = self.admission.lock().expect("residency admission mutex");
        let dispatch = lock.as_mut().filter(current).ok_or_else(stale)?;
        dispatch.row = Some(row);
        dispatch.settling = None;
        Ok(())
    }
}

impl PoolAdmission for ResidencyGate {
    fn child_room(&self, tokens: u64) -> Option<(u16, u16)> {
        let lock = self.admission.lock().expect("residency admission mutex");
        let dispatch = lock.as_ref()?;
        let row = dispatch.row.as_ref()?;
        if dispatch.settling.is_some() || !row.gate.open() {
            return None;
        }
        let charge = match row.gate.fixed_rows() {
            Some(rows) if (1..=rows.window).contains(&tokens) => rows.window,
            Some(_) => return None,
            None => tokens,
        };
        row.reservation.child_room(charge)
    }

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

    fn settle(&self, prompt: u64, output: u64) -> Option<quip_agent::executor::PoolSettlement<'_>> {
        let gate = self.stores.as_ref()?;
        if gate.variable() {
            return Some(Box::pin(self.adjust(prompt, output)));
        }
        // Fixed rows keep their full charge. Only a cache-producing
        // predecessor needs a hold before another chunk can be prepared.
        let mut lock = self.admission.lock().expect("residency admission mutex");
        let dispatch = lock.as_mut()?;
        let row = dispatch.row.as_ref()?;
        if !row.needs_writer() {
            return None;
        }
        if dispatch.settling.is_some() || !gate.open() {
            return Some(Box::pin(async { Err(stale()) }));
        }
        let marker = Arc::new(());
        dispatch.settling = Some(marker.clone());
        Some(Box::pin(async move {
            // Until acknowledgement, dropping the lease still owes the
            // full final store, including cancellation during the sleep.
            gate.store(gate.hold).await;
            let mut lock = self.admission.lock().expect("residency admission mutex");
            let dispatch = lock.as_mut().ok_or_else(stale)?;
            if !gate.open()
                || !dispatch
                    .settling
                    .as_ref()
                    .is_some_and(|id| Arc::ptr_eq(id, &marker))
            {
                return Err(stale());
            }
            let row = dispatch.row.as_mut().ok_or_else(stale)?;
            row.reservation.stored();
            row.state = Stream::Unused;
            row.settled = Some((prompt, output));
            dispatch.settling = None;
            Ok(())
        }))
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
        if !row.gate.open() || row.needs_writer() {
            return Err(stale());
        }
        let size = (prompt, output);
        if row.gate.variable() {
            if row.settled.take() != Some(size) {
                return Err(stale());
            }
        } else if row.settled.is_some_and(|settled| settled != size) {
            return Err(stale());
        }
        row.settled = None;
        if output == 0 || prompt.saturating_add(output) > row.reservation.window() {
            return Err(ModelError::new(
                ErrorKind::ContextOverflow,
                "the request exceeds the checked Mac row window",
            ));
        }
        row.prepared = true;
        Ok(())
    }

    fn dispatched(&self) -> Result<(), ModelError> {
        self.send_row(true)
    }

    fn end(&self, error: Option<&mut ModelError>) {
        let mut dispatch = self.admission.lock().expect("residency admission mutex");
        let Some(row) = dispatch.as_mut().and_then(|dispatch| dispatch.row.as_mut()) else {
            return;
        };
        // An encoding refusal starts no stream. Preserve any earlier
        // hold that was not already acknowledged during settlement.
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

#[cfg(test)]
mod tests;
