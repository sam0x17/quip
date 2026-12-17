//! Read-only spawn sizing. Use the spawn resolvers so provider defaults,
//! a stopped engine and a health cap are handled just as at registration.
use super::{
    ChatInference, ChatModel, ContextRequest, SessionId, child_route_error, external_context,
};
use quip_store::ContextGrantTable;
use serde::Serialize;
use serde_json::Value;

pub(super) enum Grants {
    Managed(Vec<(String, ContextGrantTable)>),
    Endpoint(ContextGrantTable),
}

#[derive(Default, Serialize)]
pub(super) struct Windows {
    default_window_tokens: Option<u64>,
    full_window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum_window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<bool>,
}

impl Grants {
    pub(super) fn windows(&self, row: &ChatModel) -> Windows {
        if row.external.is_some() {
            return Windows {
                default_window_tokens: external_context(row, ContextRequest::Default).ok(),
                full_window_tokens: external_context(row, ContextRequest::Full).ok(),
                ..Default::default()
            };
        }
        let table = match self {
            Self::Managed(tables) => tables
                .iter()
                .find(|(id, _)| id == &row.id)
                .map(|(_, grant)| grant),
            Self::Endpoint(grant) => Some(grant),
        };
        let mut windows = Windows::default();
        let mut notes = Vec::new();
        match table {
            Some(ContextGrantTable::Ready {
                minimum,
                fallback,
                default,
                full,
                model_limit,
                ..
            }) if *minimum > 0 && minimum <= default && default <= full && full <= model_limit => {
                windows.default_window_tokens = Some(*default);
                windows.full_window_tokens = Some(*full);
                windows.minimum_window_tokens = Some(*minimum);
                if let Some(local) = row.local {
                    if let Some(note) = local.pool.and_then(|pool| pool.notice()) {
                        notes.push(note);
                    }
                    if *fallback {
                        windows.fallback = Some(true);
                        notes.push(
                            "No current measurement. Run quip probe to measure this host.".into(),
                        );
                    }
                }
            }
            Some(ContextGrantTable::Stopped { .. }) => {
                notes.push("Engine stopped. The window is set at the first request.".into())
            }
            _ => notes.push("No usable child window on the current engine.".into()),
        }
        if !notes.is_empty() {
            windows.note = Some(notes.join(" "));
        }
        windows
    }
}

#[derive(Serialize)]
struct Capacity<'a> {
    model: &'a str,
    backend: &'static str,
    #[serde(flatten)]
    windows: Windows,
    #[serde(flatten)]
    load: Option<crate::engine::omlx::ChildLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_windows_at_once: Option<u64>,
}

impl ChatInference {
    pub(super) fn grants(&self) -> Grants {
        match &self.managed {
            Some(routes) => Grants::Managed(routes.child_windows()),
            None => Grants::Endpoint(self.endpoint_grants()),
        }
    }

    pub(in crate::execution) async fn child_capacity(
        &self,
        session: SessionId,
    ) -> Result<Value, String> {
        let parent = self.preferences(session).await.map_err(|e| e.to_string())?;
        let view = self.view();
        if view.models.is_empty() {
            return Err("This chat has no available models.".into());
        }
        // An unavailable parent cannot implicitly select a different model.
        let id = parent
            .model
            .as_deref()
            .unwrap_or_else(|| &self.selection(&view, &parent).0.id);
        let row = view
            .models
            .iter()
            .find(|row| row.id == id)
            .ok_or("The parent model is unavailable. Check /model before starting a child.")?;
        if let Some(why) = child_route_error(&parent, row) {
            return Err(why.into());
        }
        let (backend, load) = match (&row.external, &self.managed) {
            (Some(_), _) => ("external", None),
            (None, Some(routes)) => ("local", routes.child_load(id)),
            (None, None) => ("endpoint", None),
        };
        let windows = self.grants().windows(row);
        let full_windows_at_once = load.as_ref().and_then(|load| {
            let count = load.pool_tokens?.checked_div(windows.full_window_tokens?)?;
            Some(count.min(u64::from(load.chats_at_once)))
        });
        serde_json::to_value(Capacity {
            model: id,
            backend,
            windows,
            load,
            full_windows_at_once,
        })
        .map_err(|e| e.to_string())
    }
}
