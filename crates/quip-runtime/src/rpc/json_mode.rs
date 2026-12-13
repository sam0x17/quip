//! One-shot JSON output shares the session translator with RPC. Print mode
//! owns the connection, turn receipt, journal cursor and interrupt handling.

use super::{
    daemon_error,
    events::translate::{Family, Out, Translator},
    hydrate::{self, Binding, Daemon, Wants},
    shape::iso_time,
};
use crate::{Client, RuntimeError, turn};
use quip_types::{
    ClientAction, Event, EventSequence, JournalEvent, ServerResult, Session, TurnPreview,
    rpc::RpcError,
};
use serde_json::{Value, json};

/// Translates a single accepted turn, starting at the first event of its
/// receipt. Reading the daemon's active run here would race a fast reply.
pub struct JsonStream {
    header: Value,
    translator: Translator,
}

impl JsonStream {
    /// Snapshot the chat's model before submitting the prompt.
    pub async fn prepare(client: &mut Client, session: &Session) -> Result<Self, RuntimeError> {
        let ServerResult::ChatModels(models) = turn::request(
            client,
            ClientAction::GetChatModels {
                session_id: session.id,
            },
        )
        .await?
        else {
            return Err(RuntimeError::State(
                "daemon returned the wrong chat models".into(),
            ));
        };
        let header = json!({
            "type": "session", "version": 3, "id": session.id,
            "timestamp": iso_time(session.created_at), "cwd": session.cwd,
        });
        let binding = Binding {
            session: session.clone(),
            run: None,
            goal: None,
            models,
        };
        let (translator, _) = Translator::bind(binding, 0);
        Ok(Self { header, translator })
    }

    /// First record of the stream, after turn acceptance.
    pub fn header(&self) -> Value {
        self.header.clone()
    }

    /// Read referenced message bodies before advancing the journal cursor.
    pub async fn event(
        &mut self,
        client: &mut Client,
        event: &JournalEvent,
    ) -> Result<Vec<Value>, RuntimeError> {
        let wants = Wants {
            text: self.translator.live_run().is_some(),
            images: false,
            queue: matches!(event.event, Event::InputQueueChanged { .. }),
            models: matches!(event.event, Event::ChatModelsChanged { .. }),
        };
        let mut reader = Reader {
            client,
            error: None,
        };
        let hydrated = hydrate::event(&mut reader, event, wants).await;
        if let Some(error) = reader.error {
            return Err(error);
        }
        // An unavailable blob still has a reference and preview.
        Ok(records(
            self.translator.event(event, hydrated.unwrap_or_default()),
        ))
    }

    /// The session events from a live preview, if it adds any content.
    pub fn preview(&mut self, preview: &TurnPreview, cursor: EventSequence) -> Vec<Value> {
        records(self.translator.preview(preview, cursor))
    }
}

fn records(out: Vec<Out>) -> Vec<Value> {
    out.into_iter()
        .filter(|item| item.family == Family::Session)
        .map(|mut item| {
            if let Some(fields) = item.record.as_object_mut() {
                fields.remove("seq");
            }
            item.record
        })
        .collect()
}

// Keep the original transport error for print mode's reconnect loop.
struct Reader<'a> {
    client: &'a mut Client,
    error: Option<RuntimeError>,
}

impl Daemon for Reader<'_> {
    async fn request(&mut self, action: ClientAction) -> Result<ServerResult, RpcError> {
        match turn::request(self.client, action).await {
            Ok(result) => Ok(result),
            Err(error @ RuntimeError::Remote(_)) => Err(daemon_error(error)),
            Err(error) => {
                self.error = Some(error);
                Err(super::unexpected("session data"))
            }
        }
    }
}
