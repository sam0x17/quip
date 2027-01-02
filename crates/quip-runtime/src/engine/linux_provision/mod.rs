//! Install the pinned upstream x86_64 llama.cpp server and CUDA user-space libraries
//! into a private generation. Provisioning does not open GPU devices or install a driver.

mod extract;
mod pins;
#[cfg(test)]
mod tests;

use crate::{
    service::{CommandRunner, ManagerCommand, SystemCommandRunner},
    settings::{
        SettingsError,
        filesystem::{Directory, Lock},
    },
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

/// Directory of pinned server installations under the daemon state.
pub const ENVIRONMENTS: &str = "llama-environments";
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

/// Every worker in one router runs the router executable. The build
/// therefore identifies the whole generation, including its companions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Build {
    B13085,
    B13805,
}

impl Build {
    /// A router that includes either new architecture needs b13805.
    /// Other installations keep their original binary and measurements.
    pub fn for_model(entry: &quip_models::catalog::CatalogEntry) -> Self {
        if entry.linux_candidate.backend_source_revision == Self::B13805.revision() {
            Self::B13805
        } else {
            Self::B13085
        }
    }

    /// Prefer an existing extended environment when setup has published
    /// one. The launcher verifies the receipt and every file before use.
    pub(crate) fn for_state(state: &Path, entry: &quip_models::catalog::CatalogEntry) -> Self {
        if state
            .join(ENVIRONMENTS)
            .join(Self::B13805.receipt_name())
            .is_file()
        {
            Self::B13805
        } else {
            Self::for_model(entry)
        }
    }

    /// Setup also upgrades a Qwen or Cascade installation when the user
    /// has already downloaded a new family as a companion.
    pub fn for_setup(
        entry: &quip_models::catalog::CatalogEntry,
        storage: &crate::settings::ModelStorage,
        config: &Path,
        state: &Path,
    ) -> Self {
        if Self::for_state(state, entry) == Self::B13805
            || quip_models::catalog::MODEL_CATALOG.iter().any(|candidate| {
                Self::for_model(candidate) == Self::B13805
                    && storage.destination(config, candidate.id).is_ok_and(|dir| {
                        super::llama_weights::verified_weights(config, candidate.id, &dir).is_ok()
                    })
            })
        {
            Self::B13805
        } else {
            Self::B13085
        }
    }

    pub(crate) fn supports(self, entry: &quip_models::catalog::CatalogEntry) -> bool {
        let required = entry.linux_candidate.backend_source_revision;
        required == Self::B13085.revision() || required == self.revision()
    }

    pub fn revision(self) -> &'static str {
        match self {
            Self::B13085 => quip_models::catalog::LLAMA_CPP_CANDIDATE_REVISION,
            Self::B13805 => quip_models::catalog::LLAMA_CPP_B13805_REVISION,
        }
    }

    pub fn environment_identity(self) -> String {
        Pins::identity(self)
    }

    pub fn binary_identity(self) -> String {
        self.component_identity(match self {
            Self::B13085 => pins::Format::Oci,
            Self::B13805 => pins::Format::Release,
        })
    }

    pub fn runtime_identity(self) -> String {
        self.component_identity(pins::Format::Deb)
    }

    fn component_identity(self, kind: pins::Format) -> String {
        // The catalog is compiled in and checked by tests. If it fails
        // to load, the whole-catalog digest still names it.
        Pins::load(self).map_or_else(
            |_| self.environment_identity(),
            |pins| pins.component_identity(kind),
        )
    }

    fn receipt_name(self) -> String {
        format!("ready-{}.json", self.environment_identity())
    }

    /// Locate one published generation without downloading anything. Check
    /// its files' identities and timestamps against the verification receipt.
    pub fn installed(self, root: &Path) -> Result<Option<LinuxEnvironment>, ProvisionError> {
        validate_root(root)?;
        let Some(root) = Directory::open(root)? else {
            return Ok(None);
        };
        let Some(data) = root.read(&self.receipt_name(), RECEIPT_LIMIT)? else {
            return Ok(None);
        };
        verify_receipt(&root, &Pins::load(self)?, &data).map(Some)
    }

    pub async fn provision(
        self,
        root: &Path,
        cancellation: &DownloadCancellation,
        progress: impl FnMut(ProvisionProgress),
    ) -> Result<LinuxEnvironment, ProvisionError> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(ProvisionError::UnsupportedHost);
        }
        install(self, root, cancellation, progress).await
    }
}

/// A verified b13805 receipt that is invisible to ordinary engine starts.
/// The service transaction publishes it after draining the old daemon and
/// withdraws only this exact receipt if startup or recovery fails.
#[derive(Serialize, Deserialize)]
pub struct StagedUpgrade([u8; 32]);

impl StagedUpgrade {
    fn name() -> String {
        format!("staged-{}.json", Build::B13805.environment_identity())
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).into()
    }

    pub async fn prepare(
        state: &Path,
        cancellation: &DownloadCancellation,
    ) -> Result<Self, ProvisionError> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(ProvisionError::UnsupportedHost);
        }
        let path = state.join(ENVIRONMENTS);
        let env = install_receipt(Build::B13805, &path, Self::name(), cancellation, |_| {}).await?;
        env.check_host_libraries().await?;
        let root = Self::root(state)?;
        let data = Self::staged(&root)?;
        if verify_receipt(&root, &Pins::load(Build::B13805)?, &data)? != env {
            return Err(SettingsError::Conflict.into());
        }
        Ok(Self(Self::digest(&data)))
    }

    fn root(state: &Path) -> Result<Directory, ProvisionError> {
        Directory::open(&state.join(ENVIRONMENTS))?
            .ok_or(ProvisionError::Invalid("missing CUDA store"))
    }

    fn staged(root: &Directory) -> Result<Vec<u8>, ProvisionError> {
        root.read(&Self::name(), RECEIPT_LIMIT)?
            .ok_or(ProvisionError::Invalid("missing staged CUDA receipt"))
    }

    /// The original generation must remain usable if this switch fails.
    pub(crate) fn check(&self, state: &Path) -> Result<(), ProvisionError> {
        let root = Self::root(state)?;
        if Build::B13085.installed(root.path())?.is_none()
            || root
                .read(&Build::B13805.receipt_name(), RECEIPT_LIMIT)?
                .is_some()
        {
            return Err(SettingsError::Conflict.into());
        }
        let data = Self::staged(&root)?;
        if Self::digest(&data) != self.0 {
            return Err(SettingsError::Conflict.into());
        }
        verify_receipt(&root, &Pins::load(Build::B13805)?, &data)?;
        Ok(())
    }

    pub(crate) fn publish(&self, state: &Path) -> Result<(), ProvisionError> {
        let root = Self::root(state)?;
        let _lock = operation_lock(&root)?;
        self.check(state)?;
        let name = Build::B13805.receipt_name();
        let data = Self::staged(&root)?;
        root.write(&name, &data, || {
            if Self::digest(&data) != self.0 || root.read(&name, RECEIPT_LIMIT)?.is_some() {
                return Err(SettingsError::Conflict);
            }
            Ok(())
        })?;
        Ok(())
    }

    // Rollback only needs proof that the receipt belongs to this operation.
    // A missing or damaged member must not strand the prior installation.
    fn published(&self, state: &Path) -> Result<Option<(Directory, Vec<u8>)>, ProvisionError> {
        let root = Self::root(state)?;
        let Some(data) = root.read(&Build::B13805.receipt_name(), RECEIPT_LIMIT)? else {
            return Ok(None);
        };
        if Self::digest(&data) != self.0 {
            return Err(SettingsError::Conflict.into());
        }
        Ok(Some((root, data)))
    }

    pub(crate) fn active(&self, state: &Path) -> Result<bool, ProvisionError> {
        Ok(self.published(state)?.is_some())
    }

    pub(crate) fn ready(&self, state: &Path) -> Result<bool, ProvisionError> {
        let Some((root, data)) = self.published(state)? else {
            return Ok(false);
        };
        Ok(verify_receipt(&root, &Pins::load(Build::B13805)?, &data).is_ok())
    }

    pub(crate) fn withdraw(&self, state: &Path) -> Result<(), ProvisionError> {
        let root = Self::root(state)?;
        let _lock = operation_lock(&root)?;
        let name = Build::B13805.receipt_name();
        if root.read(&name, RECEIPT_LIMIT)?.is_some() {
            root.remove(&name, || match root.read(&name, RECEIPT_LIMIT)? {
                Some(data) if Self::digest(&data) == self.0 => Ok(()),
                _ => Err(SettingsError::Conflict),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn staged_fixture(state: &Path) -> StagedUpgrade {
    let path = state.join(ENVIRONMENTS);
    sparse_installed_fixture(&path);
    sparse_build_fixture(&path, Build::B13805);
    fs::rename(
        path.join(Build::B13805.receipt_name()),
        path.join(StagedUpgrade::name()),
    )
    .unwrap();
    let root = StagedUpgrade::root(state).unwrap();
    StagedUpgrade(StagedUpgrade::digest(
        &StagedUpgrade::staged(&root).unwrap(),
    ))
}

/// Identity of the original deployment for checks tied to that build.
pub fn environment_identity() -> String {
    Build::B13085.environment_identity()
}

pub fn binary_identity() -> String {
    Build::B13085.binary_identity()
}

pub fn runtime_identity() -> String {
    Build::B13085.runtime_identity()
}

pub fn installed(root: &Path) -> Result<Option<LinuxEnvironment>, ProvisionError> {
    Build::B13085.installed(root)
}

/// Stand sparse files of the pinned sizes in for a provisioned generation
/// under `root` and publish its receipt, as provisioning would after
/// extraction. Nothing in it can run.
#[cfg(test)]
pub(crate) fn sparse_installed_fixture(root: &Path) -> LinuxEnvironment {
    sparse_build_fixture(root, Build::B13085)
}

#[cfg(test)]
pub(crate) fn sparse_build_fixture(root: &Path, build: Build) -> LinuxEnvironment {
    use std::os::unix::fs::OpenOptionsExt;
    let pins = Pins::load(build).unwrap();
    let directory = Directory::create(root).unwrap();
    let root = directory.path();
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
        .write(&build.receipt_name(), &receipt, || Ok(()))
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
    Build::B13085.provision(root, cancellation, progress).await
}

async fn install(
    build: Build,
    path: &Path,
    cancel: &DownloadCancellation,
    progress: impl FnMut(ProvisionProgress),
) -> Result<LinuxEnvironment, ProvisionError> {
    install_receipt(build, path, build.receipt_name(), cancel, progress).await
}

async fn install_receipt(
    build: Build,
    path: &Path,
    name: String,
    cancel: &DownloadCancellation,
    mut progress: impl FnMut(ProvisionProgress),
) -> Result<LinuxEnvironment, ProvisionError> {
    validate_root(path)?;
    check_cancelled(cancel)?;
    let root = Directory::create(path)?;
    let _lock = operation_lock(&root)?;
    let pins = Pins::load(build)?;
    let identity = build.environment_identity();
    let previous = root.read(&name, RECEIPT_LIMIT)?;
    if let Some(environment) = previous
        .as_deref()
        .and_then(|data| verify_receipt(&root, &pins, data).ok())
    {
        return Ok(environment);
    }
    let assets = Directory::create(&root.path().join(format!("assets-{identity}")))?;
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
    let manifest = pins.manifest(&identity, None)?;
    match downloader
        .download(&manifest, assets.path(), cancel, &mut on_progress)
        .await
    {
        Ok(_) => {}
        Err(e) if build == Build::B13085 && registry_unauthorized(&e) => {
            let token = tokio::select! {
                _ = cancel.cancelled() => return Err(ProvisionError::Cancelled),
                token = registry_token() => token?,
            };
            downloader
                .download(
                    &pins.manifest(&identity, Some(&token))?,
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
    root.write(&name, &receipt, || {
        if root.read(&name, RECEIPT_LIMIT)? != previous {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    })?;
    Ok(staged.environment.clone())
}

fn operation_lock(root: &Directory) -> Result<Lock, ProvisionError> {
    root.try_lock("provision.lock")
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
    matches!(error, DownloadError::Artifact { path, source, .. } if path.ends_with(".tar.gz")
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
