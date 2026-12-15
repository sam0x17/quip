//! Redaction of reports (performance design 4.12): no host name, user name,
//! IP or MAC address, paths under `$HOME` become `~`, and endpoints other
//! than loopback lose their host. Reports hold no environment values; the
//! harness never records them.
//!
//! [`Redactor::report`] redacts a report's free text and the keys of its
//! maps (see there), never its field names, enum values, IDs, units, hashes
//! or fingerprints. [`Redactor::text`] applies in order:
//!
//! 1. URL authorities (`scheme://user@host:port`) that are not loopback, or
//!    that carry user information, become `<remote>`, and every URL's query
//!    and fragment become `<redacted>`.
//! 2. The home directory, as given and as resolved, becomes `~` where it is
//!    a whole path component.
//! 3. Any other `/Users/<name>` or `/home/<name>` becomes `/Users/<user>` or
//!    `/home/<user>` (`/Users/Shared` is kept).
//! 4. IPv4 and IPv6 addresses other than loopback, unspecified and
//!    `0.0.0.0/8` become `<ip>`, and MAC addresses `<mac>`, unless a letter
//!    or digit touches them (`Store::execute`).
//! 5. The host's names become `<host>` and the user's names `<user>`, as
//!    whole words, ignoring case. Generic names (`localhost`, `root`) are
//!    kept.
//!
//! Before all of these, every secret the run holds ([`Redactor::with_secret`],
//! such as a live engine's credential) becomes `<redacted>` wherever it
//! appears.

use super::Report;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    process::Command,
};

pub const REMOTE: &str = "<remote>";
pub const HOST: &str = "<host>";
pub const USER: &str = "<user>";
pub const IP: &str = "<ip>";
pub const MAC: &str = "<mac>";
/// A URL's query or fragment, which can carry a token.
pub const REDACTED: &str = "<redacted>";

/// Redacts report text for one host and user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Redactor {
    /// Home directory spellings, longest first.
    homes: Vec<String>,
    /// Host names, longest first.
    hosts: Vec<String>,
    /// User names, longest first.
    users: Vec<String>,
    /// Secrets, longest first.
    secrets: Vec<Secret>,
}

/// A secret to redact, which `Debug` never shows.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<secret>")
    }
}

impl Redactor {
    /// Redacts only what needs no knowledge of the host: endpoints, other
    /// users' home directories, addresses.
    pub fn structural() -> Self {
        Self::default()
    }

    /// A redactor for `home` and the given host and user names. Empty names
    /// are ignored.
    pub fn new<H, U>(home: Option<&Path>, hosts: H, users: U) -> Self
    where
        H: IntoIterator,
        H::Item: Into<String>,
        U: IntoIterator,
        U::Item: Into<String>,
    {
        let mut homes = Vec::new();
        if let Some(home) = home {
            homes.push(home.to_string_lossy().into_owned());
            if let Ok(resolved) = home.canonicalize() {
                homes.push(resolved.to_string_lossy().into_owned());
            }
        }
        let homes = sorted(
            homes
                .into_iter()
                .map(|home| home.trim_end_matches('/').to_owned())
                .filter(|home| home.len() > 1),
        );
        let hosts = sorted(hosts.into_iter().map(Into::into).flat_map(|host: String| {
            // The short name of `host.local` is a name of its own.
            let short = host.split('.').next().unwrap_or_default().to_owned();
            [host, short]
        }));
        let users = sorted(users.into_iter().map(Into::into));
        Self {
            homes,
            hosts,
            users,
            secrets: Vec::new(),
        }
    }

    /// This redactor, which also turns `secret` into `<redacted>` wherever
    /// it appears, before every other step. An empty secret is ignored.
    pub fn with_secret(mut self, secret: &str) -> Self {
        if !secret.is_empty() && !self.secrets.iter().any(|known| known.0 == secret) {
            self.secrets.push(Secret(secret.to_owned()));
            self.secrets
                .sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        }
        self
    }

    /// A redactor for this process's `HOME`, host and user, as the system
    /// reports them.
    pub fn from_environment() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(std::path::PathBuf::from);
        let mut hosts = vec![command_output("uname", &["-n"])];
        if cfg!(target_os = "macos") {
            for key in ["ComputerName", "LocalHostName", "HostName"] {
                hosts.push(command_output("/usr/sbin/scutil", &["--get", key]));
            }
        }
        if cfg!(target_os = "linux") {
            hosts.push(
                std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .ok()
                    .map(|name| name.trim().to_owned()),
            );
        }
        let mut users = vec![command_output("id", &["-un"])];
        for variable in ["USER", "LOGNAME"] {
            users.push(std::env::var(variable).ok());
        }
        Self::new(
            home.as_deref(),
            hosts.into_iter().flatten(),
            users.into_iter().flatten(),
        )
    }

    /// Redacts one string.
    pub fn text(&self, text: &str) -> String {
        let text = self.paths_and_addresses(text);
        let text = words(&text, &self.hosts, HOST);
        words(&text, &self.users, USER)
    }

    /// Steps 1-4 of [`text`](Self::text): everything but host and user
    /// names.
    fn paths_and_addresses(&self, text: &str) -> String {
        let text = self.secrets(text);
        let text = urls(&text);
        let text = self.home_paths(&text);
        let text = other_homes(&text);
        addresses(&text)
    }

    /// `report` with its free text redacted: the command, the unqualified
    /// reasons and notes, the Rust flags, the command names of neighbouring
    /// and excluded processes, the live section's strings and capacity plan,
    /// and the keys of the IPC, terminal key, breakdown and timing maps.
    ///
    /// Field names, the mode and statuses, the report, metric, profile and
    /// scenario IDs, units, hashes and fingerprints are identifiers the
    /// harness chose, so they are never touched: a host or user named
    /// `build`, `live` or `max` cannot rename or empty a field. The
    /// hardware descriptions (OS, kernel, CPU, storage and GPU) are the
    /// system's model strings, which name no host or user but hold ordinary
    /// words (`Apple M5 Max`), so they lose paths and addresses only.
    ///
    /// A field added to [`Report`] that can hold text from outside the
    /// harness, a path or an endpoint must be added here.
    pub fn report(&self, report: &Report) -> Report {
        let mut report = report.clone();
        let text = |text: &mut String| *text = self.text(text);
        let fact = |text: &mut Option<String>| {
            if let Some(text) = text {
                *text = self.paths_and_addresses(text);
            }
        };
        report.unqualified_reasons.iter_mut().for_each(text);
        report.command.iter_mut().for_each(text);
        text(&mut report.build.rustflags);
        let hardware = &mut report.hardware;
        for field in [
            &mut hardware.os,
            &mut hardware.kernel,
            &mut hardware.cpu,
            &mut hardware.storage,
            &mut hardware.gpu,
            &mut hardware.gpu_driver,
        ] {
            fact(field);
        }
        if let Some(pty) = &mut report.environment.pty {
            self.keys(&mut pty.keys);
        }
        for engine in &mut report.environment.neighbors.engines {
            text(&mut engine.command);
        }
        for result in &mut report.results {
            self.keys(&mut result.breakdown);
        }
        self.keys(&mut report.ipc);
        for window in report.ipc.values_mut() {
            self.keys(&mut window.actions);
        }
        let resources = &mut report.resources;
        for footprint in [
            &mut resources.idle_fresh,
            &mut resources.idle_after_activity,
        ]
        .into_iter()
        .flatten()
        {
            for process in &mut footprint.excluded {
                text(&mut process.command);
            }
        }
        for timing in &mut report.timings {
            for spans in [
                &mut timing.harness_ms,
                &mut timing.backend_ms,
                &mut timing.queue_ms,
                &mut timing.retry_ms,
                &mut timing.tool_ms,
            ] {
                self.keys(spans);
            }
        }
        if let Some(live) = &mut report.live {
            for engine in &mut live.engines {
                text(&mut engine.name);
                text(&mut engine.version);
            }
            live.context_reason.iter_mut().for_each(text);
            live.receipt.iter_mut().for_each(text);
            live.count_source.iter_mut().for_each(text);
            if let Some(plan) = &mut live.capacity_plan {
                self.value(plan);
            }
        }
        text(&mut report.notes);
        report
    }

    fn keys<V>(&self, map: &mut BTreeMap<String, V>) {
        *map = std::mem::take(map)
            .into_iter()
            .map(|(key, value)| (self.text(&key), value))
            .collect();
    }

    /// Every string and key of a JSON value that the harness does not read.
    fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut item) in entries {
                    self.value(&mut item);
                    map.insert(self.text(&key), item);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn secrets(&self, text: &str) -> String {
        self.secrets.iter().fold(text.to_owned(), |text, secret| {
            text.replace(&secret.0, REDACTED)
        })
    }

    fn home_paths(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for home in &self.homes {
            let mut output = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(found) = rest.find(home.as_str()) {
                let after = &rest[found + home.len()..];
                let before = rest[..found].chars().next_back();
                output.push_str(&rest[..found]);
                if path_ends(after.chars().next()) && !before.is_some_and(continues_path) {
                    output.push('~');
                } else {
                    output.push_str(home);
                }
                rest = after;
            }
            output.push_str(rest);
            text = output;
        }
        text
    }
}

/// Names that identify no host or person. Redacting them would only rewrite
/// loopback endpoints and ordinary words, and make a report checked on a
/// host with such a name look unredacted.
const GENERIC_NAMES: [&str; 4] = ["localhost", "localdomain", "root", "admin"];

fn sorted(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = names
        .filter(|name| {
            !name.trim().is_empty()
                && !GENERIC_NAMES
                    .iter()
                    .any(|generic| name.eq_ignore_ascii_case(generic))
        })
        .collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    names.dedup();
    names
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Whether a path that a match ended at stops there: the next character
/// is a separator or ends the path.
fn path_ends(next: Option<char>) -> bool {
    match next {
        None | Some('/') => true,
        Some(next) => {
            next.is_whitespace()
                || matches!(
                    next,
                    '"' | '\'' | '`' | ':' | ',' | ';' | ')' | ']' | '}' | '>' | '|' | '='
                )
        }
    }
}

/// Whether a character before a match makes it part of a longer path.
fn continues_path(previous: char) -> bool {
    previous.is_alphanumeric() || matches!(previous, '/' | '.' | '_' | '-' | '~')
}

/// Characters that end a URL authority.
fn ends_authority(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '/' | '?' | '#' | '"' | '\'' | '`' | '<' | '>' | ',' | ';' | ')' | '|' | '\\'
        )
}

fn loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Characters that end a URL in text. Anything else, `,` and `)` included,
/// may belong to a query that holds a secret.
fn ends_url(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|' | '\\')
}

/// `rest` of a URL after its authority with a non-empty query and fragment
/// replaced: `?api_key=…` and `#access_token=…` hold tokens.
fn hide_query(rest: &str) -> String {
    let (before_fragment, fragment) = match rest.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment)),
        None => (rest, None),
    };
    let (path, query) = match before_fragment.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (before_fragment, None),
    };
    let mut output = path.to_owned();
    for (separator, part) in [('?', query), ('#', fragment)] {
        if let Some(part) = part {
            output.push(separator);
            if !part.is_empty() {
                output.push_str(REDACTED);
            }
        }
    }
    output
}

/// Replaces non-loopback URL authorities, and any with user information,
/// and every URL's query and fragment.
fn urls(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.find("://") {
        let scheme_start = rest[..found]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |index| index + 1);
        let start = found + 3;
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        if scheme_start == found {
            continue;
        }
        let end = rest.find(ends_authority).unwrap_or(rest.len());
        let authority = &rest[..end];
        let (userinfo, host_port) = match authority.rfind('@') {
            Some(at) => (true, &authority[at + 1..]),
            None => (false, authority),
        };
        let host = if host_port.starts_with('[') {
            host_port
                .find(']')
                .map_or(host_port, |close| &host_port[..=close])
        } else {
            host_port.split(':').next().unwrap_or_default()
        };
        if !authority.is_empty() && (userinfo || !loopback_host(host)) {
            output.push_str(REMOTE);
        } else {
            output.push_str(authority);
        }
        rest = &rest[end..];
        // A URL that starts in this one's path (`/a,http://b/` or an
        // archive link) is redacted as a URL of its own, query included.
        let path = rest
            .find(|c| ends_url(c) || matches!(c, '?' | '#'))
            .unwrap_or(rest.len());
        if rest[..path].contains("://") {
            continue;
        }
        let end = rest.find(ends_url).unwrap_or(rest.len());
        output.push_str(&hide_query(&rest[..end]));
        rest = &rest[end..];
    }
    output.push_str(rest);
    output
}

/// `/Users/<name>` and `/home/<name>` other than the redacted home.
fn other_homes(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = ["/Users/", "/home/"]
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|index| (index, *prefix)))
            .min();
        let Some((index, prefix)) = next else {
            break;
        };
        let start = index + prefix.len();
        let before = rest[..index].chars().next_back();
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            continue;
        }
        // Already redacted. `>` ends a name, so the token would otherwise
        // read as the name `<user` and gain a `>` on every pass.
        if let Some(after) = rest.strip_prefix(USER)
            && path_ends(after.chars().next())
        {
            output.push_str(USER);
            rest = after;
            continue;
        }
        let end = rest
            .find(|c: char| path_ends(Some(c)))
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() || (prefix == "/Users/" && name == "Shared") {
            continue;
        }
        output.push_str(USER);
        rest = &rest[end..];
    }
    output.push_str(rest);
    output
}

fn address_char(c: char) -> bool {
    c.is_ascii_hexdigit() || matches!(c, '.' | ':' | '-')
}

/// What a run of hex digits, dots, colons and hyphens holds.
fn address(run: &str) -> Option<&'static str> {
    if is_mac(run) {
        return Some(MAC);
    }
    if run.contains('-') {
        return None;
    }
    if run.bytes().filter(|byte| *byte == b'.').count() == 3
        && !run.contains(':')
        && let Ok(ip) = run.parse::<Ipv4Addr>()
    {
        return (!local_ipv4(ip)).then_some(IP);
    }
    if run.contains(':')
        && let Ok(ip) = run.parse::<Ipv6Addr>()
    {
        let local =
            ip.is_loopback() || ip.is_unspecified() || ip.to_ipv4_mapped().is_some_and(local_ipv4);
        return (!local).then_some(IP);
    }
    None
}

/// Loopback, and `0.0.0.0/8` ("this network"), which names no peer. The
/// latter keeps four-part versions such as `0.4.1.2`.
fn local_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.octets()[0] == 0
}

fn is_mac(run: &str) -> bool {
    let bytes = run.as_bytes();
    bytes.len() == 17
        && (bytes[2] == b':' || bytes[2] == b'-')
        && bytes.chunks(3).all(|group| {
            group[0].is_ascii_hexdigit()
                && group[1].is_ascii_hexdigit()
                && group.get(2).is_none_or(|separator| *separator == bytes[2])
        })
}

/// Replaces IP and MAC addresses in maximal runs of address characters. A
/// run that is not an address as a whole is tried without trailing
/// punctuation (`10.0.0.1.` at the end of a sentence) and split at hyphens.
/// A run that a letter or digit touches is part of a word (`Store::execute`,
/// `std::fs::copy`) and is kept.
fn addresses(text: &str) -> String {
    let glued = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut output = String::with_capacity(text.len());
    let mut offset = 0;
    while let Some(start) = text[offset..]
        .find(address_char)
        .map(|start| offset + start)
    {
        let end = text[start..]
            .find(|c| !address_char(c))
            .map_or(text.len(), |end| start + end);
        output.push_str(&text[offset..start]);
        output.push_str(&address_run(
            &text[start..end],
            glued(text[..start].chars().next_back()),
            glued(text[end..].chars().next()),
        ));
        offset = end;
    }
    output.push_str(&text[offset..]);
    output
}

/// `run` with its addresses replaced. `glued_before` and `glued_after` say
/// whether a letter or digit touches it on that side.
fn address_run(run: &str, glued_before: bool, glued_after: bool) -> String {
    if !glued_before
        && !glued_after
        && let Some(token) = address(run)
    {
        return token.to_owned();
    }
    if !run.contains(['.', ':', '-']) {
        return run.to_owned();
    }
    let trimmed = run.trim_end_matches(['.', ':', '-']);
    if !glued_before
        && trimmed.len() < run.len()
        && let Some(token) = address(trimmed)
    {
        return format!("{token}{}", &run[trimmed.len()..]);
    }
    if run.contains('-') {
        let pieces: Vec<&str> = run.split('-').collect();
        let last = pieces.len() - 1;
        return pieces
            .iter()
            .enumerate()
            .map(|(index, piece)| {
                address_run(
                    piece,
                    index == 0 && glued_before,
                    index == last && glued_after,
                )
            })
            .collect::<Vec<_>>()
            .join("-");
    }
    run.to_owned()
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replaces whole-word, case-insensitive occurrences of `names`.
fn words(text: &str, names: &[String], token: &str) -> String {
    let mut text = text.to_owned();
    for name in names {
        let mut output = String::with_capacity(text.len());
        let mut rest = text.as_str();
        let mut previous: Option<char> = None;
        while !rest.is_empty() {
            let matched = previous.is_none_or(|c| !word_char(c))
                && starts_with_ignoring_case(rest, name).is_some_and(|length| {
                    let next = rest[length..].chars().next();
                    // A name that spells a token (`<user>`) is left alone.
                    !next.is_some_and(word_char) && !(previous == Some('<') && next == Some('>'))
                });
            if matched {
                let length = starts_with_ignoring_case(rest, name).unwrap_or_default();
                output.push_str(token);
                previous = rest[..length].chars().next_back();
                rest = &rest[length..];
            } else {
                let c = rest.chars().next().unwrap_or_default();
                output.push(c);
                previous = Some(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        text = output;
    }
    text
}

/// The byte length of the prefix of `text` that equals `name` ignoring case.
fn starts_with_ignoring_case(text: &str, name: &str) -> Option<usize> {
    let mut length = 0;
    let mut chars = text.chars();
    for expected in name.chars() {
        let actual = chars.next()?;
        if !actual.to_lowercase().eq(expected.to_lowercase()) {
            return None;
        }
        length += actual.len_utf8();
    }
    Some(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(
            Some(Path::new("/Users/sam")),
            ["Sams-MacBook-Pro.local", "Sam’s MacBook Pro"],
            ["sam"],
        )
    }

    #[test]
    fn home_paths_become_tilde() {
        let redactor = redactor();
        assert_eq!(
            redactor.text("/Users/sam/workspace/quip/target/release/quip"),
            "~/workspace/quip/target/release/quip"
        );
        assert_eq!(redactor.text("/Users/sam"), "~");
        assert_eq!(
            redactor.text("--out=/Users/sam/.local/perf"),
            "--out=~/.local/perf"
        );
        // A sibling of the home directory is not under it, but it names the
        // user.
        assert_eq!(redactor.text("/Users/sam.old/x"), "/Users/<user>/x");
        assert_eq!(redactor.text("/Users/samuel/x"), "/Users/<user>/x");
        assert_eq!(redactor.text("/home/runner/work"), "/home/<user>/work");
        assert_eq!(redactor.text("/Users/Shared/x"), "/Users/Shared/x");
        assert_eq!(redactor.text("/usr/bin/true"), "/usr/bin/true");
    }

    #[test]
    fn secrets_are_redacted_first_and_never_shown() {
        let redactor = redactor()
            .with_secret("sk-live-7f3a")
            .with_secret("")
            .with_secret("sk-live-7f3a9");
        assert_eq!(
            redactor.text("Authorization: Bearer sk-live-7f3a9 and sk-live-7f3a for sam"),
            "Authorization: Bearer <redacted> and <redacted> for <user>"
        );
        // Inside a URL or a home path, the secret goes before the other
        // steps see it.
        assert_eq!(
            redactor.text("http://127.0.0.1:8000/v1?key=x /Users/sam/sk-live-7f3a"),
            "http://127.0.0.1:8000/v1?<redacted> ~/<redacted>"
        );
        let shown = format!("{redactor:?}");
        assert!(!shown.contains("sk-live"), "{shown}");
    }

    #[test]
    fn a_login_matching_the_program_is_still_private() {
        let redactor = Redactor::new(None, ["example-host"], ["quip"]);
        for (text, expected) in [
            ("quip-perf fake backend", "<user>-perf fake backend"),
            (
                "/home/runner/work/quip/target/release/quip",
                "/home/<user>/work/<user>/target/release/<user>",
            ),
            ("Run by Quip on example-host", "Run by <user> on <host>"),
        ] {
            let once = redactor.text(text);
            assert_eq!(once, expected);
            assert_eq!(redactor.text(&once), once);
        }
    }

    #[test]
    fn host_and_user_names_are_whole_words() {
        let redactor = redactor();
        assert_eq!(
            redactor.text("built on Sams-MacBook-Pro.local by sam"),
            "built on <host> by <user>"
        );
        assert_eq!(redactor.text("SAMS-MACBOOK-PRO"), "<host>");
        assert_eq!(redactor.text("Sam’s MacBook Pro"), "<host>");
        // Words that merely contain the user name stay.
        assert_eq!(redactor.text("samples sam_x sam"), "samples sam_x <user>");
        assert_eq!(redactor.text("sam-disk"), "<user>-disk");
    }

    #[test]
    fn endpoints_lose_their_host_unless_loopback() {
        let redactor = Redactor::structural();
        assert_eq!(
            redactor.text("--upstream http://gpu-box.lan:8000/v1/chat/completions"),
            "--upstream http://<remote>/v1/chat/completions"
        );
        assert_eq!(
            redactor.text("https://user:secret@example.com/x"),
            "https://<remote>/x"
        );
        assert_eq!(
            redactor.text("http://user:secret@127.0.0.1:9/x"),
            "http://<remote>/x"
        );
        for kept in [
            "http://127.0.0.1:8000/v1/tokenize",
            "http://localhost:2455",
            "http://[::1]:8000/v1",
            "http://0.0.0.0:80/",
            "file:///tmp/report.json",
        ] {
            assert_eq!(redactor.text(kept), kept);
        }
        assert_eq!(
            redactor.text("http://[fe80::1]:8000/v1"),
            "http://<remote>/v1"
        );
        // Queries and fragments can carry tokens, on loopback too.
        for (text, redacted) in [
            (
                "--upstream http://127.0.0.1:8000/v1/chat/completions?api_key=sk-live-SECRET123",
                "--upstream http://127.0.0.1:8000/v1/chat/completions?<redacted>",
            ),
            (
                "http://localhost:2455/cb#token=SECRET then",
                "http://localhost:2455/cb#<redacted> then",
            ),
            (
                "(https://gpu-box.lan/x?a=1,SECRET#b)",
                "(https://<remote>/x?<redacted>#<redacted>",
            ),
            (
                "http://127.0.0.1:8000?key=SECRET",
                "http://127.0.0.1:8000?<redacted>",
            ),
            ("http://127.0.0.1:8000/v1?", "http://127.0.0.1:8000/v1?"),
            (
                "http://127.0.0.1:1/a,http://gpu-box.lan/b?k=SECRET",
                "http://127.0.0.1:1/a,http://<remote>/b?<redacted>",
            ),
            (
                "https://web.archive.org/web/2026/http://gpu-box.lan/#SECRET",
                "https://<remote>/web/2026/http://<remote>/#<redacted>",
            ),
        ] {
            assert_eq!(redactor.text(text), redacted, "{text}");
        }
    }

    #[test]
    fn addresses_are_replaced() {
        let redactor = Redactor::structural();
        assert_eq!(redactor.text("peer 10.0.0.12 up"), "peer <ip> up");
        assert_eq!(redactor.text("ended at 192.168.1.5."), "ended at <ip>.");
        assert_eq!(redactor.text("fe80::1%en0"), "<ip>%en0");
        assert_eq!(redactor.text("::ffff:10.1.2.3"), "<ip>");
        assert_eq!(redactor.text("ether a4:83:e7:01:02:03"), "ether <mac>");
        assert_eq!(redactor.text("AA-BB-CC-DD-EE-FF"), "<mac>");
        assert_eq!(redactor.text("gpu-box-10.0.0.1"), "gpu-box-<ip>");
        assert_eq!(redactor.text("peer=fe80::1, up"), "peer=<ip>, up");
        assert_eq!(redactor.text("(10.0.0.12)"), "(<ip>)");
        for kept in [
            "127.0.0.1",
            "::1",
            "0.0.0.0",
            "rustc 1.100.0 (abc123 2026-11-01)",
            "2026-12-15T18-02-11Z-mac-m5max-128g-b34ec43",
            "18:02:11",
            "Linux 6.8.0-48-generic",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "580.95.05",
            "slower after Store::execute and std::fs::copy changes",
            "engine 0.4.1.2",
            "Vec::new and HashMap::default",
        ] {
            assert_eq!(redactor.text(kept), kept, "{kept}");
        }
    }

    #[test]
    fn names_that_spell_tokens_keep_them() {
        let redactor = Redactor::new(None, ["mac"], ["user", "host"]);
        assert_eq!(redactor.text("user on mac"), "<user> on <host>");
        let once = redactor.text("<user> <host> <mac>");
        assert_eq!(once, "<user> <host> <mac>");
    }

    #[test]
    fn generic_names_are_kept() {
        let redactor = Redactor::new(
            Some(Path::new("/root")),
            ["localhost.localdomain", "LOCALHOST"],
            ["root"],
        );
        assert_eq!(
            redactor.text("--upstream http://localhost:8000/v1 as root in /root/x"),
            "--upstream http://localhost:8000/v1 as root in ~/x"
        );
    }

    #[test]
    fn redaction_is_idempotent() {
        // The home itself, another home, and a sandbox home that makes every
        // `/Users/<name>` someone else's.
        let redactors = [
            redactor(),
            Redactor::structural(),
            Redactor::new(Some(Path::new("/tmp/sandbox/home")), ["ci-box"], ["runner"]),
        ];
        for text in [
            "/Users/sam/x http://10.0.0.1:8/y sam Sams-MacBook-Pro",
            "<user> <host> <ip> <mac> <remote> ~",
            "/Users/<user>/x",
            "/Users/<user>",
            "/home/runner",
            "Binary at /home/runner/work/quip/target/release/quip",
            "/Users/sam/workspace and /Users/samuel/x",
            "http://127.0.0.1:8/v1?key=SECRET#frag and http://gpu-box/x?y",
        ] {
            for redactor in &redactors {
                let once = redactor.text(text);
                assert_eq!(redactor.text(&once), once, "{text:?}");
                assert_eq!(Redactor::structural().text(&once), once, "{text:?}");
            }
        }
        let sandboxed = &redactors[2];
        assert_eq!(
            sandboxed.text("/Users/sam/x and /home/runner/y"),
            "/Users/<user>/x and /home/<user>/y"
        );
    }
}
