use super::{Result, check_cancelled};
use crate::asset_download;
use quip_models::download::{Artifact, ArtifactManifest, DownloadCancellation};
use quip_runtime::service::{CommandRunner, ManagerCommand, SystemCommandRunner};
use quip_tools::browser::LightpandaSession;
use std::{
    fs::{File, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

const VERSION: &str = "1.0.7";
// Published, digest-pinned GitHub assets for the supported hosts.
#[cfg(not(target_os = "linux"))]
const ASSET: (&str, u64, &str) = (
    "https://github.com/lightpanda-io/browser/releases/download/1.0.7/lightpanda-aarch64-macos",
    91_824_616,
    "5dd68481f143d373bde21e1d7c567b39e36d962ed8acddf95f6992cfceafbbbc",
);
#[cfg(target_os = "linux")]
const ASSET: (&str, u64, &str) = (
    "https://github.com/lightpanda-io/browser/releases/download/1.0.7/lightpanda-x86_64-linux",
    77_473_096,
    "955491863b0eec8c92a2093697205d331a8944174965ba3f772c67492e3a4d16",
);

pub(super) async fn prepare(state: &Path, token: &DownloadCancellation) -> Result<PathBuf> {
    let (url, size, sha256) = ASSET;
    let directory =
        asset_download::prepare_destination(&state.join(format!("lightpanda-{VERSION}-{sha256}")))?;
    let manifest = ArtifactManifest::new(
        VERSION,
        vec![Artifact::new("lightpanda", url, size, sha256)?],
    )?;
    asset_download::run_cancellable(&manifest, &directory, "Lightpanda", token).await?;
    let executable = directory.join("lightpanda");
    let file = File::open(&executable)?;
    file.set_permissions(Permissions::from_mode(0o700))?;
    file.sync_all()?;
    let version = SystemCommandRunner
        .run(ManagerCommand {
            program: executable.clone(),
            arguments: vec!["version".into()],
            environment: vec![
                ("HOME".into(), directory.as_os_str().to_owned()),
                ("LIGHTPANDA_DISABLE_TELEMETRY".into(), "true".into()),
            ],
            working_directory: directory,
            timeout: Duration::from_secs(10),
            max_output_bytes: 4096,
        })
        .await?;
    check_cancelled(token)?;
    if version.code != Some(0)
        || ![version.stdout, version.stderr].into_iter().any(|bytes| {
            String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .any(|word| word.trim_start_matches('v') == VERSION)
        })
    {
        return Err("the pinned Lightpanda executable did not report its expected version".into());
    }
    Ok(executable)
}

pub(super) async fn smoke(executable: &Path, token: &DownloadCancellation) -> Result<()> {
    let mut browser = LightpandaSession::new(executable)?;
    let result = browser.definitions(token).await.map(|_| ());
    browser.close();
    check_cancelled(token)?;
    Ok(result?)
}
