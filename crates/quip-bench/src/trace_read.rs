//! Reading the performance trace (design 4.11): the files that a traced
//! daemon and terminal client write with `QUIP_PERF_TRACE`, checked for
//! completeness, and the figures the traced pass gates on.
//!
//! A file is complete when its first record is `start`, its last is `end`
//! with no dropped records, and every line parses; the harness uses nothing
//! from an incomplete file. Records carry the host's monotonic clock in
//! microseconds (`quip_runtime::perf_trace::now_us`), which the harness reads
//! too, so windows the harness timed select records from any process.

use crate::Error;
use quip_runtime::perf_trace::{self, Frame, Ipc, JournalJob, Record, Span};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The client's mark at the end of an attach.
pub const ATTACH_DONE: &str = "attach_done";

/// One process's trace file.
#[derive(Clone, Debug)]
pub struct TraceFile {
    pub path: PathBuf,
    /// `daemon` or `tui`, from the `start` record.
    pub role: String,
    pub pid: u32,
    /// When the process opened the trace.
    pub started_us: u64,
    pub records: Vec<Record>,
    /// Why the file is incomplete; empty when it is complete.
    pub problems: Vec<String>,
}

impl TraceFile {
    /// Reads and checks one file.
    pub fn read(path: &Path) -> Result<Self, Error> {
        let lines = quip_runtime::perf_trace::read_file(path)?;
        let mut file = Self {
            path: path.to_owned(),
            role: String::new(),
            pid: 0,
            started_us: 0,
            records: Vec::with_capacity(lines.len()),
            problems: Vec::new(),
        };
        let total = lines.len();
        for (index, line) in lines.into_iter().enumerate() {
            match line {
                Ok(record) => file.records.push(record),
                Err(error) => file
                    .problems
                    .push(format!("line {} does not parse: {error}", index + 1)),
            }
        }
        match file.records.first() {
            Some(Record::Start { role, pid, t_us }) => {
                file.role = role.to_string();
                file.pid = *pid;
                file.started_us = *t_us;
            }
            _ => file
                .problems
                .push("it does not begin with a start record".into()),
        }
        match file.records.last() {
            Some(Record::End { dropped: 0 }) => {}
            Some(Record::End { dropped }) => file.problems.push(format!(
                "it dropped {dropped} records, so it is not a full account"
            )),
            _ => file.problems.push(format!(
                "it has no end record after {total} lines: the process did not finish its trace"
            )),
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !file.role.is_empty() && !name.starts_with(&format!("{}-{}-", file.role, file.pid)) {
            file.problems.push(format!(
                "its name does not match its start record ({} {})",
                file.role, file.pid
            ));
        }
        Ok(file)
    }

    /// The file's name, for messages.
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn complete(&self) -> bool {
        self.problems.is_empty()
    }

    pub fn frames(&self) -> impl Iterator<Item = &Frame> {
        self.records.iter().filter_map(|record| match record {
            Record::Frame(frame) => Some(frame),
            _ => None,
        })
    }

    pub fn ipc(&self) -> impl Iterator<Item = &Ipc> {
        self.records.iter().filter_map(|record| match record {
            Record::Ipc(ipc) => Some(ipc),
            _ => None,
        })
    }

    pub fn jobs(&self) -> impl Iterator<Item = &JournalJob> {
        self.records.iter().filter_map(|record| match record {
            Record::Journal(job) => Some(job),
            _ => None,
        })
    }

    /// The daemon executor's spans, in the order they ended.
    pub fn spans(&self) -> impl Iterator<Item = &Span> {
        self.records.iter().filter_map(|record| match record {
            Record::Span(span) => Some(span),
            _ => None,
        })
    }

    /// When the first mark named `name` was recorded.
    pub fn mark(&self, name: &str) -> Option<u64> {
        self.records.iter().find_map(|record| match record {
            Record::Mark { t_us, name: mark } if mark == name => Some(*t_us),
            _ => None,
        })
    }
}

/// What a trace must never hold (design 4.11: no content, paths, session
/// names or IDs), as `(description, text)`: a path separator and the
/// synthetic fixtures' content markers. A run adds its chat's ID.
pub const PRIVATE: &[(&str, &str)] = &[
    ("a path separator", "/"),
    ("a fixture's content marker", "⟦quip-"),
];

impl TraceFile {
    /// The descriptions of the `private` texts that appear anywhere in the
    /// file, including lines that do not parse.
    pub fn leaks(&self, private: &[(&str, &str)]) -> Result<Vec<String>, Error> {
        let text = std::fs::read(&self.path)?;
        let text = String::from_utf8_lossy(&text);
        Ok(private
            .iter()
            .filter(|(_, needle)| !needle.is_empty() && text.contains(needle))
            .map(|(what, _)| format!("{} holds {what}", self.name()))
            .collect())
    }
}

/// Every `*.jsonl` trace in `directory`, by file name.
pub fn read_directory(directory: &Path) -> Result<Vec<TraceFile>, Error> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(directory)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    paths.sort();
    paths.iter().map(|path| TraceFile::read(path)).collect()
}

/// A frame's latency (B2f): from the event that made it due to the frame on
/// the terminal, in milliseconds.
pub fn frame_ms(frame: &Frame) -> f64 {
    (frame.event_us + frame.build_us + frame.draw_us) as f64 / 1e3
}

/// The frames that started between `from` and `to`, which an idle client
/// does not draw (design 3). Where the scenario shows the Q logo
/// (`logo_shown`), the logo's own frames are allowed while it is on screen;
/// with the logo out of view, every frame counts, the logo's included.
pub fn idle_frames(client: &TraceFile, from: u64, to: u64, logo_shown: bool) -> Vec<&Frame> {
    client
        .frames()
        .filter(|frame| (from..=to).contains(&frame.t_us))
        .filter(|frame| !(logo_shown && frame.cause == "logo" && frame.logo_visible))
        .collect()
}

/// What an action cost during an attach window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ActionIpc {
    /// Requests the client sent.
    pub requests: u64,
    /// Its largest response.
    pub largest_response: u64,
    /// The most bytes of stored records the daemon read for one of its
    /// requests, when the daemon recorded any.
    pub record_bytes: Option<u64>,
}

/// One attach's requests (B4i): before the client's `attach_done` mark, and
/// during the attach and `after` microseconds past it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AttachIpc {
    /// Requests the client sent before `attach_done`.
    pub requests: u64,
    /// Their responses' bytes.
    pub response_bytes: u64,
    /// The actions it sent before `attach_done`.
    pub attach_actions: BTreeSet<String>,
    /// Every action in the window.
    pub actions: BTreeMap<String, ActionIpc>,
    /// Journal jobs tagged `executor` that were queued and ran while the
    /// daemon handled a request in the window, by the request's action:
    /// reads the request waited for that its record bytes leave out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub untagged_jobs: BTreeMap<String, u64>,
}

/// The B4i figures of the client trace's first attach against the daemon's
/// trace of the same run.
pub fn attach_ipc(
    client: &TraceFile,
    daemon: &TraceFile,
    after_us: u64,
) -> Result<AttachIpc, String> {
    let done = client
        .mark(ATTACH_DONE)
        .ok_or_else(|| format!("{} has no {ATTACH_DONE} mark", client.name()))?;
    let from = client.started_us;
    let to = done.saturating_add(after_us);
    let mut attach = AttachIpc::default();
    for ipc in client.ipc().filter(|ipc| ipc.t_us <= to) {
        if ipc.t_us <= done {
            attach.requests += 1;
            attach.response_bytes += ipc.resp_bytes;
            attach.attach_actions.insert(ipc.action.clone());
        }
        let action = attach.actions.entry(ipc.action.clone()).or_default();
        action.requests += 1;
        action.largest_response = action.largest_response.max(ipc.resp_bytes);
    }
    let untagged: Vec<&JournalJob> = daemon
        .jobs()
        .filter(|job| job.action == perf_trace::EXECUTOR)
        .collect();
    for ipc in daemon.ipc().filter(|ipc| (from..=to).contains(&ipc.t_us)) {
        let Some(bytes) = ipc.record_bytes else {
            continue;
        };
        if let Some(action) = attach.actions.get_mut(&ipc.action) {
            action.record_bytes = Some(action.record_bytes.unwrap_or(0).max(bytes));
        }
        let Some(handled) = handled(ipc) else {
            continue;
        };
        let during = untagged
            .iter()
            .filter(|job| {
                let queued = job.t_us.saturating_sub(job.queue_us);
                handled.contains(&queued) && handled.contains(&job.t_us.saturating_add(job.run_us))
            })
            .count() as u64;
        if during > 0 {
            *attach.untagged_jobs.entry(ipc.action.clone()).or_default() += during;
        }
    }
    Ok(attach)
}

/// When the daemon handled a request it recorded: from its decoding to its
/// response being ready.
fn handled(ipc: &Ipc) -> Option<std::ops::RangeInclusive<u64>> {
    let from = ipc.t_us.checked_add(ipc.decode_us?)?;
    Some(from..=from.checked_add(ipc.handle_us?)?)
}

/// How far `large` exceeds `small`, per action of `large` that `include`
/// keeps, largest first; an action `small` lacks counts from zero.
pub fn excess(
    small: &AttachIpc,
    large: &AttachIpc,
    value: impl Fn(&ActionIpc) -> Option<u64>,
    include: impl Fn(&str) -> bool,
) -> Vec<(String, i64)> {
    let mut excess: Vec<(String, i64)> = large
        .actions
        .iter()
        .filter(|(action, _)| include(action))
        .filter_map(|(action, counts)| {
            let large = value(counts)?;
            let small = small.actions.get(action).and_then(&value).unwrap_or(0);
            Some((action.clone(), large as i64 - small as i64))
        })
        .collect();
    excess.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    excess
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn write(directory: &Path, name: &str, records: &[Record], tail: &str) -> PathBuf {
        let path = directory.join(name);
        let mut text = String::new();
        for record in records {
            text.push_str(&serde_json::to_string(record).unwrap());
            text.push('\n');
        }
        text.push_str(tail);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn start(role: &'static str, pid: u32, t_us: u64) -> Record {
        Record::Start {
            role: Cow::Borrowed(role),
            pid,
            t_us,
        }
    }

    fn client(t_us: u64, action: &str, resp_bytes: u64) -> Record {
        Record::Ipc(Ipc {
            t_us,
            action: action.into(),
            rtt_us: Some(50),
            req_bytes: Some(80),
            resp_bytes,
            ..Ipc::default()
        })
    }

    fn served(t_us: u64, action: &str, record_bytes: u64) -> Record {
        Record::Ipc(Ipc {
            t_us,
            action: action.into(),
            decode_us: Some(1),
            handle_us: Some(2),
            encode_us: Some(3),
            resp_bytes: 10,
            record_bytes: Some(record_bytes),
            jobs: Some(1),
            ..Ipc::default()
        })
    }

    fn job(t_us: u64, action: &str, queue_us: u64, run_us: u64) -> Record {
        Record::Journal(JournalJob {
            t_us,
            action: action.into(),
            queue_us,
            run_us,
            record_bytes: 454,
        })
    }

    fn frame_of(t_us: u64, cause: &'static str) -> Frame {
        Frame {
            t_us,
            cause: Cow::Borrowed(cause),
            event_us: 1_000,
            build_us: 2_000,
            draw_us: 500,
            logo_visible: true,
            ..Frame::default()
        }
    }

    fn frame(t_us: u64, cause: &'static str) -> Record {
        Record::Frame(frame_of(t_us, cause))
    }

    fn mark(t_us: u64) -> Record {
        Record::Mark {
            t_us,
            name: Cow::Borrowed(ATTACH_DONE),
        }
    }

    const END: Record = Record::End { dropped: 0 };

    #[test]
    fn incomplete_files_say_why() {
        let directory = tempfile::tempdir().unwrap();
        let complete = write(
            directory.path(),
            "tui-7-0000000a.jsonl",
            &[start("tui", 7, 1), END],
            "",
        );
        assert!(TraceFile::read(&complete).unwrap().complete());
        let cases = [
            (
                "tui-7-0000000b.jsonl",
                vec![start("tui", 7, 1)],
                "",
                "no end record",
            ),
            (
                "tui-7-0000000c.jsonl",
                vec![start("tui", 7, 1), Record::End { dropped: 3 }],
                "",
                "dropped 3 records",
            ),
            ("tui-7-0000000d.jsonl", vec![END], "", "start record"),
            (
                "tui-7-0000000e.jsonl",
                vec![start("tui", 7, 1), END],
                "{\"kind\":\"fr",
                "does not parse",
            ),
            (
                "daemon-8-0000000f.jsonl",
                vec![start("tui", 7, 1), END],
                "",
                "does not match",
            ),
        ];
        for (name, records, tail, reason) in cases {
            let file = TraceFile::read(&write(directory.path(), name, &records, tail)).unwrap();
            assert!(!file.complete(), "{name}");
            assert!(
                file.problems.iter().any(|problem| problem.contains(reason)),
                "{name}: {:?}",
                file.problems
            );
        }
        let all = read_directory(directory.path()).unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all.iter().filter(|file| file.complete()).count(), 1);
    }

    #[test]
    fn private_text_anywhere_in_a_file_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let clean = write(
            directory.path(),
            "tui-7-00000001.jsonl",
            &[start("tui", 7, 1), client(2, "read_branch", 10), END],
            "",
        );
        let id = "0190f3c2-7b1e-7000-8000-000000000001";
        let private = [PRIVATE, &[("the chat's ID", id)]].concat();
        let file = TraceFile::read(&clean).unwrap();
        assert!(file.complete());
        assert_eq!(file.leaks(&private).unwrap(), Vec::<String>::new());
        // A leak is found whether or not the record parses.
        let leaky = write(
            directory.path(),
            "tui-7-00000002.jsonl",
            &[start("tui", 7, 1), client(2, "⟦quip-tail-3⟧", 10), END],
            &format!("{{\"kind\":\"mark\",\"name\":\"/tmp/{id}\"\n"),
        );
        let file = TraceFile::read(&leaky).unwrap();
        assert_eq!(
            file.leaks(&private).unwrap(),
            [
                "tui-7-00000002.jsonl holds a path separator",
                "tui-7-00000002.jsonl holds a fixture's content marker",
                "tui-7-00000002.jsonl holds the chat's ID",
            ]
        );
    }

    #[test]
    fn attach_figures_follow_the_mark_and_the_window() {
        let directory = tempfile::tempdir().unwrap();
        let tui = TraceFile::read(&write(
            directory.path(),
            "tui-1-00000001.jsonl",
            &[
                start("tui", 1, 1_000),
                client(1_100, "get_display_profile", 40),
                client(1_200, "bind_session", 900),
                client(1_300, "read_branch", 70_000),
                frame(1_350, "update"),
                mark(1_400),
                client(1_500, "get_session", 900),
                // Past the window: neither counted nor compared.
                client(2_500, "read_branch", 2_000_000),
                frame(2_000, "logo"),
                frame(2_100, "tick"),
                // A logo frame with the logo scrolled away.
                Record::Frame(Frame {
                    logo_visible: false,
                    ..frame_of(2_200, "logo")
                }),
                END,
            ],
            "",
        ))
        .unwrap();
        let daemon = TraceFile::read(&write(
            directory.path(),
            "daemon-2-00000002.jsonl",
            &[
                start("daemon", 2, 500),
                // Before the client started: another client's.
                served(900, "read_branch", 9_999_999),
                served(1_210, "bind_session", 300),
                served(1_310, "read_branch", 60_000),
                // Handled from 1_311 to 1_313: queued and run then, a job
                // tagged `executor` was work the request left out.
                job(1_312, "executor", 1, 1),
                job(1_312, "read_branch", 1, 1),
                // Queued before the request was decoded, or still running
                // after its response was ready: not the request's.
                job(1_312, "executor", 5, 1),
                job(1_312, "executor", 1, 5),
                served(1_510, "get_session", 300),
                served(1_520, "get_session", 310),
                job(1_600, "executor", 1, 1),
                END,
            ],
            "",
        ))
        .unwrap();
        let attach = attach_ipc(&tui, &daemon, 1_000).unwrap();
        assert_eq!(attach.requests, 3);
        assert_eq!(attach.response_bytes, 70_940);
        assert_eq!(
            attach
                .attach_actions
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["bind_session", "get_display_profile", "read_branch"]
        );
        assert_eq!(
            attach.actions["read_branch"],
            ActionIpc {
                requests: 1,
                largest_response: 70_000,
                record_bytes: Some(60_000),
            }
        );
        assert_eq!(attach.actions["get_session"].record_bytes, Some(310));
        assert_eq!(attach.actions["get_display_profile"].record_bytes, None);
        assert_eq!(
            attach.untagged_jobs,
            BTreeMap::from([("read_branch".to_owned(), 1)])
        );

        let mut larger = attach.clone();
        larger.actions.get_mut("read_branch").unwrap().record_bytes = Some(130_000);
        larger
            .actions
            .get_mut("get_session")
            .unwrap()
            .largest_response = 1_500;
        larger.actions.insert(
            "get_session_stats".into(),
            ActionIpc {
                requests: 1,
                largest_response: 100,
                record_bytes: Some(5_000_000),
            },
        );
        let records = excess(
            &attach,
            &larger,
            |a| a.record_bytes,
            |a| a != "get_session_stats",
        );
        assert_eq!(records[0], ("read_branch".into(), 70_000));
        assert!(
            records
                .iter()
                .all(|(action, _)| action != "get_session_stats")
        );
        let responses = excess(&attach, &larger, |a| Some(a.largest_response), |_| true);
        assert_eq!(responses[0], ("get_session".into(), 600));
        assert!(responses.contains(&("get_session_stats".into(), 100)));

        // Idle frames: with the logo out of view every frame counts, and
        // where the scenario shows it, only the logo's own frames while it
        // is on screen are allowed.
        let idle = |logo_shown| -> Vec<&str> {
            idle_frames(&tui, 1_900, 2_400, logo_shown)
                .iter()
                .map(|frame| frame.cause.as_ref())
                .collect()
        };
        assert_eq!(idle(false), ["logo", "tick", "logo"]);
        assert_eq!(idle(true), ["tick", "logo"]);
        assert_eq!(frame_ms(tui.frames().next().unwrap()), 3.5);

        let unmarked = TraceFile::read(&write(
            directory.path(),
            "tui-3-00000003.jsonl",
            &[start("tui", 3, 1), END],
            "",
        ))
        .unwrap();
        assert!(
            attach_ipc(&unmarked, &daemon, 1_000)
                .unwrap_err()
                .contains("attach_done")
        );
    }
}
