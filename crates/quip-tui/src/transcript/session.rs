//! The /session report, and Quip's `/env` report drawn the same way. Their
//! snapshots stay in this client's transcript.

use super::{Modifier, Rows, Span, Style, Transcript, safe_text};
use crate::{app::render::format_rate, network::SnapshotState};
use quip_types::{
    ChatModelState, DecodeSpeed, EnvironmentProblem, EnvironmentSource, ModelUsage, Session,
    SessionId, SessionStats,
};

/// A report drawn as /session draws it: bold headings over dim labels.
pub(super) enum SessionInfo {
    /// `/session`.
    Stats(Box<StatsReport>),
    /// `/env`.
    Environment(EnvironmentInfo),
}

impl SessionInfo {
    pub fn render(&self, rows: &mut Rows, width: u16) {
        match self {
            Self::Stats(report) => report.render(rows, width),
            Self::Environment(report) => report.render(rows, width),
        }
    }
}

pub(super) struct StatsReport {
    id: SessionId,
    name: String,
    file: String,
    cwd: String,
    stats: SessionStats,
    context: Option<ContextReport>,
}

/// The chat's requested and effective context ceilings when the report ran.
struct ContextReport {
    requested: Option<u64>,
    local: bool,
    effective: u64,
    limit: u64,
    reason: String,
}

impl Transcript {
    pub(crate) fn show_session_stats(
        &mut self,
        session: &Session,
        file: &str,
        stats: SessionStats,
        models: Option<&ChatModelState>,
    ) {
        let single_line = |text: &str| safe_text(text).replace('\n', " ");
        let context = models
            .filter(|state| state.context_limit > 0)
            .map(|state| ContextReport {
                requested: state.preferences.context_tokens,
                local: state
                    .models
                    .iter()
                    .any(|model| model.id == state.display.model && model.external.is_none()),
                effective: state.display.context_tokens,
                limit: state.context_limit,
                reason: single_line(&state.context_reason),
            });
        self.push_notice(super::NoticeContent::Session(SessionInfo::Stats(Box::new(
            StatsReport {
                id: session.id,
                name: single_line(&session.name),
                file: single_line(file),
                cwd: single_line(session.effective_cwd()),
                stats,
                context,
            },
        ))));
    }
}

/// A report's bold section heading.
fn heading(rows: &mut Rows, width: u16, name: &str) {
    rows.padded(
        name,
        width,
        Style::default().add_modifier(Modifier::BOLD),
        Style::default(),
        false,
    );
}

/// A report line: a dim label and its value.
fn field(rows: &mut Rows, width: u16, label: &str, value: &str, word_wrap: bool) {
    rows.styled(
        &[
            Span::styled(label, crate::palette::role("dim")),
            Span::raw(value),
        ],
        width,
        Style::default(),
        word_wrap,
    );
}

fn generation(rows: &mut Rows, width: u16, speed: &DecodeSpeed) {
    if let (Some(min), Some(avg), Some(max)) = (speed.minimum(), speed.average(), speed.maximum()) {
        field(
            rows,
            width,
            "Speed (tok/s) ",
            &format!(
                "min {} · avg {} · max {} · {} measured",
                format_rate(min),
                format_rate(avg),
                format_rate(max),
                number(speed.samples)
            ),
            true,
        );
    } else {
        field(rows, width, "Speed ", "unmeasured", true);
    }
    if let Some(ms) = speed.first_ms() {
        field(
            rows,
            width,
            "First output ",
            &format!("{ms:.0} ms avg · {} measured", number(speed.first_samples)),
            true,
        );
    }
}

fn configuration(group: &ModelUsage) -> String {
    if group.other {
        return "Other configurations".into();
    }
    let label =
        |value: Option<&str>, unknown: &str| safe_text(value.unwrap_or(unknown)).replace('\n', " ");
    let mut backend = label(group.backend.as_deref(), "unknown backend");
    if let Some(device) = group.hardware {
        backend.push_str(" · ");
        backend.push_str(device.label());
    }
    format!(
        "{} · {} · {} · {}",
        label(group.model.as_deref(), "unknown model"),
        backend,
        label(group.effort.as_deref(), "unknown effort"),
        group.context_tokens.map_or_else(
            || "unknown context".into(),
            |n| format!("{} context", number(n))
        )
    )
}

fn breakdown(rows: &mut Rows, width: u16, groups: &[ModelUsage]) {
    // A daemon without a breakdown still supplies the original session report.
    if groups.is_empty() {
        return;
    }
    let mut overall = DecodeSpeed::default();
    for group in groups {
        overall.merge(&group.speed);
    }
    rows.spacer();
    heading(rows, width, "Generation");
    generation(rows, width, &overall);
    if overall.samples > 0 {
        field(
            rows,
            width,
            "",
            "Speed starts at first output. The average is weighted by decoding time.",
            true,
        );
    }
    for group in groups {
        rows.spacer();
        heading(rows, width, &configuration(group));
        let usage = &group.usage;
        field(
            rows,
            width,
            "Tokens ",
            &format!(
                "{} in · {} out · {} total · {} {}",
                number(usage.input),
                number(usage.output),
                number(usage.input.saturating_add(usage.output)),
                number(group.requests),
                if group.requests == 1 {
                    "usage record"
                } else {
                    "usage records"
                }
            ),
            true,
        );
        generation(rows, width, &group.speed);
    }
}

impl StatsReport {
    fn render(&self, rows: &mut Rows, width: u16) {
        let heading = |rows: &mut Rows, name| heading(rows, width, name);
        let field = |rows: &mut Rows, label, value: &str| field(rows, width, label, value, false);
        heading(rows, "Session Info");
        rows.spacer();
        if !self.name.is_empty() {
            field(rows, "Name: ", &self.name);
        }
        field(rows, "File: ", &self.file);
        field(rows, "ID: ", &self.id.to_string());
        field(rows, "Directory: ", &self.cwd);
        rows.spacer();
        heading(rows, "Messages");
        field(rows, "Total: ", &self.stats.total_messages.to_string());
        field(rows, "User: ", &self.stats.user_messages.to_string());
        field(
            rows,
            "Assistant: ",
            &self.stats.assistant_messages.to_string(),
        );
        field(
            rows,
            "Tools: ",
            &format!(
                "{} calls, {} results",
                self.stats.tool_calls, self.stats.tool_results
            ),
        );
        rows.spacer();
        heading(rows, "Tokens");
        let usage = &self.stats.usage;
        field(rows, "Input: ", &number(usage.input));
        if usage.input > 0 && (usage.cache_read > 0 || usage.cache_write > 0) {
            let hit_rate = 100.0 * usage.cache_read as f64 / usage.input as f64;
            field(
                rows,
                "  Cached: ",
                &format!("{} ({hit_rate:.1}%)", number(usage.cache_read)),
            );
            let mut uncached = number(usage.input.saturating_sub(usage.cache_read));
            if usage.cache_write > 0 {
                uncached.push_str(&format!(
                    " ({} written to cache)",
                    number(usage.cache_write)
                ));
            }
            field(rows, "  Uncached: ", &uncached);
        }
        field(rows, "Output: ", &number(usage.output));
        field(
            rows,
            "Total: ",
            &number(usage.input.saturating_add(usage.output)),
        );
        breakdown(rows, width, &self.stats.by_model);
        rows.spacer();
        heading(rows, "Cache Warming");
        field(rows, "Mode: ", "off");
        field(rows, "Status: ", "Inactive (cache warming unavailable)");
        if self.stats.cost_usd > 0.0 {
            rows.spacer();
            heading(rows, "Cost");
            field(rows, "Total: ", &format!("${:.3}", self.stats.cost_usd));
        }
        if let Some(context) = &self.context {
            rows.spacer();
            heading(rows, "Context");
            let chat = match context.requested {
                None if context.local && context.effective < context.limit => {
                    format!("{} tokens (automatic)", number(context.effective))
                }
                None => format!(
                    "{} tokens (max; follows the effective ceiling)",
                    number(context.effective)
                ),
                Some(requested) if requested > context.effective => format!(
                    "{} tokens (requested {}; clamped to the effective ceiling)",
                    number(context.effective),
                    number(requested)
                ),
                Some(_) => format!("{} tokens (requested in /model)", number(context.effective)),
            };
            field(rows, "Chat ceiling: ", &chat);
            field(
                rows,
                "Effective ceiling: ",
                &format!("{} tokens ({})", number(context.limit), context.reason),
            );
        }
    }
}

/// The body of `/env` in an ephemeral chat.
const EPHEMERAL: &str =
    "Ephemeral chats keep their environment in daemon memory; it cannot be refreshed.";

/// Quip's `/env` report. Upstream has none: it runs in the environment of the
/// process that opens a session, where Quip keeps a snapshot for each chat.
/// It holds counts and paths, never a variable's name or value.
pub(super) enum EnvironmentInfo {
    /// An ephemeral chat keeps its environment in the daemon's memory.
    Ephemeral,
    /// Labelled lines. The last one, with an empty label, can be advice.
    Persistent(Vec<(&'static str, String)>),
}

impl Transcript {
    /// `/env` for a persistent chat, with its snapshot as this client
    /// compared it with its own environment.
    pub(crate) fn show_environment(&mut self, session: &Session, snapshot: SnapshotState) {
        self.push_notice(super::NoticeContent::Session(SessionInfo::Environment(
            EnvironmentInfo::Persistent(environment_lines(session, snapshot, local_minute)),
        )));
    }

    pub(crate) fn show_ephemeral_environment(&mut self) {
        self.push_notice(super::NoticeContent::Session(SessionInfo::Environment(
            EnvironmentInfo::Ephemeral,
        )));
    }
}

impl EnvironmentInfo {
    fn render(&self, rows: &mut Rows, width: u16) {
        heading(rows, width, "Environment");
        rows.spacer();
        match self {
            Self::Ephemeral => field(rows, width, "", EPHEMERAL, true),
            Self::Persistent(lines) => {
                for (label, value) in lines {
                    field(rows, width, label, value, true);
                }
            }
        }
    }
}

/// The report's lines. `time` shows a refresh's time, in milliseconds since
/// the epoch.
fn environment_lines(
    session: &Session,
    snapshot: SnapshotState,
    time: impl Fn(u64) -> Option<String>,
) -> Vec<(&'static str, String)> {
    let single_line = |text: &str| safe_text(text).replace('\n', " ");
    let mut lines = Vec::new();
    // A chat that was never bound has no revision to speak of.
    if snapshot != SnapshotState::NotBound {
        lines.push(("Revision: ", revision(session, time)));
    }
    let variables = match snapshot {
        SnapshotState::NotBound => "none captured".into(),
        SnapshotState::Unusable(EnvironmentProblem::Missing) => "snapshot missing".into(),
        SnapshotState::Unusable(EnvironmentProblem::Invalid) => "snapshot invalid".into(),
        SnapshotState::Unusable(_) => "snapshot unreadable".into(),
        SnapshotState::Loaded { variables, .. } => number(variables as u64),
    };
    lines.push(("Variables: ", variables));
    lines.push(("Directory: ", single_line(&session.cwd)));
    if let Some(directory) = session
        .binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.as_deref())
    {
        lines.push(("Directory override: ", single_line(directory)));
    }
    lines.push(match snapshot {
        SnapshotState::Loaded { differing: 0, .. } => {
            ("This terminal: ", "matches the snapshot.".into())
        }
        SnapshotState::Loaded { differing, .. } => (
            "This terminal: ",
            format!(
                "{} variable{} differ{}. Use /env refresh to replace the snapshot.",
                number(differing as u64),
                if differing == 1 { "" } else { "s" },
                if differing == 1 { "s" } else { "" },
            ),
        ),
        SnapshotState::NotBound => (
            "",
            "Use /env refresh to bind this terminal's environment.".into(),
        ),
        SnapshotState::Unusable(_) => (
            "",
            "Use /env refresh to capture this terminal's environment.".into(),
        ),
    });
    lines
}

/// The environment revision and how the chat got its snapshot.
fn revision(session: &Session, time: impl Fn(u64) -> Option<String>) -> String {
    let revision = session.environment_revision();
    let source = match session.environment_source() {
        EnvironmentSource::Created => "captured when the chat was created".to_owned(),
        EnvironmentSource::Imported => "bound on import".into(),
        EnvironmentSource::Refreshed => match session
            .binding
            .as_ref()
            .and_then(|binding| time(binding.environment_bound_at))
        {
            Some(at) => format!("refreshed {at}"),
            None => "refreshed".into(),
        },
        // The whole ID, which `/resume` takes. Its first characters are a
        // creation time, which chats made in the same minute share.
        EnvironmentSource::Inherited { from } => format!("inherited from {from}"),
        // Written by a newer build.
        EnvironmentSource::Unknown => return revision.to_string(),
    };
    format!("{revision} ({source})")
}

/// `timestamp`, in milliseconds since the epoch, as `YYYY-MM-DD HH:MM` in
/// this machine's time zone, or in UTC when that is unknown.
pub(super) fn local_minute(timestamp: u64) -> Option<String> {
    minute_in(timestamp, |date| {
        time::UtcOffset::local_offset_at(date).ok()
    })
}

/// `timestamp` at the offset `zone` gives for it, or in UTC when it gives
/// none.
fn minute_in(
    timestamp: u64,
    zone: impl FnOnce(time::OffsetDateTime) -> Option<time::UtcOffset>,
) -> Option<String> {
    let date =
        time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(timestamp) * 1_000_000).ok()?;
    let date = date.checked_to_offset(zone(date).unwrap_or(time::UtcOffset::UTC))?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute()
    ))
}

fn number(value: u64) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (i, c) in digits.char_indices() {
        if i != 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, SessionBinding};

    fn chat() -> Session {
        let id = SessionId::new();
        Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/Users/sam/work/quip".into(),
            name: "chat".into(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        }
    }

    fn bound(session: &mut Session, revision: u64, source: EnvironmentSource) {
        session.binding = Some(SessionBinding {
            environment_revision: revision,
            environment_bound_at: 1_796_825_007_000,
            environment_source: source,
            cwd_override: None,
        });
    }

    fn lines(session: &Session, snapshot: SnapshotState) -> Vec<String> {
        environment_lines(session, snapshot, |at| {
            (at == 1_796_825_007_000).then(|| "2026-12-09 14:03".to_owned())
        })
        .into_iter()
        .map(|(label, value)| format!("{label}{value}"))
        .collect()
    }

    #[test]
    fn the_report_names_the_revision_counts_and_directories() {
        let mut session = chat();
        assert_eq!(
            lines(
                &session,
                SnapshotState::Loaded {
                    variables: 61,
                    differing: 0
                }
            ),
            [
                "Revision: 1 (captured when the chat was created)",
                "Variables: 61",
                "Directory: /Users/sam/work/quip",
                "This terminal: matches the snapshot.",
            ]
        );
        bound(&mut session, 2, EnvironmentSource::Refreshed);
        session.binding.as_mut().unwrap().cwd_override = Some("/Users/sam/work/quip-moved".into());
        assert_eq!(
            lines(
                &session,
                SnapshotState::Loaded {
                    variables: 1_024,
                    differing: 3
                }
            ),
            [
                "Revision: 2 (refreshed 2026-12-09 14:03)",
                "Variables: 1,024",
                "Directory: /Users/sam/work/quip",
                "Directory override: /Users/sam/work/quip-moved",
                "This terminal: 3 variables differ. Use /env refresh to replace the snapshot.",
            ]
        );
        bound(&mut session, 3, EnvironmentSource::Imported);
        assert_eq!(
            lines(
                &session,
                SnapshotState::Loaded {
                    variables: 2,
                    differing: 1
                }
            )[..2],
            ["Revision: 3 (bound on import)", "Variables: 2"]
        );
        assert_eq!(
            lines(
                &session,
                SnapshotState::Loaded {
                    variables: 2,
                    differing: 1
                }
            )
            .last()
            .unwrap(),
            "This terminal: 1 variable differs. Use /env refresh to replace the snapshot."
        );
        bound(&mut session, 4, EnvironmentSource::Unknown);
        assert_eq!(
            lines(
                &session,
                SnapshotState::Unusable(EnvironmentProblem::Missing)
            )[0],
            "Revision: 4"
        );
    }

    #[test]
    fn a_childs_source_names_its_parent_and_a_lost_time_is_left_out() {
        // Two parents created in the same minute share their first characters.
        let parent: SessionId = "0193a1b2-c3d4-7e5f-8a6b-1c2d3e4f5a6b".parse().unwrap();
        let sibling: SessionId = "0193a1b2-c3d4-7e5f-8a6b-1c2d3e4f5a6c".parse().unwrap();
        let mut session = chat();
        session.parent_id = Some(parent);
        let loaded = SnapshotState::Loaded {
            variables: 1,
            differing: 0,
        };
        assert_eq!(
            lines(&session, loaded)[0],
            "Revision: 1 (inherited from 0193a1b2-c3d4-7e5f-8a6b-1c2d3e4f5a6b)"
        );
        session.parent_id = Some(sibling);
        assert_eq!(
            lines(&session, loaded)[0],
            "Revision: 1 (inherited from 0193a1b2-c3d4-7e5f-8a6b-1c2d3e4f5a6c)"
        );
        // The ID shown is one `/resume` takes.
        let shown = lines(&session, loaded)[0].clone();
        let shown = shown
            .strip_prefix("Revision: 1 (inherited from ")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap();
        assert_eq!(shown.parse::<SessionId>().unwrap(), sibling);
        bound(&mut session, 2, EnvironmentSource::Refreshed);
        session.binding.as_mut().unwrap().environment_bound_at = 7;
        assert_eq!(lines(&session, loaded)[0], "Revision: 2 (refreshed)");
    }

    #[test]
    fn a_snapshot_that_cannot_be_used_asks_for_a_refresh() {
        let mut session = chat();
        session.cwd = "/gone\nproject".into();
        for (problem, variables) in [
            (EnvironmentProblem::Missing, "snapshot missing"),
            (EnvironmentProblem::Invalid, "snapshot invalid"),
            (EnvironmentProblem::Unreadable, "snapshot unreadable"),
        ] {
            assert_eq!(
                lines(&session, SnapshotState::Unusable(problem)),
                [
                    "Revision: 1 (captured when the chat was created)".to_owned(),
                    format!("Variables: {variables}"),
                    "Directory: /gone project".into(),
                    "Use /env refresh to capture this terminal's environment.".into(),
                ]
            );
        }
        assert_eq!(
            lines(&session, SnapshotState::NotBound),
            [
                "Variables: none captured",
                "Directory: /gone project",
                "Use /env refresh to bind this terminal's environment.",
            ]
        );
    }

    #[test]
    fn a_refresh_time_is_shown_to_the_minute_in_the_given_zone() {
        let at = 1_796_825_007_000;
        let ahead = time::UtcOffset::from_hms(10, 30, 0).unwrap();
        assert_eq!(
            minute_in(at, |_| Some(ahead)).as_deref(),
            Some("2026-12-10 00:33")
        );
        // An unknown zone shows UTC.
        assert_eq!(minute_in(at, |_| None).as_deref(), Some("2026-12-09 14:03"));
        assert_eq!(minute_in(u64::MAX, |_| None), None);
        // The report uses this machine's zone for that moment.
        let date = time::OffsetDateTime::from_unix_timestamp(1_796_825_007).unwrap();
        let local = time::UtcOffset::local_offset_at(date).unwrap_or(time::UtcOffset::UTC);
        assert_eq!(local_minute(at), minute_in(at, |_| Some(local)));
    }
}
