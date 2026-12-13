use super::*;
use quip_test_support::oracle::DirSnapshot;
use std::{future::pending, os::unix::fs::symlink};

#[tokio::test]
async fn second_config_home_or_symlinked_state_is_rejected_without_rebinding() {
    let dirs = RuntimeDirs::new("bound");
    let other = RuntimeDirs::new("other");
    let original = paths(&dirs);
    let different = RuntimePaths::new(&dirs.state, &other.config).unwrap();
    let alias = dirs.path().join("s");
    let config_alias = dirs.path().join("c");
    symlink(&dirs.state, &alias).unwrap();
    symlink(&dirs.config, &config_alias).unwrap();
    let (daemon, mut client) = DaemonFixture::start(&original).await;
    let error = bounded(serve(different.clone(), pending()))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("another daemon owns this state directory"),
        "{error}"
    );
    assert_eq!(cursor(&mut client).await, 0);
    drop(client);
    daemon.stop().await;
    for wrong in [different, RuntimePaths::new(&alias, &other.config).unwrap()] {
        let before = DirSnapshot::capture(&dirs.state);
        let untouched = DirSnapshot::capture(&other.config);
        let error = bounded(serve(wrong, pending())).await.unwrap_err();
        assert!(matches!(error, RuntimeError::BindingMismatch(_)), "{error}");
        before.assert_unchanged(&DirSnapshot::capture(&dirs.state));
        untouched.assert_unchanged(&DirSnapshot::capture(&other.config));
    }
    for accepted in [
        RuntimePaths::new(&alias, &dirs.config).unwrap(),
        RuntimePaths::new(&dirs.state, config_alias).unwrap(),
    ] {
        let (daemon, mut client) = DaemonFixture::start(&accepted).await;
        assert_eq!(cursor(&mut client).await, 0);
        drop(client);
        daemon.stop().await;
    }
    consistent(&original.database());
}
