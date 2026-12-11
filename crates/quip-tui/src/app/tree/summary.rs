use super::{Action, App, Picker, TreeMutation, truncate};
use crate::{editor::Editor, network::SummaryUpdate, palette::role, transcript::safe_text};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{
    BranchId, BranchSummaryRequest, CommandId, MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES, NodeId,
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use std::borrow::Cow;
use tokio::sync::mpsc;

const CHOICES: [&str; 3] = ["No summary", "Summarize", "Summarize with custom prompt"];

pub(super) enum Summary {
    Choice {
        target: NodeId,
        selected: usize,
    },
    Custom {
        target: NodeId,
        editor: Box<Editor>,
    },
    Running {
        id: CommandId,
        target: NodeId,
        progress: Progress,
        cancelling: bool,
    },
}

pub(super) enum Progress {
    Working,
    Reconnecting,
    Opening,
}

impl Summary {
    pub(super) fn rows(&self, width: u16, height: u16) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
        let width = usize::from(width);
        let rule = || Line::styled("─".repeat(width), role("border"));
        let line = |text: &str, style| Line::styled(truncate(text, width, ""), style);
        let accent = role("accent");
        let muted = role("muted");
        let mut lines = vec![rule(), Line::raw("")];
        let cursor = match self {
            Self::Choice { selected, .. } => {
                lines.extend([
                    line(" Summarize branch?", accent.add_modifier(Modifier::BOLD)),
                    Line::raw(""),
                ]);
                for (index, choice) in CHOICES.iter().enumerate() {
                    let selected = *selected == index;
                    let text = if selected {
                        format!(" → {choice}")
                    } else {
                        format!("   {choice}")
                    };
                    lines.push(line(&text, if selected { accent } else { role("text") }));
                }
                lines.extend([
                    Line::raw(""),
                    line(" ↑↓ navigate  enter select  escape/ctrl+c cancel", muted),
                ]);
                None
            }
            Self::Custom { editor, .. } => {
                lines.extend([
                    line(" Custom summarization instructions", accent),
                    Line::raw(""),
                    rule(),
                ]);
                let max_lines = (height / 3).max(1).min(height.saturating_sub(12).max(1));
                let view = editor.display(width.saturating_sub(1).max(1) as u16, max_lines);
                let (column, row) = view.cursor;
                let cursor = (column, row.saturating_add(lines.len() as u16));
                lines.extend(view.lines.into_iter().map(Line::raw));
                lines.extend([
                    rule(),
                    Line::raw(""),
                    line(" enter submit  shift+enter newline  escape/ctrl+c cancel  ctrl+g external editor", muted),
                ]);
                Some(cursor)
            }
            Self::Running { .. } => unreachable!("running progress renders above the chat editor"),
        };
        lines.extend([Line::raw(""), rule()]);
        (lines, cursor)
    }

    pub(super) fn editor(&mut self) -> Option<&mut Editor> {
        match self {
            Self::Custom { editor, .. } => Some(editor),
            _ => None,
        }
    }

    pub(super) fn progress(&self) -> Option<&'static str> {
        match self {
            Self::Running {
                progress: Progress::Opening,
                ..
            } => Some("Opening selected history..."),
            Self::Running {
                progress: Progress::Reconnecting,
                cancelling: true,
                ..
            } => Some("Reconnecting to cancel branch summarization..."),
            Self::Running {
                progress: Progress::Reconnecting,
                ..
            } => Some("Reconnecting to branch summarization... (esc to cancel)"),
            Self::Running {
                cancelling: true, ..
            } => Some("Cancelling branch summarization..."),
            Self::Running { .. } => Some("Summarizing branch... (esc to cancel)"),
            _ => None,
        }
    }
}

impl Picker {
    pub(in crate::app) fn summary_progress(&self) -> Option<&'static str> {
        self.summary.as_ref().and_then(Summary::progress)
    }

    pub(in crate::app) fn summary_editor(&self) -> Option<&Editor> {
        match self.summary.as_ref()? {
            Summary::Custom { editor, .. } => Some(editor),
            _ => None,
        }
    }

    pub(in crate::app) fn summary_editor_mut(&mut self) -> Option<&mut Editor> {
        self.summary.as_mut()?.editor()
    }

    fn restore_summary_selection(&mut self, target: NodeId) {
        self.summary = None;
        self.query.clear();
        self.folded.clear();
        self.rebuild(Some(target));
    }
}

impl App {
    pub(super) fn tree_summary_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(tree) = self.tree.as_mut() else {
            return;
        };
        let Some(summary) = tree.summary.as_mut() else {
            return;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match summary {
            Summary::Choice { target, selected } => match key.code {
                KeyCode::Esc => {
                    let target = *target;
                    tree.restore_summary_selection(target);
                }
                KeyCode::Up | KeyCode::Char('k') if !control && !alt => {
                    *selected = selected.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') if !control && !alt => {
                    *selected = (*selected + 1).min(CHOICES.len() - 1)
                }
                KeyCode::Char('o') if control && !alt => {
                    self.tools = !self.tools;
                    self.transcript.set_visibility(self.thinking, self.tools);
                }
                KeyCode::Enter | KeyCode::Char('\n') => {
                    let target = *target;
                    match *selected {
                        0 => {
                            if let Some((session, branch)) = tree.snapshot.clone() {
                                self.apply_tree(
                                    session,
                                    branch,
                                    TreeMutation::Navigate(target),
                                    actions,
                                );
                            }
                        }
                        1 => self.start_branch_summary(target, None, actions),
                        _ => {
                            tree.summary = Some(Summary::Custom {
                                target,
                                editor: Box::default(),
                            })
                        }
                    }
                }
                _ => {}
            },
            Summary::Custom { target, editor } => match key.code {
                KeyCode::Esc => {
                    tree.summary = Some(Summary::Choice {
                        target: *target,
                        selected: 0,
                    })
                }
                KeyCode::Enter if shift => {
                    if editor.text().len() < MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES {
                        let _ = editor.insert("\n");
                    }
                }
                KeyCode::Enter => {
                    let target = *target;
                    let instructions = editor.text().trim();
                    let instructions = (!instructions.is_empty()).then(|| instructions.to_owned());
                    self.start_branch_summary(target, instructions, actions);
                }
                KeyCode::Char('g') if control && !alt => self.input.edit_external = true,
                KeyCode::Char('j') if control && !alt => {
                    if editor.text().len() < MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES {
                        let _ = editor.insert("\n");
                    }
                }
                KeyCode::Char('a') if control && !alt => editor.home(),
                KeyCode::Char('e') if control && !alt => editor.end(),
                KeyCode::Char('u') if control && !alt => editor.clear(),
                KeyCode::Up => editor.navigate_up(editor.layout_width()),
                KeyCode::Down => editor.navigate_down(editor.layout_width()),
                KeyCode::Left => editor.left(),
                KeyCode::Right => editor.right(),
                KeyCode::Home => editor.home(),
                KeyCode::End => editor.end(),
                KeyCode::Backspace => editor.backspace(),
                KeyCode::Delete => editor.delete(),
                KeyCode::Char(ch)
                    if !control
                        && !alt
                        && editor.text().len() + ch.len_utf8()
                            <= MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES =>
                {
                    let _ = editor.type_character(ch);
                }
                _ => {}
            },
            Summary::Running {
                id,
                progress,
                cancelling,
                ..
            } if key.code == KeyCode::Esc
                && !*cancelling
                && !matches!(progress, Progress::Opening) =>
            {
                let id = *id;
                if self.send(actions, Action::CancelSummary(id))
                    && let Some(Summary::Running { cancelling, .. }) =
                        self.tree.as_mut().and_then(|tree| tree.summary.as_mut())
                {
                    *cancelling = true;
                }
            }
            Summary::Running { .. } => {}
        }
    }

    fn start_branch_summary(
        &mut self,
        target: NodeId,
        instructions: Option<String>,
        actions: &mpsc::Sender<Action>,
    ) {
        if self.is_working() {
            self.status =
                "Wait for the current response to finish before summarizing the branch.".into();
            return;
        }
        let Some((session, branch)) = self.tree.as_ref().and_then(|tree| tree.snapshot.as_ref())
        else {
            return;
        };
        let request = BranchSummaryRequest {
            id: CommandId::new(),
            session_id: session.id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: target,
            branch_id: BranchId::new(),
            summary_node_id: NodeId::new(),
            instructions,
        };
        let id = request.id;
        if self.send(actions, Action::SummarizeBranch(request)) {
            self.pending = true;
            self.status.clear();
            if let Some(tree) = &mut self.tree {
                tree.summary = Some(Summary::Running {
                    id,
                    target,
                    progress: Progress::Working,
                    cancelling: false,
                });
            }
        }
    }

    pub(in crate::app) fn update_branch_summary(&mut self, id: CommandId, state: SummaryUpdate) {
        let Some(tree) = &mut self.tree else { return };
        let Some(Summary::Running {
            id: active,
            target,
            progress,
            ..
        }) = &mut tree.summary
        else {
            return;
        };
        if *active != id {
            return;
        }
        match state {
            SummaryUpdate::Finished(_) => unreachable!("finished applies to ordinary compaction"),
            SummaryUpdate::Running => *progress = Progress::Working,
            SummaryUpdate::Reconnecting => *progress = Progress::Reconnecting,
            SummaryUpdate::Opening => *progress = Progress::Opening,
            SummaryUpdate::Cancelled => {
                let target = *target;
                tree.restore_summary_selection(target);
                self.pending = false;
                self.status.clear();
                self.notice("Branch summarization cancelled".into());
            }
            SummaryUpdate::Interrupted | SummaryUpdate::Failed(_) => {
                let message = match state {
                    SummaryUpdate::Failed(message) => {
                        format!("Branch summarization failed: {}", safe_text(&message))
                    }
                    _ => "Branch summarization interrupted. Reopen /tree to retry.".into(),
                };
                self.tree = None;
                self.pending = false;
                self.status.clear();
                self.notice(message);
            }
        }
    }
}

/// The upstream status indicator: a spinner in its role, then muted text.
pub(in crate::app) fn progress_row(
    spinner: char,
    spinner_role: &str,
    message: impl Into<Cow<'static, str>>,
) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(spinner.to_string(), role(spinner_role)),
        Span::raw(" "),
        Span::styled(message.into(), role("muted")),
    ])
}

#[cfg(test)]
impl Picker {
    /// A tree whose branch summary is still being written.
    pub(in crate::app) fn summarizing(id: quip_types::SessionId) -> Self {
        let mut picker = Self::new(super::Mode::Tree, id, super::Filter::Default);
        picker.summary = Some(Summary::Running {
            id: CommandId::new(),
            target: NodeId::new(),
            progress: Progress::Working,
            cancelling: false,
        });
        picker
    }
}
