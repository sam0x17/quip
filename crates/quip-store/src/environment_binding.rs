//! A chat's environment binding: which private snapshot its tools run with,
//! that snapshot's revision and source, and the directory that execution uses
//! when the stored one is missing.
//!
//! A refresh replaces the snapshot and can move the stored directory. A
//! directory override keeps the stored directory as the chat's identity, as
//! Pi's "Continue in" does, so clients can ask again on the next attach. Both
//! can carry agent descendants along: those that still share the previous
//! snapshot are rebound, and those that work in the chat's own directory
//! (research and shared workspaces) move with it. Worktree children keep
//! their own directory. The runtime applies a change from the next execution
//! epoch; a running turn keeps what it loaded.
//!
//! Only IDs, paths and counters are stored here. Snapshot values never reach
//! the journal.

use crate::*;
use std::{collections::BTreeMap, path::Path};

/// How many chats name one environment snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnvironmentReferences {
    pub sessions: u32,
    pub archived_sessions: u32,
}

impl Store {
    /// Every snapshot that a chat names, deleted and agent chats included,
    /// with how many chats name it. Runs, tools and goals hold no snapshot ID
    /// and resolve through their chat, so a snapshot missing here is
    /// referenced by nothing the journal keeps. Read-only: it never takes a
    /// schema step and uses the binding step's index once it exists.
    pub fn environment_references(&self) -> Result<BTreeMap<EnvironmentId, EnvironmentReferences>> {
        let mut statement = self.connection.prepare(
            "SELECT json_extract(record, '$.environment'), archived FROM sessions
             WHERE json_extract(record, '$.environment') IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?;
        let mut references = BTreeMap::<_, EnvironmentReferences>::new();
        for row in rows {
            let (id, archived) = row?;
            let id = id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid environment ID".into()))?;
            let counts = references.entry(id).or_default();
            if archived {
                counts.archived_sessions = counts.archived_sessions.saturating_add(1);
            } else {
                counts.sessions = counts.sessions.saturating_add(1);
            }
        }
        Ok(references)
    }
}

/// A chat whose stored directory or directory override lies in a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryUse {
    pub session_id: SessionId,
    pub archived: bool,
    /// A live run, or an agent that is not complete, failed or cancelled.
    pub active: bool,
}

/// The chats whose stored cwd or directory override is `directory` or lies
/// under it, such as agent worktrees under a state directory. Opens the
/// journal read-only and takes no schema step; a missing or empty journal
/// has none. Deleted chats are included and never count as active.
pub fn sessions_under(database: &Path, directory: &Path) -> Result<Vec<DirectoryUse>> {
    match fs::symlink_metadata(database) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(StoreError::Invalid(
                "database must be a regular file".into(),
            ));
        }
        Ok(metadata) if metadata.len() == 0 => return Ok(Vec::new()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let c = schema::read_only(database)?;
    let version = schema::validate(&c, schema::SCHEMA_VERSION)?;
    directory_uses(&c, version, directory)
}

/// What [`Store::rewrite_cwd_prefix`] moved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectoryRewrite {
    /// The chats whose stored directory or override moved, deleted ones
    /// included, in ID order.
    pub sessions: Vec<SessionId>,
    /// The new directories of the agent worktrees that moved, in agent ID
    /// order.
    pub worktrees: Vec<String>,
}

impl Store {
    /// Move every chat whose stored directory or directory override is `old`
    /// or lies under it to the same place under `new`, with the agent
    /// worktree assignments there, in one transaction. Each moved chat gets a
    /// `SessionDirectoryChanged` event and each moved agent an `AgentChanged`
    /// event in its parent.
    ///
    /// This is for an offline rebind of a moved state directory, whose
    /// caller holds the state lock. It refuses while any of those chats has a
    /// live run or an unfinished agent. A journal with something to move is
    /// backed up first, and takes the environment-binding step if it has not
    /// yet, because older builds cannot read the events. With nothing under
    /// `old` it writes nothing.
    pub fn rewrite_cwd_prefix(
        &mut self,
        old: &Path,
        new: &Path,
        now: TimestampMs,
    ) -> Result<DirectoryRewrite> {
        if !old.is_absolute() || !new.is_absolute() || new.to_str().is_none() {
            return Err(StoreError::Invalid(
                "a directory move needs absolute paths and a UTF-8 destination".into(),
            ));
        }
        if old == new {
            return Ok(DirectoryRewrite::default());
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = schema::validate(&tx, schema::SCHEMA_VERSION)?;
        let uses = directory_uses(&tx, version, old)?;
        let agents = worktree_agents(&tx, version, old)?;
        if uses.is_empty() && agents.is_empty() {
            return Ok(DirectoryRewrite::default());
        }
        if let Some(chat) = uses.iter().find(|chat| chat.active) {
            return Err(StoreError::Conflict(format!(
                "chat {} under {} is still running; finish or cancel it first",
                chat.session_id,
                old.display()
            )));
        }
        if let Some(agent) = agents.iter().find(|agent| !agent.state.is_terminal()) {
            return Err(StoreError::Conflict(format!(
                "agent {} works in a worktree under {} and has not finished; finish or cancel it \
                 first",
                agent.id,
                old.display()
            )));
        }
        schema::back_up_for_directory_move(&tx, self.path.as_deref())?;
        let mut rewrite = DirectoryRewrite::default();
        for chat in uses {
            let mut chat = session(&tx, chat.session_id)?;
            if let Some(cwd) = moved(&chat.cwd, old, new)? {
                chat.cwd = cwd;
            }
            if let Some(binding) = &mut chat.binding {
                if let Some(cwd) = binding.cwd_override.as_deref()
                    && let Some(moved) = moved(cwd, old, new)?
                {
                    binding.cwd_override = Some(moved);
                }
                if binding.cwd_override.as_deref() == Some(chat.cwd.as_str()) {
                    binding.cwd_override = None;
                }
            }
            touch(&mut chat, now)?;
            put_session(&tx, &chat)?;
            emit(&tx, chat.id, directory_changed(&chat), now)?;
            rewrite.sessions.push(chat.id);
        }
        for mut agent in agents {
            if let AgentWorkspace::Worktree { directory, .. } = &mut agent.workspace
                && let Some(moved) = moved(directory, old, new)?
            {
                directory.clone_from(&moved);
                agents::put_agent(&tx, &mut agent, now)?;
                rewrite.worktrees.push(moved);
            }
        }
        tx.commit()?;
        Ok(rewrite)
    }
}

/// `path` with its `old` prefix replaced by `new`, if it lies under `old`.
fn moved(path: &str, old: &Path, new: &Path) -> Result<Option<String>> {
    let Ok(rest) = Path::new(path).strip_prefix(old) else {
        return Ok(None);
    };
    // Joining an empty path would add a trailing separator.
    let moved = if rest.as_os_str().is_empty() {
        new.to_path_buf()
    } else {
        new.join(rest)
    };
    let moved = moved
        .into_os_string()
        .into_string()
        .map_err(|_| StoreError::Invalid("a moved directory must be UTF-8".into()))?;
    commands::check_cwd(&moved)?;
    Ok(Some(moved))
}

/// Agents whose worktree lies in `directory`, in ID order.
fn worktree_agents(c: &Connection, version: u32, directory: &Path) -> Result<Vec<AgentRecord>> {
    if version < schema::AGENT_SCHEMA_VERSION {
        return Ok(Vec::new());
    }
    let agents: Vec<AgentRecord> = records(
        c,
        "SELECT record FROM agents
         WHERE json_extract(record, '$.workspace.kind') = 'worktree' ORDER BY id",
        [],
    )?;
    Ok(agents
        .into_iter()
        .filter(|agent| {
            matches!(&agent.workspace, AgentWorkspace::Worktree { directory: path, .. }
                if Path::new(path).starts_with(directory))
        })
        .collect())
}

/// The chats whose stored cwd or override is `directory` or lies under it.
fn directory_uses(c: &Connection, version: u32, directory: &Path) -> Result<Vec<DirectoryUse>> {
    let agent_active = if version >= schema::AGENT_SCHEMA_VERSION {
        "EXISTS(SELECT 1 FROM agents a WHERE a.id = s.id
                AND a.state NOT IN ('complete', 'failed', 'cancelled'))"
    } else {
        "0"
    };
    let mut statement = c.prepare(&format!(
        "SELECT s.id, s.archived, json_extract(s.record, '$.cwd'),
                json_extract(s.record, '$.binding.cwd_override'),
                EXISTS(SELECT 1 FROM runs r WHERE r.session_id = s.id
                       AND r.state NOT IN ('completed', 'cancelled'))
                OR {agent_active}
         FROM sessions s ORDER BY s.id"
    ))?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, bool>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, bool>(4)?,
        ))
    })?;
    let mut uses = Vec::new();
    for row in rows {
        let (id, archived, cwd, cwd_override, active) = row?;
        // Component-wise, so `/state-old` is not under `/state`.
        if ![cwd, cwd_override]
            .iter()
            .flatten()
            .any(|path| Path::new(path).starts_with(directory))
        {
            continue;
        }
        uses.push(DirectoryUse {
            session_id: id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid session ID".into()))?,
            archived,
            active: active && !archived,
        });
    }
    Ok(uses)
}

pub(super) struct Refresh<'a> {
    pub session_id: SessionId,
    pub expected_revision: Revision,
    pub environment: EnvironmentId,
    pub cwd: Option<&'a str>,
    pub descendants: bool,
}

pub(super) fn refresh(
    c: &Connection,
    steps: schema::Steps<'_>,
    request: Refresh<'_>,
    now: TimestampMs,
) -> Result<CommandResult> {
    let Refresh {
        session_id,
        expected_revision,
        environment,
        cwd,
        descendants,
    } = request;
    let chat = changeable(c, session_id, "refreshing its environment")?;
    commands::revision(chat.metadata_revision, expected_revision)?;
    if let Some(cwd) = cwd {
        commands::check_cwd(cwd)?;
    }
    steps.environment_binding()?;
    let (chat, changed) = replace_snapshot(c, chat, environment, cwd, descendants, now)?;
    bound(c, chat, changed)
}

/// Bind `chat` to `environment`, optionally in a new stored directory, with
/// the next revision, and carry its agent descendants along when asked. Returns
/// the chat and the descendants that changed. The caller has checked the change
/// and the journal holds bindings.
pub(super) fn replace_snapshot(
    c: &Connection,
    mut chat: Session,
    environment: EnvironmentId,
    cwd: Option<&str>,
    descendants: bool,
    now: TimestampMs,
) -> Result<(Session, Vec<SessionId>)> {
    let previous_environment = chat.environment;
    let previous_cwd = chat.cwd.clone();
    // An imported chat that was never bound cannot have run, so its first
    // binding needs no idle check.
    let source = if previous_environment.is_none() && pi_import::is_imported_session(c, chat.id)? {
        EnvironmentSource::Imported
    } else {
        EnvironmentSource::Refreshed
    };
    let current = current_binding(&chat);
    let binding = SessionBinding {
        environment_revision: increment(current.environment_revision)?,
        environment_bound_at: now,
        environment_source: source,
        cwd_override: if cwd.is_some() {
            None
        } else {
            current.cwd_override
        },
    };
    chat.environment = Some(environment);
    if let Some(cwd) = cwd {
        cwd.clone_into(&mut chat.cwd);
    }
    chat.binding = Some(binding.clone());
    touch(&mut chat, now)?;
    put_session(c, &chat)?;
    emit(
        c,
        chat.id,
        Event::SessionEnvironmentBound {
            environment,
            cwd: chat.cwd.clone(),
            metadata_revision: chat.metadata_revision,
            binding: Some(binding),
        },
        now,
    )?;
    let mut changed = Vec::new();
    if descendants {
        for mut child in agent_descendants(c, &chat)? {
            let rebind = child.environment == previous_environment;
            let moved = cwd.is_some() && child.cwd == previous_cwd;
            if !rebind && !moved {
                continue;
            }
            if moved {
                chat.cwd.clone_into(&mut child.cwd);
                if let Some(binding) = &mut child.binding {
                    binding.cwd_override = None;
                }
            }
            if rebind {
                let current = current_binding(&child);
                child.environment = Some(environment);
                child.binding = Some(SessionBinding {
                    environment_revision: increment(current.environment_revision)?,
                    environment_bound_at: now,
                    environment_source: EnvironmentSource::Inherited { from: chat.id },
                    cwd_override: current.cwd_override,
                });
            }
            touch(&mut child, now)?;
            put_session(c, &child)?;
            let event = if rebind {
                Event::SessionEnvironmentBound {
                    environment,
                    cwd: child.cwd.clone(),
                    metadata_revision: child.metadata_revision,
                    binding: child.binding.clone(),
                }
            } else {
                directory_changed(&child)
            };
            emit(c, child.id, event, now)?;
            changed.push(child.id);
        }
    }
    Ok((chat, changed))
}

pub(super) fn set_cwd_override(
    c: &Connection,
    steps: schema::Steps<'_>,
    session_id: SessionId,
    expected_revision: Revision,
    cwd: Option<&str>,
    descendants: bool,
    now: TimestampMs,
) -> Result<CommandResult> {
    let mut chat = changeable(c, session_id, "changing its working directory")?;
    commands::revision(chat.metadata_revision, expected_revision)?;
    if let Some(cwd) = cwd {
        commands::check_cwd(cwd)?;
    }
    steps.environment_binding()?;
    let cwd_override = cwd.filter(|cwd| *cwd != chat.cwd).map(str::to_owned);
    let mut binding = current_binding(&chat);
    binding.cwd_override.clone_from(&cwd_override);
    chat.binding = Some(binding);
    touch(&mut chat, now)?;
    put_session(c, &chat)?;
    emit(c, chat.id, directory_changed(&chat), now)?;
    let mut changed = Vec::new();
    if descendants {
        for mut child in agent_descendants(c, &chat)? {
            if child.cwd != chat.cwd || current_override(&child) == cwd_override.as_deref() {
                continue;
            }
            let mut binding = current_binding(&child);
            binding.cwd_override.clone_from(&cwd_override);
            child.binding = Some(binding);
            touch(&mut child, now)?;
            put_session(c, &child)?;
            emit(c, child.id, directory_changed(&child), now)?;
            changed.push(child.id);
        }
    }
    bound(c, chat, changed)
}

/// Give a research or shared child spawned under its parent's override the
/// same override. Later changes reach the child through the stored directory
/// it shares with the parent.
pub(super) fn inherit_override(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    child: SessionId,
    parent: SessionId,
    cwd_override: &str,
    now: TimestampMs,
) -> Result<()> {
    // The parent's override was written after this step, so this changes
    // nothing; it keeps the binding from ever preceding the step.
    schema::activate_environment_binding(tx, path)?;
    let mut chat = session(tx, child)?;
    chat.binding = Some(SessionBinding {
        environment_revision: 1,
        environment_bound_at: now,
        environment_source: EnvironmentSource::Inherited { from: parent },
        cwd_override: Some(cwd_override.to_owned()),
    });
    touch(&mut chat, now)?;
    put_session(tx, &chat)?;
    emit(tx, chat.id, directory_changed(&chat), now)?;
    Ok(())
}

/// The stored binding, or the one a chat has implicitly until its first
/// refresh or override: revision 1, bound when the chat was created.
fn current_binding(chat: &Session) -> SessionBinding {
    chat.binding.clone().unwrap_or_else(|| SessionBinding {
        environment_revision: chat.environment_revision(),
        environment_bound_at: chat.created_at,
        environment_source: chat.environment_source(),
        cwd_override: None,
    })
}

fn current_override(chat: &Session) -> Option<&str> {
    chat.binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.as_deref())
}

fn changeable(c: &Connection, id: SessionId, action: &str) -> Result<Session> {
    let chat = session(c, id)?;
    if chat.archived {
        return Err(StoreError::Conflict(format!(
            "restore this chat before {action}"
        )));
    }
    Ok(chat)
}

fn touch(chat: &mut Session, now: TimestampMs) -> Result<()> {
    chat.metadata_revision = increment(chat.metadata_revision)?;
    chat.updated_at = chat.updated_at.max(now);
    Ok(())
}

fn directory_changed(chat: &Session) -> Event {
    Event::SessionDirectoryChanged {
        cwd: chat.cwd.clone(),
        cwd_override: current_override(chat).map(str::to_owned),
        metadata_revision: chat.metadata_revision,
    }
}

/// Unarchived agent chats below `chat` at any depth, in ID order.
fn agent_descendants(c: &Connection, chat: &Session) -> Result<Vec<Session>> {
    records(
        c,
        "WITH RECURSIVE tree(id) AS (
             SELECT id FROM sessions WHERE root_id = ?1 AND parent_id = ?2
             UNION ALL
             SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id WHERE s.root_id = ?1
         )
         SELECT record FROM sessions WHERE id IN (SELECT id FROM tree) AND archived = 0
         ORDER BY id",
        params![chat.root_id.to_string(), chat.id.to_string()],
    )
}

fn bound(c: &Connection, session: Session, descendants: Vec<SessionId>) -> Result<CommandResult> {
    let live_run = commands::live_run(c, session.id)?
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting));
    Ok(CommandResult::EnvironmentBound {
        session,
        descendants,
        live_run,
    })
}

#[cfg(test)]
#[path = "environment_binding_tests.rs"]
mod tests;
