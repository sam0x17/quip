//! Fullscreen chat layout. The transcript scrolls independently of the editor.

mod rotating_logo;

pub(super) const LOGO_FRAMES: usize = rotating_logo::FRAME_COUNT;

use super::{App, Screen};
use crate::{
    agents,
    goal::status_label,
    palette::{editor_border, logo, role},
    transcript::{safe_text, wrap_preview},
};
use quip_types::{
    QueuedInputKind, QuietStartup, ResourceInventory, RunState, SessionShellActivity, TurnPhase,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{borrow::Cow, path::Path};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Pi 1.8.0 `scrollToEndIndicator`, centered on the last transcript row while
/// a scrolled fullscreen view is not following new output.
const JUMP_TO_LATEST: &str = " ↓ Jump to latest message · Ctrl+End ";

struct Surface {
    document: Vec<Line<'static>>,
    /// Document rows where a user prompt or tool-free reply starts.
    prompts: Vec<usize>,
    dock: Vec<Line<'static>>,
    cursor: Option<(u16, u16)>,
}

/// What the last fullscreen frame showed besides the viewport itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TranscriptView {
    /// Document rows where prompt jumps stop.
    pub prompts: Vec<usize>,
    /// The row and columns of the "Jump to latest message" button.
    pub jump_button: Option<(u16, std::ops::Range<u16>)>,
}

impl App {
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.logo_visible = false;
        if area.width == 0 || area.height == 0 {
            return;
        }
        let mut surface = self.surface(area.width, area.height);
        let from = surface.dock.len().saturating_sub(usize::from(area.height));
        let dock_height = (surface.dock.len() - from) as u16;
        let standalone_picker = self.screen == Screen::Picker && self.session.is_none();
        let document_height = if standalone_picker {
            0
        } else {
            area.height - dock_height
        };

        let rows = surface.document.len();
        let height = usize::from(document_height);
        self.scroll.layout(rows, height);
        if let Some(search) = &mut self.search {
            search.refresh(&surface.document, &mut self.scroll);
        }
        let top = self.scroll.top();
        // Quip keeps the scrollbar while the view is not following output.
        let scrollbar = rows > height && !self.scroll.following();

        self.logo_visible = document_height > 0 && self.logo_in_view(area.width, top);
        let document = if document_height == 0 {
            Vec::new()
        } else {
            self.visible_document(&mut surface.document, area.width, height, top, scrollbar)
        };
        self.view = TranscriptView {
            prompts: std::mem::take(&mut surface.prompts),
            jump_button: None,
        };
        render_rows(frame, area, 0, document);
        // Pi highlights the scroll view before compositing overlays, and
        // leaves the scrollbar column alone.
        if let Some(search) = &self.search
            && document_height > 0
        {
            let width = area.width - u16::from(scrollbar);
            let transcript = Rect::new(area.x, area.y, width, document_height);
            search.highlight(frame.buffer_mut(), transcript, top);
        }
        if self.fullscreen && !self.scroll.following() && document_height > 0 {
            let row = area.y + document_height - 1;
            let right = area.right() - u16::from(scrollbar);
            self.view.jump_button = jump_button(frame.buffer_mut(), area, row, right);
        }
        if dock_height > 0 {
            let dock_y = area.y + document_height;
            render_rows(frame, area, document_height, surface.dock.split_off(from));
            if let Some((column, row)) = surface.cursor
                && usize::from(row) >= from
            {
                let column = area.x + column.min(area.width - 1);
                let row = dock_y + row - from as u16;
                if let Some(cell) = frame.buffer_mut().cell_mut((column, row)) {
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
        if let Some(search) = &mut self.search {
            search.draw(frame);
        }
    }

    /// The `height` document rows from `top`, with a scrollbar in the last
    /// column when `scrollbar` is set.
    fn visible_document(
        &self,
        document: &mut Vec<Line<'static>>,
        width: u16,
        height: usize,
        top: usize,
        scrollbar: bool,
    ) -> Vec<Line<'static>> {
        let end = (top + height).min(document.len());
        if !scrollbar {
            return document.drain(top.min(end)..end).collect();
        }
        let thumb_height = (height * height)
            .div_ceil(document.len())
            .clamp(height.min(2), height);
        let thumb_top = top * (height - thumb_height) / (document.len() - height);
        document
            .drain(top..end)
            .enumerate()
            .map(|(index, line)| {
                let width = usize::from(width);
                let style = line.style;
                let mut spans = clip_line(line, width.saturating_sub(1)).spans;
                let occupied: usize = spans.iter().map(Span::width).sum();
                spans.push(Span::raw(" ".repeat(width.saturating_sub(occupied + 1))));
                let thumb = (thumb_top..thumb_top + thumb_height).contains(&index);
                spans.push(Span::styled(
                    if thumb { "█" } else { "│" },
                    role(if thumb {
                        "scrollbarThumb"
                    } else {
                        "scrollbarTrack"
                    }),
                ));
                Line::from(spans).style(style)
            })
            .collect()
    }

    fn surface(&mut self, width: u16, height: u16) -> Surface {
        let (document, prompts) = self.document(width);
        if self.screen == Screen::Picker {
            let (dock, cursor) = self.picker(width, height);
            return Surface {
                document,
                prompts,
                dock,
                cursor: Some(cursor),
            };
        }

        if let Some(target) = &self.delete_dialog {
            let mut dock = vec![Line::raw(""), rule(width, role("border")), Line::raw("")];
            dock.extend(
                self.delete_dialog_lines(target, self.ephemeral, width)
                    .into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(Line::raw(""));
            if visible_status(&self.status) {
                dock.push(clip_line(
                    Line::styled(safe_text(&self.status), role("muted")),
                    usize::from(width),
                ));
            }
            dock.push(rule(width, role("border")));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(editor) = &self.rename_dialog {
            let view = editor.display(width.saturating_sub(3).max(1), 1);
            let mut dock = vec![
                Line::raw(""),
                rule(width, role("border")),
                Line::raw(""),
                Line::from(vec![
                    Span::raw(" "),
                    Span::styled("Rename this chat", role("accent")),
                ]),
                Line::raw(""),
                Line::raw(format!(
                    "> {}",
                    view.lines.first().map(String::as_str).unwrap_or_default()
                )),
                Line::raw(""),
                super::settings::input_hint(role("muted")),
                Line::raw(""),
            ];
            if visible_status(&self.status) {
                dock.push(Line::styled(safe_text(&self.status), role("muted")));
            }
            dock.push(rule(width, role("border")));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: Some((view.cursor.0 + 2, 5)),
            };
        }
        if let Some(prompt) = &self.import_prompt {
            let mut dock = vec![Line::raw("")];
            dock.extend(prompt.rows(width));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some((body, cursor)) = self.model_rows(width, height) {
            let border = role("border");
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(
                body.into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(rule(width, border));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: Some((cursor.0, cursor.1.saturating_add(2))),
            };
        }
        if let Some(modal) = &mut self.settings {
            let border = role("border");
            let (body, cursor) =
                modal.rows(width, height.saturating_sub(5), logo()[0], role("muted"));
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(body);
            dock.push(rule(width, border));
            // Two footer rows follow the dock; two rows precede the modal body.
            modal.body_origin = i64::from(height) - dock.len() as i64;
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: cursor.map(|(column, row)| (column, row.saturating_add(2))),
            };
        }

        if let Some(tree) = &mut self.tree
            && tree.summary_progress().is_none()
        {
            let (mut dock, cursor) = tree.rows(width, height);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor,
            };
        }

        let max_visible_lines = (height.saturating_mul(3) / 10)
            .max(5)
            .min(height.saturating_sub(5).max(1));
        let columns = EditorColumns::new(width, self.preferences.ui.editor_padding_x);
        let view = self.editor.display(columns.layout, max_visible_lines);
        let working = self
            .run
            .as_ref()
            .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting));
        let mut dock = vec![Line::raw("")];
        // Pi's status indicator: manual compaction, a retry's backoff, then
        // automatic compaction or plain work.
        let progress = self
            .compaction
            .as_ref()
            .map(|state| ("accent", Cow::Borrowed(state.progress())))
            .or_else(|| {
                self.retry_progress()
                    .map(|message| ("warning", Cow::Owned(message)))
            })
            .or_else(|| {
                working.then(
                    || match self.preview.as_ref().map(|preview| preview.phase) {
                        Some(TurnPhase::Compacting) => (
                            "accent",
                            Cow::Borrowed("Auto-compacting... (esc to cancel)"),
                        ),
                        _ => ("accent", Cow::Borrowed("Working")),
                    },
                )
            });
        if let Some((spinner, message)) = progress {
            dock.push(clip_line(
                super::tree::summary::progress_row(self.spinner(), spinner, message),
                usize::from(width),
            ));
            dock.push(Line::raw(""));
        }
        dock.push(rule(width, self.border_style()));
        let editor_row = dock.len() as u16;
        let indent = " ".repeat(usize::from(columns.padding));
        dock.extend(
            view.lines
                .into_iter()
                .map(|line| Line::raw(format!("{indent}{line}"))),
        );
        dock.push(rule(width, self.border_style()));
        dock.extend(
            self.completion_rows(columns.content, role("accent"), role("muted"))
                .into_iter()
                .map(|line| indent_line(line, &indent)),
        );

        let cursor = Some((
            view.cursor.0.saturating_add(columns.padding),
            view.cursor.1.saturating_add(editor_row),
        ));
        dock.extend(self.footer(width));
        Surface {
            document,
            prompts,
            dock,
            cursor,
        }
    }

    fn document(&mut self, width: u16) -> (Vec<Line<'static>>, Vec<usize>) {
        let mut lines = header(
            width,
            self.tools,
            self.logo_frame,
            &self.resources,
            &self.extension_issues,
            self.preferences.quiet_startup,
        );
        let offset = lines.len();
        lines.extend_from_slice(self.transcript.rows(width));
        let mut prompts: Vec<usize> = self
            .transcript
            .prompt_rows()
            .iter()
            .map(|row| row + offset)
            .collect();
        if !self.older {
            let (preview, mark) = self.preview_rows(width);
            prompts.extend(mark.map(|row| row + lines.len()));
            lines.extend(preview);
            for shell in &self.shells {
                lines.extend(
                    self.transcript
                        .shell_preview_rows(shell, self.spinner(), width),
                );
            }
        }
        // The picker draws the status under its list; the transcript behind
        // it must not repeat it.
        if visible_status(&self.status) && self.screen != Screen::Picker {
            lines.push(Line::raw(""));
            lines.extend(
                wrap_preview(&self.status, width.saturating_sub(1))
                    .into_iter()
                    .map(|line| pad_line(line, role("dim"))),
            );
        }
        if let Some(message) = self
            .tree
            .as_ref()
            .and_then(super::tree::Picker::summary_progress)
        {
            lines.push(Line::raw(""));
            lines.push(super::tree::summary::progress_row(
                self.spinner(),
                "accent",
                message,
            ));
        }
        if let Some((branch_id, items)) = &self.input_queue
            && !items.is_empty()
            && self
                .branch
                .as_ref()
                .is_some_and(|branch| branch.id == *branch_id)
        {
            let dim = role("dim");
            lines.push(Line::raw(""));
            lines.extend(items.iter().map(|item| {
                let label = match item.kind {
                    QueuedInputKind::Steering => "Steering",
                    QueuedInputKind::FollowUp => "Follow-up",
                };
                let text = item.preview.trim_start().lines().next().unwrap_or_default();
                clip_line(
                    Line::styled(format!("{label}: {}", safe_text(text)), dim),
                    usize::from(width),
                )
            }));
            lines.push(Line::styled("↳ Alt+Up to edit all queued messages", dim));
        }
        (lines, prompts)
    }

    fn logo_in_view(&self, width: u16, first_visible: usize) -> bool {
        self.screen == Screen::Chat
            && self.preferences.quiet_startup != QuietStartup::On
            && self.settings.is_none()
            && self.models.modal.is_none()
            && self.tree.is_none()
            && self.rename_dialog.is_none()
            && self.import_prompt.is_none()
            && width >= 7
            && first_visible < if wide_logo(width, self.tools) { 5 } else { 3 }
    }

    pub(super) fn inline_document(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        let mut surface = self.surface(width, height);
        let first_visible = (surface.document.len() + surface.dock.len())
            .saturating_sub(usize::from(height.saturating_sub(1)));
        self.logo_visible = height > 0 && self.logo_in_view(width, first_visible);
        if let Some((column, row)) = surface.cursor
            && let Some(line) = surface.dock.get_mut(usize::from(row))
        {
            paint_inline_cursor(line, usize::from(column));
        }
        if self.screen == Screen::Picker && self.session.is_none() {
            return surface.dock;
        }
        surface.document.extend(surface.dock);
        surface.document
    }

    pub(super) fn exit_document(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        if self.session.is_none() {
            return Vec::new();
        }
        self.input.close_hint_until = None;
        let surface = self.surface(width, height);
        let mut lines: Vec<_> = surface.document.into_iter().chain(surface.dock).collect();
        if let Some(session) = &self.session
            && (!self.transcript.is_empty() || self.goal.is_some())
        {
            lines.push(Line::styled("To resume this session:", role("dim")));
            lines.push(Line::raw(format!("quip resume {}", session.id)));
        }
        lines
    }

    fn footer(&self, width: u16) -> [Line<'static>; 2] {
        let width = usize::from(width);
        let mut cwd = self.session.as_ref().map_or_else(
            || short_path(&self.launch_cwd.to_string_lossy()),
            |session| short_path(&session.cwd),
        );
        if let Some(branch) = &self.git_branch {
            cwd.push_str(&format!(" ({branch})"));
        }
        if let Some(session) = &self.session
            && !session.name.is_empty()
        {
            cwd.push_str(&format!(" • {}", session.name));
        }
        if let Some(goal) = &self.goal {
            cwd.push_str(&format!(" • goal {}", status_label(goal.status)));
        }
        if let Some(agent) = &self.agent {
            cwd.push_str(&format!(" • agent {}", agents::state_label(agent.state)));
        }

        let mut parts = Vec::new();
        if self.totals.input > 0 {
            parts.push(format!("↑{}", format_tokens(self.totals.input)));
        }
        if self.totals.output > 0 {
            parts.push(format!("↓{}", format_tokens(self.totals.output)));
        }
        for (prefix, count) in [
            ("R", self.totals.cache_read),
            ("W", self.totals.cache_write),
        ] {
            if count > 0 {
                parts.push(format!("{prefix}{}", format_tokens(count)));
            }
        }
        let latest = self
            .preview
            .as_ref()
            .filter(|preview| preview.usage.input > 0)
            .map(|preview| &preview.usage)
            .or(self.usage.as_ref());
        if (self.totals.cache_read > 0 || self.totals.cache_write > 0)
            && let Some(usage) = latest
        {
            let prompt = prompt_tokens(usage);
            if prompt > 0 {
                parts.push(format!(
                    "CH{:.1}%",
                    usage.cache_read as f64 / prompt as f64 * 100.0
                ));
            }
        }
        let (context, auto) = self.effective_profile().map_or((0, false), |profile| {
            (profile.context_tokens, profile.automatic_compaction)
        });
        let used = latest.map_or(0, |usage| prompt_tokens(usage) + usage.output);
        let context_stat = if context == 0 {
            "?/0".to_owned()
        } else {
            let auto = if auto { " (auto)" } else { "" };
            format!(
                "{:.1}%/{}{auto}",
                used as f64 / context as f64 * 100.0,
                format_tokens(context)
            )
        };
        parts.push(context_stat);

        let mut model = self
            .effective_profile()
            .map(|profile| {
                if !self.models.reasoning_visible() {
                    return profile.model.clone();
                }
                let thinking = if profile.thinking == "off" {
                    "thinking off"
                } else {
                    &profile.thinking
                };
                format!("{} • {thinking}", profile.model)
            })
            .or_else(|| self.model.clone())
            .unwrap_or_else(|| "no-model".into());

        let stats = parts.join(" ");
        if self.models.multiple_providers()
            && let Some(provider) = self.models.provider()
        {
            let qualified = format!("({provider}) {model}");
            if safe_text(&qualified).width() + stats.width() + 2 <= width {
                model = qualified;
            }
        }

        let location = if self.input.close_hint_until.is_some() {
            Line::styled(
                truncate("Press Ctrl+C again to close", width, "..."),
                role("accent"),
            )
        } else {
            Line::styled(truncate(&safe_text(&cwd), width, "..."), role("dim"))
        };
        [location, footer_stats(stats, &safe_text(&model), width)]
    }

    fn border_style(&self) -> Style {
        if self.editor.text().trim_start().starts_with('!') {
            return role("bashMode");
        }
        editor_border(
            self.effective_profile()
                .map_or("off", |profile| &profile.thinking),
        )
    }

    pub(super) fn branch_summary_working(&self) -> bool {
        self.tree
            .as_ref()
            .and_then(super::tree::Picker::summary_progress)
            .is_some()
    }

    fn spinner(&self) -> char {
        let spinner = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let frame = (self.started.elapsed().as_millis() / 80) as usize % spinner.len();
        spinner[frame]
    }

    /// The streaming reply, and its prompt mark: like Pi's streaming
    /// assistant message, a reply without tool calls marks its first row.
    fn preview_rows(&self, width: u16) -> (Vec<Line<'static>>, Option<usize>) {
        let Some(preview) = &self.preview else {
            return (Vec::new(), None);
        };
        let mut lines = Vec::new();
        if preview.truncated {
            lines.push(Line::styled(
                " [Earlier stream content omitted from preview; saved output follows when complete.]",
                role("dim"),
            ));
        }
        let first = lines.len();
        lines.extend(self.transcript.assistant_preview_rows(
            &preview.text,
            &preview.thinking,
            self.thinking,
            width,
        ));
        let mark = (preview.tools.is_empty() && lines.len() > first).then_some(first);
        for tool in &preview.tools {
            lines.extend(
                self.transcript
                    .tool_preview_rows(&tool.name, &tool.arguments, width),
            );
        }
        (lines, mark)
    }

    fn picker(&mut self, width: u16, height: u16) -> (Vec<Line<'static>>, (u16, u16)) {
        let view = self.editor.display(width.saturating_sub(2).max(1), 1);
        let query = view.lines.first().cloned().unwrap_or_default();
        let input = Line::raw(format!("> {query}"));
        if self.picker_rename.is_some() {
            let mut lines = vec![
                Line::raw(""),
                rule(width, role("accent")),
                Line::raw(""),
                Line::styled(" Rename Session", Style::new().add_modifier(Modifier::BOLD)),
                Line::raw(""),
                input,
                Line::raw(""),
                Line::styled(" enter to save · esc to cancel", role("dim")),
            ];
            if visible_status(&self.status) {
                lines.push(Line::styled(safe_text(&self.status), role("dim")));
            }
            lines.extend([Line::raw(""), rule(width, role("accent"))]);
            lines.extend(self.footer(width));
            return (lines, (view.cursor.0 + 2, 5));
        }
        let rows = self.filtered_rows();
        let footer_height = if self.session.is_some() { 2 } else { 0 };
        let available = usize::from(height)
            .saturating_sub(10 + footer_height)
            .clamp(1, 10);
        let start = self
            .selected
            .saturating_sub(available / 2)
            .min(rows.len().saturating_sub(available));
        let cwd_scope = !self.picker_all;
        let title = if cwd_scope {
            "Resume Session (Current Folder)"
        } else {
            "Resume Session (All)"
        };
        let right = Line::from(vec![
            Span::styled(
                if cwd_scope {
                    "◉ Current Folder"
                } else {
                    "○ Current Folder"
                },
                role(if cwd_scope { "accent" } else { "muted" }),
            ),
            Span::styled(" | ", role("muted")),
            Span::styled(
                if cwd_scope { "○ All" } else { "◉ All" },
                role(if cwd_scope { "muted" } else { "accent" }),
            ),
            Span::raw("  "),
            Span::styled("Name: ", role("muted")),
            Span::styled(
                if self.picker_named { "Named" } else { "All" },
                role("accent"),
            ),
            Span::raw("  "),
            Span::styled("Sort: ", role("muted")),
            Span::styled(self.picker_sort.label(), role("accent")),
        ]);
        let path = if self.picker_paths { "on" } else { "off" };
        let mut key_spans = vec![
            Span::styled("ctrl+s", role("dim")),
            Span::styled(" sort · ", role("muted")),
            Span::styled("ctrl+n", role("dim")),
            Span::styled(" named · ", role("muted")),
            Span::styled("ctrl+d", role("dim")),
            Span::styled(" delete · ", role("muted")),
            Span::styled("ctrl+p", role("dim")),
            Span::styled(format!(" path ({path})"), role("muted")),
        ];
        if self.session.is_some() {
            key_spans.extend([
                Span::styled(" · ", role("muted")),
                Span::styled("ctrl+r", role("dim")),
                Span::styled(" rename", role("muted")),
            ]);
        }
        let threaded = self.picker_sort == super::PickerSort::Threaded
            && self.picker_rename.is_none()
            && self.editor.is_empty();
        if threaded && rows.iter().any(|row| row.coordination.child_count > 0) {
            key_spans.extend([
                Span::styled(" · ", role("muted")),
                Span::styled("←/→", role("dim")),
                Span::styled(" collapse/expand", role("muted")),
            ]);
        }
        let deleting = self.picker_delete.as_ref().map(|(session, _)| session.id);
        let confirming = self.picker_delete.as_ref().filter(|_| !self.pending);
        let (first_hint, second_hint) = if let Some((session, ephemeral)) = confirming {
            // Pi's confirmation header, with Quip's default-No keys.
            let [question, keys] = self.picker_delete_hint(session, *ephemeral, usize::from(width));
            (question, clip_line(keys, usize::from(width)))
        } else if let Some(flash) = self.live_flash() {
            (
                Line::styled(
                    truncate(&flash.text, usize::from(width), "…"),
                    flash.style(),
                ),
                Line::raw(""),
            )
        } else {
            (
                Line::from(vec![
                    Span::styled("tab", role("dim")),
                    Span::styled(
                        " scope · re:<pattern> regex · \"phrase\" exact",
                        role("muted"),
                    ),
                ]),
                Line::from(key_spans),
            )
        };
        let mut lines = vec![
            Line::raw(""),
            rule(width, role("accent")),
            Line::raw(""),
            pair(
                Line::styled(title, Style::new().add_modifier(Modifier::BOLD)),
                right,
                usize::from(width),
            ),
            first_hint,
            second_hint,
            Line::raw(""),
            input,
            Line::raw(""),
        ];
        if rows.is_empty() {
            let empty = match (self.picker_named, cwd_scope) {
                (true, true) => {
                    "  No named sessions in current folder. Press ctrl+n to show all, or tab to view all."
                }
                (true, false) => "  No named sessions found. Press ctrl+n to show all.",
                (false, true) => "  No sessions in current folder. Press tab to view all.",
                (false, false) => "  No sessions found",
            };
            lines.push(Line::styled(empty, role("dim")));
        }
        for (index, row) in rows.iter().enumerate().skip(start).take(available) {
            let selected = index == self.selected;
            let cwd = short_path(&row.session.cwd);
            let agent = row.coordination.agent.as_ref();
            let agent_state = row.coordination.state_label();
            let objective = row
                .goal
                .as_ref()
                .map(|goal| goal.objective.as_str())
                .or_else(|| agent.map(|agent| agent.objective.as_str()));
            let title = if row.session.name.is_empty() {
                row.first_prompt
                    .as_deref()
                    .or(objective)
                    .or_else(|| row.shell.map(|_| "Shell command"))
                    .unwrap_or("(empty session)")
            } else {
                &row.session.name
            };
            let mut name_style = if row.session.name.is_empty() {
                Style::default()
            } else {
                role("warning")
            };
            if self
                .session
                .as_ref()
                .is_some_and(|session| session.id == row.session.id)
            {
                name_style = role("accent");
            }
            let confirming = deleting == Some(row.session.id);
            if confirming {
                name_style = role("error");
            }
            if selected {
                name_style = name_style.add_modifier(Modifier::BOLD);
            }
            let name = match objective.filter(|objective| *objective != title) {
                Some(objective) => format!("{title} · {objective}"),
                None => title.to_owned(),
            };
            let name = safe_text(&name)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let state = match row.run.as_ref().map(|run| run.state) {
                Some(RunState::Running) => " running",
                Some(RunState::Waiting)
                    if row.run.as_ref().is_some_and(super::retry::backing_off) =>
                {
                    " retrying"
                }
                Some(RunState::Waiting) => " waiting",
                Some(RunState::Paused) => " paused",
                Some(RunState::Blocked) => " blocked",
                Some(RunState::Interrupted) => " interrupted",
                _ => "",
            };
            let mut marker = if row.ephemeral {
                "[ephemeral] ".to_owned()
            } else {
                String::new()
            };
            if threaded {
                if agent.is_some() {
                    let indent = row
                        .coordination
                        .depth
                        .saturating_sub(1)
                        .saturating_mul(2)
                        .min(usize::from(width) / 4);
                    marker.push_str(&" ".repeat(indent));
                }
                if row.session.parent_id.is_some() {
                    marker.push_str("└─ ");
                }
                if row.coordination.child_count > 0 {
                    marker.push_str(if self.picker_collapsed.contains(&row.session.id) {
                        "▸ "
                    } else {
                        "▾ "
                    });
                }
            }
            let cursor = if selected { "› " } else { "  " };
            let age = format_age(row.last_activity(), quip_runtime::now_ms());
            let right = if self.picker_paths {
                format!("{} {} {} {age}", cwd, row.session.id, row.message_count)
            } else if !cwd_scope {
                let project = row
                    .coordination
                    .project
                    .as_deref()
                    .map(short_path)
                    .unwrap_or(cwd);
                format!("{project} {} {age}", row.message_count)
            } else {
                format!("{} {age}", row.message_count)
            };
            let state = if agent_state == Some(state.trim()) {
                ""
            } else {
                state
            };
            let mut right = match &row.goal {
                Some(goal) => {
                    let status = status_label(goal.status);
                    let run_state = if state.trim_start() == status {
                        ""
                    } else {
                        state
                    };
                    format!("{right}{run_state} goal {status}")
                }
                None => format!("{right}{state}"),
            };
            if row.shell == Some(SessionShellActivity::Running) {
                right.push_str(" shell running");
            }
            let right = if let Some((agent, label)) = agent.zip(agent_state) {
                format!("agent {label} · {} · {right}", agent.model)
            } else {
                right
            };
            let right = match row.coordination.child_count {
                0 => right,
                count => {
                    let active = row.coordination.active_descendants;
                    let members = if count == 1 { "child" } else { "children" };
                    let count = if active == 0 {
                        format!("{count} {members}")
                    } else {
                        format!("{count} {members}, {active} active agents")
                    };
                    format!("{count} · {right}")
                }
            };
            let name_width = usize::from(width)
                .saturating_sub(cursor.width() + marker.width() + right.width() + 2)
                .max(10);
            let left = Line::from(vec![
                Span::styled(cursor, role("accent")),
                Span::styled(marker, role("dim")),
                Span::styled(truncate(&name, name_width, "…"), name_style),
            ]);
            let left_width = left.width();
            let mut spans = left.spans;
            spans.push(Span::raw(
                " ".repeat(
                    usize::from(width)
                        .saturating_sub(left_width + right.width())
                        .max(1),
                ),
            ));
            let occupied: usize = spans.iter().map(Span::width).sum();
            let available = usize::from(width).saturating_sub(occupied);
            spans.push(Span::styled(
                truncate(&safe_text(&right), available, "..."),
                role(if confirming { "error" } else { "dim" }),
            ));
            let row = clip_line(Line::from(spans), usize::from(width));
            lines.push(if selected {
                row.style(role("selectedBg"))
            } else {
                row
            });
        }
        if start != 0 || start + available < rows.len() {
            lines.push(Line::styled(
                format!("  ({}/{})", self.selected + 1, rows.len()),
                role("dim"),
            ));
        }
        if visible_status(&self.status) {
            lines.push(Line::styled(safe_text(&self.status), role("dim")));
        }
        lines.extend([Line::raw(""), rule(width, role("accent"))]);
        if self.session.is_some() {
            lines.extend(self.footer(width));
        }
        (lines, (view.cursor.0 + 2, 7))
    }
}

fn paint_inline_cursor(line: &mut Line<'static>, column: usize) {
    let mut cell = 0;
    for index in 0..line.spans.len() {
        let span = &line.spans[index];
        let next = cell + span.width();
        if column < next {
            let mut offset = cell;
            for (from, grapheme) in span.content.grapheme_indices(true) {
                let end = offset + grapheme.width();
                if column < end {
                    let to = from + grapheme.len();
                    let mut replacement = Vec::with_capacity(3);
                    if from > 0 {
                        replacement.push(Span::styled(span.content[..from].to_owned(), span.style));
                    }
                    replacement.push(Span::styled(
                        grapheme.to_owned(),
                        span.style.add_modifier(Modifier::REVERSED),
                    ));
                    if to < span.content.len() {
                        replacement.push(Span::styled(span.content[to..].to_owned(), span.style));
                    }
                    line.spans.splice(index..=index, replacement);
                    return;
                }
                offset = end;
            }
        }
        cell = next;
    }
    line.spans
        .push(Span::raw(" ".repeat(column.saturating_sub(cell))));
    line.spans.push(Span::styled(
        " ",
        Style::new().add_modifier(Modifier::REVERSED),
    ));
}

/// Draw the jump button on `row` between `area` and the scrollbar column at
/// `right`, the way Pi composites it over the transcript.
fn jump_button(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    row: u16,
    right: u16,
) -> Option<(u16, std::ops::Range<u16>)> {
    let label = truncate(JUMP_TO_LATEST, usize::from(area.width), "");
    let column = area.x + (area.width - label.width() as u16) / 2;
    let text = truncate(&label, usize::from(right.saturating_sub(column)), "");
    let end = column + text.width() as u16;
    if end == column {
        return None;
    }
    if column > area.x && buffer[(column - 1, row)].symbol().width() > 1 {
        buffer[(column - 1, row)].set_symbol(" ");
    }
    for x in column..end {
        buffer[(x, row)].reset();
    }
    let style = role("text").patch(role("selectedBg"));
    buffer.set_stringn(column, row, &text, usize::from(end - column), style);
    Some((row, column..end))
}
/// The editor's columns at a terminal width, as Pi's `Editor.render` lays
/// them out: `[ui].editor_padding_x` blank columns on each side, at most
/// half the width less one. Without padding, the last column is kept for
/// the cursor; with padding, the cursor may stand in the right padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EditorColumns {
    padding: u16,
    /// The text and completion menu between the padding.
    content: u16,
    /// Where the text wraps.
    layout: u16,
}

impl EditorColumns {
    fn new(width: u16, padding: u8) -> Self {
        let padding = u16::from(padding).min(width.saturating_sub(1) / 2);
        let content = width.saturating_sub(padding * 2).max(1);
        let layout = if padding == 0 {
            content.saturating_sub(1).max(1)
        } else {
            content
        };
        Self {
            padding,
            content,
            layout,
        }
    }
}

/// `line` after `indent`, which keeps the line's own style off the indent.
fn indent_line(line: Line<'static>, indent: &str) -> Line<'static> {
    if indent.is_empty() {
        return line;
    }
    let style = line.style;
    let mut spans = vec![Span::raw(indent.to_owned())];
    spans.extend(
        line.spans
            .into_iter()
            .map(|span| Span::styled(span.content, style.patch(span.style))),
    );
    Line::from(spans)
}

fn render_rows(frame: &mut Frame, area: Rect, offset: u16, lines: Vec<Line<'static>>) {
    for (row, line) in lines.into_iter().enumerate() {
        frame.render_widget(
            line,
            Rect::new(area.x, area.y + offset + row as u16, area.width, 1),
        );
    }
}

fn visible_status(status: &str) -> bool {
    !matches!(
        status,
        "" | "Connecting to daemon..."
            | "Attached. /quit detaches; Esc pauses active work."
            | "Command accepted."
            | "Submitting prompt..."
            | "Search chats. Enter attaches without starting a turn; Esc returns."
    )
}

fn rule(width: u16, style: Style) -> Line<'static> {
    Line::styled("─".repeat(usize::from(width)), style)
}

/// The startup header, which Pi's `quietStartup` trims: `header` keeps the
/// logo, version and key hints but never lists loaded resources, and `true`
/// draws no header. Resource diagnostics stay in every mode, as Pi shows
/// them when quiet.
fn header(
    width: u16,
    expanded: bool,
    frame: usize,
    resources: &ResourceInventory,
    extension_issues: &[String],
    quiet: QuietStartup,
) -> Vec<Line<'static>> {
    let sections = resource_sections(resources, extension_issues, quiet == QuietStartup::Off);
    if quiet == QuietStartup::On {
        // Pi follows each diagnostics block with one blank row.
        let mut lines = Vec::new();
        if expanded {
            for section in sections {
                lines.extend(section.rows(width));
                lines.push(Line::raw(""));
            }
        }
        return lines;
    }
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let intro =
        "Quip can explain its own features and look up its docs. Ask it how to use or extend Quip.";
    let hints = [
        ("escape", "to interrupt"),
        ("ctrl+c", "to clear"),
        ("ctrl+c twice", "to exit"),
        ("ctrl+d", "to exit (empty)"),
        ("ctrl+z", "to suspend"),
        ("ctrl+k", "to delete to end"),
        ("shift+tab", "to cycle thinking level"),
        ("ctrl+p/shift+ctrl+p", "to cycle models"),
        ("ctrl+l", "to select model"),
        ("ctrl+o", "to expand tools"),
        ("ctrl+t", "to expand thinking"),
        ("ctrl+g", "for external editor"),
        ("/", "for commands"),
        ("!", "to run bash"),
        ("!!", "to run bash (no context)"),
        ("option+enter", "to queue follow-up"),
        ("option+up", "to edit all queued messages"),
        ("ctrl+v", "to paste files on macOS, images, or text"),
        ("drop files", "to attach"),
    ];
    let mut lines = vec![
        Line::raw(""),
        Line::from(Span::styled(version, role("dim"))),
    ];
    let mut first = Vec::new();
    if expanded {
        first.push(Span::styled("escape", role("dim")));
        first.push(Span::styled(" to interrupt", role("muted")));
        lines.push(Line::from(first));
        for (key, text) in hints.into_iter().skip(1) {
            lines.push(Line::from(vec![
                Span::styled(format!(" {key}"), role("dim")),
                Span::styled(format!(" {text}"), role("muted")),
            ]));
        }
    } else {
        for (index, (key, text)) in [
            ("escape", "interrupt"),
            ("ctrl+c/ctrl+d", "clear/exit"),
            ("/", "commands"),
            ("!", "bash"),
            ("ctrl+o", "more"),
        ]
        .into_iter()
        .enumerate()
        {
            if index != 0 {
                first.push(Span::styled(" · ", role("muted")));
            }
            first.push(Span::styled(key, role("dim")));
            first.push(Span::styled(format!(" {text}"), role("muted")));
        }
        lines.push(Line::from(first));
        let onboarding = if quiet == QuietStartup::Off {
            "Press ctrl+o to show full startup help and loaded resources."
        } else {
            "Press ctrl+o to show full startup help."
        };
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(onboarding, role("dim")),
        ]));
    }
    if expanded {
        for section in sections {
            lines.push(Line::raw(""));
            lines.extend(section.rows(width));
        }
    }
    lines.push(Line::raw(""));
    add_header_logo(&mut lines, width, expanded, frame);
    lines.extend(
        wrap_preview(intro, width.saturating_sub(1))
            .into_iter()
            .map(|line| pad_line(line, role("dim"))),
    );
    lines.push(Line::raw(""));
    lines
}

/// One non-empty block of the expanded header's resource listing or
/// diagnostics.
struct ResourceSection<'a> {
    label: &'static str,
    entries: Vec<&'a str>,
    style: Style,
    heading: Style,
}

impl ResourceSection<'_> {
    fn rows(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = vec![Line::styled(self.label, self.heading)];
        for entry in &self.entries {
            lines.extend(
                wrap_preview(entry, width.saturating_sub(1))
                    .into_iter()
                    .map(|line| pad_line(line, self.style)),
            );
        }
        lines
    }
}

/// The header's resource blocks that have entries. `[Context]` and
/// `[Prompts]` list loaded resources, which quiet startup hides; the
/// diagnostics follow either way.
fn resource_sections<'a>(
    resources: &'a ResourceInventory,
    extension_issues: &'a [String],
    listing: bool,
) -> Vec<ResourceSection<'a>> {
    // Pi draws its warning headings, such as "[Extension issues]", in the
    // warning color.
    let mut sections = Vec::new();
    if listing {
        sections.push(ResourceSection {
            label: "[Context]",
            entries: resources.instructions.iter().map(String::as_str).collect(),
            style: role("muted"),
            heading: role("accent"),
        });
        sections.push(ResourceSection {
            label: "[Prompts]",
            entries: resources
                .templates
                .iter()
                .map(|t| t.path.as_str())
                .collect(),
            style: role("muted"),
            heading: role("accent"),
        });
    }
    sections.push(ResourceSection {
        label: "[Resource diagnostics]",
        entries: resources.diagnostics.iter().map(String::as_str).collect(),
        style: role("warning"),
        heading: role("warning"),
    });
    sections.push(ResourceSection {
        label: "[Extension issues]",
        entries: extension_issues.iter().map(String::as_str).collect(),
        style: role("warning"),
        heading: role("warning"),
    });
    sections.retain(|section| !section.entries.is_empty());
    sections
}

fn wide_logo(width: u16, expanded: bool) -> bool {
    width >= 96 || (expanded && width >= 64)
}

/// The Q shares the existing version and hint rows, including on resize.
fn add_header_logo(lines: &mut [Line<'static>], width: u16, expanded: bool, frame: usize) {
    let [violet, blue] = logo();
    if wide_logo(width, expanded) {
        for (line, mark) in lines
            .iter_mut()
            .zip(rotating_logo::render_frame(frame, violet, blue))
        {
            line.spans.splice(0..0, mark.spans);
        }
    } else {
        for (line, mark) in lines[1..]
            .iter_mut()
            .zip(rotating_logo::render_compact_frame(frame, violet, blue))
        {
            line.spans.splice(0..0, mark.spans);
        }
    }
}

fn footer_stats(stats: String, model: &str, width: usize) -> Line<'static> {
    let stats = truncate(&stats, width, "...");
    let right = truncate(model, width.saturating_sub(stats.width() + 2), "");
    if right.is_empty() {
        return Line::styled(stats, role("dim"));
    }
    let padding = width.saturating_sub(stats.width() + right.width());
    Line::styled(
        format!("{}{}{right}", stats, " ".repeat(padding)),
        role("dim"),
    )
}

fn pair(left: Line<'static>, right: Line<'static>, width: usize) -> Line<'static> {
    let right = clip_line(right, width);
    let right_width = right.width();
    let left = clip_line(left, width.saturating_sub(right_width + 1));
    let spacing = width.saturating_sub(left.width() + right_width);
    let mut spans = left.spans;
    spans.push(Span::raw(" ".repeat(spacing)));
    spans.extend(right.spans);
    Line::from(spans)
}

fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut remaining = width;
    let mut spans = Vec::new();
    for span in line.spans {
        if remaining == 0 {
            break;
        }
        let text = truncate(&span.content, remaining, "");
        remaining -= text.width();
        spans.push(Span::styled(text, line.style.patch(span.style)));
    }
    Line::from(spans)
}

fn pad_line(line: Line<'static>, style: Style) -> Line<'static> {
    Line::from(vec![Span::raw(" "), Span::styled(line.to_string(), style)])
}

pub(crate) fn truncate(text: &str, width: usize, ellipsis: &str) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let ellipsis = if ellipsis.width() <= width {
        ellipsis
    } else {
        ""
    };
    let max = width.saturating_sub(ellipsis.width());
    let mut occupied = 0;
    let mut clipped = String::new();
    for grapheme in text.graphemes(true) {
        let columns = grapheme.width();
        if occupied + columns > max {
            break;
        }
        occupied += columns;
        clipped.push_str(grapheme);
    }
    clipped.push_str(ellipsis);
    clipped
}

fn short_path(path: &str) -> String {
    let home = std::env::var_os("HOME");
    let Some(relative) = home
        .as_ref()
        .and_then(|home| Path::new(path).strip_prefix(home).ok())
    else {
        return path.to_owned();
    };
    if relative.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", relative.display())
    }
}

pub(super) fn format_tokens(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1000..=9999 => format!("{:.1}k", count as f64 / 1000.0),
        10_000..=999_999 => format!("{}k", (count + 500) / 1000),
        1_000_000..=9_999_999 => format!("{:.1}M", count as f64 / 1_000_000.0),
        _ => format!("{}M", count.saturating_add(500_000) / 1_000_000),
    }
}

fn format_age(timestamp: u64, now: u64) -> String {
    let seconds = now.saturating_sub(timestamp) / 1000;
    match seconds {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        86400..=604799 => format!("{}d", seconds / 86400),
        604800..=2591999 => format!("{}w", seconds / 604800),
        2592000..=31535999 => format!("{}mo", seconds / 2592000),
        _ => format!("{}y", seconds / 31536000),
    }
}

fn prompt_tokens(usage: &quip_types::TokenUsage) -> u64 {
    usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write)
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn expanded_header_lists_extension_issues() {
        let issues = ["Extension broken: extension could not start: NotFound".to_owned()];
        let rows = |expanded| -> Vec<String> {
            header(
                100,
                expanded,
                0,
                &ResourceInventory::default(),
                &issues,
                QuietStartup::Off,
            )
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect()
        };
        let expanded = rows(true);
        let label = expanded
            .iter()
            .position(|row| row == "[Extension issues]")
            .expect("extension issues section");
        assert_eq!(expanded[label + 1], issues[0]);
        let lines = header(
            100,
            true,
            0,
            &ResourceInventory::default(),
            &issues,
            QuietStartup::Off,
        );
        assert_eq!(lines[label].style, role("warning"));
        assert!(!rows(false).iter().any(|row| row.contains("Extension")));
    }

    fn quiet_rows(quiet: QuietStartup, expanded: bool, issues: &[String]) -> Vec<String> {
        let resources = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            templates: vec![quip_types::PromptTemplateInfo {
                name: "review".into(),
                description: "Review".into(),
                argument_hint: None,
                path: "/project/.quip/prompts/review.md".into(),
            }],
            diagnostics: vec!["Context file is too large".into()],
        };
        header(100, expanded, 0, &resources, issues, quiet)
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    #[test]
    fn quiet_startup_keeps_the_header_without_resources_or_drops_it() {
        let issues = ["Extension broken: extension could not start".to_owned()];
        let off = quiet_rows(QuietStartup::Off, false, &issues);
        assert!(off.iter().any(|row| {
            row.ends_with(" Press ctrl+o to show full startup help and loaded resources.")
        }));
        let expanded = quiet_rows(QuietStartup::Off, true, &issues);
        for label in [
            "[Context]",
            "[Prompts]",
            "[Resource diagnostics]",
            "[Extension issues]",
        ] {
            assert!(expanded.iter().any(|row| row == label), "{label}");
        }

        // `header`: the logo, version and hints stay; the onboarding line
        // drops " and loaded resources", and only the diagnostics remain.
        let trimmed = quiet_rows(QuietStartup::Header, false, &issues);
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        assert!(trimmed.iter().any(|row| row.ends_with(&version)));
        assert!(trimmed.iter().any(|row| row.ends_with("ctrl+o more")));
        assert!(
            trimmed
                .iter()
                .any(|row| row.ends_with(" Press ctrl+o to show full startup help."))
        );
        assert!(!trimmed.iter().any(|row| row.contains("loaded resources")));
        assert_eq!(trimmed.len(), off.len());
        let expanded = quiet_rows(QuietStartup::Header, true, &issues);
        assert!(
            expanded
                .iter()
                .any(|row| row.ends_with(" ctrl+z to suspend"))
        );
        assert!(
            !expanded
                .iter()
                .any(|row| row == "[Context]" || row == "[Prompts]")
        );
        assert!(!expanded.iter().any(|row| row.contains("AGENTS.md")));
        for label in ["[Resource diagnostics]", "[Extension issues]"] {
            assert!(expanded.iter().any(|row| row == label), "{label}");
        }

        // `true`: no header at all; Ctrl+O shows only the diagnostics, each
        // followed by a blank row.
        assert!(quiet_rows(QuietStartup::On, false, &issues).is_empty());
        assert_eq!(
            quiet_rows(QuietStartup::On, true, &issues),
            [
                "[Resource diagnostics]",
                " Context file is too large",
                "",
                "[Extension issues]",
                " Extension broken: extension could not start",
                "",
            ]
        );
        let lines = header(
            100,
            true,
            0,
            &ResourceInventory::default(),
            &issues,
            QuietStartup::On,
        );
        assert_eq!(lines[0].style, role("warning"));
    }

    #[test]
    fn a_quiet_startup_draws_no_logo_and_starts_with_the_transcript() {
        let mut app = crate::app::tests::attached();
        app.status.clear();
        app.preferences.quiet_startup = QuietStartup::On;
        let (document, _) = app.document(100);
        assert!(document.is_empty(), "{document:?}");
        assert!(!app.logo_in_view(100, 0));
        app.preferences.quiet_startup = QuietStartup::Header;
        assert!(app.logo_in_view(100, 0));
        let (document, _) = app.document(100);
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        assert!(
            document
                .iter()
                .any(|line| line.to_string().contains(&version))
        );
    }
}

#[cfg(test)]
mod editor_padding_tests {
    use super::*;

    #[test]
    fn editor_columns_follow_pi_padding_rules() {
        let columns = |width, padding| {
            let EditorColumns {
                padding,
                content,
                layout,
            } = EditorColumns::new(width, padding);
            (padding, content, layout)
        };
        // Without padding the last column holds the cursor, as before.
        assert_eq!(columns(80, 0), (0, 80, 79));
        assert_eq!(columns(80, 3), (3, 74, 74));
        // Padding takes at most half the width less one column.
        assert_eq!(columns(5, 3), (2, 1, 1));
        assert_eq!(columns(4, 3), (1, 2, 2));
        assert_eq!(columns(1, 3), (0, 1, 1));
        assert_eq!(columns(0, 0), (0, 1, 1));
    }

    #[test]
    fn editor_padding_indents_the_draft_its_cursor_and_the_menu() {
        let mut app = crate::app::tests::attached();
        app.status.clear();
        app.preferences.ui.editor_padding_x = 2;
        let text = "x".repeat(37);
        app.editor.set_text(&text).unwrap();
        let surface = app.surface(40, 30);
        // A blank row and the border precede the editor.
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], format!("  {}", "x".repeat(36)));
        assert_eq!(rows[3], "  x");
        assert_eq!(surface.cursor, Some((3, 3)));
        assert!(rows[4].starts_with('─'));

        app.editor.set_text("/").unwrap();
        app.refresh_completion();
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(surface.cursor, Some((3, 2)));
        assert!(rows[4].starts_with("  → settings"), "{rows:?}");
        assert!(rows[5].starts_with("    model"), "{rows:?}");
        // The selected row's accent stays off the padding.
        assert_eq!(surface.dock[4].spans[0].style, Style::default());
        assert_eq!(surface.dock[4].spans[1].style, role("accent"));

        app.preferences.ui.editor_padding_x = 0;
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], "/");
        assert!(rows[4].starts_with("→ settings"), "{rows:?}");
        assert_eq!(surface.cursor, Some((1, 2)));
    }
}
