//! `/permissions` and `quip settings permissions` write `[agents.permissions]`
//! on its own. They are how the user gives access back, also while the file
//! holds something a whole-file save refuses, such as a key a newer Quip
//! added or a typo in another table. So this writer edits that table and the
//! revision in place and keeps the rest of the file as it is, comments and
//! keys it does not know included.

use super::super::{
    MAX_SETTINGS_BYTES, SETTINGS_SCHEMA_VERSION, Settings, SettingsError, SettingsStore,
    store::{SETTINGS_FILE, SETTINGS_LOCK, require_writable},
};
use quip_types::{AgentFileAccess, AgentPermissions, AgentSettings};
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

/// How many times a write that raced a hand edit is tried again.
const RETRIES: usize = 3;

/// What [`SettingsStore::set_agent_permissions`] found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentPermissionsWrite {
    /// What `[agents.permissions]` allowed before: the defaults, full
    /// access, when there was no such table or no file, or `None` when the
    /// table could not be read.
    pub previous: Option<AgentPermissions>,
    /// Whether the file changed. It does not when it already held the
    /// permissions.
    pub changed: bool,
    /// What stops this build reading the file whole, by key, such as
    /// `misspelled is unknown`, as the daemon names it. Until that is fixed,
    /// a daemon lets the file allow no more than the last file it read
    /// whole, which a writer cannot see: a widening may wait.
    pub unread: Option<String>,
    /// What keeps a daemon from reading the agent settings at all, such as
    /// `agents.max_depth is invalid`. Until that is fixed, agent work waits
    /// and no permission applies.
    pub held: Option<String>,
}

/// Why [`SettingsStore::set_agent_permissions`] wrote nothing. The messages
/// are for the user and name no value from the file.
#[derive(Debug, thiserror::Error)]
pub enum AgentPermissionsError {
    #[error("settings.toml has a syntax error; fix it first (quip doctor shows where).")]
    Syntax,
    #[error("settings.toml was written by another Quip version; use that version to change it.")]
    OtherVersion,
    #[error(
        "settings.toml has agents or agents.permissions in a form Quip cannot edit; fix it first (quip doctor shows where)."
    )]
    Unexpected,
    #[error("Shell commands need file writes.")]
    ShellWithoutWrites,
    #[error("settings.toml kept changing while Quip wrote it; try again.")]
    Changing,
    #[error(transparent)]
    Settings(#[from] SettingsError),
}

impl SettingsStore {
    /// Sets `[agents.permissions]` to `permissions`, editing that table and
    /// the revision in place, and nothing else. The rest of the file is not
    /// read as settings, so this works while a whole-file save fails, for
    /// example on a key this build does not know. Refuses a file that is not
    /// TOML, or that another Quip version wrote. With no file it writes the
    /// defaults with these permissions, unless they are the defaults. A hand
    /// edit that lands between the read and the write is read again, and the
    /// write tried again up to three times.
    pub fn set_agent_permissions(
        &self,
        permissions: AgentPermissions,
    ) -> Result<AgentPermissionsWrite, AgentPermissionsError> {
        self.write_agent_permissions(permissions, || {})
    }

    /// Why [`SettingsStore::set_agent_permissions`] would refuse the file as
    /// it is now, or `None` when it would write a preset. Reads without the
    /// lock, for a message that says whether setting a preset still works.
    pub fn agent_permissions_refusal(&self) -> Option<AgentPermissionsError> {
        let directory = match self.directory(false) {
            Ok(directory) => directory,
            Err(SettingsError::Missing) => return None,
            Err(error) => return Some(error.into()),
        };
        match directory.read(SETTINGS_FILE, MAX_SETTINGS_BYTES) {
            // Two presets, so one of them edits the table whatever it holds.
            Ok(Some(bytes)) => [AgentPermissions::FULL, AgentPermissions::RESEARCH]
                .into_iter()
                .find_map(|permissions| edit(&bytes, permissions).err()),
            Ok(None) => None,
            Err(error) => Some(error.into()),
        }
    }

    /// [`SettingsStore::set_agent_permissions`], calling `racing` just before
    /// each attempt checks that the file is still as it read it.
    fn write_agent_permissions(
        &self,
        permissions: AgentPermissions,
        mut racing: impl FnMut(),
    ) -> Result<AgentPermissionsWrite, AgentPermissionsError> {
        if permissions.shell && permissions.files != AgentFileAccess::ReadWrite {
            return Err(AgentPermissionsError::ShellWithoutWrites);
        }
        let defaults = AgentSettings::default().permissions;
        // The file is classified as a daemon reads it before each check.
        let written = |previous, changed, text: Option<&[u8]>| {
            let (unread, held) = match text.map(super::parse_agents) {
                Some(super::Parsed::Tables { unread, .. }) => (unread, None),
                Some(super::Parsed::Unreadable(keys)) => (None, Some(keys)),
                // The writer refuses another version's file before this.
                Some(super::Parsed::Newer(_)) => (None, Some("saved by a newer Quip".into())),
                None => (None, None),
            };
            AgentPermissionsWrite {
                previous,
                changed,
                unread,
                held,
            }
        };
        let directory = match self.directory(false) {
            Ok(directory) => directory,
            Err(SettingsError::Missing) if permissions == defaults => {
                return Ok(written(Some(defaults), false, None));
            }
            Err(SettingsError::Missing) => self.directory(true)?,
            Err(error) => return Err(error.into()),
        };
        let _lock = directory.lock(SETTINGS_LOCK)?;
        for attempt in 0..=RETRIES {
            let read = directory.read(SETTINGS_FILE, MAX_SETTINGS_BYTES)?;
            let (document, previous) = match &read {
                Some(bytes) => edit(bytes, permissions)?,
                None if permissions == defaults => (None, Some(defaults)),
                None => {
                    let mut settings = Settings::default();
                    settings.agents.permissions = permissions;
                    (Some(settings.to_toml()?), Some(defaults))
                }
            };
            let Some(document) = document else {
                return Ok(written(previous, false, read.as_deref()));
            };
            require_writable(&directory)?;
            // An editor that ignores the lock can save between the read and
            // the rename; its save is kept and this one tried again on it.
            let saved = directory.write(SETTINGS_FILE, document.as_bytes(), || {
                racing();
                if directory.read(SETTINGS_FILE, MAX_SETTINGS_BYTES)? != read {
                    return Err(SettingsError::Conflict);
                }
                Ok(())
            });
            match saved {
                Ok(()) => return Ok(written(previous, true, Some(document.as_bytes()))),
                Err(SettingsError::Conflict) if attempt < RETRIES => {}
                Err(SettingsError::Conflict) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Err(AgentPermissionsError::Changing)
    }
}

/// `bytes` with `[agents.permissions]` set to `permissions` and the revision
/// advanced, or `None` when the table already allows exactly that; and what
/// the table allowed before.
fn edit(
    bytes: &[u8],
    permissions: AgentPermissions,
) -> Result<(Option<String>, Option<AgentPermissions>), AgentPermissionsError> {
    let text = std::str::from_utf8(bytes).map_err(|_| AgentPermissionsError::Syntax)?;
    let mut document: DocumentMut = text.parse().map_err(|_| AgentPermissionsError::Syntax)?;
    if document.get("schema_version").and_then(Item::as_integer)
        != Some(i64::from(SETTINGS_SCHEMA_VERSION))
    {
        return Err(AgentPermissionsError::OtherVersion);
    }
    let previous = current(&document)?;
    if previous == Some(permissions) {
        return Ok((None, previous));
    }
    let table = permissions_table(&mut document)?;
    let files = match permissions.files {
        AgentFileAccess::None => "none",
        AgentFileAccess::Read => "read",
        AgentFileAccess::ReadWrite => "read_write",
    };
    set(table, "files", Value::from(files))?;
    set(table, "shell", Value::from(permissions.shell))?;
    set(table, "browser", Value::from(permissions.browser))?;
    set(table, "spawn", Value::from(permissions.spawn))?;
    if let Some(revision) = document.get_mut("revision")
        && let Some(next) = revision
            .as_integer()
            .filter(|revision| *revision >= 0)
            .and_then(|revision| revision.checked_add(1))
        && let Item::Value(value) = revision
    {
        replace(value, Value::from(next));
    }
    // Only this table is checked: it must now read as what was asked.
    if current(&document)? != Some(permissions) {
        return Err(AgentPermissionsError::Unexpected);
    }
    Ok((Some(document.to_string()), previous))
}

/// What `[agents.permissions]` allows: the defaults without the table, or
/// `None` when one of its four keys is missing or not what it should be.
/// Keys it does not know are left to the reader that runs before each use.
fn current(document: &DocumentMut) -> Result<Option<AgentPermissions>, AgentPermissionsError> {
    let defaults = AgentSettings::default().permissions;
    let Some(agents) = document.get("agents") else {
        return Ok(Some(defaults));
    };
    let agents = agents
        .as_table_like()
        .ok_or(AgentPermissionsError::Unexpected)?;
    let Some(table) = agents.get("permissions") else {
        return Ok(Some(defaults));
    };
    let table = table
        .as_table_like()
        .ok_or(AgentPermissionsError::Unexpected)?;
    let flag = |key| table.get(key).and_then(Item::as_bool);
    let files = match table.get("files").and_then(Item::as_str) {
        Some("none") => AgentFileAccess::None,
        Some("read") => AgentFileAccess::Read,
        Some("read_write") => AgentFileAccess::ReadWrite,
        _ => return Ok(None),
    };
    let (Some(shell), Some(browser), Some(spawn)) = (flag("shell"), flag("browser"), flag("spawn"))
    else {
        return Ok(None);
    };
    if shell && files != AgentFileAccess::ReadWrite {
        return Ok(None);
    }
    Ok(Some(AgentPermissions {
        files,
        shell,
        browser,
        spawn,
    }))
}

/// `[agents.permissions]`, added when it is missing, as a dotted or inline
/// table when `[agents]` is one.
fn permissions_table(
    document: &mut DocumentMut,
) -> Result<&mut dyn TableLike, AgentPermissionsError> {
    let root = document.as_table_mut();
    if !root.contains_key("agents") {
        let mut agents = Table::new();
        agents.set_implicit(true);
        root.insert("agents", Item::Table(agents));
    }
    let agents = root
        .get_mut("agents")
        .and_then(Item::as_table_like_mut)
        .ok_or(AgentPermissionsError::Unexpected)?;
    if !agents.contains_key("permissions") {
        let mut table = Table::new();
        table.set_dotted(agents.is_dotted());
        agents.insert("permissions", Item::Table(table));
    }
    agents
        .get_mut("permissions")
        .and_then(Item::as_table_like_mut)
        .ok_or(AgentPermissionsError::Unexpected)
}

/// Sets `key` in `table` to `value`, keeping the spacing and comments of the
/// value it replaces.
fn set(table: &mut dyn TableLike, key: &str, value: Value) -> Result<(), AgentPermissionsError> {
    match table.get_mut(key) {
        Some(Item::Value(existing)) => replace(existing, value),
        Some(_) => return Err(AgentPermissionsError::Unexpected),
        None => {
            table.insert(key, Item::Value(value));
        }
    }
    Ok(())
}

fn replace(existing: &mut Value, mut value: Value) {
    *value.decor_mut() = existing.decor().clone();
    *existing = value;
}

#[cfg(test)]
mod tests;
