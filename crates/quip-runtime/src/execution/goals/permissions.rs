//! Goal work that waits for a permission the settings turned off.
//!
//! An attempt that the agent permissions in settings held back blocks its
//! item on that permission instead of being charged as an attempt without
//! progress: when its report names what it needs, when its file changes
//! cannot be verified without the shell, when a call was refused by the
//! settings and nothing else moved, and when it would otherwise exhaust its
//! item while file or shell access is off. Only a restriction a settings
//! change can lift blocks, so a model cannot fake one, and a restriction its
//! parent or its workspace made keeps the usual no-progress handling. The
//! daemon readies the item again once the settings allow it.

use super::*;
use quip_types::{AgentCapability, AgentPermissions, AgentWorkspace};

/// The capabilities a block on several names, in the order it names them.
const ORDER: [AgentCapability; 5] = [
    AgentCapability::Shell,
    AgentCapability::FileWrite,
    AgentCapability::FileRead,
    AgentCapability::Browser,
    AgentCapability::Spawn,
];

/// What an attempt that ignores the instruction to say what it needs can
/// block on when it would exhaust its item. Browser tools and sub-agents,
/// which users often turn off by choice, are rarely what stalls work; a
/// model that needs them says so or is refused.
const STALLS: [AgentCapability; 3] = [
    AgentCapability::Shell,
    AgentCapability::FileWrite,
    AgentCapability::FileRead,
];

/// Where the user turns a permission on.
const WHERE: &str = "with /permissions or in /settings, under Agent permissions and coordination";

/// What the daemon reads of the settings when it settles or wakes goal work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GoalSettings {
    /// The agent permissions in settings.
    pub(crate) permissions: AgentPermissions,
    /// Whether the daemon offers browser tools at all.
    pub(crate) browser: bool,
}

/// What a goal's session may use, as the checks that settle or wake its
/// work see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PermissionView {
    /// The most the session may have: full access for a root chat, or a
    /// child's stored cap within its research workspace.
    cap: AgentPermissions,
    /// The agent permissions in settings.
    settings: AgentPermissions,
    /// Whether the daemon offers browser tools at all.
    browser: bool,
}

impl PermissionView {
    /// The view of a session whose cap is `cap` under `settings`.
    pub(crate) fn new(cap: AgentPermissions, settings: AgentPermissions, browser: bool) -> Self {
        Self {
            // A cap that allows the shell without file writes allows none.
            cap: cap.intersect(AgentPermissions::FULL),
            settings,
            browser,
        }
    }

    /// The view of `session`'s work under `settings`.
    pub(super) fn of(
        tx: &GoalTransaction<'_>,
        session: SessionId,
        settings: GoalSettings,
    ) -> StoreResult<Self> {
        Ok(Self::new(
            session_cap(tx, session)?,
            settings.permissions,
            settings.browser,
        ))
    }

    /// Whether the session may use `capability` now.
    fn allows(&self, capability: AgentCapability) -> bool {
        capability.allowed_by(self.cap.intersect(self.settings))
    }

    /// Whether something more deliberate than the settings keeps
    /// `capability` from the session: its parent's assignment, its research
    /// workspace, or a daemon without the browser. No settings change lifts
    /// that.
    fn excluded(&self, capability: AgentCapability) -> bool {
        !capability.allowed_by(self.cap)
            || (capability == AgentCapability::Browser && !self.browser)
    }

    /// Whether the settings, and nothing more deliberate, keep `capability`
    /// from the session, so that turning it on in settings gives it back.
    pub(crate) fn restricts(&self, capability: AgentCapability) -> bool {
        !self.excluded(capability) && !self.allows(capability)
    }

    /// What the settings keep from the session, in a block's order.
    fn restricted(&self) -> Vec<AgentCapability> {
        ORDER
            .into_iter()
            .filter(|capability| self.restricts(*capability))
            .collect()
    }

    /// The file and shell access the settings keep from the session, which
    /// an attempt that would exhaust its item blocks on.
    fn stalled(&self) -> Vec<AgentCapability> {
        self.restricted()
            .into_iter()
            .filter(|capability| STALLS.contains(capability))
            .collect()
    }

    /// The switches in settings that are off and keep `capabilities` from
    /// the session, in a block's order. A shell command also needs file
    /// writes, and MCP and extension tools need every permission, so with
    /// the shell switch on and file writes off, shell commands wait for
    /// file writes.
    fn switches(&self, capabilities: &[AgentCapability]) -> Vec<AgentCapability> {
        use AgentCapability::{FileRead, FileWrite, FullAccess, Shell};
        let switches: Vec<_> = ORDER
            .into_iter()
            .filter(|switch| !switch.allowed_by(self.settings))
            .filter(|switch| {
                capabilities.iter().any(|capability| {
                    capability == switch
                        || matches!((capability, switch), (Shell, FileWrite))
                        || (*capability == FullAccess && *switch != FileRead)
                })
            })
            .collect();
        if switches.is_empty() {
            capabilities.to_vec()
        } else {
            switches
        }
    }

    /// The block of work that needs `needed`, the first of which it waits
    /// for. It names the switches to turn on, and what for when that is
    /// something else, as in `Needs file writes for shell commands.`
    fn block(&self, needed: &[AgentCapability]) -> BlockReason {
        let switches = self.switches(needed);
        let (mut text, _, pronoun) = named(&switches);
        let other: Vec<_> = needed
            .iter()
            .copied()
            .filter(|capability| !switches.contains(capability))
            .collect();
        if !other.is_empty() {
            text = format!("{text} for {}", named(&other).0);
        }
        BlockReason::Permission {
            permission: needed[0].key().to_owned(),
            next_action: format!(
                "Needs {text}. Turn {pronoun} on {WHERE}, and the goal resumes by itself."
            ),
        }
    }

    /// The block of work that made no progress while the settings kept
    /// `restricted` from it, which waits for any of them.
    fn no_progress(&self, restricted: &[AgentCapability]) -> BlockReason {
        let (text, verb, pronoun) = named(&self.switches(restricted));
        BlockReason::Permission {
            permission: restricted
                .iter()
                .map(|capability| capability.key())
                .collect::<Vec<_>>()
                .join(","),
            next_action: format!(
                "No progress while {text} {verb} off. Turn {pronoun} on {WHERE}, and the goal \
                 resumes by itself, or use /goal resume to retry as is."
            ),
        }
    }

    /// The block for a report's `needs`: the capabilities it names that the
    /// settings keep from the session, by key, in its order. Other keys are
    /// ignored, so naming what the session has, or what only its parent or
    /// workspace can give, blocks nothing.
    pub(super) fn needs(&self, keys: &[String]) -> Option<BlockReason> {
        let mut needed = Vec::new();
        for key in keys {
            if let Some(capability) = capability(key)
                && self.restricts(capability)
                && !needed.contains(&capability)
            {
                needed.push(capability);
            }
        }
        (!needed.is_empty()).then(|| self.block(&needed))
    }

    /// The block for file changes that only a shell command can verify,
    /// while the settings keep the shell from the session.
    pub(super) fn unverified(&self) -> Option<BlockReason> {
        self.restricts(AgentCapability::Shell)
            .then(|| self.block(&[AgentCapability::Shell]))
    }

    /// The directive for an attempt that would be charged as one without
    /// progress, while the settings held it back: a block on the first
    /// capability a call was refused by the settings that they still keep
    /// from the session, or, when the charge would exhaust the item, on the
    /// file and shell access they keep from it. Otherwise `directive` as it
    /// is, so a refusal no grant could lift is charged.
    pub(super) fn instead_of_charge(
        &self,
        goal: &Goal,
        lease: RunLease,
        progress: &ProgressSnapshot,
        directive: AttemptDirective,
        refused: &[AgentCapability],
        now: TimestampMs,
    ) -> StoreResult<AttemptDirective> {
        let Some(charge) = goal
            .unchanged_charge(lease, progress, &directive, now)
            .map_err(goal_error)?
        else {
            return Ok(directive);
        };
        let refused: Vec<_> = refused
            .iter()
            .copied()
            .filter(|capability| self.restricts(*capability))
            .collect();
        if !refused.is_empty() {
            return Ok(AttemptDirective::ObserveBlocked(self.block(&refused)));
        }
        let stalled = self.stalled();
        if charge.exhausted() && !stalled.is_empty() {
            return Ok(AttemptDirective::ObserveBlocked(self.no_progress(&stalled)));
        }
        Ok(directive)
    }

    /// Whether a check of work blocked on `permission`, one capability key
    /// or several joined by commas, readies it: when the session may use one
    /// of them now, or when no settings change could give it any.
    pub(super) fn releases(&self, permission: &str) -> bool {
        let capabilities: Vec<_> = permission.split(',').filter_map(capability).collect();
        capabilities.is_empty()
            || capabilities
                .iter()
                .any(|capability| self.allows(*capability))
            || capabilities
                .iter()
                .all(|capability| self.excluded(*capability))
    }
}

/// The capability whose key is `key`.
pub(super) fn capability(key: &str) -> Option<AgentCapability> {
    [
        AgentCapability::FileRead,
        AgentCapability::FileWrite,
        AgentCapability::Shell,
        AgentCapability::Browser,
        AgentCapability::Spawn,
        AgentCapability::FullAccess,
    ]
    .into_iter()
    .find(|capability| capability.key() == key)
}

/// The most `session` may have: full access for a root chat, or a child's
/// stored cap within its research workspace.
fn session_cap(tx: &GoalTransaction<'_>, session: SessionId) -> StoreResult<AgentPermissions> {
    Ok(cap(tx.coordinated_child(session)?))
}

/// The most a session may have, given its record as a coordinated `child`.
fn cap(child: Option<AgentRecord>) -> AgentPermissions {
    child.map_or(AgentPermissions::FULL, |child| {
        if child.workspace == AgentWorkspace::Research {
            child.permissions.intersect(AgentPermissions::RESEARCH)
        } else {
            child.permissions
        }
    })
}

/// Readies `record`'s work blocked on a permission that `settings` let its
/// session use, or that no settings change could give it, and returns
/// whether some still waits for one. Without `settings`, which could not be
/// read, nothing is readied. A paused goal stays as it is, even after a
/// grant, so it neither waits nor is readied.
pub(super) fn wake_permission_goal(
    store: &mut Store,
    blobs: &BlobStore,
    record: &GoalRecord,
    settings: Option<GoalSettings>,
) -> StoreResult<bool> {
    if record.checkpoint.status.is_terminal() || record.checkpoint.status == GoalStatusKind::Paused
    {
        return Ok(false);
    }
    let mut goal = read_goal(blobs, record)?;
    let blocked: Vec<_> = goal
        .work()
        .values()
        .filter_map(|item| match &item.availability {
            WorkAvailability::Blocked {
                reason: BlockReason::Permission { permission, .. },
            } => Some((item.id, item.progress.clone(), permission.clone())),
            _ => None,
        })
        .collect();
    let Some(settings) = settings.filter(|_| !blocked.is_empty()) else {
        return Ok(!blocked.is_empty());
    };
    if wait_for_chat(store, record)? {
        // Keep the watch armed. Finishing the chat also checks grants,
        // even when the settings have not changed again.
        return Ok(true);
    }
    let child = match store.get_agent(record.session_id) {
        Ok(agent) => Some(agent),
        Err(StoreError::NotFound { .. }) => None,
        Err(error) => return Err(error),
    };
    let view = PermissionView::new(cap(child), settings.permissions, settings.browser);
    let (ready, waiting): (Vec<_>, Vec<_>) = blocked
        .into_iter()
        .partition(|(_, _, permission)| view.releases(permission));
    if !ready.is_empty() {
        let now = crate::now_ms();
        store.execute_goal_operation(
            blobs,
            CommandId::new(),
            &(record.id, record.revision, "permission_wake"),
            now,
            |tx| {
                let mut record = record.clone();
                for (item, progress, _) in ready {
                    record = mutate(
                        tx,
                        blobs,
                        &record,
                        &mut goal,
                        Authority::Controller,
                        GoalCommand::Observe {
                            item,
                            progress,
                            availability: WorkAvailability::Ready,
                        },
                        now,
                    )?;
                }
                Ok(())
            },
        )?;
    }
    Ok(!waiting.is_empty())
}

/// `capabilities` as a sentence names them, with the verb and pronoun that
/// agree with it.
fn named(capabilities: &[AgentCapability]) -> (String, &'static str, &'static str) {
    let labels: Vec<_> = capabilities.iter().map(|need| need.label()).collect();
    let (verb, pronoun) = match capabilities {
        [AgentCapability::FileRead] => ("is", "it"),
        _ => ("are", "them"),
    };
    let text = match labels.as_slice() {
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => unreachable!("a block names at least one capability"),
    };
    (text, verb, pronoun)
}

/// What a block's `next_action` says the work needs, for the goal row:
/// its first sentence, as in `needs shell commands`.
pub(super) fn label(next_action: &str) -> String {
    let sentence = next_action
        .split_once(". ")
        .map_or(next_action, |(first, _)| first);
    let sentence = sentence.trim_end_matches('.');
    let mut characters = sentence.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_lowercase().chain(characters).collect()
    })
}

/// The settings ceiling a goal attempt's checks last read, so its
/// settlement knows what the settings kept from the model's last request
/// even after the user changed them.
#[derive(Default)]
pub(crate) struct LastCeiling(std::sync::Mutex<Option<AgentPermissions>>);

impl LastCeiling {
    /// Remembers what a check read. Settings that cannot be read decide
    /// nothing, so they leave the last that could.
    pub(crate) fn record(&self, ceiling: &quip_agent::executor::Ceiling) {
        use quip_agent::executor::Ceiling;
        if let Ceiling::Ready(permissions) | Ceiling::Limited { permissions, .. } = ceiling {
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(*permissions);
        }
    }

    /// The ceiling the last check read, if any read one.
    pub(crate) fn get(&self) -> Option<AgentPermissions> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The settings a settlement reads: those now within those the attempt's
/// last check read, so a capability turned on after the model's last request
/// still counts as off for that request. Each switch stays as both set it,
/// even the shell with file writes off, so a block names the switch that is
/// off.
pub(crate) fn settled_settings(
    now: Option<AgentPermissions>,
    last: Option<AgentPermissions>,
) -> AgentPermissions {
    [now, last]
        .into_iter()
        .flatten()
        .fold(AgentPermissions::FULL, |both, settings| AgentPermissions {
            files: both.files.min(settings.files),
            shell: both.shell && settings.shell,
            browser: both.browser && settings.browser,
            spawn: both.spawn && settings.spawn,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::AgentFileAccess;

    const NO_SHELL: AgentPermissions = AgentPermissions {
        shell: false,
        ..AgentPermissions::FULL
    };

    #[test]
    fn only_what_the_settings_keep_from_the_session_counts() {
        let root = PermissionView::new(AgentPermissions::FULL, AgentPermissions::RESEARCH, true);
        assert_eq!(
            root.restricted(),
            [AgentCapability::Shell, AgentCapability::FileWrite]
        );
        assert!(root.restricts(AgentCapability::FullAccess));
        assert!(!root.restricts(AgentCapability::FileRead));
        // A child whose parent kept the shell from it: only writes count.
        let child = PermissionView::new(NO_SHELL, AgentPermissions::RESEARCH, true);
        assert_eq!(child.restricted(), [AgentCapability::FileWrite]);
        assert!(!child.restricts(AgentCapability::FullAccess));
        // A research child: nothing the settings take counts.
        let research =
            PermissionView::new(AgentPermissions::RESEARCH, AgentPermissions::RESEARCH, true);
        assert!(research.restricted().is_empty());
        // A daemon without the browser.
        let no_browser = AgentPermissions {
            browser: false,
            ..AgentPermissions::FULL
        };
        assert!(
            PermissionView::new(AgentPermissions::FULL, no_browser, false)
                .restricted()
                .is_empty()
        );
    }

    /// An attempt that would exhaust its item blocks only on file and shell
    /// access, not on browser tools or sub-agents turned off by choice.
    #[test]
    fn exhaustion_blocks_only_on_file_and_shell_access() {
        assert_eq!(
            PermissionView::new(AgentPermissions::FULL, AgentPermissions::RESEARCH, true).stalled(),
            [AgentCapability::Shell, AgentCapability::FileWrite]
        );
        let by_choice = AgentPermissions {
            browser: false,
            spawn: false,
            ..AgentPermissions::FULL
        };
        let view = PermissionView::new(AgentPermissions::FULL, by_choice, true);
        assert_eq!(
            view.restricted(),
            [AgentCapability::Browser, AgentCapability::Spawn]
        );
        assert!(view.stalled().is_empty());
    }

    #[test]
    fn needs_name_only_what_the_settings_keep_and_wait_for_the_first() {
        let view = PermissionView::new(AgentPermissions::FULL, AgentPermissions::RESEARCH, true);
        let keys = |keys: &[&str]| keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            view.needs(&keys(&["read", "browser", "file_read", "network"])),
            None
        );
        assert_eq!(
            view.needs(&keys(&["browser", "shell", "file_write", "shell"])),
            Some(BlockReason::Permission {
                permission: "shell".into(),
                next_action:
                    "Needs shell commands and file writes. Turn them on with /permissions \
                              or in /settings, under Agent permissions and coordination, and the \
                              goal resumes by itself."
                        .into(),
            })
        );
        let files_off = AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            ..AgentPermissions::FULL
        };
        assert_eq!(
            PermissionView::new(AgentPermissions::FULL, files_off, true)
                .needs(&keys(&["file_read"])),
            Some(BlockReason::Permission {
                permission: "file_read".into(),
                next_action: "Needs reading files. Turn it on with /permissions or in /settings, \
                              under Agent permissions and coordination, and the goal resumes by \
                              itself."
                    .into(),
            })
        );
        assert_eq!(
            view.no_progress(&[AgentCapability::Shell, AgentCapability::FileWrite]),
            BlockReason::Permission {
                permission: "shell,file_write".into(),
                next_action: "No progress while shell commands and file writes are off. Turn them \
                              on with /permissions or in /settings, under Agent permissions and \
                              coordination, and the goal resumes by itself, or use /goal resume to \
                              retry as is."
                    .into(),
            }
        );
    }

    #[test]
    fn work_is_readied_once_any_key_is_allowed_or_none_can_be() {
        let research =
            PermissionView::new(AgentPermissions::FULL, AgentPermissions::RESEARCH, true);
        assert!(!research.releases("shell"));
        assert!(!research.releases("shell,file_write"));
        assert!(research.releases("file_read"));
        let no_shell = PermissionView::new(AgentPermissions::FULL, NO_SHELL, true);
        assert!(no_shell.releases("shell,file_write"));
        assert!(!no_shell.releases("shell"));
        // An old record blocked on what the cap excludes.
        let child = PermissionView::new(NO_SHELL, NO_SHELL, true);
        assert!(child.releases("shell"));
        assert!(
            !PermissionView::new(NO_SHELL, AgentPermissions::RESEARCH, true)
                .releases("shell,file_write")
        );
        assert!(research.releases("unknown"));
    }

    /// With the shell switch on and file writes off, shell commands wait for
    /// file writes, and a block says so rather than asking for a switch that
    /// is already on.
    #[test]
    fn a_block_names_the_switches_that_are_off() {
        let read_only = AgentPermissions {
            files: AgentFileAccess::Read,
            ..AgentPermissions::FULL
        };
        let view = PermissionView::new(AgentPermissions::FULL, read_only, true);
        let shell = "Needs file writes for shell commands. Turn them on with /permissions or in \
                     /settings, under Agent permissions and coordination, and the goal resumes by \
                     itself.";
        let needs_shell = Some(BlockReason::Permission {
            permission: "shell".into(),
            next_action: shell.into(),
        });
        assert_eq!(view.needs(&["shell".into()]), needs_shell);
        assert_eq!(view.unverified(), needs_shell);
        assert_eq!(
            view.no_progress(&view.restricted()),
            BlockReason::Permission {
                permission: "shell,file_write".into(),
                next_action: "No progress while file writes are off. Turn them on with \
                              /permissions or in /settings, under Agent permissions and \
                              coordination, and the goal resumes by itself, or use /goal resume to \
                              retry as is."
                    .into(),
            }
        );
        let BlockReason::Permission { next_action, .. } = view.block(&[AgentCapability::Shell])
        else {
            unreachable!();
        };
        assert_eq!(label(&next_action), "needs file writes for shell commands");
        // MCP and extension tools need every permission.
        let off = AgentPermissions {
            shell: false,
            spawn: false,
            ..AgentPermissions::FULL
        };
        assert_eq!(
            PermissionView::new(AgentPermissions::FULL, off, true).needs(&["full_access".into()]),
            Some(BlockReason::Permission {
                permission: "full_access".into(),
                next_action: "Needs shell commands and sub-agents for MCP and extension tools. \
                              Turn them on with /permissions or in /settings, under Agent \
                              permissions and coordination, and the goal resumes by itself."
                    .into(),
            })
        );
    }

    #[test]
    fn the_goal_row_shows_what_the_work_needs() {
        let view = PermissionView::new(AgentPermissions::FULL, NO_SHELL, true);
        let (Some(BlockReason::Permission { next_action, .. }), no_progress) = (
            view.unverified(),
            view.no_progress(&[AgentCapability::Shell]),
        ) else {
            panic!("expected permission blocks");
        };
        assert_eq!(label(&next_action), "needs shell commands");
        let BlockReason::Permission { next_action, .. } = no_progress else {
            unreachable!();
        };
        assert_eq!(
            label(&next_action),
            "no progress while shell commands are off"
        );
    }

    #[test]
    fn a_settlement_reads_the_narrower_of_now_and_the_last_check() {
        assert_eq!(settled_settings(None, None), AgentPermissions::FULL);
        assert_eq!(
            settled_settings(Some(AgentPermissions::FULL), Some(NO_SHELL)),
            NO_SHELL
        );
        assert_eq!(
            settled_settings(Some(AgentPermissions::RESEARCH), None),
            AgentPermissions::RESEARCH
        );
        // The shell switch stays on with file writes off.
        let read_only = AgentPermissions {
            files: AgentFileAccess::Read,
            ..AgentPermissions::FULL
        };
        assert_eq!(
            settled_settings(Some(AgentPermissions::FULL), Some(read_only)),
            read_only
        );
    }
}
