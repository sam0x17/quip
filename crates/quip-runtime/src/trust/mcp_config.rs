//! Project MCP server definitions in the `mcpServers` format that the
//! reference agent, Claude and Cursor share. Checks follow the reference
//! agent 1.8.0's `validateMcpServerConfig` in its order, and Quip's narrower
//! rules for project files come after them:
//! no credentials, no command-valued settings, no overrides of global
//! servers, and a 60 s call timeout.

use super::ResourceKind;
use quip_tools::native::mcp::McpSession;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    net::IpAddr,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::Path,
};

/// Largest `mcp.json` read.
pub(super) const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Most servers one file may define.
pub(super) const MAX_SERVERS: usize = 16;
const MAX_ITEMS: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;
/// Longest name a server keeps when it is reported; longer names are only
/// counted in a diagnostic.
const MAX_NAME_BYTES: usize = 128;
/// The stateless MCP revision, which an entry's `protocol` field may name.
const STATELESS_PROTOCOL: &str = "2026-07-28";

pub(super) const NAME_REASON: &str = "invalid or reserved server name (use up to 32 letters, digits, \"_\" and \"-\", without \"__\" or a trailing \"_\")";
const CREDENTIALS_REASON: &str = "define authenticated servers in ~/.quip/settings.toml";
const COMMAND_VALUE_REASON: &str = "command-valued settings are not supported";
const TYPE_REASON: &str = "type must be \"stdio\", \"http\", or \"streamable-http\"";

/// One server of a file, by name.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Server {
    pub name: String,
    pub definition: Definition,
}

/// What a file says about one server.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Definition {
    /// `"enabled": false` on an entry that is otherwise valid: left out of
    /// the manifest, but it still hides a server of the same name in the
    /// legacy project directory's `mcp.json`.
    Disabled,
    /// An entry that can never start, with the reason. `kind` follows its
    /// `url`, so a broken HTTP entry still reads as one.
    Invalid {
        kind: ResourceKind,
        reason: String,
    },
    Stdio(Stdio),
    Http {
        url: String,
    },
}

/// A stdio server with every value as the file writes it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Stdio {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
}

/// A parsed file: its servers sorted by name, and notes about it, each
/// starting with the server it concerns.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Parsed {
    pub servers: Vec<Server>,
    pub notes: Vec<String>,
}

/// Reads the servers of one `mcp.json`. A file that is not a JSON object
/// with an object `mcpServers`, or that defines more than 16 servers, gives
/// an error and no servers. A file without `mcpServers` defines none. One
/// leading UTF-8 byte order mark is dropped, as `stripBom` drops it.
pub(super) fn parse(bytes: &[u8]) -> Result<Parsed, String> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "invalid JSON at line {} column {}",
            error.line(),
            error.column()
        )
    })?;
    let Value::Object(file) = value else {
        return Err("must be a JSON object".into());
    };
    let servers = match file.get("mcpServers") {
        None => return Ok(Parsed::default()),
        Some(Value::Object(servers)) => servers,
        Some(_) => return Err("mcpServers must be an object".into()),
    };
    if servers.len() > MAX_SERVERS {
        return Err(format!("defines more than {MAX_SERVERS} MCP servers"));
    }
    let mut parsed = Parsed::default();
    let mut long_names = 0;
    for (name, raw) in servers {
        if name.len() > MAX_NAME_BYTES {
            long_names += 1;
            continue;
        }
        if let Some(definition) = server(name, raw, &mut parsed.notes) {
            parsed.servers.push(Server {
                name: name.clone(),
                definition,
            });
        }
    }
    if long_names > 0 {
        parsed.notes.push(format!(
            "{long_names} server name(s) longer than {MAX_NAME_BYTES} bytes were skipped"
        ));
    }
    parsed.servers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(parsed)
}

/// One `mcpServers` entry, or `None` for an override of a global server,
/// which this design does not support. `"enabled": false` leaves out only
/// an entry that would otherwise be valid, so a disabled entry with a
/// mistake is reported.
fn server(name: &str, raw: &Value, notes: &mut Vec<String>) -> Option<Definition> {
    let kind = if raw.get("url").is_some_and(Value::is_string) {
        ResourceKind::McpHttp
    } else {
        ResourceKind::McpStdio
    };
    // An entry without `command`, `url` or `type` is taken for an override
    // before anything else is validated, as `readConfigFile` takes it.
    if raw.as_object().is_some_and(|entry| {
        ["command", "url", "type"]
            .iter()
            .all(|field| !entry.contains_key(*field))
    }) {
        notes.push(format!(
            "server {name:?}: project overrides of global servers are not supported; the global server is unchanged"
        ));
        return None;
    }
    let definition = match definition(name, raw) {
        Ok(definition) => definition,
        Err(reason) => {
            return Some(Definition::Invalid {
                kind,
                reason: reason.to_owned(),
            });
        }
    };
    if raw.get("enabled") == Some(&Value::Bool(false)) {
        return Some(Definition::Disabled);
    }
    if let Value::Object(entry) = raw {
        ignored_fields(name, entry, notes);
    }
    Some(definition)
}

/// The `validateMcpServerConfig` checks in their order: the name, an object,
/// the fields both transports share, SSE, then the transport's own fields.
/// Each transport's own checks end with Quip's rules for project files, and
/// credentials, which the reference agent accepts in a project file, are
/// refused last.
fn definition(name: &str, raw: &Value) -> Result<Definition, &'static str> {
    if McpSession::check_name(name).is_err() {
        return Err(NAME_REASON);
    }
    let Value::Object(entry) = raw else {
        return Err("must be an object");
    };
    base_fields(entry)?;
    let transport = match entry.get("type") {
        None => None,
        Some(Value::String(transport)) if transport == "sse" => {
            return Err("legacy SSE transport is not supported; use the streamable HTTP URL");
        }
        Some(Value::String(transport))
            if ["stdio", "http", "streamable-http"].contains(&transport.as_str()) =>
        {
            Some(transport.as_str())
        }
        // An unknown type is reported as an entry that needs a command or a
        // URL, at this point in the order.
        Some(_) => return Err(TYPE_REASON),
    };
    let definition = match (entry.get("url"), entry.get("command"), transport) {
        (Some(Value::String(url)), _, None | Some("http" | "streamable-http")) => {
            http(url).map(|url| Definition::Http { url })?
        }
        (_, Some(Value::String(command)), None | Some("stdio")) => {
            stdio(command, entry).map(Definition::Stdio)?
        }
        _ => return Err("needs either \"command\" (stdio) or \"url\" (streamable HTTP)"),
    };
    if ["headers", "auth", "oauth"]
        .iter()
        .any(|field| entry.contains_key(*field))
    {
        return Err(CREDENTIALS_REASON);
    }
    Ok(definition)
}

/// The checks of the fields both transports share, in the reference order.
fn base_fields(entry: &Map<String, Value>) -> Result<(), &'static str> {
    if entry
        .get("enabled")
        .is_some_and(|enabled| !enabled.is_boolean())
    {
        return Err("enabled must be a boolean");
    }
    if entry
        .get("protocol")
        .is_some_and(|protocol| protocol != "auto" && protocol != STATELESS_PROTOCOL)
    {
        return Err("protocol must be \"auto\" or \"2026-07-28\"");
    }
    if entry
        .get("description")
        .is_some_and(|description| !description.is_string())
    {
        return Err("description must be a string");
    }
    if entry
        .get("timeout")
        .is_some_and(|timeout| !timeout.as_f64().is_some_and(|seconds| seconds > 0.0))
    {
        return Err("timeout must be a positive number of seconds");
    }
    Ok(())
}

/// Notes for fields Quip accepts but does not use.
fn ignored_fields(name: &str, entry: &Map<String, Value>, notes: &mut Vec<String>) {
    if entry
        .get("timeout")
        .and_then(Value::as_f64)
        .is_some_and(|seconds| seconds != 60.0)
    {
        notes.push(format!(
            "server {name:?}: timeout is not configurable; Quip uses 60 s"
        ));
    }
    let ignored: Vec<_> = ["exposure", "toolExposure", "protocol"]
        .into_iter()
        .filter(|field| match entry.get(*field) {
            None => false,
            Some(value) => *field != "protocol" || value != "auto",
        })
        .collect();
    if let Some((last, rest)) = ignored.split_last() {
        let fields = if rest.is_empty() {
            format!("{last} is")
        } else {
            format!("{} and {last} are", rest.join(", "))
        };
        notes.push(format!(
            "server {name:?}: {fields} not used; Quip offers MCP tools to the model directly"
        ));
    }
}

/// The reference URL check, then Quip's length limit and its rule that a project's
/// server uses HTTPS unless it is on the machine.
fn http(url: &str) -> Result<String, &'static str> {
    let parsed = reqwest::Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https"))
        .ok_or("url must be an http or https URL")?;
    if url.len() > MAX_VALUE_BYTES {
        return Err("url exceeds 4096 bytes");
    }
    // The parser lowercases host names and writes IPv6 addresses in brackets.
    let loopback = parsed.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if parsed.scheme() != "https" && !loopback {
        return Err("url must use https unless it names a loopback address");
    }
    Ok(url.to_owned())
}

/// The reference checks of `args`, `env` and `cwd`, then Quip's: a command, the
/// limits of `settings.toml`, no NUL, `env` names a process accepts and no
/// command-valued settings.
fn stdio(command: &str, entry: &Map<String, Value>) -> Result<Stdio, &'static str> {
    let args = match entry.get("args") {
        None => Vec::new(),
        Some(Value::Array(args)) => args
            .iter()
            .map(|arg| arg.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or("args must be an array of strings")?,
        Some(_) => return Err("args must be an array of strings"),
    };
    let env = match entry.get("env") {
        None => BTreeMap::new(),
        Some(Value::Object(env)) => env
            .iter()
            .map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect::<Option<BTreeMap<_, _>>>()
            .ok_or("env must map names to strings")?,
        Some(_) => return Err("env must map names to strings"),
    };
    let cwd = match entry.get("cwd") {
        None => None,
        Some(Value::String(cwd)) => Some(cwd.clone()),
        Some(_) => return Err("cwd must be a string"),
    };
    if command.is_empty() {
        return Err("command must not be empty");
    }
    let values = || {
        std::iter::once(command)
            .chain(args.iter().map(String::as_str))
            .chain(cwd.as_deref())
            .chain(
                env.iter()
                    .flat_map(|(name, value)| [name.as_str(), value.as_str()]),
            )
    };
    if args.len() > MAX_ITEMS
        || env.len() > MAX_ITEMS
        || values().any(|value| value.len() > MAX_VALUE_BYTES)
    {
        return Err("fields exceed their limits (128 items, 4096 bytes per value)");
    }
    if values().any(|value| value.contains('\0')) {
        return Err("values must not contain NUL");
    }
    if env.keys().any(|name| name.is_empty() || name.contains('=')) {
        return Err("env names must be non-empty and must not contain \"=\"");
    }
    if env.values().any(|value| value.starts_with('!')) {
        return Err(COMMAND_VALUE_REASON);
    }
    Ok(Stdio {
        command: command.to_owned(),
        args,
        env,
        cwd,
    })
}

/// Expands an `env` value as `resolveConfigValue` expands a template:
/// `$NAME` and `${NAME}` name a variable of `lookup`, `$$` is `$` and `$!`
/// is `!`, and any other `$` stays as written, as does `${…}` around
/// something that is not a variable name. A variable that `lookup` lacks,
/// or that is empty, is an error naming it.
pub(super) fn expand<'a>(
    value: &str,
    lookup: impl Fn(&str) -> Option<&'a OsStr>,
) -> Result<OsString, String> {
    let mut output = Vec::with_capacity(value.len());
    let variable = |name: &str, output: &mut Vec<u8>| {
        let value = lookup(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| name.to_owned())?;
        output.extend_from_slice(value.as_bytes());
        Ok::<_, String>(())
    };
    let mut rest = value;
    while let Some(dollar) = rest.find('$') {
        output.extend_from_slice(&rest.as_bytes()[..dollar]);
        let after = &rest[dollar + 1..];
        match after.as_bytes().first() {
            Some(b'$' | b'!') => {
                output.push(after.as_bytes()[0]);
                rest = &after[1..];
            }
            Some(b'{') => match after[1..].find('}') {
                Some(end) => {
                    let name = &after[1..1 + end];
                    if variable_name_length(name) == name.len() && !name.is_empty() {
                        variable(name, &mut output)?;
                    } else {
                        output.extend_from_slice(&rest.as_bytes()[dollar..dollar + end + 3]);
                    }
                    rest = &after[end + 2..];
                }
                None => {
                    output.push(b'$');
                    rest = after;
                }
            },
            _ => match variable_name_length(after) {
                0 => {
                    output.push(b'$');
                    rest = after;
                }
                length => {
                    variable(&after[..length], &mut output)?;
                    rest = &after[length..];
                }
            },
        }
    }
    output.extend_from_slice(rest.as_bytes());
    Ok(OsString::from_vec(output))
}

/// The length of the variable name `[A-Za-z_][A-Za-z0-9_]*` that `text`
/// starts with, or 0.
fn variable_name_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    if !bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
    {
        return 0;
    }
    bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count()
}

/// Expands a leading `~` or `~/` with `home` in `command`, each argument
/// and `cwd`. `None` means the value needs a home directory that
/// the chat's environment does not name.
pub(super) fn expand_home(value: &str, home: Option<&Path>) -> Option<OsString> {
    if value == "~" {
        return home.map(|home| home.as_os_str().to_owned());
    }
    match value.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest).into_os_string()),
        None => Some(OsString::from(value)),
    }
}

#[cfg(test)]
mod tests;
