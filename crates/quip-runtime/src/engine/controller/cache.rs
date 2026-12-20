//! The managed oMLX child holds its cache lease even when it has no work.

use super::*;

impl EngineRoutes {
    fn check_cache_idle(&self) -> Result<()> {
        if self.dispatch_closed()
            || self.dispatch.probing.load(Ordering::Acquire)
            || self.swapping.load(Ordering::Acquire)
            || !self.is_idle()
            || self.stop_would_interrupt()
            || self.probe_conflict().is_some()
        {
            return Err(protocol(
                ErrorCode::Busy,
                "The engine is busy. Retry `quip clean` when idle.",
            )
            .into());
        }
        Ok(())
    }
}

async fn remove_cache(paths: &RuntimePaths) -> Result<()> {
    let state = paths.state.clone();
    tokio::task::spawn_blocking(move || crate::engine::omlx::clean_cache(&state))
        .await
        .map_err(state_error)?
        .map_err(state_error)?;
    Ok(())
}

impl Managed {
    /// The command holds the transition lock. Leave the durable intent
    /// untouched and preserve the queue for the replacement generation.
    pub(super) async fn clean_cache(&mut self, paths: &RuntimePaths) -> Result<()> {
        if self.plan.backend() != EngineBackend::Omlx {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "Only managed oMLX has a disk inference cache.",
            )
            .into());
        }
        let routes = self.routes.clone();
        routes.check_cache_idle()?;
        let Some(process) = self.process.as_mut() else {
            return remove_cache(paths).await;
        };
        if self.inhibited || !routes.is_available() {
            return Err(protocol(ErrorCode::Busy, "The engine is still stopping.").into());
        }
        let models = routes.served_ids();
        let permit = process.prepare_stop().await?;
        // A chat may have joined the queue during the backend status check.
        routes.check_cache_idle()?;
        routes.windows.switching.store(true, Ordering::Release);
        routes.withdraw_generation();
        let result = match process.stop_prepared(permit).await {
            Err(error) => {
                // No deletion until we know the old process has exited.
                // Keep a still-stopping child tracked by the usual monitor.
                if matches!(process.status().await, Ok(None)) {
                    self.process = None;
                    self.clear_and_restore(paths, &models).await
                } else {
                    Err(state_error(format!(
                        "The oMLX server did not finish stopping. {error}. The inference cache was left intact. Run `quip engine restart` before retrying."
                    )))
                }
            }
            Ok(()) => {
                self.process = None;
                self.clear_and_restore(paths, &models).await
            }
        };
        routes.windows.switching.store(false, Ordering::Release);
        result
    }

    async fn clear_and_restore(&mut self, paths: &RuntimePaths, models: &[String]) -> Result<()> {
        let cleaned = remove_cache(paths).await;
        // Even a rejected or partially removed cache needs its worker back.
        if let Err(error) = self.relaunch_serving(paths, Some(models), None).await {
            let outcome = match cleaned {
                Ok(()) => "Cleared the oMLX cache.".to_owned(),
                Err(error) => format!("Could not clear the oMLX cache. {error}."),
            };
            return Err(state_error(format!(
                "{outcome} Could not restore the engine. {error}. Run `quip engine start` to retry."
            )));
        }
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::BackendModels;

    #[test]
    fn cache_clean_requires_idle_dispatch_and_an_empty_queue() {
        let model = quip_models::catalog::catalog_entry("qwen4-abliterated").unwrap();
        let config = ExecutionConfig::for_backend(
            EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
            BackendModels::omlx(model),
            "/fixture/quip-exec".into(),
        )
        .unwrap();
        let routes = EngineRoutes::unpublished(&config);
        let refused = || {
            let Err(RuntimeError::Remote(error)) = routes.check_cache_idle() else {
                panic!("expected a busy engine");
            };
            assert_eq!(error.code, ErrorCode::Busy);
        };
        routes.check_cache_idle().unwrap();
        routes.set_owners(1);
        refused();
        routes.set_owners(0);
        routes.set_probing(true);
        refused();
        routes.set_probing(false);
        routes.close_dispatch();
        refused();
        routes.open_dispatch();
        let mut claim = routes.removals.claim(model.id);
        let waiting = routes.windows.waiting(None, &mut claim);
        refused();
        drop(waiting);
        routes.check_cache_idle().unwrap();
    }
}
