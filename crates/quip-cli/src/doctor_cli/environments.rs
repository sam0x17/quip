//! The doctor's checks of environment snapshots: chats whose snapshot cannot
//! be loaded, because its file is gone, is not a private regular file or is
//! not a snapshot this build can read, snapshots that no chat names and a
//! purge would delete, and the credentials that enabled MCP servers read
//! from chats' snapshots. They report snapshot and chat IDs, counts, and
//! server and variable names from the settings, never a name or value from a
//! snapshot.

use super::{Report, Status};
use quip_runtime::{
    EnvironmentStore, RuntimePaths, Settings, SettingsStore,
    binding::{self, BindingCheck},
};
use quip_types::*;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SNAPSHOTS: &str = "environment_snapshots";
const CREDENTIALS: &str = "mcp_credentials";
/// The chats whose snapshot cannot be loaded that the report names one by
/// one.
const NAMED_MISSING: usize = 10;
/// The chats a credential notice names.
const NAMED_CHATS: usize = 5;
/// How long the report waits for the snapshots to be read.
const READ_TIMEOUT: Duration = Duration::from_secs(8);
/// How long root chats' snapshots are loaded, from the start of the read,
/// so that loading stops before the report stops waiting.
const LOAD_BUDGET: Duration = Duration::from_secs(6);

/// The snapshot checks of a state directory bound to these directories. The
/// directory and the journal are read once, directly, whether or not the
/// daemon runs: the journal is opened read-only, which a running daemon does
/// not notice, and one pass costs no more than a page of `quip env list`
/// through the daemon, so a large store does not run out of time.
pub(super) async fn check(report: &mut Report, paths: &RuntimePaths) {
    let paths = paths.clone();
    let deadline = Instant::now() + LOAD_BUDGET;
    check_with_reader(report, READ_TIMEOUT, move || inspect(&paths, deadline)).await;
}

fn inspect(paths: &RuntimePaths, deadline: Instant) -> Result<Option<Found>, String> {
    // Without a binding to these directories there are no snapshots of
    // theirs to read; the daemon and service checks say why.
    if !matches!(binding::check(paths), BindingCheck::Bound) {
        return Ok(None);
    }
    // Settings that do not load were reported by `desired_settings`.
    let servers: Vec<(String, String)> = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .map(|snapshot| {
            credential_servers(&snapshot.settings)
                .into_iter()
                .map(|(name, variable)| (name.to_owned(), variable.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    read(paths, &servers, deadline).map(Some)
}

async fn check_with_reader(
    report: &mut Report,
    timeout: Duration,
    read: impl FnOnce() -> Result<Option<Found>, String> + Send + 'static,
) {
    // Dropping a Tokio runtime waits for its blocking pool, even after
    // timeout. A stalled filesystem must not prevent the doctor exiting.
    let (send, receive) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = send.send(read());
    });
    let found = match tokio::time::timeout(timeout, receive).await {
        Ok(Ok(Ok(Some(found)))) => found,
        Ok(Ok(Ok(None))) => return,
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
    report_snapshots(report, &found, now);
    report_credentials(report, &found.credentials);
}

/// What the snapshot checks read.
#[derive(Default)]
struct Found {
    /// Every snapshot, and the chats to refresh for those whose file is gone
    /// or is not a private regular file.
    page: EnvironmentPage,
    /// The snapshots of root chats that did not load, with why and the root
    /// chats that name them.
    unloadable: Vec<(EnvironmentId, EnvironmentProblem, Vec<SessionId>)>,
    /// The credentials that the snapshots that loaded lack.
    credentials: CredentialGaps,
    /// The snapshots of root chats left unread when loading ran out of time.
    unread: usize,
    /// The snapshots of root chats there are to read.
    roots: usize,
    /// Why the snapshots of root chats could not be read at all.
    load_error: Option<String>,
}

/// Read every snapshot in one pass, then load each snapshot of a root chat
/// as a turn of that chat would, until `deadline`: to see that it loads, and
/// which of the credentials `servers` read it lacks. Only root chats connect
/// to MCP servers, and an agent chat usually shares its root's snapshot.
fn read(
    paths: &RuntimePaths,
    servers: &[(String, String)],
    deadline: Instant,
) -> Result<Found, String> {
    let survey = quip_runtime::survey_offline(paths).map_err(|error| error.to_string())?;
    let roots: Vec<_> = survey
        .page
        .items
        .iter()
        .filter_map(|item| Some((item.id, survey.roots.get(&item.id)?)))
        .collect();
    let mut found = Found {
        roots: roots.len(),
        ..Found::default()
    };
    let store = if roots.is_empty() {
        None
    } else {
        match EnvironmentStore::open(&paths.state) {
            Ok(store) => Some(store),
            Err(error) => {
                found.load_error = Some(error.to_string());
                None
            }
        }
    };
    if let Some(store) = store {
        for (index, (id, chats)) in roots.iter().enumerate() {
            if Instant::now() >= deadline {
                found.unread = roots.len() - index;
                break;
            }
            match store.load(*id) {
                Ok(variables) => found.credentials.add(servers, chats, &variables),
                Err(error) => {
                    found
                        .unloadable
                        .push((*id, EnvironmentStore::problem(&error), chats.to_vec()));
                }
            }
        }
    }
    found.page = survey.page;
    Ok(found)
}

/// One warning for each chat whose snapshot cannot be loaded, up to
/// [`NAMED_MISSING`], and a line with the snapshots that no chat names and
/// that are old enough for `quip env purge` to delete.
fn report_snapshots(report: &mut Report, found: &Found, now: TimestampMs) {
    let snapshots = &found.page;
    let missing = snapshots.missing.iter().map(|holder| {
        (
            holder.session_id,
            holder.environment,
            EnvironmentProblem::Missing,
        )
    });
    let unreadable = snapshots.unreadable.iter().map(|holder| {
        (
            holder.session_id,
            holder.environment,
            EnvironmentProblem::Unreadable,
        )
    });
    let unloadable = found
        .unloadable
        .iter()
        .flat_map(|(snapshot, problem, chats)| {
            chats.iter().map(move |chat| (*chat, *snapshot, *problem))
        });
    let mut refresh = missing.chain(unreadable).chain(unloadable);
    for (chat, snapshot, problem) in refresh.by_ref().take(NAMED_MISSING) {
        let reason = match problem {
            EnvironmentProblem::Missing => "whose file is missing",
            EnvironmentProblem::Invalid => "whose file is not a snapshot this build can read",
            _ => "whose file is not a private regular file of this user or cannot be read",
        };
        report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "Chat {chat} names environment snapshot {snapshot}, {reason}, so the chat cannot \
                 run until it is bound again. Run quip session refresh-env {chat} from a \
                 terminal with the environment it needs, or /env refresh in that chat."
            ),
        );
    }
    match refresh.count() {
        0 => {}
        1 => report.record(
            SNAPSHOTS,
            Status::Notice,
            "1 more chat cannot run until it is bound again; quip env list names the chats \
             whose snapshot file is missing or unreadable.",
        ),
        more => report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "{more} more chats cannot run until they are bound again; quip env list names \
                 the chats whose snapshot file is missing or unreadable."
            ),
        ),
    }
    if let Some(error) = &found.load_error {
        report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "Could not read the environment snapshots of root chats, so they were not \
                 checked for problems or MCP credentials: {error}."
            ),
        );
    }
    if found.unread > 0 {
        report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "Reading the environment snapshots of root chats took too long: {} of {} were \
                 not checked for problems or MCP credentials.",
                found.unread, found.roots,
            ),
        );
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

/// The root chats whose snapshots lack the credentials that enabled MCP
/// servers read from them.
#[derive(Default)]
struct CredentialGaps {
    /// How many root chats' snapshots were checked against at least one
    /// server.
    checked: usize,
    /// The chats whose snapshot does not set the variable, and those whose
    /// snapshot sets it to bytes that are not UTF-8, by server and variable.
    gaps: BTreeMap<(String, String), [Vec<SessionId>; 2]>,
}

impl CredentialGaps {
    /// Check the snapshot `variables` that `chats` name against each server
    /// in `servers` and the variable it reads its credential from. The
    /// values are read only to see that they are UTF-8 text, as the server's
    /// connection does.
    fn add(
        &mut self,
        servers: &[(String, String)],
        chats: &[SessionId],
        variables: &[(OsString, OsString)],
    ) {
        if servers.is_empty() {
            return;
        }
        self.checked = self.checked.saturating_add(chats.len());
        for (name, variable) in servers {
            let slot = match variables.iter().find(|(key, _)| key == variable.as_str()) {
                None => 0,
                Some((_, value)) if value.to_str().is_none() => 1,
                Some(_) => continue,
            };
            self.gaps
                .entry((name.clone(), variable.clone()))
                .or_default()[slot]
                .extend_from_slice(chats);
        }
    }
}

/// A notice for each server and variable that root chats' snapshots lack,
/// naming the chats, or a line saying the snapshots checked set them all.
/// Only names from the settings, chat IDs and counts are reported.
fn report_credentials(report: &mut Report, credentials: &CredentialGaps) {
    let checked = credentials.checked;
    if checked == 0 {
        return;
    }
    if credentials.gaps.is_empty() {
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
    for ((server, variable), [unset, binary]) in &credentials.gaps {
        for (chats, problem, value) in [
            (unset, "is not set in", "sets it"),
            (binary, "is not UTF-8 text in", "sets it to UTF-8 text"),
        ] {
            if chats.is_empty() {
                continue;
            }
            let mut chats = chats.clone();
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
    let list = if named.is_empty() {
        last
    } else {
        format!("{} and {last}", named.join(", "))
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
            commit: "unknown",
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

    #[test]
    fn a_stalled_snapshot_read_does_not_keep_the_doctor_alive() {
        use std::sync::mpsc::channel;
        let (release, held) = channel::<()>();
        let (exited, exit) = channel();
        let doctor = std::thread::spawn(move || {
            let mut report = empty();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(check_with_reader(
                &mut report,
                Duration::from_millis(10),
                move || {
                    let _ = held.recv();
                    Ok(None)
                },
            ));
            drop(runtime);
            exited.send(report).unwrap();
        });
        let result = exit.recv_timeout(Duration::from_secs(5));
        drop(release);
        doctor.join().unwrap();
        assert_eq!(
            lines(&result.expect("runtime shutdown waited for the snapshot reader")),
            [(
                SNAPSHOTS,
                "notice",
                "Listing the environment snapshots timed out."
            )]
        );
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

    fn found(page: EnvironmentPage) -> Found {
        Found {
            page,
            ..Found::default()
        }
    }

    /// The notice for a chat that cannot load its snapshot for `reason`.
    fn refresh(chat: SessionId, snapshot: EnvironmentId, reason: &str) -> String {
        format!(
            "Chat {chat} names environment snapshot {snapshot}, {reason}, so the chat cannot run \
             until it is bound again. Run quip session refresh-env {chat} from a terminal with \
             the environment it needs, or /env refresh in that chat."
        )
    }

    #[test]
    fn each_chat_whose_snapshot_is_gone_gets_the_refresh_command_and_old_unnamed_ones_are_counted()
    {
        let mut missing: Vec<_> = (0..12)
            .map(|_| SnapshotHolder {
                environment: EnvironmentId::new(),
                session_id: SessionId::new(),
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
        report_snapshots(&mut report, &found(snapshots), NOW);
        let lines = self::lines(&report);
        assert_eq!(lines.len(), 12);
        let first = &missing[0];
        assert_eq!(
            lines[0],
            (
                SNAPSHOTS,
                "notice",
                refresh(first.session_id, first.environment, "whose file is missing").as_str()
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
                "2 more chats cannot run until they are bound again; quip env list names the \
                 chats whose snapshot file is missing or unreadable."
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
        report_snapshots(&mut report, &found(snapshots.clone()), NOW);
        let lines = self::lines(&report);
        assert_eq!(
            &lines[10..],
            [
                (
                    SNAPSHOTS,
                    "notice",
                    "1 more chat cannot run until it is bound again; quip env list names the \
                     chats whose snapshot file is missing or unreadable."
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
        report_snapshots(&mut report, &found(snapshots), NOW);
        assert_eq!(
            self::lines(&report),
            [(
                SNAPSHOTS,
                "ok",
                "1 environment snapshot file; none that no chat names is over an hour old."
            )]
        );
        let mut report = empty();
        report_snapshots(&mut report, &Found::default(), NOW);
        assert_eq!(
            self::lines(&report),
            [(SNAPSHOTS, "ok", "No environment snapshot files.")]
        );
    }

    #[test]
    fn chats_whose_snapshot_is_unreadable_or_does_not_load_get_the_refresh_command_too() {
        let mut snapshots: Vec<_> = (0..4).map(|_| EnvironmentId::new()).collect();
        snapshots.sort();
        let mut chats: Vec<_> = (0..5).map(|_| SessionId::new()).collect();
        chats.sort();
        let holder = |environment, session_id| SnapshotHolder {
            environment,
            session_id,
        };
        let loaded = item(1, 0, NOW);
        let found = Found {
            page: EnvironmentPage {
                items: vec![loaded],
                missing: vec![holder(snapshots[0], chats[0])],
                unreadable: vec![holder(snapshots[1], chats[1])],
                ..EnvironmentPage::default()
            },
            unloadable: vec![
                (
                    snapshots[2],
                    EnvironmentProblem::Invalid,
                    vec![chats[2], chats[3]],
                ),
                (snapshots[3], EnvironmentProblem::Unreadable, vec![chats[4]]),
            ],
            unread: 3,
            roots: 9,
            ..Found::default()
        };
        let mut report = empty();
        report_snapshots(&mut report, &found, NOW);
        let unreadable = "whose file is not a private regular file of this user or cannot be read";
        let invalid = "whose file is not a snapshot this build can read";
        let expected = [
            refresh(chats[0], snapshots[0], "whose file is missing"),
            refresh(chats[1], snapshots[1], unreadable),
            refresh(chats[2], snapshots[2], invalid),
            refresh(chats[3], snapshots[2], invalid),
            refresh(chats[4], snapshots[3], unreadable),
            "Reading the environment snapshots of root chats took too long: 3 of 9 were not \
             checked for problems or MCP credentials."
                .into(),
            "1 environment snapshot file; none that no chat names is over an hour old.".into(),
        ];
        assert_eq!(
            lines(&report)
                .into_iter()
                .map(|(_, _, detail)| detail.to_owned())
                .collect::<Vec<_>>(),
            expected
        );

        // A store that cannot be opened leaves the listing's lines.
        let mut report = empty();
        report_snapshots(
            &mut report,
            &Found {
                page: EnvironmentPage {
                    items: vec![item(1, 0, NOW)],
                    ..EnvironmentPage::default()
                },
                load_error: Some("permission denied".into()),
                roots: 1,
                ..Found::default()
            },
            NOW,
        );
        assert_eq!(
            lines(&report),
            [
                (
                    SNAPSHOTS,
                    "notice",
                    "Could not read the environment snapshots of root chats, so they were not \
                     checked for problems or MCP credentials: permission denied."
                ),
                (
                    SNAPSHOTS,
                    "ok",
                    "1 environment snapshot file; none that no chat names is over an hour old."
                ),
            ]
        );
    }

    fn http(enabled: bool, auth: AuthReference) -> McpServerSettings {
        McpServerSettings::StreamableHttp {
            enabled,
            url: "https://catalog.example/mcp".into(),
            auth: Some(auth),
            connection_scope: Default::default(),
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
        let servers: Vec<_> = servers
            .into_iter()
            .map(|(name, variable)| (name.to_owned(), variable.to_owned()))
            .collect();
        let secret = OsString::from("doctor-private-value");
        let binary = OsString::from_vec(vec![0xff, b'x']);
        let mut chats: Vec<_> = (0..10).map(|_| SessionId::new()).collect();
        chats.sort();
        type Variables = Vec<(OsString, OsString)>;
        let gaps = |loaded: &[(&[SessionId], Variables)]| {
            let mut gaps = CredentialGaps::default();
            for (chats, variables) in loaded {
                gaps.add(&servers, chats, variables);
            }
            let mut report = empty();
            report_credentials(&mut report, &gaps);
            report
        };
        // Listed out of order: a notice names its chats in ID order.
        let report = gaps(&[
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
        ]);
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

        let report = gaps(&[(
            &chats[..1],
            snapshot(&[
                ("CATALOG_TOKEN", secret.clone()),
                ("SEARCH_TOKEN", secret.clone()),
            ]),
        )]);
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
        let report = gaps(&[(&chats[..1], snapshot(&[("CATALOG_TOKEN", secret.clone())]))]);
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
        // Nothing checked, nothing said, and with no server to check the
        // snapshots are not counted.
        assert!(gaps(&[]).checks.is_empty());
        let mut none = CredentialGaps::default();
        none.add(&[], &chats, &snapshot(&[("CATALOG_TOKEN", secret)]));
        let mut report = empty();
        report_credentials(&mut report, &none);
        assert!(report.checks.is_empty());
    }
}
