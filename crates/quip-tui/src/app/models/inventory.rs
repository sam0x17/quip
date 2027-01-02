//! The service owns the inventory, including across an SSH tunnel. Use
//! a separate connection so an unresponsive volume cannot delay input.
use super::{App, Checking, Mode, safe_text};
use crate::settings::{CatalogModelState, ModelCatalog, ModelSwitch, Source};
use quip_runtime::{Client, RuntimeError, RuntimePaths, refused_as_older, refused_unread};
use quip_types::{ClientAction, ModelCommand, ModelReply, ServerResult};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

type Answer = Option<ModelCatalog>;

pub(super) fn start(
    paths: RuntimePaths,
    source: Option<Arc<dyn Source>>,
) -> Option<oneshot::Receiver<Answer>> {
    let (mut sender, receiver) = oneshot::channel();
    // Connected chats must never consult their terminal's settings source.
    let local = source.filter(|_| !paths.is_remote());
    let commands = local.as_ref().and_then(|s| s.catalog_commands());
    if !paths.is_remote() && commands.is_none() {
        let local = local?;
        on_thread(sender, move || local.model_catalog(&paths)).ok()?;
    } else {
        tokio::runtime::Handle::try_current().ok()?.spawn(async move {
            let reply = tokio::select! {
                _ = sender.closed() => return,
                answer = tokio::time::timeout(Duration::from_secs(4), request(&paths)) => answer,
            };
            match reply {
                Ok(Ok(ServerResult::Models(reply))) => {
                    let ModelReply::Inventory(value) = *reply else {return};
                    let Some(mut catalog) = value.map(|v| *v) else {
                        let _ = sender.send(None);
                        return;
                    };
                    if !prepare(&mut catalog, paths.is_remote()) {return}
                    if let Some(commands) = commands {
                        // Building local hints can inspect config paths.
                        let _ = on_thread(sender, move || {
                            commands(&paths, &mut catalog);
                            Some(catalog)
                        });
                    } else {
                        let _ = sender.send(Some(catalog));
                    }
                }
                Ok(Err(RuntimeError::Remote(error)))
                    if refused_unread(&error) && !refused_as_older(&error) => {
                    if let Some(local) = local {
                        let _ = on_thread(sender, move || local.model_catalog(&paths));
                    }
                }
                _ => {}
            }
        });
    }
    Some(receiver)
}

async fn request(paths: &RuntimePaths) -> Result<ServerResult, RuntimeError> {
    Client::connect(paths)
        .await?
        .request(ClientAction::Models(Box::new(ModelCommand::Inventory)))
        .await
}

/// An unresponsive local mount must not hold the terminal or its runtime
/// open on exit. The picker keeps only one outstanding read.
fn on_thread(
    sender: oneshot::Sender<Answer>,
    read: impl FnOnce() -> Answer + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("quip-model-catalog".into())
        .spawn(move || {
            let _ = sender.send(read());
        })?;
    Ok(())
}

fn prepare(catalog: &mut ModelCatalog, remote: bool) -> bool {
    let ModelCatalog::Managed(curated) = catalog else {
        return true;
    };
    let mut ids = std::collections::HashSet::new();
    if let ModelSwitch::UnreadableSettings { reason, .. } = &mut curated.switch {
        *reason = safe_text(reason);
    }
    for row in &mut curated.models {
        if row.id.is_empty()
            || !row
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || !ids.insert(&row.id)
        {
            return false;
        }
        row.name = safe_text(&row.name);
        row.size = safe_text(&row.size);
        if let CatalogModelState::Partial(text) | CatalogModelState::Unknown(text) = &mut row.state
        {
            *text = safe_text(text);
        }
        if remote {
            // Keep size and license information for the host's install
            // confirmation. Never use a remote path or terminal command.
            row.install.destination = None;
            row.download.clear();
            row.setup.clear();
        }
    }
    true
}

impl App {
    pub(in crate::app) fn catalog_connection_changed(&mut self) {
        if !self.remote_model_host() {
            return;
        }
        // Dropping the receiver fences replies from the old tunnel.
        self.models.catalog = Default::default();
        if let (Some(modal), Some(state)) = (&mut self.models.modal, &self.models.state)
            && matches!(modal.mode, Mode::Panel(_))
        {
            modal.set_catalog(state, None);
            if self.connection.is_none() {
                modal.checking = Checking::Running;
                self.read_model_catalog();
            }
        } else if self.connection.is_none()
            && (self.models.installs.installed_result().is_some()
                || self.models.installs.pending_open.is_some())
        {
            // A direct /model install can be waiting for the inventory
            // without a picker beneath it.
            self.read_model_catalog();
        }
    }
}

#[cfg(test)]
mod tests;
