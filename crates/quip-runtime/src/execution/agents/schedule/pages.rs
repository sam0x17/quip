//! Retrieve the end of a long report without sending an agent into the
//! journal files. Only public text from a settled work report is eligible.

use super::*;

const PAGE_BYTES: usize = 12 * 1024;

/// Resolve the source under the journal lock. Read and verify blobs on a
/// blocking worker after releasing the journal so that pauses and new
/// messages can still get through during a large read.
pub(in crate::execution::agents) struct Response {
    child: AgentRecord,
    message: Option<Message>,
    mail: Option<AgentMail>,
    answer: bool,
    source: String,
}

pub(in crate::execution::agents) fn result_page(
    store: &Store,
    child: AgentRecord,
    answer: bool,
) -> quip_store::Result<Response> {
    let mut response = Response {
        source: format!("{}:{}", child.id, child.revision),
        child,
        answer,
        message: None,
        mail: None,
    };
    let child = &response.child;
    if answer {
        if let Some((mail, message)) = store.latest_agent_answer(child)? {
            response.mail = Some(mail);
            response.message = message;
        }
    } else if let Some(result) = &child.result {
        if let Some(mail) = store.latest_result_mail(child.id, child.assignment_event)?
            && mail.to == child.parent_id
            && mail
                .body
                .chars()
                .take(SUMMARY_CHARS)
                .collect::<String>()
                .trim()
                == result.summary
        {
            response.mail = Some(mail);
        } else if let Some(found) = work_report(store, child)?
            && found.summary.trim() == result.summary
        {
            response.source = found.node.to_string();
            response.message = Some(store.agent_response(child, found.node)?);
        }
    }
    if let Some(mail) = &response.mail {
        response.source = mail.id.to_string();
    }
    Ok(response)
}

impl Response {
    pub(in crate::execution::agents) fn read(
        self,
        blobs: &BlobStore,
        offset: u64,
        source: Option<String>,
    ) -> quip_store::Result<serde_json::Value> {
        if (offset != 0 || source.is_some()) && source.as_deref() != Some(&self.source) {
            return Err(StoreError::Invalid("Use the source from the current agent_result. If the answer changed, start again without offset or source.".into()));
        }
        let mut page = Page {
            offset,
            ..Default::default()
        };
        let child = self.child;
        let mut result = child.result;
        if let Some(message) = self.message {
            page.message(blobs, &message)?;
        } else if let Some(mail) = self.mail {
            page.text(&mail.body);
        } else if self.answer {
            return Ok(
                serde_json::json!({"state":child.state,"latest_answer":null,"hint":"No answer received on this assignment yet. Wait for mail."}),
            );
        } else if let Some(report) = &result {
            page.text(&report.summary);
        }
        let (text, next) = page.finish()?;
        if self.answer {
            return Ok(
                serde_json::json!({"agent_id":child.id,"state":child.state,"source":self.source,"latest_answer":text,"next_offset":next}),
            );
        }
        if let Some(report) = &mut result {
            report.summary = text;
        }
        let mut value = serde_json::json!([child.id, child.state, child.reason, result]);
        if let Some(next) = next {
            value[3]["source"] = self.source.into();
            value[3]["next_offset"] = next.into();
        }
        Ok(value)
    }
}

#[derive(Default)]
struct Page {
    offset: u64,
    total: u64,
    bytes: Vec<u8>,
}
impl Page {
    fn text(&mut self, text: &str) {
        let range = self.range(text.len() as u64);
        self.bytes
            .extend_from_slice(&text.as_bytes()[range.start as usize..range.end as usize]);
    }
    fn range(&mut self, length: u64) -> std::ops::Range<u64> {
        let first = self.offset.saturating_sub(self.total).min(length);
        self.total = self.total.saturating_add(length);
        let last = first
            .saturating_add((PAGE_BYTES - self.bytes.len()) as u64)
            .min(length);
        first..last
    }
    fn message(&mut self, blobs: &BlobStore, message: &Message) -> quip_store::Result<()> {
        let mut first = true;
        for block in &message.content {
            if !matches!(
                block,
                ContentBlock::Text { .. }
                    | ContentBlock::TextBlob {
                        kind: TextBlobKind::Text,
                        ..
                    }
            ) {
                continue;
            }
            if !std::mem::take(&mut first) {
                self.text("\n");
            }
            match block {
                ContentBlock::Text { text, .. } => self.text(text),
                ContentBlock::TextBlob { source, .. } => {
                    let range = self.range(source.byte_length);
                    if !range.is_empty() {
                        self.bytes.extend(blobs.read_range(
                            source,
                            range.start,
                            (range.end - range.start) as usize,
                        )?);
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
    fn finish(mut self) -> quip_store::Result<(String, Option<u64>)> {
        let bad = || {
            StoreError::Invalid("Use the next_offset from the preceding agent_result page".into())
        };
        if self.offset > self.total {
            return Err(bad());
        }
        if let Err(error) = std::str::from_utf8(&self.bytes) {
            if error.error_len().is_some()
                || error.valid_up_to() == 0
                || self.offset + self.bytes.len() as u64 == self.total
            {
                return Err(bad());
            }
            self.bytes.truncate(error.valid_up_to());
        }
        let next = self.offset + self.bytes.len() as u64;
        Ok((
            String::from_utf8(self.bytes).map_err(|_| bad())?,
            (next < self.total).then_some(next),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pages_preserve_unicode_even_at_block_boundaries() {
        let text = "t".repeat(PAGE_BYTES - 1);
        let mut first = Page::default();
        first.text(&text);
        first.text("🦀 done");
        let (part, next) = first.finish().unwrap();
        assert_eq!(part, text);
        let mut second = Page {
            offset: next.unwrap(),
            ..Default::default()
        };
        second.text(&text);
        second.text("🦀 done");
        assert_eq!(second.finish().unwrap(), ("🦀 done".into(), None));
        let mut invalid = Page {
            offset: 1,
            ..Default::default()
        };
        invalid.text("🦀");
        assert!(invalid.finish().is_err());
    }
}
