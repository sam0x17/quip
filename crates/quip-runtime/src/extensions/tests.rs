use super::*;
use crate::{
    RuntimePaths, Settings,
    test_support::write_executable,
    trust::{
        ApprovedManifest, ChatPresence, DecidedBy, Eviction, IdentityCache, ScanInput, TrustStore,
        scan_directory,
    },
};
use quip_types::{AgentPermissions, RunId};

/// A shell extension that speaks just enough of the wire format.
const SCRIPT: &str = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"echo","description":"Echo","parameters":{"type":"object"}}],"commands":[{"name":"show","description":"Show"}]}}\n' "$id";;
      *'"type":"invoke_tool"'*)
        printf '%s\n' "$id" >> calls
        printf '{"type":"tool_result","id":%s,"output":"echoed"}\n' "$id";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;

/// A shell extension whose tool and command report the label in its
/// environment and its process ID. It appends a line to `starts` when it
/// starts and to `calls` for each tool call.
const REPORTER: &str = r#"
report() { printf 'label=%s pid=%s' "$QUIP_LABEL" "$$"; }
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' "$$" >> starts
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"report","description":"Report","parameters":{"type":"object"}}],"commands":[{"name":"report","description":"Report"}]}}\n' "$id";;
      *'"type":"invoke_tool"'*)
        printf '%s\n' "$id" >> calls
        printf '{"type":"tool_result","id":%s,"output":"%s"}\n' "$id" "$(report)";;
      *'"type":"run_command"'*)
        printf '{"type":"command_result","id":%s,"output":"%s"}\n' "$id" "$(report)";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;

const REPORT: &str = "ext__fake__report";

struct Fixture {
    directory: tempfile::TempDir,
    extensions: Extensions,
}

impl Fixture {
    fn new(permissions: AgentPermissions) -> Self {
        Self::with_script(permissions, SCRIPT)
    }

    fn with_script(permissions: AgentPermissions, script: &str) -> Self {
        Self::build(permissions, Some(script))
    }

    /// A fixture whose global settings define no extension.
    fn without_global(permissions: AgentPermissions) -> Self {
        Self::build(permissions, None)
    }

    /// A fixture whose global settings enable the extension `fake`, which
    /// runs `script`, unless `script` is `None`.
    fn build(permissions: AgentPermissions, script: Option<&str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        for path in [&paths.state, &paths.config] {
            std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
                .create(path)
                .unwrap();
        }
        let mut settings = Settings::default();
        settings.agents.permissions = permissions;
        if let Some(script) = script {
            let mut extension = ExtensionSettings::new("/bin/sh");
            extension.enabled = true;
            extension.args = vec!["-c".into(), script.into()];
            settings.extensions.insert("fake", extension);
        }
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(settings)
            .unwrap();
        Self {
            extensions: Extensions::new(
                SettingsStore::open(&paths.config).unwrap(),
                true,
                Arc::default(),
                Arc::new(ProjectTrust::new(&paths)),
            ),
            directory,
        }
    }

    fn scope(&mut self, session: SessionId) -> ChatScope {
        let cwd = self.directory.path().canonicalize().unwrap();
        let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        self.extensions.scope(session, &cwd, &environment, None)
    }

    /// A scope whose processes see `label` as `QUIP_LABEL`.
    fn labelled(&mut self, session: SessionId, label: &str) -> ChatScope {
        let cwd = self.directory.path().canonicalize().unwrap();
        let environment = [
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("QUIP_LABEL"), OsString::from(label)),
        ];
        self.extensions.scope(session, &cwd, &environment, None)
    }

    fn running(&self) -> u32 {
        self.extensions.status().unwrap()[0].running_sessions
    }

    /// Lines the extension appended to a file in its working directory.
    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.directory.path().join(name))
            .map_or(0, |text| text.lines().count())
    }

    fn set_permissions(&self, permissions: AgentPermissions) {
        self.update(|settings| settings.agents.permissions = permissions);
    }

    /// Writes `script` as the folder's extension `name`, renaming it into
    /// place as an editor saves a file, so a running copy keeps its own.
    fn write_project(&self, name: &str, script: &str) {
        let directory = self.directory.path().join(".quip/extensions");
        std::fs::create_dir_all(&directory).unwrap();
        // A hidden file is no extension.
        let staged = directory.join(format!(".{name}.new"));
        write_executable(&staged, script);
        std::fs::rename(staged, directory.join(name)).unwrap();
    }

    /// Saves a decision for the folder as the CLI would: trusted with the
    /// resources it holds now, or untrusted.
    fn decide(&self, trusted: bool) {
        let cwd = self.directory.path().canonicalize().unwrap();
        let config = self.directory.path().join("config");
        let scan = scan_directory(
            &ScanInput {
                cwd: &cwd,
                environment: &[],
                config_dir: &config,
            },
            &IdentityCache::new(),
        )
        .unwrap();
        let root = scan.discovery_root.to_str().unwrap().to_owned();
        let approved = trusted.then(|| ApprovedManifest::of(&scan));
        TrustStore::new(&self.directory.path().join("state"))
            .update(
                &|_| ChatPresence::Unknown,
                Eviction::UntrustedGrants,
                |change| {
                    change.set_record(&root, trusted, DecidedBy::Cli, approved);
                    Ok(())
                },
            )
            .unwrap();
    }

    /// Waits until the processes the last reap tick closed have stopped.
    async fn stopped(&mut self) {
        self.extensions
            .cleanup
            .take()
            .expect("the reap tick closed a process")
            .await
            .unwrap();
    }

    fn update(&self, change: impl FnOnce(&mut Settings)) {
        let store = SettingsStore::open(self.directory.path().join("config")).unwrap();
        let snapshot = store.load().unwrap();
        let mut settings = snapshot.settings;
        change(&mut settings);
        store.update(&snapshot.stamp, settings).unwrap();
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            quip_types::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn lease() -> RunLease {
    RunLease {
        run_id: RunId::new(),
        epoch: 1,
    }
}

fn backdate(scope: &ChatScope, by: Duration) {
    let chat = scope.chat.get().expect("the chat has an entry");
    let past = Instant::now().checked_sub(by).unwrap();
    for health in chat.health.lock().unwrap().values_mut() {
        health.observed = past;
    }
    for slot in chat.slots.lock().unwrap().values() {
        if let Some(open) = slot.open.try_lock().unwrap().as_mut() {
            open.last_used = past;
        }
    }
}

#[tokio::test]
async fn status_stays_visible_during_a_long_turn_and_idle_processes_stop_after_it() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let lease = lease();
    // The turn counts in its chat once its first request has added it.
    let turn = TurnExtensions::new(scope.clone(), lease);
    let definitions = turn.definitions(&cancellation).await;
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name, "ext__fake__echo");
    assert_eq!(fixture.running(), 1);

    // A turn that has made no extension request for longer than the idle
    // timeout keeps its process and its status.
    backdate(&scope, IDLE_TIMEOUT * 2);
    fixture.extensions.reap();
    let status = &fixture.extensions.status().unwrap()[0];
    assert_eq!(status.running_sessions, 1);
    assert_eq!(status.identity.as_deref(), Some("fake 1"));

    // After the turn, the idle process stops.
    drop(turn);
    fixture.extensions.reap();
    assert_eq!(fixture.running(), 0);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_agent_permissions_explain_why_commands_are_missing() {
    let mut fixture = Fixture::new(AgentPermissions::RESEARCH);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let list = scope.list_commands(false, &cancellation).await;
    assert!(list.commands.is_empty());
    assert_eq!(
        list.diagnostics,
        ["Extension fake: extensions require full agent permissions in settings"]
    );
    let outcome = scope.run_command("fake", "show", "", &cancellation).await;
    assert_eq!(outcome.failure.as_deref(), Some(RESTRICTED));
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    // Nothing was started, and the chat never needed an entry.
    assert_eq!(fixture.running(), 0);
    assert!(scope.existing_chat().is_none());
}

/// T26: once `/permissions` or `quip settings permissions` widens the
/// permissions, the next list has the commands, without a reload; a
/// narrowing takes them away again.
#[tokio::test]
async fn the_next_list_follows_a_permission_change_without_a_reload() {
    let mut fixture = Fixture::new(AgentPermissions::RESEARCH);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    assert!(
        scope
            .list_commands(false, &cancellation)
            .await
            .commands
            .is_empty()
    );
    let store = SettingsStore::open(fixture.directory.path().join("config")).unwrap();
    store.set_agent_permissions(AgentPermissions::FULL).unwrap();
    let list = scope.list_commands(false, &cancellation).await;
    let names: Vec<_> = list
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    assert_eq!(names, ["show"]);
    assert!(list.diagnostics.is_empty(), "{:?}", list.diagnostics);
    store
        .set_agent_permissions(AgentPermissions::NO_SHELL)
        .unwrap();
    let list = scope.list_commands(false, &cancellation).await;
    assert!(list.commands.is_empty());
    assert_eq!(
        list.diagnostics,
        ["Extension fake: extensions require full agent permissions in settings"]
    );
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_tool_is_dispatched_only_for_the_run_it_was_advertised_to() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let (advertised, other) = (lease(), lease());
    assert_eq!(scope.definitions(advertised, &cancellation).await.len(), 1);
    let arguments = serde_json::json!({});

    // A run that never received the definitions, such as a resumed run or
    // one from before a restart, is refused without reaching the process.
    let refused = scope
        .call(other, "ext__fake__echo", &arguments, &cancellation)
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(text(&refused), NOT_ADVERTISED);
    assert_eq!(fixture.lines("calls"), 0);

    let answered = scope
        .call(advertised, "ext__fake__echo", &arguments, &cancellation)
        .await
        .unwrap();
    assert!(!answered.is_error, "{}", text(&answered));
    assert_eq!(text(&answered), "echoed");
    assert_eq!(fixture.lines("calls"), 1);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_call_waiting_on_a_busy_process_rechecks_permissions_before_dispatch() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let lease = lease();
    assert_eq!(scope.definitions(lease, &cancellation).await.len(), 1);

    // Another request holds the process while the call is admitted.
    let slot = scope.existing_slot("fake").unwrap();
    let busy = slot.open.lock().await;
    let waiting = tokio::spawn({
        let (scope, cancellation) = (scope.clone(), cancellation.clone());
        async move {
            scope
                .call(
                    lease,
                    "ext__fake__echo",
                    &serde_json::json!({}),
                    &cancellation,
                )
                .await
        }
    });
    // The test runtime has one thread: these yields run the call up to the
    // process lock, past its first permission check.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert!(!waiting.is_finished());
    fixture.set_permissions(AgentPermissions::RESEARCH);
    drop(busy);

    let refused = waiting.await.unwrap().unwrap();
    assert!(refused.is_error);
    assert_eq!(
        text(&refused),
        "Extension configuration changed or access was disabled."
    );
    assert_eq!(fixture.lines("calls"), 0);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_requests_back_off_from_an_extension_that_failed_to_start() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, "echo x >> starts; exit 3");
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);
    assert!(fixture.extensions.status().unwrap()[0].last_error.is_some());

    // The next model request skips it instead of waiting for it to fail again.
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);

    // A user command still retries at once.
    scope.list_commands(false, &cancellation).await;
    assert_eq!(fixture.lines("starts"), 2);

    // Once the backoff has passed, a model request tries again.
    backdate(&scope, STARTUP_BACKOFF);
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 3);
    fixture.extensions.shutdown().await.unwrap();
}

/// Each turn has its own adapter, which adds the chat to the table only
/// when it needs a process. The failure an earlier turn recorded still holds
/// back the next turn's first request.
#[tokio::test]
async fn the_startup_backoff_reaches_the_next_turn() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, "echo x >> starts; exit 3");
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let cwd = fixture.directory.path().canonicalize().unwrap();
    let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
    let turn = || {
        fixture.extensions.for_turn(
            Default::default(),
            session,
            lease(),
            &cwd,
            &environment,
            None,
        )
    };
    let first = turn();
    assert!(first.definitions(&cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);
    drop(first);
    let second = turn();
    assert!(second.definitions(&cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1, "the next turn backs off too");
    drop(second);
    fixture.extensions.shutdown().await.unwrap();
}

/// The revision a model request that waited for its slot compares. Only
/// what the definitions depend on changes it, and reading it starts nothing.
#[tokio::test]
async fn the_tool_revision_changes_only_with_what_the_tools_depend_on() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let turn = TurnExtensions::new(fixture.scope(SessionId::new()), lease());
    let first = turn.revision();
    assert!(first.is_some());

    fixture.update(|settings| settings.system_prompt = "Answer briefly.".into());
    assert_eq!(turn.revision(), first, "an unrelated save");

    let edit = |settings: &mut Settings| {
        let mut extension = settings.extensions.0["fake"].clone();
        extension.timeout_seconds = 30;
        settings.extensions.insert("fake", extension);
    };
    fixture.update(edit);
    let edited = turn.revision();
    assert!(edited.is_some() && edited != first);

    fixture.set_permissions(AgentPermissions::RESEARCH);
    assert_eq!(
        turn.revision(),
        None,
        "restricted agents get no extension tools"
    );
    fixture.set_permissions(AgentPermissions::FULL);
    assert_eq!(turn.revision(), edited);

    fixture.update(|settings| {
        let mut extension = settings.extensions.0["fake"].clone();
        extension.enabled = false;
        settings.extensions.insert("fake", extension);
    });
    assert_eq!(turn.revision(), None);
    assert_eq!(fixture.running(), 0);
    assert!(fixture.extensions.status().unwrap()[0].last_error.is_none());
}

/// The reporter as a folder's executable: it reports the label `project`
/// and records its starts and calls in files of its own.
fn project_reporter() -> String {
    format!(
        "#!/bin/sh\nQUIP_LABEL=project\n{}",
        REPORTER
            .replace(">> starts", ">> project-starts")
            .replace(">> calls", ">> project-calls")
    )
}

fn names(definitions: &[ToolDefinition]) -> Vec<&str> {
    definitions
        .iter()
        .map(|definition| definition.name.as_str())
        .collect()
}

/// Explicitly select a file whose exact bytes the fixture already approved.
fn explicit_project(fixture: &mut Fixture) -> ChatScope {
    fixture.write_project("fake", &project_reporter());
    fixture.decide(true);
    let root = fixture.directory.path().canonicalize().unwrap();
    fixture
        .scope(SessionId::new())
        .with_launch(LaunchExtensions {
            no_extensions: true,
            paths: vec![root.join(".quip/extensions/fake")],
        })
}

#[tokio::test]
async fn disabled_extension_aliases_block_explicit_starts_and_live_calls() {
    for hard_link in [false, true] {
        let mut fixture = Fixture::without_global(AgentPermissions::FULL);
        let scope = explicit_project(&mut fixture);
        let path = &scope.launch.paths[0];
        let alias = fixture.directory.path().join("configured");
        if hard_link {
            std::fs::hard_link(path, &alias).unwrap();
        } else {
            std::os::unix::fs::symlink(path, &alias).unwrap();
        }
        fixture.update(|settings| {
            settings
                .extensions
                .insert("other", ExtensionSettings::new(alias));
        });
        let cancellation = Cancellation::new();
        let lease = lease();
        assert!(scope.definitions(lease, &cancellation).await.is_empty());
        assert!(
            scope
                .list_commands(false, &cancellation)
                .await
                .commands
                .is_empty()
        );
        assert!(
            scope
                .run_command("fake", "report", "", &cancellation)
                .await
                .failure
                .is_some()
        );
        assert_eq!(fixture.lines("project-starts"), 0);
        let set_enabled = |enabled| {
            fixture
                .update(|settings| settings.extensions.get_mut("other").unwrap().enabled = enabled);
        };
        set_enabled(true);
        assert_eq!(
            names(&scope.definitions(lease, &cancellation).await),
            [REPORT]
        );
        assert_eq!(fixture.lines("project-starts"), 1);

        if !hard_link {
            fixture.write_project("fake", &project_reporter());
        }
        set_enabled(false);
        let result = scope
            .call(lease, REPORT, &serde_json::json!({}), &cancellation)
            .await
            .unwrap();
        assert!(result.is_error);
        assert_eq!(fixture.lines("project-calls"), 0);
        let statuses = fixture.extensions.status().unwrap();
        let project = statuses.iter().find(|row| row.name == "fake").unwrap();
        assert!(!project.enabled);
        assert_eq!(project.running_sessions, 0);
        fixture.extensions.reap();
        fixture.stopped().await;
        fixture.extensions.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn explicit_extensions_wait_for_a_readable_policy_and_keep_last_good_disables() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    let scope = explicit_project(&mut fixture);
    let settings = fixture.directory.path().join("config/settings.toml");
    let original = std::fs::read(&settings).unwrap();
    let malformed = "[extensions.fake]\nenabled = true\ncommand = 42\n";
    std::fs::write(&settings, malformed).unwrap();
    let cancellation = Cancellation::new();
    assert!(load(&scope.settings).is_err());
    assert!(scope.rescan(&cancellation).await);
    let scanned = scope.scanned().unwrap();
    assert_eq!(scanned.admitted(&scope.trust).len(), 1);
    assert!(scope.launchable("fake").is_none());
    assert!(
        scope
            .list_commands(false, &cancellation)
            .await
            .commands
            .is_empty()
    );

    std::fs::write(&settings, &original).unwrap();
    fixture.update(|settings| {
        settings
            .extensions
            .insert("fake", ExtensionSettings::new("/bin/sh"));
    });
    assert!(scope.launchable("fake").is_none());
    std::fs::write(&settings, malformed).unwrap();
    assert!(scope.launchable("fake").is_none());
    assert_eq!(fixture.lines("project-starts"), 0);

    std::fs::write(&settings, original).unwrap();
    assert!(scope.launchable("fake").is_some());
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_project_extension_starts_only_while_a_decision_admits_it() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    fixture.write_project("fake", &project_reporter());
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let arguments = serde_json::json!({});

    // Undecided, it is not offered, lists no command, starts nothing and
    // refuses a guessed call and a typed command.
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(
        scope.list_commands(false, &cancellation).await,
        ExtensionCommandList::default()
    );
    let refused = scope
        .call(lease(), REPORT, &arguments, &cancellation)
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(text(&refused), ACCESS_CHANGED);
    let outcome = scope.run_command("fake", "report", "", &cancellation).await;
    assert_eq!(outcome.failure.as_deref(), Some(NOT_TRUSTED));
    assert_eq!(fixture.lines("project-starts"), 0);
    // A chat with nothing to start has no entry, so status has no row.
    assert!(scope.existing_chat().is_none());
    assert!(fixture.extensions.status().unwrap().is_empty());

    // Trusted, its tool and command reach one process in the chat's folder.
    fixture.decide(true);
    let lease = lease();
    assert_eq!(
        names(&scope.definitions(lease, &cancellation).await),
        [REPORT]
    );
    let answered = text(
        &scope
            .call(lease, REPORT, &arguments, &cancellation)
            .await
            .unwrap(),
    );
    assert!(answered.starts_with("label=project pid="), "{answered}");
    let command = scope.run_command("fake", "report", "", &cancellation).await;
    assert_eq!(command.failure, None);
    assert_eq!(command.output, answered);
    let listed = scope.list_commands(false, &cancellation).await;
    assert_eq!(listed.commands.len(), 1);
    assert_eq!(listed.commands[0].extension, "fake");
    assert_eq!(fixture.lines("project-starts"), 1);
    let [status] = &fixture.extensions.status().unwrap()[..] else {
        panic!("expected the project extension's row");
    };
    assert_eq!(status.source, ResourceSource::Project);
    let cwd = fixture.directory.path().canonicalize().unwrap();
    assert_eq!(status.project_root.as_deref(), cwd.to_str());
    assert!(status.enabled);
    assert_eq!(status.running_sessions, 1);
    assert_eq!(status.identity.as_deref(), Some("fake 1"));
    assert_eq!(status.tools, [REPORT]);

    // A decision saved elsewhere refuses the next call before dispatch,
    // drops the tool from the next request, and the reap tick stops the
    // process.
    fixture.decide(false);
    let refused = scope
        .call(lease, REPORT, &arguments, &cancellation)
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(text(&refused), ACCESS_CHANGED);
    assert_eq!(fixture.lines("project-calls"), 1);
    assert!(scope.definitions(lease, &cancellation).await.is_empty());
    fixture.extensions.reap();
    assert!(scope.existing_slot("fake").is_none());
    fixture.stopped().await;
    assert!(!alive(pid(&answered)));
    let [status] = &fixture.extensions.status().unwrap()[..] else {
        panic!("expected the project extension's row");
    };
    assert!(!status.enabled);
    assert_eq!(status.running_sessions, 0);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_admitted_project_extension_replaces_a_global_one_of_its_name() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, REPORTER);
    fixture.write_project("fake", &project_reporter());
    let scope = fixture.labelled(SessionId::new(), "global");
    let cancellation = Cancellation::new();
    let arguments = serde_json::json!({});

    // Pending, it leaves the global extension serving.
    let first = lease();
    assert_eq!(
        names(&scope.definitions(first, &cancellation).await),
        [REPORT]
    );
    let global = text(
        &scope
            .call(first, REPORT, &arguments, &cancellation)
            .await
            .unwrap(),
    );
    assert!(global.starts_with("label=global pid="), "{global}");

    // Admitted, it takes the global one's place in this chat.
    fixture.decide(true);
    let lease = lease();
    assert_eq!(
        names(&scope.definitions(lease, &cancellation).await),
        [REPORT]
    );
    let project = text(
        &scope
            .call(lease, REPORT, &arguments, &cancellation)
            .await
            .unwrap(),
    );
    assert!(project.starts_with("label=project pid="), "{project}");
    assert_eq!(fixture.lines("calls"), 1);
    assert_eq!(fixture.lines("project-calls"), 1);
    let statuses = fixture.extensions.status().unwrap();
    let [global_row, project_row] = &statuses[..] else {
        panic!(
            "expected a global and a project row, got {}",
            statuses.len()
        );
    };
    assert_eq!(global_row.source, ResourceSource::Global);
    assert!(global_row.enabled);
    assert_eq!(global_row.running_sessions, 0);
    assert_eq!(project_row.source, ResourceSource::Project);
    assert_eq!(project_row.running_sessions, 1);

    // A call the run was offered by the project extension is refused once
    // a revocation hands the name back to the global one.
    fixture.decide(false);
    let refused = scope
        .call(lease, REPORT, &arguments, &cancellation)
        .await
        .unwrap();
    assert_eq!(text(&refused), ACCESS_CHANGED);
    assert_eq!(fixture.lines("calls"), 1);
    assert_eq!(fixture.lines("project-calls"), 1);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_changed_project_executable_never_starts() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    fixture.write_project("fake", &project_reporter());
    fixture.decide(true);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    assert_eq!(scope.definitions(lease(), &cancellation).await.len(), 1);
    assert_eq!(fixture.lines("project-starts"), 1);
    let admitted = scope.launchable("fake").unwrap();

    // Edited after the decision, it leaves the next request, and the reap
    // tick stops the process that runs the old file.
    fixture.write_project("fake", &format!("{}# edited\n", project_reporter()));
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    fixture.extensions.reap();
    assert!(scope.existing_slot("fake").is_none());
    let [status] = &fixture.extensions.status().unwrap()[..] else {
        panic!("expected the project extension's row");
    };
    assert!(!status.enabled);
    assert_eq!(status.running_sessions, 0);

    // A start of what the decision admitted is refused, since the chat's
    // latest scan holds the edited file, which no decision covers.
    let slot = scope.slot("fake").unwrap();
    let refused = scope.open(&slot, &admitted, &cancellation).await;
    assert!(matches!(refused, Err(StartError::Changed)));
    assert_eq!(fixture.lines("project-starts"), 1);

    // Trusting the edited file starts it again.
    fixture.decide(true);
    assert_eq!(scope.definitions(lease(), &cancellation).await.len(), 1);
    assert_eq!(fixture.lines("project-starts"), 2);

    // Edited again after the scan that admitted it, the start's own check
    // of the file refuses it before the process runs.
    let admitted = scope.launchable("fake").unwrap();
    let mut open = slot.open.lock().await;
    let mut previous = open.take().expect("the admitted process");
    previous.session.shutdown().await;
    fixture.write_project("fake", &format!("{}# edited twice\n", project_reporter()));
    let Err(StartError::Failed(refused)) = scope.start(&slot, open, &admitted, &cancellation).await
    else {
        panic!("expected the start to check the file");
    };
    assert_eq!(
        refused,
        "extension was not started: executable changed since it was trusted"
    );
    assert_eq!(fixture.lines("project-starts"), 2);
    fixture.extensions.shutdown().await.unwrap();
}

/// A decision binds the executable's path and content, so a change to its
/// status alone, such as a checkout or a build that writes the same bytes
/// again, keeps the running process and its tools, and a process that exits
/// starts again once its file still holds those bytes.
#[tokio::test]
async fn a_project_extension_keeps_its_process_while_its_executable_holds_the_same_bytes() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    fixture.write_project("fake", &project_reporter());
    fixture.decide(true);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let arguments = serde_json::json!({});
    let first = lease();
    assert_eq!(
        names(&scope.definitions(first, &cancellation).await),
        [REPORT]
    );
    let answered = text(
        &scope
            .call(first, REPORT, &arguments, &cancellation)
            .await
            .unwrap(),
    );

    // Saved again as a new file with the same bytes, it keeps its tools,
    // also while a command holds the process, and the process serves on.
    fixture.write_project("fake", &project_reporter());
    let slot = scope.existing_slot("fake").unwrap();
    let busy = slot.open.lock().await;
    let lease = lease();
    assert_eq!(
        names(&scope.definitions(lease, &cancellation).await),
        [REPORT]
    );
    drop(busy);
    let again = scope
        .call(lease, REPORT, &arguments, &cancellation)
        .await
        .unwrap();
    assert!(!again.is_error, "{}", text(&again));
    assert_eq!(text(&again), answered);
    assert_eq!(
        names(&scope.definitions(lease, &cancellation).await),
        [REPORT]
    );
    fixture.extensions.reap();
    assert_eq!(fixture.lines("project-starts"), 1);
    let [status] = &fixture.extensions.status().unwrap()[..] else {
        panic!("expected the project extension's row");
    };
    assert_eq!(status.running_sessions, 1);

    // Once the process exits, the next request starts it again from the
    // same bytes. The shell's `kill` is used, as in `alive`, since a system
    // without procps has no `/bin/kill`.
    let killed = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill {}", pid(&answered))])
        .status()
        .unwrap();
    assert!(killed.success());
    tokio::time::timeout(PATIENCE, async {
        loop {
            let mut open = slot.open.lock().await;
            if !open.as_mut().unwrap().session.is_running() {
                break;
            }
            drop(open);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the process exits");
    assert_eq!(
        names(&scope.definitions(lease, &cancellation).await),
        [REPORT]
    );
    assert_eq!(fixture.lines("project-starts"), 2);
    fixture.extensions.shutdown().await.unwrap();
}

/// How long a test waits for a task to reach a point.
const PATIENCE: Duration = Duration::from_secs(10);

/// Waits until `count` requests besides the chat's table hold `slot`, such
/// as requests that wait for its process.
async fn held_by(slot: &Arc<Slot>, count: usize) {
    tokio::time::timeout(PATIENCE, async {
        while Arc::strong_count(slot) < count + 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the requests reach the slot");
}

/// A command or listing that waits for a busy process checks the chat's
/// access again once the process is free: a revocation or a disabled
/// extension saved meanwhile neither reaches the running process nor starts
/// one that has exited.
#[tokio::test]
async fn a_command_waiting_on_a_busy_process_rechecks_access_before_it_is_sent() {
    for (project, exited) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("project {project}, exited {exited}");
        let mut fixture = if project {
            let fixture = Fixture::without_global(AgentPermissions::FULL);
            fixture.write_project("fake", &project_reporter());
            fixture.decide(true);
            fixture
        } else {
            Fixture::with_script(AgentPermissions::FULL, REPORTER)
        };
        let starts = if project { "project-starts" } else { "starts" };
        let scope = fixture.scope(SessionId::new());
        let cancellation = Cancellation::new();
        let first = scope.run_command("fake", "report", "", &cancellation).await;
        assert_eq!(first.failure, None, "{case}");
        assert_eq!(fixture.lines(starts), 1, "{case}");

        // Another command holds the process, which may exit meanwhile, while
        // a command (and, with no last start to answer from, a listing) waits.
        let slot = scope.existing_slot("fake").unwrap();
        let mut busy = slot.open.lock().await;
        if exited {
            let mut previous = busy.take().unwrap();
            previous.session.shutdown().await;
            slot.clear();
        }
        let command = tokio::spawn({
            let (scope, cancellation) = (scope.clone(), cancellation.clone());
            async move { scope.run_command("fake", "report", "", &cancellation).await }
        });
        let listing = exited.then(|| {
            let (scope, cancellation) = (scope.clone(), cancellation.clone());
            tokio::spawn(async move { scope.list_commands(false, &cancellation).await })
        });
        held_by(&slot, 1 + usize::from(exited)).await;
        if project {
            fixture.decide(false);
        } else {
            fixture.update(|settings| {
                settings.extensions.get_mut("fake").unwrap().enabled = false;
            });
        }
        drop(busy);

        let refused = command.await.unwrap();
        let reason = if project {
            NOT_TRUSTED
        } else {
            "extension is disabled or not configured"
        };
        assert_eq!(refused.failure.as_deref(), Some(reason), "{case}");
        assert_eq!(refused.output, "", "{case}");
        if let Some(listing) = listing {
            assert_eq!(
                listing.await.unwrap(),
                ExtensionCommandList::default(),
                "{case}"
            );
        }
        assert_eq!(fixture.lines(starts), 1, "{case}");
        fixture.extensions.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_linked_project_extension_starts_from_the_file_it_leads_to() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    let tools = fixture.directory.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    let target = tools.join("fake.sh");
    write_executable(
        &target,
        &project_reporter().replacen('\n', "\nprintf '%s\\n' \"$0\" >> started-as\n", 1),
    );
    let extensions = fixture.directory.path().join(".quip/extensions");
    std::fs::create_dir_all(&extensions).unwrap();
    std::os::unix::fs::symlink("../../tools/fake.sh", extensions.join("fake")).unwrap();
    fixture.decide(true);
    let scope = fixture.scope(SessionId::new());
    assert_eq!(
        names(&scope.definitions(lease(), &Cancellation::new()).await),
        [REPORT]
    );
    let started = std::fs::read_to_string(fixture.directory.path().join("started-as")).unwrap();
    assert_eq!(
        started.trim_end(),
        target.canonicalize().unwrap().to_str().unwrap()
    );
    fixture.extensions.shutdown().await.unwrap();
}

/// The process ID in a report.
fn pid(report: &str) -> &str {
    report.split_once(" pid=").unwrap().1
}

/// Whether the process `pid` still runs, or has exited and not been reaped.
fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn requests_outside_a_turn_use_its_process_until_the_turn_ends() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, REPORTER);
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let arguments = serde_json::json!({});
    let lease = lease();
    let turn = TurnExtensions::new(fixture.labelled(session, "before"), lease);
    assert_eq!(turn.scope.definitions(lease, &cancellation).await.len(), 1);
    let first = text(
        &turn
            .scope
            .call(lease, REPORT, &arguments, &cancellation)
            .await
            .unwrap(),
    );
    assert!(first.starts_with("label=before pid="), "{first}");

    // A command and a listing from a chat whose binding changed during the
    // turn reach the turn's process instead of replacing it.
    let refreshed = fixture.labelled(session, "after");
    let during = refreshed
        .run_command("fake", "report", "", &cancellation)
        .await;
    assert_eq!(during.failure, None);
    assert_eq!(during.output, first);
    let listed = refreshed.list_commands(false, &cancellation).await;
    assert_eq!(listed.commands.len(), 1);
    let again = turn
        .scope
        .call(lease, REPORT, &arguments, &cancellation)
        .await
        .unwrap();
    assert!(!again.is_error, "{}", text(&again));
    assert_eq!(text(&again), first);

    // The first request after the turn starts the process again with the
    // new binding.
    drop(turn);
    let after = refreshed
        .run_command("fake", "report", "", &cancellation)
        .await;
    assert!(after.output.starts_with("label=after pid="), "{after:?}");
    assert_ne!(pid(&after.output), pid(&first));
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_turn_restarts_a_process_another_binding_started_before_calling_it() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, REPORTER);
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let before = fixture.labelled(session, "before");
    let first = before
        .run_command("fake", "report", "", &cancellation)
        .await
        .output;
    assert!(first.starts_with("label=before pid="), "{first}");

    // A command still holds that process when a turn with a refreshed
    // binding lists its tools, so the turn gets its last manifest.
    let slot = before.existing_slot("fake").unwrap();
    let busy = slot.open.lock().await;
    let lease = lease();
    let turn = TurnExtensions::new(fixture.labelled(session, "after"), lease);
    assert_eq!(turn.scope.definitions(lease, &cancellation).await.len(), 1);
    drop(busy);

    // The call starts the process again with the turn's binding first.
    let answered = turn
        .scope
        .call(lease, REPORT, &serde_json::json!({}), &cancellation)
        .await
        .unwrap();
    assert!(!answered.is_error, "{}", text(&answered));
    let answered = text(&answered);
    assert!(answered.starts_with("label=after pid="), "{answered}");
    assert_ne!(pid(&answered), pid(&first));
    // Later requests reach that process.
    let command = before
        .run_command("fake", "report", "", &cancellation)
        .await;
    assert_eq!(command.output, answered);
    drop(turn);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_call_rechecks_access_before_starting_the_turns_process_again() {
    type Revoke = fn(&mut Settings);
    let revocations: [(&str, Revoke); 3] = [
        ("disabled", |settings| {
            settings.extensions.get_mut("fake").unwrap().enabled = false;
        }),
        ("restricted", |settings| {
            settings.agents.permissions = AgentPermissions::RESEARCH;
        }),
        ("redefined", |settings| {
            settings.extensions.get_mut("fake").unwrap().timeout_seconds += 1;
        }),
    ];
    for (case, revoke) in revocations {
        let mut fixture = Fixture::with_script(AgentPermissions::FULL, REPORTER);
        let session = SessionId::new();
        let cancellation = Cancellation::new();
        let before = fixture.labelled(session, "before");
        let first = before
            .run_command("fake", "report", "", &cancellation)
            .await;
        assert_eq!(first.failure, None, "{case}");
        assert_eq!(fixture.lines("starts"), 1, "{case}");

        // A command holds that process while a turn with another binding
        // lists its tools and calls one, so the call waits to restart it.
        let slot = before.existing_slot("fake").unwrap();
        let busy = slot.open.lock().await;
        let lease = lease();
        let turn = TurnExtensions::new(fixture.labelled(session, "after"), lease);
        assert_eq!(
            turn.scope.definitions(lease, &cancellation).await.len(),
            1,
            "{case}"
        );
        let waiting = tokio::spawn({
            let (scope, cancellation) = (turn.scope.clone(), cancellation.clone());
            async move {
                scope
                    .call(lease, REPORT, &serde_json::json!({}), &cancellation)
                    .await
            }
        });
        // The test runtime has one thread: these yields run the call up to
        // the process lock, past its first access check.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished(), "{case}");
        fixture.update(revoke);
        drop(busy);

        // The call is refused without starting a process.
        let refused = waiting.await.unwrap().unwrap();
        assert!(refused.is_error, "{case}");
        assert_eq!(
            text(&refused),
            "Extension configuration changed or access was disabled.",
            "{case}"
        );
        assert_eq!(fixture.lines("starts"), 1, "{case}");
        assert_eq!(fixture.lines("calls"), 0, "{case}");
        drop(turn);
        fixture.extensions.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_turn_keeps_a_process_another_scope_started_with_the_same_launch() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, REPORTER);
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let first = fixture
        .labelled(session, "same")
        .run_command("fake", "report", "", &cancellation)
        .await
        .output;
    assert!(first.starts_with("label=same pid="), "{first}");

    // A turn whose binding has the same values, apart from a stale `PWD`
    // that every launch replaces, lists and calls the tool in that process.
    let cwd = fixture.directory.path().canonicalize().unwrap();
    let environment = [
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("PWD"), OsString::from("/elsewhere")),
        (OsString::from("QUIP_LABEL"), OsString::from("same")),
    ];
    let lease = lease();
    let scope = fixture.extensions.scope(session, &cwd, &environment, None);
    let turn = TurnExtensions::new(scope, lease);
    assert_eq!(turn.scope.definitions(lease, &cancellation).await.len(), 1);
    let answered = turn
        .scope
        .call(lease, REPORT, &serde_json::json!({}), &cancellation)
        .await
        .unwrap();
    assert!(!answered.is_error, "{}", text(&answered));
    assert_eq!(text(&answered), first);
    assert_eq!(fixture.lines("starts"), 1);
    drop(turn);
    fixture.extensions.shutdown().await.unwrap();
}

#[test]
fn a_chat_uses_its_newest_running_turns_placement_until_its_last_turn_ends() {
    let pins = Pins::default();
    let (session, other) = (SessionId::new(), SessionId::new());
    let placement = |cwd: &str| {
        Arc::new(Placement {
            cwd: PathBuf::from(cwd),
            environment: Vec::new(),
        })
    };
    let (older, newer) = (placement("/older"), placement("/newer"));
    pins.pin(session, older.clone());
    pins.pin(session, newer.clone());
    assert!(Arc::ptr_eq(&pins.newest(session).unwrap(), &newer));
    assert!(pins.newest(other).is_none());

    pins.unpin(session, &newer);
    assert!(Arc::ptr_eq(&pins.newest(session).unwrap(), &older));
    // Another chat's turn, or a placement this chat never pinned, changes
    // nothing.
    pins.unpin(other, &older);
    pins.unpin(session, &newer);
    assert!(Arc::ptr_eq(&pins.newest(session).unwrap(), &older));

    pins.unpin(session, &older);
    assert!(pins.newest(session).is_none());
    assert!(pins.lock().is_empty());
}

#[tokio::test]
async fn a_different_launch_cannot_withdraw_an_advertised_extension() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    let active = explicit_project(&mut fixture);
    let cancellation = Cancellation::new();
    let lease = lease();
    assert_eq!(
        names(&active.definitions(lease, &cancellation).await),
        [REPORT]
    );
    let other = fixture.scope(active.session).with_launch(LaunchExtensions {
        no_extensions: true,
        paths: Vec::new(),
    });
    assert!(
        other
            .list_commands(false, &cancellation)
            .await
            .commands
            .is_empty()
    );
    fixture.extensions.reap();
    let result = active
        .call(lease, REPORT, &serde_json::json!({}), &cancellation)
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(fixture.lines("project-calls"), 1);
    fixture.decide(false);
    fixture.extensions.reap();
    assert!(active.existing_slot("fake").is_none());
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_disabled_executable_cannot_run_under_its_discovered_alias() {
    let mut fixture = Fixture::without_global(AgentPermissions::FULL);
    fixture.write_project("fake", &project_reporter());
    let root = fixture.directory.path().canonicalize().unwrap();
    let explicit = root.join(".quip/extensions/fake");
    let other = root.join(".quip/extensions/alternate");
    std::fs::hard_link(&explicit, &other).unwrap();
    fixture.decide(true);
    fixture.update(|settings| {
        settings
            .extensions
            .insert("off", ExtensionSettings::new(explicit.clone()));
    });
    let scope = fixture
        .scope(SessionId::new())
        .with_launch(LaunchExtensions {
            no_extensions: false,
            paths: vec![explicit],
        });
    let cancellation = Cancellation::new();
    assert!(scope.rescan(&cancellation).await);
    assert!(scope.launchable("fake").is_none());
    assert!(scope.launchable("alternate").is_none());
    assert_eq!(fixture.lines("project-starts"), 0);
    fixture.update(|settings| settings.extensions.get_mut("off").unwrap().enabled = true);
    assert!(scope.launchable("alternate").is_some());
    fixture.update(|settings| settings.extensions.get_mut("off").unwrap().enabled = false);
    assert!(scope.launchable("alternate").is_none());
    fixture.extensions.shutdown().await.unwrap();
}
