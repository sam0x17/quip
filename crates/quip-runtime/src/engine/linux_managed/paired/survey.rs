//! Collect first observations in isolation. A result has no authority to
//! run chats. Fitting, resource limits and simultaneous qualification are
//! separate from collecting these individual samples.
mod samples;
use super::*;
use crate::capacity::{ProbeDeviceMemory, probe::Answer};
use llama::{GroupLease, Instrument, RouterKind};
use quip_tools::native::Cancellation;
use std::time::{Duration, Instant};
use tokio::task::spawn_blocking;

pub(in crate::engine) struct Observations {
    pub fixture: bool,
    pub resources: Option<samples::Resources>,
    pub profile: CapacityProfile,
    pub layout: CapacityPlan,
    pub keys: [String; 2],
    pub free_before_bytes: [u64; 2],
    pub loaded: [ProbeDeviceMemory; 2],
    pub single: [Answer; 2],
    // Overlapping text delivery is necessary but cannot by itself
    // certify simultaneous GPU decode.
    pub together: [Interval; 2],
    pub final_reading: [ProbeDeviceMemory; 2],
}

// All times use one batch clock. Only the durations inside Answer
// are relative to the collector's own start (sent).
pub(in crate::engine) struct Interval {
    pub begin: Duration,
    pub sent: Duration,
    pub first_text: Duration,
    pub last_text: Duration,
    pub end: Duration,
    pub answer: Answer,
}

impl Interval {
    fn valid_text(&self) -> bool {
        let Some(token) = self
            .answer
            .first_token
            .and_then(|t| self.sent.checked_add(t))
        else {
            return false;
        };
        self.begin <= self.sent
            && token <= self.first_text
            && self.first_text < self.last_text
            && self
                .sent
                .checked_add(self.answer.elapsed)
                .is_some_and(|done| self.last_text <= done && done <= self.end)
    }

    pub(in crate::engine) fn text_overlaps(&self, peer: &Self) -> bool {
        self.valid_text()
            && peer.valid_text()
            && self.first_text.max(peer.first_text) < self.last_text.min(peer.last_text)
    }
}

async fn timed(
    member: &mut Instrument,
    start: Instant,
    kind: &RouterKind,
) -> RuntimeResult<Interval> {
    let begin = start.elapsed();
    let mut text = None;
    let answer = member
        .ask_observed(|sent| {
            // One clock read per nonempty text event. A single event
            // has zero width even if the stream stays open afterwards.
            let at = start.elapsed();
            let (_, _, last) = text.get_or_insert_with(|| {
                if let RouterKind::SurveyFixture {
                    first_text: Some(seen),
                    ..
                } = kind
                {
                    seen.add_permits(1);
                }
                (sent.duration_since(start), at, at)
            });
            *last = at;
        })
        .await?;
    let (sent, first_text, last_text) =
        text.ok_or_else(|| state_error("Missing calibration reply text."))?;
    Ok(Interval {
        begin,
        sent,
        first_text,
        last_text,
        end: start.elapsed(),
        answer,
    })
}

struct Survey {
    study: Study,
    settings_key: crate::settings::filesystem::FileKey,
    lease: GroupLease,
    reads: Arc<tokio::sync::RwLock<()>>,
    kind: RouterKind,
    stop: Cancellation,
}

// Dropping the request revokes the survey but never aborts its owner.
struct Cancel(Option<Cancellation>);

impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some(stop) = &self.0 {
            stop.cancel();
        }
    }
}

impl Study {
    pub(in crate::engine) async fn survey(
        self,
        kind: RouterKind,
        stop: Cancellation,
    ) -> RuntimeResult<Observations> {
        let directory = self.plan.state_dir.join("managed-llama");
        Directory::create(&directory).map_err(state_error)?;
        let lease = GroupLease::acquire(&directory).await.map_err(state_error)?;
        let mut cancel = Cancel(Some(stop.clone()));
        let owner = Arc::new(Survey {
            // Pin the file before cold() validates its contents and revision.
            settings_key: self
                .store
                .file_key()
                .ok_or_else(|| state_error("Missing calibration settings."))?,
            study: self,
            lease,
            reads: Arc::default(),
            kind,
            stop,
        });
        let result = tokio::spawn(async move {
            let mut engines = Vec::new();
            let result = owner.run(&mut engines).await;
            // Handles of both successful and partially started workers
            // stay with this owner until their process groups have exited.
            match engines.as_mut_slice() {
                [] => {}
                [one] => one.retire_probe().await,
                [one, two] => {
                    tokio::join!(one.retire_probe(), two.retire_probe());
                }
                _ => unreachable!("at most two survey members"),
            }
            if let RouterKind::SurveyRead { retired, .. } = &owner.kind {
                retired.notify_one();
            }
            // A cancelled review or loader may still be reading the driver.
            // Let retirement proceed, but never report completion or give
            // up the leases while any of those reads are still running.
            drop(owner.reads.write().await);
            let observations = result?;
            owner.check([]).await?;
            Ok(observations)
        })
        .await
        .map_err(state_error)?;
        cancel.0 = None;
        result
    }
}

impl Survey {
    // Counts and completions can encode a large prompt after the last
    // inventory review. Recheck the file identity at the provider's
    // synchronous send guard and in the loader's approval checks.
    fn approved(&self) -> bool {
        !self.stop.is_cancelled() && self.study.store.file_key() == Some(self.settings_key)
    }

    fn current(&self) -> RuntimeResult<()> {
        self.lease
            .check(&self.study.plan.state_dir.join("managed-llama"))
            .map_err(state_error)?;
        if !self.approved() {
            return Err(state_error("Calibration cancelled."));
        }
        Ok(())
    }

    fn uuid(&self, index: usize) -> &str {
        &self.study.layout.copies[index].devices.as_ref().unwrap()[0]
    }

    // Recheck the reviewed installation off the runtime thread. The
    // only permitted compute processes belong to these exact workers.
    async fn check<const N: usize>(self: &Arc<Self>, pids: [u32; N]) -> RuntimeResult<()> {
        let read = self.reads.clone().read_owned().await;
        let active = (read, self.clone());
        spawn_blocking(move || {
            let (_read, owner) = active;
            owner.current()?;
            owner.study.reviewed()?;
            let mut seen = [false; N];
            for app in owner.study.plan.inventory.compute_apps()? {
                let Some(index) = pids.iter().position(|pid| *pid == app.pid) else {
                    return Err(state_error("An unrelated process is using a reviewed GPU."));
                };
                if seen[index] || !owner.uuid(index).eq_ignore_ascii_case(&app.gpu_uuid) {
                    return Err(state_error("Worker placement is ambiguous."));
                }
                seen[index] = true;
            }
            // The CPU fixture workers have no driver process rows.
            if matches!(owner.kind, RouterKind::Installed) && seen.contains(&false) {
                return Err(state_error("Missing GPU worker attribution."));
            }
            // The driver query can block past the settings check in
            // reviewed(). Do not send using a superseded allocation.
            owner
                .study
                .plan
                .check_settings(&owner.study.store, &owner.study.stamp)?;
            owner.current()
        })
        .await
        .map_err(state_error)?
    }

    async fn start<const N: usize>(
        self: &Arc<Self>,
        pids: [u32; N],
        engines: &mut Vec<LlamaEngine>,
    ) -> RuntimeResult<(Instrument, u64)> {
        let index = N;
        let owner = self.clone();
        let (config, available) = spawn_blocking(move || -> RuntimeResult<_> {
            let (inventory, _) = owner.study.reviewed()?;
            let free = owner.study.plan.inventory.free_memory()?;
            let (config, bytes) = owner.study.member(&inventory, index, &free)?;
            Directory::create(&config.working_directory).map_err(state_error)?;
            owner.current()?;
            Ok((config, bytes))
        })
        .await
        .map_err(state_error)??;
        self.check(pids).await?;
        let id = self.uuid(index);
        // Never race launch against cancellation. A late failure may
        // still carry a live router.
        match self.lease.launch_member(config, id, &self.kind).await {
            Ok(engine) => engines.push(engine),
            Err(failure) => {
                let error = state_error(format!("{failure:?}"));
                failure.retain_probe(engines);
                return Err(error);
            }
        }
        self.check(pids).await?;
        let engine = engines.last().unwrap();
        let owner = Arc::downgrade(self);
        let approved = Arc::new(move || owner.upgrade().is_some_and(|s| s.approved()));
        let instrument = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(state_error("Calibration cancelled.")),
            slot = Instrument::attach(
                engine, approved, self.reads.clone(), MODEL, self.study.output,
                &self.study.keys[index], id,
            ) => slot?,
        };
        Ok((instrument, available))
    }

    async fn memory(
        &self,
        first: &mut Instrument,
        second: &mut Instrument,
    ) -> RuntimeResult<[ProbeDeviceMemory; 2]> {
        let rows = [first.memory().await?, second.memory().await?];
        if matches!(self.kind, RouterKind::Installed)
            && rows
                .iter()
                .any(|row| row.worker_mib.unwrap_or_default() == 0 || row.compute.is_none())
        {
            return Err(state_error("Missing GPU memory attribution."));
        }
        Ok(rows)
    }

    async fn run(self: &Arc<Self>, engines: &mut Vec<LlamaEngine>) -> RuntimeResult<Observations> {
        let owner = self.clone();
        let baseline = spawn_blocking(move || {
            owner.current()?;
            let cold = owner.study.cold()?;
            matches!(owner.kind, RouterKind::Installed)
                .then(|| samples::Baseline::cold(&owner.study, &cold.inventory))
                .transpose()
        })
        .await
        .map_err(state_error)??;
        let (first, a) = self.start([], engines).await?;
        let (second, b) = self.start([first.pid()], engines).await?;
        let pids = [first.pid(), second.pid()];
        for member in [&first, &second] {
            let owner = Arc::downgrade(self);
            member.bind_review(move || {
                let weak = owner.clone();
                async move {
                    let Some(owner) = weak.upgrade() else {
                        return false;
                    };
                    if owner.check(pids).await.is_err() {
                        return false;
                    }
                    if let RouterKind::AfterReview(change) = &owner.kind {
                        change();
                    }
                    true
                }
            })?;
        }
        self.check(pids).await?;
        // Launch has returned both handles to the owner. Interrupting only
        // the measurements drops their dispatch leases before retirement.
        let [one, two] = engines.as_mut_slice() else {
            return Err(state_error("Missing calibration routers."));
        };
        let left = first.exit_signal()?;
        let right = second.exit_signal()?;
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(state_error("Calibration cancelled.")),
            _ = one.wait_for_exit() => Err(state_error("A calibration router exited.")),
            _ = two.wait_for_exit() => Err(state_error("A calibration router exited.")),
            _ = left.wait() => Err(state_error("A calibration worker exited or its monitor failed.")),
            _ = right.wait() => Err(state_error("A calibration worker exited or its monitor failed.")),
            result = self.monitored(baseline, pids, self.measure(first,second,a,b,pids)) => result,
        }
    }
    async fn measure(
        self: &Arc<Self>,
        mut first: Instrument,
        mut second: Instrument,
        a: u64,
        b: u64,
        pids: [u32; 2],
    ) -> RuntimeResult<(Instant, Observations)> {
        let loaded = self.memory(&mut first, &mut second).await?;
        self.check(pids).await?;
        first.size(0).await?;
        self.check(pids).await?;
        let left = first.ask().await?;
        self.check(pids).await?;
        second.size(1).await?;
        self.check(pids).await?;
        let single = [left, second.ask().await?];
        self.check(pids).await?;
        first.size(2).await?;
        self.check(pids).await?;
        second.size(3).await?;
        self.check(pids).await?;
        let start = Instant::now();
        let (left, right) = tokio::try_join!(
            timed(&mut first, start, &self.kind),
            timed(&mut second, start, &self.kind)
        )?;
        let final_reading = self.memory(&mut first, &mut second).await?;
        self.check(pids).await?;
        if !left.text_overlaps(&right) {
            return Err(state_error("No overlap in the observed calibration text."));
        }
        let together = [left, right];
        Ok((
            start,
            Observations {
                resources: None,
                fixture: !matches!(self.kind, RouterKind::Installed),
                profile: self.study.profile.clone(),
                layout: self.study.layout.clone(),
                keys: self.study.keys.clone(),
                free_before_bytes: [a, b],
                loaded,
                single,
                together,
                final_reading,
            },
        ))
    }
}
