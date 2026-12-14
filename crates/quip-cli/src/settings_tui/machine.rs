//! What a managed save uses besides the settings file: the model files the
//! new settings need and the owned service that applies them. Tests replace
//! it, since neither can run without real weights and a service manager.

use super::{EditSession, Unapplied};
use quip_runtime::{
    CredentialMode, Settings, SettingsSnapshot, SettingsStamp,
    service::{ServiceResult, ServiceStatus},
};
use quip_tui::settings::SaveControl;
use quip_types::{DaemonIdentity, LifecycleStatus};
use std::{future::Future, pin::Pin};

pub(super) type MachineFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(super) trait Machine: Send + Sync {
    /// Check the configured copy under the model lock before changing
    /// either a live default or a default that needs an engine restart.
    fn check_model(
        &self,
        config: &std::path::Path,
        desired: &Settings,
        model: &str,
    ) -> Result<(), String> {
        let directory = desired
            .model_storage
            .destination(config, model)
            .map_err(|error| error.to_string())?;
        crate::model_cli::check_model_destination(desired, config, model, &directory)
            .map_err(|error| error.to_string())?;
        // Recheck on Save even if the model was installed when the
        // picker opened. Only /model can request a download.
        crate::model_cli::platform_weights::ready_model_path(config, model, &directory).map_err(
            |error| {
                format!(
                    "Model files need verification. Install {model} from /model and retry. {error}"
                )
            },
        )?;
        Ok(())
    }

    /// `desired` once the files of `model` are verified and the daemon
    /// `status` names can run it.
    /// `current` is the saved revision the save started from.
    fn ready<'a>(
        &'a self,
        session: &'a EditSession,
        current: &'a SettingsSnapshot,
        desired: Settings,
        model: &'a str,
        status: &'a LifecycleStatus,
        control: &'a SaveControl,
    ) -> MachineFuture<'a, Result<Settings, Unapplied>>;

    /// Has the owned service replace the saved revision `expected` with
    /// `desired` and restart `daemon` on it. `Err` when the service cannot be
    /// reached; the inner result is the activation's.
    fn activate<'a>(
        &'a self,
        session: &'a EditSession,
        expected: &'a SettingsStamp,
        desired: Settings,
        daemon: &'a DaemonIdentity,
    ) -> MachineFuture<'a, Result<ServiceResult<ServiceStatus>, String>>;
}

/// This machine's model files and service.
pub(super) struct System;

impl Machine for System {
    fn ready<'a>(
        &'a self,
        session: &'a EditSession,
        _current: &'a SettingsSnapshot,
        desired: Settings,
        model: &'a str,
        status: &'a LifecycleStatus,
        _control: &'a SaveControl,
    ) -> MachineFuture<'a, Result<Settings, Unapplied>> {
        Box::pin(async move {
            let paths = &session.paths;
            self.check_model(&paths.config, &desired, model)?;
            let mode = if status.identity.service_id.is_some() {
                CredentialMode::Service
            } else {
                CredentialMode::Foreground
            };
            crate::daemon_cli::prepare_execution(
                paths,
                &desired,
                status.identity.executable.clone(),
                mode,
            )
            .map_err(|error| error.to_string())?;
            Ok(desired)
        })
    }

    fn activate<'a>(
        &'a self,
        session: &'a EditSession,
        expected: &'a SettingsStamp,
        desired: Settings,
        daemon: &'a DaemonIdentity,
    ) -> MachineFuture<'a, Result<ServiceResult<ServiceStatus>, String>> {
        Box::pin(async move {
            let manager = session.service(daemon.executable.clone())?;
            Ok(manager.activate_settings(expected, desired, daemon).await)
        })
    }
}
