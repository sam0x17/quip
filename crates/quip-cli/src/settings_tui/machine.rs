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
    /// `desired` once the files of `model` are verified, or staged where the
    /// platform downloads them, and the daemon `status` names can run it.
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
        current: &'a SettingsSnapshot,
        desired: Settings,
        model: &'a str,
        status: &'a LifecycleStatus,
        control: &'a SaveControl,
    ) -> MachineFuture<'a, Result<Settings, Unapplied>> {
        Box::pin(async move {
            // Only Apple Silicon downloads a model here, which needs both.
            let _ = (current, control);
            let paths = &session.paths;
            let directory = desired
                .model_storage
                .destination(&paths.config, model)
                .map_err(|error| error.to_string())?;
            crate::model_cli::check_model_destination(&desired, &paths.config, model, &directory)
                .map_err(|error| error.to_string())?;
            let verification = crate::model_cli::platform_weights::verified_model_path(
                &paths.config,
                model,
                &directory,
            );
            let desired = match verification {
                Ok(_) => desired,
                Err(error) => {
                    let verify_message = format!(
                        "Model files need verification. Run `quip model download {model}` and retry. {error}"
                    );
                    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                    return Err(verify_message.into());

                    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                    {
                        if current.settings.execution.managed_model() == Some(model) {
                            return Err(verify_message.into());
                        }
                        let progress = control.clone();
                        let staged = crate::model_cli::stage_settings_model(
                            &paths.config,
                            &desired,
                            model,
                            control.cancellation(),
                            move |stage| match stage {
                                crate::model_cli::Stage::Progress(phase, sample) => {
                                    let (percent, detail) =
                                        crate::asset_download::progress_summary(sample);
                                    progress.transfer(phase, percent, detail);
                                }
                                crate::model_cli::Stage::Notice(text) => progress.notice(&text),
                                crate::model_cli::Stage::Detail(text) => progress.detail(text),
                            },
                        )
                        .await?;
                        // A concurrent edit or daemon replacement invalidates the reviewed operation.
                        session.persist(None).await?;
                        if super::connect(paths).await?.1.identity != status.identity {
                            return Err(
                                "The daemon changed during the download. Retry Save and apply changes."
                                    .into(),
                            );
                        }
                        let model = model.to_owned();
                        let mut staged_settings = desired;
                        if directory.canonicalize().ok().as_ref() != Some(&staged) {
                            staged_settings
                                .model_storage
                                .locations
                                .insert(model, staged);
                        }
                        staged_settings
                    }
                }
            };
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
