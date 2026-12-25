mod source;

pub(crate) use source::fenced_lines;

use super::{
    EditDiff, Entry, Item, MAX_SCAN_BYTES, Rows, agent,
    diff::{DiffRole, DiffView},
    fragment,
    group::CallView,
    json_preview, sanitize,
};
use crate::{
    images::fit_in,
    row_source::{ImageRow, RowSource},
};
use quip_types::{ToolState, ToolSummary};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::sync::Arc;

const LOADING: &str = "Loading diff…";
const UNAVAILABLE: &str = "Diff unavailable from this daemon; quip restart to update";
const FAILED: &str = "Diff unavailable: the daemon could not send it";

/// How a call's box is drawn besides the call itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct BoxState {
    /// The expanded level rather than the collapsed one.
    pub(super) expanded: bool,
    /// Live execution time, absent for pending or settled calls.
    pub(super) elapsed: Option<std::time::Duration>,
    /// The saved diff of a settled edit or write.
    pub(super) diff: Option<EditDiff>,
    /// The call's outcome is unknown and the chat is ephemeral, which
    /// changes how the box says to settle it.
    pub(super) ephemeral: bool,
    /// The single call or grouped edits this box can fold back into. A
    /// click at the last level returns to that row (design 3.1).
    pub(super) row: Option<Item>,
}

/// A full tool box: a separator row, then a padded box of the title and body.
/// A settled edit's body is its diff, whatever `expanded` says. An
/// agent tool's body says in words what it asked for and what it recorded,
/// names standing for agent IDs, with the ten-line fallback cap while
/// collapsed. A call whose outcome is unknown, which only a call with facts
/// can be, is an error box followed by a line on settling it.
pub(super) fn render_tool(rows: &mut Rows, width: u16, view: &CallView<'_>, state: &BoxState) {
    let BoxState {
        expanded,
        elapsed,
        ref diff,
        ephemeral,
        ref row,
    } = *state;
    let CallView {
        name,
        preview: call,
        args,
        result,
        summary,
        ..
    } = *view;
    let failed = view.failed();
    let unknown = view.unknown();
    let source_path = call.path().filter(|_| !failed && !unknown);
    let write_diff = name == "write" && diff.is_some() && result.is_some() && !failed && !unknown;
    let base = match (result, failed || unknown) {
        (_, true) => rows.theme.tool_error,
        (None, false) => rows.theme.tool_pending,
        (Some(_), false) => rows.theme.tool_success,
    };
    let start = rows.pushed;
    rows.blank(Style::new());
    rows.blank(base);
    let shell = matches!(name, "bash" | "shell");
    let title_name = if shell { "$" } else { name };
    let agent = view.agent().is_some();
    let (detail, range) = if agent {
        agent::title(view)
    } else {
        (call.detail.clone(), call.range.clone())
    };
    // Only a settled change opened from a compact row can fold back
    // to it. Keep the marker outside the linked filename.
    let heading = if row.is_some()
        && call.id.is_some()
        && result.is_some()
        && !failed
        && matches!(name, "edit" | "write")
    {
        Span::styled(
            format!("{}{name}", super::compact::disclosure(true, width)),
            rows.theme.tool_title,
        )
    } else {
        Span::styled(title_name, rows.theme.tool_title)
    };
    let mut title = vec![heading];
    // The path a file tool names links to the file.
    let mut links = Vec::new();
    if !detail.is_empty() {
        let link = call.path().and_then(|path| rows.file_link(path));
        links.extend([None, None, link]);
        title.push(Span::raw(" "));
        title.push(Span::styled(
            detail.as_str(),
            if shell {
                rows.theme.tool_title
            } else {
                rows.theme.accent
            },
        ));
    }
    if !range.is_empty() {
        title.push(Span::styled(
            range.as_str(),
            if name == "read" {
                rows.theme.warning
            } else {
                rows.theme.tool_output
            },
        ));
    }
    // Keep the timer out of file links and copied commands. A running
    // clock may change width, so only a settled time gets its own row.
    let mut fallback = view.duration();
    let running = elapsed.and_then(super::compact::running);
    let mut inline = None;
    if let Some(time) = fallback.as_ref().or(running.as_ref()) {
        let suffix = Span::styled(format!(" · {time}"), rows.theme.tool_output);
        let from = title.iter().map(Span::width).sum::<usize>() + 1;
        let to = from + suffix.width();
        if to < usize::from(width) {
            title.push(suffix);
            inline = Some((from as u16, to as u16));
            fallback = None;
        }
    }
    let header = rows.pushed;
    rows.styled_linked(&title, &links, width, base, true);
    if let Some(hole) = inline
        && let Some(source) = rows.source_mut(header)
    {
        source.hole = hole;
    }
    if let Some(time) = fallback {
        let label = format!("Took {time}");
        let text = if label.len() + 2 <= usize::from(width) {
            &label
        } else {
            &time
        };
        let start = rows.pushed;
        rows.padded(text, width, rows.theme.muted, base, true);
        rows.synthetic_since(start);
    }
    if agent {
        // A failure shows what was asked only when expanded, above the
        // error output; a success or pending call shows it with what the
        // result recorded.
        let (mut lines, done) = agent::details(view);
        if failed {
            lines.retain(|_| expanded);
        } else if result.is_some() {
            lines.extend(done);
        }
        if !lines.is_empty() {
            rows.blank(base);
            let limit = if expanded { usize::MAX } else { 10 };
            let output = lines.join("\n");
            render_tool_body(
                rows,
                width,
                &output,
                limit,
                false,
                base,
                rows.theme.tool_output,
            );
        }
    } else if let Some(proposal) = view.proposal {
        rows.blank(base);
        let start = rows.pushed;
        rows.padded("Proposed edit", width, rows.theme.muted, base, true);
        rows.synthetic_since(start);
        render_diff(rows, width, proposal, base);
    } else if name == "write" && !write_diff && !args.is_empty() {
        rows.blank(base);
        render_write_body(rows, width, args, expanded, base, source_path);
    } else if expanded && !write_diff && call.detail.is_empty() && !args.is_empty() {
        rows.blank(base);
        rows.padded(args, width, rows.theme.tool_output, base, false);
    }
    let edited = name == "edit" && result.is_some() && !failed;
    if agent && !failed {
        // Its result is in the body above.
    } else if edited || write_diff {
        if let Some(diff) = diff {
            rows.blank(base);
            let dim = crate::palette::role("dim");
            match diff {
                EditDiff::Loading => rows.padded(LOADING, width, dim, base, true),
                EditDiff::Unavailable => rows.padded(UNAVAILABLE, width, dim, base, true),
                EditDiff::Failed => rows.padded(FAILED, width, dim, base, true),
                EditDiff::Ready(view) => render_diff(rows, width, view, base),
            }
        }
    } else if let Some(result) = result {
        // A failed call's result is drawn with its tool's renderer too, so
        // a failure takes its tool's cap: the last 5 lines of a command,
        // the first 15 of grep and 20 of find or ls, 10 of read, and the
        // whole error of an edit or a write.
        let limit = match (expanded, failed, name) {
            (true, false, "write") => 0,
            (true, _, _) => usize::MAX,
            (_, true, "edit" | "write") => usize::MAX,
            (_, _, "bash" | "shell") => 5,
            (_, _, "grep") => 15,
            (_, _, "find" | "ls") => 20,
            (_, true, "read") => 10,
            (_, _, "read" | "write") => 0,
            // The fallback for a tool without a renderer of its own, such
            // as web_fetch or an MCP tool (`FALLBACK_PREVIEW_LINES`).
            (_, _, _) => 10,
        };
        if limit > 0 {
            // Images the terminal draws below the box leave their fallback lines out of it.
            let drawn = rows.images.display.shown();
            let mut output = result
                .sections
                .iter()
                .filter(|section| !(drawn && section.image.is_some()))
                .map(|section| section.body.trim_end_matches('\n'))
                .filter(|body| !body.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if shell && !unknown {
                let final_newline = result
                    .sections
                    .iter()
                    .rev()
                    .find(|section| !section.body.trim_end_matches('\n').is_empty())
                    .is_some_and(|section| section.body.ends_with('\n'));
                output = shell_output_text(output, final_newline, view.exit_failure());
            }
            if !output.is_empty() {
                rows.blank(base);
                let color = if failed && matches!(name, "edit" | "write") {
                    rows.theme.error
                } else {
                    rows.theme.tool_output
                };
                // Only a single text result is source. Keep image fallbacks,
                // blob references and truncation notices in the tool style.
                if name == "read"
                    && let Some(path) = source_path
                    && matches!(
                        result.kind,
                        super::EntryKind::Tool {
                            single_text: true,
                            ..
                        }
                    )
                    && result.sections.len() == 1
                {
                    source::draw(rows, width, &output, limit, base, Some(path));
                } else {
                    render_tool_body(rows, width, &output, limit, shell, base, color);
                }
            }
        }
    }
    rows.blank(base);
    // A settled call's box is clickable between its padding rows, inside its
    // padding columns; the separator above it is not part of it.
    // So is a pending box a click opened from its live row.
    if let Some(id) = &call.id
        && (result.is_some() || row.is_some())
    {
        // An edit shows the same diff at both levels, and a pending box has
        // no output to expand, so their boxes return to their rows at once.
        let closes = row
            .clone()
            .filter(|_| expanded || name == "edit" || write_diff || result.is_none());
        rows.closing_region(
            start + 2..rows.pushed - 1,
            true,
            Item::Tool(id.clone()),
            expanded,
            (closes, row.clone()),
        );
    }
    if let Some(summary) = summary.filter(|_| unknown) {
        rows.padded(
            &unknown_hint(summary, ephemeral),
            width,
            crate::palette::role("dim"),
            Style::default(),
            true,
        );
    }
    render_images(rows, width, result);
}

/// A result's images below its call while the terminal draws them, whatever the expansion
/// state, each after a blank row, as the reference agent adds an image component below a
/// call: the rows the image covers, the first holding its fallback line until the terminal
/// draws the image over it. An image that cannot be drawn is its fallback line alone, and so
/// is one whose size is not known yet, until it is, and, where the display lays out only the
/// images the client holds, one it does not hold.
pub(super) fn render_images(rows: &mut Rows, width: u16, result: Option<&Entry>) {
    let Some(result) = result else {
        return;
    };
    let Some(protocol) = rows.images.display.protocol else {
        return;
    };
    let display = rows.images.display;
    for section in &result.sections {
        let Some(source) = &section.image else {
            continue;
        };
        let prepared = rows.images.prepared.get(&source.sha256).copied();
        let shortcut = rows.hints.display(crate::keymap::Action::AppImagesView);
        if matches!(prepared, Some(Some(_))) && !shortcut.is_empty() {
            let hint = format!("{shortcut} to enlarge");
            rows.push_with(
                Line::styled(
                    crate::app::render::truncate(&hint, usize::from(width), ""),
                    rows.theme.dim,
                ),
                RowSource::SYNTHETIC,
            );
        } else {
            rows.spacer();
        }
        let fallback = Line::styled(
            crate::app::render::truncate(&section.body, usize::from(width), ""),
            rows.theme.tool_output,
        );
        let source = Arc::new(source.clone());
        let size = match prepared {
            Some(None) => {
                rows.push_with(fallback, RowSource::from(0));
                continue;
            }
            Some(Some(size)) => Some(size),
            None => section.size,
        };
        let size = size.filter(|_| !display.held_only || rows.images.held.contains(&source.sha256));
        let Some(size) = size else {
            let image = ImageRow {
                draft: false,
                source,
                row: 0,
                fit: None,
            };
            rows.push_with(
                fallback,
                RowSource {
                    image: Some(image),
                    ..RowSource::from(0)
                },
            );
            continue;
        };
        let fit = fit_in(width, display.width_cells, size, display.cell, protocol);
        let mut line = Some(fallback);
        for row in 0..fit.rows {
            let image = ImageRow {
                draft: false,
                source: source.clone(),
                row,
                fit: Some(fit),
            };
            let (line, source) = match line.take() {
                Some(line) => (line, RowSource::from(0)),
                None => (Line::raw(""), RowSource::SYNTHETIC),
            };
            rows.push_with(
                line,
                RowSource {
                    image: Some(image),
                    ..source
                },
            );
        }
    }
}

/// What the bash renderer shows of a settled command (`bash.js`): its
/// output, or `(no output)` when it printed nothing, then, when it exited
/// with a non-zero status, a blank line and `Command exited with code N`,
/// all trimmed as the result's text is trimmed. The status is appended to the
/// output as printed, so output that ends with a line break leaves two
/// blank lines above it.
fn shell_output_text(output: String, final_newline: bool, exit: Option<i32>) -> String {
    let mut text = if output.is_empty() {
        "(no output)".to_owned()
    } else {
        output
    };
    if let Some(code) = exit {
        if final_newline {
            text.push('\n');
        }
        text.push_str(&format!("\n\nCommand exited with code {code}"));
    }
    text.trim().to_owned()
}

/// Only an outstanding ephemeral effect needs the command-line procedure.
/// A saved chat can move on while the original effect remains unknown.
fn unknown_hint(summary: &ToolSummary, ephemeral: bool) -> String {
    if !ephemeral || summary.state != ToolState::OutcomeUnknown {
        return "Outcome unknown. This tool may have taken effect.".into();
    }
    match summary.run_id {
        Some(run) => format!(
            "Outcome unknown. Check the effect, then settle it: quip run reconcile-effect {run} {} succeeded|failed",
            summary.tool_id
        ),
        None => "Outcome unknown. Check the effect, then settle it with quip run reconcile-effect; quip run uncertain-effects lists the IDs".into(),
    }
}

/// The upstream `renderDiff` lines, wrapped like its `Text`.
fn render_diff(rows: &mut Rows, width: u16, view: &DiffView, base: Style) {
    for line in &view.lines {
        let style = match line.role {
            DiffRole::Added => rows.theme.diff_added,
            DiffRole::Removed => rows.theme.diff_removed,
            DiffRole::Context => rows.theme.diff_context,
        };
        let mut spans = Vec::with_capacity(line.inverse.len() * 2 + 1);
        let mut at = 0;
        for range in &line.inverse {
            if range.start > at {
                spans.push(Span::styled(&line.text[at..range.start], style));
            }
            spans.push(Span::styled(
                &line.text[range.clone()],
                style.add_modifier(Modifier::REVERSED),
            ));
            at = range.end;
        }
        if at < line.text.len() {
            spans.push(Span::styled(&line.text[at..], style));
        }
        let first = rows.pushed;
        rows.styled(&spans, width, base, true);
        if line.skip {
            rows.synthetic_since(first);
            continue;
        }
        // The line number after the sign is not part of the line. When the code's first word
        // did not fit beside it, the row ends inside the number's space, which the wrap
        // dropped: the copy must not put it back.
        let drawn = rows.row_width(first);
        if let Some(source) = rows.source_mut(first) {
            let gutter = (source.start + 1, source.start + 1 + line.gutter as u16);
            source.hole = gutter;
            if let (Some(gap), Some(drawn)) = (source.wraps, drawn) {
                let inside = usize::from(gutter.1).saturating_sub(drawn);
                source.wraps = Some(gap.saturating_sub(inside as u16));
            }
        }
    }
    if let Some(end) = &view.truncated {
        rows.padded(end, width, crate::palette::role("dim"), base, true);
    }
}

fn render_tool_body(
    rows: &mut Rows,
    width: u16,
    text: &str,
    limit: usize,
    keep_end: bool,
    base: Style,
    style: Style,
) {
    if limit == usize::MAX {
        rows.padded(text, width, style, base, true);
        return;
    }
    if keep_end {
        let mut wrapped = rows.nested();
        wrapped.padded(text, width, style, base, true);
        let hidden = wrapped.rows.len().saturating_sub(limit) + usize::from(wrapped.omitted);
        if hidden > 0 {
            expand_hint(rows, width, &format!("... ({hidden} earlier lines,"), base);
        }
        let count = wrapped.rows.len().saturating_sub(limit);
        rows.take_rows(wrapped, count, 0);
        return;
    }
    let lines: Vec<_> = text.lines().collect();
    for line in lines.iter().take(limit) {
        rows.padded(line, width, style, base, true);
    }
    let hidden = lines.len().saturating_sub(limit);
    if hidden > 0 {
        expand_hint(rows, width, &format!("... ({hidden} more lines,"), base);
    }
}

/// The hint under a shortened box: `text` muted, then its key hint, the key
/// dim and ` to expand)` muted.
pub(super) fn expand_hint(rows: &mut Rows, width: u16, text: &str, base: Style) {
    let muted = crate::palette::role("muted");
    if rows.expand_key().is_empty() {
        let first = rows.pushed;
        rows.padded(
            &format!("{})", text.trim_end_matches(',')),
            width,
            muted,
            base,
            true,
        );
        rows.synthetic_since(first);
        return;
    }
    let spans = [
        Span::styled(text, muted),
        Span::raw(" "),
        Span::styled(rows.expand_key().to_owned(), crate::palette::role("dim")),
        Span::styled(" to expand", muted),
        Span::styled(")", muted),
    ];
    // A hint about the box, not text of it, which a copy leaves out.
    let first = rows.pushed;
    rows.styled(&spans, width, base, true);
    rows.synthetic_since(first);
}

/// The preview of a write's content: its lines without the empty ones at
/// the end, the first 10 unless expanded, then how many more there are of
/// how many in all.
fn render_write_body(
    rows: &mut Rows,
    width: u16,
    content: &str,
    expanded: bool,
    base: Style,
    path: Option<&str>,
) {
    let content = content.trim_end_matches('\n');
    if content.is_empty() {
        return;
    }
    let lines = content.split('\n').count();
    let shown = if expanded { lines } else { 10 };
    source::draw(rows, width, content, shown, base, path);
    let hidden = lines.saturating_sub(shown);
    if hidden > 0 {
        expand_hint(
            rows,
            width,
            &format!("... ({hidden} more lines, {lines} total,"),
            base,
        );
    }
}

/// The longest path a call's title links to, in bytes.
const MAX_LINKED_PATH: usize = 4096;

/// The path a read, write, edit or ls call names, which its title links to as a file, as the
/// upstream `renderToolPath` links it: `ls` without a path lists `.`. A path over
/// [`MAX_LINKED_PATH`] bytes links nowhere.
pub(super) fn call_path(name: &str, args: &serde_json::Value) -> Option<String> {
    let path = args
        .get("file_path")
        .or_else(|| args.get("path"))
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty());
    let path = match name {
        "read" | "write" | "edit" => path?,
        "ls" => path.unwrap_or("."),
        _ => return None,
    };
    (path.len() <= MAX_LINKED_PATH).then(|| path.to_owned())
}

pub(super) fn call_details(name: &str, args: &serde_json::Value) -> (String, String) {
    let path = args
        .get("file_path")
        .or_else(|| args.get("path"))
        .and_then(serde_json::Value::as_str);
    let limit = count_argument(args, "limit");
    let path_label = || fragment(path.filter(|path| !path.is_empty()).unwrap_or("."));
    match name {
        "read" => {
            let offset = count_argument(args, "offset");
            let range = match (offset, limit) {
                (None, None) => String::new(),
                (Some(start), None) => format!(":{start}"),
                (start, Some(count)) => {
                    let start = start.unwrap_or(1);
                    let end = start.saturating_add(count.saturating_sub(1));
                    format!(":{start}-{end}")
                }
            };
            let blob_id = args
                .get("blob")
                .and_then(|blob| blob.get("sha256"))
                .and_then(serde_json::Value::as_str);
            let detail = path
                .map(fragment)
                .or_else(|| blob_id.map(|id| format!("[blob {}]", fragment(id))))
                .unwrap_or_default();
            (detail, range)
        }
        "write" | "edit" => (path.map(fragment).unwrap_or_default(), String::new()),
        "bash" | "shell" => (
            call_argument(args, "command"),
            args.get("timeout")
                .and_then(serde_json::Value::as_f64)
                .map_or_else(String::new, |timeout| format!(" (timeout {timeout}s)")),
        ),
        "find" | "grep" => {
            let pattern = call_argument(args, "pattern");
            let mut range = format!(" in {}", path_label());
            if name == "grep" {
                let glob = call_argument(args, "glob");
                if !glob.is_empty() {
                    range.push_str(&format!(" ({glob})"));
                }
                if let Some(limit) = limit {
                    range.push_str(&format!(" limit {limit}"));
                }
                (format!("/{pattern}/"), range)
            } else {
                if let Some(limit) = limit {
                    range.push_str(&format!(" (limit {limit})"));
                }
                (pattern, range)
            }
        }
        "ls" => (
            path_label(),
            limit.map_or_else(String::new, |limit| format!(" (limit {limit})")),
        ),
        "web_search" => (call_argument(args, "query"), String::new()),
        "web_fetch" => (call_argument(args, "url"), String::new()),
        "load_skill" => (call_argument(args, "name"), String::new()),
        _ => (String::new(), String::new()),
    }
}

fn count_argument(args: &serde_json::Value, key: &str) -> Option<u64> {
    let value = args.get(key)?;
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn call_argument(args: &serde_json::Value, key: &str) -> String {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .map(fragment)
        .unwrap_or_default()
}

pub(super) fn tool_argument_preview(
    name: &str,
    arguments: &serde_json::Value,
    limit: usize,
) -> (String, bool) {
    if name == "write" {
        let content = arguments
            .get("content")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let mut scan = MAX_SCAN_BYTES;
        return sanitize(content, limit, &mut scan);
    }
    json_preview(arguments, limit)
}
