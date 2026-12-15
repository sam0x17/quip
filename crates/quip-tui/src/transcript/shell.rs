//! The user-entered bash command card, shared by the live view and journal.

use super::{MAX_NODE_BYTES, MAX_SCAN_BYTES, Rows, sanitize};
use crate::{palette::role, row_source::RowSource};
use quip_types::{UserShellRecord, UserShellResult, UserShellStatus};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::borrow::Cow;

const PREVIEW_LINES: usize = 20;

pub(super) struct Card {
    command: String,
    output: String,
    excluded: bool,
    status: UserShellStatus,
    truncated: bool,
}

impl Card {
    pub(super) fn live(record: &UserShellRecord) -> Self {
        Self::new(
            &record.request.command,
            &record.output,
            record.request.exclude_from_context,
            &record.status,
            record.truncated,
        )
    }

    pub(super) fn saved(result: &UserShellResult) -> Self {
        let status = if result.cancelled {
            UserShellStatus::Cancelled
        } else {
            UserShellStatus::Completed {
                exit_code: result.exit_code.unwrap_or(0),
            }
        };
        Self::new(
            &result.command,
            &result.output,
            result.exclude_from_context,
            &status,
            result.truncated,
        )
    }

    fn new(
        command: &str,
        output: &str,
        excluded: bool,
        status: &UserShellStatus,
        truncated: bool,
    ) -> Self {
        let mut scan = 8192;
        let (mut command, command_cut) = sanitize(command, 2048, &mut scan);
        if command_cut {
            command.push('…');
        }
        let status = match status {
            UserShellStatus::Failed(reason) => {
                UserShellStatus::Failed(sanitize(reason, 1024, &mut scan).0)
            }
            other => other.clone(),
        };
        let reason_bytes = match &status {
            UserShellStatus::Failed(reason) => reason.len(),
            _ => 0,
        };
        // Normalize progress lines before stripping controls. Bound raw input
        // before allocating, even when reading a large imported journal entry.
        let mut raw_start = output.len().saturating_sub(MAX_SCAN_BYTES);
        while !output.is_char_boundary(raw_start) {
            raw_start += 1;
        }
        let raw = &output[raw_start..];
        let normalized = if raw.contains('\r') {
            Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(raw)
        };
        let mut scan = MAX_SCAN_BYTES;
        let (mut clean, _) = sanitize(&normalized, scan * 4, &mut scan);
        let budget = MAX_NODE_BYTES - command.len() - reason_bytes;
        let mut start = clean.len().saturating_sub(budget);
        while !clean.is_char_boundary(start) {
            start += 1;
        }
        if start > 0 {
            clean = clean[start..].to_owned();
        }
        Self {
            command,
            output: clean,
            excluded,
            status,
            truncated: truncated || raw_start > 0 || start > 0,
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.command.len()
            + self.output.len()
            + match &self.status {
                UserShellStatus::Failed(reason) => reason.len(),
                _ => 0,
            }
    }

    pub(super) fn render(&self, rows: &mut Rows, width: u16, expanded: bool, spinner: char) {
        let color = role(if self.excluded { "dim" } else { "bashMode" });
        let muted = role("muted");
        let base = Style::default();
        let border = Line::styled("─".repeat(usize::from(width.max(1))), color);
        rows.blank(base);
        rows.push_with(border.clone(), RowSource::SYNTHETIC);
        rows.padded(
            &format!("$ {}", self.command),
            width,
            color.add_modifier(Modifier::BOLD),
            base,
            true,
        );
        let mut hidden = 0;
        if !self.output.is_empty() {
            hidden = self
                .output
                .split('\n')
                .count()
                .saturating_sub(PREVIEW_LINES);
            if expanded {
                rows.blank(base);
                rows.padded(&self.output, width, muted, base, true);
            } else {
                let mut preview = rows.nested();
                preview.blank(base);
                for line in self.output.split('\n').skip(hidden) {
                    preview.padded(line, width, muted, base, true);
                }
                let skip = preview.rows.len().saturating_sub(PREVIEW_LINES);
                rows.take_rows(preview, skip, 0);
            }
        }
        if self.status == UserShellStatus::Running {
            // The spinner's label, which a copy leaves out.
            let label = rows.pushed;
            rows.styled(
                &[
                    Span::styled(format!("{spinner} "), color),
                    Span::styled(
                        format!(
                            "Running...{}",
                            rows.hints
                                .instruction(crate::keymap::Action::AppInterrupt, "cancel")
                        ),
                        muted,
                    ),
                ],
                width,
                base,
                true,
            );
            rows.synthetic_since(label);
        } else {
            let mut notes = Vec::new();
            let hint_shown = hidden > 0 && (!expanded || !rows.expand_key().is_empty());
            if hint_shown {
                let hint = if expanded {
                    format!("({} to collapse)", rows.expand_key())
                } else {
                    format!(
                        "... {hidden} more lines{}",
                        rows.hints
                            .instruction(crate::keymap::Action::AppToolsExpand, "expand")
                    )
                };
                notes.push((hint, muted));
            }
            match &self.status {
                UserShellStatus::Cancelled => {
                    notes.push(("(cancelled)".into(), rows.theme.warning))
                }
                UserShellStatus::Completed { exit_code } if *exit_code != 0 => {
                    notes.push((format!("(exit {exit_code})"), rows.theme.error));
                }
                UserShellStatus::Interrupted => {
                    notes.push(("(interrupted)".into(), rows.theme.warning))
                }
                UserShellStatus::Failed(reason) => {
                    notes.push((format!("Shell command failed: {reason}"), rows.theme.error))
                }
                _ => {}
            }
            if self.truncated {
                notes.push(("Output truncated".into(), rows.theme.warning));
            }
            if !notes.is_empty() {
                rows.blank(base);
                for (index, (note, color)) in notes.into_iter().enumerate() {
                    let label = rows.pushed;
                    rows.padded(&note, width, color, base, true);
                    // The hint to expand or collapse is about the card, not its output.
                    if index == 0 && hint_shown {
                        rows.synthetic_since(label);
                    }
                }
            }
        }
        rows.push_with(border, RowSource::SYNTHETIC);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::Transcript;
    use quip_types::{
        BranchId, CommandId, ConversationNode, NodeId, NodePayload, SessionId, UserShellRequest,
    };

    fn record(output: String) -> UserShellRecord {
        UserShellRecord {
            request: UserShellRequest {
                id: CommandId::new(),
                session_id: SessionId::new(),
                branch_id: BranchId::new(),
                command: "make check".into(),
                exclude_from_context: false,
            },
            status: UserShellStatus::Running,
            output,
            truncated: false,
            artifact: None,
            output_offset: 0,
            printed_bytes: None,
            output_raw_end: None,
        }
    }

    fn text(rows: &[Line<'_>]) -> String {
        rows.iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn live_and_saved_shell_cards_share_the_tail_expansion_and_status() {
        let mut shell = record(
            (0..25)
                .map(|n| format!("line {n:02}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        shell.status = UserShellStatus::Completed { exit_code: 9 };
        shell.truncated = true;
        shell.request.exclude_from_context = true;
        let entry = ConversationNode {
            step_ms: None,
            id: NodeId(shell.request.id.0),
            session_id: shell.request.session_id,
            branch_id: shell.request.branch_id,
            parent: None,
            created_at: 1,
            payload: NodePayload::UserShell(UserShellResult {
                command: shell.request.command.clone(),
                output: shell.output.clone(),
                exit_code: Some(9),
                cancelled: false,
                exclude_from_context: true,
                truncated: true,
            }),
        };
        let mut view = Transcript::new();
        let live = view.shell_preview_rows(&shell, 'o', 80);
        view.append(&entry);
        assert!(view.contains_node(entry.id));
        assert_eq!(live, view.rows(80));
        let compact = text(&live);
        assert!(compact.contains("$ make check"));
        assert_eq!(live[1].style, role("dim"));
        assert!(compact.contains("... 5 more lines (ctrl+o to expand)"));
        assert!(compact.contains("line 05"));
        assert!(compact.contains("line 24"));
        assert!(!compact.contains("line 04"));
        assert!(compact.contains("(exit 9)"));
        assert!(compact.contains("Output truncated"));
        view.set_visibility(true, true);
        let expanded = text(view.rows(80));
        assert!(expanded.contains("line 00"));
        assert!(expanded.contains("(ctrl+o to collapse)"));
    }

    #[test]
    fn narrow_shell_preview_caps_wrapped_rows_and_retains_final_output() {
        let shell = record(format!("{}LAST", "ab".repeat(300)));
        let view = Transcript::new();
        let rows = view.shell_preview_rows(&shell, '⠙', 10);
        assert!(rows.iter().all(|line| line.width() <= 10));
        let end = rows
            .iter()
            .position(|line| line.to_string().contains('⠙'))
            .unwrap();
        // The card starts with the spacer, border, and two wrapped command rows.
        assert_eq!(end - 4, PREVIEW_LINES);
        let output = text(&rows[4..end]);
        assert!(output.contains("LAST"));
        assert_eq!(rows[1].style, role("bashMode"));
    }

    #[test]
    fn live_shell_strips_controls_and_distinguishes_cancellation_from_failure() {
        let mut shell = record("old\rnew\r\n\x1b]52;c;hidden\x07\x1b[31mred\x1b[0m".into());
        shell.request.command = "echo \x1b]0;title\x07hello".into();
        let view = Transcript::new();
        let running = text(&view.shell_preview_rows(&shell, '⠙', 80));
        assert!(running.contains("⠙ Running... (escape to cancel)"));
        assert!(running.contains("$ echo hello"));
        assert!(running.contains("old\n new\n red"));
        assert!(!running.contains(['\x1b', '\r']));
        assert!(!running.contains("hidden"));
        shell.status = UserShellStatus::Cancelled;
        let cancelled = text(&view.shell_preview_rows(&shell, 'o', 80));
        assert!(cancelled.contains("(cancelled)"));
        assert!(!cancelled.contains("Running..."));
        shell.status = UserShellStatus::Failed("\x1b[32mfork failed".into());
        assert!(
            text(&view.shell_preview_rows(&shell, 'o', 80))
                .contains("Shell command failed: fork failed")
        );
        shell.status = UserShellStatus::Interrupted;
        assert!(text(&view.shell_preview_rows(&shell, 'o', 80)).contains("(interrupted)"));
    }

    #[test]
    fn large_shell_card_keeps_its_utf8_tail_within_the_transcript_budget() {
        let mut shell = record(format!("{}\nLAST", "界\t".repeat(MAX_SCAN_BYTES)));
        shell.request.command = "界".repeat(MAX_SCAN_BYTES);
        let card = Card::live(&shell);
        assert!(card.bytes() <= MAX_NODE_BYTES);
        assert!(card.output.ends_with("LAST"));
        assert!(card.truncated);
    }
}
