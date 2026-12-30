//! The tables a running daemon reads before each use, each on its own.
//!
//! The agent permissions, the Lightpanda switch, the MCP servers, the
//! extensions and `[tools]` are read again before every model request and
//! tool call. A strict parse of the whole file would let an unrelated
//! mistake, or a table that a newer Quip added, take all of them away in the
//! middle of a turn. These readers parse only their own tables, and the
//! agent reader also skips unknown keys inside `[agents]`, such as a newer
//! Quip's `[agents.child_models]`.
//!
//! A file this build cannot read whole never widens the agent tables or
//! `[tools]`, so a misspelled `[agents.permission]`, `max_depht` or `[tool]`
//! cannot read as the defaults' full access. What the rest of such a file
//! allows is narrowed to the tables of the last file read whole, or before
//! one, the tables the daemon started with: a narrowing applies at once, and
//! a widening waits until the file is fixed. `[mcp]` and `[extensions]` that
//! cannot be read leave the last ones that did in force.
//!
//! Each [`SettingsStore`] remembers what its readers last found. While the
//! file's device, inode, size and timestamps are those it last read, and
//! its bytes were read over two seconds after it was modified, a reader
//! costs one `openat` and `fstat` and reuses the last parse of its tables,
//! as [`SettingsStore::load_cached`] does for the whole file. A file that
//! disappears keeps its last contents in force until it has been gone for a
//! second, the gap an editor leaves when it renames the original away before
//! it writes the new file; after that, no file means the defaults. The
//! directory's modification time tells how long it has been gone, so a
//! reader that looks after a long pause sees the defaults at once. A file
//! that a newer Quip saved keeps the agent tables and `[tools]` last in
//! force.

use super::{
    ExtensionsSettings, McpSettings, SETTINGS_SCHEMA_VERSION, Settings, SettingsError,
    SettingsResult, SettingsStore, decode_error, filesystem::FileKey, store::racy, unknown_setting,
};
use quip_types::{AgentFileAccess, AgentSettings, AgentWorkspaceChoice};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    num::NonZeroU16,
    ops::Range,
    sync::{Arc, PoisonError},
    time::{Duration, Instant, SystemTime},
};
use toml_edit::{Document, DocumentMut, Item, Key, TableLike};

mod permissions;
mod tools;
pub use permissions::{AgentPermissionsError, AgentPermissionsWrite};

/// How long a settings file that disappeared keeps its last contents in force.
const VANISHED_GRACE: Duration = Duration::from_secs(1);

/// How long a settings file that a read found missing has been gone at
/// least, and how long it may be gone before its last contents stop being
/// in force.
#[derive(Clone, Copy, Debug)]
struct Absence {
    at_least: Duration,
    grace: Duration,
}

impl Absence {
    /// Gone at least `at_least`, with the grace of [`VANISHED_GRACE`].
    fn at_least(at_least: Duration) -> Self {
        Self {
            at_least,
            grace: VANISHED_GRACE,
        }
    }
}

/// The unknown keys one read of `[agents]` skips before it gives up.
const MAX_SKIPPED_KEYS: usize = 64;

/// The agent settings and the Lightpanda switch, as one read found them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentTables {
    pub agents: AgentSettings,
    /// The top-level `lightpanda` switch, or `None` when it is not a boolean.
    pub lightpanda: Option<bool>,
}

impl Default for AgentTables {
    fn default() -> Self {
        Self {
            agents: AgentSettings::default(),
            lightpanda: Some(true),
        }
    }
}

impl AgentTables {
    /// These tables, allowing nothing `limit` does not: the permissions
    /// both allow, the lower fan-out and depth, the research workspace when
    /// either chose it, and side-agent hints and Lightpanda only when both
    /// enable them. A partial read cannot enable or speed up job reminders.
    /// Without a limit they allow nothing. Other settings are
    /// this read's.
    fn within(mut self, limit: Option<Self>) -> Self {
        let agents = &mut self.agents;
        match limit {
            Some(limit) => {
                let bound = limit.agents;
                // When either side pins the root limit, take the lower
                // bound even on a single slot. A partial read must never
                // widen the last complete policy as the engine changes.
                if agents.root_fan_out.is_some() || bound.root_fan_out.is_some() {
                    agents.root_fan_out = Some(agents.root_children(1).min(bound.root_children(1)));
                }
                agents.max_fan_out = agents.max_fan_out.min(bound.max_fan_out);
                agents.max_depth = agents.max_depth.min(bound.max_depth);
                agents.permissions = agents.permissions.intersect(bound.permissions);
                agents.encourage_side_agents &= bound.encourage_side_agents;
                if agents.job_reminder_minutes != 0 {
                    agents.job_reminder_minutes = match bound.job_reminder_minutes {
                        0 => 0,
                        minutes => agents.job_reminder_minutes.max(minutes),
                    };
                }
                if bound.default_workspace == AgentWorkspaceChoice::Research {
                    agents.default_workspace = AgentWorkspaceChoice::Research;
                }
                self.lightpanda =
                    Some(self.lightpanda == Some(true) && limit.lightpanda == Some(true));
            }
            None => {
                agents.max_fan_out = NonZeroU16::MIN;
                agents.root_fan_out = Some(NonZeroU16::MIN);
                agents.max_depth = NonZeroU16::MIN;
                agents.encourage_side_agents = false;
                agents.job_reminder_minutes = 0;
                let permissions = &mut agents.permissions;
                permissions.files = AgentFileAccess::None;
                permissions.shell = false;
                permissions.browser = false;
                permissions.spawn = false;
                agents.default_workspace = AgentWorkspaceChoice::Research;
                self.lightpanda = Some(false);
            }
        }
        self
    }
}

/// What [`SettingsStore::load_agents`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentsRead {
    /// These tables are in force. `newer` is the schema version of a file a
    /// newer Quip saved; the tables are then the last ones in force, until
    /// the daemon restarts with that Quip. `unread` names what in the file
    /// this build cannot read, by key, never by value: the tables are then
    /// what the rest allows within the last file read whole.
    Ready {
        tables: AgentTables,
        newer: Option<u32>,
        unread: Option<String>,
    },
    /// There is no settings file, so the defaults are in force.
    Missing,
    /// The tables cannot be read, so nothing is in force until they can.
    /// Names keys or a line number, never a value.
    Held(String),
}

/// What [`SettingsStore`]'s readers last found.
#[derive(Default)]
pub(super) struct Recent {
    /// The contents last read.
    contents: Option<Arc<[u8]>>,
    /// The file's key when `contents` were read from it, and the time
    /// before that read, while the file has not changed since.
    read_at: Option<(FileKey, SystemTime)>,
    /// When a read first found the file missing since it was last read.
    missing_since: Option<Instant>,
    /// The last parse of the agent tables and the contents it parsed.
    parsed: Option<(Arc<[u8]>, Parsed)>,
    /// The agent tables of the last file read whole, or before one, those
    /// the daemon started with: the most a file read only in part allows.
    whole: Option<AgentTables>,
    /// The agent tables last in force.
    in_force: Option<AgentTables>,
    /// The last `[mcp]` that read.
    mcp: Option<McpSettings>,
    /// The last `[extensions]` that read.
    extensions: Option<ExtensionsSettings>,
    /// The last valid `[mcp]` parse and the contents it parsed.
    mcp_parsed: Option<(Arc<[u8]>, McpSettings)>,
    /// The last valid `[extensions]` parse and the contents it parsed.
    extensions_parsed: Option<(Arc<[u8]>, ExtensionsSettings)>,
    /// The `[tools]` of the last file read whole, or before one, the table
    /// the daemon started with: the most a file read only in part allows.
    tools_whole: Option<quip_types::ToolSettings>,
    /// The `[tools]` last in force, or before one, the daemon's startup
    /// table.
    tools: Option<quip_types::ToolSettings>,
    /// The last `[tools]` parse, whatever it found, and the contents it
    /// parsed.
    tools_parsed: Option<(Arc<[u8]>, tools::Parse)>,
}

impl Recent {
    /// The contents in force after a read of the file found `read`. A
    /// missing file has been gone as `absence` says, and for at least as
    /// long as reads have found it missing.
    fn contents(
        &mut self,
        read: SettingsResult<Option<Arc<[u8]>>>,
        now: Instant,
        absence: Absence,
    ) -> SettingsResult<Option<Arc<[u8]>>> {
        match read {
            Ok(Some(bytes)) => {
                self.missing_since = None;
                self.contents = Some(bytes.clone());
                Ok(Some(bytes))
            }
            Ok(None) | Err(SettingsError::Missing) => {
                let since = *self.missing_since.get_or_insert(now);
                if now.duration_since(since).max(absence.at_least) >= absence.grace {
                    self.contents = None;
                }
                Ok(self.contents.clone())
            }
            // Every retry raced a save: the file is changing, not unreadable.
            Err(SettingsError::Conflict) if self.contents.is_some() => Ok(self.contents.clone()),
            Err(error) => Err(error),
        }
    }

    fn agents(
        &mut self,
        read: SettingsResult<Option<Arc<[u8]>>>,
        now: Instant,
        absence: Absence,
    ) -> AgentsRead {
        let contents = match self.contents(read, now, absence) {
            Ok(Some(contents)) => contents,
            Ok(None) => {
                // The defaults are in force, as if a file read whole set them.
                self.whole = Some(AgentTables::default());
                self.in_force = Some(AgentTables::default());
                return AgentsRead::Missing;
            }
            Err(error) => return AgentsRead::Held(unreadable(&error)),
        };
        let parsed = match &mut self.parsed {
            Some((parsed_from, parsed)) if *parsed_from == contents => {
                // Later reads of these contents compare by pointer.
                *parsed_from = contents;
                parsed.clone()
            }
            last => {
                let parsed = parse_agents(&contents);
                *last = Some((contents, parsed.clone()));
                parsed
            }
        };
        let read = match parsed {
            Parsed::Tables {
                tables,
                unread: None,
            } => {
                self.whole = Some(tables);
                AgentsRead::Ready {
                    tables,
                    newer: None,
                    unread: None,
                }
            }
            Parsed::Tables {
                tables,
                unread: Some(unread),
            } => AgentsRead::Ready {
                tables: tables.within(self.whole),
                newer: None,
                unread: Some(unread),
            },
            Parsed::Newer(version) => match self.in_force {
                Some(tables) => AgentsRead::Ready {
                    tables,
                    newer: Some(version),
                    unread: None,
                },
                None => AgentsRead::Held("saved by a newer Quip".into()),
            },
            Parsed::Unreadable(keys) => AgentsRead::Held(keys),
        };
        if let AgentsRead::Ready { tables, .. } = &read {
            self.in_force = Some(*tables);
        }
        read
    }
}

impl SettingsStore {
    /// Reads `[agents]` and the top-level `lightpanda` switch on their own,
    /// for checks that run before every model request and tool call. Unknown
    /// keys and tables elsewhere in the file, or inside `[agents]`, are
    /// skipped, but a file read so never widens what the last file read
    /// whole allowed. A file that disappeared less than a second ago, or
    /// that a newer Quip saved, leaves the tables last in force.
    pub fn load_agents(&self) -> AgentsRead {
        let mut recent = self.recent();
        let read = self.read_settings(&mut recent);
        let absence = self.absence(&read);
        let result = recent.agents(read, Instant::now(), absence);
        if !matches!(
            result,
            AgentsRead::Ready {
                newer: None,
                unread: None,
                ..
            }
        ) {
            self.invalidate_reviews();
        }
        result
    }

    /// A display can use the last published permissions and limits. Skip
    /// the estimate while another task is reading or updating the file.
    pub(crate) fn observed_agents(&self) -> Option<AgentSettings> {
        Some(self.recent_state().try_lock().ok()?.in_force?.agents)
    }

    /// The agent tables for offering tools and computing their revisions:
    /// what [`SettingsStore::load_agents`] reads, or while it holds, the
    /// tables last in force, so settings that cannot be read neither offer a
    /// tool nor take one away. `Err` names what cannot be read while no
    /// tables were ever in force.
    pub(crate) fn agents_in_force(&self) -> Result<AgentTables, String> {
        match self.load_agents() {
            AgentsRead::Ready { tables, .. } => Ok(tables),
            AgentsRead::Missing => Ok(AgentTables::default()),
            AgentsRead::Held(keys) => self.recent().in_force.ok_or(keys),
        }
    }

    /// Gives the readers the agent settings a daemon started with. Until a
    /// file is read whole, they are the most a file read only in part allows,
    /// and the tables in force. Reads every table once, so a file that reads
    /// now replaces them.
    pub(crate) fn start_with(&self, agents: AgentSettings) {
        {
            let mut recent = self.recent();
            let started = AgentTables {
                agents,
                ..AgentTables::default()
            };
            recent.whole.get_or_insert(started);
            recent.in_force.get_or_insert(started);
        }
        self.load_agents();
        // Each keeps what it read for when its table cannot be read.
        let _ = self.load_mcp();
        let _ = self.load_extensions();
    }

    /// The `[mcp]` in force, read and validated on its own. No file means
    /// no servers. While it cannot be read, the last `[mcp]` that read stays
    /// in force, so a key this build does not know neither adds nor removes
    /// a server. `Err` only before one read.
    pub fn load_mcp(&self) -> SettingsResult<McpSettings> {
        let read = self.read_mcp();
        last_read(read, &mut self.recent().mcp)
    }

    /// `[mcp]` as the file has it now, for a status that reports what
    /// cannot be read by key.
    pub(crate) fn read_mcp(&self) -> SettingsResult<McpSettings> {
        self.read_table(
            "mcp",
            |recent| &mut recent.mcp_parsed,
            McpSettings::validate,
        )
    }

    /// The `[extensions]` in force, read and validated on its own. No file
    /// means none. While it cannot be read, the last `[extensions]` that
    /// read stays in force. `Err` only before one read.
    pub fn load_extensions(&self) -> SettingsResult<ExtensionsSettings> {
        let read = self.read_extensions();
        last_read(read, &mut self.recent().extensions)
    }

    /// `[extensions]` as the file has it now, for a status that reports
    /// what cannot be read by key.
    pub(crate) fn read_extensions(&self) -> SettingsResult<ExtensionsSettings> {
        self.read_table(
            "extensions",
            |recent| &mut recent.extensions_parsed,
            ExtensionsSettings::validate,
        )
    }

    /// The top-level table `name`, validated, or its default when there is
    /// no file. `parsed` is where `Recent` keeps the last valid parse, which
    /// is reused while the contents are the same.
    fn read_table<T: DeserializeOwned + Default + Clone>(
        &self,
        name: &str,
        parsed: impl FnOnce(&mut Recent) -> &mut Option<(Arc<[u8]>, T)>,
        validate: impl FnOnce(&T) -> SettingsResult<()>,
    ) -> SettingsResult<T> {
        let mut recent = self.recent();
        let read = self.read_settings(&mut recent);
        let absence = self.absence(&read);
        let Some(contents) = recent.contents(read, Instant::now(), absence)? else {
            return Ok(T::default());
        };
        let last = parsed(&mut recent);
        if let Some((parsed_from, table)) = last.as_mut()
            && *parsed_from == contents
        {
            // Later reads of these contents compare by pointer.
            *parsed_from = contents;
            return Ok(table.clone());
        }
        let table: T = parse_table(&contents, name)?;
        validate(&table)?;
        *last = Some((contents, table.clone()));
        Ok(table)
    }

    /// `settings.toml`'s bytes, or `None` when it is absent. While the file
    /// has the key `recent` last read its contents at, and that read began
    /// over two seconds after the file was modified, the contents stand for
    /// its bytes and nothing is read.
    fn read_settings(&self, recent: &mut Recent) -> SettingsResult<Option<Arc<[u8]>>> {
        let last = recent.read_at.filter(|_| recent.contents.is_some());
        let verified_at = SystemTime::now();
        let read = self.read_settings_unless(|key| {
            last.is_some_and(|(read_at, at)| read_at == *key && !racy(key, at))
        });
        if !matches!(read, Ok(Some(_))) {
            self.invalidate_reviews();
        }
        recent.read_at = None;
        match read? {
            None => Ok(None),
            Some((key, None)) => {
                recent.read_at = last;
                debug_assert_eq!(last.map(|(read_at, _)| read_at), Some(key));
                Ok(recent.contents.clone())
            }
            Some((key, Some(bytes))) => {
                recent.read_at = Some((key, verified_at));
                Ok(Some(bytes.into()))
            }
        }
    }

    /// How long a file that `read` found missing has been gone at least,
    /// since a file in the directory was last created, removed or renamed,
    /// and its grace: [`VANISHED_GRACE`], or in a test what the
    /// `settings.vanished_grace_ms` fault point gives this directory.
    fn absence(&self, read: &SettingsResult<Option<Arc<[u8]>>>) -> Absence {
        if !matches!(read, Ok(None) | Err(SettingsError::Missing)) {
            return Absence::at_least(Duration::ZERO);
        }
        let at_least = self
            .directory_modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .unwrap_or_default();
        let grace = quip_types::fault::param("settings.vanished_grace_ms", Some(self.requested()))
            .map_or(VANISHED_GRACE, Duration::from_millis);
        Absence { at_least, grace }
    }

    fn recent(&self) -> std::sync::MutexGuard<'_, Recent> {
        self.recent_state()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// `read`, remembered in `last`, or what `last` remembers when it failed.
fn last_read<T: Clone>(read: SettingsResult<T>, last: &mut Option<T>) -> SettingsResult<T> {
    match read {
        Ok(value) => {
            *last = Some(value.clone());
            Ok(value)
        }
        Err(error) => last.clone().ok_or(error),
    }
}

/// What one parse of the agent tables found.
#[derive(Clone)]
enum Parsed {
    /// `unread` names what this build cannot read in the file: the keys
    /// skipped inside `[agents]`, and what first stops a read of the whole
    /// file.
    Tables {
        tables: AgentTables,
        unread: Option<String>,
    },
    Newer(u32),
    Unreadable(String),
}

#[derive(Deserialize)]
struct AgentsOnly {
    #[serde(default)]
    agents: AgentSettings,
}

fn parse_agents(bytes: &[u8]) -> Parsed {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Parsed::Unreadable("not UTF-8".into());
    };
    let document = match Document::parse(text) {
        Ok(document) => document,
        Err(error) => return Parsed::Unreadable(syntax(text, error.span())),
    };
    match schema(document.as_table()) {
        Schema::Current => {}
        Schema::Newer(version) => return Parsed::Newer(version),
        Schema::Unreadable(keys) => return Parsed::Unreadable(keys),
    }
    let lightpanda = document.get("lightpanda").map_or(Some(true), Item::as_bool);
    let (agents, rest, skipped) = match read_agents(text.to_owned()) {
        Ok(read) => read,
        Err(keys) => return Parsed::Unreadable(keys),
    };
    if !agents.valid() {
        let permissions = agents.permissions;
        return Parsed::Unreadable(
            if permissions.shell && permissions.files != AgentFileAccess::ReadWrite {
                "agents.permissions allow shell without file writes".into()
            } else {
                "agents limits are out of range".into()
            },
        );
    }
    let mut unread: Vec<_> = skipped
        .iter()
        .map(|path| format!("{path} is unknown"))
        .collect();
    unread.extend(read_whole(&rest).err());
    Parsed::Tables {
        tables: AgentTables { agents, lightpanda },
        unread: (!unread.is_empty()).then(|| unread.join(", ")),
    }
}

/// What a file's `schema_version` lets this build do with it.
enum Schema {
    /// This build's version: the file can be read.
    Current,
    /// A newer Quip saved the file, with this version.
    Newer(u32),
    /// The version is missing, or older than any this build reads.
    Unreadable(String),
}

/// The schema of the file whose top level is `root`.
fn schema(root: &toml_edit::Table) -> Schema {
    match root
        .get("schema_version")
        .and_then(Item::as_integer)
        .and_then(|version| u32::try_from(version).ok())
    {
        Some(SETTINGS_SCHEMA_VERSION) => Schema::Current,
        Some(newer) if newer > SETTINGS_SCHEMA_VERSION => Schema::Newer(newer),
        Some(other) => Schema::Unreadable(format!("schema_version {other} is unsupported")),
        None => Schema::Unreadable("schema_version is missing".into()),
    }
}

/// Deserializes `[agents]` from the whole document, which ignores other
/// top-level keys, and removes each unknown key inside it that the
/// deserializer names, until it reads. Returns the settings, the document
/// without those keys and their paths. Only a plain key is removed: every
/// table on its path is one `[agents]` defines, as it has no map, so
/// [`path_in`] gives each of them as written.
fn read_agents(mut text: String) -> Result<(AgentSettings, String, Vec<String>), String> {
    let mut skipped = Vec::new();
    for _ in 0..=MAX_SKIPPED_KEYS {
        let error = match toml_edit::de::from_str::<AgentsOnly>(&text) {
            Ok(only) => return Ok((only.agents, text, skipped)),
            Err(error) => error,
        };
        let path = error.span().and_then(|span| path_in(&text, &span));
        let unknown = unknown_setting(error.message());
        match (&unknown, &path) {
            (Some(name), Some(path))
                if path.len() > 1 && path[0] == "agents" && path.last() == Some(name) =>
            {
                let mut editable: DocumentMut = text
                    .parse()
                    .map_err(|_| "agents could not be read".to_owned())?;
                if !remove(editable.as_table_mut(), path) {
                    return Err(format!("{} could not be skipped", path.join(".")));
                }
                skipped.push(path.join("."));
                text = editable.to_string();
            }
            _ => {
                let path = path
                    .filter(|path| path.first().is_some_and(|first| first == "agents"))
                    .map_or_else(|| "agents".to_owned(), |path| path.join("."));
                return Err(describe(error.message(), &path));
            }
        }
    }
    Err("agents has too many unknown keys".into())
}

/// What first stops this build reading `text` whole, as `quip settings`
/// reads it: an unknown key, an invalid or missing value, or a failed check.
/// Names keys, never values.
fn read_whole(text: &str) -> Result<(), String> {
    let error = match toml_edit::de::from_str::<Settings>(text) {
        Ok(settings) => {
            return settings.validate().map_err(|error| match error {
                SettingsError::Invalid(reason) => reason.to_owned(),
                _ => "settings are invalid".to_owned(),
            });
        }
        Err(error) => error,
    };
    let path = error.span().and_then(|span| path_in(text, &span));
    Err(match (unknown_setting(error.message()), path) {
        (Some(name), Some(path)) if path.last() == Some(&name) => {
            format!("{} is unknown", path.join("."))
        }
        (Some(name), _) => format!("{name} is unknown"),
        (None, path) => describe(error.message(), &path.unwrap_or_default().join(".")),
    })
}

/// Names what a deserializer error found wrong at `path`, by key, never by
/// value.
fn describe(message: &str, path: &str) -> String {
    let missing = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split('`').next())
        .filter(|name| plain_key(name));
    match (missing, path.is_empty()) {
        (Some(field), true) => format!("{field} is missing"),
        (Some(field), false) => format!("{path}.{field} is missing"),
        (None, true) => "settings are invalid".into(),
        (None, false) => format!("{path} is invalid"),
    }
}

/// Whether a settings problem may name `name` as typed: a nonempty key of
/// at most 64 ASCII letters, digits, `_` and `-`, as every key Quip defines
/// is. Any other key, such as a quoted one with spaces or control
/// characters, could carry a value or redraw the terminal.
fn plain_key(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// The path of the key a deserializer error at `span` in `text` names. A
/// key that is not [plain](plain_key) is given as `<key>`, so the path can
/// be shown wherever a settings problem is: the terminal, `quip doctor` and
/// the model's refusal texts.
fn path_in(text: &str, span: &Range<usize>) -> Option<Vec<String>> {
    let document = Document::parse(text).ok()?;
    let mut path = Vec::new();
    path_at(document.as_table(), span, &mut path).then(|| {
        path.into_iter()
            .map(|name| {
                if plain_key(&name) {
                    name
                } else {
                    "<key>".to_owned()
                }
            })
            .collect()
    })
}

/// The path of the deepest key whose name is at `span`, or whose value
/// covers it.
fn path_at(table: &dyn TableLike, span: &Range<usize>, path: &mut Vec<String>) -> bool {
    for (name, item) in table.iter() {
        path.push(name.to_owned());
        if table.key(name).and_then(Key::span).as_ref() == Some(span) {
            return true;
        }
        if let Some(child) = item.as_table_like()
            && path_at(child, span, path)
        {
            return true;
        }
        if item
            .span()
            .is_some_and(|value| value.start <= span.start && span.end <= value.end)
        {
            return true;
        }
        path.pop();
    }
    false
}

fn remove(table: &mut dyn TableLike, path: &[String]) -> bool {
    match path {
        [leaf] => table.remove(leaf).is_some(),
        [first, rest @ ..] => table
            .get_mut(first)
            .and_then(Item::as_table_like_mut)
            .is_some_and(|child| remove(child, rest)),
        [] => false,
    }
}

/// Reads the top-level table `name` alone, as `T`.
fn parse_table<T: DeserializeOwned + Default>(bytes: &[u8], name: &str) -> SettingsResult<T> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| SettingsError::Invalid("settings document must be UTF-8"))?;
    let document: DocumentMut = text
        .parse()
        .map_err(|_| SettingsError::Invalid("malformed TOML document"))?;
    let Some(item) = document.get(name) else {
        return Ok(T::default());
    };
    let table = match item {
        Item::Table(table) => table.clone(),
        Item::Value(toml_edit::Value::InlineTable(table)) => table.clone().into_table(),
        _ => {
            return Err(SettingsError::Invalid(
                "unknown fields or invalid field types",
            ));
        }
    };
    let mut root = DocumentMut::new();
    *root.as_table_mut() = table;
    toml_edit::de::from_document(root).map_err(|error| decode_error(error.message()))
}

fn syntax(text: &str, span: Option<Range<usize>>) -> String {
    match span.and_then(|span| text.get(..span.start)) {
        Some(before) => format!(
            "invalid TOML at line {}",
            before.bytes().filter(|byte| *byte == b'\n').count() + 1
        ),
        None => "invalid TOML".into(),
    }
}

/// Why the file could not be read, without a path or a value.
fn unreadable(error: &SettingsError) -> String {
    match error {
        SettingsError::Invalid(reason) => (*reason).to_owned(),
        SettingsError::Conflict => "it changed during every read".into(),
        SettingsError::Io(error) => format!("it cannot be read: {}", error.kind()),
        _ => "it cannot be read".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{AgentFileAccess, AgentPermissions};

    const RESTRICTED: &str = "schema_version = 1\nrevision = 3\n\n[execution]\nmode = \"journal_only\"\n\n[agents.permissions]\nfiles = \"read\"\nshell = false\nbrowser = false\nspawn = true\n";

    /// A file read whole: full access, eight children of depth four.
    const WIDE: &str = "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[agents]\nmax_fan_out = 8\nmax_depth = 4\n";

    fn research() -> AgentPermissions {
        AgentPermissions {
            files: AgentFileAccess::Read,
            shell: false,
            browser: false,
            spawn: true,
        }
    }

    const NOTHING: AgentPermissions = AgentPermissions {
        files: AgentFileAccess::None,
        shell: false,
        browser: false,
        spawn: false,
    };

    impl Recent {
        /// A read in a directory that changed just now.
        fn observe(&mut self, read: SettingsResult<Option<Vec<u8>>>, now: Instant) -> AgentsRead {
            self.agents(
                read.map(|bytes| bytes.map(Into::into)),
                now,
                Absence::at_least(Duration::ZERO),
            )
        }

        fn text(&mut self, text: &str) -> AgentsRead {
            self.observe(Ok(Some(text.as_bytes().to_vec())), Instant::now())
        }
    }

    fn agents(text: &str) -> AgentsRead {
        Recent::default().text(text)
    }

    /// `text` read after `whole`, a file this build reads whole.
    fn after(whole: &str, text: &str) -> AgentsRead {
        let mut recent = Recent::default();
        assert!(matches!(
            recent.text(whole),
            AgentsRead::Ready { unread: None, .. }
        ));
        recent.text(text)
    }

    fn tables(read: &AgentsRead) -> AgentTables {
        match read {
            AgentsRead::Ready { tables, .. } => *tables,
            other => panic!("expected tables: {other:?}"),
        }
    }

    fn permissions(read: &AgentsRead) -> AgentPermissions {
        tables(read).agents.permissions
    }

    fn unread(read: &AgentsRead) -> String {
        match read {
            AgentsRead::Ready {
                unread: Some(unread),
                ..
            } => unread.clone(),
            other => panic!("expected a file read in part: {other:?}"),
        }
    }

    fn held(read: AgentsRead) -> String {
        match read {
            AgentsRead::Held(keys) => keys,
            other => panic!("expected a hold: {other:?}"),
        }
    }

    /// A store whose `settings.toml` holds `text`, written as a hand edit.
    fn store_with(text: &str) -> (tempfile::TempDir, SettingsStore) {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let store = SettingsStore::open(&config).unwrap();
        store.initialize(crate::Settings::default()).unwrap();
        std::fs::write(config.join("settings.toml"), text).unwrap();
        (root, store)
    }

    fn edit(root: &tempfile::TempDir, text: &str) {
        std::fs::write(root.path().join("config/settings.toml"), text).unwrap();
    }

    /// Sets `path`'s modification time to `time`.
    fn set_modified(path: &std::path::Path, time: SystemTime) {
        let since = time.duration_since(std::time::UNIX_EPOCH).unwrap();
        let time = rustix::fs::Timespec {
            tv_sec: since.as_secs().try_into().unwrap(),
            tv_nsec: since.subsec_nanos().into(),
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &rustix::fs::Timestamps {
                last_access: time,
                last_modification: time,
            },
            rustix::fs::AtFlags::empty(),
        )
        .unwrap();
    }

    #[test]
    fn unknown_keys_and_tables_elsewhere_leave_the_agent_tables_readable() {
        let text = format!(
            "future_switch = true\n{RESTRICTED}\n[future_table]\nanything = [1, 2]\n\n[mcp]\nnot_a_field = 3\n"
        );
        assert!(crate::Settings::from_toml(&text).is_err());
        let read = after(WIDE, &text);
        assert_eq!(permissions(&read), research(), "a narrowing applies");
        assert_eq!(unread(&read), "future_switch is unknown");
    }

    #[test]
    fn unknown_keys_inside_agents_are_skipped_at_any_depth() {
        // `network` lands in `[agents.permissions]`.
        let text = format!(
            "{RESTRICTED}network = true\n\n[agents]\nmax_depth = 3\nretry = 2\n\n[agents.child_models]\ndefault = \"other\"\nallowed = [\"a\"]\n"
        );
        let read = after(WIDE, &text);
        assert_eq!(permissions(&read), research());
        let found = tables(&read);
        assert_eq!(found.agents.max_depth.get(), 3);
        assert_eq!(found.agents.max_fan_out.get(), 4, "the default, below 8");
        assert_eq!(found.lightpanda, Some(true));
        let unread = unread(&read);
        for key in [
            "agents.permissions.network",
            "agents.retry",
            "agents.child_models",
        ] {
            assert!(unread.contains(&format!("{key} is unknown")), "{unread}");
        }
        // The same through an inline table and dotted keys.
        let inline = "schema_version = 1\nagents.permissions = { files = \"none\", shell = false, browser = true, spawn = false, extra = 1 }\nagents.child_models.default = \"x\"\n";
        assert_eq!(
            permissions(&after(WIDE, inline)),
            AgentPermissions {
                files: AgentFileAccess::None,
                shell: false,
                browser: true,
                spawn: false,
            }
        );
    }

    /// The review's cases: each misspells a restrictive table or limit, so
    /// the rest of the file reads as the defaults' full access. None widens
    /// what the last file read whole allowed, and each is named.
    #[test]
    fn a_misspelled_restriction_never_widens_and_is_named() {
        let depth_one = RESTRICTED.replace(
            "[agents.permissions]",
            "[agents]\nmax_depth = 1\n\n[agents.permissions]",
        );
        for (typo, key) in [
            (
                RESTRICTED.replace("[agents.permissions]", "[agents.permission]"),
                "agents.permission is unknown",
            ),
            (
                RESTRICTED.replace("[agents.permissions]", "[agent.permissions]"),
                "agent is unknown",
            ),
            (
                depth_one.replace("max_depth = 1", "max_depht = 1"),
                "agents.max_depht is unknown",
            ),
        ] {
            assert!(crate::Settings::from_toml(&typo).is_err(), "{typo}");
            let mut recent = Recent::default();
            assert_eq!(tables(&recent.text(&depth_one)).agents.max_depth.get(), 1);
            let read = recent.text(&typo);
            assert_eq!(permissions(&read), research(), "{typo}");
            assert_eq!(tables(&read).agents.max_depth.get(), 1, "{typo}");
            assert_eq!(unread(&read), key);
        }
    }

    /// A narrowing in a file read in part applies at once; anything wider
    /// than the last file read whole waits until the file is fixed.
    #[test]
    fn narrowings_apply_at_once_and_widenings_wait_for_a_file_read_whole() {
        let mut recent = Recent::default();
        let off = recent.text(&WIDE.replace("revision = 1", "revision = 1\nlightpanda = false"));
        assert!(matches!(off, AgentsRead::Ready { unread: None, .. }));
        let narrower =
            format!("{RESTRICTED}\n[agents]\nmax_depth = 1\nmax_fan_out = 2\ntypo = true\n");
        let read = recent.text(&narrower);
        assert_eq!(permissions(&read), research());
        let found = tables(&read).agents;
        assert_eq!((found.max_fan_out.get(), found.max_depth.get()), (2, 1));
        assert_eq!(tables(&read).lightpanda, Some(false), "still off");
        let wider = WIDE.replace("max_depth = 4", "max_depth = 9\nmax_fan_out_typo = 1");
        let read = recent.text(&wider);
        assert_eq!(permissions(&read), AgentPermissions::FULL);
        assert_eq!(tables(&read).agents.max_depth.get(), 4, "bounded");
        assert_eq!(tables(&read).lightpanda, Some(false));
        assert_eq!(unread(&read), "agents.max_fan_out_typo is unknown");
        // Fixed: the file reads whole, and its widening applies.
        let fixed = recent.text(&WIDE.replace("max_depth = 4", "max_depth = 9"));
        assert_eq!(tables(&fixed).agents.max_depth.get(), 9);
        assert_eq!(tables(&fixed).lightpanda, Some(true));
        assert!(matches!(fixed, AgentsRead::Ready { unread: None, .. }));
    }

    /// Before any file is read whole, a file read in part is bounded by the
    /// tables the daemon started with, or without them, allows nothing.
    #[test]
    fn before_a_file_is_read_whole_the_startup_tables_bound_it() {
        let typo = RESTRICTED.replace("[agents.permissions]", "[agents.permission]");
        let alone = tables(&agents(&typo));
        assert_eq!(alone.agents.permissions, NOTHING);
        assert_eq!(alone.agents.max_depth.get(), 1);
        assert_eq!(alone.lightpanda, Some(false));
        assert_eq!(
            alone.agents.default_workspace,
            AgentWorkspaceChoice::Research
        );

        let (_root, store) = store_with(&typo);
        let started = AgentSettings {
            permissions: research(),
            ..AgentSettings::default()
        };
        store.start_with(started);
        let read = store.load_agents();
        assert_eq!(permissions(&read), research());
        assert_eq!(unread(&read), "agents.permission is unknown");
        // A file read whole replaces the startup tables.
        let (root, store) = store_with(WIDE);
        store.start_with(started);
        edit(&root, &typo);
        assert_eq!(permissions(&store.load_agents()), AgentPermissions::FULL);
    }

    #[test]
    fn job_reminders_do_not_wake_more_often_on_a_partial_settings_read() {
        let off = format!("{WIDE}job_reminder_minutes = 0\n");
        let slow = format!("{WIDE}job_reminder_minutes = 90\n");
        let typo = format!("{WIDE}job_reminder_minute = 5\n");
        let disable = format!("{off}unknown = true\n");
        let interval = |read: AgentsRead| tables(&read).agents.job_reminder_minutes;
        assert_eq!(interval(agents(&typo)), 0);
        assert_eq!(interval(after(&off, &typo)), 0);
        assert_eq!(interval(after(&slow, &typo)), 90);
        assert_eq!(interval(after(&slow, &disable)), 0);
        assert_eq!(interval(after(&off, WIDE)), 30);
    }

    #[test]
    fn side_agent_hints_stay_within_the_last_complete_settings() {
        let off = format!("{WIDE}encourage_side_agents = false\n");
        let typo = format!("{WIDE}encourage_side_agent = false\n");
        let partial = format!("{off}unknown = true\n");
        assert!(!tables(&agents(&typo)).agents.encourage_side_agents);
        assert!(!tables(&after(&off, &typo)).agents.encourage_side_agents);
        assert!(!tables(&after(WIDE, &partial)).agents.encourage_side_agents);
        assert!(tables(&after(&off, WIDE)).agents.encourage_side_agents);
        let invalid = format!("{WIDE}encourage_side_agents = 1\n");
        assert_eq!(
            held(agents(&invalid)),
            "agents.encourage_side_agents is invalid"
        );
    }

    #[test]
    fn root_fan_out_preserves_legacy_limits_and_never_widens_on_an_incomplete_read() {
        let default = AgentSettings::default();
        assert!(
            !toml_edit::ser::to_string(&default)
                .unwrap()
                .contains("root_fan_out")
        );
        for (sequences, children, descendants) in [
            (1, 4, 20),
            (2, 4, 20),
            (4, 8, 20),
            (8, 16, 20),
            (16, 32, 32),
            (64, 32, 64),
        ] {
            assert_eq!(default.root_children(sequences).get(), children);
            assert_eq!(
                AgentSettings::root_descendants(sequences).get(),
                descendants
            );
        }
        let lower = WIDE.replace("max_fan_out = 8", "max_fan_out = 2");
        assert_eq!(tables(&agents(&lower)).agents.root_children(16).get(), 2);
        let wide = tables(&agents(WIDE)).agents;
        assert_eq!(wide.root_children(1).get(), 8);
        assert_eq!(wide.root_children(8).get(), 16);
        let pinned = format!("{WIDE}root_fan_out = 3\n");
        let settings = tables(&agents(&pinned)).agents;
        assert_eq!(settings.root_children(16).get(), 3);
        let saved = toml_edit::ser::to_string(&settings).unwrap();
        assert_eq!(
            toml_edit::de::from_str::<AgentSettings>(&saved).unwrap(),
            settings
        );
        let unknown = format!("{WIDE}root_fan_ou = 9\n");
        assert_eq!(
            tables(&after(&pinned, &unknown))
                .agents
                .root_children(16)
                .get(),
            3
        );
        let raised = format!("{WIDE}root_fan_out = 16\nunknown = true\n");
        assert_eq!(
            tables(&after(&lower, &raised))
                .agents
                .root_children(8)
                .get(),
            2
        );
        assert_eq!(tables(&agents(&raised)).agents.root_children(8).get(), 1);
        for n in [0, 65] {
            assert!(matches!(
                agents(&format!("{WIDE}root_fan_out = {n}\n")),
                AgentsRead::Held(_)
            ));
        }
    }

    #[test]
    fn a_missing_agents_table_means_the_defaults() {
        let read = agents(
            "schema_version = 1\nrevision = 0\nlightpanda = false\n\n[execution]\nmode = \"journal_only\"\n",
        );
        assert_eq!(permissions(&read), AgentPermissions::FULL);
        assert_eq!(tables(&read).lightpanda, Some(false));
        let wrong = after(WIDE, "schema_version = 1\nlightpanda = \"yes\"\n");
        assert_eq!(
            tables(&wrong).lightpanda,
            Some(false),
            "a wrong switch is off"
        );
        assert_eq!(permissions(&wrong), AgentPermissions::FULL);
        assert_eq!(unread(&wrong), "lightpanda is invalid");
    }

    #[test]
    fn unreadable_agent_tables_hold_and_name_keys_or_lines_never_values() {
        let secret = "sk-not-for-display";
        assert_eq!(
            held(agents(&format!(
                "schema_version = 1\n[agents]\nmax_depth = \"{secret}\"\n"
            ))),
            "agents.max_depth is invalid"
        );
        assert_eq!(
            held(agents(
                "schema_version = 1\n[agents.permissions]\nfiles = \"read\"\nbrowser = true\nspawn = true\n"
            )),
            "agents.permissions.shell is missing"
        );
        assert_eq!(
            held(agents(&format!(
                "schema_version = 1\nrevision = 2\n\n[agents]\nmax_depth = 3\nkey = \"{secret}\n"
            ))),
            "invalid TOML at line 6"
        );
        assert_eq!(
            held(agents(
                "schema_version = 1\n[agents.permissions]\nfiles = \"read\"\nshell = true\nbrowser = true\nspawn = true\n"
            )),
            "agents.permissions allow shell without file writes"
        );
        assert_eq!(held(agents("revision = 1\n")), "schema_version is missing");
        assert_eq!(
            held(Recent::default().observe(Ok(Some(vec![0xff, 0xfe])), Instant::now())),
            "not UTF-8"
        );
        assert_eq!(
            held(agents("schema_version = 2\n")),
            "saved by a newer Quip"
        );
        // A file read in part names keys, never values.
        let read = after(
            WIDE,
            &format!("{RESTRICTED}\n[mcp.servers.notes]\ntransport = \"{secret}\"\n"),
        );
        assert!(!unread(&read).contains(secret), "{read:?}");
    }

    /// A quoted key with control characters or spaces is never shown as
    /// typed, wherever it is: the texts reach the terminal and the model.
    #[test]
    fn a_key_that_is_not_a_plain_name_is_shown_as_a_placeholder() {
        let clear = "\\u001b[2Jsecret token: abc";
        let title = "\\u001b]0;pwned\\u0007";
        for (text, keys) in [
            (
                format!("schema_version = 1\n[agents]\n\"{clear}\" = 1\n"),
                "agents.<key> is invalid",
            ),
            (
                format!("schema_version = 1\n[agents.\"{title}\"]\nmax_depth = 1\n"),
                "agents.<key> is invalid",
            ),
        ] {
            assert_eq!(held(agents(&text)), keys, "{text}");
        }
        for (text, keys) in [
            (format!("\"{clear}\" = 1\n{RESTRICTED}"), "<key> is invalid"),
            (
                format!(
                    "{RESTRICTED}\n[mcp.servers.\"{title}\"]\ntransport = \"stdio\"\nexecutable = \"/bin/sh\"\ncwd = \"/tmp\"\n\"{clear}\" = 1\n"
                ),
                "mcp.servers.<key> is invalid",
            ),
        ] {
            assert_eq!(unread(&after(WIDE, &text)), keys, "{text}");
        }
    }

    #[test]
    fn a_newer_schema_keeps_the_last_tables_read() {
        let mut recent = Recent::default();
        let now = Instant::now();
        let first = recent.observe(Ok(Some(RESTRICTED.as_bytes().to_vec())), now);
        assert_eq!(permissions(&first), research());
        let newer = recent.observe(
            Ok(Some(
                b"schema_version = 2\n[agents.permissions]\nmode = \"full\"\n".to_vec(),
            )),
            now,
        );
        assert_eq!(permissions(&newer), research());
        assert!(matches!(newer, AgentsRead::Ready { newer: Some(2), .. }));
    }

    #[test]
    fn an_agent_estimate_does_not_wait_for_or_initiate_a_settings_read() {
        let (root, store) = store_with(RESTRICTED);
        assert!(store.observed_agents().is_none());
        assert_eq!(permissions(&store.load_agents()), research());
        {
            let _refresh = store.recent();
            assert!(store.observed_agents().is_none());
        }
        edit(
            &root,
            "schema_version = 1\nrevision = 4\n[execution]\nmode = \"journal_only\"\n",
        );
        assert_eq!(store.observed_agents().unwrap().permissions, research());
        assert_eq!(permissions(&store.load_agents()), AgentPermissions::FULL);
        assert_eq!(
            store.observed_agents().unwrap().permissions,
            AgentPermissions::FULL
        );
    }

    /// While the agent tables cannot be read, the tables last in force
    /// decide which tools are offered, so a hold neither offers nor removes
    /// one.
    #[test]
    fn a_hold_leaves_the_tables_last_in_force_for_offering_tools() {
        let (root, store) = store_with(RESTRICTED);
        assert_eq!(permissions(&store.load_agents()), research());
        edit(&root, "schema_version = 1\nbroken = [\n");
        assert!(matches!(store.load_agents(), AgentsRead::Held(_)));
        assert_eq!(
            store.agents_in_force().unwrap().agents.permissions,
            research()
        );
        let (_root, fresh) = store_with("schema_version = 1\nbroken = [\n");
        assert_eq!(
            fresh.agents_in_force(),
            Err("invalid TOML at line 2".into())
        );
    }

    #[test]
    fn a_vanished_file_keeps_its_contents_for_a_second_then_means_the_defaults() {
        let mut recent = Recent::default();
        let start = Instant::now();
        recent.observe(Ok(Some(RESTRICTED.as_bytes().to_vec())), start);
        let gone = start + Duration::from_millis(100);
        assert_eq!(permissions(&recent.observe(Ok(None), gone)), research());
        assert_eq!(
            permissions(&recent.observe(
                Ok(None),
                gone + Duration::from_millis(900) - Duration::from_nanos(1)
            )),
            research()
        );
        // A rewrite within the second: its contents, and a fresh grace.
        let back = gone + Duration::from_millis(500);
        recent.observe(Ok(Some(RESTRICTED.as_bytes().to_vec())), back);
        assert_eq!(
            permissions(&recent.observe(Ok(None), back + Duration::from_millis(999))),
            research()
        );
        assert_eq!(
            recent.observe(Ok(None), back + Duration::from_millis(2_000)),
            AgentsRead::Missing
        );
        assert_eq!(
            recent.observe(
                Err(SettingsError::Missing),
                back + Duration::from_millis(2_100)
            ),
            AgentsRead::Missing
        );
        // A file never seen is missing at once.
        assert_eq!(
            Recent::default().observe(Ok(None), start),
            AgentsRead::Missing
        );
        // So is one the directory says went away over a second ago, however
        // recently it was last read.
        let mut recent = Recent::default();
        recent.observe(Ok(Some(RESTRICTED.as_bytes().to_vec())), start);
        assert_eq!(
            recent.agents(Ok(None), start, Absence::at_least(Duration::from_secs(5))),
            AgentsRead::Missing
        );
    }

    #[test]
    fn a_store_reads_how_long_its_file_has_been_gone_from_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let store = SettingsStore::open(&config).unwrap();
        let mut settings = crate::Settings::default();
        settings.agents.permissions = research();
        store.initialize(settings).unwrap();
        assert_eq!(permissions(&store.load_agents()), research());
        std::fs::remove_file(config.join("settings.toml")).unwrap();
        assert_eq!(permissions(&store.load_agents()), research());
        // The directory last changed five seconds ago.
        set_modified(&config, SystemTime::now() - Duration::from_secs(5));
        assert_eq!(store.load_agents(), AgentsRead::Missing);
    }

    /// Readers that run before every use read the file only when it may
    /// have changed: while its key is the one they last read it at, and it
    /// was modified over two seconds before that read, they reuse the
    /// contents and the parses of their tables. A file modified just now is
    /// read again at every use, and a save is read at once.
    #[test]
    fn an_unchanged_file_is_not_read_again() {
        let good = "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[agents.permissions]\nfiles = \"read\"\nshell = false\nbrowser = false\nspawn = true\n\n[mcp.servers.notes]\ntransport = \"stdio\"\nenabled = true\nexecutable = \"/bin/sh\"\ncwd = \"/tmp\"\n\n[extensions.fake]\nenabled = true\ncommand = \"/bin/sh\"\n";
        let (root, store) = store_with(good);
        let file = root.path().join("config/settings.toml");
        let contents = |store: &SettingsStore| store.recent().contents.clone().unwrap();
        let read_all = |store: &SettingsStore| {
            (
                permissions(&store.load_agents()),
                store.load_mcp().unwrap().servers["notes"].enabled(),
                store.load_extensions().unwrap().0["fake"].enabled,
            )
        };

        // Modified within two seconds of each read, which a time a minute
        // ahead keeps true on a slow machine: each use reads it again.
        set_modified(&file, SystemTime::now() + Duration::from_secs(60));
        assert_eq!(read_all(&store), (research(), true, true));
        let first = contents(&store);
        assert_eq!(permissions(&store.load_agents()), research());
        assert!(!Arc::ptr_eq(&first, &contents(&store)), "read again");

        // Modified long before the read: the first read takes it, and later
        // uses reuse it and their parses.
        set_modified(&file, SystemTime::now() - Duration::from_secs(10));
        assert_eq!(read_all(&store), (research(), true, true));
        let verified = contents(&store);
        for _ in 0..3 {
            assert_eq!(read_all(&store), (research(), true, true));
            let recent = store.recent();
            let reused = recent.contents.as_ref().unwrap();
            assert!(Arc::ptr_eq(&verified, reused), "not read again");
            for parsed_from in [
                &recent.parsed.as_ref().unwrap().0,
                &recent.mcp_parsed.as_ref().unwrap().0,
                &recent.extensions_parsed.as_ref().unwrap().0,
            ] {
                assert!(Arc::ptr_eq(&verified, parsed_from), "parse reused");
            }
        }

        // A save, even one aged at once, is read at the next use.
        edit(
            &root,
            &good
                .replace("shell = false", "shell = true")
                .replace("files = \"read\"", "files = \"read_write\"")
                .replace("enabled = true", "enabled = false"),
        );
        set_modified(&file, SystemTime::now() - Duration::from_secs(10));
        let wider = AgentPermissions {
            files: AgentFileAccess::ReadWrite,
            shell: true,
            ..research()
        };
        assert_eq!(read_all(&store), (wider, false, false));
        assert!(!Arc::ptr_eq(&verified, &contents(&store)));
    }

    #[test]
    fn a_read_that_raced_every_save_keeps_the_last_contents() {
        let mut recent = Recent::default();
        let now = Instant::now();
        assert_eq!(
            held(recent.observe(Err(SettingsError::Conflict), now)),
            "it changed during every read"
        );
        recent.observe(Ok(Some(RESTRICTED.as_bytes().to_vec())), now);
        assert_eq!(
            permissions(&recent.observe(Err(SettingsError::Conflict), now)),
            research()
        );
        assert_eq!(
            held(recent.observe(
                Err(SettingsError::Invalid(
                    "storage must be private and owned by the current user"
                )),
                now
            )),
            "storage must be private and owned by the current user"
        );
    }

    /// Every read during a stream of atomic saves finds one of the saved
    /// tables: a save that replaces the file between the open and the read
    /// is retried, never a hold and never the defaults.
    #[test]
    fn reads_during_atomic_saves_find_a_saved_ceiling() {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let mut settings = crate::Settings::default();
        settings.agents.permissions = research();
        store.initialize(settings).unwrap();
        let no_spawn = AgentPermissions {
            spawn: false,
            ..research()
        };
        let writer = store.clone();
        let saving = std::thread::spawn(move || {
            for save in 0..200 {
                let snapshot = writer.load().unwrap();
                let mut settings = snapshot.settings;
                settings.agents.permissions = if save % 2 == 0 { no_spawn } else { research() };
                writer.update(&snapshot.stamp, settings).unwrap();
            }
        });
        // A store of its own, as each part of the daemon opens.
        let reader = SettingsStore::open(root.path().join("config")).unwrap();
        let mut reads = 0;
        while !saving.is_finished() || reads == 0 {
            let read = reader.load_agents();
            let found = permissions(&read);
            assert!(found == research() || found == no_spawn, "{read:?}");
            reads += 1;
        }
        saving.join().unwrap();
    }

    #[test]
    fn mcp_and_extensions_read_only_their_own_tables() {
        let text = "schema_version = 1\nunknown = 1\n\n[agents.permissions]\nfiles = 3\n\n[mcp.servers.notes]\ntransport = \"stdio\"\nenabled = true\nexecutable = \"/bin/sh\"\ncwd = \"/tmp\"\n\n[extensions.fake]\nenabled = true\ncommand = \"/bin/sh\"\n";
        let mcp: McpSettings = parse_table(text.as_bytes(), "mcp").unwrap();
        assert!(mcp.servers["notes"].enabled());
        let extensions: ExtensionsSettings = parse_table(text.as_bytes(), "extensions").unwrap();
        assert!(extensions.0["fake"].enabled);
        let none: McpSettings = parse_table(b"schema_version = 1\n", "mcp").unwrap();
        assert!(none.servers.is_empty());
        assert!(matches!(
            parse_table::<McpSettings>(b"[mcp]\nother = 2\n", "mcp"),
            Err(SettingsError::UnknownSetting(name)) if name == "other"
        ));
        assert!(parse_table::<McpSettings>(b"[mcp\n", "mcp").is_err());
    }

    /// A key this build does not know inside `[mcp]` or `[extensions]`, or a
    /// file that cannot be read, leaves the last ones that read in force:
    /// no server or extension is added or removed until the file is fixed.
    #[test]
    fn mcp_and_extensions_that_cannot_be_read_keep_the_last_that_did() {
        let good = "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[mcp.servers.notes]\ntransport = \"stdio\"\nenabled = true\nexecutable = \"/bin/sh\"\ncwd = \"/tmp\"\n\n[extensions.fake]\nenabled = true\ncommand = \"/bin/sh\"\n";
        let (root, store) = store_with(good);
        let enabled = |store: &SettingsStore| {
            (
                store.load_mcp().unwrap().servers["notes"].enabled(),
                store.load_extensions().unwrap().0["fake"].enabled,
            )
        };
        assert_eq!(enabled(&store), (true, true));
        for broken in [
            good.replace("enabled = true", "enabled = false\nfuture_field = 1"),
            good.replace("schema_version = 1", "schema_version = 1\nbroken = ["),
        ] {
            edit(&root, &broken);
            assert_eq!(enabled(&store), (true, true), "{broken}");
            let (_root, fresh) = store_with(&broken);
            assert!(fresh.load_mcp().is_err() && fresh.load_extensions().is_err());
        }
        // A table that reads replaces them, including no table at all.
        edit(&root, &good.replace("enabled = true", "enabled = false"));
        assert_eq!(enabled(&store), (false, false));
        edit(
            &root,
            "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n",
        );
        assert!(store.load_mcp().unwrap().servers.is_empty());
        assert!(store.load_extensions().unwrap().0.is_empty());
    }
}
