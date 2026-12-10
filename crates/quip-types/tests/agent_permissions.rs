use quip_types::{AgentFileAccess, AgentPermissionRequest, AgentPermissions, AgentSpawnArgs};
use serde_json::json;

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

fn request(value: serde_json::Value) -> AgentPermissionRequest {
    serde_json::from_value(value).unwrap()
}

/// A complete request reads and writes as the permissions do, so `quip agent
/// spawn` and stored `agent_spawn` arguments read as before.
#[test]
fn a_complete_request_reads_and_writes_as_the_permissions() {
    for permissions in [AgentPermissions::FULL, AgentPermissions::RESEARCH, NO_SHELL] {
        let complete = AgentPermissionRequest::from(permissions);
        assert_eq!(
            serde_json::to_value(complete).unwrap(),
            serde_json::to_value(permissions).unwrap()
        );
        let read = request(serde_json::to_value(permissions).unwrap());
        assert_eq!(read, complete);
        assert_eq!(read.within(AgentPermissions::RESEARCH), permissions);
        assert!(read.admits(permissions));
    }
    let args: AgentSpawnArgs = serde_json::from_value(json!({
        "objective": "Inspect the fixture.",
        "name": null,
        "model": null,
        "workspace": "shared",
        "permissions": {"files": "read", "shell": false, "browser": true, "spawn": true},
    }))
    .unwrap();
    assert_eq!(
        args.permissions,
        Some(AgentPermissionRequest::from(AgentPermissions::RESEARCH))
    );
    assert!(serde_json::from_value::<AgentPermissionRequest>(json!({"net": true})).is_err());
}

/// Each field a request leaves out keeps the limit's, and leaving out the
/// shell under narrower file access gives none.
#[test]
fn a_partial_request_takes_the_fields_it_leaves_out_from_the_limit() {
    assert_eq!(
        request(json!({})).within(AgentPermissions::FULL),
        AgentPermissions::FULL
    );
    assert_eq!(
        request(json!({"shell": false})).within(AgentPermissions::FULL),
        NO_SHELL
    );
    assert_eq!(
        request(json!({"spawn": false})).within(AgentPermissions::RESEARCH),
        AgentPermissions {
            spawn: false,
            ..AgentPermissions::RESEARCH
        }
    );
    assert_eq!(
        request(json!({"files": "read"})).within(AgentPermissions::FULL),
        AgentPermissions::RESEARCH
    );
    // A shell named outright is kept, for the checks to refuse.
    assert_eq!(
        request(json!({"files": "read", "shell": true})).within(AgentPermissions::FULL),
        AgentPermissions {
            files: AgentFileAccess::Read,
            ..AgentPermissions::FULL
        }
    );
    let partial = request(json!({"shell": false}));
    assert_eq!(
        serde_json::to_value(partial).unwrap(),
        json!({"shell": false})
    );
    assert!(partial.admits(NO_SHELL) && partial.admits(AgentPermissions::RESEARCH));
    // A cap may have more than a request named, where it repeated the
    // settings, and never less.
    assert!(partial.admits(AgentPermissions::FULL));
    assert!(!request(json!({"shell": true})).admits(NO_SHELL));
    assert!(!request(json!({"files": "read_write"})).admits(AgentPermissions::RESEARCH));
}

/// A request that repeats a restriction the settings already make stores
/// the limit there, so the child widens with the settings; a restriction
/// below the settings, or under full settings, stays.
#[test]
fn a_cap_keeps_only_restrictions_the_settings_do_not_already_make() {
    use AgentPermissions as P;
    let no_files = AgentPermissions {
        files: AgentFileAccess::None,
        shell: false,
        ..AgentPermissions::FULL
    };
    let no_spawn = AgentPermissions {
        spawn: false,
        ..AgentPermissions::FULL
    };
    for (named, limit, settings, cap) in [
        // A copy of read-only settings, whole or in part, keeps nothing.
        (json!(P::RESEARCH), P::FULL, P::RESEARCH, P::FULL),
        (json!({"files": "read"}), P::FULL, P::RESEARCH, P::FULL),
        (json!({"shell": false}), P::FULL, P::RESEARCH, P::FULL),
        (json!({"shell": false}), P::FULL, NO_SHELL, P::FULL),
        // What goes below the settings stays, with the shell it rules out.
        (json!({"files": "none"}), P::FULL, P::RESEARCH, no_files),
        (json!({"files": "read"}), P::FULL, NO_SHELL, P::RESEARCH),
        (
            json!({"spawn": false}),
            P::FULL,
            P::RESEARCH,
            AgentPermissions {
                spawn: false,
                ..P::FULL
            },
        ),
        (
            json!({"files": "read", "browser": false}),
            P::FULL,
            P::RESEARCH,
            AgentPermissions {
                browser: false,
                ..P::FULL
            },
        ),
        // Under full settings every restriction stays.
        (json!(P::RESEARCH), P::FULL, P::FULL, P::RESEARCH),
        (json!({"shell": false}), P::FULL, P::FULL, NO_SHELL),
        // A research workspace's limit is the most a field can get back.
        (json!({"spawn": false}), P::RESEARCH, no_spawn, P::RESEARCH),
        (
            json!({"spawn": false}),
            P::RESEARCH,
            P::FULL,
            AgentPermissions {
                spawn: false,
                ..P::RESEARCH
            },
        ),
        // Above the settings is kept for a later widening, and above the
        // limit for the checks to refuse.
        (json!(P::FULL), P::FULL, P::RESEARCH, P::FULL),
        (json!(P::FULL), P::RESEARCH, P::RESEARCH, P::FULL),
        (
            json!({"files": "read", "shell": true}),
            P::FULL,
            P::RESEARCH,
            AgentPermissions {
                files: AgentFileAccess::Read,
                ..P::FULL
            },
        ),
    ] {
        let request = request(named.clone());
        assert_eq!(
            request.cap(limit, settings),
            cap,
            "{named} within {limit:?} under {settings:?}"
        );
        assert!(request.admits(cap), "{named} admits {cap:?}");
    }
}

#[test]
fn a_summary_names_what_full_access_would_add() {
    assert_eq!(AgentPermissions::FULL.summary(), "full access");
    assert_eq!(
        AgentPermissions::RESEARCH.summary(),
        "read files, no shell commands"
    );
    assert_eq!(NO_SHELL.summary(), "no shell commands");
    assert_eq!(
        AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            browser: false,
            spawn: false,
        }
        .summary(),
        "no file access, no shell commands, no browser tools, no sub-agents"
    );
}

/// `/permissions` and `quip settings permissions` name three presets, and a
/// value that equals none of them has no name.
#[test]
fn presets_are_found_by_name_and_name_their_values() {
    assert_eq!(AgentPermissions::NO_SHELL, NO_SHELL);
    for (name, permissions) in [
        ("full", AgentPermissions::FULL),
        ("no-shell", NO_SHELL),
        ("read-only", AgentPermissions::RESEARCH),
    ] {
        assert_eq!(AgentPermissions::preset(name), Some(permissions));
        assert_eq!(permissions.preset_name(), Some(name));
    }
    assert_eq!(AgentPermissions::preset("Full"), None);
    assert_eq!(AgentPermissions::preset("research"), None);
    let custom = AgentPermissions {
        browser: false,
        ..AgentPermissions::RESEARCH
    };
    assert_eq!(custom.preset_name(), None);
}

/// A narrowing says that running commands go on, and permissions that let
/// a goal change files but not run commands say what that means for goals.
#[test]
fn change_notes_name_a_narrowing_and_files_without_the_shell() {
    let full = AgentPermissions::FULL;
    let read_only = AgentPermissions::RESEARCH;
    assert_eq!(full.change_notes(Some(read_only)), "");
    assert_eq!(full.change_notes(None), "");
    assert_eq!(
        read_only.change_notes(Some(full)),
        "Commands already running are not stopped."
    );
    assert_eq!(
        NO_SHELL.change_notes(Some(full)),
        "Commands already running are not stopped. Goals that change files need shell \
         commands to verify them."
    );
    assert_eq!(
        NO_SHELL.change_notes(Some(read_only)),
        "Goals that change files need shell commands to verify them."
    );
    assert_eq!(
        read_only.change_notes(None),
        "Commands already running are not stopped."
    );
}

/// While settings.toml cannot be read whole, anything but a narrowing waits
/// for the fix, and the note names what to fix.
#[test]
fn unread_note_names_the_problem_unless_the_change_narrows() {
    let full = AgentPermissions::FULL;
    let read_only = AgentPermissions::RESEARCH;
    let note = "Until settings.toml is fixed (misspelled is unknown; quip doctor shows where), \
                Quip allows no more than the last valid file did.";
    for (permissions, previous) in [
        (full, Some(read_only)),
        (full, Some(full)),
        (read_only, None),
        (NO_SHELL, Some(read_only)),
    ] {
        assert_eq!(
            permissions
                .unread_note(previous, "misspelled is unknown")
                .as_deref(),
            Some(note)
        );
    }
    assert_eq!(
        read_only.unread_note(Some(full), "misspelled is unknown"),
        None
    );
    assert_eq!(
        NO_SHELL.unread_note(Some(full), "misspelled is unknown"),
        None
    );
}
