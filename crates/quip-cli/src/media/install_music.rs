//! Dedicated local ACE Music installation. The upstream native release embeds
//! its Python package and lockfile and selects the Flash weights for the GPU.

use super::progress;
use crate::asset_download::prepare_destination;
use quip_models::download::{Artifact, ArtifactManifest, DownloadCancellation, Downloader};
use std::{
    error::Error,
    fs::{self, Permissions},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

struct Release {
    url: &'static str,
    bytes: u64,
    sha256: &'static str,
    member: &'static str,
}

// Size and SHA-256 from the publishers' GitHub release assets. Keep the ACE
// version in step with the session API checks in ace.rs.
fn releases(os: &str, arch: &str) -> Result<(Release, Release)> {
    match (os, arch) {
        ("macos", "aarch64") => Ok((
            Release {
                url: "https://github.com/astral-sh/uv/releases/download/0.13.12/uv-aarch64-apple-darwin.tar.gz",
                bytes: 14_648_604,
                sha256: "d905e1a64548255c3ed1235fc933e5f7d0d5b7351d2b458c715d47577fe1412c",
                member: "uv-aarch64-apple-darwin/uv",
            },
            Release {
                url: "https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/download/v0.4.2/acemusic-darwin-arm64.tar.gz",
                bytes: 7_976_418,
                sha256: "5e5a631e2be748376291ab0144243c367f30a9f0b3938ae7dadd655212bf4326",
                member: "acemusic",
            },
        )),
        ("linux", "x86_64") => Ok((
            Release {
                url: "https://github.com/astral-sh/uv/releases/download/0.13.12/uv-x86_64-unknown-linux-gnu.tar.gz",
                bytes: 17_324_785,
                sha256: "0bc2e0afabc7791518b20545e54bc5dec8c401b4063ce4b5060133a73210f8ee",
                member: "uv-x86_64-unknown-linux-gnu/uv",
            },
            Release {
                url: "https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/download/v0.4.2/acemusic-linux-x86_64.tar.gz",
                bytes: 8_358_660,
                sha256: "693080eb5c2e947adb95fadb6c5f2d45cfac8512bde8d35166ce69e6832c2da3",
                member: "acemusic",
            },
        )),
        _ => Err("Automatic media setup supports Apple silicon and x86-64 Linux.".into()),
    }
}

pub(super) fn private(root: &Path, program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

// Setup runs under the daemon. Keep uv, Python and their helpers together
// so cancellation stops the whole installation. The serving processes
// instead inherit the group supervised by the MCP connection.
pub(super) struct SetupChild(Child);

impl SetupChild {
    pub(super) fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        cmd.process_group(0).kill_on_drop(true).spawn().map(Self)
    }

    pub(super) async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.wait().await
    }
}

impl Drop for SetupChild {
    fn drop(&mut self) {
        use rustix::process::{Pid, Signal, kill_process_group};
        // Tokio returns no ID for a reaped child. Never retain a PID across wait.
        if let Some(pid) = self.0.id().and_then(|id| Pid::from_raw(id as i32)) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// Both generators download directly from the published artifact URLs.
pub(super) async fn fetch(
    manifest: &ArtifactManifest,
    root: &Path,
    token: &DownloadCancellation,
    stage: &'static str,
    cached: u64,
) -> Result<()> {
    let total = cached + manifest.total_bytes();
    let mut last = Instant::now();
    progress(stage, cached, Some(total));
    Downloader::new(Default::default())?
        .download(manifest, root, token, |p| {
            if last.elapsed() >= Duration::from_secs(1) {
                progress(stage, cached + p.available_bytes, Some(total));
                last = Instant::now();
            }
        })
        .await?;
    progress(stage, total, Some(total));
    Ok(())
}

impl Release {
    async fn install(&self, root: &Path, name: &str, stage: &'static str) -> Result<()> {
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let archive = Artifact::new("release.tar.gz", self.url, self.bytes, self.sha256)?;
        let manifest = ArtifactManifest::new(self.sha256, vec![archive])?;
        fetch(
            &manifest,
            dir.path(),
            &DownloadCancellation::new(),
            stage,
            0,
        )
        .await?;

        // Extract only one named member from the verified archive to an
        // already-open file. Archive paths never choose a destination.
        let file = NamedTempFile::new_in(root)?;
        let status = SetupChild::spawn(
            private(root, Path::new("/usr/bin/tar"))
                .arg("-xzOf")
                .arg(dir.path().join("release.tar.gz"))
                .arg(self.member)
                .stdout(file.as_file().try_clone()?),
        )?
        .wait()
        .await?;
        if !status.success() || file.as_file().metadata()?.len() == 0 {
            return Err("Could not extract the verified media executable.".into());
        }
        file.as_file()
            .set_permissions(Permissions::from_mode(0o700))?;
        file.persist_noclobber(root.join(name))?;
        Ok(())
    }
}

/// Both generators keep their own uv. Passing ACEMUSIC_UV explicitly also
/// prevents ACE's fallback installation through a downloaded shell script.
pub(super) async fn uv(root: &Path) -> Result<()> {
    if !root.is_absolute() {
        return Err("Media setup requires an absolute directory.".into());
    }
    let (uv, _) = releases(std::env::consts::OS, std::env::consts::ARCH)?;
    uv.install(&prepare_destination(root)?, "uv", "Downloading uv")
        .await
}

fn ace(root: &Path) -> Command {
    let mut cmd = private(root, &root.join("acemusic"));
    cmd.env("ACEMUSIC_UV", root.join("uv"))
        .env("ACEMUSIC_RUNTIME_DIR", root.join("runtime"))
        .env("UV_CACHE_DIR", root.join("cache"))
        .env("UV_NO_CONFIG", "1")
        .env("HF_HUB_DISABLE_TELEMETRY", "1")
        .env("VLLM_NO_USAGE_STATS", "1");
    cmd
}

fn download(root: &Path) -> Command {
    let mut cmd = ace(root);
    cmd.args([
        "download",
        "--model",
        "flash",
        "--source",
        "huggingface",
        "--models",
    ])
    .arg(root.join("models"));
    cmd
}

// The fresh directory holds ACE's growing partial files and then the same
// files renamed into place. Count both without reading any model content.
fn downloaded(dir: &Path, depth: usize) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries.flatten().fold(0_u64, |total, entry| {
        let bytes = match entry.file_type() {
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |m| m.len()),
            Ok(kind) if kind.is_dir() && depth > 0 => downloaded(&entry.path(), depth - 1),
            _ => 0,
        };
        total.saturating_add(bytes)
    })
}

async fn model_bytes(root: &Path) -> Result<u64> {
    const LIMIT: u64 = 128 * 1024;
    let mut child = SetupChild::spawn(
        download(root)
            .args(["--dry-run", "--json"])
            .stdout(Stdio::piped()),
    )?;
    let mut bytes = Vec::new();
    child
        .0
        .stdout
        .take()
        .expect("piped model plan")
        .take(LIMIT)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 == LIMIT || !child.wait().await?.success() {
        return Err("ACE Music could not check the Flash weights on Hugging Face.".into());
    }
    let plan: serde_json::Value = serde_json::from_slice(&bytes)?;
    plan["bytes"]
        .as_u64()
        .filter(|size| *size > 0)
        .ok_or_else(|| "ACE Music found no Flash weights for this host.".into())
}

pub(super) async fn install(root: &Path) -> Result<()> {
    uv(root).await?;
    let (_, cli) = releases(std::env::consts::OS, std::env::consts::ARCH)?;
    cli.install(root, "acemusic", "Downloading ACE Music")
        .await?;
    progress("Preparing the ACE Music Python environment", 0, None);
    let status = SetupChild::spawn(ace(root).args(["setup", "--model", "flash", "--quiet"]))?
        .wait()
        .await?;
    if !status.success() {
        return Err("ACE Music could not prepare its private Python environment.".into());
    }

    let models = root.join("models");
    fs::DirBuilder::new().mode(0o700).create(&models)?;
    progress("Checking ACE Music weights", 0, None);
    let total = model_bytes(root).await?;
    const STAGE: &str = "Downloading ACE Music weights";
    progress(STAGE, 0, Some(total));
    let mut child = SetupChild::spawn(download(root).arg("--quiet"))?;
    loop {
        tokio::select! {
            status = child.wait() => {
                if !status?.success() {
                    return Err("ACE Music could not download and verify the Flash weights.".into());
                }
                progress(STAGE, total, Some(total));
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                progress(STAGE, downloaded(&models, 3).min(total), Some(total));
            }
        }
    }
}

/// ACE's foreground server binds to loopback and fails on an occupied
/// explicit port. Only the session API receives captions and lyrics.
pub(super) fn command(root: &Path, port: u16) -> Command {
    let mut cmd = ace(root);
    cmd.env("HF_HUB_OFFLINE", "1")
        .env("UV_OFFLINE", "1")
        .args(["serve", "--model", "flash", "--port"])
        .arg(port.to_string())
        .arg("--models")
        .arg(root.join("models"))
        .arg("--out")
        .arg(root.join("songs"));
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_uses_private_paths_and_an_explicit_port() {
        let root = Path::new("/private/music data");
        assert_eq!(
            download(root).as_std().get_args().collect::<Vec<_>>(),
            [
                "download",
                "--model",
                "flash",
                "--source",
                "huggingface",
                "--models",
                "/private/music data/models",
            ]
        );
        let cmd = command(root, 23765);
        let plan = cmd.as_std();
        assert_eq!(plan.get_program(), root.join("acemusic").as_os_str());
        assert_eq!(plan.get_current_dir(), Some(root));
        assert_eq!(
            plan.get_args().collect::<Vec<_>>(),
            [
                "serve",
                "--model",
                "flash",
                "--port",
                "23765",
                "--models",
                "/private/music data/models",
                "--out",
                "/private/music data/songs",
            ]
        );
        let env = plan.get_envs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(env[std::ffi::OsStr::new("HOME")], Some(root.as_os_str()));
        assert_eq!(
            env[std::ffi::OsStr::new("ACEMUSIC_UV")],
            Some(root.join("uv").as_os_str())
        );
    }

    #[test]
    fn weight_progress_counts_staged_files_once_and_skips_links() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("lm/loop");
        fs::create_dir_all(&folder).unwrap();
        fs::write(root.path().join("lm/config.json"), "{}").unwrap();
        let partial = folder.join("weights.safetensors.part");
        fs::write(&partial, b"12345").unwrap();
        std::os::unix::fs::symlink(&folder, root.path().join("link")).unwrap();
        assert_eq!(downloaded(root.path(), 3), 7);
        fs::rename(partial, folder.join("weights.safetensors")).unwrap();
        assert_eq!(downloaded(root.path(), 3), 7);
    }

    #[test]
    fn only_supported_hosts_get_a_pinned_native_release() {
        for (os, arch) in [("macos", "aarch64"), ("linux", "x86_64")] {
            let (uv, ace) = releases(os, arch).unwrap();
            assert!(uv.url.contains("/0.13.12/"));
            assert!(ace.url.contains("/v0.4.2/"));
            for asset in [uv, ace] {
                assert!(asset.url.starts_with("https://github.com/"));
                Artifact::new("release.tar.gz", asset.url, asset.bytes, asset.sha256).unwrap();
            }
        }
        assert!(releases("macos", "x86_64").is_err());
        assert!(releases("linux", "aarch64").is_err());
    }
}
