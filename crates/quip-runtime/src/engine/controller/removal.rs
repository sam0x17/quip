//! A removal owns the same transition as a generation swap. The running
//! generation may still know the old alias. Do not route to it, even on
//! reinstall, until a new generation has actually staged the model.

use super::{Directory, EngineController, EnginePlan, EngineRoutes};
use crate::models::remove::{ActiveStore, Removal, notice_file as file};
use crate::{
    RuntimePaths,
    execution::{GenerationCapacity, Supervisor, protocol},
    models::ModelService,
};
use quip_types::{ChatModel, ErrorCode, ProtocolError, ServerResult, SessionId};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct Removals {
    claims: Arc<Mutex<BTreeMap<String, usize>>>,
    /// Chats told of each removed model, until it is served again.
    withdrawn: Mutex<BTreeMap<String, Notices>>,
    state: Option<PathBuf>,
}

/// Keep a bounded set of digests per model across daemon restarts. A
/// private chat leaves nothing behind. On an unwritable store the notice
/// still appears once for this daemon's lifetime.
#[derive(Default)]
struct Notices {
    shown: BTreeSet<String>,
    private: BTreeSet<String>,
}

const MAX_NOTICES: usize = 512;

impl Removals {
    pub(super) fn restore(&mut self, state: &Directory, capacity: &GenerationCapacity) {
        self.state = Some(state.path().to_owned());
        let entries = self.withdrawn.get_mut().expect("removed models mutex");
        for model in quip_models::catalog::MODEL_CATALOG {
            let name = file(model.id);
            if let Ok(Some(bytes)) = state.read(&name, 65536)
                && let Ok(shown) = serde_json::from_slice::<BTreeSet<String>>(&bytes)
            {
                if capacity.serves(model.id) {
                    let _ = state.remove(&name, || Ok(()));
                } else {
                    entries.insert(
                        model.id.into(),
                        Notices {
                            shown,
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }

    fn save(&self, model: &str, notices: Option<&Notices>) {
        let Some(state) = self
            .state
            .as_deref()
            .and_then(|path| Directory::open(path).ok().flatten())
        else {
            return;
        };
        let name = file(model);
        match notices {
            None => {
                let _ = state.remove(&name, || Ok(()));
            }
            Some(notices) => {
                if let Ok(bytes) = serde_json::to_vec(&notices.shown) {
                    let _ = state.write(&name, &bytes, || Ok(()));
                }
            }
        }
    }
}

pub(super) struct Claim {
    claims: Arc<Mutex<BTreeMap<String, usize>>>,
    id: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut claims = self.claims.lock().expect("model claims mutex");
        let count = claims.get_mut(&self.id).expect("model claim");
        *count -= 1;
        if *count == 0 {
            claims.remove(&self.id);
        }
    }
}

impl Removals {
    /// Count a request from its first wait through release of its route.
    pub(super) fn claim(&self, id: &str) -> Claim {
        let mut claims = self.claims.lock().expect("model claims mutex");
        *claims.entry(id.into()).or_default() += 1;
        Claim {
            claims: self.claims.clone(),
            id: id.into(),
        }
    }

    pub(super) fn serving(&self, capacity: &GenerationCapacity) {
        self.withdrawn
            .lock()
            .expect("removed models mutex")
            .retain(|model, _| {
                if capacity.serves(model) {
                    self.save(model, None);
                    false
                } else {
                    true
                }
            });
    }

    pub(super) fn withdrawn(&self, id: &str) -> bool {
        self.withdrawn
            .lock()
            .expect("removed models mutex")
            .contains_key(id)
    }

    pub(super) fn listed(&self, capacity: &GenerationCapacity) -> Arc<[ChatModel]> {
        let hidden = self.withdrawn.lock().expect("removed models mutex");
        if hidden.is_empty() {
            capacity.models.clone()
        } else {
            capacity
                .models
                .iter()
                .filter(|row| !hidden.contains_key(&row.id))
                .cloned()
                .collect()
        }
    }
}

impl EngineRoutes {
    pub(super) fn removal_guard(
        &self,
        model: &str,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, ProtocolError> {
        let guard = self.transition.try_lock().map_err(|_| {
            protocol(
                ErrorCode::Busy,
                "An engine transition is in progress. Try again shortly.",
            )
        })?;
        if self
            .removals
            .claims
            .lock()
            .expect("model claims mutex")
            .contains_key(model)
        {
            return Err(protocol(
                ErrorCode::Busy,
                format!("{model} has active or queued inference. Wait for it to finish."),
            ));
        }
        Ok(guard)
    }

    pub(crate) fn first_removal_notice(
        &self,
        model: &str,
        session: SessionId,
        private: bool,
    ) -> bool {
        let mut entries = self
            .removals
            .withdrawn
            .lock()
            .expect("removed models mutex");
        let Some(notices) = entries.get_mut(model) else {
            return false;
        };
        let digest: String = Sha256::digest(session.to_string())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let set = if private {
            &mut notices.private
        } else {
            &mut notices.shown
        };
        if !set.insert(digest.clone()) {
            return false;
        }
        if set.len() > MAX_NOTICES
            && let Some(other) = set.iter().find(|item| **item != digest).cloned()
        {
            set.remove(&other);
        }
        if !private {
            self.removals.save(model, Some(notices));
        }
        true
    }

    pub(crate) fn withdraw(&self, model: &str) {
        let mut entries = self
            .removals
            .withdrawn
            .lock()
            .expect("removed models mutex");
        let notices = Notices::default();
        self.removals.save(model, Some(&notices));
        entries.insert(model.into(), notices);
        drop(entries);
        let mut inventory = self.inventory();
        inventory.added.retain(|row| row.id != model);
        if inventory.added.is_empty() {
            inventory.clear();
        }
        drop(inventory);
        self.generations.send_modify(|count| *count += 1);
    }
}

impl EngineController {
    pub(crate) async fn remove_model(
        &mut self,
        paths: &RuntimePaths,
        service: &ModelService,
        supervisor: Option<&mut Supervisor>,
        model: &str,
        action: Removal,
    ) -> Result<ServerResult, ProtocolError> {
        let routes = self.routes();
        let _transition = routes
            .as_ref()
            .map(|routes| routes.removal_guard(model))
            .transpose()?;
        let default = match supervisor {
            Some(supervisor) => supervisor.removal_default(model).await?,
            None => None,
        };
        let mut replacement = None;
        if let Some(managed) = &mut self.managed {
            match managed.plan.as_ref() {
                EnginePlan::Omlx(plan) => {
                    replacement = plan
                        .replacing(model, default.as_deref())
                        .map_err(|error| protocol(ErrorCode::Busy, error.to_string()))?;
                    // A model only listed for a future generation can
                    // still fail to launch. Keep one working local route.
                    if replacement.is_some()
                        && !managed
                            .routes
                            .removals
                            .listed(&managed.routes.capacity())
                            .iter()
                            .any(|row| Some(&row.id) == default.as_ref())
                    {
                        if action != Removal::Preview {
                            managed.routes.request_reread();
                        }
                        return Err(protocol(
                            ErrorCode::Busy,
                            "The new default has not started yet. Use it in a chat first, then retry.",
                        ));
                    }
                }
                EnginePlan::Llama(_) if managed.routes.capacity().serves(model) => {
                    return Err(protocol(
                        ErrorCode::Busy,
                        format!(
                            "{model} is the active default. Choose another default first and restart Quip."
                        ),
                    ));
                }
                _ => {}
            }
            if managed.routes.resident().as_deref() == Some(model)
                && let Some(process) = managed.process.as_mut()
                && let Some((_, state)) = process.status().await.map_err(|_| {
                    protocol(
                        ErrorCode::Busy,
                        "Waiting for the engine to report model activity.",
                    )
                })?
                && (state.loading_models > 0
                    || state.active_requests > 0
                    || state.queued_requests > 0)
            {
                return Err(protocol(
                    ErrorCode::Busy,
                    format!(
                        "{model} is loading or processing a request. Try again when it finishes."
                    ),
                ));
            }
        }
        // An idle alias remains in the old generation until its next
        // launch. Upgrade only our own lease while the transition excludes
        // routing. All other daemons still hold independent shared locks.
        let local = self.managed.as_ref().and_then(|managed| {
            let EnginePlan::Omlx(plan) = managed.plan.as_ref() else {
                return None;
            };
            let lease = match managed.process.as_ref() {
                Some(super::ManagedEngine::Omlx(engine)) => engine.stores.get(model).cloned(),
                _ => None,
            };
            Some(ActiveStore {
                storage: plan.model_storage().clone(),
                replacement: replacement.as_ref().and(default),
                lease,
            })
        });
        let reply = service.remove(paths, model, action, local).await?;
        if !matches!(reply, quip_types::ModelReply::Removed { .. }) {
            return Ok(ServerResult::Models(Box::new(reply)));
        }
        if let Some(managed) = &mut self.managed {
            if let Some(plan) = replacement {
                managed.plan = Arc::new(EnginePlan::Omlx(plan));
            }
            managed.routes.withdraw(model);
        }
        Ok(ServerResult::Models(Box::new(reply)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionConfig, engine::omlx::ManagedInference};
    use quip_agent::executor::InferenceGate;

    const FIRST: &str = "qwen4-abliterated";
    const SECOND: &str = "qwen4-standard";

    struct OpenGate;
    impl InferenceGate for OpenGate {
        fn acquire(&self) -> Result<Box<dyn Send>, String> {
            Ok(Box::new(()))
        }
    }

    fn config(model: &str) -> ExecutionConfig {
        ExecutionConfig::omlx_with_endpoint(
            quip_models::EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap(),
            model,
            std::env::current_exe().unwrap(),
            1_048_576,
            32_768,
        )
        .unwrap()
    }

    fn generation(both: bool) -> (ManagedInference, Arc<GenerationCapacity>) {
        let mut config = config(FIRST);
        let mut models = vec![FIRST];
        if both {
            models.push(SECOND);
        }
        config.configure_chat_models("oMLX", models.iter().copied());
        let backend = ManagedInference::serving(
            models
                .into_iter()
                .map(|id| {
                    (
                        id,
                        config.provider.clone().for_model(id),
                        Arc::new(OpenGate) as Arc<dyn InferenceGate>,
                    )
                })
                .collect(),
        );
        (backend, Arc::new(GenerationCapacity::new(&config)))
    }

    fn applied(digit: char) -> crate::capacity::AppliedCapacity {
        use crate::capacity::{AppliedCapacity, AppliedModel, CAPACITY_RECORD_SCHEMA_VERSION};
        let digest = format!("sha256:{}", digit.to_string().repeat(64));
        AppliedCapacity {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            applied_at_ms: crate::now_ms(),
            backend: "omlx".into(),
            model: FIRST.into(),
            receipt_digest: Some(digest.clone()),
            context_tokens: 262_144,
            instances: 1,
            automatic: true,
            reason: "measured".into(),
            gpus: Vec::new(),
            models: vec![AppliedModel {
                model: SECOND.into(),
                receipt_digest: Some(digest),
                context_tokens: 262_144,
                instances: 1,
                automatic: true,
                reason: "measured".into(),
            }],
        }
    }

    fn launch(routes: &EngineRoutes, receipt: char) {
        let mut config = config(FIRST);
        config.configure_chat_models("oMLX", [FIRST, SECOND]);
        config.capacity = crate::capacity::ContextCapacity::configured(262_144);
        config.other_capacity = vec![(SECOND.into(), config.capacity.clone())];
        let launch = applied(receipt);
        routes.health().launched(&launch, None);
        config.launched = Some(launch);
        let capacity = GenerationCapacity::with_health(&config, Some(routes.health()));
        routes.publish(generation(true).0, Arc::new(capacity));
    }

    fn tracked(state: &std::path::Path) -> EngineRoutes {
        use crate::capacity::health::HealthMonitor;
        let routes = EngineRoutes::new(generation(false).1, Arc::new(HealthMonitor::new(state)));
        launch(&routes, 'a');
        routes
    }

    async fn gate(
        routes: &EngineRoutes,
        model: &str,
        run: quip_types::RunId,
    ) -> Arc<dyn InferenceGate> {
        routes
            .route_model(SessionId::new(), Some(run), false, model, None)
            .await
            .unwrap()
            .gate
            .unwrap()
    }

    fn refusal() -> quip_models::ModelError {
        quip_models::ModelError::new(quip_models::ErrorKind::MemoryAdmission, "guard")
    }

    #[tokio::test]
    async fn a_single_run_cannot_lower_another_models_limit_across_relaunch() {
        let root = tempfile::tempdir().unwrap();
        let routes = tracked(root.path());
        let run = quip_types::RunId::new();
        for model in [FIRST, SECOND] {
            gate(&routes, model, run)
                .await
                .capacity_error(150_000, &refusal());
        }
        routes.stopped();
        launch(&routes, 'a');
        for model in [SECOND, FIRST] {
            gate(&routes, model, run)
                .await
                .capacity_error(150_000, &refusal());
            assert_eq!(routes.health_cap(&routes.capacity(), model), None);
            gate(&routes, model, quip_types::RunId::new())
                .await
                .capacity_error(150_000, &refusal());
            assert_eq!(routes.health_cap(&routes.capacity(), model), Some(135_000));
        }
    }

    #[tokio::test]
    async fn a_retired_route_cannot_write_over_either_new_measurement() {
        use crate::capacity::health::read_health;
        let root = tempfile::tempdir().unwrap();
        let routes = tracked(root.path());
        let first = gate(&routes, FIRST, quip_types::RunId::new()).await;
        let second = gate(&routes, SECOND, quip_types::RunId::new()).await;
        routes.stopped();
        launch(&routes, 'b');
        first.capacity_error(150_000, &refusal());
        second.capacity_error(150_000, &refusal());
        for model in [SECOND, FIRST] {
            let record = read_health(root.path(), "omlx", model).unwrap().unwrap();
            assert_eq!(record.receipt_digest, applied('b').receipt_digest);
            assert!(record.errors.is_empty());
            gate(&routes, model, quip_types::RunId::new())
                .await
                .capacity_error(150_000, &refusal());
            assert_eq!(routes.health_cap(&routes.capacity(), model), None);
        }
    }

    #[tokio::test]
    async fn a_stopped_engine_preview_does_not_assign_a_removed_models_cap_to_its_replacement() {
        let root = tempfile::tempdir().unwrap();
        let routes = tracked(root.path());
        for _ in 0..2 {
            gate(&routes, FIRST, quip_types::RunId::new())
                .await
                .capacity_error(100_000, &refusal());
        }
        assert_eq!(routes.health_cap(&routes.capacity(), FIRST), Some(90_000));
        routes.stopped();
        routes.withdraw(FIRST);
        let mut next = config(SECOND);
        next.configure_chat_models("oMLX", [SECOND]);
        routes.show_capacity(Arc::new(GenerationCapacity::new(&next)));
        assert_eq!(routes.health_cap(&routes.capacity(), SECOND), None);
    }

    #[tokio::test]
    async fn both_a_queued_and_a_routed_request_prevent_removal_until_dropped() {
        let (backend, capacity) = generation(true);
        let routes = EngineRoutes::launched(backend, capacity.clone());
        let session = SessionId::new();
        let assigned = routes
            .route_model(session, None, false, SECOND, None)
            .await
            .unwrap();
        assert_eq!(
            routes.removal_guard(SECOND).unwrap_err().code,
            ErrorCode::Busy
        );
        assert!(routes.removal_guard(FIRST).is_ok());
        drop(assigned);
        {
            let _change = routes.removal_guard(SECOND).unwrap();
            routes.withdraw(SECOND);
        }
        assert!(
            routes
                .route_model(session, None, false, SECOND, None)
                .await
                .is_none()
        );
        assert_eq!(routes.local_models().len(), 1);
        let mut policy = quip_store::AgentPolicy::new(FIRST.into());
        routes.child_grants(&mut policy, None);
        assert!(policy.context_by_model.contains_key(FIRST));
        assert!(!policy.context_by_model.contains_key(SECOND));
        // Even a reinstallation must stage a new generation before a
        // waiting chat can use the alias again.
        routes.set_next(capacity);
        let mut request = std::pin::pin!(routes.route_model(session, None, false, SECOND, None));
        tokio::select! {
            biased;
            _ = &mut request => panic!("the stale alias was reused"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(
            routes.removal_guard(SECOND).unwrap_err().code,
            ErrorCode::Busy
        );
        let (backend, capacity) = generation(true);
        routes.relaunch(backend, capacity);
        let assigned = request.await.unwrap();
        assert_eq!(routes.local_models().len(), 2);
        drop(assigned);
        assert!(routes.removal_guard(SECOND).is_ok());
    }

    #[test]
    fn restart_keeps_unseen_notices_and_forgets_private_chats() {
        let root = tempfile::tempdir().unwrap();
        let state = Directory::create(&root.path().join("state")).unwrap();
        let start = || {
            let (backend, capacity) = generation(false);
            let mut routes = EngineRoutes::launched(backend, capacity.clone());
            routes.removals.restore(&state, &capacity);
            routes
        };
        let routes = start();
        routes.withdraw(SECOND);
        let first = SessionId::new();
        let private = SessionId::new();
        assert!(routes.first_removal_notice(SECOND, first, false));
        let saved = state.read(&file(SECOND), 65536).unwrap().unwrap();
        assert!(routes.first_removal_notice(SECOND, private, true));
        assert_eq!(state.read(&file(SECOND), 65536).unwrap().unwrap(), saved);
        let routes = start();
        assert!(!routes.first_removal_notice(SECOND, first, false));
        assert!(routes.first_removal_notice(SECOND, SessionId::new(), false));
        let (backend, capacity) = generation(true);
        routes.relaunch(backend, capacity);
        assert!(state.read(&file(SECOND), 65536).unwrap().is_none());
    }
}
