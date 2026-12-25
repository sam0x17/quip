//! `[tools]`, read on its own before each model request and tool call.
//!
//! Keys and tables elsewhere in the file, known or not, never keep this
//! reader from finding the table, but a file this build cannot read whole
//! never widens it, as for the agent tables: the table such a file holds
//! applies only within the `[tools]` of the last file read whole, or before
//! one, the table the daemon started with. A narrowing applies at once and a
//! widening waits until the file is fixed, so a misspelled `[tool]` header
//! cannot give back a tool that `tools.exclude` turned off.
//!
//! A `[tools]` table this build cannot read, such as one with a misspelled
//! key or a `tools.default` that names a tool other than a built-in one,
//! holds the work that needs it, as does a file with a missing or
//! unsupported `schema_version`: the daemon's permission ceiling reports it
//! as held, by key, never by value, and the table last in force stays so for
//! the tools a chat is offered, so nothing is taken away or given back until
//! the file is fixed. A file a newer Quip saved keeps the table last in force
//! without a hold, as it keeps the agent tables, until the daemon restarts
//! with that Quip. No file means the defaults.

use super::{
    Recent, Schema, SettingsStore, describe, path_in, read_whole, schema, syntax, unknown_setting,
    unreadable,
};
use quip_types::ToolSettings;
use serde::Deserialize;
use std::{sync::Arc, time::Instant};
use toml_edit::Document;

/// What one parse of `[tools]` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Parse {
    /// The table, and whether this build reads the whole file.
    Table { tools: ToolSettings, whole: bool },
    /// A file a newer Quip saved, with its schema version.
    Newer(u32),
    /// What keeps the table from being read, by key or line, never a value.
    Unreadable(String),
}

#[derive(Deserialize)]
struct ToolsOnly {
    #[serde(default)]
    tools: ToolSettings,
}

impl SettingsStore {
    /// The `[tools]` in force, read and validated on its own. No file means
    /// the defaults. A file this build cannot read whole gives its table
    /// within that of the last file read whole, and a file a newer Quip saved
    /// gives the table last in force. `Err` names what keeps the table from
    /// being read, by key or line number, never by value; the table last in
    /// force stays so meanwhile, for the daemon's tool selections.
    pub fn load_tools(&self) -> Result<ToolSettings, String> {
        let mut recent = self.recent();
        let read = self.read_settings(&mut recent);
        let absence = self.absence(&read);
        let contents = match recent.contents(read, Instant::now(), absence) {
            Ok(Some(contents)) => contents,
            Ok(None) => {
                // The defaults are in force, as if a file read whole set them.
                recent.tools_whole = Some(ToolSettings::default());
                recent.tools = Some(ToolSettings::default());
                return Ok(ToolSettings::default());
            }
            Err(error) => return Err(unreadable(&error)),
        };
        let parsed = parsed_tools(&mut recent, contents);
        if !matches!(parsed, Parse::Table { whole: true, .. }) {
            self.invalidate_reviews();
        }
        let read = match parsed {
            Parse::Table { tools, whole: true } => {
                recent.tools_whole = Some(tools.clone());
                Ok(tools)
            }
            Parse::Table {
                tools,
                whole: false,
            } => Ok(within(tools, recent.tools_whole.as_ref())),
            Parse::Newer(_) => recent
                .tools
                .clone()
                .ok_or_else(|| "saved by a newer Quip".to_owned()),
            Parse::Unreadable(keys) => Err(keys),
        };
        if let Ok(tools) = &read {
            recent.tools = Some(tools.clone());
        }
        read
    }

    /// The `[tools]` in force: what [`SettingsStore::load_tools`] reads, or
    /// while it cannot, the table last in force, or before one, the table
    /// the daemon started with.
    pub(crate) fn tools_in_force(&self) -> ToolSettings {
        match self.load_tools() {
            Ok(tools) => tools,
            Err(_) => self.recent().tools.clone().unwrap_or_default(),
        }
    }

    /// Gives the reader the `[tools]` a daemon started with. Until a file is
    /// read whole, it is the most a file read only in part allows, and the
    /// table in force. Reads the file once, so a table that reads now
    /// replaces it.
    pub(crate) fn start_tools_with(&self, tools: ToolSettings) {
        {
            let mut recent = self.recent();
            recent.tools_whole.get_or_insert_with(|| tools.clone());
            recent.tools.get_or_insert(tools);
        }
        let _ = self.load_tools();
    }
}

/// `tools`, allowing nothing `limit` does not: the exclusions of both, and
/// for a root chat only the built-in tools that both start it from. Without
/// a limit it allows nothing: no built-in tool, and every name excluded.
fn within(mut tools: ToolSettings, limit: Option<&ToolSettings>) -> ToolSettings {
    let Some(limit) = limit else {
        return ToolSettings {
            default: Some(Vec::new()),
            exclude: vec!["*".to_owned()],
        };
    };
    match (&tools.default, &limit.default) {
        // The limit starts a root chat from every built-in tool.
        (_, None) => {}
        (None, Some(_)) => tools.default = Some(limit.default_tools()),
        (Some(_), Some(_)) => {
            let allowed = limit.default_tools();
            let mut default = tools.default_tools();
            default.retain(|name| allowed.contains(name));
            tools.default = Some(default);
        }
    }
    for name in &limit.exclude {
        if !tools.exclude.contains(name) {
            tools.exclude.push(name.clone());
        }
    }
    tools
}

/// The parse of `contents`, reused while the contents are those last
/// parsed.
fn parsed_tools(recent: &mut Recent, contents: Arc<[u8]>) -> Parse {
    match &mut recent.tools_parsed {
        Some((parsed_from, parsed)) if *parsed_from == contents => {
            // Later reads of these contents compare by pointer.
            *parsed_from = contents;
            parsed.clone()
        }
        last => {
            let parsed = parse_tools(&contents);
            *last = Some((contents, parsed.clone()));
            parsed
        }
    }
}

/// Reads `[tools]` from the whole document, which skips every other key and
/// table, checks it, and tells whether this build reads the whole file.
/// Names keys or a line number, never a value.
fn parse_tools(bytes: &[u8]) -> Parse {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Parse::Unreadable("not UTF-8".into());
    };
    let document = match Document::parse(text) {
        Ok(document) => document,
        Err(error) => return Parse::Unreadable(syntax(text, error.span())),
    };
    match schema(document.as_table()) {
        Schema::Current => {}
        Schema::Newer(version) => return Parse::Newer(version),
        Schema::Unreadable(keys) => return Parse::Unreadable(keys),
    }
    let tools = match toml_edit::de::from_str::<ToolsOnly>(text) {
        Ok(only) => only.tools,
        Err(error) => {
            let path = error.span().and_then(|span| path_in(text, &span));
            return Parse::Unreadable(match (unknown_setting(error.message()), path) {
                (Some(name), Some(path)) if path.last() == Some(&name) => {
                    format!("{} is unknown", path.join("."))
                }
                (Some(name), _) => format!("tools.{name} is unknown"),
                (None, path) => {
                    let path = path
                        .filter(|path| path.first().is_some_and(|first| first == "tools"))
                        .map_or_else(|| "tools".to_owned(), |path| path.join("."));
                    describe(error.message(), &path)
                }
            });
        }
    };
    if tools.validate().is_err() {
        let default_alone = ToolSettings {
            exclude: Vec::new(),
            ..tools
        };
        return Parse::Unreadable(
            if default_alone.validate().is_err() {
                "tools.default is invalid"
            } else {
                "tools.exclude is invalid"
            }
            .into(),
        );
    }
    Parse::Table {
        whole: read_whole(text).is_ok(),
        tools,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "schema_version = 1\nrevision = 1\n\n[execution]\nmode = \"journal_only\"\n\n[tools]\nexclude = [\"bash\"]\n";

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

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn excluding(names: &[&str]) -> ToolSettings {
        ToolSettings {
            default: None,
            exclude: strings(names),
        }
    }

    fn table(tools: ToolSettings, whole: bool) -> Parse {
        Parse::Table { tools, whole }
    }

    fn cannot_read(keys: &str) -> Parse {
        Parse::Unreadable(keys.to_owned())
    }

    /// `GOOD` with `[tools]` holding `table`, as a file this build reads
    /// whole, or with an unknown top-level key, as one it reads only in
    /// part.
    fn with_tools(table: &str, whole: bool) -> String {
        let text = GOOD.replace("exclude = [\"bash\"]\n", table);
        if whole {
            text
        } else {
            format!("future_switch = true\n{text}")
        }
    }

    #[test]
    fn the_table_reads_on_its_own_whatever_else_the_file_holds() {
        let text = format!(
            "future_switch = true\n{GOOD}\n[agents.permissions]\nfiles = 3\n\n[future_table]\nanything = [1]\n"
        );
        assert_eq!(
            parse_tools(text.as_bytes()),
            table(excluding(&["bash"]), false)
        );
        assert_eq!(
            parse_tools(GOOD.as_bytes()),
            table(excluding(&["bash"]), true)
        );
        let Parse::Table { tools, .. } = parse_tools(b"schema_version = 1\n") else {
            panic!("expected the table");
        };
        assert_eq!(tools, ToolSettings::default());
        let inline = "schema_version = 1\ntools = { default = [\"read\"] }\n";
        let Parse::Table { tools, .. } = parse_tools(inline.as_bytes()) else {
            panic!("expected the table");
        };
        assert_eq!(tools.default, Some(strings(&["read"])));
    }

    /// Each problem is named by key or line, and no value appears.
    #[test]
    fn a_table_that_cannot_be_read_is_named_by_key() {
        for (addition, keys) in [
            ("[tools]\nallow = [\"private\"]\n", "tools.allow is unknown"),
            (
                "[tools]\nexclude = \"private\"\n",
                "tools.exclude is invalid",
            ),
            ("tools = \"private\"\n", "tools is invalid"),
            (
                "[tools]\ndefault = [\"private_tool\"]\n",
                "tools.default is invalid",
            ),
            (
                "[tools]\nexclude = [\" private\"]\n",
                "tools.exclude is invalid",
            ),
            (
                "[tools]\ndefault = [\"read\"]\nexclude = [\"\"]\n",
                "tools.exclude is invalid",
            ),
            // A key that is not a plain name is never shown as typed.
            (
                "[tools]\n\"\\u001b[2Jsecret token: abc\" = 1\n",
                "tools.<key> is invalid",
            ),
            (
                "[tools.\"\\u001b]0;pwned\\u0007\"]\n",
                "tools.<key> is invalid",
            ),
        ] {
            let text = format!("schema_version = 1\n{addition}");
            assert_eq!(parse_tools(text.as_bytes()), cannot_read(keys), "{text}");
        }
        assert_eq!(
            parse_tools(b"schema_version = 1\nbroken = [\n"),
            cannot_read("invalid TOML at line 2")
        );
        assert_eq!(
            parse_tools(b"schema_version = 1\xff\n"),
            cannot_read("not UTF-8")
        );
    }

    /// A file without a version this build reads holds, as it does for the
    /// agent tables; a file a newer Quip saved is not read here at all, so a
    /// key it added cannot hold the work or change the tools.
    #[test]
    fn the_schema_version_decides_whether_the_table_is_read() {
        assert_eq!(
            parse_tools(b"revision = 1\n[tools]\nexclude = [\"bash\"]\n"),
            cannot_read("schema_version is missing")
        );
        assert_eq!(
            parse_tools(b"schema_version = 0\n"),
            cannot_read("schema_version 0 is unsupported")
        );
        assert_eq!(
            parse_tools(b"schema_version = 2\n[tools]\nallow = [\"read\"]\n"),
            Parse::Newer(2)
        );
    }

    /// While the table cannot be read, the last one in force stays so, and
    /// before one, the table the daemon started with. A table that reads
    /// replaces it, and no file means the defaults.
    #[test]
    fn a_table_that_cannot_be_read_keeps_the_last_one_in_force() {
        let (root, store) = store_with(GOOD);
        assert_eq!(store.load_tools(), Ok(excluding(&["bash"])));
        let broken = GOOD.replace("exclude", "excluded");
        edit(&root, &broken);
        assert_eq!(
            store.load_tools(),
            Err("tools.excluded is unknown".to_owned())
        );
        assert_eq!(store.tools_in_force(), excluding(&["bash"]));

        let (_root, fresh) = store_with(&broken);
        assert_eq!(fresh.tools_in_force(), ToolSettings::default());
        let (_root, started) = store_with(&broken);
        started.start_tools_with(excluding(&["edit"]));
        assert_eq!(started.tools_in_force(), excluding(&["edit"]));
        // A table read at startup replaces the startup table.
        let (root, started) = store_with(GOOD);
        started.start_tools_with(excluding(&["edit"]));
        edit(&root, &broken);
        assert_eq!(started.tools_in_force(), excluding(&["bash"]));

        edit(&root, &GOOD.replace("bash", "grep"));
        assert_eq!(started.tools_in_force(), excluding(&["grep"]));
        std::fs::remove_file(root.path().join("config/settings.toml")).unwrap();
        // The directory changed just now, so the file counts as gone once
        // it has been for a second.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(started.load_tools(), Ok(ToolSettings::default()));
    }

    /// The review's case: a hand edit that renames or misspells `[tools]`
    /// leaves a file this build cannot read whole, whose rest reads as no
    /// exclusion. None of them gives back the excluded tool, and the
    /// exclusion applies again once the file reads whole.
    #[test]
    fn a_file_read_in_part_never_widens_the_table() {
        let (root, store) = store_with(GOOD);
        assert_eq!(store.load_tools(), Ok(excluding(&["bash"])));
        for typo in [
            GOOD.replace("[tools]", "[tool]"),
            GOOD.replace("[tools]", "[Tools]"),
            format!(
                "tools_typo = 1\n{}",
                GOOD.replace("[tools]\nexclude = [\"bash\"]\n", "")
            ),
        ] {
            assert!(crate::Settings::from_toml(&typo).is_err(), "{typo}");
            edit(&root, &typo);
            assert_eq!(store.load_tools(), Ok(excluding(&["bash"])), "{typo}");
            assert_eq!(store.tools_in_force(), excluding(&["bash"]), "{typo}");
        }
        // Fixed without the exclusion: the file reads whole, and it applies.
        edit(&root, &with_tools("", true));
        assert_eq!(store.load_tools(), Ok(ToolSettings::default()));
    }

    /// In a file read in part, a narrowing applies at once: its exclusions
    /// join those of the last file read whole, and a root chat starts only
    /// from the built-in tools both start it from.
    #[test]
    fn narrowings_apply_at_once_and_widenings_wait_for_a_file_read_whole() {
        let (root, store) = store_with(&with_tools(
            "default = [\"read\", \"grep\", \"bash\"]\nexclude = [\"mcp__*\"]\n",
            true,
        ));
        let whole = store.load_tools().unwrap();
        assert_eq!(whole.default_tools(), ["read", "grep", "bash"]);

        for (table, default, exclude) in [
            // Narrower on both keys.
            (
                "default = [\"grep\", \"read\"]\nexclude = [\"mcp__*\", \"ext__*\"]\n",
                &["grep", "read"][..],
                &["mcp__*", "ext__*"][..],
            ),
            // Wider on both: neither widening applies.
            (
                "default = [\"read\", \"grep\", \"bash\", \"edit\"]\n",
                &["read", "grep", "bash"],
                &["mcp__*"],
            ),
            // No table: the last file read whole's.
            ("", &["read", "grep", "bash"], &["mcp__*"]),
            // Modifiers resolve before they are compared.
            ("default = [\"-bash\"]\n", &["read", "grep"], &["mcp__*"]),
        ] {
            edit(&root, &with_tools(table, false));
            let found = store.load_tools().unwrap();
            assert_eq!(found.default, Some(strings(default)), "{table}");
            assert_eq!(found.exclude, strings(exclude), "{table}");
        }

        // Without `tools.default` on either side, every built-in tool stays,
        // including those a later Quip adds.
        edit(&root, &with_tools("exclude = [\"bash\"]\n", true));
        assert_eq!(store.load_tools(), Ok(excluding(&["bash"])));
        edit(&root, &with_tools("exclude = [\"edit\"]\n", false));
        assert_eq!(store.load_tools(), Ok(excluding(&["edit", "bash"])));
    }

    /// Before any file is read whole, a file read in part is bounded by the
    /// table the daemon started with, or without one, allows nothing.
    #[test]
    fn before_a_file_is_read_whole_the_startup_table_bounds_it() {
        let part = with_tools("exclude = [\"bash\"]\n", false);
        let (_root, fresh) = store_with(&part);
        assert_eq!(
            fresh.load_tools(),
            Ok(ToolSettings {
                default: Some(Vec::new()),
                exclude: strings(&["*"]),
            })
        );
        let (_root, started) = store_with(&part);
        started.start_tools_with(excluding(&["edit"]));
        assert_eq!(started.load_tools(), Ok(excluding(&["bash", "edit"])));
        // A file read whole replaces the startup table.
        let (root, started) = store_with(&with_tools("", true));
        started.start_tools_with(excluding(&["edit"]));
        edit(&root, &part);
        assert_eq!(started.load_tools(), Ok(excluding(&["bash"])));
    }

    /// A file a newer Quip saved keeps the table last in force, without a
    /// hold, whatever its `[tools]` holds. Before one was in force, it holds.
    #[test]
    fn a_newer_schema_keeps_the_table_last_in_force() {
        let (root, store) = store_with(GOOD);
        assert_eq!(store.load_tools(), Ok(excluding(&["bash"])));
        for newer in [
            "schema_version = 2\nrevision = 2\n\n[tools]\nallow = [\"read\"]\n",
            "schema_version = 2\nrevision = 2\n",
        ] {
            edit(&root, newer);
            assert_eq!(store.load_tools(), Ok(excluding(&["bash"])), "{newer}");
        }
        let newer = "schema_version = 2\n[tools]\nexclude = [\"edit\"]\n";
        let (_root, fresh) = store_with(newer);
        assert_eq!(fresh.load_tools(), Err("saved by a newer Quip".to_owned()));
        let (_root, started) = store_with(newer);
        started.start_tools_with(excluding(&["grep"]));
        assert_eq!(started.load_tools(), Ok(excluding(&["grep"])));
    }
}
