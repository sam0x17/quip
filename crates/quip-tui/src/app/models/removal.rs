//! `/model remove ID` asks the service what it would remove. Only an
//! explicit choice on that preview can send its revision back.

use crate::{
    app::{
        App,
        dialog::{Body, Frame, Selector, SelectorKey},
    },
    keymap::Action::{AppClear, TuiSelectCancel},
    network::{Action, ModelJobs},
    transcript::safe_text,
};
use crossterm::event::{KeyEvent, KeyEventKind};
use quip_types::{
    CommandId, ModelReply,
    models::{RemovalPreview, human_bytes},
};
use ratatui::text::Line;
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

#[derive(PartialEq, Eq)]
pub(in crate::app) enum RemovalHost {
    Local,
    Remote { name: String, master: [u8; 32] },
}

pub(in crate::app) enum Removal {
    Checking {
        host: RemovalHost,
        request: CommandId,
        model: String,
    },
    Confirm {
        host: RemovalHost,
        model: String,
        revision: String,
        selector: Selector,
        visible: bool,
    },
    Removing {
        request: CommandId,
        model: String,
    },
}

fn confirmation(plan: RemovalPreview, host: RemovalHost) -> Option<Removal> {
    if !plan.location.is_absolute() {
        return None;
    }
    let kept = if !plan.owned {
        "Quip will keep all files at this location.".into()
    } else if plan.kept_files.is_empty() {
        "No model files will be kept.".into()
    } else {
        format!("Files to keep: {}", plan.kept_files.join(", "))
    };
    // Quote and escape the path, including embedded line breaks and
    // terminal controls. It must be distinguishable from the rest of the plan.
    let mut description = format!(
        "{}\nLocation: {:?}\nEstimated space freed: {}\n{kept}",
        plan.model,
        plan.location,
        human_bytes(plan.removable_bytes),
    );
    if let RemovalHost::Remote { name: host, .. } = &host {
        description.insert_str(0, &format!("Remote host {host:?}\n"));
    }
    if plan.removable_bytes != 0 {
        description.push_str("\nShared disk blocks can reduce the space freed.");
    }
    // The selector bounds and sanitizes its description before wrapping.
    // Never approve a location or keep list cut short by that limit.
    if safe_text(&description) != description {
        return None;
    }
    Some(Removal::Confirm {
        host,
        model: plan.model,
        revision: plan.revision,
        selector: Selector::new(
            "Remove model?",
            vec!["No (cancel)".into(), "Yes (remove model)".into()],
        )
        .with_description(description),
        visible: false,
    })
}

impl App {
    fn removal_host(&self) -> Option<RemovalHost> {
        if !self.remote_model_host() {
            return Some(RemovalHost::Local);
        }
        let remote = self.remote_settings.as_ref()?;
        Some(RemovalHost::Remote {
            name: remote.host.clone(),
            master: (remote.connection_id)()?,
        })
    }

    pub(in crate::app) fn model_remove_command(
        &mut self,
        id: &str,
        actions: &mpsc::Sender<Action>,
    ) {
        if id.is_empty() || id.contains(char::is_whitespace) {
            self.status = "Usage: /model remove ID".into();
            return;
        }
        let Some(host) = self.removal_host() else {
            self.status =
                "Cannot identify the remote host. Reconnect before removing a model.".into();
            return;
        };
        if self.models.shown()
            || self.models.installs.pending_open.is_some()
            || self.models.requested.is_some()
        {
            self.status = "Finish the current model selection first.".into();
            return;
        }
        let request = CommandId::new();
        let model = id.to_owned();
        let preview = ModelJobs::PreviewRemoval {
            request,
            model: model.clone(),
        };
        if self.send(actions, Action::ModelJobs(preview)) {
            self.input.menu.close();
            self.status.clear();
            self.models.removal = Some(Removal::Checking {
                request,
                model,
                host,
            });
        }
    }

    pub(in crate::app) fn removal_visible(&mut self, shown: bool) {
        if let Some(Removal::Confirm { visible, .. }) = &mut self.models.removal {
            *visible = shown;
        }
    }

    pub(in crate::app) fn removal_rows(
        &mut self,
        width: u16,
        height: u16,
        first: usize,
    ) -> Option<Vec<Line<'static>>> {
        // Leave room for the dock's blank row, the footer and the inline cursor.
        let room = usize::from(height.saturating_sub(4));
        let cancel = self.keymap.text(TuiSelectCancel);
        let message = match self.models.removal.as_mut()? {
            Removal::Checking { model, .. } => format!("Checking {model}…  {cancel} to cancel"),
            Removal::Removing { model, .. } => format!("Removing {model}…"),
            Removal::Confirm { selector, .. } => {
                let mut rows = selector.render_with(width, &self.keymap);
                if rows.len() > room {
                    rows.retain(|row| row.width() != 0);
                }
                // A small dock clips from the top. Never accept a choice
                // with the model or any of the kept files out of view.
                if rows.len() <= room && rows.iter().all(|row| row.width() <= usize::from(width)) {
                    if self.search.is_none() && self.flashes.is_empty() {
                        self.view.removal_start = Some(first);
                    }
                    return Some(rows);
                }
                format!("Enlarge the terminal to review removal.  {cancel} to cancel")
            }
        };
        Some(Frame::new("Model removal", Body::Text(&message)).render_within(width, room))
    }

    pub(in crate::app) fn removal_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(screen) = &mut self.models.removal else {
            return;
        };
        if matches!(screen, Removal::Removing { .. }) {
            return;
        }
        if self.keymap.matches(AppClear, &key) || self.keymap.matches(TuiSelectCancel, &key) {
            self.models.removal = None;
            return;
        }
        let Removal::Confirm {
            selector,
            visible: true,
            ..
        } = screen
        else {
            return;
        };
        match selector.key_with(key, &self.keymap) {
            SelectorKey::Confirm if key.kind != KeyEventKind::Press => {}
            SelectorKey::Confirm if selector.selected_index() == 1 => {
                let Some(Removal::Confirm {
                    model,
                    revision,
                    host,
                    ..
                }) = self.models.removal.take()
                else {
                    return;
                };
                if self.removal_host() != Some(host) {
                    self.status = "Remote connection changed. Review the model again.".into();
                    return;
                }
                let request = CommandId::new();
                let confirm = ModelJobs::ConfirmRemoval {
                    request,
                    model: model.clone(),
                    revision,
                };
                if self.send(actions, Action::ModelJobs(confirm)) {
                    self.models.removal = Some(Removal::Removing { request, model });
                }
            }
            SelectorKey::Confirm | SelectorKey::Cancel => self.models.removal = None,
            SelectorKey::ToggleTools => self.toggle_tool_output(),
            SelectorKey::Moved | SelectorKey::Ignored => {}
        }
    }

    pub(in crate::app) fn model_removal_update(
        &mut self,
        request: CommandId,
        result: Result<Box<ModelReply>, String>,
    ) {
        // A dismissed preview can still answer, even after the same ID
        // has been requested again.
        let Some(
            Removal::Checking {
                request: pending, ..
            }
            | Removal::Removing {
                request: pending, ..
            },
        ) = &self.models.removal
        else {
            return;
        };
        if request != *pending {
            return;
        }
        self.status.clear();
        let message = match (self.models.removal.take(), result.map(|reply| *reply)) {
            (Some(Removal::Checking { model, host, .. }), Ok(ModelReply::RemovalPreview(plan)))
                if plan.model == model
                    && !plan.revision.trim().is_empty()
                    && (plan.owned || plan.removable_bytes == 0) =>
            {
                if self.removal_host().as_ref() != Some(&host) {
                    self.status = "Remote connection changed. Review the model again.".into();
                    return;
                }
                if let Some(confirm) = confirmation(*plan, host) {
                    self.models.removal = Some(confirm);
                    return;
                }
                "Cannot display the complete removal location and plan. Check quip model list before trying again.".into()
            }
            (
                Some(Removal::Removing { model, .. }),
                Ok(ModelReply::Removed {
                    model: removed,
                    message,
                    ..
                }),
            ) if removed == model => {
                self.models.catalog = Default::default();
                if let Some(session) = &self.session {
                    self.models
                        .installs
                        .queue(Action::ReadChatModels(session.id));
                }
                message
            }
            (_, Err(reason)) => reason,
            _ => {
                "Unexpected model removal reply. Check quip model list before trying again.".into()
            }
        };
        self.notice(safe_text(&message));
        self.scroll.scroll_to_end();
    }
}
