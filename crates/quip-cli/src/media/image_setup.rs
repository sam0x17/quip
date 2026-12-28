//! The regular Z-Image-Turbo workflow and its private ComfyUI environment.
use super::{
    install_music::{SetupChild, fetch, private, uv},
    progress,
};
use crate::asset_download::prepare_destination;
use quip_models::download::{
    Artifact, ArtifactManifest, DownloadCancellation, DownloadError, lock_destination,
};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};
use std::{
    error::Error,
    fs::{DirBuilder, File},
    os::unix::fs::DirBuilderExt,
    path::Path,
};
use tokio::process::Command;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const REVISION: &str = "6fc90a3b1b653e935a0d175e260736de25b84df5";
const COMFY: &str = "908b255d84823bcd8449ce149bdd1ef3706a6490"; // v0.50.0
const STAGE: &str = ".quip-image-stage";
const PINS: [(&str, u64, &str); 3] = [
    (
        "diffusion_models/z_image_turbo_bf16.safetensors",
        12_309_866_400,
        "2407613050b809ffdff18a4ac99af83ea6b95443ecebdf80e064a79c825574a6",
    ),
    (
        "text_encoders/qwen_3_4b.safetensors",
        8_044_982_048,
        "6c671498573ac2f7a5501502ccce8d2b08ea6ca2f661c458e708f36b36edfc5a",
    ),
    (
        "vae/ae.safetensors",
        335_304_388,
        "afc8e28272cd15db3919bacdb6918ce9c1ed22e96cb12c4d5ed0fba823529e38",
    ),
];
pub(super) const BYTES: u64 = PINS[0].1 + PINS[1].1 + PINS[2].1;

fn weights() -> Result<ArtifactManifest> {
    let base =
        format!("https://huggingface.co/Comfy-Org/z_image_turbo/resolve/{REVISION}/split_files");
    let mut artifacts = Vec::new();
    for (path, size, digest) in PINS {
        artifacts.push(Artifact::new(
            path,
            &format!("{base}/{path}"),
            size,
            digest,
        )?);
    }
    Ok(ArtifactManifest::new(REVISION, artifacts)?)
}

fn check(token: &DownloadCancellation) -> Result<()> {
    if token.is_cancelled() {
        return Err(DownloadError::Cancelled.into());
    }
    Ok(())
}

pub(super) async fn install(root: &Path, token: &DownloadCancellation) -> Result<()> {
    check(token)?;
    progress("Preparing image models", 0, Some(BYTES));
    install_weights(&prepare_destination(root)?, weights()?, token).await
}

async fn verify(
    root: &Path,
    manifest: ArtifactManifest,
    token: &DownloadCancellation,
) -> Result<()> {
    let total = Some(manifest.total_bytes());
    let report = super::managed::reporter("Checking image models", total);
    report(0);
    let root = root.to_owned();
    let token = token.clone();
    tokio::task::spawn_blocking(move || {
        let mut checked = 0;
        manifest.verify_existing(&root, &token, |file| {
            checked += file.size();
            report(checked);
        })
    })
    .await??;
    Ok(())
}

async fn install_weights(
    root: &Path,
    manifest: ArtifactManifest,
    token: &DownloadCancellation,
) -> Result<()> {
    check(token)?;
    let _lock = lock_destination(root)?;
    let mut existing = Vec::new();
    let mut missing = Vec::new();
    for artifact in manifest.artifacts() {
        let (category, _) = parts(artifact)?;
        prepare_destination(&root.join(category))?;
        match root.join(artifact.path()).symlink_metadata() {
            Ok(_) => existing.push(artifact.clone()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(artifact.clone()),
            Err(e) => return Err(e.into()),
        }
    }

    // The general cache replaces damaged destinations. Check every installed
    // file before making a request and only give the cache its own staging area.
    if missing.is_empty() {
        return verify(root, manifest, token).await;
    }
    if !existing.is_empty() {
        verify(root, ArtifactManifest::new(REVISION, existing)?, token).await?;
    }
    let missing = ArtifactManifest::new(REVISION, missing)?;
    let stage = prepare_destination(&root.join(STAGE))?;
    fetch(
        &missing,
        &stage,
        token,
        "Downloading image models",
        manifest.total_bytes() - missing.total_bytes(),
    )
    .await?;

    // Publish on the same filesystem without replacing a model installed
    // during the transfer. A retry can reuse both staged and published files.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let models = fs::open(root, flags, Mode::empty())?;
    let stage = fs::openat(&models, STAGE, flags, Mode::empty())?;
    for artifact in missing.artifacts() {
        check(token)?;
        let (category, name) = parts(artifact)?;
        let from = File::from(fs::openat(&stage, category, flags, Mode::empty())?);
        let to = File::from(fs::openat(&models, category, flags, Mode::empty())?);
        let info = fs::statat(&from, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
            || info.st_nlink != 1
            || info.st_size as u64 != artifact.size()
        {
            return Err("staged image model changed during setup".into());
        }
        fs::renameat_with(&from, name, &to, name, RenameFlags::NOREPLACE)?;
        to.sync_all()?;
        from.sync_all()?;
    }
    // A cached model may have changed while another one was downloading.
    // Check the full set under ComfyUI's actual filenames before activation.
    verify(root, manifest, token).await
}

// ComfyUI's three model categories are immediate children of models.
fn parts(artifact: &Artifact) -> Result<(&str, &str)> {
    artifact
        .path()
        .split_once('/')
        .filter(|(_, name)| !name.contains('/'))
        .ok_or_else(|| "invalid image model path".into())
}

fn python_setup(root: &Path) -> Command {
    let runtime = root.join("runtime");
    let mut command = private(&runtime, &root.join("uv"));
    command
        .env("UV_NO_CONFIG", "1")
        .env("UV_PYTHON_INSTALL_DIR", runtime.join("python"))
        .env("UV_CACHE_DIR", runtime.join("cache"));
    command
}

async fn run(
    command: &mut Command,
    token: &DownloadCancellation,
    label: &'static str,
) -> Result<()> {
    check(token)?;
    progress(label, 0, None);
    let mut child = SetupChild::spawn(command)?;
    let status = tokio::select! {
        _ = token.cancelled() => return Err(DownloadError::Cancelled.into()),
        status = child.wait() => status?,
    };
    if !status.success() {
        return Err(format!("{label} failed ({status})").into());
    }
    Ok(())
}

/// Install under a fresh, private service root. The environment stays at
/// this path because its interpreter links refer to the managed Python.
pub(super) async fn install_runtime(root: &Path, token: &DownloadCancellation) -> Result<()> {
    check(token)?;
    if !root.is_absolute() {
        return Err("Media setup requires an absolute directory.".into());
    }
    let root = prepare_destination(root)?;
    let runtime = root.join("runtime");
    DirBuilder::new().mode(0o700).create(&runtime)?;
    tokio::select! {
        _ = token.cancelled() => return Err(DownloadError::Cancelled.into()),
        result = uv(&root) => result?,
    }
    let archive = Artifact::new(
        "ComfyUI.tar.gz",
        &format!("https://codeload.github.com/Comfy-Org/ComfyUI/tar.gz/{COMFY}"),
        13_276_622,
        "507d038bd0de57d6a3c57c13f391ef7e4c5fbfb4aaa0aa28f1cf8c5d490bfe98",
    )?;
    let manifest = ArtifactManifest::new(COMFY, vec![archive])?;
    fetch(&manifest, &runtime, token, "Downloading ComfyUI", 0).await?;
    DirBuilder::new()
        .mode(0o700)
        .create(runtime.join("ComfyUI"))?;
    run(
        private(&runtime, Path::new("/usr/bin/tar")).args([
            "-xzf",
            "ComfyUI.tar.gz",
            "-C",
            "ComfyUI",
            "--strip-components=1",
        ]),
        token,
        "Unpacking ComfyUI",
    )
    .await?;

    run(
        python_setup(&root).args(["venv", "--managed-python", "--python", "3.12", "venv"]),
        token,
        "Installing Python for images",
    )
    .await?;
    let mut packages = python_setup(&root);
    packages.args([
        "pip",
        "install",
        "--python",
        "venv/bin/python",
        "--only-binary",
        ":all:",
        "torch==2.14.1",
        "torchvision==0.29.1",
        "-r",
        "ComfyUI/requirements.txt",
    ]);
    if cfg!(target_os = "linux") {
        packages.arg("--torch-backend=cu130");
    }
    run(&mut packages, token, "Installing ComfyUI dependencies").await
}

pub(super) fn command(root: &Path, port: u16) -> Command {
    let runtime = root.join("runtime");
    let mut command = private(&runtime, &runtime.join("venv/bin/python"));
    command
        .env("HF_HUB_OFFLINE", "1")
        .env("HF_HUB_DISABLE_TELEMETRY", "1")
        .args(["-s", "ComfyUI/main.py", "--listen", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .arg("--base-directory")
        .arg(root)
        .arg("--output-directory")
        .arg(root.join("renders"))
        .args([
            "--disable-all-custom-nodes",
            "--disable-auto-launch",
            "--disable-metadata",
            "--offline",
        ]);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::test_http::{Action, Framing, Server};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    const FILE: &str = "vae/tiny.safetensors";

    fn private() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn tiny(server: &Server, bytes: &[u8]) -> Result<ArtifactManifest> {
        let artifact = Artifact::new(
            FILE,
            &server.url("/tiny"),
            bytes.len() as u64,
            &Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        )?;
        Ok(ArtifactManifest::new(REVISION, vec![artifact])?)
    }

    #[test]
    fn regular_weights_match_the_builtin_workflow() -> Result<()> {
        let manifest = weights()?;
        assert_eq!(manifest.total_bytes(), BYTES);
        assert_eq!(BYTES, 20_690_152_836);
        assert_eq!(
            manifest
                .artifacts()
                .iter()
                .map(Artifact::path)
                .collect::<Vec<_>>(),
            [
                "diffusion_models/z_image_turbo_bf16.safetensors",
                "text_encoders/qwen_3_4b.safetensors",
                "vae/ae.safetensors",
            ]
        );
        Ok(())
    }

    #[test]
    fn comfy_uses_the_private_interpreter_and_loopback_only() {
        let root = Path::new("/private/image data");
        let command = command(root, 18188);
        let plan = command.as_std();
        assert_eq!(plan.get_program(), root.join("runtime/venv/bin/python"));
        assert_eq!(plan.get_current_dir(), Some(root.join("runtime").as_path()));
        let env = plan.get_envs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            env[std::ffi::OsStr::new("HOME")],
            Some(root.join("runtime").as_os_str())
        );
        assert_eq!(
            env[std::ffi::OsStr::new("HF_HUB_OFFLINE")],
            Some(std::ffi::OsStr::new("1"))
        );
        assert_eq!(
            plan.get_args().collect::<Vec<_>>(),
            [
                "-s",
                "ComfyUI/main.py",
                "--listen",
                "127.0.0.1",
                "--port",
                "18188",
                "--base-directory",
                "/private/image data",
                "--output-directory",
                "/private/image data/renders",
                "--disable-all-custom-nodes",
                "--disable-auto-launch",
                "--disable-metadata",
                "--offline",
            ]
        );
    }

    #[tokio::test]
    async fn interrupted_image_download_resumes_and_verified_weights_are_reused() -> Result<()> {
        const PREFIX: usize = 300 * 1024;
        let bytes = vec![42; PREFIX + 4096];
        let body = bytes.clone();
        let server = Server::start(move |request| {
            if request.header("range").is_none() {
                Action::bytes(200, "application/octet-stream", &body[..PREFIX])
                    .header("ETag", "\"tiny\"")
                    .framing(Framing::Truncated(body.len()))
            } else {
                Action::bytes(206, "application/octet-stream", &body[PREFIX..])
                    .header("ETag", "\"tiny\"")
                    .header(
                        "Content-Range",
                        &format!("bytes {PREFIX}-{}/{}", body.len() - 1, body.len()),
                    )
            }
        })
        .await;
        let root = private();
        let token = DownloadCancellation::new();
        for _ in 0..2 {
            install_weights(root.path(), tiny(&server, &bytes)?, &token).await?;
        }
        assert_eq!(fs::read(root.path().join(FILE))?, bytes);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].header("range"), Some("bytes=307200-"));
        assert_eq!(requests[1].header("if-range"), Some("\"tiny\""));
        Ok(())
    }

    #[tokio::test]
    async fn checking_weights_reports_progress_from_the_blocking_pool() -> Result<()> {
        use quip_types::{MediaKind, MediaProgress};
        let root = private();
        let server =
            Server::start(|_| Action::bytes(200, "application/octet-stream", b"test")).await;
        let (tx, rx) = tokio::sync::watch::channel(MediaProgress {
            kind: MediaKind::Image,
            stage: String::new(),
            downloaded: 0,
            total: None,
        });
        super::super::managed::REPORT
            .scope(
                tx,
                install_weights(
                    root.path(),
                    tiny(&server, b"test")?,
                    &DownloadCancellation::new(),
                ),
            )
            .await?;
        let status = rx.borrow();
        assert_eq!(status.stage, "Checking image models");
        assert_eq!(status.total, Some(4));
        assert_eq!(status.downloaded, 4);
        Ok(())
    }

    #[tokio::test]
    async fn damaged_models_and_links_are_refused_before_transfer() -> Result<()> {
        let root = private();
        let dir = root.path();
        let other = private();
        let server = Server::start(|_| Action::status(404)).await;
        let manifest = tiny(&server, b"good")?;
        let token = DownloadCancellation::new();
        let target = dir.join(FILE);
        symlink(other.path(), dir.join("vae"))?;
        assert!(
            install_weights(dir, manifest.clone(), &token)
                .await
                .is_err()
        );
        assert!(
            install_weights(&dir.join("vae"), manifest.clone(), &token)
                .await
                .is_err()
        );
        assert_eq!(fs::read_dir(other.path())?.count(), 0);
        fs::remove_file(dir.join("vae"))?;
        prepare_destination(&dir.join("vae"))?;
        fs::write(other.path().join("model"), b"good")?;
        symlink(other.path().join("model"), &target)?;
        assert!(
            install_weights(dir, manifest.clone(), &token)
                .await
                .is_err()
        );
        fs::remove_file(&target)?;
        for bytes in [b"bad".as_slice(), b"oops"] {
            fs::write(&target, bytes)?;
            assert!(
                install_weights(dir, manifest.clone(), &token)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&target)?, bytes);
        }
        fs::remove_file(&target)?;
        symlink(other.path(), dir.join(STAGE))?;
        assert!(
            install_weights(dir, manifest.clone(), &token)
                .await
                .is_err()
        );
        assert_eq!(fs::read_dir(other.path())?.count(), 1);
        token.cancel();
        assert!(matches!(
            install_weights(dir, manifest, &token)
                .await
                .unwrap_err()
                .downcast_ref(),
            Some(DownloadError::Cancelled)
        ));
        assert!(server.requests().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn setup_rechecks_cached_models_before_activation() -> Result<()> {
        let root = private();
        prepare_destination(&root.path().join("vae"))?;
        let cached = root.path().join("vae/cached.safetensors");
        fs::write(&cached, b"good")?;
        let path = cached.clone();
        let server = Server::start(move |_| {
            fs::write(&path, b"oops").unwrap();
            Action::bytes(200, "application/octet-stream", b"good".as_slice())
        })
        .await;
        let fixture = tiny(&server, b"good")?;
        let mut files = fixture.artifacts().to_vec();
        files.push(Artifact::new(
            "vae/cached.safetensors",
            &server.url("/cached"),
            4,
            fixture.artifacts()[0].sha256(),
        )?);
        let manifest = ArtifactManifest::new(REVISION, files)?;
        let token = DownloadCancellation::new();
        let err = install_weights(root.path(), manifest, &token)
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<DownloadError>()
                .is_some_and(DownloadError::is_integrity_failure)
        );
        assert_eq!(fs::read(cached)?, b"oops");
        assert_eq!(server.requests().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_intervening_file_survives_and_the_staged_model_is_reusable() -> Result<()> {
        let root = private();
        let target = root.path().join(FILE);
        let path = target.clone();
        let server = Server::start(move |_| {
            fs::write(&path, b"mine").unwrap();
            Action::bytes(200, "application/octet-stream", b"good".as_slice())
        })
        .await;
        let token = DownloadCancellation::new();
        let manifest = tiny(&server, b"good")?;
        assert!(
            install_weights(root.path(), manifest.clone(), &token)
                .await
                .is_err()
        );
        assert_eq!(fs::read(&target)?, b"mine");
        fs::remove_file(&target)?;
        install_weights(root.path(), manifest, &token).await?;
        assert_eq!(fs::read(target)?, b"good");
        assert_eq!(server.requests().len(), 1);
        Ok(())
    }
}
