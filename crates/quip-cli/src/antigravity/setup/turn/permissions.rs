//! Each user decision can answer exactly one incoming request. Dropping
//! the question cancels it. The external CLI alone enforces permissions.

use super::{
    Event, Result, UNCERTAIN,
    events::{Updates, identifier},
};
use serde_json::{Value, json};
use std::{collections::HashSet, future::poll_fn, pin::Pin, task::Poll};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

pub struct Choice {
    pub name: String,
    pub scope: Scope,
}

/// Display the canonical scope as well as the external label. No default.
/// A choice is meaningful only for this particular instance.
pub struct Permission {
    title: String,
    choices: Vec<Choice>,
    answer: oneshot::Sender<usize>,
}

impl Permission {
    pub fn title(&self) -> &str {
        &self.title
    }
    pub fn choices(&self) -> &[Choice] {
        &self.choices
    }
    /// True means queued for delivery. A racing cancellation takes priority.
    pub fn select(self, index: usize) -> bool {
        index < self.choices.len() && self.answer.send(index).is_ok()
    }
}

struct Waiting {
    id: Value,
    tool: String,
    values: Vec<String>,
    answer: oneshot::Receiver<usize>,
}

#[derive(Default)]
pub(super) struct Pending {
    seen: HashSet<String>,
    waiting: Vec<Waiting>,
}

pub(super) fn reply(id: &Value, selected: Option<&str>) -> Value {
    let outcome = match selected {
        Some(option) => json!({"outcome":"selected","optionId":option}),
        None => json!({"outcome":"cancelled"}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}})
}

fn read_question(
    params: &Value,
    events: &mut Updates<'_>,
) -> Option<(String, Vec<Choice>, Vec<String>)> {
    let call = &params["toolCall"];
    let title = events.request_title(call)?;
    let items = params["options"].as_array()?;
    if items.is_empty() || items.len() > 16 {
        return None;
    }
    let mut values = Vec::new();
    let mut choices = Vec::new();
    let mut names = HashSet::new();
    for item in items {
        let name = events.label(&item["name"])?;
        let id = identifier(&item["optionId"]).ok()?.to_owned();
        if !names.insert(name.clone()) || values.contains(&id) {
            return None;
        }
        let scope = match item["kind"].as_str()? {
            "allow_once" => Scope::AllowOnce,
            "allow_always" => Scope::AllowAlways,
            "reject_once" => Scope::RejectOnce,
            "reject_always" => Scope::RejectAlways,
            _ => return None,
        };
        choices.push(Choice { name, scope });
        values.push(id);
    }
    Some((title, choices, values))
}

impl Pending {
    pub(super) fn request(
        &mut self,
        frame: &Value,
        events: &mut Updates<'_>,
        cancelling: bool,
        publish: &mut impl FnMut(Event),
    ) -> Result<Option<Value>> {
        let id = &frame["id"];
        if frame.get("result").is_some()
            || frame.get("error").is_some()
            || !(id.is_i64() || id.is_u64() || identifier(id).is_ok())
            || self.seen.len() >= 128
            || !self.seen.insert(id.to_string())
        {
            return Err(UNCERTAIN.into());
        }
        self.invalidate(&frame["params"]["toolCall"], false);
        if cancelling {
            return Ok(Some(reply(id, None)));
        }
        let Some((title, choices, values)) =
            read_question(&frame["params"], events).filter(|_| self.waiting.len() < 16)
        else {
            publish(Event::PermissionWithheld);
            return Ok(Some(reply(id, None)));
        };
        let (send, answer) = oneshot::channel();
        self.waiting.push(Waiting {
            id: id.clone(),
            tool: identifier(&frame["params"]["toolCall"]["toolCallId"])?.to_owned(),
            values,
            answer,
        });
        publish(Event::Permission(Permission {
            title,
            choices,
            answer: send,
        }));
        Ok(None)
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.waiting.is_empty()
    }

    // Keep consuming the answer for its original question. It must never
    // authorize the changed task or spill into a subsequent question.
    pub(super) fn invalidate(&mut self, update: &Value, settings: bool) {
        for pending in &mut self.waiting {
            if settings || update["toolCallId"].as_str() == Some(pending.tool.as_str()) {
                pending.values.clear();
            }
        }
    }

    pub(super) fn cancel_one(&mut self) -> Option<Value> {
        self.waiting.pop().map(|item| reply(&item.id, None))
    }

    pub(super) async fn decision(&mut self) -> (Value, bool) {
        let (index, choice) = poll_fn(|cx| {
            for (index, pending) in self.waiting.iter_mut().enumerate() {
                if let Poll::Ready(choice) = Pin::new(&mut pending.answer).poll(cx) {
                    return Poll::Ready((index, choice.ok()));
                }
            }
            Poll::Pending
        })
        .await;
        let request = self.waiting.swap_remove(index);
        let stale = request.values.is_empty();
        let result = reply(
            &request.id,
            choice
                .and_then(|i| request.values.get(i))
                .map(String::as_str),
        );
        (result, stale)
    }
}
