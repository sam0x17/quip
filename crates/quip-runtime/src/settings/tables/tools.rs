//! `[tools]`, read on its own before each model request and tool call.
//!
//! Keys and tables elsewhere in the file, known or not, never change what
//! this reader finds. A `[tools]` table this build cannot read, such as one
//! with a misspelled key or a `tools.default` that names a tool other than a
//! built-in one, holds the work that needs it: the daemon's permission
//! ceiling reports it as held, by key, never by value, and the table last
//! read stays in force for the tools a chat is offered, so nothing is taken
//! away or given back until the file is fixed. No file means the defaults.

use super::{Recent, SettingsStore, describe, path_in, syntax, unknown_setting, unreadable};
use quip_types::ToolSettings;
use serde::Deserialize;
use std::{sync::Arc, time::Instant};
use toml_edit::Document;

/// One parse of `[tools]`: the table, or what keeps it from being read.
pub(super) type Parse = Result<ToolSettings, String>;

#[derive(Deserialize)]
struct ToolsOnly {
    #[serde(default)]
    tools: ToolSettings,
}

impl SettingsStore {
    /// The `[tools]` table, read and validated on its own. No file means the
    /// defaults. `Err` names what keeps the table from being read, by key or
    /// line number, never by value; the table last read stays in force
    /// meanwhile, for the daemon's tool selections.
    pub fn load_tools(&self) -> Result<ToolSettings, String> {
        let mut recent = self.recent();
        let read = self.read_settings(&mut recent);
        let absent_for = self.absent_for(&read);
        let contents = match recent.contents(read, Instant::now(), absent_for) {
            Ok(Some(contents)) => contents,
            Ok(None) => {
                recent.tools = Some(ToolSettings::default());
                return Ok(ToolSettings::default());
            }
            Err(error) => return Err(unreadable(&error)),
        };
        let parsed = parsed_tools(&mut recent, contents);
        if let Ok(tools) = &parsed {
            recent.tools = Some(tools.clone());
        }
        parsed
    }

    /// The `[tools]` in force: what [`SettingsStore::load_tools`] reads, or
    /// while it cannot, the table last read, or before one, the table the
    /// daemon started with.
    pub(crate) fn tools_in_force(&self) -> ToolSettings {
        match self.load_tools() {
            Ok(tools) => tools,
            Err(_) => self.recent().tools.clone().unwrap_or_default(),
        }
    }

    /// Gives the reader the `[tools]` a daemon started with, in force until
    /// a table reads, and reads the file once, so a table that reads now
    /// replaces it.
    pub(crate) fn start_tools_with(&self, tools: ToolSettings) {
        self.recent().tools.get_or_insert(tools);
        let _ = self.load_tools();
    }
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
/// table, and checks it. Names keys or a line number, never a value.
fn parse_tools(bytes: &[u8]) -> Parse {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8".to_owned())?;
    let tools = match toml_edit::de::from_str::<ToolsOnly>(text) {
        Ok(only) => only.tools,
        Err(error) => {
            if let Err(invalid) = Document::parse(text) {
                return Err(syntax(text, invalid.span()));
            }
            let path = error.span().and_then(|span| path_in(text, &span));
            return Err(match (unknown_setting(error.message()), path) {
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
        return Err(if default_alone.validate().is_err() {
            "tools.default is invalid"
        } else {
            "tools.exclude is invalid"
        }
        .into());
    }
    Ok(tools)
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

    fn excluding(names: &[&str]) -> ToolSettings {
        ToolSettings {
            default: None,
            exclude: names.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn the_table_reads_on_its_own_whatever_else_the_file_holds() {
        let text = format!(
            "future_switch = true\n{GOOD}\n[agents.permissions]\nfiles = 3\n\n[future_table]\nanything = [1]\n"
        );
        assert_eq!(parse_tools(text.as_bytes()), Ok(excluding(&["bash"])));
        assert_eq!(
            parse_tools(b"schema_version = 1\n"),
            Ok(ToolSettings::default())
        );
        let inline = "schema_version = 1\ntools = { default = [\"read\"] }\n";
        assert_eq!(
            parse_tools(inline.as_bytes()).unwrap().default,
            Some(vec!["read".to_owned()])
        );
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
            assert_eq!(parse_tools(text.as_bytes()), Err(keys.to_owned()), "{text}");
        }
        assert_eq!(
            parse_tools(b"schema_version = 1\nbroken = [\n"),
            Err("invalid TOML at line 2".to_owned())
        );
        assert_eq!(
            parse_tools(b"schema_version = 1\xff\n"),
            Err("not UTF-8".to_owned())
        );
    }

    /// While the table cannot be read, the last one that did stays in
    /// force, and before one, the table the daemon started with. A table
    /// that reads replaces it, and no file means the defaults.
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
}
