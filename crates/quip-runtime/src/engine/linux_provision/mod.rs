//! Install the pinned upstream x86_64 llama.cpp server and CUDA user-space libraries
//! into a private generation. Provisioning does not open GPU devices or install a driver.

mod extract;
mod pins;
#[cfg(test)]
mod tests;

use crate::{
    engine::omlx::provision::OperationLock,
    service::{CommandRunner, ManagerCommand, SystemCommandRunner},
    settings::{SettingsError, filesystem::Directory},
};
use pins::Pins;
use quip_models::download::{
    DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress, Downloader,
};
use quip_types::CommandId;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Component, Path, PathBuf},
    time::Duration,
};

const RECEIPT_LIMIT: usize = 64 * 1024;
const GHCR_TOKEN: &str = "https://ghcr.io/token?scope=repository:ggml-org/llama.cpp:pull";

#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    #[error("the pinned CUDA server requires x86_64 Linux")]
    UnsupportedHost,
    #[error("another CUDA provisioning operation owns this directory")]
    Busy,
    #[error("CUDA provisioning was cancelled")]
    Cancelled,
    #[error("CUDA provisioning needs {required} free bytes, found {available}")]
    InsufficientDisk { required: u64, available: u64 },
    #[error("could not obtain the public llama.cpp registry token")]
    Registry,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    State(#[from] SettingsError),
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error("invalid CUDA provisioning metadata: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Copy, Debug)]
pub enum ProvisionProgress {
    Download(DownloadProgress),
    Step(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxEnvironment {
    directory: PathBuf,
    app: PathBuf,
    executable: PathBuf,
}

impl LinuxEnvironment {
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn executable(&self) -> &Path {
        &self.executable
    }
    /// Check the app and CUDA module against the host linker before fetching weights.
    /// The glibc loader's --list operation does not execute model code or open a GPU.
    pub async fn check_host_libraries(&self) -> io::Result<()> {
        for path in [self.executable.clone(), self.app.join("libggml-cuda.so")] {
            let output = SystemCommandRunner
                .run(ManagerCommand {
                    program: "/lib64/ld-linux-x86-64.so.2".into(),
                    arguments: vec!["--list".into(), path.into_os_string()],
                    environment: vec![
                        ("LD_LIBRARY_PATH".into(), self.app.as_os_str().into()),
                        ("LC_ALL".into(), "C".into()),
                    ],
                    working_directory: self.app.clone(),
                    timeout: Duration::from_secs(8),
                    max_output_bytes: 32 * 1024,
                })
                .await
                .map_err(io::Error::other)?;
            if output.code != Some(0) {
                return Err(io::Error::other(format!(
                    "CUDA server host-library check failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    /// Put only this directory on the child process's LD_LIBRARY_PATH.
    pub fn library_directory(&self) -> &Path {
        &self.app
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    generation: CommandId,
    files: BTreeMap<String, Stamp>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    inode: u64,
    size: u64,
    mode: u32,
    ctime: (i64, i64),
    mtime: (i64, i64),
}

impl Stamp {
    fn read(path: &Path) -> Result<Self, ProvisionError> {
        let m = fs::symlink_metadata(path)?;
        if !m.is_file()
            || m.uid() != rustix::process::geteuid().as_raw()
            || m.mode() & 0o077 != 0
            || m.nlink() != 1
        {
            return Err(ProvisionError::Invalid(
                "unexpected CUDA generation file type or owner",
            ));
        }
        Ok(Self {
            dev: m.dev(),
            inode: m.ino(),
            size: m.len(),
            mode: m.mode(),
            ctime: (m.ctime(), m.ctime_nsec()),
            mtime: (m.mtime(), m.mtime_nsec()),
        })
    }
}

fn validate_root(path: &Path) -> Result<(), ProvisionError> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.components().any(|p| p == Component::ParentDir)
    {
        return Err(ProvisionError::Invalid(
            "CUDA environment needs an absolute directory without parent traversal",
        ));
    }
    Ok(())
}

fn receipt_name() -> String {
    format!("ready-{}.json", Pins::identity())
}

/// Identifies the pinned llama.cpp and CUDA build.
pub fn environment_identity() -> String {
    Pins::identity()
}

/// Identifies the pinned llama.cpp server and its GGML libraries.
pub fn binary_identity() -> String {
    component_identity(pins::Format::Oci)
}

/// Identifies the pinned CUDA user-space libraries.
pub fn runtime_identity() -> String {
    component_identity(pins::Format::Deb)
}

fn component_identity(kind: pins::Format) -> String {
    // The catalog is compiled in and checked by tests, so a load failure means
    // a broken build; the whole-catalog digest still names it.
    Pins::load().map_or_else(|_| Pins::identity(), |pins| pins.component_identity(kind))
}

/// Locate a published generation without downloading anything. Check its files'
/// identities and timestamps against the post-verification receipt.
pub fn installed(root: &Path) -> Result<Option<LinuxEnvironment>, ProvisionError> {
    validate_root(root)?;
    let Some(root) = Directory::open(root)? else {
        return Ok(None);
    };
    let Some(data) = root.read(&receipt_name(), RECEIPT_LIMIT)? else {
        return Ok(None);
    };
    verify_receipt(&root, &Pins::load()?, &data).map(Some)
}

/// Stand sparse files of the pinned sizes in for a provisioned generation
/// under `root` and publish its receipt, as provisioning would after
/// extraction. Nothing in it can run.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn sparse_installed_fixture(root: &Path) -> LinuxEnvironment {
    use std::os::unix::fs::OpenOptionsExt;
    let pins = Pins::load().unwrap();
    let directory = Directory::create(root).unwrap();
    let id = CommandId::new();
    let generation = root.join(format!("generation-{id}"));
    for path in [&generation, &generation.join("app")] {
        DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    for member in pins.members() {
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(if member.name == "llama-server" {
                0o700
            } else {
                0o600
            })
            .open(generation.join("app").join(&member.name))
            .unwrap()
            .set_len(member.bytes)
            .unwrap();
    }
    let (environment, files) = inspect(root, id, &pins).unwrap();
    let receipt = serde_json::to_vec(&Receipt {
        version: 1,
        generation: id,
        files,
    })
    .unwrap();
    directory
        .write(&receipt_name(), &receipt, || Ok(()))
        .unwrap();
    environment
}

fn verify_receipt(
    root: &Directory,
    pins: &Pins,
    data: &[u8],
) -> Result<LinuxEnvironment, ProvisionError> {
    let receipt: Receipt = serde_json::from_slice(data)?;
    if receipt.version != 1 {
        return Err(ProvisionError::Invalid(
            "unknown CUDA environment receipt version",
        ));
    }
    let (environment, files) = inspect(root.path(), receipt.generation, pins)?;
    if receipt.files != files {
        return Err(ProvisionError::Invalid(
            "CUDA generation changed since verification",
        ));
    }
    Ok(environment)
}

fn inspect(
    root: &Path,
    id: CommandId,
    pins: &Pins,
) -> Result<(LinuxEnvironment, BTreeMap<String, Stamp>), ProvisionError> {
    let directory = root.join(format!("generation-{id}"));
    let app = directory.join("app");
    for path in [&directory, &app] {
        Directory::open(path)?
            .ok_or(ProvisionError::Invalid("missing CUDA generation directory"))?;
    }
    let mut files = BTreeMap::new();
    for m in pins.members() {
        let stamp = Stamp::read(&app.join(&m.name))?;
        if stamp.size != m.bytes || (m.name == "llama-server" && stamp.mode & 0o100 == 0) {
            return Err(ProvisionError::Invalid(
                "CUDA generation member differs from its pin",
            ));
        }
        files.insert(m.name.clone(), stamp);
    }
    for entry in fs::read_dir(&app)? {
        let name = entry?.file_name();
        if !name.to_str().is_some_and(|name| files.contains_key(name)) {
            return Err(ProvisionError::Invalid(
                "unexpected file in CUDA library directory",
            ));
        }
    }
    Ok((
        LinuxEnvironment {
            executable: app.join("llama-server"),
            app,
            directory,
        },
        files,
    ))
}

pub async fn provision(
    root: &Path,
    cancellation: &DownloadCancellation,
    progress: impl FnMut(ProvisionProgress),
) -> Result<LinuxEnvironment, ProvisionError> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(ProvisionError::UnsupportedHost);
    }
    install(root, cancellation, progress).await
}

async fn install(
    path: &Path,
    cancel: &DownloadCancellation,
    mut progress: impl FnMut(ProvisionProgress),
) -> Result<LinuxEnvironment, ProvisionError> {
    validate_root(path)?;
    check_cancelled(cancel)?;
    let root = Directory::create(path)?;
    let _lock = operation_lock(&root)?;
    let pins = Pins::load()?;
    let previous = root.read(&receipt_name(), RECEIPT_LIMIT)?;
    if let Some(environment) = previous
        .as_deref()
        .and_then(|data| verify_receipt(&root, &pins, data).ok())
    {
        return Ok(environment);
    }
    let assets = Directory::create(&root.path().join(format!("assets-{}", Pins::identity())))?;
    let expanded: u64 = pins.members().map(|m| m.bytes).sum();
    let missing: u64 = pins
        .packages
        .iter()
        .filter(|p| {
            !fs::symlink_metadata(assets.path().join(&p.cache_name))
                .is_ok_and(|m| m.is_file() && m.len() == p.bytes)
        })
        .map(|p| p.bytes)
        .sum();
    let required = expanded + missing + 64 * 1024 * 1024;
    let available = fs2::available_space(root.path())?;
    if available < required {
        return Err(ProvisionError::InsufficientDisk {
            required,
            available,
        });
    }
    let downloader = Downloader::new(DownloadOptions::default())?;
    let mut on_progress = |p| progress(ProvisionProgress::Download(p));
    let manifest = pins.manifest(None)?;
    match downloader
        .download(&manifest, assets.path(), cancel, &mut on_progress)
        .await
    {
        Ok(_) => {}
        Err(e) if registry_unauthorized(&e) => {
            let token = tokio::select! {
                _ = cancel.cancelled() => return Err(ProvisionError::Cancelled),
                token = registry_token() => token?,
            };
            downloader
                .download(
                    &pins.manifest(Some(&token))?,
                    assets.path(),
                    cancel,
                    on_progress,
                )
                .await?;
        }
        Err(e) => return Err(e.into()),
    }
    check_cancelled(cancel)?;
    progress(ProvisionProgress::Step(
        "Extracting and verifying pinned CUDA server and libraries",
    ));
    let id = CommandId::new();
    let location = root.path().to_owned();
    let assets = assets.path().to_owned();
    let cancel_worker = cancel.child_token();
    let _cancel_if_dropped = cancel_worker.clone().drop_guard();
    let mut staged = tokio::task::spawn_blocking(move || {
        build_generation(&location, id, &assets, &pins, &cancel_worker)
    })
    .await
    .map_err(|_| ProvisionError::Invalid("CUDA extraction worker stopped unexpectedly"))??;
    check_cancelled(cancel)?;
    let receipt = serde_json::to_vec(&Receipt {
        version: 1,
        generation: id,
        files: std::mem::take(&mut staged.files),
    })?;
    // A directory sync can fail after the receipt was renamed into place.
    // Retain the complete generation once publication begins.
    staged.keep = true;
    let name = receipt_name();
    root.write(&name, &receipt, || {
        if root.read(&name, RECEIPT_LIMIT)? != previous {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    })?;
    Ok(staged.environment.clone())
}

fn operation_lock(root: &Directory) -> Result<OperationLock, ProvisionError> {
    root.try_lock("provision.lock")
        .map(OperationLock::held)
        .map_err(|error| match error {
            SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                ProvisionError::Busy
            }
            other => other.into(),
        })
}

struct StagedGeneration {
    environment: LinuxEnvironment,
    files: BTreeMap<String, Stamp>,
    keep: bool,
}

impl Drop for StagedGeneration {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.environment.directory);
        }
    }
}

fn build_generation(
    root: &Path,
    id: CommandId,
    assets: &Path,
    pins: &Pins,
    cancel: &DownloadCancellation,
) -> Result<StagedGeneration, ProvisionError> {
    let directory = root.join(format!("generation-{id}"));
    DirBuilder::new().mode(0o700).create(&directory)?;
    let app = directory.join("app");
    let result = (|| {
        DirBuilder::new().mode(0o700).create(&app)?;
        for package in &pins.packages {
            check_cancelled(cancel)?;
            extract::unpack(package, assets, &app, cancel)?;
        }
        for path in [&*app, &*directory, root] {
            File::open(path)?.sync_all()?;
        }
        let (environment, files) = inspect(root, id, pins)?;
        Ok(StagedGeneration {
            environment,
            files,
            keep: false,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(directory);
    }
    result
}

fn registry_unauthorized(error: &DownloadError) -> bool {
    matches!(error, DownloadError::Artifact { path, source } if path.ends_with(".tar.gz")
        && matches!(source.as_ref(), DownloadError::HttpStatus(401)))
}

async fn registry_token() -> Result<String, ProvisionError> {
    #[derive(Deserialize)]
    struct Token {
        token: String,
    }

    // Public read-only scope for this repository. Never persist a token, add it
    // to a URL or expose response bodies and headers in diagnostics.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| ProvisionError::Registry)?;
    let mut response = client
        .get(GHCR_TOKEN)
        .send()
        .await
        .map_err(|_| ProvisionError::Registry)?;
    if !response.status().is_success() {
        return Err(ProvisionError::Registry);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ProvisionError::Registry)?
    {
        if bytes.len() + chunk.len() > 16 * 1024 {
            return Err(ProvisionError::Registry);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Token>(&bytes)
        .map(|t| t.token)
        .map_err(|_| ProvisionError::Registry)
}

fn check_cancelled(cancel: &DownloadCancellation) -> Result<(), ProvisionError> {
    if cancel.is_cancelled() {
        Err(ProvisionError::Cancelled)
    } else {
        Ok(())
    }
}
