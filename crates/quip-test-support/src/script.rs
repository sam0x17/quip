//! Generated POSIX shell fakes: the parts that
//! [`StdioScript`](crate::mcp::StdioScript) and
//! [`ExtensionScript`](crate::extension::ExtensionScript) share, and readers
//! for the files they write.
//!
//! Stdio fakes are shell scripts rather than re-executed test binaries:
//! libtest writes to standard output before a helper's body runs, which would
//! corrupt a line protocol on that stream. The scripts use only shell
//! built-ins plus `/usr/bin/env` and `/bin/sleep`, so they work with the
//! cleared environment that Quip gives MCP servers and extensions, where
//! `PATH` may be unset.

use crate::ledger::shell_quote;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::ErrorKind,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

/// The interpreter of every generated fake.
pub const SHELL: &str = "/bin/sh";

/// The exit status of a fake whose start conditions (arguments and required
/// or forbidden variables) do not hold. It exits before reading any input.
pub const START_REFUSED: i32 = 97;

/// Every PID a fake appended to `path`, in the order the processes started.
/// Empty if none started.
pub fn pids(path: &Path) -> Vec<u32> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("cannot read PID file {path:?}: {error}"),
    };
    text.lines()
        .map(|line| {
            line.parse()
                .unwrap_or_else(|_| panic!("PID file {path:?} holds {line:?}"))
        })
        .collect()
}

/// The environment a fake recorded with `env -0` when it last started, by
/// name. It includes what the shell itself exports, such as `PWD`, `SHLVL`
/// and `_`. Panics if the file is missing or malformed.
pub fn environment(path: &Path) -> BTreeMap<OsString, OsString> {
    let bytes = fs::read(path)
        .unwrap_or_else(|error| panic!("cannot read environment dump {path:?}: {error}"));
    let mut variables = BTreeMap::new();
    for entry in bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let separator = entry
            .iter()
            .position(|byte| *byte == b'=')
            .unwrap_or_else(|| {
                panic!(
                    "environment dump {path:?} has an entry without '=': {:?}",
                    String::from_utf8_lossy(entry)
                )
            });
        variables.insert(
            OsString::from_vec(entry[..separator].to_vec()),
            OsString::from_vec(entry[separator + 1..].to_vec()),
        );
    }
    variables
}

/// Start conditions and records that every generated fake supports.
#[derive(Clone, Debug, Default)]
pub(crate) struct Common {
    args: Vec<String>,
    required: Vec<(String, String)>,
    forbidden: Vec<String>,
    pid_file: Option<PathBuf>,
    env_dump: Option<PathBuf>,
    ledger: Option<PathBuf>,
    ledger_tag: Option<String>,
}

impl Common {
    pub(crate) fn arg(&mut self, value: &str) {
        self.args.push(value.into());
    }

    pub(crate) fn require_env(&mut self, name: &str, value: &str) {
        identifier(name);
        self.required.push((name.into(), value.into()));
    }

    pub(crate) fn forbid_env(&mut self, name: &str) {
        identifier(name);
        self.forbidden.push(name.into());
    }

    pub(crate) fn pid_file(&mut self, path: PathBuf) {
        self.pid_file = Some(path);
    }

    pub(crate) fn env_dump(&mut self, path: PathBuf) {
        self.env_dump = Some(path);
    }

    pub(crate) fn ledger(&mut self, path: PathBuf) {
        self.ledger = Some(path);
    }

    pub(crate) fn ledger_tag(&mut self, variable: &str) {
        identifier(variable);
        self.ledger_tag = Some(variable.into());
    }

    /// Records the PID and environment, then checks the start conditions.
    pub(crate) fn preamble(&self) -> String {
        let mut script = String::new();
        if let Some(path) = &self.pid_file {
            script += &format!("printf '%s\\n' \"$$\" >> {}\n", path_word(path));
        }
        if let Some(path) = &self.env_dump {
            script += &format!("/usr/bin/env -0 > {}\n", path_word(path));
        }
        script += &format!(
            "[ \"$#\" -eq {} ] || exit {START_REFUSED}\n",
            self.args.len()
        );
        for (index, value) in self.args.iter().enumerate() {
            script += &format!(
                "[ \"${{{}}}\" = {} ] || exit {START_REFUSED}\n",
                index + 1,
                shell_quote(value)
            );
        }
        for (name, value) in &self.required {
            script += &format!(
                "[ \"${{{name}+set}}\" = set ] && [ \"${name}\" = {} ] || exit {START_REFUSED}\n",
                shell_quote(value)
            );
        }
        for name in &self.forbidden {
            script += &format!("[ -z \"${{{name}+set}}\" ] || exit {START_REFUSED}\n");
        }
        script
    }

    /// A line that appends `entry`, a shell word, to the ledger, followed by
    /// the tag variable's value when one is set.
    pub(crate) fn record(&self, entry: &str) -> String {
        let Some(ledger) = &self.ledger else {
            return String::new();
        };
        match &self.ledger_tag {
            Some(tag) => format!(
                "printf '%s %s\\n' {entry} \"${{{tag}-}}\" >> {}\n",
                path_word(ledger)
            ),
            None => format!("printf '%s\\n' {entry} >> {}\n", path_word(ledger)),
        }
    }

    /// `/bin/sh -c SCRIPT NAME ARGS...`.
    pub(crate) fn command(&self, name: &str, script: String) -> (PathBuf, Vec<String>) {
        let mut args = vec!["-c".to_owned(), script, name.to_owned()];
        args.extend(self.args.iter().cloned());
        (PathBuf::from(SHELL), args)
    }
}

/// Reads the numeric `"id"` of the current input line into `id`, or empties
/// it when the line has none. Every protocol these fakes speak puts the
/// request's own ID before any nested `"id"` key.
pub(crate) const READ_ID: &str = r#"case $line in
  *'"id":'*) id=${line#*\"id\":}; id=${id%%[!0-9]*} ;;
  *) id= ;;
esac
"#;

/// A line that prints `fields`, a JSON object, with `"id": $id` added as its
/// first member.
pub(crate) fn print_with_id(fields: &Value) -> String {
    print_with_id_from("\"$id\"", fields)
}

/// [`print_with_id`] with the ID taken from `id`, one shell word.
pub(crate) fn print_with_id_from(id: &str, fields: &Value) -> String {
    let text = serde_json::to_string(fields).expect("serialize a frame");
    let rest = text
        .strip_prefix('{')
        .unwrap_or_else(|| panic!("frames are JSON objects: {text}"));
    let rest = if rest == "}" {
        rest.to_owned()
    } else {
        format!(",{rest}")
    };
    format!(
        "printf '%s%s%s\\n' {} {id} {}\n",
        shell_quote("{\"id\":"),
        shell_quote(&rest)
    )
}

/// A line that prints the first half of `fields` with `"id": $id` added,
/// without a line terminator, as if the writer died mid-frame.
pub(crate) fn print_truncated(fields: &Value) -> String {
    let text = serde_json::to_string(fields).expect("serialize a frame");
    let rest = text
        .strip_prefix('{')
        .unwrap_or_else(|| panic!("frames are JSON objects: {text}"));
    let mut cut = rest.len() / 2;
    while !rest.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "printf '%s%s%s' {} \"$id\" {}\n",
        shell_quote("{\"id\":"),
        shell_quote(&format!(",{}", &rest[..cut]))
    )
}

/// A line that prints `text` as one line.
pub(crate) fn print_line(text: &str) -> String {
    format!("printf '%s\\n' {}\n", shell_quote(text))
}

/// Lines that print a frame whose `"text"` member holds at least `bytes`
/// bytes of `x`: `prefix`, the padding, then `suffix`, with `"id": $id`
/// inserted first.
pub(crate) fn print_oversized(prefix: &str, bytes: usize, suffix: &str) -> String {
    format!(
        "pad=x\nwhile [ \"${{#pad}}\" -lt {bytes} ]; do pad=$pad$pad; done\nprintf '%s%s%s%s%s\\n' {} \"$id\" {} \"$pad\" {}\n",
        shell_quote("{\"id\":"),
        shell_quote(prefix),
        shell_quote(suffix)
    )
}

/// Stops reading input for a minute, so only a signal ends the fake within a
/// test's bounds, and an end of input goes unnoticed.
pub(crate) const STALL: &str = "/bin/sleep 60\n";

/// The text a fake prints for a frame that is not JSON.
pub(crate) const NOT_JSON: &str = "this is not JSON";

/// A named tool or command and its scripted behaviors, one per call.
#[derive(Clone, Debug)]
pub(crate) struct Entry<B> {
    pub(crate) name: String,
    pub(crate) behaviors: Vec<B>,
}

impl<B> Entry<B> {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            behaviors: Vec::new(),
        }
    }
}

/// Adds `behavior` to the entry named `name`, which must exist.
pub(crate) fn push<B>(entries: &mut [Entry<B>], name: &str, behavior: B) {
    entries
        .iter_mut()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("fake entry {name} is not offered"))
        .behaviors
        .push(behavior);
}

/// `case` arms, one per entry, that count calls in `<counter>_<index>` and
/// run the entry's behaviors in turn, the last one repeating, or `default`
/// for an entry without behaviors; then an arm that runs `unknown`. `shell`
/// gives the lines of one behavior of the entry at an index.
pub(crate) fn dispatch<B>(
    entries: &[Entry<B>],
    counter: &str,
    shell: impl Fn(usize, &B) -> String,
    default: &str,
    unknown: &str,
) -> String {
    let mut script = String::new();
    for (index, entry) in entries.iter().enumerate() {
        script += &format!(
            "{})\n{counter}_{index}=$(({counter}_{index} + 1))\ncase ${counter}_{index} in\n",
            shell_quote(&entry.name)
        );
        if entry.behaviors.is_empty() {
            script += &format!("*)\n{default};;\n");
        }
        for (call, behavior) in entry.behaviors.iter().enumerate() {
            if call + 1 == entry.behaviors.len() {
                script += "*)\n";
            } else {
                script += &format!("{})\n", call + 1);
            }
            script += &shell(index, behavior);
            script += ";;\n";
        }
        script += "esac\n;;\n";
    }
    script + "*)\n" + unknown + ";;\n"
}

/// Lines that set each `<counter>_<index>` to zero.
pub(crate) fn counters<B>(entries: &[Entry<B>], counter: &str) -> String {
    (0..entries.len())
        .map(|index| format!("{counter}_{index}=0\n"))
        .collect()
}

/// One shell word for a path, which must be UTF-8.
pub(crate) fn path_word(path: &Path) -> String {
    shell_quote(
        path.to_str()
            .unwrap_or_else(|| panic!("fake paths must be UTF-8: {path:?}")),
    )
}

/// Panics unless `name` is a portable shell variable name.
fn identifier(name: &str) {
    let mut bytes = name.bytes();
    assert!(
        bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
        "{name:?} is not a shell variable name"
    );
}
