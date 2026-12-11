//! Keybinding files: `<config>/keybindings.toml` or `<config>/keybindings.json`, else the compatible
//! `<agent dir>/keybindings.json`. Each maps action IDs to a key or a list of keys, as the upstream
//! `KeybindingsManager.loadFromFile` reads them, and Quip reports what upstream silently ignores.

use super::{Action, KeyId};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// The largest keybinding file Quip reads.
pub(crate) const MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Toml,
    Json,
}

/// The keybinding file in use, and what else was found next to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Located {
    pub source: Option<(PathBuf, Format)>,
    /// Both of Quip's files exist; the TOML file is used and the JSON file ignored.
    pub ignored_json: bool,
}

/// Find the keybinding file. The first that exists wins, and files are never merged:
/// `<config>/keybindings.toml`, `<config>/keybindings.json`, then the compatible
/// `<agent dir>/keybindings.json` as the whole configuration.
pub(crate) fn locate(config: &Path, compat_agent_dir: Option<&Path>) -> Located {
    let exists = |path: &Path| fs::metadata(path).is_ok();
    let toml = config.join("keybindings.toml");
    let json = config.join("keybindings.json");
    if exists(&toml) {
        let ignored_json = exists(&json);
        return Located {
            source: Some((toml, Format::Toml)),
            ignored_json,
        };
    }
    let source = [
        Some(json),
        compat_agent_dir.map(|dir| dir.join("keybindings.json")),
    ]
    .into_iter()
    .flatten()
    .find(|path| exists(path))
    .map(|path| (path, Format::Json));
    Located {
        source,
        ignored_json: false,
    }
}

/// The warning when both of Quip's keybinding files exist.
pub(crate) const IGNORED_JSON: &str = "Ignoring keybindings.json because keybindings.toml exists.";

/// What a keybinding file sets: each action's keys, and an issue for each entry it ignores.
#[derive(Clone, Debug, Default)]
pub(crate) struct Bindings {
    pub overrides: Vec<(Action, Vec<KeyId>)>,
    pub issues: Vec<String>,
}

/// Read a keybinding file: at most 256 KiB of UTF-8, with a leading byte order mark ignored.
/// An error means the file could not be read or parsed at all. Anything but a regular file
/// (after symlinks) is refused before it is opened, since opening a FIFO or a terminal can block.
pub(crate) fn read(path: &Path, format: Format) -> Result<Bindings, String> {
    if !fs::metadata(path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("keybindings file is not a regular file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("keybindings file exceeds 256 KiB".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "keybindings file is not UTF-8".to_owned())?;
    parse(&text, format)
}

/// Parse a keybinding document. A leading byte order mark is ignored.
pub(crate) fn parse(text: &str, format: Format) -> Result<Bindings, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let entries = match format {
        Format::Json => json_entries(text)?,
        Format::Toml => toml_entries(text)?,
    };
    Ok(resolve(entries))
}

/// An entry's value: a key, a list of keys, or anything else.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Keys(Vec<String>),
    Other,
}

/// Entries in file order. A name given twice keeps its first position and its last value, as
/// JSON objects do.
#[derive(Default)]
struct Entries {
    list: Vec<(String, Value)>,
    /// Each name's position in `list`.
    positions: HashMap<String, usize>,
}

impl Entries {
    fn insert(&mut self, name: String, value: Value) {
        match self.positions.get(&name) {
            Some(&position) => self.list[position].1 = value,
            None => {
                self.positions.insert(name.clone(), self.list.len());
                self.list.push((name, value));
            }
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.positions.contains_key(name)
    }
}

fn json_entries(text: &str) -> Result<Entries, String> {
    let serde_json::Value::Object(object) =
        serde_json::from_str(text).map_err(|error: serde_json::Error| error.to_string())?
    else {
        let start = text.len() - text.trim_start_matches([' ', '\t', '\n', '\r']).len();
        let (line, column) = position(text, start);
        return Err(format!("expected an object at line {line} column {column}"));
    };
    let mut entries = Entries::default();
    for (name, value) in object {
        let value = match value {
            serde_json::Value::String(key) => Value::Keys(vec![key]),
            serde_json::Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    serde_json::Value::String(key) => Some(key),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .map_or(Value::Other, Value::Keys),
            _ => Value::Other,
        };
        entries.insert(name, value);
    }
    Ok(entries)
}

/// TOML keys may be flat and quoted (`"app.session.new" = "ctrl+n"`) or nested tables; nested
/// keys are joined with `.`. A path that is both a key and a table is not a key.
fn toml_entries(text: &str) -> Result<Entries, String> {
    let document: toml_edit::DocumentMut =
        text.parse().map_err(|error: toml_edit::TomlError| {
            let message = error.message().trim().replace('\n', "; ");
            match error.span() {
                Some(span) => {
                    let (line, column) = position(text, span.start);
                    format!("{message} at line {line} column {column}")
                }
                None => message,
            }
        })?;
    let mut entries = Entries::default();
    let mut tables = Vec::new();
    flatten("", document.as_table(), &mut entries, &mut tables);
    // A leaf's path is also a table's when a table has that path or another leaf's path
    // continues it after a dot.
    let mut table_paths: HashSet<&str> = tables.iter().map(String::as_str).collect();
    for (name, _) in &entries.list {
        table_paths.extend(name.match_indices('.').map(|(dot, _)| &name[..dot]));
    }
    let both: Vec<usize> = entries
        .list
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| table_paths.contains(name.as_str()))
        .map(|(index, _)| index)
        .collect();
    for index in both {
        entries.list[index].1 = Value::Other;
    }
    Ok(entries)
}

fn flatten(
    prefix: &str,
    table: &dyn toml_edit::TableLike,
    entries: &mut Entries,
    tables: &mut Vec<String>,
) {
    for (key, item) in table.iter() {
        let path = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        if let Some(table) = item.as_table_like() {
            flatten(&path, table, entries, tables);
            tables.push(path);
            continue;
        }
        let value = match item {
            toml_edit::Item::None => continue,
            toml_edit::Item::Value(toml_edit::Value::String(key)) => {
                Value::Keys(vec![key.value().clone()])
            }
            toml_edit::Item::Value(toml_edit::Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map_or(Value::Other, Value::Keys),
            _ => Value::Other,
        };
        entries.insert(path, value);
    }
}

/// The 1-based line and column of a byte offset, counting characters.
fn position(text: &str, offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

/// The upstream resolution, with an issue for each entry upstream ignores:
/// - `$schema` is ignored;
/// - a legacy name stands for its action unless the file also names the action's ID;
/// - an unknown name, a value that is not a key or a list of keys, or a key that fails the
///   grammar leaves the action at its default.
fn resolve(entries: Entries) -> Bindings {
    let mut bindings = Bindings::default();
    for (name, value) in &entries.list {
        if name == "$schema" {
            continue;
        }
        let action = match Action::from_id(name) {
            Some(action) => action,
            None => match Action::from_legacy_name(name) {
                Some(action) if entries.contains(action.id()) => continue,
                Some(action) => action,
                None => {
                    bindings
                        .issues
                        .push(format!("{name:?}: unknown keybinding action"));
                    continue;
                }
            },
        };
        let Value::Keys(texts) = value else {
            bindings.issues.push(format!(
                "{name:?}: expected a key or a list of keys; using the default"
            ));
            continue;
        };
        match texts
            .iter()
            .map(|text| KeyId::parse(text).map_err(|_| text))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(keys) => bindings.overrides.push((action, keys)),
            Err(text) => bindings
                .issues
                .push(format!("{name:?}: invalid key {text:?}; using the default")),
        }
    }
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{Keymap, Platform};

    fn bindings(text: &str, format: Format) -> Bindings {
        parse(text, format).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    fn keys(bindings: &Bindings) -> Vec<(&'static str, Vec<&str>)> {
        bindings
            .overrides
            .iter()
            .map(|(action, keys)| (action.id(), keys.iter().map(KeyId::raw).collect()))
            .collect()
    }

    #[test]
    fn reads_flat_and_nested_toml() {
        let read = bindings(
            r#"
"$schema" = "ignored"
"app.session.new" = "ctrl+shift+n"
"tui.altScreen.pageUp" = []

[app.session]
tree = ["ctrl+shift+t", "alt+shift+t"]

[tui]
editor = { undo = "alt+z" }
"#,
            Format::Toml,
        );
        assert_eq!(
            keys(&read),
            [
                ("app.session.new", vec!["ctrl+shift+n"]),
                ("tui.altScreen.pageUp", vec![]),
                ("app.session.tree", vec!["ctrl+shift+t", "alt+shift+t"]),
                ("tui.editor.undo", vec!["alt+z"]),
            ]
        );
        assert!(read.issues.is_empty(), "{:?}", read.issues);
    }

    #[test]
    fn reads_compatible_json_with_a_byte_order_mark() {
        let read = bindings(
            "\u{feff}{\"$schema\": \"https://example.invalid/keybindings.schema.json\", \
             \"app.model.select\": \"alt+l\", \"app.interrupt\": [\"escape\", \"alt+c\"]}",
            Format::Json,
        );
        assert_eq!(
            keys(&read),
            [
                ("app.model.select", vec!["alt+l"]),
                ("app.interrupt", vec!["escape", "alt+c"]),
            ]
        );
        assert!(read.issues.is_empty());
        // One byte order mark is ignored, as the upstream stripBom does; a second is not.
        assert!(parse("\u{feff}\u{feff}{}", Format::Json).is_err());
        assert!(parse("\u{feff}\"a\" = \"b\"", Format::Toml).is_ok());
    }

    #[test]
    fn legacy_names_yield_to_action_ids() {
        for format in [Format::Json, Format::Toml] {
            let document = |pairs: &str| match format {
                Format::Json => format!("{{{pairs}}}"),
                Format::Toml => pairs.replace(", ", "\n").replace(": ", " = "),
            };
            let legacy = bindings(
                &document(r#""cursorUp": "ctrl+u", "newSession": "ctrl+shift+n""#),
                format,
            );
            assert_eq!(
                keys(&legacy),
                [
                    ("tui.editor.cursorUp", vec!["ctrl+u"]),
                    ("app.session.new", vec!["ctrl+shift+n"]),
                ]
            );
            for pairs in [
                r#""cursorUp": "ctrl+u", "tui.editor.cursorUp": "ctrl+k""#,
                r#""tui.editor.cursorUp": "ctrl+k", "cursorUp": "ctrl+u""#,
            ] {
                let both = bindings(&document(pairs), format);
                assert_eq!(keys(&both), [("tui.editor.cursorUp", vec!["ctrl+k"])]);
                assert!(both.issues.is_empty());
            }
            // The ID wins even when its value is unusable.
            let invalid = bindings(
                &document(r#""tui.editor.cursorUp": "Up", "cursorUp": "ctrl+u""#),
                format,
            );
            assert!(invalid.overrides.is_empty());
            assert_eq!(
                invalid.issues,
                [r#""tui.editor.cursorUp": invalid key "Up"; using the default"#]
            );
        }
    }

    #[test]
    fn reports_entries_upstream_ignores() {
        let read = bindings(
            r#"{
                "app.sesion.new": "ctrl+n",
                "app.interrupt": 5,
                "app.clear": ["ctrl+c", 1],
                "app.exit": [["ctrl+d"]],
                "app.suspend": "Ctrl+Z",
                "app.model.select": ["ctrl+l", ""],
                "app.tools.expand": "ctrl+e"
            }"#,
            Format::Json,
        );
        assert_eq!(keys(&read), [("app.tools.expand", vec!["ctrl+e"])]);
        assert_eq!(
            read.issues,
            [
                r#""app.sesion.new": unknown keybinding action"#,
                r#""app.interrupt": expected a key or a list of keys; using the default"#,
                r#""app.clear": expected a key or a list of keys; using the default"#,
                r#""app.exit": expected a key or a list of keys; using the default"#,
                r#""app.suspend": invalid key "Ctrl+Z"; using the default"#,
                r#""app.model.select": invalid key ""; using the default"#,
            ]
        );
        let toml = bindings(
            "\"app.interrupt\" = 5\n\"app.clear\" = true\n[[app.exit]]\nkey = \"x\"\n",
            Format::Toml,
        );
        assert!(toml.overrides.is_empty());
        assert_eq!(
            toml.issues,
            [
                r#""app.interrupt": expected a key or a list of keys; using the default"#,
                r#""app.clear": expected a key or a list of keys; using the default"#,
                r#""app.exit": expected a key or a list of keys; using the default"#,
            ]
        );
    }

    #[test]
    fn a_toml_path_that_is_also_a_table_is_not_a_key() {
        let read = bindings(
            "\"app.exit\" = \"ctrl+q\"\n\"app.model.select\" = \"alt+l\"\n\
             [app.exit]\nnow = \"ctrl+w\"\n",
            Format::Toml,
        );
        assert_eq!(keys(&read), [("app.model.select", vec!["alt+l"])]);
        assert_eq!(
            read.issues,
            [
                r#""app.exit": expected a key or a list of keys; using the default"#,
                r#""app.exit.now": unknown keybinding action"#,
            ]
        );
        // A quoted key that continues another key's path makes that key a table as well.
        let flat = bindings(
            "\"app.exit.now\" = \"ctrl+w\"\n\"app.exit\" = \"ctrl+q\"\n\"app.exits\" = \"x\"\n",
            Format::Toml,
        );
        assert!(flat.overrides.is_empty());
        assert_eq!(
            flat.issues,
            [
                r#""app.exit.now": unknown keybinding action"#,
                r#""app.exit": expected a key or a list of keys; using the default"#,
                r#""app.exits": unknown keybinding action"#,
            ]
        );
    }

    #[test]
    fn empty_lists_unbind_and_repeated_entries_keep_the_last() {
        let read = bindings(
            r#"{"app.interrupt": [], "app.exit": "ctrl+q", "app.exit": "ctrl+w"}"#,
            Format::Json,
        );
        assert_eq!(
            keys(&read),
            [("app.interrupt", vec![]), ("app.exit", vec!["ctrl+w"])]
        );
        let toml = bindings(
            "\"app.exit\" = \"ctrl+q\"\n[app]\nexit = \"ctrl+w\"\n",
            Format::Toml,
        );
        assert_eq!(keys(&toml), [("app.exit", vec!["ctrl+w"])]);
        let keymap = Keymap::new(
            Platform::default(),
            bindings(
                r#"{"app.interrupt": ["escape", "alt+c", "escape"]}"#,
                Format::Json,
            )
            .overrides,
        );
        let interrupt: Vec<_> = keymap
            .keys(Action::AppInterrupt)
            .iter()
            .map(KeyId::raw)
            .collect();
        assert_eq!(interrupt, ["escape", "alt+c"]);
    }

    #[test]
    fn parse_errors_give_the_line_and_column() {
        assert_eq!(
            parse("{\n  \"app.exit\": \"ctrl+q\",\n}", Format::Json).unwrap_err(),
            "trailing comma at line 3 column 1"
        );
        assert_eq!(
            parse("\n  [\"ctrl+x\"]", Format::Json).unwrap_err(),
            "expected an object at line 2 column 3"
        );
        assert_eq!(
            parse("null", Format::Json).unwrap_err(),
            "expected an object at line 1 column 1"
        );
        assert_eq!(
            parse(
                "\"app.exit\" = \"ctrl+q\"\n\"app.clear\" = \n",
                Format::Toml
            )
            .unwrap_err(),
            "string values must be quoted, expected literal string at line 2 column 15"
        );
        let toml = parse("[app\n", Format::Toml).unwrap_err();
        assert!(toml.contains(" at line 1 column "), "{toml}");
    }

    #[test]
    fn reads_files_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keybindings.json");
        let padded = format!(
            "{{\"app.exit\": \"ctrl+q\"{}}}",
            " ".repeat(MAX_BYTES as usize - 22)
        );
        assert_eq!(padded.len() as u64, MAX_BYTES);
        fs::write(&path, &padded).unwrap();
        assert_eq!(
            keys(&read(&path, Format::Json).unwrap()),
            [("app.exit", vec!["ctrl+q"])]
        );
        fs::write(&path, format!("{padded} ")).unwrap();
        assert_eq!(
            read(&path, Format::Json).unwrap_err(),
            "keybindings file exceeds 256 KiB"
        );
        fs::write(&path, b"{\"app.exit\": \"\xff\"}").unwrap();
        assert_eq!(
            read(&path, Format::Json).unwrap_err(),
            "keybindings file is not UTF-8"
        );
        assert!(read(&dir.path().join("missing.json"), Format::Json).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_files_that_are_not_regular_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo.json");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let device = dir.path().join("device.json");
        std::os::unix::fs::symlink("/dev/null", &device).unwrap();
        let directory = dir.path().join("directory.toml");
        fs::create_dir(&directory).unwrap();
        for (path, format) in [
            (fifo, Format::Json),
            (device, Format::Json),
            (directory, Format::Toml),
        ] {
            // Opening a FIFO for reading waits for a writer, so read on another thread.
            let (sender, receiver) = std::sync::mpsc::channel();
            let label = path.display().to_string();
            std::thread::spawn(move || sender.send(read(&path, format).map(|_| ())));
            let result = receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("reading {label} blocked"));
            assert_eq!(
                result,
                Err("keybindings file is not a regular file".to_owned()),
                "{label}"
            );
        }
    }

    #[test]
    fn locates_the_toml_file_then_json_then_the_compatible_file() {
        let config = tempfile::tempdir().unwrap();
        let agent_dir = tempfile::tempdir().unwrap();
        let config_path = config.path();
        assert_eq!(
            locate(config_path, Some(agent_dir.path())),
            Located::default()
        );

        let compat_file = agent_dir.path().join("keybindings.json");
        fs::write(&compat_file, "{}").unwrap();
        assert_eq!(
            locate(config_path, Some(agent_dir.path())).source,
            Some((compat_file.clone(), Format::Json))
        );
        assert_eq!(locate(config_path, None), Located::default());

        let json = config_path.join("keybindings.json");
        fs::write(&json, "{}").unwrap();
        assert_eq!(
            locate(config_path, Some(agent_dir.path())),
            Located {
                source: Some((json.clone(), Format::Json)),
                ignored_json: false,
            }
        );

        let toml = config_path.join("keybindings.toml");
        fs::write(&toml, "").unwrap();
        assert_eq!(
            locate(config_path, Some(agent_dir.path())),
            Located {
                source: Some((toml.clone(), Format::Toml)),
                ignored_json: true,
            }
        );
        fs::remove_file(&json).unwrap();
        assert_eq!(
            locate(config_path, Some(agent_dir.path())),
            Located {
                source: Some((toml, Format::Toml)),
                ignored_json: false,
            }
        );
    }
}
