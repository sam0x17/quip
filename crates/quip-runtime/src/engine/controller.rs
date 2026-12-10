use super::{
    ManagedEngine, ManagedLlamaPlan,
    omlx::{ManagedInference, ManagedOmlxPlan},
    state_error,
};
use crate::{
    ExecutionConfig, Result, RuntimeError, RuntimePaths, execution::protocol,
    settings::filesystem::Directory,
};
use quip_agent::executor::InferenceRoute;
use quip_models::EndpointConfig;
use quip_tools::native::Cancellation;
use quip_types::*;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

const INTENT_FILE: &str = "inference-engine";
const INHIBITED: &[u8] = b"inhibited-v1\n";
const ENABLED: &[u8] = b"enabled-v1\n";

pub(crate) struct EngineControl {
    pub command: EngineCommand,
    pub reply: oneshot::Sender<std::result::Result<ServerResult, ProtocolError>>,
}

pub(crate) enum EnginePlan {
    Omlx(ManagedOmlxPlan),
    Llama(ManagedLlamaPlan),
}

impl EnginePlan {
    fn backend(&self) -> EngineBackend {
        match self {
            Self::Omlx(_) => EngineBackend::Omlx,
            Self::Llama(_) => EngineBackend::LlamaCpp,
        }
    }

    fn disabled_execution(&self) -> Result<ExecutionConfig> {
        // Construct the display and tool profile without binding a backend.
        // The managed router is the only path to inference for this profile.
        let endpoint =
            EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").map_err(state_error)?;
        match self {
            Self::Omlx(plan) => plan.execution(endpoint),
            Self::Llama(plan) => plan.execution(endpoint),
        }
    }

    async fn launch(&self, paths: &RuntimePaths) -> Result<(ExecutionConfig, ManagedEngine)> {
        match self {
            Self::Omlx(plan) => {
                let (config, engine) = plan.start(paths).await?;
                Ok((config, ManagedEngine::Omlx(Box::new(engine))))
            }
            Self::Llama(plan) => {
                let (config, engine) = plan.start(paths).await?;
                Ok((config, ManagedEngine::Llama(Box::new(engine))))
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct EngineRoutes {
    current: Mutex<Option<Generation>>,
    transition: tokio::sync::Mutex<()>,
}

struct Generation {
    inference: ManagedInference,
    revoked: Cancellation,
    runs: Arc<Mutex<BTreeSet<RunId>>>,
}

impl EngineRoutes {
    pub fn is_available(&self) -> bool {
        self.current.lock().expect("engine routes mutex").is_some()
    }

    fn publish(&self, inference: ManagedInference) {
        let replaced = self
            .current
            .lock()
            .expect("engine routes mutex")
            .replace(Generation {
                inference,
                revoked: Cancellation::new(),
                runs: Arc::default(),
            });
        assert!(replaced.is_none(), "engine generation still published");
    }

    fn revoke(&self) -> Vec<RunId> {
        let mut routes = self.current.lock().expect("engine routes mutex");
        routes.take().map_or_else(Vec::new, |generation| {
            let runs = generation.runs.lock().expect("engine activity mutex");
            generation.revoked.cancel();
            runs.iter().copied().collect()
        })
    }

    fn local_activity(&self) -> (u64, u64) {
        self.current
            .lock()
            .expect("engine routes mutex")
            .as_ref()
            .map_or((0, 0), |generation| generation.inference.activity())
    }
}

struct RunAdmission {
    run: RunId,
    runs: Arc<Mutex<BTreeSet<RunId>>>,
}

impl Drop for RunAdmission {
    fn drop(&mut self) {
        self.runs
            .lock()
            .expect("engine activity mutex")
            .remove(&self.run);
    }
}

impl EngineRoutes {
    pub(crate) async fn route_model(
        &self,
        session: SessionId,
        run: Option<RunId>,
        private: bool,
        model: &str,
    ) -> Option<InferenceRoute> {
        let _transition = self.transition.lock().await;
        let routes = self.current.lock().expect("engine routes mutex");
        let generation = routes.as_ref()?;
        let route = generation.inference.route_model(session, model)?;
        let run = run.map(|run| {
            generation
                .runs
                .lock()
                .expect("engine activity mutex")
                .insert(run);
            RunAdmission {
                run,
                runs: generation.runs.clone(),
            }
        });
        let provider = if private {
            route.provider.without_cache_store()
        } else {
            route.provider
        };
        Some(InferenceRoute {
            provider,
            permit: route.permit,
            gate: Some(route.gate),
            reasoning: None,
            context_tokens: None,
            revoked: generation.revoked.clone(),
            assignment: Box::new((route.assignment, run)),
        })
    }
}

pub(crate) struct EngineController {
    managed: Option<Managed>,
    external: bool,
}

struct Managed {
    plan: EnginePlan,
    directory: Directory,
    routes: Arc<EngineRoutes>,
    process: Option<ManagedEngine>,
    inhibited: bool,
}

impl EngineController {
    pub async fn initialize(
        paths: &RuntimePaths,
        plan: Option<EnginePlan>,
        external: Option<ExecutionConfig>,
    ) -> Result<(Self, Option<ExecutionConfig>)> {
        let Some(plan) = plan else {
            return Ok((
                Self {
                    managed: None,
                    external: external.is_some(),
                },
                external,
            ));
        };
        let directory = Directory::open(&paths.state)
            .map_err(state_error)?
            .ok_or_else(|| state_error("private engine state directory is missing"))?;
        let inhibited = match directory
            .read(INTENT_FILE, INHIBITED.len())
            .map_err(state_error)?
            .as_deref()
        {
            Some(INHIBITED) => true,
            Some(ENABLED) | None => false,
            Some(_) => return Err(state_error("invalid managed engine intent")),
        };
        let mut managed = Managed {
            plan,
            directory,
            routes: Arc::default(),
            process: None,
            inhibited,
        };
        let mut config = if inhibited {
            managed.plan.disabled_execution()?
        } else {
            let (mut config, process) = managed.plan.launch(paths).await?;
            managed.routes.publish(
                config
                    .managed_inference
                    .take()
                    .expect("managed inference routes"),
            );
            managed.process = Some(process);
            config
        };
        config.engine_routes = Some(managed.routes.clone());
        Ok((
            Self {
                managed: Some(managed),
                external: false,
            },
            Some(config),
        ))
    }

    pub fn process(&mut self) -> Option<&mut ManagedEngine> {
        self.managed.as_mut()?.process.as_mut()
    }

    pub fn has_process(&self) -> bool {
        self.managed
            .as_ref()
            .is_some_and(|managed| managed.process.is_some())
    }

    pub fn exited(&mut self) {
        if let Some(managed) = &mut self.managed {
            managed.routes.revoke();
            managed.process = None;
        }
    }

    pub async fn command(
        &mut self,
        paths: &RuntimePaths,
        command: EngineCommand,
    ) -> std::result::Result<EngineStatus, ProtocolError> {
        let Some(managed) = &mut self.managed else {
            return if command == EngineCommand::Status {
                Ok(EngineStatus {
                    backend: if self.external {
                        EngineBackend::External
                    } else {
                        EngineBackend::None
                    },
                    inhibited: false,
                    process_id: None,
                    activity: None,
                    affected_runs: Vec::new(),
                    gpu_wait: None,
                })
            } else {
                Err(protocol(
                    ErrorCode::InvalidRequest,
                    "no daemon-owned inference engine is configured",
                ))
            };
        };
        let routes = managed.routes.clone();
        let _transition = routes.transition.lock().await;
        let result = async {
            let affected_runs = match command {
                EngineCommand::Status => Vec::new(),
                EngineCommand::Start => {
                    managed.start(paths).await?;
                    Vec::new()
                }
                EngineCommand::Stop { force } => managed.stop(force).await?,
                EngineCommand::Restart { force } => {
                    let affected = managed.stop(force).await?;
                    managed.start(paths).await?;
                    affected
                }
            };
            managed.status(affected_runs).await
        }
        .await;
        result.map_err(|error| match error {
            RuntimeError::Remote(error) => error,
            error => protocol(ErrorCode::Internal, error.to_string()),
        })
    }
}

impl Managed {
    fn record_intent(&mut self, inhibited: bool) -> Result<()> {
        self.directory
            .write(
                INTENT_FILE,
                if inhibited { INHIBITED } else { ENABLED },
                || Ok(()),
            )
            .map_err(state_error)?;
        self.inhibited = inhibited;
        Ok(())
    }

    async fn start(&mut self, paths: &RuntimePaths) -> Result<()> {
        if self.routes.is_available() {
            return Ok(());
        }
        if self.process.is_some() {
            return Err(protocol(
                ErrorCode::Busy,
                "the previous engine is still stopping; retry stop with --force",
            )
            .into());
        }
        let (mut config, process) = self.plan.launch(paths).await?;
        self.process = Some(process);
        if let Err(error) = self.record_intent(false) {
            self.process
                .as_mut()
                .expect("newly launched engine")
                .force_stop()
                .await?;
            self.process = None;
            return Err(error);
        }
        self.routes.publish(
            config
                .managed_inference
                .take()
                .expect("managed inference routes"),
        );
        Ok(())
    }

    async fn stop(&mut self, force: bool) -> Result<Vec<RunId>> {
        if !force && self.routes.local_activity() != (0, 0) {
            let wait = self.process.as_ref().and_then(ManagedEngine::gpu_wait);
            return Err(protocol(ErrorCode::Busy, busy(wait.as_deref())).into());
        }
        let permit = match &mut self.process {
            Some(process) if !force => Some(process.prepare_stop().await?),
            _ => None,
        };
        // Keep the durable intent if termination fails or the daemon exits
        // before the child is reaped. Startup will honor the inhibition.
        self.record_intent(true)?;
        let affected = self.routes.revoke();
        if let Some(process) = &mut self.process {
            match permit {
                Some(permit) => process.stop_prepared(permit).await?,
                None => process.force_stop().await?,
            }
            self.process = None;
        }
        Ok(affected)
    }

    async fn status(&mut self, affected_runs: Vec<RunId>) -> Result<EngineStatus> {
        let state = match &mut self.process {
            Some(process) => process.status().await?,
            None => None,
        };
        let (active, queued) = self.routes.local_activity();
        Ok(EngineStatus {
            backend: self.plan.backend(),
            inhibited: self.inhibited,
            process_id: state.map(|(pid, _)| pid),
            activity: state.map(|(_, mut activity)| {
                activity.active_requests = activity.active_requests.max(active);
                activity.queued_requests = activity.queued_requests.max(queued);
                activity
            }),
            affected_runs,
            gpu_wait: self.process.as_ref().and_then(ManagedEngine::gpu_wait),
        })
    }
}

/// Why an ordinary engine stop or restart is refused while Quip inference is
/// in flight. A turn waiting for the GPU does not end while another process
/// holds the memory, so the refusal names the wait and how to end it.
fn busy(gpu_wait: Option<&str>) -> String {
    match gpu_wait {
        Some(wait) => format!(
            "a turn is waiting for the GPU: {wait} Cancel that turn, or use --force to interrupt it."
        ),
        None => "the engine has active or queued inference; use --force to interrupt it".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::busy;

    #[test]
    fn a_refused_stop_names_the_gpu_wait_and_how_to_end_it() {
        assert_eq!(
            busy(Some(
                "GPU has 1,100 MiB free; the 184,320-token context needs 23,968 MiB."
            )),
            "a turn is waiting for the GPU: GPU has 1,100 MiB free; the 184,320-token context \
             needs 23,968 MiB. Cancel that turn, or use --force to interrupt it."
        );
        assert_eq!(
            busy(None),
            "the engine has active or queued inference; use --force to interrupt it"
        );
    }
}
