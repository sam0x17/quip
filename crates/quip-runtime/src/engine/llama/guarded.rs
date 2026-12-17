//! A checked worker cannot substitute a listener or a second device.
//! Only the CPU fixture substitutes an executable and two driver queries.
use super::*;

pub(in crate::engine) enum RouterKind {
    Installed,
    Fixture,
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
        devices.read = Arc::new(move |_| {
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
        if let RouterKind::FailAfterStart(pids) = kind {
            pids.lock().unwrap().push(engine.pid());
            return Err(LaunchFailure::started(LlamaError::GpuUnavailable, engine));
        }
        if let Err(error) = fixture_files(&work) {
            return Err(LaunchFailure::started(error.into(), engine));
        }
        Ok(engine)
    }
}

fn fixture_files(work: &Path) -> io::Result<()> {
    use crate::capacity::elastic::ROOT_WINDOW;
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
