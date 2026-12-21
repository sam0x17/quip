//! A larger, read-only view of the active stream. The durable transcript
//! and normal preview cursor are independent of this optional read.

use super::{Action, App, KeyAction};
use crate::{
    palette::role,
    row_source::RowSource,
    transcript::{INSPECTION_ROWS as ROW_LIMIT, safe_text_whole, wrap_inspection},
};
use quip_types::{RunLease, TurnPhase, TurnPreview};
use ratatui::{style::Style, text::Line};
use std::{ops::Range, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub(super) struct Inspection {
    pending: Option<oneshot::Receiver<Option<TurnPreview>>>,
    expanded: Option<Box<Expanded>>,
    failed: bool,
}

struct Expanded {
    snapshot: TurnPreview,
    cached: Option<(Format, SharedRows, Rows)>,
    reveal: bool,
    followed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Controls {
    lease: RunLease,
    stream: String,
    pub rows: Range<usize>,
    pub bottom: bool,
    open: bool,
}

#[derive(PartialEq, Eq)]
struct Format {
    width: usize,
    thinking: bool,
    label: String,
    accent: Style,
    dim: Style,
    text: Style,
    thought: Style,
}

#[derive(Clone)]
pub(super) struct SharedRows {
    pub lines: Arc<Vec<Line<'static>>>,
    pub sources: Arc<Vec<RowSource>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Thinking,
    Reply,
    Arguments(u32),
}

#[derive(Clone, Default)]
pub(super) struct Rows {
    pub lines: Vec<Line<'static>>,
    pub sources: Vec<RowSource>,
    last: Option<Part>,
}

impl Inspection {
    pub(super) fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn open(&self) -> bool {
        self.expanded.is_some() || self.loading()
    }

    pub(super) async fn read(&mut self) -> Option<TurnPreview> {
        self.pending.as_mut()?.await.ok().flatten()
    }

    pub(super) fn reveal(&mut self) -> bool {
        self.expanded
            .as_mut()
            .is_some_and(|expanded| std::mem::take(&mut expanded.reveal))
    }
}

impl App {
    pub(super) fn clear_stream(&mut self) {
        self.end_stream();
        self.preview = None;
    }

    /// Completing a generation must not move someone reading an older
    /// message back to the live tail. An explicit collapse still returns
    /// to the position the reader started from.
    pub(super) fn end_stream(&mut self) {
        let reading_history = self.saved.open()
            || self.view.stream.as_ref().is_some_and(|hit| {
                !self.scroll.following()
                    && self.scroll.top() < hit.rows.start
                    && hit.rows.len() > self.scroll.height()
            });
        self.reset_stream(!reading_history);
    }

    pub(super) fn close_stream(&mut self) {
        self.reset_stream(true);
    }

    fn preserve_stream_drag(&mut self) -> bool {
        let Some(first) = self.view.stream.as_ref().map(|hit| hit.rows.start) else {
            return false;
        };
        self.preserve_drag_before(first)
    }

    fn reset_stream(&mut self, restore_scroll: bool) {
        if !self.preserve_stream_drag()
            && restore_scroll
            && let Some(expanded) = self.stream.expanded.take()
        {
            if expanded.followed {
                self.scroll.scroll_to_end();
            } else if let Some(hit) = &self.view.stream {
                self.scroll.scroll_to(hit.rows.start, true);
            }
        }
        self.stream = Inspection::default();
        self.view.stream = None;
    }

    fn stream_available(&self) -> bool {
        !self.older
            && self.preview.as_ref().is_some_and(|p| {
                p.phase == TurnPhase::Generating
                    && self.run.as_ref().is_some_and(|r| r.lease() == p.lease)
            })
    }

    pub(super) fn stream_controls(&self, rows: Range<usize>) -> Option<Controls> {
        let preview = self.preview.as_ref().filter(|_| self.stream_available())?;
        Some(Controls {
            lease: preview.lease,
            stream: preview.stream_id.clone(),
            rows,
            bottom: false,
            open: self.stream.open(),
        })
    }

    pub(super) fn click_stream(
        &mut self,
        column: u16,
        row: u16,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(hit) = &self.view.stream else {
            return false;
        };
        let Some(y) = row.checked_sub(self.view.area.y) else {
            return false;
        };
        let row = self.view.shown.start + usize::from(y);
        if !self.fullscreen
            || column
                >= self
                    .view
                    .width
                    .saturating_sub(u16::from(self.view.scrollbar))
            || !self.view.shown.contains(&row)
            || (row != hit.rows.start && !(hit.bottom && row == hit.rows.end))
            || self
                .view
                .document
                .get(row)
                .is_none_or(|line| usize::from(column) >= line.width())
            || self
                .preview
                .as_ref()
                .is_none_or(|p| p.stream_id != hit.stream || p.lease != hit.lease)
            || hit.open != self.stream.open()
        {
            return false;
        }
        self.toggle_stream(actions)
    }

    pub(super) fn toggle_stream(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.focus_allowed()
            || self.dialog_open()
            || self.menu_shown()
            || !self.stream_available()
            || !(self.stream.open()
                || self.preview.as_ref().is_some_and(|p| {
                    p.truncated
                        || self
                            .view
                            .stream
                            .as_ref()
                            .is_some_and(|hit| hit.lease == p.lease && hit.stream == p.stream_id)
                }))
        {
            return false;
        }
        if self.stream.open() {
            self.close_stream();
            return true;
        }
        // A user reading earlier history still gets the ordinary tool
        // toggle. A following viewport can show just the stream's end.
        if self.fullscreen
            && !self.scroll.following()
            && self.view.stream.as_ref().is_none_or(|hit| {
                hit.rows.start >= self.view.shown.end || hit.rows.end < self.view.shown.start
            })
        {
            return false;
        }
        let (Some(session), Some(preview)) = (&self.session, &self.preview) else {
            return false;
        };
        // Wrapping can exceed the visual row limit even when the entire
        // stream fits in a normal preview. Only a truncated preview has
        // earlier chunks to ask the daemon for.
        if !preview.truncated {
            self.expand_stream(preview.clone());
            return true;
        }
        let (reply, pending) = oneshot::channel();
        let sent = actions
            .try_send(Action::InspectTurnPreview {
                session_id: session.id,
                lease: preview.lease,
                stream_id: preview.stream_id.clone(),
                reply,
            })
            .is_ok();
        self.stream.pending = sent.then_some(pending);
        self.stream.failed = !sent;
        true
    }

    pub(super) fn received_stream(&mut self, reply: Option<TurnPreview>) {
        if self.stream.pending.take().is_none() || !self.stream_available() {
            return;
        }
        let Some(snapshot) = reply.filter(|snapshot| {
            snapshot.phase == TurnPhase::Generating
                && self.preview.as_ref().is_some_and(|live| {
                    snapshot.lease == live.lease && snapshot.stream_id == live.stream_id
                })
        }) else {
            self.stream.failed = true;
            return;
        };
        self.expand_stream(snapshot);
    }

    fn expand_stream(&mut self, snapshot: TurnPreview) {
        let reveal = self.fullscreen && !self.preserve_stream_drag();
        self.stream.expanded = Some(Box::new(Expanded {
            snapshot,
            cached: None,
            reveal,
            followed: self.scroll.following(),
        }));
    }

    fn stream_label(&self, width: u16) -> String {
        let verb = if self.stream.expanded.is_some() {
            "Collapse preview"
        } else if self.stream.loading() {
            "Loading preview… Cancel"
        } else if self.stream.failed {
            "Preview unavailable · Retry"
        } else {
            "Show earlier output"
        };
        let key = self.keymap.text(KeyAction::AppToolsExpand);
        let label = if key.is_empty() {
            verb.to_owned()
        } else {
            format!("{verb} · {key}")
        };
        super::render::truncate(&label, usize::from(width.saturating_sub(1)), "…")
    }

    pub(super) fn stream_button(&self, width: u16) -> Line<'static> {
        Line::styled(self.stream_label(width), role("accent"))
    }

    pub(super) fn stream_rows(&mut self, width: u16) -> Option<(SharedRows, Rows)> {
        if !self.stream_available() || self.stream.expanded.is_none() {
            return None;
        }
        let fmt = Format {
            width: usize::from(width.saturating_sub(1)).max(1),
            thinking: self.thinking,
            label: self.stream_label(width),
            accent: role("accent"),
            dim: role("dim"),
            text: role("text"),
            thought: role("thinkingText"),
        };
        let expanded = self.stream.expanded.as_mut()?;
        let full = &expanded.snapshot;
        let live = self.preview.as_ref()?;
        if expanded.cached.as_ref().is_none_or(|(old, ..)| *old != fmt) {
            let mut rows = Rows::default();
            rows.label(&fmt.label, fmt.accent, fmt.width);
            if full.truncated {
                rows.label(
                    "Only part of the stream is available until saved.",
                    fmt.dim,
                    fmt.width,
                );
            }
            rows.content(full, None, &fmt);
            if rows.lines.len() == 1 {
                rows.label("No additional visible output yet.", fmt.dim, fmt.width);
            }
            // Only the final visual line can continue mid-word when the
            // next delta arrives. Rewrap it with the live tail and keep
            // the rest of the inspection shared across frames.
            let mut tail = Rows::default();
            if rows.sources.last().is_some_and(|source| !source.synthetic) {
                let at = rows.lines.len() - 1;
                tail.lines = rows.lines.split_off(at);
                tail.sources = rows.sources.split_off(at);
                tail.last = rows.last;
            }
            expanded.cached = Some((
                fmt,
                SharedRows {
                    lines: Arc::new(rows.lines),
                    sources: Arc::new(rows.sources),
                },
                tail,
            ));
        }
        let (fmt, earlier, final_line) = expanded.cached.as_ref()?;
        let mut tail = final_line.clone();
        tail.content(live, Some(full), fmt);
        Some((earlier.clone(), tail))
    }
}

impl Rows {
    fn content(&mut self, view: &TurnPreview, earlier: Option<&TurnPreview>, fmt: &Format) {
        if fmt.thinking {
            self.section(
                (Part::Thinking, "Thinking"),
                &view.thinking,
                view.thinking_offset,
                earlier.map(|p| (p.thinking_offset, p.thinking.len())),
                fmt.thought,
                fmt,
            );
        }
        self.section(
            (Part::Reply, "Reply"),
            &view.text,
            view.text_offset,
            earlier.map(|p| (p.text_offset, p.text.len())),
            fmt.text,
            fmt,
        );
        for tool in &view.tools {
            let previous = earlier
                .and_then(|snapshot| snapshot.tools.iter().find(|old| old.index == tool.index));
            let name = safe_text_whole(&tool.name).replace('\n', " ");
            self.section(
                (Part::Arguments(tool.index), &format!("{name} · arguments")),
                &tool.arguments,
                tool.arguments_offset,
                earlier
                    .map(|_| previous.map_or((0, 0), |t| (t.arguments_offset, t.arguments.len()))),
                fmt.text,
                fmt,
            );
        }
        if self.lines.len() == ROW_LIMIT {
            self.label(
                "Display limit reached. See saved output when complete.",
                fmt.dim,
                fmt.width,
            );
        }
    }

    fn section(
        &mut self,
        (part, label): (Part, &str),
        text: &str,
        offset: u64,
        previous: Option<(u64, usize)>,
        style: Style,
        fmt: &Format,
    ) {
        if text.is_empty() || self.lines.len() >= ROW_LIMIT {
            return;
        }
        let through = previous.map_or(0, |(from, len)| from.saturating_add(len as u64));
        let start = through.saturating_sub(offset).min(text.len() as u64) as usize;
        if start == text.len() {
            return;
        }
        let gap = previous.is_some() && (through < offset || !text.is_char_boundary(start));
        let mut text = text.get(start..).unwrap_or(text);
        let joined;
        if !gap && self.last == Some(part) && self.lines.len() == 1 {
            joined = self.lines.remove(0).to_string() + text;
            self.sources.clear();
            text = &joined;
        } else {
            self.label(label, fmt.dim, fmt.width);
        }
        self.last = Some(part);
        if self.lines.len() < ROW_LIMIT && gap {
            self.label(
                "More output arrived. Reopen to refresh.",
                fmt.dim,
                fmt.width,
            );
        }
        wrap_inspection(text, fmt.width, style, &mut self.lines, &mut self.sources);
    }

    fn label(&mut self, text: &str, style: Style, width: usize) {
        self.lines.push(Line::styled(
            super::render::truncate(text, width, "…"),
            style,
        ));
        self.sources.push(RowSource::SYNTHETIC);
    }
}

#[cfg(test)]
mod tests;
