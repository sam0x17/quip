//! Run an ignored daemon test from a private installation. Its client can
//! then run from the same staged image with both process mappings intact.
use super::*;
pub(crate) use super::{applied, runner};

pub(crate) async fn launch(test_name: &str, helper: &Path) {
    let fixture = update::tests::Fixture::running_copy(&std::env::current_exe().unwrap()).await;
    let mut status = fixture.daemon.inspect().await.unwrap().unwrap();
    let home = fixture.manifest().identity.home;
    let mut child = Command::new(&status.identity.executable)
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env(
            "QUIP_TEST_REVIEW_GIT_HELPER",
            fs::canonicalize(helper).unwrap(),
        )
        .current_dir(&home)
        .args([
            "--ignored",
            "--exact",
            "--color",
            "never",
            "--test-threads",
            "1",
            test_name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    status.identity.pid = child.id().unwrap();
    let mut input = serde_json::to_vec(&status).unwrap();
    input.push(b'\n');
    let result = timeout(Duration::from_secs(180), async {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&input).await.unwrap();
        drop(stdin);
        // libtest returns success for an empty filter. Look only for the
        // expected acknowledgement and never print captured test output.
        let mut report = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(4096)
            .read_to_end(&mut report)
            .await
            .unwrap();
        let passed = format!("test {test_name} ... ok");
        child.wait().await.unwrap().success()
            && report
                .split(|&b| b == b'\n')
                .any(|line| line == passed.as_bytes())
    })
    .await;
    let Ok(passed) = result else {
        let _ = child.kill().await;
        panic!("staged daemon test timed out");
    };
    if !passed {
        for actor in ["terminal", "service"] {
            if let Ok(location) = fs::read_to_string(home.join(format!("failed-{actor}")))
                && location.starts_with("crates/quip-runtime/src/")
                && location.len() < 180
                && location
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
            {
                eprintln!("staged {actor} failed at {location}");
            }
        }
        panic!("staged daemon test did not pass");
    }
}

pub(crate) fn read() -> (LifecycleStatus, RuntimePaths) {
    let status = read_status();
    let daemon = &status.identity;
    assert_eq!(daemon.pid, std::process::id());
    assert_eq!(daemon.executable, std::env::current_exe().unwrap());
    let home = std::env::current_dir().unwrap();
    assert_eq!(std::env::var_os("HOME").unwrap(), home.as_os_str());
    let paths = RuntimePaths::new(home.join("state"), home.join("config")).unwrap();
    assert_eq!(daemon.state_dir, paths.state);
    assert_eq!(daemon.config_dir, paths.config);
    (status, paths)
}
