//! Convert an ACP replay. Use one stable ledger line per message or tool.
//! ACP has no trusted timestamps, and a load says nothing about which model
//! wrote a particular reply.

use super::*;
use quip_external_session::antigravity::{Record, ToolStatus, Transcript};

/// Prepares an Antigravity history for the normal import checks and fitting.
pub fn prepare_antigravity(
    transcript: &Transcript,
    source: ImportSource,
    blobs: &BlobStore,
    options: &ImportOptions<'_>,
) -> Result<PreparedForeign, ImportError> {
    let mut builder = Builder::new(source, blobs, options);
    builder.redactions.set(
        builder
            .redactions
            .get()
            .saturating_add(transcript.redactions),
    );
    for (line, record) in &transcript.entries {
        let origin = Origin {
            key: Some(format!("line:{}", line.number)),
            lines: vec![line.clone()],
            at: None,
            provenance: None,
        };
        let omitted = match record {
            Record::User(message) | Record::Assistant(message) => {
                let blocks = vec![builder.text_block(&message.text)?];
                if matches!(record, Record::User(_)) {
                    builder.push(Draft::User(blocks), &origin);
                } else {
                    builder.assistant_blocks(blocks, None, &origin);
                }
                message.omitted
            }
            Record::Tool {
                name,
                missing_input,
                status,
                output,
            } => {
                // Opaque ACP IDs can contain arbitrary data and never enter
                // the transfer. Assign the receipt to this call only.
                let call_id = format!("acp_{}", line.number);
                let name = if builder.redact(name) == *name {
                    name.as_str()
                } else {
                    UNNAMED_TOOL
                };
                builder.findings.lossy_arguments += u32::from(*missing_input);
                builder.call(&call_id, name, json!({}), None, &origin)?;
                let text = if output.text.is_empty() {
                    "[No tool output was included in the Antigravity replay.]"
                } else {
                    &output.text
                };
                let blocks = if *status == ToolStatus::Completed {
                    builder.output_blocks(text)?
                } else {
                    builder.output_blocks(&format!("Tool reported an error:\n{text}"))?
                };
                builder.push(Draft::Result { call_id, blocks }, &origin);
                output
                    .omitted
                    .saturating_add(u32::from(output.text.is_empty()))
            }
        };
        builder.findings.unsupported_blocks =
            builder.findings.unsupported_blocks.saturating_add(omitted);
    }
    builder.finish(Finish {
        title: None,
        cwd: Some(transcript.cwd.clone()),
        prior: None,
        prior_lines: Vec::new(),
        goals: Vec::new(),
        indexed: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_external_session::antigravity::{Replay, decode};

    #[test]
    fn antigravity_replay_imports_inert_redacted_tool_history() {
        let secret = "example-private-value-0001";
        let mut replay = Replay::new("session", "/project").unwrap();
        for update in [
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Ask "}}),
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":secret}}),
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"image","data":"omitted","mimeType":"image/png"}}),
            json!({"sessionUpdate":"tool_call","title":"Look","name":"read","toolCallId":"source","rawInput":{"arg":secret}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"source","status":"failed","content":[
                {"type":"content","content":{"type":"text","text":secret}}
            ]}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"without_output","status":"completed","title":"No details","name":secret}),
        ] {
            replay
                .push(&json!({"sessionId":"session","update":update}))
                .unwrap();
        }
        let bytes = replay.finish().unwrap();
        let transcript = decode(&bytes).unwrap();
        let source = ImportSource {
            agent: ExternalAgent::Antigravity,
            file_name: "replay.jsonl".into(),
            sha256: quip_external_session::lines::sha256_hex(&bytes),
        };
        let prepared = prepare_antigravity(
            &transcript,
            source,
            &BlobStore::in_memory(),
            &ImportOptions::new(&KnownSecrets::from_vars([("DEPLOY_TOKEN", secret)]), 1),
        )
        .unwrap();
        assert!(!prepared.read_only());
        let notice = prepared.start_notice().unwrap();
        assert!(notice.contains("Antigravity"));
        assert!(is_import_start_notice(notice));
        assert_eq!(prepared.findings.synthetic_results, 0);
        assert_eq!(prepared.findings.orphan_results, 0);
        assert_eq!(prepared.findings.unsupported_blocks, 2);
        assert_eq!(prepared.findings.lossy_arguments, 1);
        assert_eq!(prepared.redactions, 3);
        let mut calls = Vec::new();
        let mut receipts = Vec::new();
        for entry in &prepared.entries {
            let rendered = serde_json::to_string(&entry.payload).unwrap();
            assert!(!rendered.contains(secret));
            if let NodePayload::Message(message) = &entry.payload {
                if message.role == Role::Tool {
                    receipts.push(message.tool_call_id.clone().unwrap());
                    if receipts.len() == 1 {
                        assert!(rendered.contains("Tool reported an error"));
                    } else {
                        assert!(rendered.contains("No tool output"));
                    }
                }
                for block in &message.content {
                    if let ContentBlock::ToolCall {
                        call_id, arguments, ..
                    } = block
                    {
                        calls.push(call_id.clone());
                        assert_eq!(arguments, &json!({}));
                    }
                }
            }
        }
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0], calls[1]);
        assert_eq!(calls, receipts);
    }
}
