use super::*;
use crate::settings::AgentsRead;
use std::path::PathBuf;

const NO_SHELL: AgentPermissions = AgentPermissions::NO_SHELL;

/// A settings file this build cannot save whole: an unknown top-level key
/// and a newer Quip's `[agents.child_models]`, under read-only permissions.
const UNKNOWN: &str = "# Keep this comment\nschema_version = 1\nrevision = 4\nfuture_switch = true\n\n[execution]\nmode = \"journal_only\"\n\n[agents]\nmax_depth = 3 # deep enough\n\n[agents.permissions]\nfiles = \"read\" # chosen in /settings\nshell = false\nbrowser = true\nspawn = true\n\n[agents.child_models]\nallow = \"ask\"\n";

/// What stops a daemon reading [`UNKNOWN`] whole, as it names it.
const UNREAD: &str = "agents.child_models is unknown, future_switch is unknown";

struct Saved {
    _root: tempfile::TempDir,
    store: SettingsStore,
    file: PathBuf,
}

impl Saved {
    /// A store whose `settings.toml` holds `text`, private like one Quip wrote.
    fn new(text: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        store.initialize(Settings::default()).unwrap();
        // As in a daemon, the defaults were read whole before, so a file
        // read only in part may allow as much as they do.
        assert!(matches!(store.load_agents(), AgentsRead::Ready { .. }));
        let file = root.path().join("config/settings.toml");
        std::fs::write(&file, text).unwrap();
        Self {
            _root: root,
            store,
            file,
        }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }

    /// The permissions the daemon reads before each use.
    fn in_force(&self) -> AgentPermissions {
        match self.store.load_agents() {
            AgentsRead::Ready { tables, .. } => tables.agents.permissions,
            read => panic!("unexpected read {read:?}"),
        }
    }
}

/// T36: the writer works on a file that a whole-file save refuses, and keeps
/// what it does not know, the comments and the other `[agents]` keys.
#[test]
fn writes_only_the_permissions_of_a_file_with_keys_this_build_does_not_know() {
    let saved = Saved::new(UNKNOWN);
    assert!(matches!(
        saved.store.load(),
        Err(SettingsError::UnknownSetting(_))
    ));
    let written = saved
        .store
        .set_agent_permissions(AgentPermissions::FULL)
        .unwrap();
    assert_eq!(
        written,
        AgentPermissionsWrite {
            previous: Some(AgentPermissions::RESEARCH),
            changed: true,
            unread: Some(UNREAD.into()),
            held: None,
        }
    );
    let text = saved.text();
    assert_eq!(
        text,
        UNKNOWN
            .replace("revision = 4", "revision = 5")
            .replace("files = \"read\" #", "files = \"read_write\" #")
            .replace("shell = false", "shell = true")
    );
    assert_eq!(saved.in_force(), AgentPermissions::FULL);

    // The same permissions again change nothing, not even the revision.
    let again = saved
        .store
        .set_agent_permissions(AgentPermissions::FULL)
        .unwrap();
    assert_eq!(
        again,
        AgentPermissionsWrite {
            previous: Some(AgentPermissions::FULL),
            changed: false,
            unread: Some(UNREAD.into()),
            held: None,
        }
    );
    assert_eq!(saved.text(), text);
}

/// A daemon that last read the file whole under read-only permissions lets
/// a file it reads only in part allow no more, so the writer names what
/// stops the whole read; a narrowing applies at once.
#[test]
fn names_what_keeps_a_widening_waiting() {
    let whole = |text: &str| {
        text.replace("future_switch = true\n", "")
            .replace("\n[agents.child_models]\nallow = \"ask\"\n", "")
    };
    let saved = Saved::new(&whole(UNKNOWN));
    assert_eq!(saved.in_force(), AgentPermissions::RESEARCH);
    std::fs::write(&saved.file, UNKNOWN).unwrap();
    let written = saved
        .store
        .set_agent_permissions(AgentPermissions::FULL)
        .unwrap();
    assert_eq!(written.unread.as_deref(), Some(UNREAD));
    assert_eq!(saved.in_force(), AgentPermissions::RESEARCH);
    // A change that narrows what the file itself held still names the
    // problem: no-shell is narrower than full but wider than read-only,
    // the most the daemon allows, which a writer cannot see.
    let written = saved.store.set_agent_permissions(NO_SHELL).unwrap();
    assert_eq!(written.previous, Some(AgentPermissions::FULL));
    assert_eq!(written.unread.as_deref(), Some(UNREAD));
    assert_eq!(saved.in_force(), AgentPermissions::RESEARCH);
    let narrower = AgentPermissions {
        browser: false,
        ..AgentPermissions::RESEARCH
    };
    saved.store.set_agent_permissions(narrower).unwrap();
    assert_eq!(saved.in_force(), narrower);
    // Fixed, the file reads whole and its permissions apply.
    std::fs::write(&saved.file, whole(&saved.text())).unwrap();
    let fixed = saved
        .store
        .set_agent_permissions(AgentPermissions::FULL)
        .unwrap();
    assert_eq!(fixed.unread, None);
    assert_eq!(saved.in_force(), AgentPermissions::FULL);
}

/// A file whose other agent settings the daemon cannot read holds agent
/// work whatever the permissions say, and the writer names why. Setting a
/// preset still works on it, but not on a file that is not TOML or that
/// another Quip version wrote, and the writer says so before a write.
#[test]
fn names_what_holds_agent_work_and_whether_a_preset_can_be_set() {
    let held = UNKNOWN.replace("max_depth = 3", "max_depth = 0");
    let saved = Saved::new(&held);
    assert_eq!(
        saved.store.load_agents(),
        AgentsRead::Held("agents.max_depth is invalid".into())
    );
    assert!(saved.store.agent_permissions_refusal().is_none());
    let written = saved.store.set_agent_permissions(NO_SHELL).unwrap();
    assert!(written.changed);
    assert_eq!(written.unread, None);
    assert_eq!(written.held.as_deref(), Some("agents.max_depth is invalid"));
    assert_eq!(
        saved.store.load_agents(),
        AgentsRead::Held("agents.max_depth is invalid".into())
    );
    let again = saved.store.set_agent_permissions(NO_SHELL).unwrap();
    assert!(!again.changed);
    assert_eq!(again.held.as_deref(), Some("agents.max_depth is invalid"));

    assert!(
        Saved::new(UNKNOWN)
            .store
            .agent_permissions_refusal()
            .is_none()
    );
    for (text, refusal) in [
        ("schema_version = 1\n[agents\n", "syntax error"),
        ("schema_version = 2\n", "another Quip version"),
        (
            "schema_version = 1\nagents = 5\n",
            "a form Quip cannot edit",
        ),
    ] {
        let saved = Saved::new(text);
        let error = saved.store.agent_permissions_refusal().unwrap();
        assert!(error.to_string().contains(refusal), "{text}: {error}");
        assert_eq!(saved.text(), text);
    }
    let root = tempfile::tempdir().unwrap();
    let missing = SettingsStore::open(root.path().join("config")).unwrap();
    assert!(missing.agent_permissions_refusal().is_none());
}

/// A file without `[agents.permissions]`, or without `[agents]`, gets the
/// table; one that `[agents]` keeps inline or dotted gets it in that form.
#[test]
fn adds_the_table_in_the_form_the_file_uses_for_agents() {
    let base = "schema_version = 1\nrevision = 0\n\n[execution]\nmode = \"journal_only\"\n";
    let saved = Saved::new(base);
    let written = saved.store.set_agent_permissions(NO_SHELL).unwrap();
    assert_eq!(written.previous, Some(AgentPermissions::FULL));
    assert_eq!(
        saved.text(),
        base.replace("revision = 0", "revision = 1")
            + "\n[agents.permissions]\nfiles = \"read_write\"\nshell = false\nbrowser = true\nspawn = true\n"
    );
    assert_eq!(
        saved.store.load().unwrap().settings.agents.permissions,
        NO_SHELL
    );

    let inline = base.replace(
        "revision = 0\n",
        "revision = 0\nagents = { max_depth = 3 }\n",
    );
    let saved = Saved::new(&inline);
    saved.store.set_agent_permissions(NO_SHELL).unwrap();
    let settings = saved.store.load().unwrap().settings;
    assert_eq!(settings.agents.permissions, NO_SHELL);
    assert_eq!(settings.agents.max_depth.get(), 3);
    let text = saved.text();
    assert!(
        text.contains(
            "permissions = { files = \"read_write\", shell = false, browser = true, spawn = true } }"
        ),
        "{text}"
    );

    let dotted = base.replace(
        "revision = 0\n",
        "revision = 0\nagents.permissions.shell = false\nagents.permissions.files = \"read_write\"\n",
    );
    let saved = Saved::new(&dotted);
    let written = saved
        .store
        .set_agent_permissions(AgentPermissions::RESEARCH)
        .unwrap();
    assert_eq!(written.previous, None, "browser and spawn were missing");
    let text = saved.text();
    assert!(
        text.contains("agents.permissions.files = \"read\"\n"),
        "{text}"
    );
    assert!(
        text.contains("agents.permissions.browser = true\n"),
        "{text}"
    );
    assert_eq!(
        saved.store.load().unwrap().settings.agents.permissions,
        AgentPermissions::RESEARCH
    );
}

/// T36: a file that is not TOML, or that another Quip version wrote, is
/// refused with what to do and left as it was; so is a table the writer
/// cannot edit, and permissions that the settings would refuse.
#[test]
fn refuses_files_it_cannot_edit_and_leaves_them_alone() {
    for (text, message) in [
        (
            "schema_version = 1\nrevision = 1\n[agents.permissions\nfiles = \"read\"\n",
            "settings.toml has a syntax error; fix it first (quip doctor shows where).",
        ),
        (
            "schema_version = 2\nrevision = 1\n[execution]\nmode = \"journal_only\"\n",
            "settings.toml was written by another Quip version; use that version to change it.",
        ),
        (
            "revision = 1\n[execution]\nmode = \"journal_only\"\n",
            "settings.toml was written by another Quip version; use that version to change it.",
        ),
        (
            "schema_version = 1\nrevision = 1\nagents = 5\n",
            "settings.toml has agents or agents.permissions in a form Quip cannot edit; fix it first (quip doctor shows where).",
        ),
        (
            "schema_version = 1\nrevision = 1\n[agents]\npermissions = \"full\"\n",
            "settings.toml has agents or agents.permissions in a form Quip cannot edit; fix it first (quip doctor shows where).",
        ),
        (
            "schema_version = 1\nrevision = 1\n[agents.permissions.shell]\nalways = true\n",
            "settings.toml has agents or agents.permissions in a form Quip cannot edit; fix it first (quip doctor shows where).",
        ),
    ] {
        let saved = Saved::new(text);
        let error = saved
            .store
            .set_agent_permissions(AgentPermissions::FULL)
            .unwrap_err();
        assert_eq!(error.to_string(), message, "{text}");
        assert_eq!(saved.text(), text);
    }
    let saved = Saved::new(UNKNOWN);
    let shell_without_writes = AgentPermissions {
        files: AgentFileAccess::Read,
        ..AgentPermissions::FULL
    };
    assert!(matches!(
        saved.store.set_agent_permissions(shell_without_writes),
        Err(AgentPermissionsError::ShellWithoutWrites)
    ));
    assert_eq!(saved.text(), UNKNOWN);
}

/// Without a file, full access is already in force and nothing is written;
/// other permissions write the defaults with them.
#[test]
fn a_missing_file_is_written_only_for_permissions_other_than_the_defaults() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let store = SettingsStore::open(&config).unwrap();
    assert_eq!(
        store.set_agent_permissions(AgentPermissions::FULL).unwrap(),
        AgentPermissionsWrite {
            previous: Some(AgentPermissions::FULL),
            changed: false,
            unread: None,
            held: None,
        }
    );
    assert!(!config.exists());
    let written = store.set_agent_permissions(NO_SHELL).unwrap();
    assert!(written.changed);
    assert_eq!(written.previous, Some(AgentPermissions::FULL));
    let snapshot = store.load().unwrap();
    assert_eq!(
        snapshot.settings,
        Settings {
            agents: AgentSettings {
                permissions: NO_SHELL,
                ..AgentSettings::default()
            },
            ..Settings::default()
        }
    );
}

/// T36: a hand edit saved between the read and the write is kept, and the
/// permissions are written onto it. One saved before every attempt wins,
/// and the writer says so.
#[test]
fn a_hand_edit_during_the_write_is_kept_and_the_write_tried_again() {
    let saved = Saved::new(UNKNOWN);
    let edited = UNKNOWN.replace("max_depth = 3", "max_depth = 4");
    let mut races = 0;
    let written = saved
        .store
        .write_agent_permissions(AgentPermissions::FULL, || {
            races += 1;
            if races == 1 {
                std::fs::write(&saved.file, &edited).unwrap();
            }
        })
        .unwrap();
    assert_eq!(races, 2);
    assert!(written.changed);
    let text = saved.text();
    assert!(text.contains("max_depth = 4 # deep enough"), "{text}");
    assert!(text.contains("files = \"read_write\""), "{text}");
    assert_eq!(saved.in_force(), AgentPermissions::FULL);

    let saved = Saved::new(UNKNOWN);
    let mut races = 0;
    let error = saved
        .store
        .write_agent_permissions(AgentPermissions::FULL, || {
            races += 1;
            std::fs::write(&saved.file, format!("{UNKNOWN}# edit {races}\n")).unwrap();
        })
        .unwrap_err();
    assert!(matches!(error, AgentPermissionsError::Changing), "{error}");
    assert_eq!(races, 4, "one write and three retries");
    assert_eq!(saved.text(), format!("{UNKNOWN}# edit 4\n"));
}
