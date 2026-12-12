//! Resolving a chat folder's project trust from its scan and the saved
//! decisions, and applying a user's choice.
//!
//! Evaluation is a pure function of the scan, a store snapshot, the chat's
//! grant and `default_project_trust`. It writes nothing. Only a choice and a
//! new chat's baseline write, under the store lock.

use super::{
    ProjectScan, ResolvedEntry, ResourceKind, ScanError, ScanInput,
    identity::IdentityCache,
    scan::scan_directory,
    store::{
        ApprovedEntry, ApprovedManifest, Change, ChatPresence, DecidedBy, Decider, Eviction, Grant,
        Record, Snapshot, StoreFile, TrustError, TrustStore, grant,
    },
};
use quip_types::{
    ChangedPart, DecisionSource, DefaultProjectTrust, FolderDecision,
    MAX_PROJECT_TRUST_DIAGNOSTICS, MAX_PROJECT_TRUST_RESOURCES, ProjectResourceInfo,
    ProjectResourceKind, ProjectTrustChoice, ProjectTrustUpdate, ProjectTrustView,
    ResourceTrustState, SavedTrustDecision, SessionId, TrustPromptReason,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The reason a valid resource past the manifest's 64 entries never starts.
const TOO_MANY: &str = "too many project resources (limit 64)";

/// A chat folder's project trust: what governs it and each resource's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluation {
    /// The canonical discovery root.
    pub root: String,
    /// The folder "Trust parent folder" names; `None` at `/`.
    pub parent: Option<String>,
    /// The governing decision: `Some(trusted)` when a grant or a saved
    /// decision governs the folder, `None` when nothing does.
    pub decision: Option<bool>,
    pub folder: FolderDecision,
    /// The saved decision for the folder or its nearest explicitly decided
    /// parent, whether or not the chat's grant overrides it.
    pub saved: Option<SavedTrustDecision>,
    /// The chat's grant for this folder, trusted or not.
    pub session_grant: Option<bool>,
    pub policy: DefaultProjectTrust,
    /// Every scanned resource in id order.
    pub entries: Vec<EvaluatedEntry>,
    pub prompt: Option<TrustPromptReason>,
    /// Whether the folder counts as trusted for this chat.
    pub effective_trusted: bool,
    /// For a child agent's chat, the root chat whose trust it follows.
    pub child_of: Option<SessionId>,
    pub manifest_digest: String,
    /// The scan's diagnostics; the daemon may add its own, such as a failed
    /// baseline.
    pub diagnostics: Vec<String>,
    /// The revision of the saved decisions it was evaluated with.
    pub store_revision: u64,
    pub store_problem: Option<String>,
}

/// One resource of an evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluatedEntry {
    pub info: ProjectResourceInfo,
    /// The entry digest of a valid resource.
    pub entry_digest: Option<String>,
}

impl Evaluation {
    /// The `(id, entry_digest)` of each resource the daemon starts now.
    pub fn admitted(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().filter_map(|entry| {
            entry
                .info
                .admitted
                .then_some((entry.info.id.as_str(), entry.entry_digest.as_deref()?))
        })
    }

    /// Whether the resource `id` with `entry_digest` starts now.
    pub fn admits(&self, id: &str, entry_digest: &str) -> bool {
        self.admitted()
            .any(|(admitted, digest)| admitted == id && digest == entry_digest)
    }

    /// The view a client shows, with at most 64 resources and 64
    /// diagnostics.
    pub fn view(&self, session_id: SessionId) -> ProjectTrustView {
        ProjectTrustView {
            session_id,
            root: self.root.clone(),
            parent: self.parent.clone(),
            saved: self.saved.clone(),
            session_grant: self.session_grant,
            folder: self.folder.clone(),
            effective_trusted: self.effective_trusted,
            child_of: self.child_of,
            policy: self.policy,
            prompt: self.prompt,
            manifest_digest: self.manifest_digest.clone(),
            resources: self
                .entries
                .iter()
                .take(MAX_PROJECT_TRUST_RESOURCES)
                .map(|entry| entry.info.clone())
                .collect(),
            omitted_resources: u32::try_from(
                self.entries
                    .len()
                    .saturating_sub(MAX_PROJECT_TRUST_RESOURCES),
            )
            .unwrap_or(u32::MAX),
            diagnostics: self
                .diagnostics
                .iter()
                .take(MAX_PROJECT_TRUST_DIAGNOSTICS)
                .cloned()
                .collect(),
            store_problem: self.store_problem.clone(),
        }
    }
}

/// The saved record that step b or c of the resolution chose.
#[derive(Clone, Copy)]
enum Saved<'a> {
    /// The record at the discovery root: an explicit one, or a derived one
    /// that applies.
    Root(&'a Record),
    /// The nearest explicit record above the discovery root.
    Ancestor(&'a str, &'a Record),
}

impl<'a> Saved<'a> {
    fn record(self) -> &'a Record {
        match self {
            Self::Root(record) | Self::Ancestor(_, record) => record,
        }
    }

    /// Whether the record replaces the chat's grant for `root`, made before
    /// it: the latest decision wins. A choice saved for the folder itself,
    /// by any chat or `quip trust`, Trust parent folder included, replaces
    /// any older grant. A decision for a folder above replaces an older
    /// grant only when one of the two is untrusted: a trusted folder above
    /// approves none of this folder's resources, so it must not drop what a
    /// trusted grant approved. A baseline carries the decision of the folder
    /// it follows, so one written when another chat opened in the folder
    /// replaces a grant only where that decision does, and never a
    /// `--no-approve` made after it.
    fn supersedes(self, root: &str, grant: &Grant, file: &StoreFile) -> bool {
        let record = self.record();
        let (decided, for_folder) = match self {
            Self::Root(record) if record.is_baseline() => {
                (file.decision_revision(root, record), false)
            }
            Self::Root(record) => (record.revision, true),
            Self::Ancestor(_, record) => (record.revision, false),
        };
        decided > grant.revision && (for_folder || !record.trusted || !grant.trusted)
    }
}

/// What governs a folder.
#[derive(Clone, Copy)]
enum Governing<'a> {
    Grant(&'a Grant),
    Saved(Saved<'a>),
}

impl<'a> Governing<'a> {
    fn trusted(self) -> bool {
        match self {
            Self::Grant(grant) => grant.trusted,
            Self::Saved(saved) => saved.record().trusted,
        }
    }

    /// The resources the decision approved. A trusted ancestor pins none.
    fn pinned(self) -> Option<&'a ApprovedManifest> {
        match self {
            Self::Grant(grant) => grant.approved.as_ref(),
            Self::Saved(Saved::Root(record)) => record.approved.as_ref(),
            Self::Saved(Saved::Ancestor(..)) => None,
        }
    }
}

struct Resolution<'a> {
    governing: Option<Governing<'a>>,
    saved: Option<Saved<'a>>,
    grant: Option<&'a Grant>,
}

/// Step 1 of the resolution: the chat's grant for `root`, unless a newer
/// decision replaced it (`Saved::supersedes`); the record at `root`; the
/// nearest explicit record above it; or nothing.
fn resolve<'a>(root: &str, grant: Option<&'a Grant>, file: &'a StoreFile) -> Resolution<'a> {
    let grant = grant.filter(|grant| grant.root == root);
    let saved = saved_record(root, file);
    let governing = match (grant, saved) {
        (Some(grant), Some(saved)) if !saved.supersedes(root, grant, file) => {
            Some(Governing::Grant(grant))
        }
        (Some(grant), None) => Some(Governing::Grant(grant)),
        (_, Some(saved)) => Some(Governing::Saved(saved)),
        (None, None) => None,
    };
    Resolution {
        governing,
        saved,
        grant,
    }
}

fn saved_record<'a>(root: &str, file: &'a StoreFile) -> Option<Saved<'a>> {
    if let Some(record) = file.records.get(root)
        && file.applies(root, record)
    {
        return Some(Saved::Root(record));
    }
    file.nearest_explicit_ancestor(root)
        .map(|(path, record)| Saved::Ancestor(path, record))
}

fn saved_decision(root: &str, saved: Saved<'_>) -> SavedTrustDecision {
    match saved {
        Saved::Root(record) => match record.parent() {
            None => SavedTrustDecision {
                path: root.to_owned(),
                trusted: record.trusted,
                inherited: false,
            },
            Some(parent) => SavedTrustDecision {
                path: parent.to_owned(),
                trusted: record.trusted,
                inherited: true,
            },
        },
        Saved::Ancestor(path, record) => SavedTrustDecision {
            path: path.to_owned(),
            trusted: record.trusted,
            inherited: true,
        },
    }
}

/// `default_project_trust` admits new and changed resources only while the
/// saved decisions can be read.
fn policy_admits(policy: DefaultProjectTrust, snapshot: &Snapshot) -> bool {
    policy == DefaultProjectTrust::Always && !snapshot.unreadable
}

fn folder(
    root: &str,
    governing: Option<Governing<'_>>,
    policy: DefaultProjectTrust,
    snapshot: &Snapshot,
) -> FolderDecision {
    match governing {
        Some(Governing::Grant(grant)) => FolderDecision {
            trusted: grant.trusted,
            source: DecisionSource::Grant,
        },
        Some(Governing::Saved(saved)) => {
            let decision = saved_decision(root, saved);
            FolderDecision {
                trusted: decision.trusted,
                source: if decision.inherited {
                    DecisionSource::Inherited {
                        path: decision.path,
                    }
                } else {
                    DecisionSource::Record {
                        path: decision.path,
                    }
                },
            }
        }
        None => match policy {
            DefaultProjectTrust::Ask => FolderDecision {
                trusted: false,
                source: DecisionSource::Undecided,
            },
            DefaultProjectTrust::Always | DefaultProjectTrust::Never => FolderDecision {
                trusted: policy_admits(policy, snapshot),
                source: DecisionSource::Policy,
            },
        },
    }
}

/// Whether the folder `discovery_root` is trusted for a chat with `grant`,
/// without its resources: step 1 of the resolution, then the policy. Text
/// settings that only a trusted folder may supply read this. Under `ask`
/// with nothing decided, the folder is not trusted.
pub fn folder_decision(
    discovery_root: &str,
    grant: Option<&Grant>,
    snapshot: &Snapshot,
    policy: DefaultProjectTrust,
) -> FolderDecision {
    let resolution = resolve(discovery_root, grant, &snapshot.file);
    folder(discovery_root, resolution.governing, policy, snapshot)
}

/// Evaluates a root chat's folder from its `scan`. `grant` is the chat's
/// grant, from the store for a persistent chat or from memory for an
/// ephemeral one; a grant made for another folder is ignored.
pub fn evaluate(
    scan: &ProjectScan,
    grant: Option<&Grant>,
    snapshot: &Snapshot,
    policy: DefaultProjectTrust,
) -> Evaluation {
    let root = root_text(scan);
    let resolution = resolve(&root, grant, &snapshot.file);
    let decision = resolution.governing.map(Governing::trusted);
    let pinned = resolution.governing.and_then(Governing::pinned);
    let admits_pending = decision != Some(false) && policy_admits(policy, snapshot);
    let entries = entries(scan, |id, resolved| {
        if decision == Some(false) {
            return (ResourceTrustState::Disabled, false);
        }
        match pinned.and_then(|manifest| manifest.entries.get(id)) {
            Some(approved) if approved.entry_digest == resolved.entry_digest => {
                (ResourceTrustState::Approved, true)
            }
            Some(approved) => (
                ResourceTrustState::Changed {
                    parts: changed_parts(approved.into(), resolved.into()),
                },
                admits_pending,
            ),
            None => (ResourceTrustState::New, admits_pending),
        }
    });
    let pending = entries.iter().any(|entry| {
        !entry.info.admitted
            && matches!(
                entry.info.state,
                ResourceTrustState::New | ResourceTrustState::Changed { .. }
            )
    });
    let prompt = match decision {
        Some(true) if pending => Some(TrustPromptReason::Changed),
        None if pending && policy == DefaultProjectTrust::Ask => Some(TrustPromptReason::FirstSeen),
        _ => None,
    };
    let any_valid = scan.entries.iter().any(|entry| entry.resolved().is_some());
    Evaluation {
        parent: parent_text(&root),
        decision,
        folder: folder(&root, resolution.governing, policy, snapshot),
        saved: resolution.saved.map(|saved| saved_decision(&root, saved)),
        session_grant: resolution.grant.map(|grant| grant.trusted),
        policy,
        entries,
        prompt,
        effective_trusted: decision == Some(true)
            || (decision.is_none() && (policy_admits(policy, snapshot) || !any_valid)),
        child_of: None,
        manifest_digest: scan.manifest_digest.clone(),
        diagnostics: scan.diagnostics.clone(),
        store_revision: snapshot.file.revision,
        store_problem: snapshot.problem.clone(),
        root,
    }
}

/// Evaluates a child agent's chat. It admits only resources whose id and
/// entry digest the root chat admits now: new and changed resources in the
/// child's checkout stay disabled, with no prompt, no policy admission and
/// no grant. `root` is the root chat's evaluation and `root_scan` its scan.
pub fn evaluate_child(
    root: &Evaluation,
    root_scan: &ProjectScan,
    child_scan: &ProjectScan,
    root_id: SessionId,
) -> Evaluation {
    let admitted: BTreeMap<&str, &str> = root.admitted().collect();
    let entries = entries(child_scan, |id, resolved| {
        if root.decision == Some(false) {
            return (ResourceTrustState::Disabled, false);
        }
        match admitted.get(id) {
            Some(digest) if *digest == resolved.entry_digest => {
                (ResourceTrustState::Approved, true)
            }
            Some(_) => {
                let parts = root_scan
                    .entry(id)
                    .and_then(|entry| entry.resolved())
                    .map(|approved| changed_parts(approved.into(), resolved.into()))
                    .unwrap_or_else(|| vec![ChangedPart::Definition]);
                (ResourceTrustState::Changed { parts }, false)
            }
            None => (ResourceTrustState::New, false),
        }
    });
    let child_root = root_text(child_scan);
    Evaluation {
        parent: parent_text(&child_root),
        root: child_root,
        decision: root.decision,
        folder: root.folder.clone(),
        saved: root.saved.clone(),
        session_grant: None,
        policy: root.policy,
        entries,
        prompt: None,
        effective_trusted: root.effective_trusted,
        child_of: Some(root_id),
        manifest_digest: child_scan.manifest_digest.clone(),
        diagnostics: child_scan.diagnostics.clone(),
        store_revision: root.store_revision,
        store_problem: root.store_problem.clone(),
    }
}

/// The folder a child agent's resources are scanned in. A child that shares
/// the root's working directory uses the root's discovery root. A worktree
/// child, whose checkout is of the project base, uses the same folder below
/// its checkout as the root's discovery root is below the project base, so
/// identical files have identical identities.
pub fn child_directory(root_cwd: &Path, root_scan: &ProjectScan, child_cwd: &Path) -> PathBuf {
    if child_cwd == root_cwd {
        return root_scan.discovery_root.clone();
    }
    match root_scan
        .discovery_root
        .strip_prefix(&root_scan.project_base)
    {
        Ok(relative) if !relative.as_os_str().is_empty() => child_cwd.join(relative),
        _ => child_cwd.to_path_buf(),
    }
}

/// Scans `input.cwd` and evaluates it for a root chat with `grant`.
pub fn evaluate_directory(
    input: &ScanInput<'_>,
    cache: &IdentityCache,
    store: &TrustStore,
    grant: Option<&Grant>,
    policy: DefaultProjectTrust,
) -> Result<(ProjectScan, Evaluation), ScanError> {
    let scan = scan_directory(input, cache)?;
    let evaluation = evaluate(&scan, grant, &store.snapshot(), policy);
    Ok((scan, evaluation))
}

/// Each scanned resource with the state and admission `decide` gives a
/// valid one in the manifest. Invalid resources, and valid ones past the
/// manifest's 64 entries, never start.
fn entries(
    scan: &ProjectScan,
    mut decide: impl FnMut(&str, &ResolvedEntry) -> (ResourceTrustState, bool),
) -> Vec<EvaluatedEntry> {
    let manifest: BTreeSet<&str> = scan.manifest().map(|(id, _)| id).collect();
    scan.entries
        .iter()
        .map(|entry| {
            let (state, admitted, digest) = match &entry.state {
                super::EntryState::Invalid { reason } => (
                    ResourceTrustState::Invalid {
                        reason: reason.clone(),
                    },
                    false,
                    None,
                ),
                super::EntryState::Valid(resolved) if !manifest.contains(entry.id.as_str()) => (
                    ResourceTrustState::Invalid {
                        reason: TOO_MANY.to_owned(),
                    },
                    false,
                    Some(resolved.entry_digest.clone()),
                ),
                super::EntryState::Valid(resolved) => {
                    let (state, admitted) = decide(&entry.id, resolved);
                    (state, admitted, Some(resolved.entry_digest.clone()))
                }
            };
            EvaluatedEntry {
                info: ProjectResourceInfo {
                    id: entry.id.clone(),
                    kind: entry.kind.into(),
                    name: entry.name.clone(),
                    source: entry.source.clone(),
                    summary: entry.summary.clone(),
                    state,
                    admitted,
                },
                entry_digest: digest,
            }
        })
        .collect()
}

/// The digests a changed resource is compared by.
#[derive(Clone, Copy)]
struct Parts<'a> {
    definition: &'a str,
    executable: Option<&'a str>,
    referenced: &'a str,
}

impl<'a> From<&'a ApprovedEntry> for Parts<'a> {
    fn from(entry: &'a ApprovedEntry) -> Self {
        Self {
            definition: &entry.definition,
            executable: entry.executable.as_deref(),
            referenced: &entry.referenced,
        }
    }
}

impl<'a> From<&'a ResolvedEntry> for Parts<'a> {
    fn from(entry: &'a ResolvedEntry) -> Self {
        Self {
            definition: &entry.definition_digest,
            executable: entry.executable_digest.as_deref(),
            referenced: &entry.referenced_digest,
        }
    }
}

/// The parts of `current` that differ from `approved`.
fn changed_parts(approved: Parts<'_>, current: Parts<'_>) -> Vec<ChangedPart> {
    let mut parts = Vec::new();
    if approved.definition != current.definition {
        parts.push(ChangedPart::Definition);
    }
    if approved.executable != current.executable {
        parts.push(ChangedPart::Executable);
    }
    if approved.referenced != current.referenced {
        parts.push(ChangedPart::Referenced);
    }
    if parts.is_empty() {
        // The entry digest covers the kind and source through the
        // definition digest, so equal parts with a different entry digest
        // mean the approval was recorded differently; call it the
        // definition.
        parts.push(ChangedPart::Definition);
    }
    parts
}

fn root_text(scan: &ProjectScan) -> String {
    // A discovery root is UTF-8; `discovery_root` refuses any other.
    scan.discovery_root.to_string_lossy().into_owned()
}

fn parent_text(root: &str) -> Option<String> {
    Path::new(root)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
}

impl From<ResourceKind> for ProjectResourceKind {
    fn from(kind: ResourceKind) -> Self {
        match kind {
            ResourceKind::McpStdio => Self::McpStdio,
            ResourceKind::McpHttp => Self::McpHttp,
            ResourceKind::Extension => Self::Extension,
        }
    }
}

/// The chat a choice is made for.
#[derive(Clone, Copy, Debug)]
pub struct ChoiceChat<'a> {
    pub session_id: SessionId,
    pub root_id: SessionId,
    /// An ephemeral chat's grants live in memory, not in the store.
    pub ephemeral: bool,
    /// A fresh scan of the chat's current working directory.
    pub scan: &'a ProjectScan,
}

/// What a choice did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceOutcome {
    /// Written to the store at this revision. A choice saved for the folder
    /// also removed the chat's own grant, so it applies to the chat at once;
    /// for an ephemeral chat, the caller drops the grant it keeps.
    Saved { revision: u64 },
    /// An ephemeral chat's grant, which the caller keeps in memory until the
    /// chat closes.
    EphemeralGrant(Grant),
}

/// Applies a user's choice for a chat. Every choice fails with `Conflict`
/// when its `root` is no longer the chat's discovery root, and a choice
/// that approves resources also when the folder's manifest digest differs
/// from the one the user reviewed; both are checked under the store lock. A
/// child chat's choice and an approval of more than 64 resources are
/// refused.
///
/// - Trust: the folder's record, trusted, with its current resources.
/// - Trust parent folder: the parent's record, trusted, keeping the
///   resources a trusted record of the parent that applies already
///   approved; and the folder's record following the parent, with its
///   current resources.
/// - Trust (this session only): the chat's grant with its current resources.
/// - Do not trust: the folder's record, untrusted.
/// - Do not trust (this session only): the chat's grant, untrusted.
///
/// `eviction` is what the write may evict to stay within the store's limits
/// ([`TrustStore::update`]).
pub fn apply_choice(
    store: &TrustStore,
    chat: &ChoiceChat<'_>,
    update: &ProjectTrustUpdate,
    decider: Decider,
    chats: &dyn Fn(SessionId) -> ChatPresence,
    eviction: Eviction,
) -> Result<ChoiceOutcome, TrustError> {
    if update.session_id != chat.session_id {
        return Err(TrustError::OtherChat);
    }
    if chat.root_id != chat.session_id {
        return Err(TrustError::Child);
    }
    let root = root_text(chat.scan);
    let check = || {
        if update.root != root {
            return Err(TrustError::Conflict);
        }
        if update.choice.approves_resources() {
            if update.expected_manifest_digest != chat.scan.manifest_digest {
                return Err(TrustError::Conflict);
            }
            if chat.scan.truncated {
                return Err(TrustError::TooMany);
            }
        }
        Ok(())
    };
    let session_only = matches!(
        update.choice,
        ProjectTrustChoice::TrustSession | ProjectTrustChoice::UntrustSession
    );
    if chat.ephemeral && session_only {
        check()?;
        let trusted = update.choice == ProjectTrustChoice::TrustSession;
        return Ok(ChoiceOutcome::EphemeralGrant(grant(
            &root,
            trusted,
            trusted.then(|| ApprovedManifest::of(chat.scan)),
            store.snapshot().file.revision,
            crate::now_ms(),
        )));
    }
    store.update(chats, eviction, |change| {
        check()?;
        let manifest = || Some(ApprovedManifest::of(chat.scan));
        match update.choice {
            ProjectTrustChoice::Trust => {
                change.set_record(&root, true, decider.into(), manifest());
            }
            ProjectTrustChoice::TrustParent => {
                trust_parent(change, &root, decider, ApprovedManifest::of(chat.scan))?;
            }
            ProjectTrustChoice::Untrust => {
                change.set_record(&root, false, decider.into(), None);
            }
            ProjectTrustChoice::TrustSession => {
                change.set_grant(chat.session_id, &root, true, manifest());
                return Ok(ChoiceOutcome::Saved {
                    revision: change.revision(),
                });
            }
            ProjectTrustChoice::UntrustSession => {
                change.set_grant(chat.session_id, &root, false, None);
                return Ok(ChoiceOutcome::Saved {
                    revision: change.revision(),
                });
            }
        }
        change.remove_grant(chat.session_id);
        Ok(ChoiceOutcome::Saved {
            revision: change.revision(),
        })
    })
}

/// Saves Trust parent folder for the folder `root`: the parent's record,
/// trusted, keeping the resources a trusted record of the parent that
/// applies already approved, and the folder's record following the parent
/// with `manifest`. Returns the parent.
fn trust_parent(
    change: &mut Change<'_>,
    root: &str,
    decider: Decider,
    manifest: ApprovedManifest,
) -> Result<String, TrustError> {
    let parent = parent_text(root).ok_or_else(|| TrustError::NoParent(root.to_owned()))?;
    let file = change.file();
    let kept = file
        .records
        .get(&parent)
        .filter(|record| record.trusted && file.applies(&parent, record))
        .and_then(|record| record.approved.clone());
    change.set_record(&parent, true, decider.into(), kept);
    change.set_record(
        root,
        true,
        DecidedBy::Parent(parent.clone()),
        Some(manifest),
    );
    Ok(parent)
}

/// A decision `quip trust` saves for a folder, with no chat.
#[derive(Clone, Copy, Debug)]
pub enum FolderChoice<'a> {
    /// Trust the folder `scan` found with its current resources, or with
    /// `parent` choose Trust parent folder for it. The choice is a
    /// `Conflict` unless the scan found the folder `expected_root` with the
    /// manifest `expected_manifest_digest`, the folder and resources the
    /// user reviewed: another folder with the same resources has the same
    /// digest, and the parent trusted is always `expected_root`'s.
    Allow {
        scan: &'a ProjectScan,
        parent: bool,
        expected_root: &'a str,
        expected_manifest_digest: &'a str,
    },
    /// Save the discovery root `root`, or with `parent` its parent folder,
    /// as not trusted.
    Deny { root: &'a str, parent: bool },
    /// Remove the record saved for the discovery root `root`, or with
    /// `parent` the nearest explicit record above it.
    Revoke { root: &'a str, parent: bool },
}

/// What a [`FolderChoice`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderOutcome {
    /// The records it saved, by folder: one, or for Trust parent folder the
    /// parent's and then the folder's.
    pub saved: Vec<(String, Record)>,
    /// The record it removed, by folder.
    pub removed: Option<(String, Record)>,
    /// The store revision it wrote.
    pub revision: u64,
    /// How many records that follow a trusted parent folder applied before
    /// the choice and no longer do.
    pub derived_stopped: usize,
}

/// Applies a [`FolderChoice`] under the store lock. Decisions for a folder
/// are newer than every grant, so they apply to its chats at once, as a
/// choice saved in the terminal does. An approval of more than 64 resources
/// is refused, and revoking a record that does not exist is
/// [`TrustError::NoDecision`]. `eviction` is what the write may evict to
/// stay within the store's limits ([`TrustStore::update`]).
pub fn save_folder_choice(
    store: &TrustStore,
    choice: FolderChoice<'_>,
    decider: Decider,
    chats: &dyn Fn(SessionId) -> ChatPresence,
    eviction: Eviction,
) -> Result<FolderOutcome, TrustError> {
    store.update(chats, eviction, |change| {
        let before = change.file().clone();
        let mut saved = Vec::new();
        let mut removed = None;
        match choice {
            FolderChoice::Allow {
                scan,
                parent,
                expected_root,
                expected_manifest_digest,
            } => {
                let root = root_text(scan);
                if root != expected_root || expected_manifest_digest != scan.manifest_digest {
                    return Err(TrustError::Conflict);
                }
                if scan.truncated {
                    return Err(TrustError::TooMany);
                }
                let manifest = ApprovedManifest::of(scan);
                if parent {
                    saved.push(trust_parent(change, &root, decider, manifest)?);
                } else {
                    change.set_record(&root, true, decider.into(), Some(manifest));
                }
                saved.push(root);
            }
            FolderChoice::Deny { root, parent } => {
                let path = if parent {
                    parent_text(root).ok_or_else(|| TrustError::NoParent(root.to_owned()))?
                } else {
                    root.to_owned()
                };
                change.set_record(&path, false, decider.into(), None);
                saved.push(path);
            }
            FolderChoice::Revoke { root, parent } => {
                let path = if parent {
                    change
                        .file()
                        .nearest_explicit_ancestor(root)
                        .map(|(path, _)| path.to_owned())
                        .ok_or_else(|| TrustError::NoDecision(format!("a folder above {root}")))?
                } else {
                    root.to_owned()
                };
                let record = change
                    .remove_record(&path)
                    .ok_or_else(|| TrustError::NoDecision(path.clone()))?;
                removed = Some((path, record));
            }
        }
        let saved = saved
            .into_iter()
            .map(|path| {
                let record = change.file().records[&path].clone();
                (path, record)
            })
            .collect();
        Ok(FolderOutcome {
            saved,
            removed,
            revision: change.revision(),
            derived_stopped: before.derived_stopped(change.file()),
        })
    })
}

/// Removes a persistent chat's grant under the store lock, returning it and
/// the store revision written; a chat without one is
/// [`TrustError::NoDecision`]. The chat then follows its folder's decision.
/// The write only removes, so it never has to evict, and it keeps every
/// other grant without reading the policy.
pub fn revoke_grant(
    store: &TrustStore,
    session_id: SessionId,
    chats: &dyn Fn(SessionId) -> ChatPresence,
) -> Result<(Grant, u64), TrustError> {
    store.update(chats, Eviction::KeepGrants, |change| {
        let grant = change
            .remove_grant(session_id)
            .ok_or_else(|| TrustError::NoDecision(format!("chat {session_id}")))?;
        Ok((grant, change.revision()))
    })
}

/// A new chat a baseline may be recorded for.
#[derive(Clone, Copy, Debug)]
pub struct BaselineChat<'a> {
    pub session_id: SessionId,
    pub root_id: SessionId,
    /// A scan of the chat's working directory.
    pub scan: &'a ProjectScan,
    /// An ephemeral chat's grant, which lives in memory.
    pub ephemeral_grant: Option<&'a Grant>,
}

/// What a baseline did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaselineOutcome {
    /// The folder's record is now a baseline that follows the trusted parent
    /// folder `parent`, with the folder's current resources.
    Written { parent: String },
    /// Nothing applied, so nothing was written.
    Skipped,
}

/// Records the resources of a new chat's folder as approved, in a baseline
/// record, when an explicitly trusted parent folder governs it, so that
/// resources an agent writes later stay pending. It writes only for a root
/// chat whose agent has prepared no tool call, which `has_acted` reports,
/// with no grant for the folder and no applicable record of the folder's
/// own, whose nearest explicit record above is trusted, and whose manifest
/// is neither empty nor truncated. A run alone does not count, so a first
/// turn that waits for the baseline does not prevent it. The conditions are
/// checked again under the store lock, `has_acted` included. It never runs
/// for a fork, clone, transfer, import, attach, reload or model request.
/// `eviction` is what the write may evict to stay within the store's limits
/// ([`TrustStore::update`]).
pub fn baseline_new_chat(
    store: &TrustStore,
    chat: &BaselineChat<'_>,
    has_acted: &dyn Fn() -> bool,
    chats: &dyn Fn(SessionId) -> ChatPresence,
    eviction: Eviction,
) -> Result<BaselineOutcome, TrustError> {
    let root = root_text(chat.scan);
    let applies = |grant: &Grant| grant.root == root;
    if chat.session_id != chat.root_id
        || chat.ephemeral_grant.is_some_and(applies)
        || chat.scan.truncated
        || chat.scan.manifest().next().is_none()
        || has_acted()
    {
        return Ok(BaselineOutcome::Skipped);
    }
    let eligible = |file: &StoreFile| -> Option<String> {
        if file.sessions.get(&chat.session_id).is_some_and(applies) {
            return None;
        }
        match saved_record(&root, file)? {
            Saved::Ancestor(path, record) if record.trusted => Some(path.to_owned()),
            _ => None,
        }
    };
    if eligible(&store.snapshot().file).is_none() {
        return Ok(BaselineOutcome::Skipped);
    }
    store.update(chats, eviction, |change| {
        let Some(parent) = eligible(change.file()) else {
            return Ok(BaselineOutcome::Skipped);
        };
        if has_acted() {
            return Ok(BaselineOutcome::Skipped);
        }
        change.set_record(
            &root,
            true,
            DecidedBy::Baseline(parent.clone()),
            Some(ApprovedManifest::of(chat.scan)),
        );
        Ok(BaselineOutcome::Written { parent })
    })
}

/// The diagnostic a chat's view shows when its baseline failed, such as
/// with a [`TrustError`] or a [`ScanError`]. The resources stay pending.
pub fn baseline_diagnostic(error: &dyn std::fmt::Display) -> String {
    format!("could not record the parent folder baseline: {error}")
}

#[cfg(test)]
mod tests;
