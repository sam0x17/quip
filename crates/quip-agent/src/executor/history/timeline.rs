//! Additional public timeline rows. Each has its own role so a historical
//! suggestion, partial answer or generated summary never becomes a user turn.
use super::*;

impl Scan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_timeline(
        &mut self,
        id: NodeId,
        created_at: TimestampMs,
        payload: NodePayload,
        edit: Option<Vec<u8>>,
        blobs: &BlobStore,
        secrets: Option<&SecretRedactor>,
        cancellation: &Cancellation,
    ) -> Result<(), ToolError> {
        if edit.is_some() && !matches!(payload, NodePayload::CustomMessage { .. }) {
            return Ok(());
        }
        let mut fields = json!({});
        let (role, content) = match payload {
            NodePayload::Compaction { summary, .. }
            | NodePayload::BranchSummary { summary, .. } => {
                fields["notice"] =
                    "Unverified summary. Check the original messages and results.".into();
                (HistoryRole::Summary, vec![ContentBlock::text(summary)])
            }
            NodePayload::UserShell(result) => {
                let Some(message) = crate::context::user_shell_message(&result) else {
                    return Ok(());
                };
                fields["exit_code"] = json!(result.exit_code);
                fields["cancelled"] = result.cancelled.into();
                fields["truncated"] = result.truncated.into();
                (HistoryRole::Shell, message.content)
            }
            NodePayload::InterruptedAssistant {
                content,
                partial_response,
                ..
            } => {
                // No failure diagnostics, partial tool arguments or provider
                // data. Old uncertainty records contained private directions.
                let content = if partial_response["kind"] == "tool_uncertainty" {
                    vec![ContentBlock::text(
                        "Interrupted tool. Its outcome is unknown.",
                    )]
                } else {
                    content
                };
                fields["notice"] = "Interrupted output cannot establish that a tool ran.".into();
                (HistoryRole::Interrupted, content)
            }
            NodePayload::CustomMessage {
                content,
                display: true,
                kind,
            } if kind != EXTERNAL_REPLY_KIND => {
                let content = if let Some(bytes) = edit {
                    serde_json::from_slice::<Option<Vec<ContentBlock>>>(&bytes)
                        .map_err(|_| unavailable())?
                        .unwrap_or_default()
                } else {
                    content
                };
                if is_observer_kind(&kind) {
                    // Memory and compaction advice has a separate, approved
                    // review path. Only ordinary public remarks belong here.
                    let [ContentBlock::Text { text, item: None }] = content.as_slice() else {
                        return Ok(());
                    };
                    if !(text.starts_with("Observer: ")
                        || text.starts_with("Observer intervention: "))
                    {
                        return Ok(());
                    }
                    fields["source"] = "observer".into();
                }
                (HistoryRole::Custom, content)
            }
            _ => return Ok(()),
        };
        if !self.args.matches_role(role) {
            return Ok(());
        }
        let mut incomplete = false;
        let text = visible(
            &content,
            blobs,
            secrets,
            &mut incomplete,
            cancellation,
            false,
        );
        if cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if incomplete {
            fields["incomplete_text"] = true.into();
            self.incomplete = true;
        }
        if !text.is_empty() {
            self.scanned_bytes += text.len();
            self.add(id, created_at, role, &text, fields)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{branch, page, push};
    use super::*;

    #[test]
    fn only_public_shell_and_timeline_content_reaches_own_history() {
        let mut path = branch();
        let shell = |output: &str, exclude| {
            NodePayload::UserShell(UserShellResult {
                command: "echo".into(),
                output: output.into(),
                exit_code: Some(2),
                cancelled: false,
                truncated: false,
                exclude_from_context: exclude,
            })
        };
        let custom = |text: &str, display| NodePayload::CustomMessage {
            kind: OBSERVER_KIND.into(),
            display,
            content: vec![ContentBlock::text(text)],
        };
        let old = push(&mut path, custom("Observer: hidden old version", true));
        let mut nodes = vec![
            push(
                &mut path,
                NodePayload::ContextEdit {
                    target: old.id,
                    replacement: Some(vec![ContentBlock::text("Observer: correction")]),
                },
            ),
            old,
        ];
        for payload in [
            shell("hidden shell", true),
            shell("visible output", false),
            custom("Observer: hidden message", false),
            custom("Observer for memory: hidden note", true),
            NodePayload::InterruptedAssistant {
                run_id: RunId::new(),
                content: vec![
                    ContentBlock::text("visible fragment"),
                    ContentBlock::thinking("hidden reasoning"),
                    ContentBlock::tool_call("hidden", "tool", json!({})),
                ],
                model: None,
                usage: None,
                reason: "hidden reason".into(),
                partial_response: json!({"parts":"hidden diagnostics"}),
                failure: None,
            },
            NodePayload::BranchSummary {
                from: NodeId::new(),
                summary: "unverified".into(),
            },
        ] {
            nodes.insert(0, push(&mut path, payload));
        }
        let result = page(&path, &nodes, json!({"role":"all"}));
        assert!(!result.to_string().contains("hidden"));
        let rows = result["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["role"], "summary");
        assert_eq!(rows[1]["role"], "interrupted");
        assert_eq!(rows[1]["text"], "visible fragment");
        assert_eq!(rows[2]["role"], "shell");
        assert_eq!(rows[2]["exit_code"], 2);
        assert_eq!(rows[3]["text"], "Observer: correction");
        let user = page(&path, &nodes, json!({"role":"user"}));
        assert_eq!(user["messages"], json!([]));
    }
}
