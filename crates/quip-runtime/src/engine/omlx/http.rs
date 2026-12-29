use super::{OmlxError, OmlxStatus, Release};
use reqwest::{Client, StatusCode, header::HeaderValue};
use serde::{Deserialize, de::DeserializeOwned};
use std::{net::SocketAddrV4, time::Duration};

#[cfg(target_os = "macos")]
use crate::service::ManagerCommand;
use crate::service::{CommandRunner, SystemCommandRunner};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
/// How long an explicit unload may take: oMLX frees the model's memory
/// before it answers.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STATUS_BYTES: usize = 64 * 1024;

/// What oMLX answered an unload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnloadAnswer {
    /// The model's memory is free.
    Freed,
    /// oMLX frees the model once it has finished loading it or ending its
    /// requests, so the unload is asked again; the text says which.
    Pending(&'static str),
}

#[derive(Clone)]
pub(crate) struct Control {
    client: Client,
    address: SocketAddrV4,
    authorization: Option<HeaderValue>,
    release: Release,
}

impl Control {
    pub(super) fn new(address: SocketAddrV4, api_key: &str) -> Result<Self, OmlxError> {
        Self::for_release(address, Some(api_key), Release::Current)
    }

    /// The original listener inspected during migration runs the previous pin.
    pub(crate) fn with_optional_auth(
        address: SocketAddrV4,
        api_key: Option<&str>,
    ) -> Result<Self, OmlxError> {
        Self::for_release(address, api_key, Release::Previous)
    }

    pub(super) fn for_release(
        address: SocketAddrV4,
        api_key: Option<&str>,
        release: Release,
    ) -> Result<Self, OmlxError> {
        let authorization = api_key
            .map(|key| -> Result<_, OmlxError> {
                let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|_| OmlxError::Invalid("invalid oMLX control credential"))?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        let client = Client::builder()
            .connect_timeout(CONTROL_TIMEOUT)
            .timeout(CONTROL_TIMEOUT)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| OmlxError::Invalid("could not initialize oMLX status transport"))?;
        Ok(Self {
            client,
            address,
            authorization,
            release,
        })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &'static str,
        authenticated: bool,
    ) -> Result<T, OmlxError> {
        let request = self.client.get(format!("http://{}{path}", self.address));
        let request = if authenticated && let Some(authorization) = &self.authorization {
            request.header(reqwest::header::AUTHORIZATION, authorization.clone())
        } else {
            request
        };
        let mut response = request.send().await.map_err(|_| OmlxError::Unreachable)?;
        match (path, response.status()) {
            ("/health", StatusCode::SERVICE_UNAVAILABLE) => return Err(OmlxError::Starting),
            (_, StatusCode::OK) => {}
            _ => return Err(OmlxError::InvalidStatus),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| OmlxError::Unreachable)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_STATUS_BYTES {
                return Err(OmlxError::InvalidStatus);
            }
            bytes.extend_from_slice(&chunk);
        }
        // Serde errors may quote malformed peer data. Control responses never
        // get copied into operator diagnostics.
        serde_json::from_slice(&bytes).map_err(|_| OmlxError::InvalidStatus)
    }

    async fn verify_health(&self, pid: u32) -> Result<Health, OmlxError> {
        let health: Health = self.get("/health", false).await?;
        if health.pid != pid {
            return Err(OmlxError::ForeignListener);
        }
        if health.status != "healthy" {
            return Err(OmlxError::InvalidStatus);
        }
        Ok(health)
    }

    /// The memory guard's current dynamic ceiling in bytes, which `/health`
    /// reports as `engine_pool.final_ceiling` when the guard is on. It moves
    /// with what the rest of the Mac uses.
    pub(super) async fn guard_ceiling(&self, pid: u32) -> Result<Option<u64>, OmlxError> {
        let health = self.verify_health(pid).await?;
        Ok(health.engine_pool.as_ref().and_then(final_ceiling))
    }

    pub(super) async fn inspect(&self, pid: u32) -> Result<OmlxStatus, OmlxError> {
        self.inspect_using(pid, &SystemCommandRunner).await
    }

    pub(crate) async fn inspect_using(
        &self,
        pid: u32,
        runner: &dyn CommandRunner,
    ) -> Result<OmlxStatus, OmlxError> {
        self.inspect_with_guards(pid, runner)
            .await
            .map(|(status, _)| status)
    }

    /// Retain both samples around the authenticated request. Ordinary
    /// status callers tolerate missing ceilings. A row check needs both.
    pub(super) async fn inspect_with_guards(
        &self,
        pid: u32,
        runner: &dyn CommandRunner,
    ) -> Result<(OmlxStatus, [Option<u64>; 2]), OmlxError> {
        self.verify_listener(pid, runner).await?;
        let before = self.guard_ceiling(pid).await?;
        let status: BackendStatus = self.get("/api/status", true).await?;
        if status.version != self.release.version() {
            return Err(OmlxError::VersionMismatch);
        }
        if status.status != "ok"
            || status.models_loaded > status.models_discovered
            || status.models_loading > status.models_discovered
        {
            return Err(OmlxError::InvalidStatus);
        }
        let after = self.guard_ceiling(pid).await?;
        Ok((
            OmlxStatus {
                pid,
                discovered_models: status.models_discovered,
                loaded_models: status.models_loaded,
                loading_models: status.models_loading,
                active_requests: status.active_requests,
                queued_requests: status.waiting_requests,
                accounted_model_bytes: status.model_memory_used,
            },
            [before, after],
        ))
    }

    /// Ask oMLX to unload the model it discovered in the instance directory
    /// `directory`, which its admin routes name models by, and wait for the
    /// answer. A model oMLX unloaded (200), has not loaded (400) or does not
    /// list (404) is freed, as is every model of a server that no longer
    /// listens. One whose requests oMLX is still aborting (202) unloads
    /// once they end, and one still loading (409) cannot unload yet, so
    /// both are pending, as is an unload oMLX did not answer.
    pub(super) async fn unload(&self, directory: &str) -> Result<UnloadAnswer, OmlxError> {
        if directory.is_empty()
            || !directory
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(OmlxError::Invalid("invalid oMLX model directory name"));
        }
        let request = self
            .client
            .post(format!(
                "http://{}/admin/api/models/{directory}/unload",
                self.address
            ))
            .timeout(UNLOAD_TIMEOUT);
        let request = match &self.authorization {
            Some(authorization) => {
                request.header(reqwest::header::AUTHORIZATION, authorization.clone())
            }
            None => request,
        };
        let response = match request.send().await {
            Ok(response) => response,
            // Nothing listens on the server's port: it has exited, and the
            // memory of its models with it.
            Err(error) if error.is_connect() && !error.is_timeout() => {
                return Ok(UnloadAnswer::Freed);
            }
            Err(_) => return Ok(UnloadAnswer::Pending("oMLX did not answer the unload")),
        };
        match response.status() {
            StatusCode::OK | StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND => {
                Ok(UnloadAnswer::Freed)
            }
            StatusCode::ACCEPTED => Ok(UnloadAnswer::Pending(
                "oMLX is still ending the model's requests",
            )),
            StatusCode::CONFLICT => Ok(UnloadAnswer::Pending("oMLX is still loading the model")),
            status => Err(OmlxError::UnloadRefused(status.as_u16())),
        }
    }

    /// The fixed-row probe raises a server-wide limit for one model.
    /// Require exactly its alias, even if the discovery count looks right.
    pub(super) async fn check_only_alias(&self, alias: &str) -> Result<(), OmlxError> {
        let models: Models = self.get("/v1/models", true).await?;
        if !matches!(&models.data[..], [model] if model.id == alias) {
            return Err(OmlxError::MissingAliases);
        }
        Ok(())
    }

    pub(super) async fn check_aliases(&self, aliases: &[String]) -> Result<(), OmlxError> {
        let models: Models = self.get("/v1/models", true).await?;
        if !aliases
            .iter()
            .all(|alias| models.data.iter().any(|model| &model.id == alias))
        {
            return Err(OmlxError::MissingAliases);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    async fn verify_listener(&self, pid: u32, runner: &dyn CommandRunner) -> Result<(), OmlxError> {
        // Cross-check the local socket table before sending our private key.
        // /health alone only tells us what PID a listener claims to have.
        let pid = pid.to_string();
        let selected_address = format!("-i4TCP@{}", self.address);
        let arguments = [
            "-nP",
            "-w",
            "-a",
            "-p",
            &pid,
            &selected_address,
            "-sTCP:LISTEN",
            "-Fpn",
        ];
        let result = runner
            .run(ManagerCommand {
                program: "/usr/sbin/lsof".into(),
                arguments: arguments.into_iter().map(Into::into).collect(),
                environment: Vec::new(),
                working_directory: "/".into(),
                timeout: CONTROL_TIMEOUT,
                max_output_bytes: 4096,
            })
            .await
            .map_err(|_| OmlxError::ListenerUnverified)?;
        if result.code == Some(1) && result.stdout.is_empty() {
            return Err(OmlxError::Starting);
        }
        let process = format!("p{pid}");
        let address = format!("n{}", self.address);
        let mut fields = result.stdout.split(|byte| *byte == b'\n');
        if result.code == Some(0)
            && fields.next() == Some(process.as_bytes())
            && fields.any(|field| field == address.as_bytes())
        {
            Ok(())
        } else {
            Err(OmlxError::ListenerUnverified)
        }
    }

    #[cfg(not(target_os = "macos"))]
    async fn verify_listener(
        &self,
        _pid: u32,
        _runner: &dyn CommandRunner,
    ) -> Result<(), OmlxError> {
        // Real oMLX startup rejects these hosts before constructing Control.
        // The portable lifecycle fixtures use their own child HTTP server.
        Ok(())
    }
}

#[derive(Deserialize)]
struct Health {
    pid: u32,
    status: String,
    /// The rows probe requires the guard ceiling. Keep parsing lenient
    /// so a missing or changed field leaves ordinary status checks usable.
    #[serde(default)]
    engine_pool: Option<serde_json::Value>,
}

/// `final_ceiling` from `/health`'s `engine_pool`, when it is a finite,
/// non-negative number of bytes.
fn final_ceiling(engine_pool: &serde_json::Value) -> Option<u64> {
    let bytes = engine_pool.get("final_ceiling")?.as_f64()?;
    (bytes.is_finite() && bytes >= 0.0).then_some(bytes as u64)
}

#[derive(Deserialize)]
struct BackendStatus {
    status: String,
    version: String,
    models_discovered: u32,
    models_loaded: u32,
    models_loading: u32,
    active_requests: u64,
    waiting_requests: u64,
    model_memory_used: u64,
}

#[derive(Deserialize)]
struct Models {
    data: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn unloading_after_the_listener_has_closed_reports_freed() {
        // A closed Unix listener leaves its address in our private
        // directory. No competing process can take an ephemeral port,
        // and the outcome does not depend on TCP reset rate limits.
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("stopped.sock");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let control = Control {
            client: Client::builder()
                .no_proxy()
                .unix_socket(socket)
                .build()
                .unwrap(),
            address: SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1),
            authorization: None,
            release: Release::Current,
        };
        assert_eq!(
            control
                .unload("qwen4-abliterated-instance-1")
                .await
                .unwrap(),
            UnloadAnswer::Freed
        );
    }

    /// `/health` stays readable whatever shape `engine_pool` takes, and only
    /// a number of bytes is a guard ceiling.
    #[test]
    fn health_reads_the_guard_ceiling_leniently() {
        let ceiling = |engine_pool: serde_json::Value| {
            let health: Health = serde_json::from_value(
                json!({"pid": 42, "status": "healthy", "engine_pool": engine_pool}),
            )
            .unwrap();
            assert_eq!((health.pid, health.status.as_str()), (42, "healthy"));
            health.engine_pool.as_ref().and_then(final_ceiling)
        };
        // oMLX 0.8.5 sends an integer.
        assert_eq!(
            ceiling(json!({"final_ceiling": 86_940_000_000_u64})),
            Some(86_940_000_000)
        );
        assert_eq!(
            ceiling(json!({"final_ceiling": 1.5e9})),
            Some(1_500_000_000)
        );
        for other in [
            json!({"final_ceiling": "80GB"}),
            json!({"final_ceiling": {"bytes": 1}}),
            json!({"final_ceiling": -1}),
            json!({"final_ceiling": null}),
            json!({}),
            json!("pool"),
            json!(null),
        ] {
            assert_eq!(ceiling(other.clone()), None, "{other}");
        }
        let health: Health =
            serde_json::from_value(json!({"pid": 42, "status": "healthy"})).unwrap();
        assert!(health.engine_pool.is_none());
    }
}
