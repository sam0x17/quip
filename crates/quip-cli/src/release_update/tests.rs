use super::*;
use crate::cargo_install::tests::write_tracker;
use index::tests::{line, local, response, serve};
use quip_runtime::Settings;
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    time::{Duration, Instant},
};

const CRATES_IO: &str = "sparse+https://index.crates.io/";

fn current() -> Version {
    running_version().unwrap()
}

/// The next patch release after the running version, which a test never
/// hard-codes.
fn next() -> Version {
    let current = current();
    Version::new(current.major, current.minor, current.patch + 1)
}

/// A bound state directory, an absent config directory (default settings),
/// and `cargo/bin/quip` installed from `source` at `version`.
struct Fixture {
    temp: tempfile::TempDir,
    paths: RuntimePaths,
    executable: PathBuf,
}

impl Fixture {
    fn new(source: &str, version: &Version) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(base.join("state"), base.join("config")).unwrap();
        fs::create_dir(&paths.state).unwrap();
        fs::write(paths.state.join("binding.json"), "{}").unwrap();
        let root = base.join("cargo");
        fs::create_dir_all(root.join("bin")).unwrap();
        let executable = root.join("bin/quip");
        fs::write(&executable, b"quip").unwrap();
        let fixture = Self {
            temp,
            paths,
            executable,
        };
        fixture.track(source, version);
        fixture
    }

    fn root(&self) -> PathBuf {
        self.executable
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned()
    }

    fn track(&self, source: &str, version: &Version) {
        write_tracker(
            &self.root(),
            &[(
                &format!("quip-cli {version} ({source})"),
                serde_json::json!({ "bins": ["quip"], "profile": "release" }),
            )],
        );
    }

    fn gate(&self, environment: &[(&str, &str)]) -> Option<Launch> {
        self.gate_for(&self.executable, environment)
    }

    fn gate_for(&self, executable: &Path, environment: &[(&str, &str)]) -> Option<Launch> {
        let environment: HashMap<_, _> = environment.iter().copied().collect();
        gate(
            &self.paths,
            &|name| environment.get(name).map(OsString::from),
            executable,
            &current(),
        )
    }
}

#[test]
fn a_crates_io_install_of_the_running_version_checks_and_asks() {
    let fixture = Fixture::new(CRATES_IO, &current());
    let launch = fixture.gate(&[]).unwrap();
    assert!(launch.prompt);
    assert_eq!(launch.install.root, fixture.root());
    assert_eq!(launch.install.launcher, fixture.executable);
    assert_eq!(launch.install.cargo.profile.as_deref(), Some("release"));
    fixture.track(
        "registry+https://github.com/rust-lang/crates.io-index",
        &current(),
    );
    assert!(fixture.gate(&[]).is_some());
}

#[test]
fn opt_outs_turn_off_the_check_and_the_prompt() {
    let fixture = Fixture::new(CRATES_IO, &current());
    for name in [OPT_OUT, "CI"] {
        for value in ["1", "true", "yes"] {
            assert!(fixture.gate(&[(name, value)]).is_none(), "{name}={value}");
        }
        for value in ["", "0", "false", "FALSE"] {
            assert!(fixture.gate(&[(name, value)]).is_some(), "{name}={value}");
        }
    }
}

#[test]
fn the_process_update_now_started_checks_without_asking() {
    let fixture = Fixture::new(CRATES_IO, &current());
    let launch = fixture.gate(&[(UPDATED_FROM, "0.0.1")]).unwrap();
    assert!(!launch.prompt);
}

#[test]
fn the_auto_update_setting_controls_the_check() {
    let fixture = Fixture::new(CRATES_IO, &current());
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let initial = store
        .initialize(Settings {
            auto_update: false,
            ..Settings::default()
        })
        .unwrap();
    assert!(fixture.gate(&[]).is_none());
    store
        .update(
            &initial.stamp,
            Settings {
                auto_update: true,
                ..initial.settings.clone()
            },
        )
        .unwrap();
    assert!(fixture.gate(&[]).is_some());
    // A settings file this build cannot read turns checks off.
    fs::write(
        fixture.paths.config.join("settings.toml"),
        "unknown_key = 1\n",
    )
    .unwrap();
    assert!(fixture.gate(&[]).is_none());
}

#[test]
fn an_unbound_state_directory_stays_empty() {
    let fixture = Fixture::new(CRATES_IO, &current());
    fs::remove_file(fixture.paths.state.join("binding.json")).unwrap();
    assert!(fixture.gate(&[]).is_none());
    assert_eq!(fs::read_dir(&fixture.paths.state).unwrap().count(), 0);
}

#[test]
fn other_installs_never_check() {
    let fixture = Fixture::new(CRATES_IO, &current());
    for source in [
        "git+https://github.com/sam0x17/quip#0000000000000000000000000000000000000001",
        "git+https://github.com/sam0x17/quip?branch=main#0000000000000000000000000000000000000001",
        "path+file:///home/user/quip/crates/quip-cli",
        "registry+file:///srv/registry/index",
        "sparse+https://registry.example.com/index/",
    ] {
        fixture.track(source, &current());
        assert!(fixture.gate(&[]).is_none(), "{source}");
    }
    // A development build copied over a crates.io launcher.
    fixture.track(CRATES_IO, &next());
    assert!(fixture.gate(&[]).is_none());
    fixture.track(CRATES_IO, &current());
    let development = fixture.root().join("bin/quip-dev");
    fs::write(&development, b"quip").unwrap();
    assert!(fixture.gate_for(&development, &[]).is_none());
    fs::remove_file(fixture.root().join(".crates2.json")).unwrap();
    assert!(fixture.gate(&[]).is_none());
    fs::write(fixture.root().join(".crates2.json"), "{").unwrap();
    assert!(fixture.gate(&[]).is_none());
    fixture.track(CRATES_IO, &current());
    assert!(
        fixture
            .gate_for(&fixture.root().join("bin/missing"), &[])
            .is_none()
    );
}

#[test]
fn a_root_this_user_cannot_write_never_checks() {
    let fixture = Fixture::new(CRATES_IO, &current());
    let bin = fixture.root().join("bin");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
    let launch = fixture.gate(&[]);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    // root can write anywhere, so only an unprivileged run can see this.
    if !rustix::process::geteuid().is_root() {
        assert!(launch.is_none());
    }
}

#[test]
fn launchers_resolve_through_symlinks_and_relative_parts() {
    let fixture = Fixture::new(CRATES_IO, &current());
    let elsewhere = fixture.temp.path().join("usr/local/bin");
    fs::create_dir_all(&elsewhere).unwrap();
    symlink(&fixture.executable, elsewhere.join("quip")).unwrap();
    let linked = fixture.gate_for(&elsewhere.join("quip"), &[]).unwrap();
    assert_eq!(linked.install.root, fixture.root());
    let dotted = fixture.root().join("bin/../bin/./quip");
    let resolved = fixture.gate_for(&dotted, &[]).unwrap();
    assert_eq!(resolved.install.root, fixture.root());
    assert!(resolved.install.root.is_absolute());
    // The Git updater publishes a launcher symlinked into the service's
    // generation store. Resolved, it has no tracker beside it.
    let generation = fixture
        .paths
        .config
        .join("service/bin/0123456789abcdef/quip");
    fs::create_dir_all(generation.parent().unwrap()).unwrap();
    fs::write(&generation, b"quip").unwrap();
    fs::remove_file(&fixture.executable).unwrap();
    symlink(&generation, &fixture.executable).unwrap();
    assert!(fixture.gate(&[]).is_none());
}

fn bound_store() -> (tempfile::TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("binding.json"), "{}").unwrap();
    let store = Store::open(temp.path()).unwrap();
    (temp, store)
}

fn index_body(versions: &[&str]) -> Vec<u8> {
    versions
        .iter()
        .map(|version| line(PACKAGE, version, false, None))
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

#[tokio::test]
async fn a_due_refresh_records_the_attempt_the_releases_and_the_compiler() {
    let (_temp, store) = bound_store();
    let (url, heads) = serve(vec![
        response(
            "200 OK",
            "etag: \"one\"\r\n",
            &index_body(&["0.1.0", "0.2.0"]),
        ),
        response("304 Not Modified", "", b""),
    ]);
    let before = quip_runtime::now_ms();
    assert!(
        refresh(&store, &local(&url), async { Some("1.92.0".into()) })
            .await
            .unwrap()
    );
    let cache = store.load();
    assert_eq!(cache.releases.len(), 2);
    assert_eq!(cache.etag.as_deref(), Some("\"one\""));
    assert_eq!(cache.rustc.as_deref(), Some("1.92.0"));
    assert!(cache.attempted_at_ms.unwrap() >= before);
    assert!(cache.checked_at_ms.unwrap() >= before);
    assert!(!heads.recv().unwrap().contains("if-none-match"));
    // Fresh now: no request.
    assert!(!refresh(&store, &local(&url), async { None }).await.unwrap());
    // A day later, the request carries the ETag and a 304 keeps the list.
    store
        .update(|cache| {
            cache.checked_at_ms = Some(before - 25 * 60 * 60 * 1000);
            cache.attempted_at_ms = cache.checked_at_ms;
        })
        .unwrap();
    assert!(refresh(&store, &local(&url), async { None }).await.unwrap());
    assert!(heads.recv().unwrap().contains("if-none-match: \"one\""));
    let cache = store.load();
    assert_eq!(cache.releases.len(), 2);
    assert_eq!(cache.rustc, None);
}

#[tokio::test]
async fn a_failed_refresh_waits_an_hour_and_a_held_lock_skips() {
    let (_temp, store) = bound_store();
    let (url, _heads) = serve(vec![response("503 Service Unavailable", "", b"")]);
    assert!(refresh(&store, &local(&url), async { None }).await.unwrap());
    let cache = store.load();
    assert_eq!(cache.checked_at_ms, None);
    assert!(cache.attempted_at_ms.is_some());
    assert_eq!(
        cache.last_error.as_deref(),
        Some("the index answered HTTP 503")
    );
    assert!(!cache.due(quip_runtime::now_ms()));
    assert!(!refresh(&store, &local(&url), async { None }).await.unwrap());

    let (_temp, store) = bound_store();
    let held = store.try_refresh_lock().unwrap().unwrap();
    assert!(!refresh(&store, &local(&url), async { None }).await.unwrap());
    assert_eq!(store.load(), cache::Cache::default());
    drop(held);
}

/// The launch never waits for the check: the thread starts and returns at
/// once even when the index stalls, and the check times out on its own.
#[test]
fn the_background_check_does_not_hold_up_the_launch() {
    let (temp, store) = bound_store();
    let (url, _heads) = serve(vec![Vec::new()]);
    let url: &'static str = Box::leak(url.into_boxed_str());
    let started = Instant::now();
    let thread = spawn_refresh(store.clone(), temp.path().to_owned(), local(url)).unwrap();
    assert!(started.elapsed() < Duration::from_millis(250));
    thread.join().unwrap();
    assert_eq!(
        store.load().last_error.as_deref(),
        Some("the index request timed out")
    );
}

/// Run by hand once against crates.io: `QUIP_LIVE_INDEX=1 cargo test -p
/// quip-cli live_index -- --ignored`. It sends one GET of the index entry.
#[tokio::test]
#[ignore = "contacts index.crates.io"]
async fn live_index() {
    if std::env::var_os("QUIP_LIVE_INDEX").is_none() {
        return;
    }
    let answer = index::fetch(&index::CRATES_IO, None).await.unwrap();
    match answer {
        index::Answer::Releases { releases, etag } => {
            eprintln!("{} releases, etag {etag:?}", releases.len());
            assert!(
                releases
                    .iter()
                    .all(|release| Version::parse(&release.version).is_ok())
            );
        }
        index::Answer::Missing => eprintln!("quip-cli is not published yet"),
        index::Answer::NotModified => unreachable!("no ETag was sent"),
    }
}
