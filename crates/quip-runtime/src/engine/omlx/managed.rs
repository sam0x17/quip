use super::{
    OMLX_VERSION, OmlxAdmission, OmlxConfig, OmlxEngine, OmlxError, check_python,
    config::{check_capacity, maximum_instances_for_memory},
    verified_model_path,
};
use crate::{
    ExecutionConfig, Result as RuntimeResult, RuntimeError, RuntimePaths,
    execution::BackendModels,
    settings::{ManagedOmlxSettings, Settings, SettingsError, SettingsResult},
};
use fs2::FileExt;
use quip_agent::executor::InferenceGate;
use quip_models::{
    EndpointConfig, OpenAiProvider, ProviderProfile, StreamLimits, catalog::CatalogEntry,
};
use quip_types::{CommandId, SessionId};
use rustix::fs::{Mode, OFlags};
use std::{
    fs::{DirBuilder, File},
    io,
    net::{Ipv4Addr, TcpListener},
    num::NonZeroU16,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::Semaphore;

/// Validated before registration and activated under the daemon's state lock.
pub struct ManagedOmlxPlan {
    settings: Settings,
    managed: ManagedOmlxSettings,
    catalog: &'static CatalogEntry,
    config_dir: PathBuf,
    exec_helper: PathBuf,
    weights: PathBuf,
    host_memory_bytes: u64,
}

impl ManagedOmlxPlan {
    pub(crate) fn new(
        settings: &Settings,
        managed: &ManagedOmlxSettings,
        config_dir: &Path,
        exec_helper: PathBuf,
    ) -> SettingsResult<Self> {
        let memory = host_memory()?;
        check_capacity(managed.instances, memory)?;
        check_python(&managed.python)?;
        if !exec_helper.is_absolute() || !exec_helper.is_file() {
            return Err(SettingsError::Invalid(
                "execution helper must be an existing absolute file",
            ));
        }
        let catalog = quip_models::catalog::catalog_entry(&managed.model)
            .ok_or(SettingsError::Invalid("unknown managed oMLX model"))?;
        let config_dir = config_dir.canonicalize()?;
        let weights = settings
            .model_storage
            .destination(&config_dir, catalog.id)?;
        verified_model_path(&config_dir, catalog.id, &weights)?;
        Ok(Self {
            settings: settings.clone(),
            managed: managed.clone(),
            catalog,
            config_dir,
            exec_helper,
            weights,
            host_memory_bytes: memory,
        })
    }

    pub(crate) async fn start(
        &self,
        paths: &RuntimePaths,
    ) -> RuntimeResult<(ExecutionConfig, OmlxEngine)> {
        if paths.config != self.config_dir {
            return Err(RuntimeError::State(
                "managed oMLX preflight belongs to another config directory".into(),
            ));
        }
        let weights = verified_model_path(&self.config_dir, self.catalog.id, &self.weights)
            .map_err(engine_error)?;
        let root = paths.state.join("managed-omlx");
        owned_directory(&root).map_err(engine_error)?;
        let process_lease = engine_lease(&root).map_err(engine_error)?;
        let cache = root.join(format!(
            "cache-{OMLX_VERSION}-{}-{}",
            self.catalog.id, self.catalog.mac_artifact.revision,
        ));
        owned_directory(&cache).map_err(engine_error)?;

        // Old generation logs and configuration stay under state. Cache data is
        // kept by model revision and the single engine lease excludes overlap.
        let mut attempts = 0;
        let engine = loop {
            attempts += 1;
            let port = match self.managed.port {
                Some(port) => port,
                None => available_port().map_err(engine_error)?,
            };
            let config = OmlxConfig {
                model_id: self.managed.model.clone(),
                weights: weights.clone(),
                port,
                instances: self.managed.instances,
                idle_timeout_seconds: self.managed.idle_timeout_seconds,
            };
            let generation = root.join(format!("generation-{}", CommandId::new()));
            let prepared = config
                .stage_with_cache(
                    &generation,
                    self.host_memory_bytes,
                    Some(&cache),
                    self.managed.qwen4_ple_ssd_offload,
                )
                .map_err(engine_error)?;
            match prepared
                .launch_with_lease(&self.managed.python, Some(process_lease.try_clone()?))
                .await
            {
                Ok(engine) => break engine,
                Err(OmlxError::AddressInUse) if self.managed.port.is_none() && attempts < 5 => {}
                Err(error) => return Err(engine_error(error)),
            }
        };
        // The child retains the inherited lease independently of this function.
        drop(process_lease);
        let admission = engine.admission();
        let first = admission.try_acquire(0).map_err(engine_error)?;
        let mut execution = self.execution(first.endpoint_config().map_err(engine_error)?)?;
        execution.managed_inference = Some(ManagedInference::new(
            admission.clone(),
            execution.provider.clone(),
            self.catalog.id,
            self.catalog.mac_profile.max_output_tokens,
        )?);
        Ok((execution, engine))
    }

    pub(crate) fn execution(&self, endpoint: EndpointConfig) -> RuntimeResult<ExecutionConfig> {
        let mut execution = ExecutionConfig::for_backend(
            endpoint,
            BackendModels::omlx(&self.managed, self.catalog),
            self.exec_helper.clone(),
        )?;
        execution.max_active_runs = self.managed.max_active_runs;
        self.settings
            .apply_execution_preferences(&mut execution, self.managed.replay_thinking);
        Ok(execution)
    }
}

/// Maximum number of resident slots supported by the Mac profile's RAM budget.
pub fn maximum_instances() -> Result<u32, OmlxError> {
    Ok(maximum_instances_for_memory(host_memory()?))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn host_memory() -> Result<u64, OmlxError> {
    use sysctl::Sysctl;
    let memory = sysctl::Ctl::new("hw.memsize")
        .and_then(|ctl| ctl.value())
        .map_err(|_| OmlxError::Invalid("could not determine Apple Silicon unified memory"))?;
    let bytes = match memory {
        sysctl::CtlValue::U64(bytes) | sysctl::CtlValue::Ulong(bytes) => Some(bytes),
        sysctl::CtlValue::S64(bytes) | sysctl::CtlValue::Long(bytes) => u64::try_from(bytes).ok(),
        _ => None,
    };
    bytes
        .filter(|bytes| *bytes > 0)
        .ok_or(OmlxError::Invalid("unexpected Apple Silicon memory report"))
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn host_memory() -> Result<u64, OmlxError> {
    Err(OmlxError::UnsupportedPlatform)
}

fn available_port() -> Result<NonZeroU16, OmlxError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    NonZeroU16::new(listener.local_addr()?.port()).ok_or(OmlxError::Invalid(
        "could not allocate an oMLX loopback port",
    ))
}

fn owned_directory(path: &Path) -> Result<(), OmlxError> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => File::open(path.parent().expect("private state parent"))?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(OmlxError::Invalid("oMLX state directory is not owner-only"));
    }
    Ok(())
}

fn engine_lease(parent: &Path) -> Result<File, OmlxError> {
    let lock = File::from(
        rustix::fs::open(
            parent.join("engine.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?,
    );
    let metadata = lock.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() != 0
    {
        return Err(OmlxError::Invalid(
            "oMLX process lease is not an owned empty file",
        ));
    }
    lock.try_lock_exclusive().map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            OmlxError::PreviousEngineAlive
        } else {
            error.into()
        }
    })?;
    File::open(parent)?.sync_all()?;
    Ok(lock)
}

pub(crate) fn engine_error(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::State(format!("managed oMLX: {error}"))
}

struct SlotGate {
    admission: OmlxAdmission,
    slot: usize,
}

impl InferenceGate for SlotGate {
    fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
        self.admission
            .try_acquire(self.slot)
            .map(|lease| Box::new(lease) as Box<dyn Send>)
            .map_err(|_| {
                "managed oMLX admission is closed; inspect the daemon before resuming".into()
            })
    }
}

struct Slot {
    model_id: String,
    provider: OpenAiProvider,
    permit: Arc<Semaphore>,
    gate: Arc<dyn InferenceGate>,
    assigned: Arc<AtomicUsize>,
}

#[derive(Clone)]
pub(crate) struct ManagedInference(Arc<[Slot]>);

pub(crate) struct ManagedRoute {
    pub provider: OpenAiProvider,
    pub permit: Arc<Semaphore>,
    pub gate: Arc<dyn InferenceGate>,
    pub assignment: SlotAssignment,
}

pub(crate) struct SlotAssignment(Arc<AtomicUsize>);

impl Drop for SlotAssignment {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl ManagedInference {
    fn new(
        admission: OmlxAdmission,
        first: OpenAiProvider,
        model_id: &str,
        output_tokens: u32,
    ) -> RuntimeResult<Self> {
        let mut slots = Vec::with_capacity(admission.aliases().len());
        for (slot, alias) in admission.aliases().iter().enumerate() {
            let provider = if slot == 0 {
                first.clone()
            } else {
                let lease = admission.try_acquire(slot).map_err(engine_error)?;
                let endpoint = lease.endpoint_config().map_err(engine_error)?;
                let mut profile = ProviderProfile::qwen_omlx(alias);
                profile.max_output_tokens = output_tokens;
                OpenAiProvider::new(endpoint, profile, StreamLimits::default())
                    .map_err(engine_error)?
            };
            slots.push(Slot {
                model_id: model_id.into(),
                provider,
                permit: Arc::new(Semaphore::new(1)),
                gate: Arc::new(SlotGate {
                    admission: admission.clone(),
                    slot,
                }),
                assigned: Arc::new(AtomicUsize::new(0)),
            });
        }
        Ok(Self(slots.into()))
    }

    pub(crate) fn single(provider: OpenAiProvider, gate: Arc<dyn InferenceGate>) -> Self {
        Self(Arc::from([Slot {
            model_id: provider.profile().model.clone(),
            provider,
            permit: Arc::new(Semaphore::new(1)),
            gate,
            assigned: Arc::new(AtomicUsize::new(0)),
        }]))
    }

    pub(crate) fn activity(&self) -> (u64, u64) {
        self.0.iter().fold((0, 0), |(active, queued), slot| {
            let active_here = 1 - slot.permit.available_permits() as u64;
            let assigned = slot.assigned.load(Ordering::Relaxed) as u64;
            (
                active + active_here,
                queued + assigned.saturating_sub(active_here),
            )
        })
    }

    pub(crate) fn route_model(&self, session: SessionId, model_id: &str) -> Option<ManagedRoute> {
        // Stable preference preserves the common single-chat prefix cache. When
        // it is occupied, distribute otherwise concurrent runs across slots.
        let start = (session.0.as_u128() % self.0.len() as u128) as usize;
        let slot = self.0[start..]
            .iter()
            .chain(self.0[..start].iter())
            .filter(|slot| slot.model_id == model_id)
            .min_by_key(|slot| slot.assigned.load(Ordering::Relaxed))?;
        slot.assigned.fetch_add(1, Ordering::Relaxed);
        Some(ManagedRoute {
            provider: slot.provider.clone(),
            permit: slot.permit.clone(),
            gate: slot.gate.clone(),
            assignment: SlotAssignment(slot.assigned.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::omlx::AdmissionState;
    use std::{net::SocketAddrV4, process::Stdio, sync::atomic::AtomicBool};

    #[tokio::test]
    async fn orphaned_child_keeps_the_managed_engine_lease() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("managed-omlx");
        owned_directory(&root).unwrap();
        let lease = engine_lease(&root).unwrap();
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::from(lease.try_clone().unwrap()))
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        drop(lease);
        assert!(matches!(
            engine_lease(&root),
            Err(OmlxError::PreviousEngineAlive)
        ));
        child.kill().await.unwrap();
        assert!(engine_lease(&root).is_ok());
    }

    #[test]
    fn routing_keeps_the_same_idle_alias_and_distributes_concurrent_roots() {
        let admission = OmlxAdmission(Arc::new(AdmissionState {
            open: AtomicBool::new(true),
            transition: Arc::new(tokio::sync::RwLock::new(())),
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8901),
            api_key: "synthetic-managed-key".into(),
            aliases: vec!["local-qwen4".into(), "local-qwen4-2".into()],
        }));
        let first = admission.try_acquire(0).unwrap();
        let provider = OpenAiProvider::new(
            first.endpoint_config().unwrap(),
            ProviderProfile::qwen_omlx(first.alias()),
            StreamLimits::default(),
        )
        .unwrap();
        drop(first);
        let routes =
            ManagedInference::new(admission, provider, "qwen4-abliterated", 32_768).unwrap();
        let session = "00000000-0000-0000-0000-000000000008".parse().unwrap();
        let one = routes.route_model(session, "qwen4-abliterated").unwrap();
        let two = routes.route_model(session, "qwen4-abliterated").unwrap();
        assert_eq!(one.provider.profile().model, "local-qwen4");
        assert_eq!(two.provider.profile().model, "local-qwen4-2");
        assert!(two.provider.supports_token_counting());
        assert_eq!(one.permit.available_permits(), 1);
        assert_eq!(two.permit.available_permits(), 1);
        drop((one, two));
        assert_eq!(
            routes
                .route_model(session, "qwen4-abliterated")
                .unwrap()
                .provider
                .profile()
                .model,
            "local-qwen4"
        );
    }

    #[test]
    fn mac_instance_budget_matches_the_preserved_profile() {
        assert_eq!(maximum_instances_for_memory(95 << 30), 0);
        assert_eq!(maximum_instances_for_memory(96 << 30), 1);
        assert_eq!(maximum_instances_for_memory(128 << 30), 1);
        assert_eq!(maximum_instances_for_memory(256 << 30), 3);
    }

    /// A client without a daemon lists the managed model from the settings
    /// with the limits the daemon would give it, receipt included.
    #[test]
    fn the_settings_catalog_matches_the_managed_execution() {
        use crate::capacity::{CapacityReceipt, CapacityTarget, write_receipt};
        let state = tempfile::tempdir().unwrap();
        let managed = ManagedOmlxSettings::new("/opt/quip-fixture/bin/python3".into());
        let settings = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let plan = ManagedOmlxPlan {
            settings: settings.clone(),
            managed: managed.clone(),
            catalog: quip_models::catalog::catalog_entry(&managed.model).unwrap(),
            config_dir: state.path().into(),
            exec_helper: std::env::current_exe().unwrap(),
            weights: state.path().into(),
            host_memory_bytes: 128 << 30,
        };
        let endpoint = EndpointConfig::new("http://127.0.0.1:9/v1").unwrap();
        for receipt in [None, Some(65_536)] {
            if let Some(tokens) = receipt {
                let target = CapacityTarget::omlx(&managed).unwrap();
                let receipt =
                    CapacityReceipt::new(target.profile, tokens, 1_796_774_400_000, "fixture");
                write_receipt(state.path(), &receipt).unwrap();
            }
            let mut execution = plan.execution(endpoint.clone()).unwrap();
            execution.apply_capacity_receipt(state.path());
            let listed = settings.chat_model_catalog(state.path()).unwrap();
            assert_eq!(listed, execution.chat_model_catalog());
            let [model] = &listed.models[..] else {
                panic!("one managed model");
            };
            assert_eq!(
                (model.id.as_str(), model.provider.as_str()),
                (quip_models::catalog::DEFAULT_MODEL_ID, "oMLX")
            );
            assert_eq!(model.context_tokens, receipt.unwrap_or(1_048_576));
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn reads_native_unified_memory() {
        assert!(host_memory().unwrap() >= 1 << 30);
    }
}
