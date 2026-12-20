//! A checked worker cannot substitute a listener or a second device.
//! Only the CPU fixture substitutes an executable and two driver queries.
use super::*;

pub(in crate::engine) enum RouterKind {
    Installed,
    Fixture,
    AfterReview(Arc<dyn Fn() + Send + Sync>),
    SurveyRead {
        on_read: Arc<dyn Fn() + Send + Sync>,
        retired: Arc<tokio::sync::Notify>,
    },
    StallCount,
    StallSlot,
    FailSecond {
        routers: Arc<std::sync::Mutex<Vec<u32>>>,
        delayed: usize,
        child: u32,
    },
    SurveyFixture {
        pause_at: Option<usize>,
        first_text: Option<Arc<tokio::sync::Semaphore>>,
    },
    FailAfterStart(Arc<std::sync::Mutex<Vec<u32>>>),
}

impl GroupLease {
    pub(in crate::engine) async fn launch_member(
        &self,
        mut config: LlamaConfig,
        id: &str,
        kind: &RouterKind,
    ) -> Result<LlamaEngine, LaunchFailure> {
        let mut devices = GpuSet::launched_on(config.gpu_reading.as_deref())?;
        if !matches!(devices.gpus.as_slice(),[gpu] if gpu.uuid == id && gpu.qualified) {
            return Err(LlamaError::GpuUnavailable.into());
        }
        if matches!(kind, RouterKind::Installed) {
            return self.launch(config, devices).await;
        }

        let runtime = tests::private_temp();
        config.library_directory = runtime.path().to_owned();
        config.executable = runtime.path().join("llama-server");
        tests::linux::write_fixture_router(&config);
        let work = config.working_directory.clone();
        let reading = config
            .gpu_reading
            .as_deref()
            .ok_or(LlamaError::GpuUnavailable)?;
        let uuid = id.to_owned();
        let index = reading.selection.launched()[0]
            .details
            .as_ref()
            .and_then(|d| d.index);
        devices.list = tests::listing(
            &reading
                .devices
                .iter()
                .map(|d| d.uuid.as_str())
                .collect::<Vec<_>>(),
        );
        let on_read = match kind {
            RouterKind::SurveyRead { on_read, .. } => Some(on_read.clone()),
            _ => None,
        };
        devices.read = Arc::new(move |_| {
            if let Some(on_read) = &on_read {
                on_read();
            }
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                devices: vec![gpu::DeviceState {
                    uuid: uuid.clone(),
                    index,
                    free_mib: 24_000,
                    total_mib: Some(24_564),
                    ..Default::default()
                }],
            })
        });
        let engine = self.launch(config, devices).await?;
        // Even an error after starting must go back through the owner.
        if let RouterKind::FailSecond {
            routers,
            delayed,
            child,
        } = kind
        {
            let mut recorded = routers.lock().unwrap();
            if recorded.len() == *delayed {
                engine
                    .gate
                    .slots
                    .discovery()
                    .unwrap()
                    .remember(placement::Worker::observed_child(*child));
            }
            recorded.push(engine.pid());
            if recorded.len() == 2 {
                return Err(LaunchFailure::started(LlamaError::GpuUnavailable, engine));
            }
        }
        if let RouterKind::FailAfterStart(pids) = kind {
            pids.lock().unwrap().push(engine.pid());
            return Err(LaunchFailure::started(LlamaError::GpuUnavailable, engine));
        }
        if let Err(error) = fixture_files(&work, kind, id) {
            return Err(LaunchFailure::started(error.into(), engine));
        }
        Ok(engine)
    }
}

fn fixture_files(work: &Path, kind: &RouterKind, card: &str) -> io::Result<()> {
    use crate::capacity::elastic::ROOT_WINDOW;
    if matches!(kind, RouterKind::StallCount) {
        fs::write(work.join("stall-count"), [])?;
    }
    if matches!(kind, RouterKind::StallSlot) {
        fs::write(work.join("stall-slot"), [])?;
        fs::write(work.join("recall-count"), [])?;
    }
    if matches!(
        kind,
        RouterKind::SurveyRead { .. } | RouterKind::AfterReview(_)
    ) {
        fs::write(work.join("recall-count"), [])?;
    }
    if let RouterKind::SurveyFixture { pause_at, .. } = kind {
        fs::write(work.join("recall-count"), [])?;
        if let Some(index) = pause_at {
            fs::write(work.join("card"), card)?;
            fs::write(work.join("pause-at"), index.to_string())?;
        }
    }
    let mut memory = fake_router::full_offload_memory();
    memory["n_ctx"] = serde_json::json!(ROOT_WINDOW);
    memory["devices"][0]["context"] = serde_json::json!(3_421_601_792_u64);
    fs::write(work.join("memory"), memory.to_string())?;
    fs::write(work.join("fixed-slot"), ROOT_WINDOW.to_string())?;
    fs::write(
        work.join("metrics"),
        "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
    )
}
