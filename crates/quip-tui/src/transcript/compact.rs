//! One-line rows for tool calls (design 3.1 to 3.3): activity rows for runs
//! of reads, searches, commands and other calls, change rows for edits and
//! writes, and the `⎿` line of each failed command. A row never wraps; when
//! it is too wide, parts are dropped in a fixed order.

use super::{
    EntryKind, Rows, TranscriptTheme, agent,
    group::{CallView, ToolKind},
};
use crate::{links, row_source::RowSource};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{collections::HashSet, time::Duration};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The narrowest a cut target or verb phrase becomes before the next part
/// is dropped.
const MIN_CUT: usize = 8;

/// Leave room for the verb and the padding even on a narrow screen.
pub(super) fn disclosure(open: bool, width: u16) -> &'static str {
    if usize::from(width) < MIN_CUT + 2 + 4 {
        ""
    } else if open {
        "[-] "
    } else {
        "[+] "
    }
}

/// A run of folded calls on one row: one call names its target, more are
/// counted by verb. Failed commands each add a `⎿` line, which outlasts the
/// row's failure mark at narrow widths.
pub(super) fn activity(rows: &mut Rows, width: u16, calls: &[CallView<'_>], open: bool) {
    let failures: Vec<_> = calls
        .iter()
        .filter_map(|call| Some((call, call.exit_failure()?)))
        .collect();
    let mut row = match calls {
        [call] => single(call),
        _ => {
            let mut row = Row::new(group_phrase(calls));
            if !failures.is_empty() {
                row.mark = Some(format!(" · {} failed", failures.len()));
            }
            row
        }
    };
    if let Some(labels) = agent_names(calls) {
        row.lines = Some(labels);
    }
    row.push(rows, width, (calls.len() > 1).then_some(open));
    for (call, code) in failures {
        let last = last_line(call);
        if calls.len() == 1 {
            // The row names the command and its exit; a command that printed
            // nothing names its exit here again.
            let last = last.unwrap_or_else(|| format!("exit {code}"));
            failure_line(rows, width, None, &last);
        } else {
            let command = call.target().unwrap_or_else(|| "command".into());
            let mut facts = format!(" · exit {code}");
            if let Some(lines) = shell_lines(call) {
                facts.push_str(&format!(" · {lines}"));
            }
            if let Some(last) = last {
                facts.push_str(&format!(" · {last}"));
            }
            failure_line(rows, width, Some(&command), &facts);
        }
    }
}

/// An edit or write, or consecutive edits of one path.
pub(super) fn change(rows: &mut Rows, width: u16, calls: &[CallView<'_>], open: bool) {
    let Some(first) = calls.first() else {
        return;
    };
    // A message near its byte limit keeps a call's path but not its target,
    // so the path names the file then; a call without either is counted.
    let target = first.target().or_else(|| {
        let path = &first.preview.detail;
        (!path.is_empty()).then(|| path.clone())
    });
    let verb = match first.kind() {
        ToolKind::Write if first.summary.and_then(|summary| summary.created) == Some(true) => {
            "Created"
        }
        ToolKind::Write => "Wrote",
        _ => "Edited",
    };
    let mut row = Row::target(verb, target).with_path(first);
    if row.phrase.is_empty() {
        row.phrase = vec![
            Phrase::text(&format!("{verb} ")),
            Phrase::count(1),
            Phrase::text(" file"),
        ];
    }
    if first.kind() == ToolKind::Write && first.summary.and_then(|summary| summary.diff).is_none() {
        row.lines = first
            .summary
            .and_then(|summary| summary.lines)
            .map(|lines| plural(lines, "line", "lines"));
    }
    if matches!(first.kind(), ToolKind::Edit | ToolKind::Write) {
        let stats: Option<Vec<_>> = calls
            .iter()
            .map(|call| call.summary.and_then(|summary| summary.diff))
            .collect();
        let edits = (calls.len() > 1).then_some(calls.len());
        let totals = stats.map(|stats| {
            stats.iter().fold((0u64, 0u64), |(added, removed), stat| {
                (
                    added + u64::from(stat.added),
                    removed + u64::from(stat.removed),
                )
            })
        });
        if totals.is_some() || edits.is_some() {
            row.diff = Some(Diff { totals, edits });
        }
    }
    if let [call] = calls {
        row.time = call.duration();
    }
    row.push(rows, width, Some(open));
}

/// Show the current action, target and elapsed time. Edits and writes
/// end in an ellipsis because their content stays hidden. The status
/// line carries the animation for all live calls.
pub(super) fn live(rows: &mut Rows, width: u16, call: &CallView<'_>, elapsed: Option<Duration>) {
    let kind = call.kind();
    let changes = matches!(kind, ToolKind::Edit | ToolKind::Write);
    let target = call.target().or_else(|| {
        let path = &call.preview.detail;
        (changes && !path.is_empty()).then(|| path.clone())
    });
    if kind.agent_row()
        || matches!(
            kind,
            ToolKind::AgentList
                | ToolKind::AgentResult
                | ToolKind::AgentHistory
                | ToolKind::MailRead
        )
    {
        let (verb, name) = agent::live_words(call);
        let mut row = match name {
            Some(name) => Row::target(&verb, Some(name)),
            None => Row::new(vec![Phrase::text(&verb)]),
        };
        row.ellipsis = kind == ToolKind::Spawn;
        row.elapsed = elapsed.and_then(running);
        row.push(rows, width, None);
        return;
    }
    let calling = format!("Calling {}", call.name);
    let (verb, unnamed) = match kind {
        ToolKind::Read => ("Reading", "Reading a file"),
        ToolKind::Search => ("Searching", "Searching files"),
        ToolKind::List => ("Listing", "Listing a directory"),
        ToolKind::WebSearch => ("Searching the web for", "Searching the web"),
        ToolKind::WebFetch => ("Fetching", "Fetching a page"),
        ToolKind::Skill => ("Loading skill", "Loading a skill"),
        ToolKind::Shell => ("Running", "Running a command"),
        ToolKind::Edit => ("Editing", "Editing a file"),
        ToolKind::Write => ("Writing", "Writing a file"),
        ToolKind::AgentList
        | ToolKind::AgentHistory
        | ToolKind::AgentResult
        | ToolKind::MailRead
        | ToolKind::Spawn
        | ToolKind::Agent
        | ToolKind::Plan
        | ToolKind::Other => (calling.as_str(), calling.as_str()),
    };
    let mut row = match target {
        Some(target) => Row::target(verb, Some(target)).with_path(call),
        None => Row::new(vec![Phrase::text(unnamed)]),
    };
    row.ellipsis = changes;
    row.elapsed = elapsed.and_then(running);
    row.push(rows, width, None);
}

/// The row of a run of one call.
fn single(call: &CallView<'_>) -> Row {
    let target = call.target();
    if let Some(job) = call.detached() {
        // The command is still running, so the row has no time or lines,
        // and names the job whose exit arrives later as mail.
        let mut row = match target {
            Some(_) => Row::target("Moved", target),
            None => Row::new(vec![Phrase::text("Moved a command")]),
        };
        row.after = Some(" to the background".into());
        row.lines = Some(format!("job {}", agent::short(job)));
        return row;
    }
    let summary = call.summary;
    let lines = summary.and_then(|summary| summary.lines);
    let mut row = match call.kind() {
        ToolKind::Read => Row::target("Read", target).with_path(call),
        ToolKind::Search => {
            let mut row = Row::target("Searched", target);
            row.lines = lines.map(|lines| plural(lines, "match", "matches"));
            row
        }
        ToolKind::List => Row::target("Listed", target).with_path(call),
        ToolKind::WebSearch => Row::target("Searched the web for", target),
        ToolKind::WebFetch => Row::target("Fetched", target),
        ToolKind::Skill => Row::target("Loaded skill", target),
        ToolKind::AgentHistory | ToolKind::AgentResult => Row::new(vec![Phrase::text(&format!(
            "Read {}",
            agent::result_words(call)
        ))]),
        // Worded as a group of one, counting children or messages.
        ToolKind::AgentList | ToolKind::MailRead => Row::new(Vec::new()),
        ToolKind::Shell => {
            let mut row = Row::target("Ran", target);
            row.lines = shell_lines(call);
            if let Some(code) = call.exit_failure() {
                row.mark = Some(format!(" · exit {code}"));
            }
            row
        }
        ToolKind::Edit
        | ToolKind::Write
        | ToolKind::Spawn
        | ToolKind::Agent
        | ToolKind::Plan
        | ToolKind::Other => match target {
            Some(_) => Row::target(&format!("Called {}", call.name), target),
            None => Row::new(vec![Phrase::text(&format!("Called {}", call.name))]),
        },
    };
    row.time = call.duration();
    if row.phrase.is_empty() {
        row.phrase = group_phrase(std::slice::from_ref(call));
    }
    row
}

/// Name each child once across the whole row, in order of appearance.
/// The phrase names each single history or result read. This detail
/// gives way to counts on narrow screens.
fn agent_names(calls: &[CallView<'_>]) -> Option<String> {
    let mut ids = Vec::new();
    let mut results = Vec::new();
    let mut histories = Vec::new();
    for call in calls {
        match call.agent() {
            Some(agent::AgentCall::List) => {
                let Some((count, children)) = call.listed_agents() else {
                    continue;
                };
                if count > 3 || count != children.len() {
                    return None;
                }
                for id in children {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            Some(agent::AgentCall::Result(id) | agent::AgentCall::History(id)) => {
                let id = (*id)?;
                if call.kind() == ToolKind::AgentHistory {
                    histories.push(id);
                } else {
                    results.push(id);
                }
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            _ => continue,
        }
        if ids.len() > 3 {
            return None;
        }
    }
    let names = calls.first()?.names;
    let shown = [results.as_slice(), histories.as_slice()].map(|calls| match calls {
        [id] => Some(*id),
        _ => None,
    });
    let mut labels = Vec::new();
    let mut missing = 0;
    for id in ids {
        if shown.contains(&Some(id)) {
            continue;
        }
        let label = names.get(&id).map_or("", |s| s.trim());
        if label.is_empty()
            || shown
                .iter()
                .flatten()
                .any(|id| names.get(id).is_some_and(|name| name.trim() == label))
            || labels.contains(&label)
        {
            missing += 1;
        } else {
            labels.push(label);
        }
    }
    (!labels.is_empty()).then(|| {
        let prefix = if shown.iter().any(Option::is_some) {
            "also "
        } else {
            ""
        };
        let mut text = format!("{prefix}{}", labels.join(", "));
        if missing > 0 {
            text.push_str(&format!(", +{missing}"));
        }
        text
    })
}

/// `Read 3 files, searched 2 patterns, ran 1 command`: each verb once, in
/// the order its first call was made, with its count.
fn group_phrase(calls: &[CallView<'_>]) -> Vec<Phrase> {
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Verb {
        Read,
        Image,
        Search,
        List,
        Shell,
        Fetch,
        WebSearch,
        Skill,
        AgentList,
        AgentResult,
        AgentHistory,
        Mail,
        Other,
    }
    let mut order: Vec<(Verb, u64)> = Vec::new();
    let mut paths = HashSet::new();
    let mut mail = HashSet::new();
    // One result read names whose it was.
    let mut result = None;
    let mut history = None;
    let mut listed = None;
    for call in calls {
        let verb = match call.kind() {
            ToolKind::Read if call.image() => Verb::Image,
            ToolKind::Read => Verb::Read,
            ToolKind::Search => Verb::Search,
            ToolKind::List => Verb::List,
            ToolKind::Shell => Verb::Shell,
            ToolKind::WebFetch => Verb::Fetch,
            ToolKind::WebSearch => Verb::WebSearch,
            ToolKind::Skill => Verb::Skill,
            ToolKind::AgentList => {
                listed = call.listed_agents().map(|(count, _)| count as u64);
                Verb::AgentList
            }
            ToolKind::AgentHistory => {
                history.get_or_insert(call);
                Verb::AgentHistory
            }
            ToolKind::AgentResult => {
                result.get_or_insert(call);
                Verb::AgentResult
            }
            ToolKind::MailRead => Verb::Mail,
            ToolKind::Edit
            | ToolKind::Write
            | ToolKind::Spawn
            | ToolKind::Agent
            | ToolKind::Plan
            | ToolKind::Other => Verb::Other,
        };
        // Repeated reads of one path, or of one message, count once; a
        // mail read counts the messages it names.
        let counts = match verb {
            Verb::Read | Verb::Image => u64::from(
                call.preview.detail.is_empty() || paths.insert(call.preview.detail.as_str()),
            ),
            Verb::Mail => match call.agent() {
                Some(agent::AgentCall::MailRead(ids)) if !ids.is_empty() => {
                    let before = mail.len();
                    mail.extend(ids.iter().copied());
                    (mail.len() - before) as u64
                }
                _ => 1,
            },
            _ => 1,
        };
        match order.iter_mut().find(|(seen, _)| *seen == verb) {
            Some((_, count)) => *count += counts,
            None => order.push((verb, counts.max(1))),
        }
    }
    let mut phrase = Vec::new();
    for (index, (verb, count)) in order.into_iter().enumerate() {
        let (word, one, many) = match verb {
            Verb::Read => ("read", "file", "files"),
            Verb::Image => ("read", "image", "images"),
            Verb::Search => ("searched", "pattern", "patterns"),
            Verb::List => ("listed", "directory", "directories"),
            Verb::Shell => ("ran", "command", "commands"),
            Verb::Fetch => ("fetched", "page", "pages"),
            Verb::WebSearch => ("made", "web search", "web searches"),
            Verb::Skill => ("loaded", "skill", "skills"),
            Verb::AgentList => ("checked", "agent", "agents"),
            Verb::AgentHistory => ("read", "history page", "history pages"),
            Verb::AgentResult => ("read", "agent result", "agent results"),
            Verb::Mail => ("read", "message", "messages"),
            Verb::Other => ("called", "tool", "tools"),
        };
        let mut word = word.to_owned();
        if index == 0 {
            word = capitalize(&word);
        } else {
            phrase.push(Phrase::text(", "));
        }
        // Only one readable list has an unambiguous child count.
        let count = if verb == Verb::AgentList {
            let Some(children) = listed.filter(|&n| count == 1 && n > 0) else {
                phrase.push(Phrase::text(&format!("{word} agents")));
                continue;
            };
            children
        } else {
            count
        };
        let named = match verb {
            Verb::AgentResult => result,
            Verb::AgentHistory => history,
            _ => None,
        };
        if let (1, Some(call)) = (count, named) {
            phrase.push(Phrase::text(&format!(
                "{word} {}",
                agent::result_words(call)
            )));
            continue;
        }
        // One message read names it, as its mail row does.
        if let (Verb::Mail, 1, 1, Some(id)) = (verb, count, mail.len(), mail.iter().next()) {
            phrase.push(Phrase::text(&format!("{word} mail {}", agent::short(id))));
            continue;
        }
        phrase.push(Phrase::text(&format!("{word} ")));
        phrase.push(Phrase::count(count));
        phrase.push(Phrase::text(&format!(
            " {}",
            if count == 1 { one } else { many }
        )));
    }
    phrase
}

impl CallView<'_> {
    /// What the call acts on, as every view names it.
    pub(super) fn target(&self) -> Option<String> {
        self.preview.target.clone()
    }

    /// The columns of `target`, as a row names the call, that name its path: all of them but a
    /// read's line range.
    fn path_columns(&self, target: &str) -> usize {
        let range = self.preview.range.as_str();
        target
            .strip_suffix(range)
            .filter(|_| !range.is_empty())
            .unwrap_or(target)
            .width()
    }

    /// Whether a read returned an image.
    fn image(&self) -> bool {
        self.result.is_some_and(|result| {
            result
                .sections
                .iter()
                .any(|section| section.body.starts_with("[Image: "))
        })
    }
}

/// A command's line count, left out when it printed nothing.
fn shell_lines(call: &CallView<'_>) -> Option<String> {
    let lines = call.summary?.lines.filter(|lines| *lines > 0)?;
    Some(plural(lines, "line", "lines"))
}

/// The last non-blank line of a failed call's output, from its result node.
fn last_line(call: &CallView<'_>) -> Option<String> {
    match &call.result?.kind {
        EntryKind::Tool { last_line, .. } => last_line.clone(),
        _ => None,
    }
}

/// A row's words: plain text, or a count drawn bold.
#[derive(Clone)]
struct Phrase {
    text: String,
    bold: bool,
}

impl Phrase {
    fn text(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            bold: false,
        }
    }

    fn count(count: u64) -> Self {
        Self {
            text: count.to_string(),
            bold: true,
        }
    }
}

/// An edit row's diff counts, and the number of edits it merges.
struct Diff {
    totals: Option<(u64, u64)>,
    edits: Option<usize>,
}

/// A row's parts, in the order 3.3 drops them: the target is cut first, then
/// the time and the line count go, then the verb phrase is cut, then the
/// diff counts and the failure mark go.
struct Row {
    /// The verb phrase, or the whole phrase of a group.
    phrase: Vec<Phrase>,
    target: Option<String>,
    /// Words after the target that belong to the verb phrase, which are cut
    /// with it.
    after: Option<String>,
    /// An optional detail such as a line count, agent names or a detached job.
    lines: Option<String>,
    time: Option<String>,
    diff: Option<Diff>,
    mark: Option<String>,
    /// A live row's `…` after its target, for what is not shown.
    ellipsis: bool,
    /// How long a live row's call has run, which goes with the time.
    elapsed: Option<String>,
    /// The file or directory the target names, which the target's text links to while the row
    /// shows it apart from the phrase, and how many of the target's columns name it.
    path: Option<(String, usize)>,
}

impl Row {
    fn new(phrase: Vec<Phrase>) -> Self {
        Self {
            phrase,
            target: None,
            after: None,
            lines: None,
            time: None,
            diff: None,
            mark: None,
            ellipsis: false,
            elapsed: None,
            path: None,
        }
    }

    /// The row with its target linked to the path `call` names, if it names one.
    fn with_path(mut self, call: &CallView<'_>) -> Self {
        if let (Some(path), Some(target)) = (call.preview.path(), &self.target) {
            self.path = Some((path.to_owned(), call.path_columns(target)));
        }
        self
    }

    /// `verb target`, or no phrase when the target is unknown, which the
    /// caller replaces with the counted phrase.
    fn target(verb: &str, target: Option<String>) -> Self {
        match target {
            Some(target) => Self {
                target: Some(target),
                ..Self::new(vec![Phrase::text(&format!("{verb} "))])
            },
            None => Self::new(Vec::new()),
        }
    }

    /// Draw the row in `width` columns, dropping parts until it fits.
    fn push(mut self, rows: &mut Rows, width: u16, open: Option<bool>) {
        let marker = open.map_or("", |open| disclosure(open, width));
        let pad = width >= 4;
        let columns = usize::from(width.max(1)) - marker.len() - if pad { 2 } else { 0 };
        let theme = rows.theme;
        let (phrase, target, after) =
            (self.phrase.clone(), self.target.clone(), self.after.clone());
        // Preserve the target and duration ahead of the optional age.
        if let Some(end) = self.time.as_deref().and_then(|t| t.find(", finished "))
            && self.width(theme) > columns
            && let Some(time) = &mut self.time
        {
            time.truncate(end);
        }
        for stage in 0..6 {
            if stage >= 1 {
                self.time = None;
                self.elapsed = None;
            }
            if stage >= 2 {
                self.lines = None;
            }
            if stage >= 4 {
                self.diff = None;
            }
            if stage >= 5 {
                self.mark = None;
            }
            self.phrase.clone_from(&phrase);
            self.target.clone_from(&target);
            self.after.clone_from(&after);
            if stage >= 3 {
                self.cut_phrase(columns, theme);
            } else {
                self.cut_target(columns, theme);
            }
            if self.width(theme) <= columns {
                break;
            }
        }
        let link = self.link(rows, &phrase, target.as_deref(), columns);
        let mut spans = self.spans(theme);
        if self.width(theme) > columns {
            spans = clip(spans, columns);
        }
        if !marker.is_empty() {
            spans.insert(0, Span::styled(marker, theme.tool_output));
        }
        if pad {
            spans.insert(0, Span::raw(" "));
        }
        let lead = usize::from(pad) + marker.len();
        let source = RowSource {
            links: link.and_then(|(target, text)| {
                links::row_links([(lead + text.start, None), (text.len(), Some(&target))])
            }),
            ..RowSource::from(u16::from(pad))
        };
        rows.push_with(Line::from(spans), source);
    }

    /// The link of the row's target to its path, and the columns after the padding that the
    /// path's text takes within the row's `columns`: the target as shown after the verb
    /// `phrase`, on its own or cut together with it, less a read's range and the `…` of a cut.
    fn link(
        &self,
        rows: &Rows,
        phrase: &[Phrase],
        uncut: Option<&str>,
        columns: usize,
    ) -> Option<(std::sync::Arc<str>, std::ops::Range<usize>)> {
        let (path, path_columns) = self.path.as_ref()?;
        let uncut = uncut?;
        let target = rows.file_link(path)?;
        let words = |phrase: &[Phrase]| phrase.iter().map(|part| part.text.width()).sum::<usize>();
        let start = words(phrase);
        let (shown, whole) = match &self.target {
            Some(shown) => (shown.width(), shown == uncut),
            // The phrase holds the target since they were cut together.
            None => {
                let merged = words(&self.phrase);
                let after = self.after.as_deref().map_or(0, UnicodeWidthStr::width);
                let whole = merged == words(phrase) + uncut.width() + after;
                (merged.saturating_sub(words(phrase)), whole)
            }
        };
        let width = shown.saturating_sub(usize::from(!whole));
        let end = (start + width.min(*path_columns)).min(columns);
        (end > start).then_some((target, start..end))
    }

    fn width(&self, theme: TranscriptTheme) -> usize {
        self.spans(theme).iter().map(Span::width).sum()
    }

    /// Cut the target with `…` to the columns the other parts leave, but not
    /// below `MIN_CUT`.
    fn cut_target(&mut self, columns: usize, theme: TranscriptTheme) {
        let Some(target) = self.target.take() else {
            return;
        };
        let room = columns.saturating_sub(self.width(theme)).max(MIN_CUT);
        self.target = Some(cut(&target, room));
    }

    /// Cut the verb phrase and target together with `…`, to the columns the
    /// other parts leave, but not below `MIN_CUT`.
    fn cut_phrase(&mut self, columns: usize, theme: TranscriptTheme) {
        let mut text: String = self.phrase.iter().map(|part| part.text.as_str()).collect();
        if let Some(target) = self.target.take() {
            text.push_str(&target);
        }
        if let Some(after) = self.after.take() {
            text.push_str(&after);
        }
        self.phrase = Vec::new();
        let room = columns.saturating_sub(self.width(theme)).max(MIN_CUT);
        self.phrase = vec![Phrase::text(&cut(&text, room))];
    }

    fn spans(&self, theme: TranscriptTheme) -> Vec<Span<'static>> {
        let style = theme.tool_output;
        let bold = style.add_modifier(Modifier::BOLD);
        let mut spans: Vec<Span<'static>> = Vec::new();
        spans.extend(
            self.phrase
                .iter()
                .map(|part| Span::styled(part.text.clone(), if part.bold { bold } else { style })),
        );
        if let Some(target) = &self.target {
            spans.push(Span::styled(target.clone(), style));
        }
        if let Some(after) = &self.after {
            spans.push(Span::styled(after.clone(), style));
        }
        // A target cut with `…` needs no second one.
        if self.ellipsis && !spans.last().is_some_and(|span| span.content.ends_with('…')) {
            spans.push(Span::styled("…", style));
        }
        if let Some(elapsed) = &self.elapsed {
            spans.push(Span::styled(format!(" · {elapsed}"), style));
        }
        let facts: Vec<&String> = self.lines.iter().chain(self.time.iter()).collect();
        if !facts.is_empty() {
            spans.push(Span::styled(" (", style));
            for (index, fact) in facts.into_iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(", ", style));
                }
                counted(&mut spans, fact, style, bold);
            }
            spans.push(Span::styled(")", style));
        }
        if let Some(diff) = &self.diff {
            spans.push(Span::styled(" (", style));
            if let Some((added, removed)) = diff.totals {
                spans.push(Span::styled(
                    format!("+{added}"),
                    theme.diff_added.add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(" ", style));
                spans.push(Span::styled(
                    format!("-{removed}"),
                    theme.diff_removed.add_modifier(Modifier::BOLD),
                ));
                if diff.edits.is_some() {
                    spans.push(Span::styled(", ", style));
                }
            }
            if let Some(edits) = diff.edits {
                spans.push(Span::styled(edits.to_string(), bold));
                spans.push(Span::styled(" edits", style));
            }
            spans.push(Span::styled(")", style));
        }
        if let Some(mark) = &self.mark {
            spans.push(Span::styled(mark.clone(), theme.error));
        }
        spans
    }
}

/// A fact such as `58 lines` or `3.1s`, with its leading number bold.
fn counted(spans: &mut Vec<Span<'static>>, fact: &str, style: Style, bold: Style) {
    match fact.split_once(' ') {
        Some((number, rest)) if number.bytes().all(|byte| byte.is_ascii_digit()) => {
            spans.push(Span::styled(number.to_owned(), bold));
            spans.push(Span::styled(format!(" {rest}"), style));
        }
        _ => spans.push(Span::styled(fact.to_owned(), style)),
    }
}

/// `   ⎿  ` and one failed command's facts in the error role, cut to fit:
/// the command first, then the whole line.
fn failure_line(rows: &mut Rows, width: u16, command: Option<&str>, facts: &str) {
    const ELBOW: &str = "  ⎿  ";
    let pad = width >= 4;
    let columns = usize::from(width.max(1)) - if pad { 2 } else { 0 };
    let room = columns.saturating_sub(ELBOW.width());
    let mut text = match command {
        Some(command) => {
            let command_room = room.saturating_sub(facts.width()).max(MIN_CUT);
            format!("{}{facts}", cut(command, command_room))
        }
        None => facts.to_owned(),
    };
    text = cut(&text, room);
    let style = rows.theme.error;
    let mut spans = Vec::new();
    if pad {
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(ELBOW, style));
    spans.push(Span::styled(text, style));
    let spans = clip(spans, usize::from(width.max(1)));
    // The elbow is the tree's, not the failure's.
    let start = u16::from(pad) + ELBOW.width() as u16;
    rows.push_with(Line::from(spans), RowSource::from(start));
}

/// `text` in at most `columns` columns, ending with `…` when it was cut.
pub(super) fn cut(text: &str, columns: usize) -> String {
    if text.width() <= columns {
        return text.to_owned();
    }
    let mut output = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let size = grapheme.width();
        if used + size + 1 > columns {
            break;
        }
        output.push_str(grapheme);
        used += size;
    }
    let trimmed = output.trim_end().len();
    output.truncate(trimmed);
    if columns > 0 {
        output.push('…');
    }
    output
}

/// Spans cut to `columns` columns, the last resort for a row that does not
/// fit once every part that may go is gone.
pub(super) fn clip(spans: Vec<Span<'static>>, columns: usize) -> Vec<Span<'static>> {
    let mut used = 0;
    let mut clipped = Vec::new();
    for span in spans {
        let mut text = String::new();
        for grapheme in span.content.graphemes(true) {
            let size = grapheme.width();
            if used + size > columns {
                break;
            }
            text.push_str(grapheme);
            used += size;
        }
        if text.is_empty() {
            break;
        }
        let full = text.len() == span.content.len();
        clipped.push(Span::styled(text, span.style));
        if !full {
            break;
        }
    }
    clipped
}

impl CallView<'_> {
    /// A detached command only has its provisional result. Its final
    /// duration is still unknown.
    pub(super) fn duration(&self) -> Option<String> {
        let result = self.result?;
        if self.detached().is_some() || self.unknown() {
            return None;
        }
        let time = self
            .summary
            .and_then(|s| s.wall_ms)
            .and_then(elapsed)
            .or_else(|| result.step_time.map(finished))?;
        Some(result.completion_time(time))
    }
}

/// A wall time as rows show it, or `None` under one second. Tenths are
/// rounded before the unit is chosen, so 59.96 seconds is `1m 0s`.
fn elapsed(milliseconds: u64) -> Option<String> {
    if milliseconds < 1000 {
        return None;
    }
    let tenths = milliseconds.saturating_add(50) / 100;
    if tenths < 600 {
        return Some(format!("{}.{}s", tenths / 10, tenths % 10));
    }
    running(Duration::from_secs((milliseconds / 1000).max(60)))
}

/// A completed step has an observed duration even for fast local work.
pub(super) fn finished(duration: Duration) -> String {
    running(duration).unwrap_or_else(|| "<1s".to_owned())
}

/// How long a live call has run, in whole seconds so that it changes once
/// a second, or `None` under one second.
pub(super) fn running(elapsed: Duration) -> Option<String> {
    let seconds = elapsed.as_secs();
    match seconds {
        0 => None,
        1..60 => Some(format!("{seconds}s")),
        60..3600 => Some(format!("{}m {}s", seconds / 60, seconds % 60)),
        _ => Some(format!(
            "{}h {:02}m {:02}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )),
    }
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn capitalize(word: &str) -> String {
    let mut characters = word.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_under_a_second_are_left_out_and_longer_ones_use_units() {
        assert_eq!(elapsed(999), None);
        assert_eq!(elapsed(1_000).as_deref(), Some("1.0s"));
        assert_eq!(elapsed(3_100).as_deref(), Some("3.1s"));
        assert_eq!(elapsed(3_149).as_deref(), Some("3.1s"));
        assert_eq!(elapsed(3_150).as_deref(), Some("3.2s"));
        assert_eq!(elapsed(59_949).as_deref(), Some("59.9s"));
        // Rounded to tenths, these would be 60.0s.
        assert_eq!(elapsed(59_950).as_deref(), Some("1m 0s"));
        assert_eq!(elapsed(59_999).as_deref(), Some("1m 0s"));
        assert_eq!(elapsed(60_000).as_deref(), Some("1m 0s"));
        assert_eq!(elapsed(65_000).as_deref(), Some("1m 5s"));
        assert_eq!(elapsed(3_599_999).as_deref(), Some("59m 59s"));
        assert_eq!(elapsed(3_725_000).as_deref(), Some("1h 02m 05s"));
    }

    #[test]
    fn cuts_end_with_an_ellipsis_and_fit_their_columns() {
        assert_eq!(
            cut("python3 tests/run_tests.py", 30),
            "python3 tests/run_tests.py"
        );
        assert_eq!(cut("python3 tests/run_tests.py", 10), "python3 t…");
        assert_eq!(cut("python3 tests/run_tests.py", 9), "python3…");
        assert_eq!(cut("界界界界", 5), "界界…");
        assert_eq!(cut("abc", 0), "");
    }
}
