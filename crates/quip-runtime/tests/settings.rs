#![cfg(feature = "server")]

use quip_runtime::{
    AuthReference, CredentialMode, ExecutionConfig, ExecutionSettings, ExternalQwenSettings,
    MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, RetryPolicy, RetrySettings,
    Settings, SettingsError, SettingsStore,
};
use quip_types::{CommandId, DaemonIdentity};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    num::NonZeroU32,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Barrier},
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("configuration with spaces");
        Self { root, directory }
    }

    fn store(&self) -> SettingsStore {
        SettingsStore::open(&self.directory).unwrap()
    }

    fn settings(&self) -> PathBuf {
        self.directory.join("settings.toml")
    }

    fn lock(&self) -> PathBuf {
        self.directory.join("settings.lock")
    }
}

fn private_file(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

fn permissions(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn external(auth: Option<AuthReference>) -> Settings {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            auth,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
}

fn private_directory(path: &Path) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    fs::canonicalize(path).unwrap()
}

fn identity(state: &Path, config: &Path) -> DaemonIdentity {
    DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: fs::canonicalize(state).unwrap(),
        config_dir: fs::canonicalize(config).unwrap(),
        executable: std::env::current_exe().unwrap(),
        service_id: Some("settings-test-service".into()),
    }
}

fn assert_credential_rejected(settings: &Settings, marker: &str) {
    let error = match settings
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Service)
    {
        Err(error) => error,
        Ok(_) => panic!("invalid credential was accepted"),
    };
    for rendered in [error.to_string(), format!("{error:?}")] {
        assert!(!rendered.contains(marker), "credential leaked in an error");
    }
}

#[test]
fn reading_a_missing_store_does_not_create_configuration_or_locks() {
    let fixture = Fixture::new();
    let store = fixture.store();
    assert!(matches!(store.load(), Err(SettingsError::Missing)));
    assert!(!fixture.directory.exists());
    assert_eq!(fs::read_dir(fixture.root.path()).unwrap().count(), 0);
}

#[test]
fn initialization_is_private_and_never_replaces_existing_settings() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    assert_eq!(initial.settings.schema_version, 1);
    assert_eq!(initial.settings.revision, 0);
    assert_eq!(initial.stamp.revision, 0);
    assert!(!initial.stamp.digest.is_empty());
    assert!(matches!(
        initial.settings.execution,
        ExecutionSettings::JournalOnly
    ));
    assert!(initial.settings.system_prompt.is_empty());
    assert_eq!(permissions(&fixture.directory), 0o700);
    assert_eq!(permissions(&fixture.settings()), 0o600);
    assert_eq!(permissions(&fixture.lock()), 0o600);
    let before = fs::read(fixture.settings()).unwrap();
    let replacement = Settings {
        system_prompt: "must not replace the first writer".into(),
        ..Settings::default()
    };
    assert!(matches!(
        store.initialize(replacement),
        Err(SettingsError::AlreadyExists)
    ));
    assert_eq!(fs::read(fixture.settings()).unwrap(), before);
    assert_eq!(store.load().unwrap().toml.as_bytes(), before);
}

#[test]
fn loading_existing_settings_does_not_create_a_missing_lock() {
    let fixture = Fixture::new();
    let store = fixture.store();
    store.initialize(Settings::default()).unwrap();
    fs::remove_file(fixture.lock()).unwrap();
    assert!(store.load().is_ok());
    assert!(!fixture.lock().exists());
}

#[test]
fn stale_revision_and_manual_edits_cannot_be_overwritten() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let mut changed = initial.settings.clone();
    changed.system_prompt = "first committed edit".into();
    let first = store.update(&initial.stamp, changed).unwrap();
    assert_eq!(first.stamp.revision, initial.stamp.revision + 1);
    assert!(matches!(
        store.update(&initial.stamp, initial.settings),
        Err(SettingsError::Conflict)
    ));
    assert!(matches!(
        store.update_document(&initial.stamp, &initial.toml),
        Err(SettingsError::Conflict)
    ));

    let manual = format!("# Edited outside quip; retain this note.\n{}", first.toml);
    fs::write(fixture.settings(), &manual).unwrap();
    let reread = store.load().unwrap();
    assert_eq!(reread.stamp.revision, first.stamp.revision);
    assert_ne!(reread.stamp.digest, first.stamp.digest);
    assert!(matches!(
        store.update(&first.stamp, first.settings),
        Err(SettingsError::Conflict)
    ));
    assert!(matches!(
        store.update_document(&first.stamp, &first.toml),
        Err(SettingsError::Conflict)
    ));
    assert_eq!(fs::read_to_string(fixture.settings()).unwrap(), manual);

    let mut accepted = reread.settings;
    accepted.system_prompt = "edit based on the current document".into();
    let saved = store.update(&reread.stamp, accepted).unwrap();
    assert_eq!(saved.stamp.revision, first.stamp.revision + 1);
    assert!(
        saved
            .toml
            .contains("# Edited outside quip; retain this note.")
    );
    assert_eq!(permissions(&fixture.settings()), 0o600);
}

#[test]
fn concurrent_updates_have_exactly_one_winner() {
    let fixture = Fixture::new();
    let initial = fixture.store().initialize(Settings::default()).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = ["first writer", "second writer"]
        .into_iter()
        .map(|prompt| {
            let directory = fixture.directory.clone();
            let stamp = initial.stamp.clone();
            let mut settings = initial.settings.clone();
            settings.system_prompt = prompt.into();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = SettingsStore::open(directory).unwrap();
                barrier.wait();
                (prompt, store.update(&stamp, settings))
            })
        })
        .collect();
    let results: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(
        results.iter().filter(|(_, result)| result.is_ok()).count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|(_, result)| matches!(result, Err(SettingsError::Conflict)))
            .count(),
        1
    );
    let winner = results.iter().find(|(_, result)| result.is_ok()).unwrap().0;
    let saved = fixture.store().load().unwrap();
    assert_eq!(saved.settings.system_prompt, winner);
    assert_eq!(saved.stamp.revision, initial.stamp.revision + 1);
}

struct WriterProcess(Child);

impl Drop for WriterProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn settings_lock_excludes_writers_in_another_process() {
    let fixture = Fixture::new();
    let initial = fixture.store().initialize(Settings::default()).unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.lock())
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let ready = fixture.root.path().join("writer ready");
    let mut writer = WriterProcess(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "settings_writer_process"])
            .env("STRAPON_SETTINGS_TEST_DIRECTORY", &fixture.directory)
            .env("STRAPON_SETTINGS_TEST_READY", &ready)
            .env(
                "STRAPON_SETTINGS_TEST_STAMP",
                serde_json::to_string(&initial.stamp).unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    writer.0.stdin.take().unwrap().write_all(b"x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            writer.0.try_wait().unwrap().is_none(),
            "writer exited early"
        );
        assert!(Instant::now() < deadline, "writer did not reach its update");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        writer.0.try_wait().unwrap().is_none(),
        "writer ignored the other process's settings lock"
    );
    assert_eq!(fixture.store().load().unwrap().stamp, initial.stamp);
    drop(lock);

    let status = loop {
        if let Some(status) = writer.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "writer remained blocked after unlock"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "writer failed: {status}");
    let saved = fixture.store().load().unwrap();
    assert_eq!(saved.settings.system_prompt, "cross-process writer");
    assert_eq!(saved.stamp.revision, initial.stamp.revision + 1);
}

#[test]
#[ignore = "launched by settings_lock_excludes_writers_in_another_process"]
fn settings_writer_process() {
    let directory = std::env::var_os("STRAPON_SETTINGS_TEST_DIRECTORY").unwrap();
    let ready = PathBuf::from(std::env::var_os("STRAPON_SETTINGS_TEST_READY").unwrap());
    let stamp =
        serde_json::from_str(&std::env::var("STRAPON_SETTINGS_TEST_STAMP").unwrap()).unwrap();
    let store = SettingsStore::open(directory).unwrap();
    let mut settings = store.load().unwrap().settings;
    settings.system_prompt = "cross-process writer".into();
    let mut gate = [0];
    std::io::stdin().read_exact(&mut gate).unwrap();
    private_file(&ready, b"ready");
    store.update(&stamp, settings).unwrap();
}

#[test]
fn document_comments_survive_typed_updates() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let mut document = String::from("# Local policy for this machine.\n");
    for line in initial.toml.lines() {
        document.push_str(line);
        if line.starts_with("system_prompt =") {
            document.push_str(" # Keep prompt policy here.");
        }
        document.push('\n');
    }
    document.push_str("\n# End of local settings.\n");
    let edited = store.update_document(&initial.stamp, &document).unwrap();
    let mut settings = edited.settings;
    settings.system_prompt = "Use café names.\nQuote \"literal\" values and \\ paths.".into();
    let updated = store.update(&edited.stamp, settings).unwrap();
    for comment in [
        "# Local policy for this machine.",
        "# Keep prompt policy here.",
        "# End of local settings.",
    ] {
        assert!(updated.toml.contains(comment), "lost comment: {comment}");
    }
    assert_eq!(
        store.load().unwrap().settings.system_prompt,
        "Use café names.\nQuote \"literal\" values and \\ paths."
    );
}

#[test]
fn job_reminders_default_to_thirty_minutes_and_apply_to_the_next_decision() {
    use quip_runtime::settings::{AgentsRead, ApplyClass, SettingsChange, apply};
    use quip_types::AgentSettings;

    const PATH: &str = "agents.job_reminder_minutes";
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let legacy: AgentSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(initial.settings.agents, legacy);
    assert_eq!(legacy.job_reminder_minutes, 30);
    assert!(
        serde_json::to_value(legacy)
            .unwrap()
            .get("job_reminder_minutes")
            .is_none()
    );
    for invalid in ["-1", "1.5", "65536", "false"] {
        assert!(initial.preview_set(PATH, Some(invalid)).is_err());
    }

    let mut before = initial;
    for minutes in [0u16, 7, u16::MAX, 30] {
        let after = store
            .set(&before.stamp, PATH, Some(&minutes.to_string()))
            .unwrap();
        assert_eq!(after.toml.contains("job_reminder_minutes"), minutes != 30);
        assert!(
            matches!(store.load_agents(), AgentsRead::Ready { tables, .. }
            if tables.agents.job_reminder_minutes == minutes)
        );
        let saved = serde_json::to_value(after.settings.agents).unwrap();
        assert_eq!(
            serde_json::from_value::<AgentSettings>(saved)
                .unwrap()
                .job_reminder_minutes,
            minutes
        );
        assert_eq!(
            apply::changes(&before.settings, &after.settings).unwrap(),
            [SettingsChange {
                path: PATH.into(),
                class: ApplyClass::NextUse
            }]
        );
        before = after;
    }
}

#[test]
fn side_agent_encouragement_defaults_on_and_applies_without_a_restart() {
    use quip_runtime::settings::{AgentsRead, ApplyClass, SettingsChange, apply};
    use quip_types::AgentSettings;

    const PATH: &str = "agents.encourage_side_agents";
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    assert!(initial.settings.agents.encourage_side_agents);
    let legacy = store
        .update_document(
            &initial.stamp,
            &format!("{}\n[agents]\nmax_depth = 3\n", initial.toml),
        )
        .unwrap();
    let json: AgentSettings = serde_json::from_str(r#"{"max_depth":3}"#).unwrap();
    assert!(json.encourage_side_agents);
    assert_eq!(legacy.settings.agents, json);
    assert!(
        serde_json::to_value(json)
            .unwrap()
            .get("encourage_side_agents")
            .is_none()
    );
    assert!(legacy.preview_set(PATH, Some("1")).is_err());

    let off = store.set(&legacy.stamp, PATH, Some("false")).unwrap();
    assert!(off.toml.contains("encourage_side_agents = false"));
    assert!(
        matches!(store.load_agents(), AgentsRead::Ready { tables, .. } if !tables.agents.encourage_side_agents)
    );
    let saved = serde_json::to_value(off.settings.agents).unwrap();
    assert_eq!(
        serde_json::from_value::<AgentSettings>(saved).unwrap(),
        off.settings.agents
    );

    let restored = store.set(&off.stamp, PATH, Some("true")).unwrap();
    assert!(!restored.toml.contains("encourage_side_agents"));
    assert_eq!(restored.settings.agents, json);
    for (before, after) in [
        (&legacy.settings, &off.settings),
        (&off.settings, &restored.settings),
    ] {
        let changes = apply::changes(before, after).unwrap();
        assert_eq!(
            changes,
            [SettingsChange {
                path: PATH.into(),
                class: ApplyClass::NextUse
            }]
        );
        assert!(apply::applies_live(&changes[0], false));
        assert!(apply::restart_pending(before, after).unwrap().is_empty());
    }
}

#[test]
fn agent_permission_edits_preserve_explicit_defaults_and_table_formatting() {
    for agents in [
        "
# Local limits
[agents] # retain this header
max_fan_out = 0x4 # slots

[agents.permissions] # capabilities
files = 'read_write'
shell = true
# Browser policy
browser = true # local override
spawn = true
",
        "\n# Local limits\nagents = { max_fan_out = 0x4, permissions = { files = 'read_write', \
         shell = true, browser = true, spawn = true } } # local override\n",
    ] {
        let fixture = Fixture::new();
        let store = fixture.store();
        let initial = store.initialize(Settings::default()).unwrap();
        let document = format!(
            "schema_version = 1\nrevision = 0\nexecution = {{ mode = 'journal_only' }} # backend\n{agents}"
        );
        let baseline = store.update_document(&initial.stamp, &document).unwrap();
        let mut settings = baseline.settings.clone();
        settings.agents.permissions.browser = false;
        let changed = store.update(&baseline.stamp, settings).unwrap();
        assert_eq!(
            changed.toml,
            baseline
                .toml
                .replace("revision = 1", "revision = 2")
                .replace("browser = true", "browser = false")
        );
        let restored = store.update(&changed.stamp, baseline.settings).unwrap();
        assert_eq!(
            restored.toml,
            baseline.toml.replace("revision = 1", "revision = 3")
        );
    }
}

#[test]
fn omitted_agent_defaults_survive_unrelated_edits_and_accept_a_permission_change() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let mut settings = initial.settings;
    settings.system_prompt = "local prompt".into();
    let baseline = store.update(&initial.stamp, settings.clone()).unwrap();
    assert!(
        !baseline
            .toml
            .parse::<toml_edit::DocumentMut>()
            .unwrap()
            .contains_key("agents")
    );
    settings.agents.permissions.browser = false;
    let changed = store.update(&baseline.stamp, settings).unwrap();
    assert!(!changed.settings.agents.permissions.browser);
    let restored = store
        .update(&changed.stamp, baseline.settings.clone())
        .unwrap();
    assert_eq!(restored.settings.agents, baseline.settings.agents);
    assert_eq!(
        restored.settings.system_prompt,
        baseline.settings.system_prompt
    );
}

#[test]
fn managed_os_reserve_defaults_and_overrides_follow_the_backend() {
    for (execution, default) in [
        (ExecutionSettings::ManagedLlamaCpp(Default::default()), 0),
        (
            ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/python".into())),
            25,
        ),
    ] {
        let mut settings = Settings {
            execution,
            ..Settings::default()
        };
        let base = settings.to_toml().unwrap();
        assert!(!base.contains("os_reserve_percent"));
        settings = Settings::from_toml(&base).unwrap();
        let reserve = |settings: &Settings| match &settings.execution {
            ExecutionSettings::ManagedLlamaCpp(linux) => linux.os_reserve_percent,
            ExecutionSettings::ManagedOmlx(mac) => mac.os_reserve_percent,
            _ => unreachable!(),
        };
        assert_eq!(reserve(&settings), default);
        for value in [0, 10, 25, 99, 100] {
            match &mut settings.execution {
                ExecutionSettings::ManagedLlamaCpp(linux) => linux.os_reserve_percent = value,
                ExecutionSettings::ManagedOmlx(mac) => mac.os_reserve_percent = value,
                _ => unreachable!(),
            }
            if value == 100 {
                assert!(settings.validate().is_err());
                continue;
            }
            let encoded = settings.to_toml().unwrap();
            assert_eq!(encoded.contains("os_reserve_percent"), value != default);
            assert_eq!(reserve(&Settings::from_toml(&encoded).unwrap()), value);
        }
    }
}

#[test]
fn the_linux_output_limit_follows_the_launched_context_unless_pinned() {
    use quip_runtime::settings::ManagedLlamaSettings;
    let automatic = ManagedLlamaSettings::default();
    // An eighth of the context, as a request at that ceiling reserves.
    for (context, output) in [
        (16_384, 2_048),
        (32_768, 4_096),
        (184_320, 23_040),
        (262_144, 32_768),
        (1_048_576, 32_768),
    ] {
        assert_eq!(automatic.output_tokens_for(context), output, "{context}");
    }
    // An explicit output limit wins at every context it fits.
    let pinned = ManagedLlamaSettings {
        output_tokens: Some(1_024),
        ..ManagedLlamaSettings::default()
    };
    for context in [16_384, 184_320, 1_048_576] {
        assert_eq!(pinned.output_tokens_for(context), 1_024);
    }
    // A pin the launched context cannot hold gives way so the engine starts.
    let large = ManagedLlamaSettings {
        output_tokens: Some(20_000),
        ..ManagedLlamaSettings::default()
    };
    assert_eq!(large.output_tokens_for(32_768), 20_000);
    assert_eq!(large.output_tokens_for(16_384), 2_048);
    // Validation still checks a pin against the configured context.
    let settings = |managed| Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(managed),
        ..Settings::default()
    };
    assert!(settings(large).validate().is_ok());
    assert!(
        settings(ManagedLlamaSettings {
            output_tokens: Some(32_768),
            ..ManagedLlamaSettings::default()
        })
        .validate()
        .is_err()
    );
}

#[test]
fn linux_capacities_follow_the_shipped_default_unless_saved_explicitly() {
    use quip_runtime::settings::ManagedLlamaSettings;
    let managed = |settings: &Settings| match &settings.execution {
        ExecutionSettings::ManagedLlamaCpp(managed) => managed.clone(),
        _ => panic!("expected managed Linux"),
    };
    // The launch limits at the configured context.
    let capacity = |settings: &Settings| {
        let managed = managed(settings);
        let context = managed.configured_context_tokens();
        (context, managed.output_tokens_for(context))
    };
    let pins = |settings: &Settings| {
        let managed = managed(settings);
        (managed.context_tokens, managed.output_tokens)
    };
    let execution_keys = |toml: &str| {
        let document: toml_edit::DocumentMut = toml.parse().unwrap();
        document["execution"]
            .as_table()
            .unwrap()
            .iter()
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>()
    };
    let fixture = Fixture::new();
    let store = fixture.store();
    let created = store
        .initialize(Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
            ..Settings::default()
        })
        .unwrap();
    // New installations save no capacity the user did not choose.
    let keys = execution_keys(&created.toml);
    assert!(!keys.contains(&"context_tokens".to_owned()), "{keys:?}");
    assert!(!keys.contains(&"output_tokens".to_owned()), "{keys:?}");
    assert_eq!(capacity(&created.settings), (32_768, 4_096));
    assert_eq!(pins(&created.settings), (None, None));

    // Earlier releases saved the old default explicitly. Typed updates, which
    // setup also uses, keep it and its comment.
    let legacy = created.toml.replace(
        "[execution]\n",
        "[execution]\ncontext_tokens = 8192 # saved by setup\noutput_tokens = 1024\n",
    );
    let legacy = store.update_document(&created.stamp, &legacy).unwrap();
    assert_eq!(capacity(&legacy.settings), (8_192, 1_024));
    assert_eq!(pins(&legacy.settings), (Some(8_192), Some(1_024)));
    let mut settings = legacy.settings.clone();
    settings.system_prompt = "unrelated edit".into();
    let updated = store.update(&legacy.stamp, settings).unwrap();
    assert!(
        updated
            .toml
            .contains("context_tokens = 8192 # saved by setup")
    );
    assert!(updated.toml.contains("output_tokens = 1024"));
    assert_eq!(capacity(&updated.settings), (8_192, 1_024));

    // Removing the value, as the setup notice explains, adopts the default.
    let adopted = updated
        .toml
        .replace("context_tokens = 8192 # saved by setup\n", "");
    let adopted = store.update_document(&updated.stamp, &adopted).unwrap();
    assert_eq!(capacity(&adopted.settings), (32_768, 1_024));
    assert_eq!(pins(&adopted.settings), (None, Some(1_024)));

    // An explicit choice equal to today's default stays in the file.
    let pinned = adopted
        .toml
        .replace("[execution]\n", "[execution]\ncontext_tokens = 32768\n");
    let pinned = store.update_document(&adopted.stamp, &pinned).unwrap();
    let mut settings = pinned.settings.clone();
    settings.system_prompt = "another edit".into();
    let updated = store.update(&pinned.stamp, settings).unwrap();
    assert!(updated.toml.contains("context_tokens = 32768"));
    assert_eq!(pins(&updated.settings), (Some(32_768), Some(1_024)));

    // Typed settings serialize only the pins they hold.
    let mut typed = managed(&updated.settings);
    typed.output_tokens = None;
    let encoded = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(typed),
        ..Settings::default()
    }
    .to_toml()
    .unwrap();
    let keys = execution_keys(&encoded);
    assert!(keys.contains(&"context_tokens".to_owned()), "{keys:?}");
    assert!(!keys.contains(&"output_tokens".to_owned()), "{keys:?}");
    let decoded = Settings::from_toml(&encoded).unwrap();
    assert_eq!(pins(&decoded), (Some(32_768), None));

    // The struct still rejects keys it does not know.
    let unknown = encoded.replace("[execution]\n", "[execution]\ncontext_pin = 4096\n");
    assert!(Settings::from_toml(&unknown).is_err());
}

#[test]
fn the_unqualified_gpu_choice_is_saved_only_when_set() {
    use quip_runtime::settings::ManagedLlamaSettings;
    let encode = |allow_unqualified_gpu| {
        Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                allow_unqualified_gpu,
                ..ManagedLlamaSettings::default()
            }),
            ..Settings::default()
        }
        .to_toml()
        .unwrap()
    };
    // Files without the choice stay readable by builds that predate it.
    let qualified = encode(false);
    assert!(!qualified.contains("allow_unqualified_gpu"), "{qualified}");
    let decoded = Settings::from_toml(&qualified).unwrap();
    assert!(!decoded.execution.gpu_options().allow_unqualified_gpu);

    let unqualified = encode(true);
    assert!(
        unqualified.contains("allow_unqualified_gpu = true"),
        "{unqualified}"
    );
    let decoded = Settings::from_toml(&unqualified).unwrap();
    assert!(decoded.execution.gpu_options().allow_unqualified_gpu);
    // Other backends always select only a qualified GPU.
    assert!(
        !Settings::default()
            .execution
            .gpu_options()
            .allow_unqualified_gpu
    );
}

/// The `[capacity]` table is written only when a value differs from its
/// default, so files at the defaults stay readable by builds before it, and
/// a value this build does not know is refused by name rather than read as
/// another mode.
#[test]
fn the_capacity_table_round_trips_and_is_omitted_at_its_defaults() {
    use quip_runtime::{CapacitySettings, capacity::host::GpuChoice};
    use quip_types::AutoProbe;
    let defaults = Settings::default().to_toml().unwrap();
    assert!(!defaults.contains("[capacity]"), "{defaults}");
    assert!(!defaults.contains("auto_probe"), "{defaults}");
    assert_eq!(
        Settings::from_toml(&defaults).unwrap().capacity,
        CapacitySettings::default()
    );
    assert_eq!(CapacitySettings::default().auto_probe, AutoProbe::Off);
    assert!(!CapacitySettings::default().allow_partial_offload);

    for capacity in [
        CapacitySettings {
            auto_probe: AutoProbe::Idle,
            allow_partial_offload: false,
            gpus: GpuChoice::All,
            plan: None,
        },
        CapacitySettings {
            auto_probe: AutoProbe::Off,
            allow_partial_offload: true,
            gpus: GpuChoice::All,
            plan: None,
        },
        CapacitySettings {
            auto_probe: AutoProbe::Prompt,
            allow_partial_offload: true,
            gpus: GpuChoice::All,
            plan: None,
        },
    ] {
        let encoded = Settings {
            capacity: capacity.clone(),
            ..Settings::default()
        }
        .to_toml()
        .unwrap();
        assert!(encoded.contains("[capacity]"), "{encoded}");
        assert_eq!(
            encoded.contains("auto_probe"),
            capacity.auto_probe != AutoProbe::Off,
            "{encoded}"
        );
        assert_eq!(
            encoded.contains("allow_partial_offload = true"),
            capacity.allow_partial_offload,
            "{encoded}"
        );
        assert_eq!(Settings::from_toml(&encoded).unwrap().capacity, capacity);
    }

    // An explicit default reads as the default.
    let explicit = format!("{defaults}\n[capacity]\nauto_probe = \"off\"\n");
    assert_eq!(
        Settings::from_toml(&explicit).unwrap().capacity,
        CapacitySettings::default()
    );
    let unknown_mode = format!("{defaults}\n[capacity]\nauto_probe = \"sometimes\"\n");
    assert!(matches!(
        Settings::from_toml(&unknown_mode),
        Err(SettingsError::Invalid(message)) if message.contains("auto_probe")
    ));
    let unknown_key = format!("{defaults}\n[capacity]\nprobe_interval = 3\n");
    assert!(matches!(
        Settings::from_toml(&unknown_key),
        Err(SettingsError::UnknownSetting(name)) if name == "probe_interval"
    ));
}

/// `capacity.gpus` is left out at its default, every eligible GPU, so a file
/// without it stays byte for byte as it was; `"all"` reads as that default
/// and a list reads as the GPUs it names. A value the key does not take is
/// refused with a message that names the key and never the value.
#[test]
fn the_gpu_choice_is_omitted_for_all_and_refused_by_name_when_malformed() {
    use quip_runtime::capacity::host::GpuChoice;
    const FIRST: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
    const SECOND: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
    let defaults = Settings::default().to_toml().unwrap();
    let auto = format!("{defaults}\n[capacity]\nauto_probe = \"idle\"\n");
    let settings = Settings::from_toml(&auto).unwrap();
    assert_eq!(settings.capacity.gpus, GpuChoice::All);
    assert!(!settings.to_toml().unwrap().contains("gpus"));
    let all = format!("{defaults}\n[capacity]\ngpus = \"all\"\n");
    assert_eq!(Settings::from_toml(&all).unwrap(), Settings::default());

    let listed = format!("{defaults}\n[capacity]\ngpus = [\"{FIRST}\", \"{SECOND}\"]\n");
    let settings = Settings::from_toml(&listed).unwrap();
    assert_eq!(
        settings.capacity.gpus,
        GpuChoice::Listed(vec![FIRST.into(), SECOND.into()])
    );
    let written = settings.to_toml().unwrap();
    assert!(
        written.contains(&format!(
            "[capacity]\ngpus = [\n    \"{FIRST}\",\n    \"{SECOND}\",\n]\n"
        )),
        "{written}"
    );
    assert_eq!(Settings::from_toml(&written).unwrap(), settings);

    for (value, expected) in [
        (
            "\"every\"",
            "capacity.gpus must be \"all\" or a list of GPU UUIDs",
        ),
        ("3", "capacity.gpus must be \"all\" or a list of GPU UUIDs"),
        (
            "[]",
            "capacity.gpus must name at least one GPU, or be \"all\"",
        ),
        (
            "[\"GPU-0b3c\"]",
            "capacity.gpus entries must be NVIDIA GPU UUIDs such as \
             GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx",
        ),
        (
            &format!("[\"{FIRST}\", \"{FIRST}\"]"),
            "capacity.gpus lists a GPU more than once",
        ),
    ] {
        let document = format!("{defaults}\n[capacity]\ngpus = {value}\n");
        match Settings::from_toml(&document) {
            Err(SettingsError::Invalid(message)) => assert_eq!(message, expected, "{value}"),
            other => panic!("{value}: {other:?}"),
        }
    }
    // A list built in code is checked when it is written.
    let mut settings = Settings::default();
    settings.capacity.gpus = GpuChoice::Listed(Vec::new());
    assert!(matches!(
        settings.to_toml(),
        Err(SettingsError::Invalid(message)) if message.contains("at least one GPU")
    ));
}

#[test]
fn malformed_or_unsupported_documents_leave_the_previous_file_unchanged() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let before = fs::read(fixture.settings()).unwrap();
    assert!(
        store
            .update_document(&initial.stamp, "[unfinished")
            .is_err()
    );
    assert_eq!(fs::read(fixture.settings()).unwrap(), before);
    let unsupported = initial
        .toml
        .replace("schema_version = 1", "schema_version = 900");
    assert_ne!(unsupported, initial.toml);
    assert!(matches!(
        store.update_document(&initial.stamp, &unsupported),
        Err(SettingsError::UnsupportedVersion(900))
    ));
    assert_eq!(fs::read(fixture.settings()).unwrap(), before);

    fs::write(fixture.settings(), &unsupported).unwrap();
    assert!(matches!(
        store.load(),
        Err(SettingsError::UnsupportedVersion(900))
    ));
    assert_eq!(fs::read_to_string(fixture.settings()).unwrap(), unsupported);
}

#[test]
fn byte_limits_reject_oversized_updates_without_losing_the_previous_document() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let mut settings = initial.settings;
    settings.system_prompt = "é".repeat(MAX_SYSTEM_PROMPT_BYTES / 2);
    let maximum = store.update(&initial.stamp, settings.clone()).unwrap();
    assert_eq!(
        maximum.settings.system_prompt.len(),
        MAX_SYSTEM_PROMPT_BYTES
    );
    settings.system_prompt.push('x');
    let refused = store.update(&maximum.stamp, settings.clone()).unwrap_err();
    assert!(
        matches!(
            refused,
            SettingsError::PromptTooLarge(quip_runtime::settings::PromptTooLarge {
                bytes,
                more: false,
            }) if bytes == MAX_SYSTEM_PROMPT_BYTES + 1
        ),
        "{refused}"
    );
    assert!(refused.to_string().starts_with(&format!(
        "The custom prompt is {} bytes; the limit is ",
        quip_runtime::capacity::grouped(MAX_SYSTEM_PROMPT_BYTES as u64 + 1)
    )));
    // A single-key write is refused the same way.
    let refused = store
        .set(
            &maximum.stamp,
            "system_prompt",
            Some(&settings.system_prompt),
        )
        .unwrap_err();
    assert!(
        matches!(refused, SettingsError::PromptTooLarge(_)),
        "{refused}"
    );
    settings.system_prompt = "short\0prompt".into();
    assert!(matches!(
        store.update(&maximum.stamp, settings),
        Err(SettingsError::Invalid("custom prompt contains NUL"))
    ));
    let oversized_document = format!("{}\n#{}", maximum.toml, "x".repeat(MAX_SETTINGS_BYTES));
    assert!(matches!(
        store.update_document(&maximum.stamp, &oversized_document),
        Err(SettingsError::Invalid(_))
    ));
    assert_eq!(
        fs::read_to_string(fixture.settings()).unwrap(),
        maximum.toml
    );
}

#[test]
fn parsing_errors_do_not_disclose_the_input_document() {
    let secret = "private-prompt-or-token-should-not-appear";
    for document in [
        format!("schema_version = 1\nrevision = \"{secret}\"\n"),
        format!("schema_version = 1\nrevision = 0\nsystem_prompt = \"{secret}"),
        format!(
            "{}\nunknown_field = \"{secret}\"\n",
            Settings::default().to_toml().unwrap()
        ),
    ] {
        let error = Settings::from_toml(&document).unwrap_err();
        assert!(!error.to_string().contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }
}

/// `default_project_trust` as a top-level key: `ask`, the default, is left
/// out of the file, so a file that never sets it stays readable by older
/// builds.
#[test]
fn default_project_trust_round_trips_and_is_omitted_at_ask() {
    use quip_types::DefaultProjectTrust::{Always, Ask, Never};
    let base = Settings::default().to_toml().unwrap();
    assert!(!base.contains("default_project_trust"));
    assert_eq!(
        Settings::from_toml(&base).unwrap().default_project_trust,
        Ask
    );
    for (text, value) in [("ask", Ask), ("always", Always), ("never", Never)] {
        let settings =
            Settings::from_toml(&format!("default_project_trust = \"{text}\"\n{base}")).unwrap();
        assert_eq!(settings.default_project_trust, value);
        let written = settings.to_toml().unwrap();
        assert_eq!(
            written.contains(&format!("default_project_trust = \"{text}\"")),
            value != Ask,
            "{written}"
        );
        assert_eq!(Settings::from_toml(&written).unwrap(), settings);
    }
    for invalid in ["\"sometimes\"", "\"Always\"", "true"] {
        assert!(matches!(
            Settings::from_toml(&format!("default_project_trust = {invalid}\n{base}")),
            Err(SettingsError::Invalid(_))
        ));
    }

    // A typed save writes the key and keeps the file's comments; saving the
    // default again removes it.
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let commented = store
        .update_document(
            &initial.stamp,
            &format!("# Local policy.\n{}", initial.toml),
        )
        .unwrap();
    let mut settings = commented.settings.clone();
    settings.default_project_trust = Always;
    let always = store.update(&commented.stamp, settings.clone()).unwrap();
    assert!(always.toml.contains("default_project_trust = \"always\""));
    assert!(always.toml.starts_with("# Local policy.\n"));
    assert_eq!(store.load().unwrap().settings.default_project_trust, Always);
    settings.default_project_trust = Ask;
    let ask = store.update(&always.stamp, settings).unwrap();
    assert!(!ask.toml.contains("default_project_trust"), "{}", ask.toml);
    assert_eq!(ask.settings.default_project_trust, Ask);
}

/// `[skills]` `user` and `project`, which turn the user and project skill
/// roots off, are written only when off, so a file that leaves both on stays
/// readable by older builds, and a file without them, as older builds write
/// it, searches both.
#[test]
fn user_and_project_skill_roots_are_on_by_default_and_written_only_when_off() {
    let base = Settings::default().to_toml().unwrap();
    assert!(
        !base.contains("user =") && !base.contains("project ="),
        "{base}"
    );
    let old = Settings::from_toml(&base).unwrap();
    assert!(old.skills.user && old.skills.project);
    for (user, project) in [(false, true), (true, false), (false, false)] {
        let mut settings = Settings::default();
        settings.skills.user = user;
        settings.skills.project = project;
        let written = settings.to_toml().unwrap();
        assert_eq!(written.contains("user = false"), !user, "{written}");
        assert_eq!(written.contains("project = false"), !project, "{written}");
        assert!(!written.contains("user = true") && !written.contains("project = true"));
        assert_eq!(Settings::from_toml(&written).unwrap(), settings);
    }
    let explicit = base.replace("[skills]\n", "[skills]\nuser = true\nproject = false\n");
    assert_ne!(explicit, base);
    let settings = Settings::from_toml(&explicit).unwrap();
    assert!(settings.skills.user && !settings.skills.project);
}

/// A table written by a newer build is named, so a rollback says what to remove.
/// Key names that could be anything else stay unnamed.
#[test]
fn unknown_settings_are_named_only_by_a_plain_key() {
    let base = Settings::default().to_toml().unwrap();
    let error = Settings::from_toml(&format!(
        "{base}\n[future_table.hello]\ncommand = \"/bin/echo\"\n"
    ))
    .unwrap_err();
    assert!(
        matches!(&error, SettingsError::UnknownSetting(name) if name == "future_table"),
        "{error}"
    );
    assert!(error.to_string().contains("`future_table`"), "{error}");
    let secret = "sk-private";
    let error = Settings::from_toml(&format!("{base}\n\"{secret} token\" = 1\n")).unwrap_err();
    assert!(matches!(error, SettingsError::Invalid(_)), "{error}");
    assert!(!error.to_string().contains(secret));
}

/// `[appearance.collapse]` is additive on schema 1. It is written only when a
/// switch differs from its default, so a file whose switches all keep their
/// defaults still reads in an older build. A file that sets one does not:
/// that build refuses the unknown `collapse` key until the table is removed.
#[test]
fn transcript_switches_round_trip_and_are_written_only_when_changed() {
    let mut settings = Settings::default();
    assert!(settings.appearance.hide_thinking);
    let compact = settings.to_toml().unwrap();
    assert!(!compact.contains("appearance"), "{compact}");
    settings.appearance = quip_types::Appearance::full();
    let full = settings.to_toml().unwrap();
    assert!(full.contains("[appearance.collapse]"), "{full}");
    assert!(full.contains("hide_thinking = false"), "{full}");
    assert!(full.contains("changes = false"), "{full}");
    let read = Settings::from_toml(&full).unwrap();
    assert_eq!(read.appearance, quip_types::Appearance::full());
    // One switch left out keeps its default; a key no build knows is refused.
    let base = Settings::default().to_toml().unwrap();
    let read =
        Settings::from_toml(&format!("{base}\n[appearance.collapse]\nshell = false\n")).unwrap();
    assert!(!read.appearance.collapse.shell && read.appearance.collapse.reads);
    assert!(read.appearance.hide_thinking);
    let error = Settings::from_toml(&format!("{base}\n[appearance.collapse]\ndiffs = false\n"))
        .unwrap_err();
    assert!(
        matches!(&error, SettingsError::UnknownSetting(name) if name == "diffs"),
        "{error}"
    );
}

#[test]
fn a_theme_setting_round_trips_with_its_comments() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    // A version-1 file without the key loads, and the default writes none.
    assert_eq!(initial.settings.appearance.theme, None);
    assert!(!initial.toml.contains("theme"), "{}", initial.toml);
    let document = format!(
        "{}\n# Presentation\n[appearance] # this terminal's look\n\
         theme = \"light/dark\" # follow the terminal\n",
        initial.toml
    );
    let edited = store.update_document(&initial.stamp, &document).unwrap();
    assert_eq!(
        edited.settings.appearance.theme.as_deref(),
        Some("light/dark")
    );

    // An unrelated typed edit keeps the key and its comments.
    let mut settings = edited.settings.clone();
    settings.system_prompt = "unrelated".into();
    let unrelated = store.update(&edited.stamp, settings).unwrap();
    assert!(
        unrelated.toml.contains(
            "# Presentation\n[appearance] # this terminal's look\n\
             theme = \"light/dark\" # follow the terminal\n"
        ),
        "{}",
        unrelated.toml
    );

    // A typed edit of the theme changes only its value.
    let mut settings = unrelated.settings.clone();
    settings.appearance.theme = Some("solarized".into());
    let renamed = store.update(&unrelated.stamp, settings).unwrap();
    let revision = |snapshot: &quip_runtime::SettingsSnapshot| {
        format!("revision = {}\n", snapshot.stamp.revision)
    };
    assert_eq!(
        renamed.toml,
        unrelated
            .toml
            .replace(&revision(&unrelated), &revision(&renamed))
            .replace("\"light/dark\"", "\"solarized\"")
    );
    assert_eq!(
        store.load().unwrap().settings.appearance.theme.as_deref(),
        Some("solarized")
    );

    // The upstream `system` is stored as no theme, which removes the key.
    let mut settings = renamed.settings.clone();
    settings.appearance.theme = None;
    let cleared = store.update(&renamed.stamp, settings).unwrap();
    assert_eq!(cleared.settings.appearance.theme, None);
    assert!(!cleared.toml.contains("theme ="), "{}", cleared.toml);
    assert!(cleared.toml.contains("# Presentation"), "{}", cleared.toml);
}

#[test]
fn a_theme_setting_is_checked_for_its_bounds_only() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let with_theme = |theme: &str| {
        format!(
            "{}\n[appearance]\ntheme = {}\n",
            initial.toml,
            toml_edit::Value::from(theme)
        )
    };

    // The client decides what a name means: three parts, a name no file
    // defines, an escape sequence it must strip before drawing, and the
    // longest accepted setting all load.
    let longest = "é".repeat(quip_types::Appearance::MAX_THEME_BYTES / 2);
    for accepted in [
        "a/b/c",
        "no such theme",
        " dark ",
        "\u{1b}]0;title\u{7}",
        longest.as_str(),
    ] {
        let settings = Settings::from_toml(&with_theme(accepted)).unwrap();
        assert_eq!(settings.appearance.theme.as_deref(), Some(accepted));
        settings.validate().unwrap();
    }
    let saved = store
        .update_document(&initial.stamp, &with_theme("a/b/c"))
        .unwrap();
    assert_eq!(saved.settings.appearance.theme.as_deref(), Some("a/b/c"));

    // A theme over 4096 bytes, or one with NUL, fails validation and leaves
    // the file untouched, whether it comes as a document or a typed edit.
    let before = fs::read(fixture.settings()).unwrap();
    let message = "invalid settings: appearance theme must be at most 4096 bytes without NUL";
    for refused in [
        "x".repeat(quip_types::Appearance::MAX_THEME_BYTES + 1),
        "dark\0".to_owned(),
    ] {
        let error = store
            .update_document(&saved.stamp, &with_theme(&refused))
            .unwrap_err();
        assert_eq!(error.to_string(), message);
        let mut settings = saved.settings.clone();
        settings.appearance.theme = Some(refused);
        let error = store.update(&saved.stamp, settings).unwrap_err();
        assert_eq!(error.to_string(), message);
        assert_eq!(fs::read(fixture.settings()).unwrap(), before);
    }
}

#[test]
fn theme_paths_round_trip_with_their_comments_within_their_bounds() {
    use std::os::unix::ffi::OsStrExt;
    // A version-1 file from before either key loads without them.
    let earlier = Settings::from_toml(include_str!("fixtures/settings/v1-commented.toml")).unwrap();
    assert!(earlier.theme_paths.is_empty());
    assert_eq!(earlier.appearance.theme, None);

    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    assert!(initial.settings.theme_paths.is_empty());
    assert!(!initial.toml.contains("theme_paths"), "{}", initial.toml);
    let document = initial.toml.replace(
        "revision = 0\n",
        "revision = 0\n# Terminal themes\n\
         theme_paths = [\"~/themes\", \"work/solarized.json\"] # mine first\n",
    );
    let edited = store.update_document(&initial.stamp, &document).unwrap();
    assert_eq!(
        edited.settings.theme_paths,
        [PathBuf::from("~/themes"), "work/solarized.json".into()]
    );
    let mut settings = edited.settings.clone();
    settings.system_prompt = "unrelated".into();
    let unrelated = store.update(&edited.stamp, settings).unwrap();
    assert!(
        unrelated.toml.contains(
            "# Terminal themes\ntheme_paths = [\"~/themes\", \"work/solarized.json\"] # mine first\n"
        ),
        "{}",
        unrelated.toml
    );
    let mut settings = unrelated.settings.clone();
    settings.theme_paths.clear();
    let cleared = store.update(&unrelated.stamp, settings).unwrap();
    assert!(cleared.settings.theme_paths.is_empty());
    assert!(!cleared.toml.contains("theme_paths"), "{}", cleared.toml);

    // At most 128 paths, each nonempty UTF-8 of at most 4096 bytes without
    // NUL. A refused list leaves the file as it was.
    let accepted = |paths: Vec<PathBuf>| {
        let settings = Settings {
            theme_paths: paths,
            ..Settings::default()
        };
        settings.validate().is_ok()
    };
    assert!(accepted(vec!["themes".into(); 128]));
    assert!(accepted(vec!["t".repeat(4096).into()]));
    let message = "invalid settings: theme paths must be bounded UTF-8 paths";
    let before = fs::read(fixture.settings()).unwrap();
    for refused in [
        vec![PathBuf::from("themes"); 129],
        vec![PathBuf::new()],
        vec!["t".repeat(4097).into()],
        vec!["themes\0".into()],
        vec![PathBuf::from(std::ffi::OsStr::from_bytes(b"themes\xff"))],
    ] {
        assert!(!accepted(refused.clone()));
        let mut settings = cleared.settings.clone();
        settings.theme_paths = refused;
        let error = store.update(&cleared.stamp, settings).unwrap_err();
        assert_eq!(error.to_string(), message);
        assert_eq!(fs::read(fixture.settings()).unwrap(), before);
    }
    let revision = format!("revision = {}\n", cleared.stamp.revision);
    let error = store
        .update_document(
            &cleared.stamp,
            &cleared
                .toml
                .replace(&revision, &format!("{revision}theme_paths = [\"\"]\n")),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), message);
    assert_eq!(fs::read(fixture.settings()).unwrap(), before);
}

#[test]
fn pattern_entries_in_theme_paths_load_and_are_kept_as_written() {
    // The upstream `themes` takes globs and `!`, `+` and `-` overrides. Quip does
    // not interpret them yet, but a list copied from upstream must still load.
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let entries = [
        "!old.json",
        "~/themes/*.json",
        "dark?.json",
        "+keep.json",
        "-drop.json",
    ];
    let list = entries.map(|entry| format!("{entry:?}")).join(", ");
    let document = initial.toml.replace(
        "revision = 0\n",
        &format!("revision = 0\ntheme_paths = [{list}]\n"),
    );
    let edited = store.update_document(&initial.stamp, &document).unwrap();
    assert_eq!(edited.settings.theme_paths, entries.map(PathBuf::from));
    edited.settings.validate().unwrap();
    let mut settings = edited.settings.clone();
    settings.system_prompt = "unrelated".into();
    let unrelated = store.update(&edited.stamp, settings).unwrap();
    assert!(
        unrelated
            .toml
            .contains(&format!("theme_paths = [{list}]\n")),
        "{}",
        unrelated.toml
    );
    assert_eq!(
        store.load().unwrap().settings.theme_paths,
        entries.map(PathBuf::from)
    );
}

#[test]
fn unsafe_directory_permissions_are_rejected_without_chmod() {
    let fixture = Fixture::new();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.directory)
        .unwrap();
    fs::set_permissions(&fixture.directory, fs::Permissions::from_mode(0o755)).unwrap();
    let result = SettingsStore::open(&fixture.directory)
        .and_then(|store| store.initialize(Settings::default()));
    assert!(result.is_err());
    assert_eq!(permissions(&fixture.directory), 0o755);
    assert_eq!(fs::read_dir(&fixture.directory).unwrap().count(), 0);
}

#[test]
fn settings_symlink_is_rejected_without_changing_the_target() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let target = fixture.root.path().join("unrelated settings.toml");
    private_file(&target, initial.toml.as_bytes());
    fs::remove_file(fixture.settings()).unwrap();
    symlink(&target, fixture.settings()).unwrap();
    assert!(store.load().is_err());
    assert!(store.update(&initial.stamp, initial.settings).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), initial.toml);
    assert_eq!(fs::read_link(fixture.settings()).unwrap(), target);
}

#[test]
fn public_settings_are_rejected_without_repairing_permissions() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    fs::set_permissions(fixture.settings(), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.load().is_err());
    assert!(store.update(&initial.stamp, initial.settings).is_err());
    assert_eq!(permissions(&fixture.settings()), 0o644);
    assert_eq!(
        fs::read_to_string(fixture.settings()).unwrap(),
        initial.toml
    );
}

#[test]
fn lock_symlink_is_rejected_without_modifying_settings_or_its_target() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    let target = fixture.root.path().join("unrelated lock target");
    private_file(&target, b"unrelated data must survive");
    fs::remove_file(fixture.lock()).unwrap();
    symlink(&target, fixture.lock()).unwrap();
    assert!(store.update(&initial.stamp, initial.settings).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"unrelated data must survive");
    assert_eq!(fs::read_link(fixture.lock()).unwrap(), target);
    assert_eq!(
        fs::read_to_string(fixture.settings()).unwrap(),
        initial.toml
    );
}

#[test]
fn public_locks_are_rejected_without_repairing_permissions() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let initial = store.initialize(Settings::default()).unwrap();
    fs::set_permissions(fixture.lock(), fs::Permissions::from_mode(0o666)).unwrap();
    assert!(store.update(&initial.stamp, initial.settings).is_err());
    assert_eq!(permissions(&fixture.lock()), 0o666);
    assert_eq!(
        fs::read_to_string(fixture.settings()).unwrap(),
        initial.toml
    );
}

#[test]
fn directories_cannot_be_used_as_settings_or_lock_files() {
    for lock in [false, true] {
        let fixture = Fixture::new();
        let store = fixture.store();
        let initial = store.initialize(Settings::default()).unwrap();
        let path = if lock {
            fixture.lock()
        } else {
            fixture.settings()
        };
        fs::remove_file(&path).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        if !lock {
            assert!(store.load().is_err());
        }
        assert!(store.update(&initial.stamp, initial.settings).is_err());
        assert!(path.is_dir());
    }
}

#[test]
fn journal_only_configuration_does_not_resolve_an_execution_helper() {
    assert!(
        Settings::default()
            .execution_config(
                PathBuf::from("/missing-helper-for-journal-only"),
                CredentialMode::Service,
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn every_saved_disabled_name_reaches_skill_discovery() {
    let mut settings = Settings::default();
    settings.skills.disabled_skills = (0..1024).map(|i| format!("disabled-{i}")).collect();
    let saved = Settings::from_toml(&settings.to_toml().unwrap()).unwrap();
    assert_eq!(
        saved.skills.skill_settings().disabled_skills,
        settings.skills.disabled_skills
    );
    settings.skills.disabled_skills.push("extra".into());
    assert!(settings.to_toml().is_err());
}

#[test]
fn persisted_execution_and_skill_preferences_reach_the_executor() {
    let mut settings = Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            model: "configured-qwen".into(),
            context_tokens: 65_536,
            output_tokens: 8_192,
            inference_slots: 2,
            max_active_runs: 7,
            replay_thinking: false,
            ..ExternalQwenSettings::default()
        }),
        system_prompt: "Keep this custom instruction separate from the base policy.".into(),
        ..Settings::default()
    };
    settings.skills.enabled = false;
    settings.skills.codex = false;
    settings.skills.claude = false;
    settings.skills.claude_plugins = false;
    settings.skills.user = false;
    settings.skills.project = false;
    settings.skills.builtin = false;
    settings.skills.additional_dirs = vec![PathBuf::from("~/custom skills")];
    settings.skills.disabled_skills = vec!["disabled-skill".into()];
    let roundtrip = Settings::from_toml(&settings.to_toml().unwrap()).unwrap();
    assert_eq!(roundtrip, settings);
    let execution = roundtrip
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Service)
        .unwrap()
        .unwrap();
    assert_eq!(execution.provider.profile().model, "configured-qwen");
    assert_eq!(execution.provider.profile().max_output_tokens, 8_192);
    assert_eq!(execution.policy.context_window, 65_536);
    assert_eq!(execution.request_options.max_output_tokens, Some(8_192));
    assert_eq!(execution.inference_slots, 2);
    assert_eq!(execution.max_active_runs, 7);
    assert!(!execution.policy.replay_thinking);
    assert!(!execution.request_options.replay_thinking);
    assert_eq!(*execution.custom_system_prompt, *settings.system_prompt);
    assert!(
        !execution
            .base_system_prompt
            .contains(&settings.system_prompt)
    );
    assert!(!execution.skill_settings.enabled);
    assert!(!execution.skill_settings.codex);
    assert!(!execution.skill_settings.claude);
    assert!(!execution.skill_settings.claude_plugins);
    assert!(!execution.skill_settings.user);
    assert!(!execution.skill_settings.project);
    assert!(!execution.skill_settings.builtin);
    assert_eq!(
        execution.skill_settings.additional_dirs,
        settings.skills.additional_dirs
    );
    assert_eq!(
        execution.skill_settings.disabled_skills,
        settings.skills.disabled_skills
    );
}

/// Live settings replace it before each model request; a daemon or embedder
/// started without them blocks images as the settings it started from say.
#[test]
fn execution_blocks_images_as_its_startup_settings_say() {
    let blocks = |settings: &Settings| {
        settings
            .execution_config(std::env::current_exe().unwrap(), CredentialMode::Service)
            .unwrap()
            .unwrap()
            .request_options
            .block_images
    };
    let mut settings = external(None);
    assert!(!blocks(&settings));
    settings.images.block_images = true;
    assert!(blocks(&settings));
}

/// A daemon started from saved settings retries as their `[retry]` says,
/// and live settings read it again at each failure. A configuration built
/// without settings, as an embedder or a test builds one, retries nothing.
#[test]
fn execution_retries_as_its_startup_settings_say() {
    let retry = |settings: &Settings| {
        settings
            .execution_config(std::env::current_exe().unwrap(), CredentialMode::Service)
            .unwrap()
            .unwrap()
            .retry
    };
    let mut settings = external(None);
    assert_eq!(retry(&settings), RetryPolicy::BASELINE);
    settings.retry = RetrySettings {
        enabled: false,
        max_retries: 4,
        base_delay_ms: 500,
        max_delay_ms: 3_000,
    };
    assert_eq!(
        retry(&settings),
        RetryPolicy {
            enabled: false,
            max_retries: 4,
            base_delay_ms: 500,
            max_delay_ms: 3_000,
        }
    );
    let plain = ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1/chat/completions",
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    assert_eq!(plain.retry, RetryPolicy::DISABLED);
}

#[test]
fn built_in_skills_are_on_by_default_and_written_only_when_turned_off() {
    let defaults = Settings::default().to_toml().unwrap();
    assert!(!defaults.contains("builtin"), "{defaults}");
    assert!(Settings::from_toml(&defaults).unwrap().skills.builtin);
    let mut settings = Settings::default();
    settings.skills.builtin = false;
    let text = settings.to_toml().unwrap();
    assert!(text.contains("builtin = false"), "{text}");
    assert!(!Settings::from_toml(&text).unwrap().skills.builtin);
}

#[test]
fn a_private_credential_file_builds_execution_without_serializing_its_secret() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("api token");
    let secret = "settings-test-private-token-89b5";
    private_file(&path, secret.as_bytes());
    let mut settings = external(Some(AuthReference::File { path }));
    settings.system_prompt = "Follow the local style guide.".into();
    for mode in [CredentialMode::Foreground, CredentialMode::Service] {
        let execution = settings
            .execution_config(std::env::current_exe().unwrap(), mode)
            .unwrap()
            .unwrap();
        assert_eq!(*execution.custom_system_prompt, *settings.system_prompt);
    }
    assert!(!settings.to_toml().unwrap().contains(secret));
    assert!(!format!("{settings:?}").contains(secret));
}

#[test]
fn service_execution_rejects_environment_credentials() {
    let name = "STRAPON_SETTINGS_TEST_SERVICE_SECRET";
    let settings = external(Some(AuthReference::Environment { name: name.into() }));
    let attempted_lookup = std::cell::Cell::new(false);
    let rejected = settings.execution_config_with_environment(
        std::env::current_exe().unwrap(),
        CredentialMode::Service,
        |_| {
            attempted_lookup.set(true);
            Some("valid-token-that-service-must-not-read".into())
        },
    );
    assert!(matches!(rejected, Err(SettingsError::Credential(_))));
    assert!(!attempted_lookup.get());
    assert_credential_rejected(&settings, name);
    assert!(
        settings
            .execution_config_with_environment(
                std::env::current_exe().unwrap(),
                CredentialMode::Foreground,
                |requested| {
                    assert_eq!(requested, name);
                    attempted_lookup.set(true);
                    Some("valid-foreground-token".into())
                },
            )
            .unwrap()
            .is_some()
    );
    assert!(attempted_lookup.get());
}

#[test]
fn malformed_credential_contents_fail_without_disclosing_the_token() {
    let fixture = Fixture::new();
    let marker = "do-not-disclose-settings-token";
    for (index, bytes) in [
        Vec::new(),
        format!("{marker}\nheader: injected").into_bytes(),
        format!("{marker}{}", "x".repeat(8193)).into_bytes(),
        [marker.as_bytes(), &[0xff]].concat(),
    ]
    .into_iter()
    .enumerate()
    {
        let path = fixture.root.path().join(format!("credential-{index}"));
        private_file(&path, &bytes);
        assert_credential_rejected(&external(Some(AuthReference::File { path })), marker);
    }
}

#[test]
fn insecure_or_nonregular_credential_files_are_rejected() {
    let fixture = Fixture::new();
    let marker = "do-not-disclose-settings-token";
    let private = fixture.root.path().join("private");
    private_file(&private, marker.as_bytes());
    let public = fixture.root.path().join("public");
    private_file(&public, marker.as_bytes());
    fs::set_permissions(&public, fs::Permissions::from_mode(0o644)).unwrap();
    let link = fixture.root.path().join("linked");
    symlink(&private, &link).unwrap();
    for path in [
        public,
        link,
        fixture.root.path().to_path_buf(),
        fixture.root.path().join("missing"),
        PathBuf::from("relative-token-file"),
    ] {
        assert_credential_rejected(&external(Some(AuthReference::File { path })), marker);
    }
    assert_eq!(fs::read(private).unwrap(), marker.as_bytes());
}

#[test]
fn applied_settings_record_the_startup_snapshot_even_after_a_desired_edit() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let startup = store
        .initialize(Settings {
            system_prompt: "private startup prompt".into(),
            ..Settings::default()
        })
        .unwrap();
    let state = private_directory(&fixture.root.path().join("state"));
    let daemon = identity(&state, &fixture.directory);
    let mut edited = startup.settings.clone();
    edited.system_prompt = "future daemon prompt".into();
    let desired = store.update(&startup.stamp, edited).unwrap();

    let applied = store
        .record_applied(&state, Some(&startup), &startup.settings, &daemon, 123)
        .unwrap();
    assert_eq!(applied.captured, Some(startup.stamp.clone()));
    assert_eq!(applied.daemon, daemon);
    assert_eq!(applied.applied_at_ms, 123);
    assert!(!applied.has_overrides);
    assert_eq!(store.load_applied(&state).unwrap(), Some(applied));
    assert_eq!(store.load().unwrap().stamp, desired.stamp);
    assert_eq!(permissions(&state.join("applied-settings.json")), 0o600);
    let saved = fs::read_to_string(state.join("applied-settings.json")).unwrap();
    assert!(!saved.contains("private startup prompt"));
    assert!(!saved.contains("future daemon prompt"));
}

#[test]
fn applied_records_are_independent_for_separate_state_directories() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let startup = store.initialize(Settings::default()).unwrap();
    let first = private_directory(&fixture.root.path().join("first state"));
    let second = private_directory(&fixture.root.path().join("second state"));
    let first_applied = store
        .record_applied(
            &first,
            Some(&startup),
            &startup.settings,
            &identity(&first, &fixture.directory),
            10,
        )
        .unwrap();
    let mut changed = startup.settings.clone();
    changed.system_prompt = "second daemon's configuration".into();
    let updated = store.update(&startup.stamp, changed).unwrap();
    let second_applied = store
        .record_applied(
            &second,
            Some(&updated),
            &updated.settings,
            &identity(&second, &fixture.directory),
            20,
        )
        .unwrap();
    assert_ne!(
        first_applied.daemon.instance_id,
        second_applied.daemon.instance_id
    );
    assert_eq!(store.load_applied(&first).unwrap(), Some(first_applied));
    assert_eq!(store.load_applied(&second).unwrap(), Some(second_applied));
}

#[test]
fn effective_overrides_have_their_own_digest_and_keep_the_captured_stamp() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let startup = store.initialize(Settings::default()).unwrap();
    let state = private_directory(&fixture.root.path().join("state"));
    let daemon = identity(&state, &fixture.directory);
    let baseline = store
        .record_applied(&state, Some(&startup), &startup.settings, &daemon, 1)
        .unwrap();
    let mut effective = startup.settings.clone();
    effective.system_prompt = "one-launch override".into();
    let overridden = store
        .record_applied(&state, Some(&startup), &effective, &daemon, 2)
        .unwrap();
    assert!(overridden.has_overrides);
    assert_eq!(overridden.captured, Some(startup.stamp.clone()));
    assert_ne!(overridden.effective_digest, baseline.effective_digest);
    assert_eq!(store.load().unwrap().settings, startup.settings);

    let explicit = store
        .record_applied(&state, None, &startup.settings, &daemon, 3)
        .unwrap();
    assert!(explicit.has_overrides);
    assert!(explicit.captured.is_none());
    assert_eq!(explicit.effective_digest, baseline.effective_digest);
}

#[test]
fn reading_missing_applied_records_creates_neither_state_nor_config() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let missing_state = fixture.root.path().join("missing state");
    assert!(store.load_applied(&missing_state).unwrap().is_none());
    assert!(!missing_state.exists());
    assert!(!fixture.directory.exists());
    let empty_state = private_directory(&fixture.root.path().join("empty state"));
    assert!(store.load_applied(&empty_state).unwrap().is_none());
    assert!(!fixture.directory.exists());
    assert_eq!(fs::read_dir(empty_state).unwrap().count(), 0);
}

#[test]
fn foreign_applied_records_are_rejected_and_preserved() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let startup = store.initialize(Settings::default()).unwrap();
    let state = private_directory(&fixture.root.path().join("state"));
    let daemon = identity(&state, &fixture.directory);
    let applied = store
        .record_applied(&state, Some(&startup), &startup.settings, &daemon, 1)
        .unwrap();
    let path = state.join("applied-settings.json");
    for (nested, key) in [
        (false, "application"),
        (false, "state_dir"),
        (false, "config_dir"),
        (true, "state_dir"),
        (true, "config_dir"),
    ] {
        let mut foreign = serde_json::to_value(&applied).unwrap();
        let record = if nested {
            &mut foreign["daemon"]
        } else {
            &mut foreign
        };
        record[key] = serde_json::Value::String("/foreign-owner".into());
        let bytes = serde_json::to_vec(&foreign).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(store.load_applied(&state).is_err());
        assert!(
            store
                .record_applied(&state, Some(&startup), &startup.settings, &daemon, 2)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn forged_or_foreign_startup_snapshots_cannot_be_recorded_as_applied() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let startup = store.initialize(Settings::default()).unwrap();
    let state = private_directory(&fixture.root.path().join("state"));
    let daemon = identity(&state, &fixture.directory);
    let mut changed_settings = startup.clone();
    changed_settings.settings.system_prompt = "not in captured document".into();
    let mut changed_stamp = startup.clone();
    changed_stamp.stamp.digest = "0".repeat(64);
    let mut changed_document = startup.clone();
    changed_document
        .toml
        .push_str("\n# not in the captured digest\n");
    let other = Fixture::new();
    let foreign = other.store().initialize(Settings::default()).unwrap();
    for invalid in [changed_settings, changed_stamp, changed_document, foreign] {
        assert!(
            store
                .record_applied(&state, Some(&invalid), &startup.settings, &daemon, 1)
                .is_err()
        );
    }
    assert!(store.load_applied(&state).unwrap().is_none());
    assert_eq!(fs::read_dir(state).unwrap().count(), 0);
}

#[test]
fn managed_omlx_settings_have_catalog_defaults_and_round_trip() {
    let settings = Settings::from_toml(
        r#"schema_version = 1
revision = 0
[execution]
mode = 'managed_omlx'
python = '/private/runtime with spaces/venv/bin/python'
"#,
    )
    .unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &settings.execution else {
        panic!("managed fixture parsed as a different engine");
    };
    assert_eq!(managed.model, "qwen4-abliterated");
    assert_eq!(managed.instances, None);
    assert_eq!(managed.instance_count().get(), 1);
    assert_eq!(managed.os_reserve_percent, 25);
    assert_eq!(managed.context_tokens, None);
    assert_eq!(managed.idle_timeout_seconds, 900);
    assert_eq!(managed.port, None);
    assert!(managed.replay_thinking);
    assert!(!managed.qwen4_ple_ssd_offload);
    let encoded = settings.to_toml().unwrap();
    assert!(!encoded.contains("qwen4_ple_ssd_offload"));
    assert!(!encoded.contains("os_reserve_percent"));
    assert!(!encoded.contains("instances"));
    assert!(!encoded.contains("context_tokens"));
    assert_eq!(Settings::from_toml(&encoded).unwrap(), settings);
    assert!(
        settings
            .execution_config(std::env::current_exe().unwrap(), CredentialMode::Service)
            .is_err()
    );
}

#[test]
fn dflash_is_opt_out_per_supported_model_and_keeps_old_settings_unchanged() {
    let base = "schema_version = 1\nrevision = 0\n[execution]\nmode = 'managed_omlx'\npython = '/private/python'\n";
    let settings = Settings::from_toml(base).unwrap();
    assert!(!settings.to_toml().unwrap().contains("dflash"));
    let ExecutionSettings::ManagedOmlx(managed) = &settings.execution else {
        unreachable!()
    };
    let target = "muse-glimmer-1-5-qad-abliterated";
    assert!(managed.dflash_enabled(target));
    assert!(!managed.dflash_enabled("muse-glimmer-1-5-abliterated"));
    assert!(!managed.dflash_enabled("qwen4-standard"));
    let changed = Settings::from_toml(&format!("{base}dflash.{target} = false")).unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &changed.execution else {
        unreachable!()
    };
    assert!(!managed.dflash_enabled(target));
    assert!(managed.dflash_enabled("muse-glimmer-1-5-standard"));
    assert_eq!(
        Settings::from_toml(&changed.to_toml().unwrap()).unwrap(),
        changed
    );
    assert!(Settings::from_toml(&format!("{base}dflash.qwen4-standard = true")).is_err());
}

#[test]
fn managed_omlx_ple_offload_round_trips_when_enabled() {
    let settings = Settings::from_toml(
        r#"schema_version = 1
revision = 0
[execution]
mode = 'managed_omlx'
python = '/private/venv/bin/python'
qwen4_ple_ssd_offload = true
"#,
    )
    .unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &settings.execution else {
        panic!("managed fixture parsed as a different engine");
    };
    assert!(managed.qwen4_ple_ssd_offload);
    assert_eq!(
        Settings::from_toml(&settings.to_toml().unwrap()).unwrap(),
        settings
    );
}

#[test]
fn managed_omlx_pins_stay_explicit_and_new_files_omit_them() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let created = store
        .initialize(Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                "/private/venv/bin/python".into(),
            )),
            ..Settings::default()
        })
        .unwrap();
    assert!(!created.toml.contains("instances"), "{}", created.toml);
    assert!(!created.toml.contains("context_tokens"), "{}", created.toml);

    // Earlier releases always saved the count. It stays as a pin through
    // unrelated typed updates.
    let legacy = created
        .toml
        .replace("[execution]\n", "[execution]\ninstances = 1\n");
    let legacy = store.update_document(&created.stamp, &legacy).unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &legacy.settings.execution else {
        panic!("expected managed oMLX");
    };
    assert_eq!(managed.instances, NonZeroU32::new(1));
    let mut settings = legacy.settings.clone();
    settings.system_prompt = "unrelated edit".into();
    let updated = store.update(&legacy.stamp, settings).unwrap();
    assert!(updated.toml.contains("instances = 1"), "{}", updated.toml);

    // A context pin round-trips, and removing both keys returns to automatic.
    let pinned = updated
        .toml
        .replace("[execution]\n", "[execution]\ncontext_tokens = 65536\n");
    let pinned = store.update_document(&updated.stamp, &pinned).unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &pinned.settings.execution else {
        panic!("expected managed oMLX");
    };
    assert_eq!(managed.context_tokens, Some(65_536));
    let mut settings = pinned.settings.clone();
    settings.system_prompt = "another edit".into();
    let kept = store.update(&pinned.stamp, settings).unwrap();
    assert!(
        kept.toml.contains("context_tokens = 65536"),
        "{}",
        kept.toml
    );
    let automatic = kept
        .toml
        .replace("context_tokens = 65536\n", "")
        .replace("instances = 1\n", "");
    let automatic = store.update_document(&kept.stamp, &automatic).unwrap();
    let ExecutionSettings::ManagedOmlx(managed) = &automatic.settings.execution else {
        panic!("expected managed oMLX");
    };
    assert_eq!((managed.instances, managed.context_tokens), (None, None));
}

#[test]
fn managed_omlx_settings_reject_invalid_models_paths_and_bounds() {
    let base = "schema_version = 1\nrevision = 0\n[execution]\nmode = 'managed_omlx'\n";
    for invalid in [
        "python = 'python'\n",
        "python = '/python'\nmodel = 'not-in-catalog'\n",
        "python = '/python'\ninstances = 0\n",
        "python = '/python'\ninstances = 17\n",
        "python = '/python'\nos_reserve_percent = -1\n",
        "python = '/python'\nos_reserve_percent = 100\n",
        "python = '/python'\nos_reserve_percent = 22.5\n",
        "python = '/python'\ncontext_tokens = 16383\n",
        "python = '/python'\ncontext_tokens = 1048577\n",
        "python = '/python'\ncontext_pin = 65536\n",
        "python = '/python'\nidle_timeout_seconds = 30\n",
        "python = '/python'\nport = 0\n",
        "python = '/python'\nmax_active_runs = 0\n",
    ] {
        assert!(
            Settings::from_toml(&format!("{base}{invalid}")).is_err(),
            "accepted {invalid}"
        );
    }
}
