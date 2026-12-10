//! The doctor's checks of environment snapshots: chats whose snapshot file is
//! gone, snapshots that no chat names and a purge would delete, and the
//! credentials that enabled MCP servers read from chats' snapshots. They
//! report snapshot and chat IDs, counts, and server and variable names from
//! the settings, never a name or value from a snapshot.

use super::{Report, Status};
use quip_runtime::{
    EnvironmentStore, RuntimePaths, Settings, SettingsStore,
    binding::{self, BindingCheck},
};
use quip_types::*;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SNAPSHOTS: &str = "environment_snapshots";
const CREDENTIALS: &str = "mcp_credentials";
/// The chats whose snapshot is gone that the report names one by one.
const NAMED_MISSING: usize = 10;
/// The chats a credential notice names.
const NAMED_CHATS: usize = 5;

/// The snapshot checks of a state directory bound to these directories. The
/// directory and the journal are read once, directly, whether or not the
/// daemon runs: the journal is opened read-only, which a running daemon does
/// not notice, and one pass costs no more than a page of `quip env list`
/// through the daemon, so a large store does not run out of time.
pub(super) async fn check(report: &mut Report, paths: &RuntimePaths) {
    // Without a binding to these directories there are no snapshots of
    // theirs to read; the daemon and service checks say why.
    if !matches!(binding::check(paths), BindingCheck::Bound) {
        return;
    }
    let survey = {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || quip_runtime::survey_offline(&paths))
    };
    let survey = match tokio::time::timeout(Duration::from_secs(8), survey).await {
        Ok(Ok(Ok(survey))) => survey,
        Ok(Ok(Err(error))) => {
            report.record(
                SNAPSHOTS,
                Status::Notice,
                format!("Could not list the environment snapshots: {error}."),
            );
            return;
        }
        Ok(Err(_)) => {
            report.record(
                SNAPSHOTS,
                Status::Notice,
                "Could not list the environment snapshots: the listing stopped.",
            );
            return;
        }
        Err(_) => {
            report.record(
                SNAPSHOTS,
                Status::Notice,
                "Listing the environment snapshots timed out.",
            );
            return;
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as TimestampMs);
    report_snapshots(report, &survey.page, now);
    // Settings that do not load were reported by `desired_settings`.
    let Some(settings) = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .ok()
    else {
        return;
    };
    let servers = credential_servers(&settings.settings);
    // Only root chats connect to MCP servers, and a snapshot whose file is
    // gone was reported above.
    let roots: Vec<_> = survey
        .page
        .items
        .iter()
        .filter_map(|item| Some((item.id, survey.roots.get(&item.id)?.as_slice())))
        .collect();
    if servers.is_empty() || roots.is_empty() {
        return;
    }
    let store = match EnvironmentStore::open(&paths.state) {
        Ok(store) => store,
        Err(error) => {
            report.record(
                CREDENTIALS,
                Status::Notice,
                format!("Could not read the environment snapshots: {error}."),
            );
            return;
        }
    };
    // A snapshot that cannot be read is reported when its chat is used.
    let loaded = roots
        .into_iter()
        .filter_map(|(id, chats)| Some((chats, store.load(id).ok()?)));
    report_credentials(report, &servers, loaded);
}

/// One warning for each chat whose snapshot is gone, up to
/// [`NAMED_MISSING`], and a line with the snapshots that no chat names and
/// that are old enough for `quip env purge` to delete.
fn report_snapshots(report: &mut Report, snapshots: &EnvironmentPage, now: TimestampMs) {
    for missing in snapshots.missing.iter().take(NAMED_MISSING) {
        report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "Chat {chat} names environment snapshot {snapshot}, whose file is missing, so \
                 the chat cannot run until it is bound again. Run quip session refresh-env \
                 {chat} from a terminal with the environment it needs, or /env refresh in that \
                 chat.",
                chat = missing.session_id,
                snapshot = missing.environment,
            ),
        );
    }
    match snapshots.missing.len().saturating_sub(NAMED_MISSING) {
        0 => {}
        1 => report.record(
            SNAPSHOTS,
            Status::Notice,
            "1 more chat names a missing environment snapshot; quip env list lists it.",
        ),
        more => report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "{more} more chats name missing environment snapshots; quip env list lists them."
            ),
        ),
    }
    let cutoff = now.saturating_sub(DEFAULT_PURGE_GRACE_MS);
    let unnamed = snapshots
        .items
        .iter()
        .filter(|item| {
            item.sessions == 0 && item.archived_sessions == 0 && item.modified_at <= cutoff
        })
        .count();
    let files = count(
        snapshots.items.len(),
        "environment snapshot file",
        "environment snapshot files",
    );
    let detail = match unnamed {
        _ if snapshots.items.is_empty() => "No environment snapshot files.".into(),
        0 => format!("{files}; none that no chat names is over an hour old."),
        1 => format!(
            "{files}; 1 that no chat names was last modified over an hour ago. quip env purge \
             deletes it."
        ),
        unnamed => format!(
            "{files}; {unnamed} that no chat names were last modified over an hour ago. quip env \
             purge deletes them."
        ),
    };
    report.record(SNAPSHOTS, Status::Ok, detail);
}

/// The enabled MCP servers that read their credential from a chat's
/// environment, by name, with the variable each reads it from.
fn credential_servers(settings: &Settings) -> Vec<(&str, &str)> {
    settings
        .mcp
        .servers
        .iter()
        .filter(|(_, server)| server.enabled())
        .filter_map(|(name, server)| Some((name.as_str(), server.credential_variable()?)))
        .collect()
}

/// For each server in `servers` and the variable it reads its credential
/// from, the root chats whose snapshots in `loaded` lack it, each snapshot
/// with the root chats that name it. Only names from the settings, chat IDs
/// and counts are reported.
fn report_credentials<'a>(
    report: &mut Report,
    servers: &[(&str, &str)],
    loaded: impl IntoIterator<Item = (&'a [SessionId], Vec<(OsString, OsString)>)>,
) {
    // The chats whose snapshot does not set the variable, and those whose
    // snapshot sets it to bytes that are not UTF-8, by server and variable.
    let mut gaps = BTreeMap::<(&str, &str), [Vec<SessionId>; 2]>::new();
    let mut checked = 0_usize;
    for (chats, variables) in loaded {
        checked = checked.saturating_add(chats.len());
        for &(name, variable) in servers {
            // The value is read only to see that it is UTF-8 text, as the
            // server's connection does.
            let slot = match variables.iter().find(|(key, _)| key == variable) {
                None => 0,
                Some((_, value)) if value.to_str().is_none() => 1,
                Some(_) => continue,
            };
            gaps.entry((name, variable)).or_default()[slot].extend_from_slice(chats);
        }
    }
    if checked == 0 {
        return;
    }
    if gaps.is_empty() {
        report.record(
            CREDENTIALS,
            Status::Ok,
            format!(
                "The environment {} of {} {} the variables that enabled MCP servers read \
                 credentials from.",
                if checked == 1 {
                    "snapshot"
                } else {
                    "snapshots"
                },
                count(checked, "chat", "chats"),
                if checked == 1 { "sets" } else { "set" },
            ),
        );
        return;
    }
    for ((server, variable), [unset, binary]) in gaps {
        for (mut chats, problem, value) in [
            (unset, "is not set in", "sets it"),
            (binary, "is not UTF-8 text in", "sets it to UTF-8 text"),
        ] {
            if chats.is_empty() {
                continue;
            }
            chats.sort_unstable();
            let one = chats.len() == 1;
            report.record(
                CREDENTIALS,
                Status::Notice,
                format!(
                    "MCP server {server}: {variable} {problem} the environment {} of {}. Run \
                     /env refresh in {} from a terminal that {value}.",
                    if one { "snapshot" } else { "snapshots" },
                    named_chats(&chats),
                    if one { "that chat" } else { "those chats" },
                ),
            );
        }
    }
}

/// The chats a credential notice names: `chat ID` for one, or how many there
/// are with the first [`NAMED_CHATS`] IDs and the number of the rest.
fn named_chats(chats: &[SessionId]) -> String {
    if let [chat] = chats {
        return format!("chat {chat}");
    }
    let mut named: Vec<String> = chats
        .iter()
        .take(NAMED_CHATS)
        .map(ToString::to_string)
        .collect();
    let rest = chats.len() - named.len();
    if rest > 0 {
        named.push(format!("{rest} more"));
    }
    let last = named.pop().unwrap_or_default();
    let list = match named.is_empty() {
        true => last,
        false => format!("{} and {last}", named.join(", ")),
    };
    format!("{} chats ({list})", chats.len())
}

/// `number` and the singular or plural noun.
fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{AuthReference, settings::McpServerSettings};
    use std::os::unix::ffi::OsStringExt;

    const HOUR: TimestampMs = 3_600_000;
    const NOW: TimestampMs = 1_800_000_000_000;

    fn empty() -> Report {
        Report {
            version: "test",
            os: "macos",
            architecture: "aarch64",
            checks: Vec::new(),
        }
    }

    fn lines(report: &Report) -> Vec<(&'static str, &'static str, &str)> {
        report
            .checks
            .iter()
            .map(|check| (check.name, check.status.label(), check.detail.as_str()))
            .collect()
    }

    fn item(sessions: u32, archived_sessions: u32, modified_at: TimestampMs) -> EnvironmentSummary {
        EnvironmentSummary {
            id: EnvironmentId::new(),
            bytes: 100,
            modified_at,
            sessions,
            root_sessions: sessions,
            archived_sessions,
        }
    }

    #[test]
    fn each_chat_whose_snapshot_is_gone_gets_the_refresh_command_and_old_unnamed_ones_are_counted()
    {
        let mut missing: Vec<_> = (0..12)
            .map(|_| SnapshotHolder {
                session_id: SessionId::new(),
                environment: EnvironmentId::new(),
            })
            .collect();
        missing.sort();
        let snapshots = EnvironmentPage {
            items: vec![
                item(0, 0, NOW - 2 * HOUR),
                item(0, 0, NOW - HOUR / 2),
                item(0, 1, NOW - 2 * HOUR),
                item(2, 0, NOW - 2 * HOUR),
                item(0, 0, NOW - HOUR),
            ],
            missing: missing.clone(),
            ..EnvironmentPage::default()
        };
        let mut report = empty();
        report_snapshots(&mut report, &snapshots, NOW);
        let lines = self::lines(&report);
        assert_eq!(lines.len(), 12);
        let first = &missing[0];
        assert_eq!(
            lines[0],
            (
                SNAPSHOTS,
                "notice",
                format!(
                    "Chat {chat} names environment snapshot {snapshot}, whose file is missing, \
                     so the chat cannot run until it is bound again. Run quip session \
                     refresh-env {chat} from a terminal with the environment it needs, or /env \
                     refresh in that chat.",
                    chat = first.session_id,
                    snapshot = first.environment,
                )
                .as_str()
            )
        );
        for (line, missing) in lines[..10].iter().zip(&missing) {
            assert!(line.2.starts_with(&format!("Chat {} ", missing.session_id)));
        }
        assert_eq!(
            lines[10],
            (
                SNAPSHOTS,
                "notice",
                "2 more chats name missing environment snapshots; quip env list lists them."
            )
        );
        assert_eq!(
            lines[11],
            (
                SNAPSHOTS,
                "ok",
                "5 environment snapshot files; 2 that no chat names were last modified over an \
                 hour ago. quip env purge deletes them."
            )
        );

        let mut report = empty();
        let mut snapshots = EnvironmentPage {
            items: vec![item(0, 0, NOW - 2 * HOUR), item(1, 0, NOW)],
            missing: missing[..11].to_vec(),
            ..EnvironmentPage::default()
        };
        report_snapshots(&mut report, &snapshots, NOW);
        let lines = self::lines(&report);
        assert_eq!(
            &lines[10..],
            [
                (
                    SNAPSHOTS,
                    "notice",
                    "1 more chat names a missing environment snapshot; quip env list lists it."
                ),
                (
                    SNAPSHOTS,
                    "ok",
                    "2 environment snapshot files; 1 that no chat names was last modified over \
                     an hour ago. quip env purge deletes it."
                ),
            ]
        );
        snapshots.items.clear();
        snapshots.items.push(item(1, 0, 0));
        snapshots.missing.clear();
        let mut report = empty();
        report_snapshots(&mut report, &snapshots, NOW);
        assert_eq!(
            self::lines(&report),
            [(
                SNAPSHOTS,
                "ok",
                "1 environment snapshot file; none that no chat names is over an hour old."
            )]
        );
        let mut report = empty();
        report_snapshots(&mut report, &EnvironmentPage::default(), NOW);
        assert_eq!(
            self::lines(&report),
            [(SNAPSHOTS, "ok", "No environment snapshot files.")]
        );
    }

    fn http(enabled: bool, auth: AuthReference) -> McpServerSettings {
        McpServerSettings::StreamableHttp {
            enabled,
            url: "https://catalog.example/mcp".into(),
            auth: Some(auth),
        }
    }

    fn environment(name: &str) -> AuthReference {
        AuthReference::Environment { name: name.into() }
    }

    fn snapshot(variables: &[(&str, OsString)]) -> Vec<(OsString, OsString)> {
        variables
            .iter()
            .map(|(name, value)| (OsString::from(name), value.clone()))
            .collect()
    }

    #[test]
    fn credentials_missing_from_root_chats_snapshots_are_named_by_server_and_variable() {
        let mut settings = Settings::default();
        let servers = &mut settings.mcp.servers;
        servers.insert("catalog".into(), http(true, environment("CATALOG_TOKEN")));
        servers.insert("off".into(), http(false, environment("OFF_TOKEN")));
        servers.insert(
            "filed".into(),
            http(
                true,
                AuthReference::File {
                    path: "/private/token".into(),
                },
            ),
        );
        servers.insert("search".into(), http(true, environment("SEARCH_TOKEN")));
        let servers = credential_servers(&settings);
        assert_eq!(
            servers,
            [("catalog", "CATALOG_TOKEN"), ("search", "SEARCH_TOKEN")]
        );
        let secret = OsString::from("doctor-private-value");
        let binary = OsString::from_vec(vec![0xff, b'x']);
        let mut chats: Vec<_> = (0..10).map(|_| SessionId::new()).collect();
        chats.sort();
        // Listed out of order: a notice names its chats in ID order.
        let mut report = empty();
        report_credentials(
            &mut report,
            &servers,
            [
                (&chats[6..10], snapshot(&[("UNRELATED", secret.clone())])),
                (
                    &chats[..2],
                    snapshot(&[
                        ("CATALOG_TOKEN", secret.clone()),
                        ("SEARCH_TOKEN", secret.clone()),
                    ]),
                ),
                (&chats[2..3], snapshot(&[("SEARCH_TOKEN", secret.clone())])),
                (&chats[3..6], snapshot(&[("CATALOG_TOKEN", binary)])),
            ],
        );
        let c = |index: usize| chats[index].to_string();
        assert_eq!(
            lines(&report),
            [
                (
                    CREDENTIALS,
                    "notice",
                    format!(
                        "MCP server catalog: CATALOG_TOKEN is not set in the environment \
                         snapshots of 5 chats ({}, {}, {}, {} and {}). Run /env refresh in those \
                         chats from a terminal that sets it.",
                        c(2),
                        c(6),
                        c(7),
                        c(8),
                        c(9),
                    )
                    .as_str()
                ),
                (
                    CREDENTIALS,
                    "notice",
                    format!(
                        "MCP server catalog: CATALOG_TOKEN is not UTF-8 text in the environment \
                         snapshots of 3 chats ({}, {} and {}). Run /env refresh in those chats \
                         from a terminal that sets it to UTF-8 text.",
                        c(3),
                        c(4),
                        c(5),
                    )
                    .as_str()
                ),
                (
                    CREDENTIALS,
                    "notice",
                    format!(
                        "MCP server search: SEARCH_TOKEN is not set in the environment snapshots \
                         of 7 chats ({}, {}, {}, {}, {} and 2 more). Run /env refresh in those \
                         chats from a terminal that sets it.",
                        c(3),
                        c(4),
                        c(5),
                        c(6),
                        c(7),
                    )
                    .as_str()
                ),
            ]
        );
        assert!(
            report
                .checks
                .iter()
                .all(|check| !check.detail.contains("doctor-private-value"))
        );

        let mut report = empty();
        report_credentials(
            &mut report,
            &servers,
            [(
                &chats[..1],
                snapshot(&[
                    ("CATALOG_TOKEN", secret.clone()),
                    ("SEARCH_TOKEN", secret.clone()),
                ]),
            )],
        );
        assert_eq!(
            lines(&report),
            [(
                CREDENTIALS,
                "ok",
                "The environment snapshot of 1 chat sets the variables that enabled MCP servers \
                 read credentials from."
            )]
        );
        // One chat is named as such.
        let mut report = empty();
        report_credentials(
            &mut report,
            &servers,
            [(&chats[..1], snapshot(&[("CATALOG_TOKEN", secret)]))],
        );
        assert_eq!(
            lines(&report),
            [(
                CREDENTIALS,
                "notice",
                format!(
                    "MCP server search: SEARCH_TOKEN is not set in the environment snapshot of \
                     chat {}. Run /env refresh in that chat from a terminal that sets it.",
                    c(0)
                )
                .as_str()
            )]
        );
        // Nothing checked, nothing said.
        let mut report = empty();
        report_credentials(&mut report, &servers, []);
        assert!(report.checks.is_empty());
    }
}
