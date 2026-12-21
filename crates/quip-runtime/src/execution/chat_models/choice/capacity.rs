//! Read-only spawn sizing. Use the spawn resolvers so provider defaults,
//! a stopped engine and a health cap are handled just as at registration.
use super::{
    ChatInference, ChatModel, ContextRequest, SessionId, child_route_error, external_context,
};
use crate::engine::omlx::ChildLoad;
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
    fn table(&self, model: &str) -> Option<&ContextGrantTable> {
        match self {
            Self::Managed(tables) => tables
                .iter()
                .find(|(id, _)| id == model)
                .map(|(_, grant)| grant),
            Self::Endpoint(grant) => Some(grant),
        }
    }

    pub(super) fn windows(&self, row: &ChatModel) -> Windows {
        if row.external.is_some() {
            return Windows {
                default_window_tokens: external_context(row, ContextRequest::Default).ok(),
                full_window_tokens: external_context(row, ContextRequest::Full).ok(),
                ..Default::default()
            };
        }
        let mut windows = Windows::default();
        let mut notes = Vec::new();
        match self.table(&row.id) {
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
    load: Option<ChildLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_windows_at_once: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_children: Option<ParallelChildren>,
}

/// An upper bound for independent requests on one shared worker. Running
/// requests can include the children being sized, so do not subtract them.
#[derive(Serialize)]
struct ParallelChildren {
    parent_window_tokens: u64,
    by_window: Vec<ChildCount>,
    note: &'static str,
}

#[derive(Serialize)]
struct ChildCount {
    child_window_tokens: u64,
    while_parent_waits: u64,
    alongside_parent: u64,
}

impl ParallelChildren {
    fn estimate(
        load: &ChildLoad,
        table: &ContextGrantTable,
        parent_window_tokens: u64,
    ) -> Option<Self> {
        let pool = load.pool_tokens?;
        let slots = u64::from(load.chats_at_once);
        let ContextGrantTable::Ready {
            offered,
            minimum,
            full,
            ..
        } = table
        else {
            return None;
        };
        // A separate full-window profile cannot share this ordinary pool.
        if slots == 0
            || *minimum == 0
            || *full > pool
            || !(1..=*full).contains(&parent_window_tokens)
        {
            return None;
        }
        let by_window: Vec<_> = offered
            .iter()
            .copied()
            .filter(|tokens| (*minimum..=*full).contains(tokens))
            .map(|tokens| ChildCount {
                child_window_tokens: tokens,
                while_parent_waits: slots.min(pool / tokens),
                alongside_parent: (slots - 1).min((pool - parent_window_tokens) / tokens),
            })
            .collect();
        (!by_window.is_empty()).then_some(Self {
            parent_window_tokens,
            by_window,
            note: "Maximum simultaneous child requests at each size. A model request reserves its whole window until it finishes. Tools and waits release it. Other work, agent limits and shared writers can reduce concurrency.",
        })
    }
}

impl ChatInference {
    pub(super) fn grants(&self) -> Grants {
        match &self.managed {
            Some(routes) => Grants::Managed(routes.child_windows()),
            None => Grants::Endpoint(self.endpoint_grants()),
        }
    }

    /// Price the model already selected by routing. Use the ordinary
    /// child grant even when the parent has pinned a larger window.
    pub(in crate::execution) fn default_child_window(&self, id: &str) -> Option<u64> {
        let grants = self.grants();
        let ContextGrantTable::Ready {
            minimum,
            default,
            full,
            model_limit,
            ..
        } = grants.table(id)?
        else {
            return None;
        };
        (*minimum > 0 && minimum <= default && default <= full && full <= model_limit)
            .then_some(*default)
    }

    pub(in crate::execution) async fn child_capacity(
        &self,
        session: SessionId,
    ) -> Result<Value, String> {
        let (parent, observed) = self
            .preferences_with_window(session)
            .await
            .map_err(|e| e.to_string())?;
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
        let grants = self.grants();
        let windows = grants.windows(row);
        let mut full_windows_at_once = None;
        let mut parallel_children = None;
        if let Some(load) = &load
            && let Some(pool) = load.pool_tokens
            && let Some(full) = windows.full_window_tokens
            && let Some(table) = grants.table(id)
        {
            full_windows_at_once = Some((pool / full).min(u64::from(load.chats_at_once)));
            let context = self.context_of(id);
            let parent_window = context.effective(context.target(id, &parent, observed.as_ref()));
            parallel_children = ParallelChildren::estimate(load, table, parent_window);
        }
        serde_json::to_value(Capacity {
            model: id,
            backend,
            windows,
            load,
            full_windows_at_once,
            parallel_children,
        })
        .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> (ChildLoad, ContextGrantTable) {
        (
            ChildLoad {
                current_copy_window_tokens: None,
                pool_tokens: Some(726_784),
                chats_at_once: 5,
                running: 1,
                waiting: 2,
            },
            ContextGrantTable::Ready {
                fallback: false,
                offered: vec![131_072, 262_144, 524_288, 726_784],
                default: 262_144,
                minimum: 131_072,
                full: 726_784,
                model_limit: 1_048_576,
            },
        )
    }

    #[test]
    fn shared_child_estimates_charge_the_parent_only_while_generating() {
        let (load, table) = worker();
        let sizes = |parent| {
            ParallelChildren::estimate(&load, &table, parent)
                .unwrap()
                .by_window
                .into_iter()
                .map(|row| {
                    (
                        row.child_window_tokens,
                        row.while_parent_waits,
                        row.alongside_parent,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sizes(726_784),
            [
                (131_072, 5, 0),
                (262_144, 2, 0),
                (524_288, 1, 0),
                (726_784, 1, 0)
            ]
        );
        assert_eq!(
            sizes(262_144),
            [
                (131_072, 5, 3),
                (262_144, 2, 1),
                (524_288, 1, 0),
                (726_784, 1, 0)
            ]
        );
        assert_eq!(sizes(16_384)[0], (131_072, 5, 4));
    }

    #[test]
    fn child_estimates_follow_slot_pressure_and_require_a_shared_window() {
        let (mut load, table) = worker();
        load.chats_at_once = 1;
        let estimate = ParallelChildren::estimate(&load, &table, 262_144).unwrap();
        assert!(
            estimate
                .by_window
                .iter()
                .all(|r| r.while_parent_waits == 1 && r.alongside_parent == 0)
        );
        assert!(ParallelChildren::estimate(&load, &table, 1_048_576).is_none());
        let stopped = ContextGrantTable::Stopped {
            model_limit: 1_048_576,
        };
        assert!(ParallelChildren::estimate(&load, &stopped, 262_144).is_none());
        load.pool_tokens = None;
        assert!(ParallelChildren::estimate(&load, &table, 262_144).is_none());
    }
}
