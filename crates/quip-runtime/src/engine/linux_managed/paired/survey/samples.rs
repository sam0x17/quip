//! Two independent CUDA0 views must be checked against the physical
//! cards and their process owners throughout the simultaneous load.
use super::*;
use crate::capacity::{
    host::gpu::{GpuComputeApp, GpuUsage},
    plan::GPU_RESERVE_BYTES,
};
use tokio::sync::oneshot;

#[derive(Clone)]
struct Device {
    uuid: String,
    total: u64,
    limit: u64,
}

pub(super) struct Baseline {
    devices: [Device; 2],
    ram_kib: u64,
}

struct Sample {
    begin: Instant,
    end: Instant,
    ram_kib: u64,
    worker_mib: [u64; 2],
    free_mib: [u64; 2],
    busy: bool,
}

/// Sampled extrema, in profile order. The driver reports utilization
/// for a recent period, not an exact start or end time for a kernel.
#[derive(Debug, Eq, PartialEq)]
pub(in crate::engine) struct Resources {
    pub initial_ram_kib: u64,
    pub minimum_ram_kib: u64,
    pub peak_worker_mib: [u64; 2],
    pub minimum_free_mib: [u64; 2],
    pub samples: usize,
    pub busy_during_text: usize,
}

fn available(kib: Option<u64>) -> RuntimeResult<u64> {
    kib.filter(|&kib| kib >= llama::MINIMUM_POOL_RAM_KIB)
        .ok_or_else(|| state_error("Missing or insufficient host memory for both workers."))
}

impl Baseline {
    pub(super) fn cold(study: &Study, inventory: &DetectedGpus) -> RuntimeResult<Self> {
        let device = |index| -> RuntimeResult<Device> {
            let card = study.cards.member(inventory, index).map_err(state_error)?;
            let gpu = &card.selection.launched()[0].device;
            let total = gpu
                .memory_total_mib
                .ok_or_else(|| state_error("Missing GPU size."))?;
            let limit = card
                .choice
                .limit_mib(&gpu.uuid, Some(total))
                .unwrap_or(total);
            Ok(Device {
                uuid: gpu.uuid.clone(),
                total,
                limit,
            })
        };
        Ok(Self {
            devices: [device(0)?, device(1)?],
            ram_kib: available(study.plan.inventory.available_ram_kib())?,
        })
    }

    fn workers(&self, pids: [u32; 2], apps: &[GpuComputeApp]) -> RuntimeResult<[u64; 2]> {
        if apps.len() != 2 || pids.contains(&0) || pids[0] == pids[1] {
            return Err(state_error("Expected two distinct calibration workers."));
        }
        let mut used = [0; 2];
        for i in 0..2 {
            let device = &self.devices[i];
            used[i] = apps
                .iter()
                .find(|app| app.pid == pids[i] && app.gpu_uuid.eq_ignore_ascii_case(&device.uuid))
                .and_then(|app| app.used_mib)
                .filter(|&mib| mib > 0 && mib <= device.limit)
                .ok_or_else(|| state_error("Unattributed or over-budget calibration worker."))?;
        }
        Ok(used)
    }

    fn read(&self, inventory: &dyn GpuInventory, pids: [u32; 2]) -> RuntimeResult<Sample> {
        let begin = Instant::now();
        // Bracket the utilization query. Never credit another process
        // for the reviewed worker's usage, including during replacement.
        let before = self.workers(pids, &inventory.compute_apps()?)?;
        let devices = inventory.usage()?;
        let ram_kib = available(inventory.available_ram_kib())?;
        let after = self.workers(pids, &inventory.compute_apps()?)?;
        let mut sample = Sample {
            begin,
            end: Instant::now(),
            ram_kib,
            worker_mib: std::array::from_fn(|i| before[i].max(after[i])),
            free_mib: [0; 2],
            busy: true,
        };
        if devices.len() != 2 {
            return Err(state_error("Incomplete GPU usage sample."));
        }
        for (i, gpu) in self.devices.iter().enumerate() {
            let Some(GpuUsage {
                free_mib: Some(free),
                utilization_percent: Some(percent),
                ..
            }) = devices
                .iter()
                .find(|row| row.uuid.eq_ignore_ascii_case(&gpu.uuid))
            else {
                return Err(state_error("Missing calibration GPU readings."));
            };
            if *percent > 100
                || !(GPU_RESERVE_BYTES / MIB..=gpu.total).contains(free)
                || before[i].min(after[i]) > gpu.total - free
            {
                return Err(state_error("Invalid GPU usage or insufficient free VRAM."));
            }
            sample.free_mib[i] = *free;
            sample.busy &= *percent > 0;
        }
        Ok(sample)
    }

    fn summarize(
        &self,
        samples: &[Sample],
        start: Instant,
        replies: &[Interval; 2],
    ) -> RuntimeResult<Resources> {
        let [left, right] = replies;
        self.summarize_interval(
            samples,
            start,
            left.first_text.max(right.first_text),
            left.last_text.min(right.last_text),
        )
    }

    fn summarize_interval(
        &self,
        samples: &[Sample],
        start: Instant,
        first: Duration,
        last: Duration,
    ) -> RuntimeResult<Resources> {
        let mut summary = Resources {
            initial_ram_kib: self.ram_kib,
            minimum_ram_kib: self.ram_kib,
            peak_worker_mib: [0; 2],
            minimum_free_mib: [u64::MAX; 2],
            samples: samples.len(),
            busy_during_text: 0,
        };
        for row in samples {
            summary.minimum_ram_kib = summary.minimum_ram_kib.min(row.ram_kib);
            for i in 0..2 {
                summary.peak_worker_mib[i] = summary.peak_worker_mib[i].max(row.worker_mib[i]);
                summary.minimum_free_mib[i] = summary.minimum_free_mib[i].min(row.free_mib[i]);
            }
            // Prefill and an open connection after the last text are
            // not evidence of sustained work during the shared reply.
            if row.busy
                && row
                    .begin
                    .checked_duration_since(start)
                    .is_some_and(|d| d >= first)
                && row.end.duration_since(start) <= last
            {
                summary.busy_during_text += 1;
            }
        }
        if summary.busy_during_text < 2 {
            return Err(state_error(
                "Missing repeated activity on both GPUs during the shared reply.",
            ));
        }
        Ok(summary)
    }
}

// The blocking operation outlives its caller on cancellation. Hold the
// survey read lease inside that operation until the driver has returned.
async fn collect(
    reads: Arc<tokio::sync::RwLock<()>>,
    mut done: oneshot::Receiver<()>,
    sample: impl Fn() -> RuntimeResult<Sample> + Clone + Send + 'static,
) -> RuntimeResult<Vec<Sample>> {
    let mut rows = Vec::new();
    loop {
        let sample = sample.clone();
        let read = reads.clone().read_owned().await;
        let row = spawn_blocking(move || {
            let _read = read;
            sample()
        })
        .await
        .map_err(state_error)??;
        rows.push(row);
        tokio::select! {
            biased;
            _ = &mut done => return Ok(rows),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

impl Survey {
    pub(super) async fn monitored(
        self: &Arc<Self>,
        baseline: Option<Baseline>,
        pids: [u32; 2],
        measure: impl Future<Output = RuntimeResult<(Instant, Observations)>>,
    ) -> RuntimeResult<Observations> {
        let Some(baseline) = baseline else {
            return measure.await.map(|(_, result)| result);
        };
        let baseline = Arc::new(baseline);
        let (end, done) = oneshot::channel();
        let replies = async {
            let result = measure.await?;
            let _ = end.send(());
            Ok::<_, crate::RuntimeError>(result)
        };
        let owner = self.clone();
        let limits = baseline.clone();
        let samples = collect(self.reads.clone(), done, move || {
            owner.current()?;
            let sample = limits.read(owner.study.plan.inventory.as_ref(), pids)?;
            owner.current()?;
            Ok(sample)
        });
        let ((start, mut result), samples) = tokio::try_join!(replies, samples)?;
        result.resources = Some(baseline.summarize(&samples, start, &result.together)?);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::host::gpu::{
        GpuFreeMemory,
        tests::{FIRST, FakeGpus, SECOND, THIRD},
    };

    const WORKERS: [u32; 2] = [123, 456];

    fn fixture() -> (Baseline, FakeGpus) {
        let devices = [SECOND, FIRST].map(|uuid| Device {
            uuid: uuid.into(),
            total: 24564,
            limit: 22000,
        });
        let fake = FakeGpus {
            free: [(FIRST, 1500), (SECOND, 2100)]
                .map(|(id, mib)| GpuFreeMemory {
                    uuid: id.into(),
                    free_mib: Some(mib),
                })
                .into(),
            utilization_percent: Some(70),
            apps: [(FIRST, 456, 21999), (SECOND, 123, 21000)]
                .map(|(id, pid, used)| GpuComputeApp {
                    gpu_uuid: id.into(),
                    pid,
                    used_mib: Some(used),
                })
                .into(),
            ..Default::default()
        };
        (
            Baseline {
                devices,
                ram_kib: 90 * 1024 * 1024,
            },
            fake,
        )
    }

    #[test]
    fn samples_match_process_and_device_in_profile_order() {
        let (limits, mut gpu) = fixture();
        let row = limits.read(&gpu, WORKERS).unwrap();
        assert_eq!(row.worker_mib, [21000, 21999]);
        assert_eq!(row.free_mib, [2100, 1500]);
        assert!(row.busy);
        gpu.free.reverse();
        gpu.apps.reverse();
        gpu.utilization_percent = Some(0);
        let row = limits.read(&gpu, WORKERS).unwrap();
        assert_eq!(row.worker_mib, [21000, 21999]);
        assert!(!row.busy);
        assert!(limits.read(&gpu, [123, 123]).is_err());
        assert!(limits.read(&gpu, [456, 123]).is_err());
        gpu.apps[1].used_mib = Some(22000);
        gpu.free[1].free_mib = Some(GPU_RESERVE_BYTES / MIB);
        assert!(limits.read(&gpu, WORKERS).is_ok());
    }

    #[test]
    fn ambiguous_processes_or_unverified_memory_invalidate_the_sample() {
        for fault in 0..14 {
            let (limits, mut gpu) = fixture();
            match fault {
                0 => gpu.apps[0].gpu_uuid = THIRD.into(),
                1 => gpu.apps[0].pid += 1,
                2 => gpu.apps[0].used_mib = Some(22001),
                3 => gpu.apps[0].used_mib = None,
                4 => gpu.apps[0].used_mib = Some(0),
                5 => gpu.apps.push(gpu.apps[1].clone()),
                6 => gpu.free[1].free_mib = Some(GPU_RESERVE_BYTES / MIB - 1),
                7 => gpu.free[1].free_mib = Some(24565),
                8 => gpu.free[1].free_mib = None,
                9 => gpu.free[1] = gpu.free[0].clone(),
                10 => gpu.free.clear(),
                11 => gpu.utilization_percent = None,
                12 => gpu.utilization_percent = Some(101),
                _ => gpu.free[0].free_mib = Some(23000),
            }
            assert!(limits.read(&gpu, WORKERS).is_err(), "fault {fault}");
        }
        let ram = llama::MINIMUM_POOL_RAM_KIB;
        assert!(available(None).is_err());
        assert!(available(Some(ram - 1)).is_err());
        assert_eq!(available(Some(ram)).unwrap(), ram);
    }

    #[test]
    fn resource_extrema_include_solo_work_but_only_shared_text_counts_for_activity() {
        let (limits, gpu) = fixture();
        let start = Instant::now() + Duration::from_secs(1);
        let sec = Duration::from_secs;
        let mut samples: Vec<_> = (0..7)
            .map(|i| {
                let mut row = limits.read(&gpu, WORKERS).unwrap();
                row.begin = start - sec(1) + sec(i);
                row.end = row.begin + sec(1);
                row
            })
            .collect();
        samples[0].ram_kib = 40 * 1024 * 1024;
        samples[0].worker_mib[1] = 22000;
        samples[2].busy = false;
        samples[6].free_mib[0] = 1200;
        let check = |last| limits.summarize_interval(&samples, start, sec(1), last);
        // [1,2] is idle. Only [2,3] and [3,4] are fully inside the
        // overlap and have both cards busy.
        assert!(check(sec(4) - Duration::from_nanos(1)).is_err());
        let result = check(sec(4)).unwrap();
        assert_eq!(result.busy_during_text, 2);
        assert_eq!(result.samples, 7);
        assert_eq!(result.minimum_ram_kib, 40 * 1024 * 1024);
        assert_eq!(result.initial_ram_kib, 90 * 1024 * 1024);
        assert_eq!(result.peak_worker_mib, [21000, 22000]);
        assert_eq!(result.minimum_free_mib, [1200, 1500]);
    }

    #[tokio::test]
    async fn dropping_a_sample_keeps_the_read_lease_until_the_driver_returns() {
        use tokio::time::timeout;
        let reads = Arc::new(tokio::sync::RwLock::new(()));
        let (_end, done) = oneshot::channel();
        let (entered, seen) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let pause = Arc::new(Mutex::new(Some((entered, release))));
        let mut pending = Box::pin(collect(reads.clone(), done, move || {
            let (entered, release) = pause.lock().unwrap().take().unwrap();
            let _ = entered.send(());
            let _ = release.blocking_recv();
            Err(state_error("simulated late driver failure"))
        }));
        let limit = Duration::from_secs(5);
        tokio::select! {
            _ = &mut pending => panic!("sampler returned before the driver"),
            result = timeout(limit, seen) => result.unwrap().unwrap(),
        }
        drop(pending);
        assert!(reads.try_write().is_err());
        resume.send(()).unwrap();
        drop(timeout(limit, reads.write()).await.unwrap());
    }
}
