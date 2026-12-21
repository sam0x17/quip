//! Clear rebuildable data without starting a daemon or interrupting a chat.

use quip_runtime::{Client, RuntimePaths, engine::omlx};
use quip_types::{ClientAction, EngineCommand, ServerResult};
use std::{error::Error, io};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(super) async fn run(paths: &RuntimePaths) -> Result<()> {
    // Check the build lock first. An updater may be replacing the daemon.
    match crate::source_update::clean(&paths.config) {
        Ok(true) => println!("Removed the Quip update build cache."),
        Ok(false) => println!("No cached Quip update builds."),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(
                "Quip is using the build cache. Try again after the update finishes.".into(),
            );
        }
        Err(error) => return Err(error.into()),
    }
    if !omlx::has_cache(&paths.state)? {
        return Ok(());
    }
    // A running daemon can be between workers, for example during
    // a probe. Never infer that it is idle from a free engine lock.
    match Client::connect(paths).await {
        Ok(mut client) => {
            let reply = client
                .request(ClientAction::Engine(EngineCommand::CleanCache))
                .await?;
            if !matches!(reply, ServerResult::Engine(_)) {
                return Err("the daemon did not confirm inference cache cleanup".into());
            }
        }
        Err(error) if crate::exit::is_no_daemon(&error) => omlx::clean_offline_cache(paths)?,
        Err(error) => return Err(error.into()),
    }
    println!("Cleared the Quip oMLX inference cache.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ErrorCode, ProtocolError};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    };

    #[tokio::test]
    async fn a_live_cache_uses_one_non_interrupting_request_and_offline_cleanup_needs_no_daemon() {
        let (_root, paths) = crate::fake_daemon::paths();
        let guard = quip_runtime::StateGuard::acquire(&paths).unwrap();
        let paths = guard.paths.clone();
        let root = paths.state.join("managed-omlx");
        let model = &quip_models::catalog::MODEL_CATALOG[0];
        let cache = root.join(format!(
            "cache-{}-{}-{}",
            omlx::OMLX_VERSION,
            model.id,
            model.mac_artifact.revision
        ));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache)
            .unwrap();
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join("engine.lock"))
            .unwrap();
        // A capacity probe can own the state without holding engine.lock.
        assert!(run(&paths).await.is_err());
        assert!(cache.exists());
        drop(guard);
        let daemon = crate::fake_daemon::serve(&paths, |_| {
            Err(ProtocolError {
                code: ErrorCode::Busy,
                message: "test engine busy".into(),
                detail: None,
            })
        });
        let error = run(&paths).await.unwrap_err();
        assert!(error.to_string().contains("test engine busy"), "{error}");
        assert!(matches!(
            daemon.await.unwrap().as_slice(),
            [ClientAction::Engine(EngineCommand::CleanCache)]
        ));
        assert!(cache.exists());
        lock.try_lock().unwrap();
        assert!(run(&paths).await.is_err());
        assert!(cache.exists());
        // An unrelated concurrent spawn can briefly inherit the file
        // description before exec. End this simulated lease explicitly.
        lock.unlock().unwrap();
        drop(lock);
        run(&paths).await.unwrap();
        assert!(!cache.exists());
        run(&paths).await.unwrap();
    }
}
