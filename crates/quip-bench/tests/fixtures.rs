//! Fixture stores: keys, concurrent builders, the guard, and what a run sees
//! when it opens a copy.

use quip_bench::{
    Error,
    daemon::{DaemonProcess, harness_command},
    fixtures::{
        Fixture, FixtureCache, MANIFEST_FORMAT,
        admission::{self, Admission},
    },
    guard::{Guard, HARNESS_MARKER},
    synth::{self, MemorySink, Profile, TAIL_NODES, tail_marker},
};
use quip_runtime::{Client, EnvironmentStore};
use quip_store::{BlobStore, SCHEMA_VERSION, Store};
use quip_test_support::process::ChildGuard;
use quip_types::{
    ClientAction, Command, CommandId, CommandRequest, ContentBlock, NodePayload, ServerResult,
};
use std::{
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Barrier},
    time::Duration,
};

/// A temporary home whose live directories the guard protects, and a cache
/// beside it.
struct Cache {
    _root: tempfile::TempDir,
    home: PathBuf,
    base: PathBuf,
    cache: FixtureCache,
}

/// `PRAGMA user_version` from a journal's header.
fn header_version(journal: &Path) -> u32 {
    let mut header = [0; 64];
    std::fs::File::open(journal)
        .unwrap()
        .read_exact(&mut header)
        .unwrap();
    u32::from_be_bytes(header[60..].try_into().unwrap())
}

/// Files that a schema step saved before it changed a journal.
fn migration_backups(state: &Path) -> Vec<String> {
    std::fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".pre-v"))
        .collect()
}

fn guard(home: &Path) -> Guard {
    Guard::with_home(home, []).unwrap()
}

fn cache() -> Cache {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let home = base.join("home");
    std::fs::create_dir(&home).unwrap();
    let cache = FixtureCache::open(base.join("fixtures"), guard(&home)).unwrap();
    Cache {
        _root: root,
        home,
        base,
        cache,
    }
}

#[test]
fn keys_follow_content_location_and_schema() {
    let cache = cache();
    let tail = cache.cache.key(Profile::Tail, 1).unwrap();
    assert!(tail.starts_with("tail-s1-d"), "{tail}");
    assert!(tail.ends_with(&format!("-j{SCHEMA_VERSION}")), "{tail}");
    assert_eq!(
        tail.len(),
        "tail-s1-d".len() + 12 + 2 + SCHEMA_VERSION.to_string().len()
    );
    assert_eq!(cache.cache.key(Profile::Tail, 1).unwrap(), tail);
    // The tail profile's session depends on the seed even though its tail
    // does not.
    assert_ne!(cache.cache.key(Profile::Tail, 2).unwrap(), tail);
    let small = cache.cache.key(Profile::Small, 1).unwrap();
    assert!(small.starts_with("small-s1-d"));
    let digest = |key: &str| key.split("-d").nth(1).unwrap()[..12].to_owned();
    assert_ne!(digest(&small), digest(&tail));
    // The cwd every session records lives under the cache, so another cache
    // has other keys for the same content.
    let elsewhere =
        FixtureCache::open(cache.base.join("other fixtures"), guard(&cache.home)).unwrap();
    assert_ne!(elsewhere.key(Profile::Tail, 1).unwrap(), tail);
    // So does the window a fixture is admitted against.
    let window = cache.cache.key_at(Profile::Tail, 1, 65_536).unwrap();
    assert_ne!(digest(&window), digest(&tail));
    assert_eq!(
        cache
            .cache
            .key_at(Profile::Tail, 1, synth::MODEL_CONTEXT_TOKENS)
            .unwrap(),
        tail
    );
    let active = cache.cache.key_at(Profile::Active(64_000), 1, 65_536);
    assert!(active.unwrap().starts_with("active@64000-s1-d"));
    // active@N has no default window.
    assert!(cache.cache.key(Profile::Active(64_000), 1).is_err());
}

#[test]
fn a_tail_fixture_opens_from_a_copy_with_its_tail_and_snapshot() {
    let cache = cache();
    let mut fixture = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(fixture.built);
    let manifest = fixture.manifest.clone();
    assert_eq!(manifest.format, MANIFEST_FORMAT);
    assert_eq!(manifest.journal_schema, SCHEMA_VERSION);
    // The journal itself is at the current step, so no command a run sends
    // migrates its copy.
    assert_eq!(header_version(&fixture.journal()), SCHEMA_VERSION);
    assert_eq!(manifest.journal_user_version, SCHEMA_VERSION);
    assert_eq!(manifest.target.nodes, TAIL_NODES + 1);
    let summary = synth::summarize(Profile::Tail, 1).unwrap();
    assert_eq!(
        (&manifest.digest, &manifest.times),
        (&summary.digest, &summary.times)
    );
    assert_eq!(manifest.synth_version, synth::SYNTH_VERSION);
    assert_eq!(manifest.sink_version, synth::SINK_VERSION);
    assert!(manifest.commands as usize > manifest.stats.nodes);
    assert_eq!(
        manifest.project,
        cache
            .cache
            .root()
            .join("cwd")
            .join(fixture.key())
            .join("project dir")
    );

    // The cache holds no binding, write-ahead log or migration backup.
    let names: Vec<_> = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "blobs",
            "cwd-template",
            "environments",
            "journal.sqlite3",
            "manifest.json"
        ],
        "{names:?}"
    );

    let state = cache.base.join("run 1/state");
    let copied = fixture.copy_state(&state).unwrap();
    assert!(copied.join(HARNESS_MARKER).is_file());
    let mut store = Store::open(copied.join("journal.sqlite3")).unwrap();
    let session = store.get_session(manifest.target.session_id).unwrap();
    assert_eq!(session.cwd, manifest.project.to_str().unwrap());
    // The chat archived to activate the schema lists nowhere.
    let listed: Vec<_> = store
        .list_sessions(10)
        .unwrap()
        .into_iter()
        .map(|session| session.id)
        .collect();
    assert_eq!(listed, [manifest.target.session_id]);
    let page = store
        .read_branch(manifest.target.branch_id, None, 100)
        .unwrap();
    assert_eq!(page.len(), 100);
    assert_eq!(page[0].id, manifest.target.head);
    let NodePayload::Message(last) = &page[0].payload else {
        panic!("the tail ends with an answer");
    };
    let ContentBlock::Text { text, .. } = last.content.last().unwrap() else {
        panic!("the answer ends with text");
    };
    assert!(text.ends_with(&tail_marker()));
    let mut memory = MemorySink::new();
    synth::generate(Profile::Tail, 1, &mut memory).unwrap();
    let path = memory.path(manifest.target.session_id);
    let newest: Vec<_> = path
        .iter()
        .rev()
        .take(100)
        .map(|node| (*node).clone())
        .collect();
    assert_eq!(page, newest);

    let blobs = BlobStore::open(copied.join("blobs")).unwrap();
    for blob in memory.blobs.values() {
        blobs.open_reader(&blob.reference).unwrap();
    }
    let environments = EnvironmentStore::open(&copied).unwrap();
    let variables = environments
        .load(session.environment.expect("the target has a snapshot"))
        .unwrap();
    let home = manifest.home.clone().into_os_string();
    assert_eq!(
        variables,
        [
            ("PATH".into(), synth::SNAPSHOT_PATH.into()),
            ("HOME".into(), home)
        ]
    );
    // Archiving needs the last schema step, which the copy already has.
    store
        .execute(
            &CommandRequest {
                step_ms: None,
                id: CommandId::new(),
                command: Command::ArchiveSession {
                    session_id: session.id,
                    expected_revision: session.metadata_revision,
                },
            },
            synth::TAIL_EPOCH_MS * 2,
        )
        .unwrap();
    drop(store);
    assert_eq!(migration_backups(&copied), Vec::<String>::new());
    assert_eq!(
        header_version(&copied.join("journal.sqlite3")),
        SCHEMA_VERSION
    );

    // A second copy needs an empty directory.
    assert!(fixture.copy_state(&state).is_err());

    // The project is a Git checkout on main, and a reset undoes a run's
    // changes.
    let project = fixture.project().to_owned();
    assert_eq!(
        std::fs::read_to_string(project.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\n"
    );
    assert!(project.join(".git/refs/heads/main").is_file());
    std::fs::write(project.join("src/lib.rs"), "changed").unwrap();
    std::fs::write(project.join("new file"), "added").unwrap();
    fixture.reset_cwd().unwrap();
    assert!(
        std::fs::read_to_string(project.join("src/lib.rs"))
            .unwrap()
            .starts_with("pub mod parser;")
    );
    assert!(!project.join("new file").exists());
    assert!(manifest.home.is_dir());

    // A second request finds the fixture.
    let again = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(!again.built);
    assert_eq!(again.manifest, manifest);
}

#[test]
fn a_small_fixture_shares_the_tail() {
    let cache = cache();
    let small = cache.cache.fixture(Profile::Small, 1).unwrap();
    let state = small.copy_state(&cache.base.join("small state")).unwrap();
    assert_eq!(header_version(&small.journal()), SCHEMA_VERSION);
    let store = Store::open(state.join("journal.sqlite3")).unwrap();
    let page = store
        .read_branch(small.manifest.target.branch_id, None, 100)
        .unwrap();
    let mut memory = MemorySink::new();
    synth::generate(Profile::Tail, 1, &mut memory).unwrap();
    let tail = memory.path(memory.sessions[0].id);
    for (stored, generated) in page.iter().zip(tail.iter().rev()) {
        assert_eq!(stored.id, generated.id);
        assert_eq!(stored.payload, generated.payload);
    }
    assert!(small.manifest.target.nominal_tokens > 120_000);
}

#[test]
fn turn_fixtures_are_admitted_when_they_are_built() {
    let cache = cache();
    for (profile, nominal) in [
        (Profile::Tail, 20_000..30_000),
        (Profile::Small, 120_000..130_000),
    ] {
        let fixture = cache.cache.fixture(profile, 1).unwrap();
        let admission: &Admission = fixture.manifest.admission.as_ref().unwrap();
        assert_eq!(admission.window, synth::MODEL_CONTEXT_TOKENS);
        assert_eq!(admission.trigger, 983_040);
        assert_eq!(admission.limit, 983_040 - 19_660);
        assert!(nominal.contains(&admission.nominal_tokens), "{admission:?}");
        assert!(admission.fixed_tokens > 0);
        assert!(admission.messages > 0 && admission.request_messages > 0);
        assert_eq!(
            admission.margin(),
            admission.limit - admission.nominal_tokens - admission.fixed_tokens
        );
        // The check leaves nothing behind in the fixture's journal.
        let mut journal = fixture.journal().into_os_string();
        journal.push("-wal");
        assert!(!Path::new(&journal).exists());
    }
    // Profiles no turn scenario runs on are not admitted.
    let tiny = cache.cache.fixture(Profile::Tiny, 1).unwrap();
    assert_eq!(tiny.manifest.admission, None);
}

#[test]
fn admission_names_the_profile_seed_check_and_margin() {
    let cache = cache();
    let tail = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let state = tail.copy_state(&cache.base.join("tail state")).unwrap();
    let target = &tail.manifest.target;
    // A 32,768-token window compacts at 24,576 tokens, below the tail.
    let error = admission::admit(&state, Profile::Tail, 1, target, 32_768)
        .unwrap_err()
        .to_string();
    for part in [
        "tail seed 1",
        "compaction trigger",
        "24576-token trigger of a 32768-token window",
        "by ",
    ] {
        assert!(error.contains(part), "{error}");
    }
    // A branch the journal does not hold fails to load.
    let mut missing = target.clone();
    missing.branch_id = quip_types::BranchId::new();
    let error = admission::admit(
        &state,
        Profile::Tail,
        1,
        &missing,
        synth::MODEL_CONTEXT_TOKENS,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("tail seed 1 fails admission at load_context"),
        "{error}"
    );
    // A window too small for any policy.
    let error = admission::admit(&state, Profile::Tail, 1, target, 1)
        .unwrap_err()
        .to_string();
    assert!(error.contains("at compaction policy"), "{error}");
}

#[test]
fn active_fixtures_are_admitted_against_the_window_they_name() {
    let cache = cache();
    let profile = Profile::Active(Profile::MIN_ACTIVE);
    // A live chat's ceiling, which only the caller knows, has no default.
    let error = cache.cache.fixture(profile, 1).unwrap_err().to_string();
    assert!(error.contains("--context-tokens"), "{error}");
    // A 65,536-token window compacts at 49,152 tokens, above the context.
    let fixture = cache.cache.fixture_at(profile, 1, 65_536).unwrap();
    assert!(fixture.built);
    let admission = fixture.manifest.admission.as_ref().unwrap();
    assert_eq!((admission.window, admission.trigger), (65_536, 49_152));
    assert!(admission.nominal_tokens + admission.fixed_tokens <= admission.limit);
    assert!(!cache.cache.fixture_at(profile, 1, 65_536).unwrap().built);
    // Linux's default 32,768-token ceiling compacts at 24,576 tokens, below
    // the smallest active@N, so that fixture is refused, not admitted at a
    // larger window.
    let error = cache
        .cache
        .fixture_at(profile, 1, 32_768)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("active@32000 seed 1 fails admission at compaction trigger"),
        "{error}"
    );
    assert!(error.contains("of a 32768-token window"), "{error}");
    // A profile that no turn scenario runs on takes no window.
    let error = cache
        .cache
        .fixture_at(Profile::Tiny, 1, 65_536)
        .unwrap_err();
    assert!(error.to_string().contains("admitted against no window"));
}

#[test]
fn a_fixture_from_before_admission_is_built_again() {
    let cache = cache();
    let first = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let manifest = first.directory.join("manifest.json");
    drop(first);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("admission");
    std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    let rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(rebuilt.built && rebuilt.manifest.admission.is_some());
    drop(rebuilt);
    // A manifest admitted against another window is not admitted against
    // this one.
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    value["admission"]["window"] = 2_000_000.into();
    std::fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
    let rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(rebuilt.built);
    let admission = rebuilt.manifest.admission.as_ref().unwrap();
    assert_eq!(admission.window, synth::MODEL_CONTEXT_TOKENS);
}

#[test]
fn a_damaged_fixture_is_rebuilt() {
    let cache = cache();
    let first = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let directory = first.directory.clone();
    let manifest = first.manifest.clone();
    drop(first);
    std::fs::write(directory.join("manifest.json"), "{").unwrap();
    let rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(rebuilt.built);
    assert_eq!(rebuilt.manifest.digest, manifest.digest);
    drop(rebuilt);
    // A journal at an earlier schema step.
    let mut journal = std::fs::OpenOptions::new()
        .write(true)
        .open(directory.join("journal.sqlite3"))
        .unwrap();
    journal.seek(SeekFrom::Start(60)).unwrap();
    journal.write_all(&1u32.to_be_bytes()).unwrap();
    drop(journal);
    let rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
    assert!(rebuilt.built);
    assert_eq!(header_version(&rebuilt.journal()), SCHEMA_VERSION);
    drop(rebuilt);
    // A journal cut short after its header, as by an interrupted copy or a
    // full disk, or one that grew.
    for length in [4_096, manifest.journal_bytes + 4_096] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(directory.join("journal.sqlite3"))
            .unwrap()
            .set_len(length)
            .unwrap();
        let rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
        assert!(rebuilt.built, "{length} bytes");
        assert_eq!(rebuilt.manifest.journal_bytes, manifest.journal_bytes);
    }
    std::fs::write(directory.join("journal.sqlite3"), "not a journal").unwrap();
    assert!(cache.cache.fixture(Profile::Tail, 1).unwrap().built);
    let forced = cache.cache.rebuild(Profile::Tail, 1).unwrap();
    assert!(forced.built);
    assert!(!cache.cache.fixture(Profile::Tail, 1).unwrap().built);
}

#[test]
fn a_manifest_cannot_point_a_reset_elsewhere() {
    let cache = cache();
    let first = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let directory = first.directory.clone();
    let manifest = first.manifest.clone();
    drop(first);
    let victim = cache.base.join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::fs::write(victim.join("keep"), "keep").unwrap();
    let moved = [
        quip_bench::fixtures::Manifest {
            project: victim.clone(),
            ..manifest.clone()
        },
        quip_bench::fixtures::Manifest {
            home: victim.clone(),
            ..manifest.clone()
        },
    ];
    for moved in moved {
        std::fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec(&moved).unwrap(),
        )
        .unwrap();
        let mut rebuilt = cache.cache.fixture(Profile::Tail, 1).unwrap();
        assert!(rebuilt.built);
        assert_eq!(rebuilt.manifest, manifest);
        rebuilt.reset_cwd().unwrap();
        assert!(victim.join("keep").is_file());
    }
}

#[test]
fn concurrent_threads_build_one_fixture() {
    let cache = cache();
    let barrier = Arc::new(Barrier::new(2));
    let builders: Vec<_> = (0..2)
        .map(|_| {
            let cache = cache.cache.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let fixture: Fixture = cache.fixture(Profile::Tail, 1).unwrap();
                (fixture.built, fixture.manifest)
            })
        })
        .collect();
    let results: Vec<_> = builders
        .into_iter()
        .map(|builder| builder.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|(built, _)| *built).count(), 1);
    assert_eq!(results[0].1, results[1].1);
}

const BUILDER_ROOT: &str = "QUIP_BENCH_TEST_FIXTURE_ROOT";
const BUILDER_HOME: &str = "QUIP_BENCH_TEST_FIXTURE_HOME";

quip_test_support::helper!(fixture_builder_process, {
    let root = std::env::var_os(BUILDER_ROOT).unwrap();
    let home = PathBuf::from(std::env::var_os(BUILDER_HOME).unwrap());
    let cache = FixtureCache::open(root, guard(&home)).unwrap();
    let fixture = cache.fixture(Profile::Tail, 1).unwrap();
    println!("built={}", fixture.built);
});

#[test]
fn concurrent_processes_build_one_fixture() {
    let cache = cache();
    let builders: Vec<_> = (0..2)
        .map(|_| {
            ChildGuard::spawn(
                quip_test_support::reexec!(fixture_builder_process)
                    .env(BUILDER_ROOT, cache.cache.root())
                    .env(BUILDER_HOME, &cache.home)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
            )
            .unwrap()
        })
        .collect();
    let mut built = 0;
    for mut builder in builders {
        let mut output = String::new();
        std::io::Read::read_to_string(&mut builder.stdout().unwrap(), &mut output).unwrap();
        let status = builder.wait_within(Duration::from_secs(120));
        assert!(status.success(), "builder failed: {status}");
        assert!(output.contains("built="), "the helper ran: {output}");
        built += usize::from(output.contains("built=true"));
    }
    assert_eq!(built, 1);
    let entries = std::fs::read_dir(cache.cache.root()).unwrap().count();
    // The fixture, its lock and the cwd directory; no staging directory.
    assert_eq!(entries, 3);
}

#[test]
fn the_guard_keeps_caches_and_copies_out_of_live_installations() {
    let cache = cache();
    let live = cache.home.join(".local/share/quip");
    let refused = |result: Result<_, Error>| {
        assert!(matches!(result, Err(Error::Refused(_))), "{result:?}");
    };
    refused(FixtureCache::open(live.join("fixtures"), guard(&cache.home)).map(|_| ()));
    refused(FixtureCache::open(cache.home.join(".quip"), guard(&cache.home)).map(|_| ()));
    assert!(!live.exists(), "nothing was created");
    let fixture = cache.cache.fixture(Profile::Tail, 1).unwrap();
    refused(fixture.copy_state(&live).map(|_| ()));
    refused(
        fixture
            .copy_state(&cache.home.join(".strapon/state"))
            .map(|_| ()),
    );
    let foreign = cache.base.join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::write(foreign.join("binding.json"), "{}").unwrap();
    refused(fixture.copy_state(&foreign).map(|_| ()));
    let managed = cache.base.join("managed");
    std::fs::create_dir_all(managed.join("service")).unwrap();
    std::fs::write(managed.join("service/owner.json"), "{}").unwrap();
    refused(fixture.copy_state(&managed.join("state")).map(|_| ()));
}

#[test]
fn the_daemon_command_serves_a_copied_fixture_bound_to_its_new_location() {
    let cache = cache();
    let fixture = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let target = fixture.manifest.target.clone();
    let quip_perf = Path::new(env!("CARGO_BIN_EXE_quip-perf"));
    let daemon = DaemonProcess::start(quip_perf, &fixture).unwrap();
    let paths = daemon.paths().clone();
    // The binding names the copy, and the cache still holds none.
    let binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(paths.state.join("binding.json")).unwrap()).unwrap();
    assert_eq!(binding["state"], paths.state.to_str().unwrap());
    assert_eq!(binding["config"], paths.config.to_str().unwrap());
    assert!(paths.state.join(HARNESS_MARKER).is_file());
    assert!(!fixture.directory.join("binding.json").exists());

    // The daemon, in a process of its own, serves the fixture's history.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let page = runtime.block_on(async {
        let mut client = Client::connect(&paths).await.unwrap();
        let bound = client
            .request(ClientAction::BindSession {
                session_id: target.session_id,
            })
            .await
            .unwrap();
        assert!(
            matches!(&bound, ServerResult::BoundSession { session, ephemeral: false }
                if session.id == target.session_id),
            "{bound:?}"
        );
        match client
            .request(ClientAction::ReadBranch {
                branch_id: target.branch_id,
                before: None,
                limit: 100,
                compact: false,
            })
            .await
            .unwrap()
        {
            ServerResult::Nodes(nodes) => nodes,
            other => panic!("ReadBranch answered {other:?}"),
        }
    });
    assert_eq!(page.len(), 100);
    assert_eq!(page[0].id, target.head);
    assert_ne!(daemon.id(), std::process::id());

    // Closing its input stops it, and its private root goes with it.
    let status = daemon.stop().unwrap();
    assert!(status.success(), "{status}");
    assert!(runtime.block_on(Client::connect(&paths)).is_err());
}

#[test]
fn the_daemon_command_creates_a_private_config_directory_for_a_copy() {
    let cache = cache();
    let fixture = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let dirs = quip_test_support::dirs::RuntimeDirs::new("perf");
    fixture.copy_state(&dirs.state).unwrap();
    let config = dirs.path().join("new/config");
    let quip_perf = Path::new(env!("CARGO_BIN_EXE_quip-perf"));
    let mut child = harness_command(quip_perf)
        .arg("__daemon")
        .arg("--state-dir")
        .arg(&dirs.state)
        .arg("--config-dir")
        .arg(&config)
        .arg("--until-stdin-closes")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(first.trim_end(), "ready", "{stderr}");
    assert!(output.status.success(), "{stderr}");
    for directory in [dirs.path().join("new"), config] {
        let mode = std::fs::metadata(&directory).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
    }
    // The copy was adopted, not replaced by an empty journal.
    assert!(dirs.state.join("binding.json").is_file());
    assert!(dirs.state.join(HARNESS_MARKER).is_file());
    let store = Store::open(dirs.state.join("journal.sqlite3")).unwrap();
    let target = &fixture.manifest.target;
    assert_eq!(
        store.get_branch(target.branch_id).unwrap().head,
        Some(target.head)
    );
}

#[test]
fn a_headless_client_attaches_through_the_daemon_and_draws_the_tail() {
    struct Marker<'a>(&'a str, bool);
    impl quip_tui::bench::Hooks for Marker<'_> {
        fn before_worker(&mut self) {
            self.1 = true;
        }
        fn after_frame(&mut self, chat: &quip_tui::bench::HeadlessChat) -> bool {
            chat.screen_contains(self.0)
        }
    }
    let cache = cache();
    let fixture = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let target = fixture.manifest.target.clone();
    let quip_perf = Path::new(env!("CARGO_BIN_EXE_quip-perf"));
    let daemon = DaemonProcess::start(quip_perf, &fixture).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut hooks = Marker(&target.marker, false);
    let (chat, marks) = runtime
        .block_on(quip_tui::bench::attach_headless(
            daemon.paths().clone(),
            target.session_id,
            120,
            40,
            &mut hooks,
            Duration::from_secs(30),
        ))
        .unwrap();
    assert!(hooks.1);
    assert_eq!(chat.size(), (120, 40));
    let screen = chat.screen();
    assert!(screen.contains(&target.marker), "{screen}");
    // The footer names the fixture's project and the synthetic model.
    assert!(screen.contains("project di"), "{screen}");
    assert!(marks.frames >= 1 && marks.updates >= 1);
    // The attach delivered the newest page and nothing older.
    assert_eq!(marks.nodes, 100);
    assert!(marks.node_bytes > 0);
    assert!(marks.first_frame.is_some_and(|first| first <= marks.done));
}
