use super::{App, Screen};
use crate::transcript::{safe_text, wrap_preview};
use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph, Wrap},
};
use strapon_types::{RunState, TurnPhase};

impl App {
    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 10 || area.height < 6 {
            frame.render_widget(Paragraph::new("Enlarge terminal"), area);
            return;
        }
        let input_height = (self
            .editor
            .text()
            .bytes()
            .take(4096)
            .filter(|byte| *byte == b'\n')
            .take(6)
            .count() as u16
            + 3)
        .clamp(3, 8)
        .min(area.height.saturating_sub(4));
        let mut completion = self.completion_rows(area.width, Color::Cyan, Color::Gray);
        completion.truncate(usize::from(area.height.saturating_sub(input_height + 5)));
        let areas = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(2),
            Constraint::Length(input_height),
            Constraint::Length(completion.len() as u16),
            Constraint::Length(1),
        ])
        .split(area);
        let title = match &self.session {
            Some(session) => format!(
                " strapon | {} | {}",
                if session.name.is_empty() {
                    "Untitled"
                } else {
                    &session.name
                },
                session.cwd
            ),
            None => " strapon | local coding agent".into(),
        };
        frame.render_widget(
            Paragraph::new(safe_text(&title)).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            areas[0],
        );
        if self.screen == Screen::Picker {
            self.draw_picker(frame, areas[1]);
        } else {
            let preview = if self.older {
                Vec::new()
            } else {
                self.preview_rows(areas[1].width.saturating_sub(2))
            };
            let empty = self.transcript.is_empty() && preview.is_empty();
            let rows = self.transcript.rows(areas[1].width.saturating_sub(2));
            let total = rows.len() + preview.len();
            let height = areas[1].height.saturating_sub(2) as usize;
            self.scroll = self.scroll.min(total.saturating_sub(height));
            let end = total.saturating_sub(self.scroll);
            let start = end.saturating_sub(height);
            let mut visible = rows
                .iter()
                .chain(preview.iter())
                .skip(start)
                .take(end - start)
                .cloned()
                .collect::<Vec<_>>();
            if empty {
                visible.push(Line::from("Write a prompt below. /help lists commands."));
            }
            frame.render_widget(
                Paragraph::new(visible).block(Block::default().borders(Borders::ALL).title(
                    if self.older {
                        " History page "
                    } else {
                        " Chat "
                    },
                )),
                areas[1],
            );
        }
        frame.render_widget(
            Paragraph::new(safe_text(&self.status))
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::Yellow)),
            areas[2],
        );
        let width = areas[3].width.saturating_sub(2);
        let height = areas[3].height.saturating_sub(2);
        let view = self.editor.display(width, height);
        frame.render_widget(
            Paragraph::new(view.lines.join("\n")).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(if self.screen == Screen::Picker {
                        " Search "
                    } else {
                        " Prompt "
                    }),
            ),
            areas[3],
        );
        frame.set_cursor_position((
            areas[3].x + 1 + view.cursor.0.min(width.saturating_sub(1)),
            areas[3].y + 1 + view.cursor.1.min(height.saturating_sub(1)),
        ));
        frame.render_widget(Paragraph::new(completion), areas[4]);
        let footer = self.footer();
        frame.render_widget(
            Paragraph::new(safe_text(&footer)).style(Style::default().fg(Color::DarkGray)),
            areas[5],
        );
    }

    fn footer(&self) -> String {
        let state = self
            .run
            .as_ref()
            .map(|run| {
                if run.pause_requested && matches!(run.state, RunState::Running | RunState::Waiting)
                {
                    "pausing".into()
                } else {
                    format!("{:?}", run.state).to_lowercase()
                }
            })
            .unwrap_or_else(|| "idle".into());
        let usage = self
            .preview
            .as_ref()
            .map(|preview| &preview.usage)
            .or(self.usage.as_ref())
            .map(|usage| format!(" | in {} out {}", usage.input, usage.output))
            .unwrap_or_default();
        let model = self
            .model
            .as_ref()
            .map(|model| format!(" | {}", safe_text(model)))
            .unwrap_or_default();
        format!(
            " {state}{model}{usage} | {} entries | Enter send | Alt-Enter newline | Esc pause | Ctrl-R chats | Ctrl-Q detach",
            self.transcript.len()
        )
    }

    fn preview_rows(&self, width: u16) -> Vec<Line<'static>> {
        let Some(preview) = &self.preview else {
            return Vec::new();
        };
        let mut lines = vec![Line::styled(
            match preview.phase {
                TurnPhase::WaitingForModel => "Waiting for model",
                TurnPhase::CountingTokens => "Checking context size",
                TurnPhase::Generating => "Generating",
                TurnPhase::Compacting => "Compacting context",
                TurnPhase::ExecutingTool => "Running tool",
                TurnPhase::Completed => "Completed",
                TurnPhase::Paused => "Paused",
                TurnPhase::Blocked => "Blocked",
            },
            Style::default().fg(Color::Cyan),
        )];
        if preview.truncated {
            lines.push(Line::from("[Earlier stream content omitted from preview; saved output follows when complete.]"));
        }
        if !preview.thinking.is_empty() {
            if self.thinking {
                lines.extend(
                    wrap_preview(&preview.thinking, width)
                        .into_iter()
                        .map(|line| line.style(Style::default().fg(Color::DarkGray))),
                );
            } else {
                lines.push(Line::from("Thinking... (Ctrl-T to expand)"));
            }
        }
        lines.extend(wrap_preview(&preview.text, width));
        for tool in &preview.tools {
            lines.push(Line::styled(
                format!("Tool: {}", safe_text(&tool.name)),
                Style::default().fg(Color::Magenta),
            ));
            if self.tools {
                lines.extend(wrap_preview(&tool.arguments, width));
            }
        }
        lines
    }

    fn draw_picker(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let rows = self.filtered_rows();
        let height = area.height.saturating_sub(2) as usize;
        let start = self.selected.saturating_sub(height.saturating_sub(1));
        let mut lines = Vec::new();
        for (index, row) in rows.iter().enumerate().skip(start).take(height) {
            let state = row
                .run
                .as_ref()
                .map(|run| format!("{:?}", run.state).to_lowercase())
                .unwrap_or_else(|| "idle".into());
            let parent = if row.session.parent_id.is_some() {
                "  child: "
            } else {
                ""
            };
            let name = if row.session.name.is_empty() {
                "Untitled"
            } else {
                &row.session.name
            };
            let text = format!(
                "{}{}{} [{}] {}  {}",
                if index == self.selected { "> " } else { "  " },
                parent,
                name,
                state,
                row.session.cwd,
                row.session.id
            );
            lines.push(Line::styled(
                safe_text(&text),
                if index == self.selected {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default()
                },
            ));
        }
        if rows.is_empty() {
            lines.push(Line::from(
                "No matching chats. Esc returns to the attached chat.",
            ));
        }
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" Chats ({}) ", rows.len())),
            ),
            area,
        );
    }
}
