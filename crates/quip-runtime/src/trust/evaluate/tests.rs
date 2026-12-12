use super::*;
use crate::trust::{
    MAX_DERIVED_RECORDS, ProjectEntry, discovery_root,
    scan::{COMPAT_SETTINGS, compat_path},
};
use serde_json::{Value, json};
use std::{cell::Cell, ffi::OsString, fs, os::unix::fs::PermissionsExt};
use tempfile::TempDir;

const SCRIPT: &str = "#!/bin/sh\nexit 0\n";
const NOTES: &str = "mcp/notes";
const LINT: &str = "extension/lint";
const DOCS: &str = "mcp/docs";

struct Fixture {
    _directory: TempDir,
    /// The canonical temporary directory, which holds the project.
    top: PathBuf,
    /// A Git project and the chat's working directory.
    root: PathBuf,
    config: PathBuf,
    environment: Vec<(OsString, OsString)>,
    cache: IdentityCache,
    store: TrustStore,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let top = discovery_root(directory.path()).unwrap();
        let root = top.join("repo");
        let config = top.join("config");
        let home = top.join("home");
        for path in [&root.join(".git"), &config, &home] {
            fs::create_dir_all(path).unwrap();
        }
        Self {
            environment: vec![
                ("HOME".into(), home.into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            store: TrustStore::new(&top.join("state")),
            _directory: directory,
            top,
            root,
            config,
            cache: IdentityCache::new(),
        }
    }

    /// A project with an MCP server, an extension and an invalid server.
    fn with_project() -> Self {
        let fixture = Self::new();
        project(&fixture.root);
        fixture
    }

    fn scan_at(&self, cwd: &Path) -> ProjectScan {
        scan_directory(
            &ScanInput {
                cwd,
                environment: &self.environment,
                config_dir: &self.config,
            },
            &self.cache,
        )
        .unwrap()
    }

    fn scan(&self) -> ProjectScan {
        self.scan_at(&self.root)
    }

    fn root_text(&self) -> String {
        self.root.to_str().unwrap().to_owned()
    }

    fn evaluate(&self, grant: Option<&Grant>, policy: DefaultProjectTrust) -> Evaluation {
        evaluate(&self.scan(), grant, &self.store.snapshot(), policy)
    }

    fn ask(&self) -> Evaluation {
        self.evaluate(None, DefaultProjectTrust::Ask)
    }

    /// The chat `session`'s choice from a view of its current folder.
    fn choose(&self, session: SessionId, choice: ProjectTrustChoice) -> ChoiceOutcome {
        let scan = self.scan();
        self.choose_with(
            session,
            &scan,
            choice,
            &self.root_text(),
            &scan.manifest_digest,
        )
        .unwrap()
    }

    fn choose_with(
        &self,
        session: SessionId,
        scan: &ProjectScan,
        choice: ProjectTrustChoice,
        root: &str,
        digest: &str,
    ) -> Result<ChoiceOutcome, TrustError> {
        apply_choice(
            &self.store,
            &ChoiceChat {
                session_id: session,
                root_id: session,
                ephemeral: false,
                scan,
            },
            &ProjectTrustUpdate {
                session_id: session,
                choice,
                root: root.to_owned(),
                expected_manifest_digest: digest.to_owned(),
            },
            Decider::Tui,
            &unknown,
            Eviction::UntrustedGrants,
        )
    }

    /// Saves an explicit record for `path` as `quip trust` would.
    fn record(&self, path: &Path, trusted: bool, approved: Option<ApprovedManifest>) {
        self.store
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record(path.to_str().unwrap(), trusted, DecidedBy::Cli, approved);
                Ok(())
            })
            .unwrap();
    }

    fn store_bytes(&self) -> Option<Vec<u8>> {
        fs::read(self.store.path()).ok()
    }
}

fn unknown(_: SessionId) -> ChatPresence {
    ChatPresence::Unknown
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn executable(path: &Path, text: &str) {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mcp(directory: &Path, servers: Value) {
    write(
        &directory.join(".quip/mcp.json"),
        &json!({ "mcpServers": servers }).to_string(),
    );
}

fn project(directory: &Path) {
    executable(&directory.join("server.sh"), SCRIPT);
    executable(&directory.join(".quip/extensions/lint"), SCRIPT);
    mcp(
        directory,
        json!({
            "notes": { "command": "./server.sh", "args": ["--stdio"] },
            "docs": { "url": "https://example.com/mcp", "headers": { "A": "b" } },
        }),
    );
}

fn entry<'a>(evaluation: &'a Evaluation, id: &str) -> &'a ProjectResourceInfo {
    &evaluation
        .entries
        .iter()
        .find(|entry| entry.info.id == id)
        .unwrap_or_else(|| panic!("no {id} in {evaluation:#?}"))
        .info
}

fn state(evaluation: &Evaluation, id: &str) -> (ResourceTrustState, bool) {
    let info = entry(evaluation, id);
    (info.state.clone(), info.admitted)
}

fn invalid(evaluation: &Evaluation, id: &str) -> bool {
    matches!(
        state(evaluation, id),
        (ResourceTrustState::Invalid { .. }, false)
    )
}

const APPROVED: (ResourceTrustState, bool) = (ResourceTrustState::Approved, true);
const DISABLED: (ResourceTrustState, bool) = (ResourceTrustState::Disabled, false);
const NEW: (ResourceTrustState, bool) = (ResourceTrustState::New, false);
const NEW_ADMITTED: (ResourceTrustState, bool) = (ResourceTrustState::New, true);

fn changed(parts: &[ChangedPart], admitted: bool) -> (ResourceTrustState, bool) {
    (
        ResourceTrustState::Changed {
            parts: parts.to_vec(),
        },
        admitted,
    )
}

fn saved(path: &Path, trusted: bool, inherited: bool) -> Option<SavedTrustDecision> {
    Some(SavedTrustDecision {
        path: path.to_str().unwrap().to_owned(),
        trusted,
        inherited,
    })
}

#[test]
fn a_folder_without_resources_never_asks_and_counts_as_trusted() {
    let fixture = Fixture::new();
    let evaluation = fixture.ask();
    assert!(evaluation.entries.is_empty());
    assert_eq!(evaluation.prompt, None);
    assert!(evaluation.effective_trusted);
    assert_eq!(
        evaluation.folder,
        FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided
        }
    );
    let never = fixture.evaluate(None, DefaultProjectTrust::Never);
    assert!(never.effective_trusted);
    assert_eq!(never.prompt, None);

    // Only an invalid resource: nothing could start, so nothing asks.
    mcp(
        &fixture.root,
        json!({ "docs": { "url": "https://example.com", "auth": "x" } }),
    );
    let evaluation = fixture.ask();
    assert!(invalid(&evaluation, DOCS));
    assert_eq!(evaluation.prompt, None);
    assert!(evaluation.effective_trusted);
}

#[test]
fn an_undecided_folder_follows_the_policy() {
    let fixture = Fixture::with_project();
    let ask = fixture.ask();
    assert_eq!(state(&ask, NOTES), NEW);
    assert_eq!(state(&ask, LINT), NEW);
    assert!(invalid(&ask, DOCS));
    assert_eq!(ask.prompt, Some(TrustPromptReason::FirstSeen));
    assert!(!ask.effective_trusted);
    assert_eq!(
        (ask.decision, ask.saved.clone(), ask.session_grant),
        (None, None, None)
    );
    assert_eq!(ask.root, fixture.root_text());
    assert_eq!(ask.parent.as_deref(), fixture.top.to_str());

    let never = fixture.evaluate(None, DefaultProjectTrust::Never);
    assert_eq!(state(&never, NOTES), NEW);
    assert_eq!(never.prompt, None);
    assert!(!never.effective_trusted);
    assert_eq!(
        never.folder,
        FolderDecision {
            trusted: false,
            source: DecisionSource::Policy
        }
    );

    let always = fixture.evaluate(None, DefaultProjectTrust::Always);
    assert_eq!(state(&always, NOTES), NEW_ADMITTED);
    assert_eq!(state(&always, LINT), NEW_ADMITTED);
    assert!(invalid(&always, DOCS));
    assert_eq!(always.prompt, None);
    assert!(always.effective_trusted);
    assert_eq!(
        always.folder,
        FolderDecision {
            trusted: true,
            source: DecisionSource::Policy
        }
    );
    // `always` saves nothing, so `ask` reviews them again.
    assert_eq!(fixture.store_bytes(), None);
    assert_eq!(fixture.ask().prompt, Some(TrustPromptReason::FirstSeen));
}

#[test]
fn trust_approves_the_current_resources_and_do_not_trust_disables_them() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    let ChoiceOutcome::Saved { revision } = fixture.choose(session, ProjectTrustChoice::Trust)
    else {
        panic!("not saved");
    };
    assert_eq!(fixture.store.snapshot().file.revision, revision);
    let trusted = fixture.ask();
    assert_eq!(state(&trusted, NOTES), APPROVED);
    assert_eq!(state(&trusted, LINT), APPROVED);
    assert!(invalid(&trusted, DOCS));
    assert_eq!(trusted.prompt, None);
    assert!(trusted.effective_trusted);
    assert_eq!(trusted.decision, Some(true));
    assert_eq!(trusted.saved, saved(&fixture.root, true, false));
    assert_eq!(
        trusted.folder.source,
        DecisionSource::Record {
            path: fixture.root_text()
        }
    );
    assert!(
        trusted.admits(
            NOTES,
            fixture
                .scan()
                .entry(NOTES)
                .unwrap()
                .resolved()
                .unwrap()
                .entry_digest
                .as_str()
        )
    );
    assert!(!trusted.admits(NOTES, "sha256:other"));
    assert_eq!(trusted.admitted().count(), 2);
    let record = &fixture.store.snapshot().file.records[&fixture.root_text()];
    assert_eq!(record.decided_by, DecidedBy::Tui);
    assert_eq!(
        record
            .approved
            .as_ref()
            .unwrap()
            .entries
            .keys()
            .collect::<Vec<_>>(),
        [LINT, NOTES]
    );

    fixture.choose(session, ProjectTrustChoice::Untrust);
    for policy in [
        DefaultProjectTrust::Ask,
        DefaultProjectTrust::Always,
        DefaultProjectTrust::Never,
    ] {
        let untrusted = fixture.evaluate(None, policy);
        assert_eq!(state(&untrusted, NOTES), DISABLED);
        assert_eq!(state(&untrusted, LINT), DISABLED);
        assert!(invalid(&untrusted, DOCS), "an invalid resource says why");
        assert_eq!(untrusted.prompt, None);
        assert!(!untrusted.effective_trusted);
        assert_eq!(untrusted.saved, saved(&fixture.root, false, false));
    }
}

#[test]
fn a_changed_part_puts_only_its_resource_up_for_review() {
    let fixture = Fixture::with_project();
    write(&fixture.root.join("tool.sh"), "echo one\n");
    let servers = |args: &str| {
        json!({
            "notes": { "command": "./server.sh", "args": [args] },
            "tool": { "command": "/bin/sh", "args": ["tool.sh"] },
        })
    };
    mcp(&fixture.root, servers("--stdio"));
    let session = SessionId::new();
    fixture.choose(session, ProjectTrustChoice::Trust);
    assert_eq!(fixture.ask().prompt, None);

    // The executable.
    executable(&fixture.root.join("server.sh"), "#!/bin/sh\nexit 1\n");
    let evaluation = fixture.ask();
    assert_eq!(
        state(&evaluation, NOTES),
        changed(&[ChangedPart::Executable], false)
    );
    assert_eq!(state(&evaluation, "mcp/tool"), APPROVED);
    assert_eq!(state(&evaluation, LINT), APPROVED);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));
    assert!(evaluation.effective_trusted);
    fixture.choose(session, ProjectTrustChoice::Trust);

    // The arguments.
    mcp(&fixture.root, servers("--verbose"));
    let evaluation = fixture.ask();
    assert_eq!(
        state(&evaluation, NOTES),
        changed(&[ChangedPart::Definition], false)
    );
    assert_eq!(state(&evaluation, "mcp/tool"), APPROVED);
    fixture.choose(session, ProjectTrustChoice::Trust);

    // A project file the arguments name.
    write(&fixture.root.join("tool.sh"), "echo two\n");
    let evaluation = fixture.ask();
    assert_eq!(
        state(&evaluation, "mcp/tool"),
        changed(&[ChangedPart::Referenced], false)
    );
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    fixture.choose(session, ProjectTrustChoice::Trust);

    // A new resource, and a removed one.
    executable(&fixture.root.join(".quip/extensions/fmt"), SCRIPT);
    fs::remove_file(fixture.root.join(".quip/extensions/lint")).unwrap();
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, "extension/fmt"), NEW);
    assert!(evaluation.entries.iter().all(|entry| entry.info.id != LINT));
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));
    // Trust again drops what is gone.
    fixture.choose(session, ProjectTrustChoice::Trust);
    let record = &fixture.store.snapshot().file.records[&fixture.root_text()];
    assert!(!record.approved.as_ref().unwrap().entries.contains_key(LINT));
}

#[test]
fn a_trusted_folder_asks_about_changes_under_every_policy_but_always() {
    let fixture = Fixture::with_project();
    fixture.choose(SessionId::new(), ProjectTrustChoice::Trust);
    executable(&fixture.root.join("server.sh"), "#!/bin/sh\nexit 2\n");
    for policy in [DefaultProjectTrust::Ask, DefaultProjectTrust::Never] {
        let evaluation = fixture.evaluate(None, policy);
        assert_eq!(
            evaluation.prompt,
            Some(TrustPromptReason::Changed),
            "{policy:?}"
        );
        assert_eq!(
            state(&evaluation, NOTES),
            changed(&[ChangedPart::Executable], false)
        );
    }
    let before = fixture.store_bytes();
    let always = fixture.evaluate(None, DefaultProjectTrust::Always);
    assert_eq!(always.prompt, None);
    assert_eq!(
        state(&always, NOTES),
        changed(&[ChangedPart::Executable], true)
    );
    assert_eq!(state(&always, LINT), APPROVED);
    assert_eq!(fixture.store_bytes(), before, "always writes nothing");
    let ask = fixture.ask();
    assert_eq!(
        state(&ask, NOTES),
        changed(&[ChangedPart::Executable], false)
    );
}

#[test]
fn the_nearest_explicit_parent_decides_a_folder_without_its_own_record() {
    let fixture = Fixture::with_project();
    fixture.record(&fixture.top, true, None);
    let inherited = fixture.ask();
    // A trusted parent pins nothing: the folder's resources are new.
    assert_eq!(state(&inherited, NOTES), NEW);
    assert_eq!(inherited.prompt, Some(TrustPromptReason::Changed));
    assert!(inherited.effective_trusted);
    assert_eq!(inherited.saved, saved(&fixture.top, true, true));
    assert_eq!(
        inherited.folder,
        FolderDecision {
            trusted: true,
            source: DecisionSource::Inherited {
                path: fixture.top.to_str().unwrap().into()
            }
        }
    );

    // The folder's own untrusted record beats a trusted parent.
    fixture.record(&fixture.root, false, None);
    let own = fixture.ask();
    assert_eq!(state(&own, NOTES), DISABLED);
    assert_eq!(own.saved, saved(&fixture.root, false, false));

    // An untrusted parent disables the folder.
    fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.remove_record(&fixture.root_text());
            Ok(())
        })
        .unwrap();
    fixture.record(&fixture.top, false, None);
    let denied = fixture.ask();
    assert_eq!(state(&denied, NOTES), DISABLED);
    assert_eq!(denied.prompt, None);
    assert_eq!(denied.saved, saved(&fixture.top, false, true));
}

#[test]
fn trust_parent_folder_applies_only_while_the_parent_stays_explicitly_trusted() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    fixture.choose(session, ProjectTrustChoice::TrustParent);
    let file = fixture.store.snapshot().file.clone();
    let parent = fixture.top.to_str().unwrap();
    assert!(file.records[parent].trusted && file.records[parent].is_explicit());
    assert_eq!(file.records[parent].approved, None);
    assert_eq!(
        file.records[&fixture.root_text()].decided_by,
        DecidedBy::Parent(parent.into())
    );
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.saved, saved(&fixture.top, true, true));
    assert_eq!(
        evaluation.folder.source,
        DecisionSource::Inherited {
            path: parent.into()
        }
    );

    // A deeper folder does not inherit the derived record: the parent's own
    // explicit record decides it, and approves none of its resources.
    let deeper = fixture.root.join("sub");
    project(&deeper);
    let scan = fixture.scan_at(&deeper);
    let evaluation = evaluate(
        &scan,
        None,
        &fixture.store.snapshot(),
        DefaultProjectTrust::Ask,
    );
    assert_eq!(state(&evaluation, NOTES), NEW);
    assert_eq!(evaluation.saved, saved(&fixture.top, true, true));

    // Revoking the parent stops the derived record from applying.
    let stopped = fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            let before = change.file().clone();
            change.remove_record(parent);
            Ok(before.derived_stopped(change.file()))
        })
        .unwrap();
    assert_eq!(stopped, 1);
    let revoked = fixture.ask();
    assert_eq!(state(&revoked, NOTES), NEW);
    assert_eq!(revoked.prompt, Some(TrustPromptReason::FirstSeen));
    assert_eq!(revoked.saved, None);

    // Denying the parent does too, and disables the folder.
    fixture.record(&fixture.top, false, None);
    assert_eq!(state(&fixture.ask(), NOTES), DISABLED);

    // Trusting the parent again restores it.
    fixture.record(&fixture.top, true, None);
    assert_eq!(state(&fixture.ask(), NOTES), APPROVED);
}

#[test]
fn a_record_that_follows_a_parent_stops_applying_under_a_nearer_untrusted_folder() {
    let fixture = Fixture::new();
    let sub = fixture.root.join("sub");
    project(&sub);
    let top = fixture.top.to_str().unwrap();
    fixture.record(&fixture.top, true, None);
    let session = SessionId::new();
    let scan = fixture.scan_at(&sub);
    let outcome = baseline_new_chat(
        &fixture.store,
        &BaselineChat {
            session_id: session,
            root_id: session,
            scan: &scan,
            ephemeral_grant: None,
        },
        &|| false,
        &unknown,
        Eviction::UntrustedGrants,
    )
    .unwrap();
    assert_eq!(outcome, BaselineOutcome::Written { parent: top.into() });
    let evaluate_sub = |fixture: &Fixture| {
        evaluate(
            &fixture.scan_at(&sub),
            None,
            &fixture.store.snapshot(),
            DefaultProjectTrust::Ask,
        )
    };
    assert_eq!(state(&evaluate_sub(&fixture), NOTES), APPROVED);

    // Do not trust for the folder between them is the closest decision, and
    // `deny --parent` would count the record that stops applying.
    let stopped = fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            let before = change.file().clone();
            change.set_record(&fixture.root_text(), false, DecidedBy::Cli, None);
            Ok(before.derived_stopped(change.file()))
        })
        .unwrap();
    assert_eq!(stopped, 1);
    let denied = evaluate_sub(&fixture);
    assert_eq!(state(&denied, NOTES), DISABLED);
    assert_eq!(denied.decision, Some(false));
    assert_eq!(denied.prompt, None);
    assert_eq!(denied.saved, saved(&fixture.root, false, true));
    let source = DecisionSource::Inherited {
        path: fixture.root_text(),
    };
    assert_eq!(
        denied.folder,
        FolderDecision {
            trusted: false,
            source: source.clone()
        }
    );
    assert_eq!(
        folder_decision(
            sub.to_str().unwrap(),
            None,
            &fixture.store.snapshot(),
            DefaultProjectTrust::Always
        ),
        FolderDecision {
            trusted: false,
            source
        }
    );

    // A trusted decision between them leaves it applying, and so does
    // removing the untrusted one.
    fixture.record(&fixture.root, true, None);
    assert_eq!(state(&evaluate_sub(&fixture), NOTES), APPROVED);
    fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.remove_record(&fixture.root_text());
            Ok(())
        })
        .unwrap();
    let restored = evaluate_sub(&fixture);
    assert_eq!(state(&restored, NOTES), APPROVED);
    assert_eq!(restored.saved, saved(&fixture.top, true, true));
}

#[test]
fn trust_parent_folder_chosen_in_a_trusted_folder_keeps_what_follows_it_applying() {
    let fixture = Fixture::new();
    let sub = fixture.root.join("sub");
    project(&sub);
    let sub_text = sub.to_str().unwrap();
    let scan = fixture.scan_at(&sub);
    fixture
        .choose_with(
            SessionId::new(),
            &scan,
            ProjectTrustChoice::TrustParent,
            sub_text,
            &scan.manifest_digest,
        )
        .unwrap();
    let evaluate_sub = |fixture: &Fixture| {
        evaluate(
            &fixture.scan_at(&sub),
            None,
            &fixture.store.snapshot(),
            DefaultProjectTrust::Ask,
        )
    };
    assert_eq!(state(&evaluate_sub(&fixture), NOTES), APPROVED);

    // Trust parent folder in the parent: it now follows the folder above.
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let file = fixture.store.snapshot().file.clone();
    let top = fixture.top.to_str().unwrap();
    assert_eq!(
        file.records[&fixture.root_text()].decided_by,
        DecidedBy::Parent(top.into())
    );
    assert!(file.records[top].is_explicit());
    let evaluation = evaluate_sub(&fixture);
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.prompt, None);
    assert_eq!(evaluation.saved, saved(&fixture.root, true, true));

    // Revoking the folder above stops both.
    let stopped = fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            let before = change.file().clone();
            change.remove_record(top);
            Ok(before.derived_stopped(change.file()))
        })
        .unwrap();
    assert_eq!(stopped, 2);
    let revoked = evaluate_sub(&fixture);
    assert_eq!(state(&revoked, NOTES), NEW);
    assert_eq!(revoked.prompt, Some(TrustPromptReason::FirstSeen));
}

#[test]
fn trust_parent_folder_keeps_what_the_parent_itself_approved() {
    let fixture = Fixture::with_project();
    let approved = ApprovedManifest::of(&fixture.scan_at(&fixture.root));
    fixture.record(&fixture.top, true, Some(approved.clone()));
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let file = fixture.store.snapshot().file.clone();
    assert_eq!(
        file.records[fixture.top.to_str().unwrap()].approved,
        Some(approved)
    );
    // An untrusted parent record approves nothing once trusted.
    let fixture = Fixture::with_project();
    fixture.record(&fixture.top, false, None);
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let file = fixture.store.snapshot().file.clone();
    let parent = &file.records[fixture.top.to_str().unwrap()];
    assert!(parent.trusted);
    assert_eq!(parent.approved, None);

    // A parent whose record follows a folder further up, after Trust parent
    // folder was chosen there, keeps what that record approved.
    let fixture = Fixture::with_project();
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let sub = fixture.root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let scan = fixture.scan_at(&sub);
    fixture
        .choose_with(
            SessionId::new(),
            &scan,
            ProjectTrustChoice::TrustParent,
            sub.to_str().unwrap(),
            &scan.manifest_digest,
        )
        .unwrap();
    let file = fixture.store.snapshot().file.clone();
    let parent = &file.records[&fixture.root_text()];
    assert!(parent.is_explicit() && parent.trusted);
    assert_eq!(parent.approved, Some(ApprovedManifest::of(&fixture.scan())));
    assert_eq!(state(&fixture.ask(), NOTES), APPROVED);
}

#[test]
fn a_grant_governs_until_a_newer_explicit_decision_for_the_folder() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    let grant = |fixture: &Fixture| fixture.store.snapshot().grant(session).cloned();

    // Do not trust (this session only).
    fixture.choose(session, ProjectTrustChoice::UntrustSession);
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
    assert_eq!(evaluation.session_grant, Some(false));
    assert_eq!(evaluation.folder.source, DecisionSource::Grant);
    assert_eq!(evaluation.prompt, None);

    // A newer explicit record from elsewhere replaces it.
    fixture.record(
        &fixture.root,
        true,
        Some(ApprovedManifest::of(&fixture.scan())),
    );
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(
        evaluation.session_grant,
        Some(false),
        "the grant is still reported"
    );
    assert_eq!(
        evaluation.folder.source,
        DecisionSource::Record {
            path: fixture.root_text()
        }
    );

    // A newer grant replaces the record.
    fixture.choose(session, ProjectTrustChoice::UntrustSession);
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
    assert_eq!(evaluation.saved, saved(&fixture.root, true, false));

    // A choice saved for the folder from the chat removes the chat's grant.
    fixture.choose(session, ProjectTrustChoice::Trust);
    assert_eq!(grant(&fixture), None);

    // Trust (this session only) pins the current resources.
    fixture.choose(session, ProjectTrustChoice::Untrust);
    fixture.choose(session, ProjectTrustChoice::TrustSession);
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.session_grant, Some(true));
    executable(&fixture.root.join("server.sh"), "#!/bin/sh\nexit 3\n");
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(
        state(&evaluation, NOTES),
        changed(&[ChangedPart::Executable], false)
    );
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));

    // A grant made for another folder is ignored.
    let mut moved = grant(&fixture).unwrap();
    moved.root = fixture.top.to_str().unwrap().into();
    let evaluation = fixture.evaluate(Some(&moved), DefaultProjectTrust::Ask);
    assert_eq!(evaluation.session_grant, None);
    assert_eq!(state(&evaluation, NOTES), DISABLED, "the untrusted record");
}

#[test]
fn a_parent_baseline_never_replaces_another_chats_grant() {
    let fixture = Fixture::with_project();
    fixture.record(&fixture.top, true, None);
    let first = SessionId::new();
    fixture.choose(first, ProjectTrustChoice::UntrustSession);
    // A grant for the second chat's own folder would block its baseline, so
    // the first chat's grant is moved aside while the second one opens.
    let snapshot = fixture.store.snapshot();
    let first_grant = snapshot.grant(first).cloned().unwrap();
    let second = SessionId::new();
    let scan = fixture.scan();
    let outcome = baseline_new_chat(
        &fixture.store,
        &BaselineChat {
            session_id: second,
            root_id: second,
            scan: &scan,
            ephemeral_grant: None,
        },
        &|| false,
        &unknown,
        Eviction::UntrustedGrants,
    )
    .unwrap();
    assert_eq!(
        outcome,
        BaselineOutcome::Written {
            parent: fixture.top.to_str().unwrap().into()
        }
    );
    let record = &fixture.store.snapshot().file.records[&fixture.root_text()];
    assert_eq!(
        record.decided_by,
        DecidedBy::Baseline(fixture.top.to_str().unwrap().into())
    );
    assert!(record.revision > first_grant.revision);
    let evaluation = fixture.evaluate(Some(&first_grant), DefaultProjectTrust::Ask);
    assert_eq!(
        state(&evaluation, NOTES),
        DISABLED,
        "the first chat's grant still governs it"
    );
    assert_eq!(
        state(&fixture.ask(), NOTES),
        APPROVED,
        "the second chat starts them"
    );
}

#[test]
fn trust_parent_folder_from_another_chat_replaces_a_grant_and_resolves_its_prompt() {
    let fixture = Fixture::with_project();
    let first = SessionId::new();
    fixture.choose(first, ProjectTrustChoice::TrustSession);
    let grant = fixture.store.snapshot().grant(first).cloned().unwrap();
    executable(&fixture.root.join("server.sh"), "#!/bin/sh\nexit 3\n");
    let waiting = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(
        state(&waiting, NOTES),
        changed(&[ChangedPart::Executable], false)
    );
    assert_eq!(waiting.prompt, Some(TrustPromptReason::Changed));

    // Another chat in the folder chooses Trust parent folder, as `quip trust
    // allow --parent` would: the newer choice for the folder governs.
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let snapshot = fixture.store.snapshot();
    assert_eq!(snapshot.grant(first), Some(&grant), "the grant is kept");
    let decided = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&decided, NOTES), APPROVED);
    assert_eq!(decided.prompt, None);
    assert_eq!(decided.session_grant, Some(true));
    assert_eq!(
        decided.folder.source,
        DecisionSource::Inherited {
            path: fixture.top.to_str().unwrap().into()
        }
    );

    // A newer grant governs again.
    fixture.choose(first, ProjectTrustChoice::UntrustSession);
    let grant = fixture.store.snapshot().grant(first).cloned().unwrap();
    let evaluation = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
    assert_eq!(evaluation.folder.source, DecisionSource::Grant);
}

#[test]
fn a_wider_trusted_decision_never_drops_what_a_trusted_grant_approved() {
    let fixture = Fixture::with_project();
    let chat = SessionId::new();
    let grant = |fixture: &Fixture| fixture.store.snapshot().grant(chat).cloned();
    fixture.choose(chat, ProjectTrustChoice::TrustSession);
    let top = fixture.top.to_str().unwrap();

    // A chat in a sibling folder chooses Trust parent folder, then `quip
    // trust allow` saves the parent again: both are newer and trusted.
    let sibling = fixture.top.join("sibling");
    fs::create_dir_all(&sibling).unwrap();
    let scan = fixture.scan_at(&sibling);
    fixture
        .choose_with(
            SessionId::new(),
            &scan,
            ProjectTrustChoice::TrustParent,
            sibling.to_str().unwrap(),
            &scan.manifest_digest,
        )
        .unwrap();
    for _ in 0..2 {
        let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
        assert_eq!(state(&evaluation, NOTES), APPROVED);
        assert_eq!(state(&evaluation, LINT), APPROVED);
        assert_eq!(evaluation.prompt, None);
        assert_eq!(evaluation.folder.source, DecisionSource::Grant);
        assert_eq!(evaluation.saved, saved(&fixture.top, true, true));
        fixture.record(&fixture.top, true, None);
    }

    // A newer untrusted decision above still replaces it.
    fixture.record(&fixture.top, false, None);
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
    assert_eq!(
        evaluation.folder.source,
        DecisionSource::Inherited { path: top.into() }
    );

    // And a newer trusted decision above replaces an untrusted grant: the
    // folder is trusted, with its resources up for review.
    fixture.choose(chat, ProjectTrustChoice::UntrustSession);
    fixture.record(&fixture.top, true, None);
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), NEW);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));
    assert_eq!(
        evaluation.folder.source,
        DecisionSource::Inherited { path: top.into() }
    );
}

#[test]
fn a_baseline_replaces_a_grant_only_where_the_decision_it_follows_does() {
    for trusted in [true, false] {
        let fixture = Fixture::with_project();
        let chat = SessionId::new();
        let choice = if trusted {
            ProjectTrustChoice::TrustSession
        } else {
            ProjectTrustChoice::UntrustSession
        };
        fixture.choose(chat, choice);
        let grant = fixture.store.snapshot().grant(chat).cloned().unwrap();
        // The parent is trusted after the grant, then another chat opens in
        // the folder.
        fixture.record(&fixture.top, true, None);
        let before = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
        let other = SessionId::new();
        let scan = fixture.scan();
        let outcome = baseline_new_chat(
            &fixture.store,
            &BaselineChat {
                session_id: other,
                root_id: other,
                scan: &scan,
                ephemeral_grant: None,
            },
            &|| false,
            &unknown,
            Eviction::UntrustedGrants,
        )
        .unwrap();
        assert!(matches!(outcome, BaselineOutcome::Written { .. }));
        let after = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
        if trusted {
            // The trusted parent left the grant governing, and so does the
            // baseline that follows it.
            assert_eq!(before.folder.source, DecisionSource::Grant);
            assert_eq!(after.folder.source, DecisionSource::Grant);
            assert_eq!(state(&after, NOTES), APPROVED);
        } else {
            // The trusted parent replaced the untrusted grant, and the
            // baseline, which carries its decision, governs in its place.
            assert_eq!(state(&before, NOTES), NEW);
            assert_eq!(state(&after, NOTES), APPROVED);
            assert_eq!(
                after.folder.source,
                DecisionSource::Inherited {
                    path: fixture.top.to_str().unwrap().into()
                }
            );
        }
    }
}

#[test]
fn an_ephemeral_chats_grant_stays_in_memory() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    fixture.record(&fixture.top, false, None);
    let scan = fixture.scan();
    let choose = |choice| {
        apply_choice(
            &fixture.store,
            &ChoiceChat {
                session_id: session,
                root_id: session,
                ephemeral: true,
                scan: &scan,
            },
            &ProjectTrustUpdate {
                session_id: session,
                choice,
                root: fixture.root_text(),
                expected_manifest_digest: scan.manifest_digest.clone(),
            },
            Decider::Tui,
            &unknown,
            Eviction::UntrustedGrants,
        )
        .unwrap()
    };
    let before = fixture.store_bytes();
    let ChoiceOutcome::EphemeralGrant(grant) = choose(ProjectTrustChoice::TrustSession) else {
        panic!("not an ephemeral grant");
    };
    assert_eq!(fixture.store_bytes(), before);
    let made_at = fixture.store.snapshot().file.revision;
    assert_eq!(grant.revision, made_at);
    assert_eq!(grant.root, fixture.root_text());
    let evaluation = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.folder.source, DecisionSource::Grant);

    // A choice saved for the folder is written, and replaces the grant.
    assert!(matches!(
        choose(ProjectTrustChoice::Untrust),
        ChoiceOutcome::Saved { revision } if revision > made_at
    ));
    let evaluation = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);

    // It applies while the store cannot be read.
    fs::write(fixture.store.path(), "broken").unwrap();
    let ChoiceOutcome::EphemeralGrant(grant) = choose(ProjectTrustChoice::TrustSession) else {
        panic!("not an ephemeral grant");
    };
    let evaluation = evaluate(
        &scan,
        Some(&grant),
        &TrustStore::new(&fixture.top.join("state")).snapshot(),
        DefaultProjectTrust::Ask,
    );
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert!(evaluation.store_problem.is_some());
}

#[test]
fn a_decision_saved_after_the_store_was_moved_aside_or_restored_replaces_an_ephemeral_grant() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    let scan = fixture.scan();
    let trust_session = |fixture: &Fixture| {
        let outcome = apply_choice(
            &fixture.store,
            &ChoiceChat {
                session_id: session,
                root_id: session,
                ephemeral: true,
                scan: &scan,
            },
            &ProjectTrustUpdate {
                session_id: session,
                choice: ProjectTrustChoice::TrustSession,
                root: fixture.root_text(),
                expected_manifest_digest: scan.manifest_digest.clone(),
            },
            Decider::Tui,
            &unknown,
            Eviction::UntrustedGrants,
        )
        .unwrap();
        let ChoiceOutcome::EphemeralGrant(grant) = outcome else {
            panic!("not an ephemeral grant");
        };
        grant
    };
    // `quip trust deny` from another process, with a store of its own.
    let deny = |fixture: &Fixture| {
        TrustStore::new(&fixture.top.join("state"))
            .update(&unknown, Eviction::UntrustedGrants, |change| {
                change.set_record(&fixture.root_text(), false, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap();
    };
    for path in ["/elsewhere/a", "/elsewhere/b"] {
        fixture.record(Path::new(path), true, None);
    }
    let old = fixture.store_bytes().unwrap();
    fixture.record(Path::new("/elsewhere/c"), true, None);

    // Moved aside, as the refusal of an invalid store tells the user to do.
    let grant = trust_session(&fixture);
    assert_eq!(
        state(
            &fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask),
            NOTES
        ),
        APPROVED
    );
    fs::rename(
        fixture.store.path(),
        fixture.top.join("projects.json.aside"),
    )
    .unwrap();
    deny(&fixture);
    let evaluation = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
    assert_eq!(
        evaluation.folder.source,
        DecisionSource::Record {
            path: fixture.root_text()
        }
    );

    // Replaced by an older copy, as restoring a backup does.
    fs::remove_file(fixture.store.path()).unwrap();
    fixture.record(Path::new("/elsewhere/d"), true, None);
    let grant = trust_session(&fixture);
    fs::write(fixture.store.path(), old).unwrap();
    deny(&fixture);
    let evaluation = fixture.evaluate(Some(&grant), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), DISABLED);
}

#[test]
fn a_choice_on_a_stale_view_is_a_conflict_and_writes_nothing() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    let scan = fixture.scan();
    let root = fixture.root_text();
    let choices = [
        ProjectTrustChoice::Trust,
        ProjectTrustChoice::TrustParent,
        ProjectTrustChoice::TrustSession,
        ProjectTrustChoice::Untrust,
        ProjectTrustChoice::UntrustSession,
    ];
    for choice in choices {
        // The digest of other resources.
        let result = fixture.choose_with(session, &scan, choice, &root, "sha256:stale");
        if choice.approves_resources() {
            assert_eq!(result, Err(TrustError::Conflict), "{choice:?}");
        } else {
            assert!(result.is_ok(), "{choice:?} ignores the digest");
        }
    }
    let fixture = Fixture::with_project();
    for choice in choices {
        // The view of another folder.
        let result = fixture.choose_with(
            session,
            &scan,
            choice,
            fixture.top.to_str().unwrap(),
            &scan.manifest_digest,
        );
        assert_eq!(result, Err(TrustError::Conflict), "{choice:?}");
    }
    assert_eq!(fixture.store_bytes(), None);

    // Two folders without resources have the same digest, but a choice
    // still names the folder it was made for.
    let fixture = Fixture::new();
    let other = fixture.top.join("other");
    fs::create_dir_all(&other).unwrap();
    let scan = fixture.scan();
    let other_scan = fixture.scan_at(&other);
    assert_eq!(scan.manifest_digest, other_scan.manifest_digest);
    for choice in choices {
        let result = fixture.choose_with(
            session,
            &scan,
            choice,
            other.to_str().unwrap(),
            &other_scan.manifest_digest,
        );
        assert_eq!(result, Err(TrustError::Conflict), "{choice:?}");
    }
    assert_eq!(fixture.store_bytes(), None);
    // The echoed folder decides which parent is written.
    fixture
        .choose_with(
            session,
            &other_scan,
            ProjectTrustChoice::TrustParent,
            other.to_str().unwrap(),
            &other_scan.manifest_digest,
        )
        .unwrap();
    let file = fixture.store.snapshot().file.clone();
    assert_eq!(
        file.records
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([fixture.top.to_str().unwrap(), other.to_str().unwrap()])
    );
}

#[test]
fn a_child_follows_only_what_its_root_admits() {
    let fixture = Fixture::new();
    // The root chat works in a subfolder of the project; the child in a
    // worktree checkout of the project.
    let root_cwd = fixture.root.join("sub");
    project(&root_cwd);
    let worktree = fixture.top.join("worktrees/child");
    fs::create_dir_all(&worktree).unwrap();
    write(&worktree.join(".git"), "gitdir: elsewhere\n");
    project(&worktree.join("sub"));
    let root_scan = fixture.scan_at(&root_cwd);
    assert_eq!(root_scan.project_base, fixture.root);
    let session = SessionId::new();
    let root_id = SessionId::new();
    fixture
        .choose_with(
            root_id,
            &root_scan,
            ProjectTrustChoice::Trust,
            root_cwd.to_str().unwrap(),
            &root_scan.manifest_digest,
        )
        .unwrap();
    let child_dir = child_directory(&root_cwd, &root_scan, &worktree);
    assert_eq!(child_dir, worktree.join("sub"));
    assert_eq!(
        child_directory(&root_cwd, &root_scan, &root_cwd),
        root_scan.discovery_root
    );
    let evaluate_both = |policy| {
        let root = evaluate(
            &fixture.scan_at(&root_cwd),
            None,
            &fixture.store.snapshot(),
            policy,
        );
        let child_scan = fixture.scan_at(&child_dir);
        evaluate_child(&root, &fixture.scan_at(&root_cwd), &child_scan, root_id)
    };

    let child = evaluate_both(DefaultProjectTrust::Ask);
    assert_eq!(
        state(&child, NOTES),
        APPROVED,
        "identical files in the worktree"
    );
    assert_eq!(state(&child, LINT), APPROVED);
    assert!(invalid(&child, DOCS));
    assert_eq!(child.child_of, Some(root_id));
    assert_eq!(child.prompt, None);
    assert_eq!(child.root, child_dir.to_str().unwrap());

    // A child that changes an executable, or adds a resource, starts
    // neither, also under `always`.
    executable(&child_dir.join("server.sh"), "#!/bin/sh\nexit 4\n");
    executable(&child_dir.join(".quip/extensions/fmt"), SCRIPT);
    let child = evaluate_both(DefaultProjectTrust::Always);
    assert_eq!(
        state(&child, NOTES),
        changed(&[ChangedPart::Executable], false)
    );
    assert_eq!(state(&child, "extension/fmt"), NEW);
    assert_eq!(state(&child, LINT), APPROVED);
    assert_eq!(child.prompt, None);

    // Under `always` the child follows what the root's policy admits.
    executable(&root_cwd.join(".quip/extensions/fmt"), SCRIPT);
    let child = evaluate_both(DefaultProjectTrust::Always);
    assert_eq!(state(&child, "extension/fmt"), APPROVED);
    let child = evaluate_both(DefaultProjectTrust::Ask);
    assert_eq!(state(&child, "extension/fmt"), NEW);

    // A root that is not trusted admits nothing.
    fixture
        .choose_with(
            root_id,
            &fixture.scan_at(&root_cwd),
            ProjectTrustChoice::Untrust,
            root_cwd.to_str().unwrap(),
            "",
        )
        .unwrap();
    let child = evaluate_both(DefaultProjectTrust::Always);
    assert_eq!(state(&child, LINT), DISABLED);

    // A child cannot choose.
    let before = fixture.store_bytes();
    let child_scan = fixture.scan_at(&child_dir);
    let result = apply_choice(
        &fixture.store,
        &ChoiceChat {
            session_id: session,
            root_id,
            ephemeral: false,
            scan: &child_scan,
        },
        &ProjectTrustUpdate {
            session_id: session,
            choice: ProjectTrustChoice::Trust,
            root: child_scan.discovery_root.to_str().unwrap().into(),
            expected_manifest_digest: child_scan.manifest_digest.clone(),
        },
        Decider::Tui,
        &unknown,
        Eviction::UntrustedGrants,
    );
    assert_eq!(result, Err(TrustError::Child));
    assert_eq!(
        quip_types::ProtocolError::from(TrustError::Child).message,
        "Child agents use the root chat's project trust."
    );
    assert_eq!(fixture.store_bytes(), before);
}

/// `scan` with its valid MCP server copied to 65 ids, more than a manifest
/// holds.
fn crowded(scan: &ProjectScan) -> ProjectScan {
    let template = scan.entry(NOTES).unwrap().clone();
    let mut crowded = scan.clone();
    crowded.entries = (0..65)
        .map(|index| ProjectEntry {
            id: format!("mcp/s{index:02}"),
            ..template.clone()
        })
        .chain(
            scan.entries
                .iter()
                .filter(|e| e.resolved().is_none())
                .cloned(),
        )
        .collect();
    crowded.entries.sort_by(|a, b| a.id.cmp(&b.id));
    crowded.truncated = true;
    crowded
}

#[test]
fn resources_past_the_manifest_limit_never_start_and_cannot_be_approved() {
    let fixture = Fixture::with_project();
    let scan = crowded(&fixture.scan());
    let evaluation = evaluate(
        &scan,
        None,
        &fixture.store.snapshot(),
        DefaultProjectTrust::Always,
    );
    assert_eq!(state(&evaluation, "mcp/s63"), NEW_ADMITTED);
    assert_eq!(
        state(&evaluation, "mcp/s64"),
        (
            ResourceTrustState::Invalid {
                reason: "too many project resources (limit 64)".into()
            },
            false
        )
    );
    let session = SessionId::new();
    for choice in [
        ProjectTrustChoice::Trust,
        ProjectTrustChoice::TrustParent,
        ProjectTrustChoice::TrustSession,
    ] {
        let result = fixture.choose_with(
            session,
            &scan,
            choice,
            &fixture.root_text(),
            &scan.manifest_digest,
        );
        assert_eq!(result, Err(TrustError::TooMany));
    }
    assert_eq!(fixture.store_bytes(), None);
    // The view lists 64 resources and counts the others.
    let view = evaluation.view(session);
    assert_eq!(view.resources.len(), MAX_PROJECT_TRUST_RESOURCES);
    assert_eq!(
        view.omitted_resources, 2,
        "the 65th and the invalid docs server"
    );
}

impl Fixture {
    /// A `quip trust` choice for the folder.
    fn save(&self, choice: FolderChoice<'_>) -> Result<FolderOutcome, TrustError> {
        save_folder_choice(
            &self.store,
            choice,
            Decider::Cli,
            &unknown,
            Eviction::UntrustedGrants,
        )
    }

    fn allow(&self, scan: &ProjectScan, parent: bool) -> Result<FolderOutcome, TrustError> {
        self.save(FolderChoice::Allow {
            scan,
            parent,
            expected_root: scan.discovery_root.to_str().unwrap(),
            expected_manifest_digest: &scan.manifest_digest,
        })
    }
}

#[test]
fn quip_trust_saves_and_removes_folder_decisions_without_a_chat() {
    let fixture = Fixture::with_project();
    let root = fixture.root_text();
    let top = fixture.top.to_str().unwrap().to_owned();
    let scan = fixture.scan();

    // A stale review writes nothing, and neither does a review of another
    // folder with the same resources, or a crowded folder.
    let stale = fixture.save(FolderChoice::Allow {
        scan: &scan,
        parent: false,
        expected_root: &root,
        expected_manifest_digest: "sha256:stale",
    });
    assert_eq!(stale, Err(TrustError::Conflict));
    for parent in [false, true] {
        let elsewhere = fixture.save(FolderChoice::Allow {
            scan: &scan,
            parent,
            expected_root: &top,
            expected_manifest_digest: &scan.manifest_digest,
        });
        assert_eq!(elsewhere, Err(TrustError::Conflict));
    }
    let crowded = crowded(&scan);
    assert_eq!(fixture.allow(&crowded, false), Err(TrustError::TooMany));
    assert_eq!(fixture.store_bytes(), None);

    // Allow saves the folder's record with its current resources.
    let allowed = fixture.allow(&scan, false).unwrap();
    assert_eq!(allowed.saved.len(), 1);
    let (path, record) = &allowed.saved[0];
    assert_eq!(path, &root);
    assert!(record.trusted && record.decided_by == DecidedBy::Cli);
    assert_eq!(record.approved, Some(ApprovedManifest::of(&scan)));
    assert_eq!(record.revision, allowed.revision);
    assert_eq!((allowed.removed, allowed.derived_stopped), (None, 0));
    assert_eq!(state(&fixture.ask(), NOTES), APPROVED);

    // Deny saves it as not trusted; revoke removes it.
    let denied = fixture
        .save(FolderChoice::Deny {
            root: &root,
            parent: false,
        })
        .unwrap();
    assert_eq!(denied.saved[0].0, root);
    assert!(!denied.saved[0].1.trusted && denied.saved[0].1.approved.is_none());
    assert_eq!(state(&fixture.ask(), NOTES), DISABLED);
    let revoked = fixture
        .save(FolderChoice::Revoke {
            root: &root,
            parent: false,
        })
        .unwrap();
    assert_eq!(revoked.removed.as_ref().map(|(path, _)| path), Some(&root));
    assert!(revoked.saved.is_empty());
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, NOTES), NEW);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::FirstSeen));
    let bytes = fixture.store_bytes();
    assert_eq!(
        fixture.save(FolderChoice::Revoke {
            root: &root,
            parent: false,
        }),
        Err(TrustError::NoDecision(root.clone()))
    );
    assert_eq!(fixture.store_bytes(), bytes);

    // Allow with `parent` trusts the parent folder, and the folder's record
    // follows it with the folder's resources.
    let allowed = fixture.allow(&scan, true).unwrap();
    let saved: Vec<_> = allowed
        .saved
        .iter()
        .map(|(path, record)| {
            (
                path.as_str(),
                record.trusted,
                record.decided_by.clone(),
                record.approved.is_some(),
            )
        })
        .collect();
    assert_eq!(
        saved,
        [
            (top.as_str(), true, DecidedBy::Cli, false),
            (root.as_str(), true, DecidedBy::Parent(top.clone()), true),
        ]
    );
    assert_eq!(fixture.ask().saved, saved_decision_inherited(&fixture.top));
    assert_eq!(state(&fixture.ask(), NOTES), APPROVED);

    // Revoking the parent's record stops the folder's record applying, and
    // says so; so does denying the parent.
    let revoked = fixture
        .save(FolderChoice::Revoke {
            root: &root,
            parent: true,
        })
        .unwrap();
    assert_eq!(revoked.removed.as_ref().map(|(path, _)| path), Some(&top));
    assert_eq!(revoked.derived_stopped, 1);
    assert_eq!(state(&fixture.ask(), NOTES), NEW);
    fixture.allow(&scan, true).unwrap();
    let denied = fixture
        .save(FolderChoice::Deny {
            root: &root,
            parent: true,
        })
        .unwrap();
    assert_eq!(denied.saved[0].0, top);
    assert!(!denied.saved[0].1.trusted);
    assert_eq!(denied.derived_stopped, 1);
    assert_eq!(state(&fixture.ask(), NOTES), DISABLED);

    // With no explicit record above, there is nothing to revoke.
    fixture
        .save(FolderChoice::Revoke {
            root: &root,
            parent: true,
        })
        .unwrap();
    assert_eq!(
        fixture.save(FolderChoice::Revoke {
            root: &root,
            parent: true,
        }),
        Err(TrustError::NoDecision(format!("a folder above {root}")))
    );
    assert_eq!(
        fixture.save(FolderChoice::Deny {
            root: "/",
            parent: true,
        }),
        Err(TrustError::NoParent("/".into()))
    );
}

fn saved_decision_inherited(path: &Path) -> Option<SavedTrustDecision> {
    saved(path, true, true)
}

#[test]
fn a_folder_decision_from_quip_trust_replaces_older_grants_and_a_grant_can_be_revoked() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    let grant = |fixture: &Fixture| fixture.store.snapshot().grant(session).cloned();
    fixture.choose(session, ProjectTrustChoice::UntrustSession);
    let scan = fixture.scan();
    fixture.allow(&scan, false).unwrap();
    let evaluation = fixture.evaluate(grant(&fixture).as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(evaluation.session_grant, Some(false));

    // Revoking the grant leaves the chat to its folder's decision.
    let (removed, revision) = revoke_grant(&fixture.store, session, &unknown).unwrap();
    assert!(!removed.trusted);
    assert_eq!(revision, fixture.store.snapshot().file.revision);
    assert_eq!(grant(&fixture), None);
    assert_eq!(
        revoke_grant(&fixture.store, session, &unknown),
        Err(TrustError::NoDecision(format!("chat {session}")))
    );
}

#[test]
fn a_full_store_under_always_refuses_a_chat_decision_rather_than_drop_a_refusal() {
    let fixture = Fixture::with_project();
    let root = fixture.root_text();
    let scan = fixture.scan();
    // The oldest chat decision refuses the folder; the rest fill the store.
    let refused = SessionId::new();
    fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            change.set_grant(refused, &root, false, None);
            Ok(())
        })
        .unwrap();
    fixture
        .store
        .update(&unknown, Eviction::UntrustedGrants, |change| {
            for _ in 1..crate::trust::MAX_GRANTS {
                change.set_grant(SessionId::new(), &root, false, None);
            }
            Ok(())
        })
        .unwrap();
    let choose = |choice, policy| {
        let session = SessionId::new();
        apply_choice(
            &fixture.store,
            &ChoiceChat {
                session_id: session,
                root_id: session,
                ephemeral: false,
                scan: &scan,
            },
            &ProjectTrustUpdate {
                session_id: session,
                choice,
                root: root.clone(),
                expected_manifest_digest: scan.manifest_digest.clone(),
            },
            Decider::Tui,
            &unknown,
            Eviction::under(policy),
        )
    };
    let refusal = || fixture.store.snapshot().grant(refused).cloned();

    // Under "always" another chat's decision is refused, and the refusal
    // keeps the folder's resources off in its chat.
    let before = fixture.store_bytes();
    for choice in [
        ProjectTrustChoice::UntrustSession,
        ProjectTrustChoice::TrustSession,
    ] {
        assert_eq!(
            choose(choice, DefaultProjectTrust::Always),
            Err(TrustError::StoreFull)
        );
    }
    assert_eq!(fixture.store_bytes(), before);
    let kept = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Always);
    assert_eq!(state(&kept, NOTES), DISABLED);
    assert_eq!(state(&kept, LINT), DISABLED);

    // Under "ask" the refusal makes room. Its chat is then undecided, so
    // setting "always" later starts the folder's resources in it.
    assert!(matches!(
        choose(ProjectTrustChoice::UntrustSession, DefaultProjectTrust::Ask),
        Ok(ChoiceOutcome::Saved { .. })
    ));
    assert_eq!(refusal(), None);
    let dropped = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Always);
    assert_eq!(state(&dropped, NOTES), NEW_ADMITTED);
    assert_eq!(state(&dropped, LINT), NEW_ADMITTED);
}

impl Fixture {
    /// Saves, in one write that may evict what `eviction` allows, `count`
    /// records that follow the trusted folder `parent`, for folders below
    /// it named `<name>-NNNN`.
    fn follow(
        &self,
        parent: &Path,
        name: &str,
        count: usize,
        eviction: Eviction,
    ) -> Result<(), TrustError> {
        let parent = parent.to_str().unwrap();
        let approved = ApprovedManifest {
            manifest_digest: self.scan().manifest_digest,
            entries: BTreeMap::new(),
        };
        self.store.update(&unknown, eviction, |change| {
            for index in 0..count {
                change.set_record(
                    &format!("{parent}/{name}-{index:04}"),
                    true,
                    DecidedBy::Parent(parent.to_owned()),
                    Some(approved.clone()),
                );
            }
            Ok(())
        })
    }
}

#[test]
fn under_always_a_full_store_keeps_the_record_that_keeps_a_refusal_in_force() {
    let fixture = Fixture::with_project();
    let root = fixture.root_text();
    let always = Eviction::under(DefaultProjectTrust::Always);
    // Trust parent folder, from one chat, saves the folder above and a
    // record for this folder that follows it.
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    // Another chat then refuses the folder for itself, after that record,
    // so the refusal governs it.
    let refused = SessionId::new();
    fixture.choose(refused, ProjectTrustChoice::UntrustSession);
    let refusal = || fixture.store.snapshot().grant(refused).cloned();
    // The folder above is saved as trusted again, after the refusal. A
    // trusted folder above replaces an older untrusted chat decision, but
    // the folder's own record, older than the refusal, decides first.
    fixture.record(&fixture.top, true, None);
    let other = fixture.top.join("other-0000");
    fixture
        .follow(&fixture.top, "other", 1, Eviction::UntrustedGrants)
        .unwrap();
    let evaluated = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Always);
    assert_eq!(state(&evaluated, NOTES), DISABLED);

    // One more record than the store holds: the folder's record is the
    // oldest, but removing it would start the folder's resources in the
    // refusing chat, so the next oldest goes.
    fixture
        .follow(&fixture.top, "more", MAX_DERIVED_RECORDS - 1, always)
        .unwrap();
    let file = fixture.store.snapshot().file.clone();
    assert!(file.records.contains_key(&root));
    assert!(!file.records.contains_key(other.to_str().unwrap()));
    let evaluated = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Always);
    assert_eq!(state(&evaluated, NOTES), DISABLED);
    assert_eq!(state(&evaluated, LINT), DISABLED);
    // So does the next write, which takes the next oldest instead.
    fixture.follow(&fixture.top, "next", 1, always).unwrap();
    let file = fixture.store.snapshot().file.clone();
    assert!(file.records.contains_key(&root));
    let more = fixture.top.join("more-0000");
    assert!(!file.records.contains_key(more.to_str().unwrap()));

    // Under "ask" it goes. The newer trusted folder above then replaces the
    // refusal, whose chat waits for a choice, and "always" would start it.
    fixture
        .follow(&fixture.top, "last", 1, Eviction::UntrustedGrants)
        .unwrap();
    assert!(!fixture.store.snapshot().file.records.contains_key(&root));
    assert!(refusal().is_some());
    let asked = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Ask);
    assert_eq!(state(&asked, NOTES), NEW);
    let evaluated = fixture.evaluate(refusal().as_ref(), DefaultProjectTrust::Always);
    assert_eq!(state(&evaluated, NOTES), NEW_ADMITTED);
}

#[test]
fn under_always_a_full_store_keeps_the_records_a_refused_folders_record_follows() {
    let fixture = Fixture::new();
    let sub = fixture.root.join("sub");
    project(&sub);
    let sub_text = sub.to_str().unwrap();
    let scan = fixture.scan_at(&sub);
    let choose = |session, choice| {
        fixture
            .choose_with(session, &scan, choice, sub_text, &scan.manifest_digest)
            .unwrap()
    };
    // Trust parent folder in `sub`, then a refusal by another chat there.
    choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let refused = SessionId::new();
    choose(refused, ProjectTrustChoice::UntrustSession);
    let refusal = || fixture.store.snapshot().grant(refused).cloned();
    // Trust parent folder in the folder above: its record now follows the
    // top folder, and both are newer than the refusal. `sub`'s record,
    // older than the refusal, still decides first while it applies.
    fixture.choose(SessionId::new(), ProjectTrustChoice::TrustParent);
    let other = fixture.top.join("other-0000");
    fixture
        .follow(&fixture.top, "other", 1, Eviction::UntrustedGrants)
        .unwrap();
    let evaluate_sub = || {
        evaluate(
            &fixture.scan_at(&sub),
            refusal().as_ref(),
            &fixture.store.snapshot(),
            DefaultProjectTrust::Always,
        )
    };
    assert_eq!(state(&evaluate_sub(), NOTES), DISABLED);

    // One more record than the store holds. Without the folder above's
    // record, `sub`'s would stop applying and the top folder would replace
    // the refusal, so neither of those two goes, though both are older.
    fixture
        .follow(
            &fixture.top,
            "more",
            MAX_DERIVED_RECORDS - 2,
            Eviction::under(DefaultProjectTrust::Always),
        )
        .unwrap();
    let file = fixture.store.snapshot().file.clone();
    assert!(file.records.contains_key(sub_text));
    assert!(file.records[&fixture.root_text()].parent().is_some());
    assert!(!file.records.contains_key(other.to_str().unwrap()));
    assert_eq!(state(&evaluate_sub(), NOTES), DISABLED);
    assert_eq!(state(&evaluate_sub(), LINT), DISABLED);
}

#[test]
fn an_unreadable_store_admits_nothing_under_always() {
    let fixture = Fixture::with_project();
    fs::create_dir_all(fixture.store.path().parent().unwrap()).unwrap();
    fs::set_permissions(
        fixture.store.path().parent().unwrap(),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(fixture.store.path(), "{").unwrap();
    fs::set_permissions(fixture.store.path(), fs::Permissions::from_mode(0o600)).unwrap();
    let snapshot = fixture.store.snapshot();
    assert!(snapshot.unreadable);
    let always = evaluate(
        &fixture.scan(),
        None,
        &snapshot,
        DefaultProjectTrust::Always,
    );
    assert_eq!(state(&always, NOTES), NEW);
    assert_eq!(always.prompt, None);
    assert!(!always.effective_trusted);
    assert_eq!(
        always.folder,
        FolderDecision {
            trusted: false,
            source: DecisionSource::Policy
        }
    );
    assert!(
        always
            .store_problem
            .as_deref()
            .unwrap()
            .contains("not a valid trust store")
    );
    assert_eq!(
        folder_decision(
            &fixture.root_text(),
            None,
            &snapshot,
            DefaultProjectTrust::Always
        ),
        always.folder
    );
}

#[test]
fn the_folder_decision_names_its_source() {
    let fixture = Fixture::with_project();
    let root = fixture.root_text();
    let decide = |grant: Option<&Grant>, policy| {
        folder_decision(&root, grant, &fixture.store.snapshot(), policy)
    };
    let folder = |trusted, source| FolderDecision { trusted, source };
    assert_eq!(
        decide(None, DefaultProjectTrust::Ask),
        folder(false, DecisionSource::Undecided)
    );
    assert_eq!(
        decide(None, DefaultProjectTrust::Always),
        folder(true, DecisionSource::Policy)
    );
    assert_eq!(
        decide(None, DefaultProjectTrust::Never),
        folder(false, DecisionSource::Policy)
    );
    let top = fixture.top.to_str().unwrap().to_owned();
    fixture.record(&fixture.top, true, None);
    assert_eq!(
        decide(None, DefaultProjectTrust::Never),
        folder(true, DecisionSource::Inherited { path: top.clone() })
    );
    fixture.record(&fixture.root, false, None);
    assert_eq!(
        decide(None, DefaultProjectTrust::Always),
        folder(false, DecisionSource::Record { path: root.clone() })
    );
    let session = SessionId::new();
    fixture.choose(session, ProjectTrustChoice::TrustSession);
    let grant = fixture.store.snapshot().grant(session).cloned();
    assert_eq!(
        decide(grant.as_ref(), DefaultProjectTrust::Ask),
        folder(true, DecisionSource::Grant)
    );
    fixture.choose(session, ProjectTrustChoice::TrustParent);
    assert_eq!(
        decide(None, DefaultProjectTrust::Ask),
        folder(true, DecisionSource::Inherited { path: top })
    );
}

#[test]
fn a_new_chat_under_a_trusted_parent_records_its_baseline() {
    let fixture = Fixture::with_project();
    fixture.record(&fixture.top, true, None);
    let session = SessionId::new();
    let scan = fixture.scan();
    let baseline = |chat: BaselineChat<'_>, acted: &dyn Fn() -> bool| {
        baseline_new_chat(
            &fixture.store,
            &chat,
            acted,
            &unknown,
            Eviction::UntrustedGrants,
        )
        .unwrap()
    };
    let chat = BaselineChat {
        session_id: session,
        root_id: session,
        scan: &scan,
        ephemeral_grant: None,
    };
    assert_eq!(
        baseline(chat, &|| false),
        BaselineOutcome::Written {
            parent: fixture.top.to_str().unwrap().into()
        }
    );
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, NOTES), APPROVED);
    assert_eq!(state(&evaluation, LINT), APPROVED);
    assert_eq!(evaluation.prompt, None);
    // A resource written later stays pending.
    executable(&fixture.root.join(".quip/extensions/fmt"), SCRIPT);
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, "extension/fmt"), NEW);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));
    // The folder now has a record of its own, so another chat writes none.
    let revision = fixture.store.snapshot().file.revision;
    let other = SessionId::new();
    let scan = fixture.scan();
    assert_eq!(
        baseline(
            BaselineChat {
                session_id: other,
                root_id: other,
                scan: &scan,
                ephemeral_grant: None
            },
            &|| false
        ),
        BaselineOutcome::Skipped
    );
    assert_eq!(fixture.store.snapshot().file.revision, revision);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    Child,
    Acted,
    ActedBeforeTheLock,
    TooMany,
    OwnRecord,
    UntrustedParent,
    NoParentRecord,
    EphemeralGrant,
    PersistentGrant,
    NoResources,
}

#[test]
fn a_baseline_is_skipped_unless_every_condition_holds() {
    for case in [
        Skip::Child,
        Skip::Acted,
        Skip::ActedBeforeTheLock,
        Skip::TooMany,
        Skip::OwnRecord,
        Skip::UntrustedParent,
        Skip::NoParentRecord,
        Skip::EphemeralGrant,
        Skip::PersistentGrant,
        Skip::NoResources,
    ] {
        let fixture = if case == Skip::NoResources {
            Fixture::new()
        } else {
            Fixture::with_project()
        };
        if case != Skip::NoParentRecord {
            fixture.record(&fixture.top, true, None);
        }
        let session = SessionId::new();
        match case {
            Skip::OwnRecord => fixture.record(&fixture.root, false, None),
            Skip::UntrustedParent => fixture.record(&fixture.top, false, None),
            Skip::PersistentGrant => {
                fixture.choose(session, ProjectTrustChoice::UntrustSession);
            }
            _ => {}
        }
        let mut scan = fixture.scan();
        if case == Skip::TooMany {
            scan = crowded(&scan);
        }
        let ephemeral = grant(&fixture.root_text(), false, None, 0, 0);
        let chat = BaselineChat {
            session_id: session,
            root_id: if case == Skip::Child {
                SessionId::new()
            } else {
                session
            },
            scan: &scan,
            ephemeral_grant: (case == Skip::EphemeralGrant).then_some(&ephemeral),
        };
        // The second check, under the lock, sees a tool call the chat's
        // agent prepared after the first.
        let checks = Cell::new(0);
        let has_acted = || {
            checks.set(checks.get() + 1);
            match case {
                Skip::Acted => true,
                Skip::ActedBeforeTheLock => checks.get() > 1,
                _ => false,
            }
        };
        let before = fixture.store_bytes();
        assert_eq!(
            baseline_new_chat(
                &fixture.store,
                &chat,
                &has_acted,
                &unknown,
                Eviction::UntrustedGrants,
            )
            .unwrap(),
            BaselineOutcome::Skipped,
            "{case:?}"
        );
        assert_eq!(fixture.store_bytes(), before, "{case:?}");
        if case == Skip::ActedBeforeTheLock {
            assert_eq!(checks.get(), 2);
        }
    }
}

#[test]
fn a_baseline_that_cannot_be_written_leaves_the_resources_pending() {
    let fixture = Fixture::with_project();
    fixture.record(&fixture.top, true, None);
    assert!(fixture.store.snapshot().problem.is_none());
    // The file turns invalid after this process read it.
    fs::write(fixture.store.path(), "{").unwrap();
    let snapshot = fixture.store.snapshot();
    assert!(snapshot.problem.is_some() && !snapshot.unreadable);
    let session = SessionId::new();
    let scan = fixture.scan();
    let error = baseline_new_chat(
        &fixture.store,
        &BaselineChat {
            session_id: session,
            root_id: session,
            scan: &scan,
            ephemeral_grant: None,
        },
        &|| false,
        &unknown,
        Eviction::UntrustedGrants,
    )
    .unwrap_err();
    assert_eq!(
        baseline_diagnostic(&error),
        format!(
            "could not record the parent folder baseline: trust store is invalid; move it aside: {}",
            fixture.store.path().display()
        )
    );
    let evaluation = fixture.ask();
    assert_eq!(state(&evaluation, NOTES), NEW);
    assert_eq!(evaluation.prompt, Some(TrustPromptReason::Changed));
}

#[test]
fn the_view_carries_the_evaluation() {
    let fixture = Fixture::with_project();
    let session = SessionId::new();
    fixture.choose(session, ProjectTrustChoice::Trust);
    write(&fixture.root.join(compat_path(COMPAT_SETTINGS)), "{}");
    let scan = fixture.scan();
    let evaluation = fixture.ask();
    let view = evaluation.view(session);
    assert_eq!(view.session_id, session);
    assert_eq!(view.root, fixture.root_text());
    assert_eq!(view.parent.as_deref(), fixture.top.to_str());
    assert_eq!(view.saved, saved(&fixture.root, true, false));
    assert_eq!(view.session_grant, None);
    assert!(view.effective_trusted);
    assert_eq!(view.child_of, None);
    assert_eq!(view.policy, DefaultProjectTrust::Ask);
    assert_eq!(view.prompt, None);
    assert_eq!(view.manifest_digest, scan.manifest_digest);
    assert_eq!(view.omitted_resources, 0);
    assert_eq!(
        view.diagnostics,
        ["legacy project directory/settings.json: legacy project settings are not used"]
    );
    assert_eq!(view.store_problem, None);
    assert_eq!(
        view.resources
            .iter()
            .map(|resource| (
                resource.id.as_str(),
                resource.kind,
                resource.summary.as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (
                LINT,
                ProjectResourceKind::Extension,
                ".quip/extensions/lint"
            ),
            // An invalid resource shows its reason instead.
            (DOCS, ProjectResourceKind::McpHttp, ""),
            (NOTES, ProjectResourceKind::McpStdio, "./server.sh --stdio"),
        ]
    );
    assert_eq!(
        evaluation.store_revision,
        fixture.store.snapshot().file.revision
    );
    assert_eq!(parent_text("/"), None);
}
