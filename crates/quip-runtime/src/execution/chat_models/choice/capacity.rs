//! Read-only spawn sizing. Use the spawn resolvers so provider defaults,
//! a stopped engine and a health cap are handled just as at registration.
use super::{
    ChatInference, ChatModel, ContextRequest, SessionId, child_route_error, external_context,
};
use crate::{engine::omlx::ChildLoad, execution::ContextChoices};
use quip_store::{AgentPolicy, ContextGrantTable};
use quip_types::{AdditionalAgents, ChildWindows};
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
            }) if *minimum > 0 && minimum <= full && default <= full && full <= model_limit => {
                if minimum <= default {
                    windows.default_window_tokens = Some(*default);
                } else {
                    notes.push(
                        "Auto is too small for the saved prompt. Choose a larger child window."
                            .into(),
                    );
                }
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
pub(in crate::execution) struct Capacity {
    model: String,
    backend: &'static str,
    #[serde(flatten)]
    windows: Windows,
    #[serde(flatten)]
    load: Option<ChildLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_windows_at_once: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_children: Option<ParallelChildren>,
    pub(in crate::execution) additional_agents: AdditionalAgents,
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
        let maximum = match (load.pool_tokens, load.fixed_row_window) {
            (Some(pool), None) => pool,
            (None, Some(window)) => window,
            _ => return None,
        };
        let slots = u64::from(load.chats_at_once);
        let ContextGrantTable::Ready {
            offered,
            minimum,
            full,
            fallback,
            ..
        } = table
        else {
            return None;
        };
        // A separate full-window profile cannot share this ordinary pool.
        if slots == 0
            || (*fallback && load.fixed_row_window.is_some())
            || *minimum == 0
            || *full > maximum
            || !(1..=*full).contains(&parent_window_tokens)
        {
            return None;
        }
        let by_window: Vec<_> = offered
            .iter()
            .copied()
            .filter(|tokens| (*minimum..=*full).contains(tokens))
            .map(|tokens| {
                let (while_parent_waits, alongside_parent) = match load.pool_tokens {
                    Some(pool) => (
                        slots.min(pool / tokens),
                        (slots - 1).min((pool - parent_window_tokens) / tokens),
                    ),
                    None => (slots, slots - 1),
                };
                ChildCount {
                    child_window_tokens: tokens,
                    while_parent_waits,
                    alongside_parent,
                }
            })
            .collect();
        (!by_window.is_empty()).then_some(Self {
            parent_window_tokens,
            by_window,
            note: if load.fixed_row_window.is_some() {
                "Maximum simultaneous child requests at each size. Each request occupies one fixed Mac row, even at a smaller window. Cache writes, other work and agent limits can reduce concurrency."
            } else {
                "Maximum simultaneous child requests at each size. A model request reserves its whole window until it finishes. Tools and waits release it. Other work, agent limits and shared writers can reduce concurrency."
            },
        })
    }
}

impl ChatInference {
    pub(super) fn grants(&self) -> Grants {
        match &self.managed {
            Some(routes) => Grants::Managed(routes.child_windows(self.child_context())),
            None => Grants::Endpoint(self.child_context().endpoint_grants()),
        }
    }

    /// Only the picker needs child sizes on its rows. Recompute them from
    /// the same saved prompt and ordinary grants as the agent model list.
    pub(in crate::execution::chat_models) fn set_child_windows(&self, models: &mut [ChatModel]) {
        let grants = self.managed.as_ref().map(|_| self.grants());
        for row in models {
            let Some(mut local) = row.local else {
                continue;
            };
            local.child_windows = grants.as_ref().and_then(|grants| {
                let windows = grants.windows(row);
                Some(ChildWindows {
                    minimum: windows.minimum_window_tokens?,
                    automatic: windows.default_window_tokens,
                    maximum: windows.full_window_tokens?,
                })
            });
            row.local = Some(local);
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
        policy: impl Fn() -> AgentPolicy,
    ) -> Result<Value, String> {
        serde_json::to_value(self.child_capacity_report(session, policy).await?)
            .map_err(|e| e.to_string())
    }

    pub(in crate::execution) async fn child_capacity_report(
        &self,
        session: SessionId,
        policy: impl Fn() -> AgentPolicy,
    ) -> Result<Capacity, String> {
        // The journal read can span a settings change, a pressure cap or a
        // worker replacement. Retry once if the limits used to count the
        // remaining assignments no longer describe this worker.
        let limits = |p: &AgentPolicy| {
            (
                p.max_depth,
                p.max_fan_out,
                p.root_fan_out,
                p.root_descendants,
                p.root_permissions.spawn,
            )
        };
        let mut current = policy();
        for _ in 0..2 {
            let before = limits(&current);
            let capacity = self
                .child_capacity_with_context(session, current, |id| self.context_of(id))
                .await?;
            current = policy();
            if before == limits(&current) {
                return Ok(capacity);
            }
        }
        Err("Agent limits are changing. Check capacity again when they settle.".into())
    }

    pub(in crate::execution) async fn child_capacity_with_context(
        &self,
        session: SessionId,
        policy: AgentPolicy,
        context_of: impl FnOnce(&str) -> ContextChoices,
    ) -> Result<Capacity, String> {
        let snapshot = self
            .managed
            .as_ref()
            .and_then(|routes| routes.child_load_snapshot());
        let ((parent, observed), remaining) = self
            .journal
            .call(move |store| {
                Ok((
                    store.chat_model_preferences_with_window(session)?,
                    store.agent_spawn_room(session, &policy)?,
                ))
            })
            .await
            .map_err(|e| e.to_string())?;
        let view = self.view();
        if view.models.is_empty() {
            return Err("This chat has no available models.".into());
        }
        // An unavailable parent cannot implicitly select a different model.
        // Looking up a missing default through turn selection would request
        // an inventory reload. A read-only estimate uses listed models only.
        let id = parent
            .model
            .as_deref()
            .or_else(|| self.default_model.as_deref().filter(|id| view.is_local(id)))
            .or_else(|| view.local.first().map(String::as_str))
            .unwrap_or(&view.models[0].id);
        let row = view
            .models
            .iter()
            .find(|row| row.id == id)
            .ok_or("The parent model is unavailable. Check /model before starting a child.")?;
        if let Some(why) = child_route_error(&parent, row) {
            return Err(why.into());
        }
        let (backend, snapshot) = match (&row.external, &self.managed) {
            (Some(_), _) => ("external", None),
            (None, Some(_)) => ("local", snapshot),
            (None, None) => ("endpoint", None),
        };
        let grants = self.grants();
        let windows = grants.windows(row);
        let context = snapshot.as_ref().map(|_| context_of(id));
        // Check publication after the last engine read. The ordinary child
        // windows remain useful even if their worker has since gone away.
        let child = windows
            .default_window_tokens
            .map(|tokens| (session, tokens));
        let (load, mut parallel) = snapshot
            .and_then(|snapshot| snapshot.current(id, child))
            .map_or((None, None), |(load, room)| (Some(load), room));
        let mut full_windows_at_once = None;
        let mut parallel_children = None;
        if let (Some(load), Some(context)) = (&load, context)
            && (load.pool_tokens.is_some() || load.fixed_row_window.is_some())
            && let Some(full) = windows.full_window_tokens
            && let Some(table) = grants.table(id)
        {
            let target = context.target(id, &parent, observed.as_ref());
            // A saved larger window can require a separate generation.
            // Don't silently size it as a participant in the fixed rows.
            let parent_window = if load.fixed_row_window.is_some() {
                target.unwrap_or_else(|| context.effective(None))
            } else {
                context.effective(target)
            };
            parallel_children = ParallelChildren::estimate(load, table, parent_window);
            if parallel_children.is_none() {
                parallel = None;
            }
            full_windows_at_once = match load.pool_tokens {
                Some(pool) => Some((pool / full).min(u64::from(load.chats_at_once))),
                None => parallel_children
                    .as_ref()
                    .map(|_| u64::from(load.chats_at_once)),
            };
        }
        Ok(Capacity {
            model: id.to_owned(),
            backend,
            windows,
            load,
            full_windows_at_once,
            parallel_children,
            additional_agents: AdditionalAgents {
                parallel_now: if remaining == 0 {
                    Some(0)
                } else {
                    parallel.map(|n| n.min(remaining))
                },
                including_queued: remaining,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> (ChildLoad, ContextGrantTable) {
        (
            ChildLoad {
                fixed_row_window: None,
                current_copy_window_tokens: None,
                pool_tokens: Some(726_784),
                limit_confirmed: true,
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

    #[test]
    fn checked_mac_rows_charge_each_child_one_row_at_every_window() {
        let mut load = ChildLoad {
            fixed_row_window: Some(131_072),
            current_copy_window_tokens: None,
            pool_tokens: None,
            limit_confirmed: true,
            chats_at_once: 4,
            running: 2,
            waiting: 1,
        };
        let table = ContextGrantTable::Ready {
            fallback: false,
            offered: vec![32_768, 65_536, 131_072],
            minimum: 32_768,
            default: 131_072,
            full: 131_072,
            model_limit: 1_048_576,
        };
        for slots in [4, 3, 1] {
            load.chats_at_once = slots;
            let estimate = ParallelChildren::estimate(&load, &table, 65_536).unwrap();
            let counts: Vec<_> = estimate
                .by_window
                .iter()
                .map(|row| {
                    (
                        row.child_window_tokens,
                        row.while_parent_waits,
                        row.alongside_parent,
                    )
                })
                .collect();
            let n = u64::from(slots);
            assert_eq!(
                counts,
                [(32_768, n, n - 1), (65_536, n, n - 1), (131_072, n, n - 1)]
            );
        }
        assert!(ParallelChildren::estimate(&load, &table, 1_048_576).is_none());
        let mut fallback = table.clone();
        if let ContextGrantTable::Ready { fallback, .. } = &mut fallback {
            *fallback = true;
        }
        assert!(ParallelChildren::estimate(&load, &fallback, 65_536).is_none());
        load.fixed_row_window = Some(65_536);
        assert!(ParallelChildren::estimate(&load, &table, 65_536).is_none());
        load.fixed_row_window = None;
        assert!(ParallelChildren::estimate(&load, &table, 65_536).is_none());
    }
}
