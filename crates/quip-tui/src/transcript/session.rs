//! Pi's /session report. Its snapshot stays in this client's transcript.

use super::{Line, Modifier, Rows, Span, Style, Transcript, safe_text};
use quip_types::{ChatModelState, Session, SessionId, SessionStats};

pub(super) struct SessionInfo {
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
                effective: state.display.context_tokens,
                limit: state.context_limit,
                reason: single_line(&state.context_reason),
            });
        self.push_notice(super::NoticeContent::Session(SessionInfo {
            id: session.id,
            name: single_line(&session.name),
            file: single_line(file),
            cwd: single_line(session.effective_cwd()),
            stats,
            context,
        }));
    }
}

impl SessionInfo {
    pub fn render(&self, rows: &mut Rows, width: u16) {
        let heading = |rows: &mut Rows, name| {
            rows.padded(
                name,
                width,
                Style::default().add_modifier(Modifier::BOLD),
                Style::default(),
                false,
            );
        };
        let field = |rows: &mut Rows, label, value: &str| {
            rows.styled(
                &[
                    Span::styled(label, crate::palette::role("dim")),
                    Span::raw(value),
                ],
                width,
                Style::default(),
                false,
            );
        };
        heading(rows, "Session Info");
        rows.push(Line::raw(""));
        if !self.name.is_empty() {
            field(rows, "Name: ", &self.name);
        }
        field(rows, "File: ", &self.file);
        field(rows, "ID: ", &self.id.to_string());
        field(rows, "Directory: ", &self.cwd);
        rows.push(Line::raw(""));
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
        rows.push(Line::raw(""));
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
        rows.push(Line::raw(""));
        heading(rows, "Cache Warming");
        field(rows, "Mode: ", "off");
        field(rows, "Status: ", "Inactive (cache warming unavailable)");
        if self.stats.cost_usd > 0.0 {
            rows.push(Line::raw(""));
            heading(rows, "Cost");
            field(rows, "Total: ", &format!("${:.3}", self.stats.cost_usd));
        }
        if let Some(context) = &self.context {
            rows.push(Line::raw(""));
            heading(rows, "Context");
            let chat = match context.requested {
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
