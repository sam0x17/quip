use super::*;
use quip_test_support::{bounded::bounded, oracle::DirSnapshot};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
    time::Duration,
};

fn files(dirs: &RuntimeDirs) -> BTreeSet<std::ffi::OsString> {
    [&dirs.state, &dirs.config]
        .into_iter()
        .flat_map(|path| {
            fs::read_dir(path).unwrap().map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .strip_prefix(dirs.path())
                    .unwrap()
                    .as_os_str()
                    .to_owned()
            })
        })
        .collect()
}

#[tokio::test]
async fn two_daemons_racing_for_one_state_directory_leave_one_owner() {
    let dirs = RuntimeDirs::new("race");
    let mut first = daemon(&dirs, None);
    let mut second = daemon(&dirs, None);
    let (winner, loser) = bounded(async {
        loop {
            match (first.try_wait(), second.try_wait()) {
                (None, None) => tokio::time::sleep(Duration::from_millis(5)).await,
                (None, Some(status)) if !status.success() => break (&mut first, &second),
                (Some(status), None) if !status.success() => break (&mut second, &first),
                exits => panic!("expected one losing daemon: {exits:?}"),
            }
        }
    })
    .await;
    let error = fs::read_to_string(&loser.logs()[1]).unwrap();
    assert!(
        error.contains("another daemon owns this state directory"),
        "{error}"
    );
    winner.ready().await;
    let control = RuntimeDirs::new("solo");
    let mut solo = daemon(&control, None);
    solo.ready().await;
    assert_eq!(files(&dirs), files(&control));
    solo.sigkill();
    winner.sigkill();
}

#[tokio::test]
async fn env_overrides_naming_another_config_home_are_rejected() {
    let dirs = RuntimeDirs::new("home");
    let other = dirs.path().join("other");
    fs::DirBuilder::new().mode(0o700).create(&other).unwrap();
    let alias = dirs.path().join("alias");
    symlink(&dirs.state, &alias).unwrap();
    let mut owner = daemon(&dirs, None);
    owner.ready().await;
    let attempt = |relative: bool| {
        let mut cmd = Command::new(QUIP);
        cmd.env_clear()
            .env("HOME", dirs.path())
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .current_dir(dirs.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if relative {
            cmd.args(["--state-dir", "alias", "--config-dir", "other"]);
        } else {
            cmd.env("QUIP_HOME", &dirs.state)
                .env("QUIP_CONFIG_HOME", &other);
        }
        let result = run(cmd.args(["daemon", "run"]).args(ENDPOINT), &[]);
        assert!(!result.status.success());
        String::from_utf8(result.stderr).unwrap()
    };
    let error = attempt(false);
    assert!(
        error.contains("another daemon owns this state directory"),
        "{error}"
    );
    owner.sigkill();
    let before = DirSnapshot::capture(&dirs.state);
    for relative in [false, true] {
        let error = attempt(relative);
        assert!(error.contains("daemon rebind --offline"), "{error}");
        before.assert_unchanged(&DirSnapshot::capture(&dirs.state));
        assert!(fs::read_dir(&other).unwrap().next().is_none());
    }
    let mut restored = daemon(&dirs, None);
    restored.ready().await;
    restored.sigkill();
}
