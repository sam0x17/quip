//! The lines the chat flags give in a chat: their warnings, and the error
//! for a flag that did not apply to a chat opened after the launch chat.

use super::tests::attached;
use super::*;
use crate::palette::role;

/// The chat flags' warnings, and the error for a flag that did not
/// apply to a chat opened after the launch chat, are lines after the
/// chat in the warning and error colors, not the status.
#[test]
fn chat_flag_warnings_and_failures_are_lines_after_the_chat() {
    let mut app = attached();
    let status = app.status.clone();
    app.update(Update::Warning(
        "This chat keeps its saved tool selection: --no-tools.".into(),
    ));
    app.update(Update::ChatFlagsFailed(
        "InvalidRequest: fixture refusal".into(),
    ));
    assert_eq!(app.status, status);
    let rows = app.transcript.rows(80).to_vec();
    let row = |text: &str| {
        rows.iter()
            .find(|row| row.to_string().trim() == text)
            .unwrap_or_else(|| panic!("{text:?} was not drawn"))
            .clone()
    };
    let color = |row: &ratatui::text::Line<'_>| {
        row.spans
            .iter()
            .find(|span| !span.content.trim().is_empty())
            .map(|span| row.style.patch(span.style).fg)
    };
    let warning = row("Warning: This chat keeps its saved tool selection: --no-tools.");
    let error = row("Error: InvalidRequest: fixture refusal");
    assert_eq!(color(&warning), Some(role("warning").fg));
    assert_eq!(color(&error), Some(role("error").fg));
}
