use super::*;
use crate::binding::{BINDING_FILE, Binding, InstallationName, MAX_BINDING_BYTES};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
};

pub(super) const MAX_MANIFEST_BYTES: usize = 512 * 1024;
/// A pending setup holds the settings documents from before and after the
/// change inline. Both are valid TOML, whose only raw control characters are
/// tab, CR and LF, so JSON at most doubles each byte. The manifest budget
/// covers the rest of the record.
pub(super) const MAX_SETUP_RECORD_BYTES: usize =
    4 * crate::settings::MAX_SETTINGS_BYTES + MAX_MANIFEST_BYTES;
pub(super) const CHAT_IMPORT_RECORD: &str = "chat-import.json";
const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
const LOCK_MARKER: &[u8] = b"strapon service operation lock v1\n";
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    pub service_id: String,
    pub platform: ServicePlatform,
    pub uid: u32,
    pub state: PathBuf,
    pub config: PathBuf,
    pub home: PathBuf,
    pub registration: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Registration {
    pub executable: PathBuf,
    pub contents: String,
    pub digest: String,
    pub installed: bool,
    pub enabled: bool,
    pub inhibited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub application: String,
    pub version: u32,
    pub identity: Identity,
    pub generation: u64,
    /// Only an explicit drained migration introduces version 2. Older managers
    /// must reject this record before they can restore a pre-migration binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drained_generation: Option<u64>,
    pub current: Registration,
    pub previous: Option<Registration>,
    pub pending: Option<String>,
    pub shutdown_ticket: Option<ShutdownTicket>,
    #[serde(default)]
    pub operation_before: Option<Registration>,
}

pub(super) struct Layout {
    pub name: InstallationName,
    pub identity: Identity,
    pub directory: PathBuf,
    pub manifest: PathBuf,
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

impl Layout {
    pub(super) fn generation_executable(&self, digest: &str) -> PathBuf {
        self.directory
            .join("bin")
            .join(digest)
            .join(self.name.as_str())
    }
}

pub(super) struct OperationLock {
    file: File,
}

impl OperationLock {
    /// Holds a flock already taken on `file`, such as the earlier install's
    /// setup lock, and releases it the same way.
    pub(super) fn held(file: File) -> Self {
        Self { file }
    }

    #[cfg(test)]
    pub(super) fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        // A concurrent fork can briefly retain the same open file description
        // before exec, even with close-on-exec set. Release the flock now.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

pub(super) fn paths(spec: &ServiceSpec, initialize: bool) -> ServiceResult<Layout> {
    if spec.uid != rustix::process::geteuid().as_raw() {
        return Err(ServiceError::Ownership(
            "service UID differs from the current user".into(),
        ));
    }
    let home = fs::canonicalize(&spec.home)?;
    owned_directory(&home, false)?;
    if initialize && !spec.paths.state.join(BINDING_FILE).try_exists()? {
        // StateGuard must initialize its binding before any service artifacts
        // enter a fresh state directory. A nested config would precede binding.
        if spec.paths.config != spec.paths.state && spec.paths.config.starts_with(&spec.paths.state)
        {
            return Err(ServiceError::Invalid(
                "service config cannot be nested in an uninitialized state directory".into(),
            ));
        }
        let guard = crate::StateGuard::acquire(&spec.paths)
            .map_err(|error| ServiceError::Ownership(error.to_string()))?;
        drop(guard);
    }
    let state = fs::canonicalize(&spec.paths.state)?;
    let config = fs::canonicalize(&spec.paths.config)?;
    owned_directory(&state, true)?;
    owned_directory(&config, true)?;
    let binding: Binding = serde_json::from_slice(&read_private(
        &state.join(BINDING_FILE),
        MAX_BINDING_BYTES as usize,
    )?)?;
    let name = binding.installation_name(&state, &config).ok_or_else(|| {
        ServiceError::Ownership(binding.mismatch(&state, &config).map_or_else(
            || "canonical state/config binding differs".into(),
            |mismatch| mismatch.to_string(),
        ))
    })?;
    let service_id = service_id(name, spec.uid, &state);
    let unit_directory = unit_directory(spec.platform, &home);
    let unit_directory = if initialize {
        create_directory(&unit_directory, false)?;
        fs::canonicalize(unit_directory)?
    } else {
        canonical_future(&unit_directory)?
    };
    let registration_name = registration_name(spec.platform, &service_id);
    let directory = config.join("service");
    if initialize {
        create_directory(&directory, true)?;
    }
    let logs = state.join("logs");
    if initialize {
        create_directory(&logs, true)?;
    }
    Ok(Layout {
        name,
        identity: Identity {
            service_id,
            platform: spec.platform,
            uid: spec.uid,
            state,
            config,
            home,
            registration: unit_directory.join(registration_name),
        },
        manifest: directory.join("owner.json"),
        directory,
        stdout: logs.join("service.stdout.log"),
        stderr: logs.join("service.stderr.log"),
    })
}

/// The service label of the installation bound to `state` for this user.
pub(crate) fn service_id(name: InstallationName, uid: u32, state: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(uid.to_be_bytes());
    hasher.update(state.as_os_str().as_bytes());
    let digest = hex(&hasher.finalize());
    format!("io.{}.daemon.{}", name.as_str(), &digest[..32])
}

pub(crate) fn unit_directory(platform: ServicePlatform, home: &Path) -> PathBuf {
    match platform {
        ServicePlatform::Launchd => home.join("Library/LaunchAgents"),
        ServicePlatform::Systemd => home.join(".config/systemd/user"),
    }
}

pub(crate) fn registration_name(platform: ServicePlatform, service_id: &str) -> String {
    match platform {
        ServicePlatform::Launchd => format!("{service_id}.plist"),
        ServicePlatform::Systemd => format!("{service_id}.service"),
    }
}

/// The state and config directories that the service manifest in
/// `config/service` was installed for, if there is a manifest. Only those
/// two fields are read, so a manifest from another build still answers.
pub(crate) fn manifest_binding(config: &Path) -> ServiceResult<Option<(PathBuf, PathBuf)>> {
    #[derive(Deserialize)]
    struct Recorded {
        identity: RecordedIdentity,
    }
    #[derive(Deserialize)]
    struct RecordedIdentity {
        state: PathBuf,
        config: PathBuf,
    }
    let bytes = match read_private(&config.join("service/owner.json"), MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let recorded: Recorded = serde_json::from_slice(&bytes)?;
    Ok(Some((recorded.identity.state, recorded.identity.config)))
}

fn canonical_future(path: &Path) -> ServiceResult<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.try_exists()? {
        missing.push(current.file_name().ok_or_else(|| {
            ServiceError::Invalid("invalid service registration directory".into())
        })?);
        current = current.parent().ok_or_else(|| {
            ServiceError::Invalid("invalid service registration directory".into())
        })?;
    }
    let mut canonical = fs::canonicalize(current)?;
    for name in missing.into_iter().rev() {
        canonical.push(name);
    }
    Ok(canonical)
}

pub(super) fn lock(layout: &Layout) -> ServiceResult<OperationLock> {
    lock_directory(&layout.directory)
}

pub(super) fn lock_capacity_directory(directory: &Path) -> ServiceResult<OperationLock> {
    create_directory(directory, true)?;
    let guard = lock_directory(directory)?;
    if let Some(cutover) = read_cutover_in(directory)?
        && !cutover.allows_capacity_change()
    {
        return Err(ServiceError::Busy(
            "finish restoring the previous setup before changing capacity".into(),
        ));
    }
    Ok(guard)
}

pub(super) fn lock_directory(directory: &Path) -> ServiceResult<OperationLock> {
    owned_directory(directory, true)?;
    let path = directory.join("operation.lock");
    private_if_present(&path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            ServiceError::Busy("another service operation holds the lock".into())
        } else {
            error.into()
        }
    })?;
    let mut guard = OperationLock { file };
    let file = &mut guard.file;
    let mut marker = Vec::new();
    (&mut *file)
        .take(LOCK_MARKER.len() as u64 + 1)
        .read_to_end(&mut marker)?;
    if !LOCK_MARKER.starts_with(&marker) {
        return Err(ServiceError::Ownership(
            "service operation lock has an unknown owner marker".into(),
        ));
    }
    if marker != LOCK_MARKER {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))?;
        file.write_all(LOCK_MARKER)?;
        file.set_len(LOCK_MARKER.len() as u64)?;
    }
    file.sync_all()?;
    File::open(directory)?.sync_all()?;
    Ok(guard)
}

pub(super) fn read(layout: &Layout) -> ServiceResult<Option<Manifest>> {
    let bytes = match read_private(&layout.manifest, MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    validate(layout, &manifest)?;
    Ok(Some(manifest))
}

pub(super) fn validate(layout: &Layout, manifest: &Manifest) -> ServiceResult<()> {
    let supported = match (manifest.version, manifest.drained_generation) {
        (1, None) => true,
        (2, Some(barrier)) => {
            layout.identity.platform == ServicePlatform::Systemd
                && (2..=manifest.generation).contains(&barrier)
                && (barrier != manifest.generation || manifest.previous.is_some())
        }
        _ => false,
    };
    if manifest.application != layout.name.as_str()
        || !supported
        || manifest.identity != layout.identity
        || manifest.current.digest != hash(manifest.current.contents.as_bytes())
        || manifest
            .previous
            .as_ref()
            .is_some_and(|previous| previous.digest != hash(previous.contents.as_bytes()))
        || manifest.operation_before.as_ref().is_some_and(|before| {
            before.digest != manifest.current.digest
                || before.contents != manifest.current.contents
                || before.executable != manifest.current.executable
                || before.installed != manifest.current.installed
        })
    {
        return Err(ServiceError::Ownership(
            "service manifest identity or registration digest differs".into(),
        ));
    }
    Ok(())
}

pub(super) fn read_update(layout: &Layout) -> ServiceResult<Option<update::PendingUpdate>> {
    read_update_in(&layout.directory)
}

pub(super) fn read_update_in(directory: &Path) -> ServiceResult<Option<update::PendingUpdate>> {
    let path = directory.join("update.json");
    let bytes = match read_private(&path, MAX_MANIFEST_BYTES) {
        Ok(bytes) => bytes,
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(super) fn save_update(layout: &Layout, update: &update::PendingUpdate) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(update)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "service update record exceeds size limit".into(),
        ));
    }
    atomic_write(&layout.directory.join("update.json"), &bytes, false)
}

/// Never overwrite the evidence of a retired shutdown or failed activation.
/// A retry may find the exact file visible before its directory sync returned.
pub(super) fn archive_recovery(path: &Path, bytes: &[u8]) -> ServiceResult<()> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "recovery record exceeds size limit".into(),
        ));
    }
    match atomic_write(path, bytes, true) {
        Err(ServiceError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            if read_private(path, MAX_MANIFEST_BYTES)? != bytes {
                return Err(ServiceError::Ownership(
                    "recovery approval already used".into(),
                ));
            }
            File::open(path.parent().expect("recovery archive directory"))?.sync_all()?;
            Ok(())
        }
        result => result,
    }
}

pub(super) fn remove_update(layout: &Layout) -> ServiceResult<()> {
    let path = layout.directory.join("update.json");
    private_if_present(&path)?;
    fs::remove_file(path)?;
    File::open(&layout.directory)?.sync_all()?;
    Ok(())
}

pub(super) fn read_setup(layout: &Layout) -> ServiceResult<Option<setup::PendingSetup>> {
    read_setup_within(layout, MAX_SETUP_RECORD_BYTES)
}

/// Whether a setup record exists. The record may hold two large settings
/// documents, so commands that only refuse to run during a setup check the
/// file without reading it. Only setup and its recovery read the record.
pub(super) fn setup_pending(layout: &Layout) -> ServiceResult<bool> {
    match fs::symlink_metadata(layout.directory.join("setup.json")) {
        Ok(metadata) => private_metadata(&metadata).map(|()| true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Read the setup record under `limit`. Builds before setup records had their
/// own limit read them with `MAX_MANIFEST_BYTES`; tests use that to check what
/// such a build reports for a larger record.
pub(super) fn read_setup_within(
    layout: &Layout,
    limit: usize,
) -> ServiceResult<Option<setup::PendingSetup>> {
    match read_private(&layout.directory.join("setup.json"), limit) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn save_setup(layout: &Layout, setup: &setup::PendingSetup) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(setup)?;
    if bytes.len() > MAX_SETUP_RECORD_BYTES {
        return Err(ServiceError::Invalid(
            "service setup record exceeds size limit".into(),
        ));
    }
    atomic_write(&layout.directory.join("setup.json"), &bytes, false)
}

pub(super) fn remove_setup(layout: &Layout) -> ServiceResult<()> {
    let path = layout.directory.join("setup.json");
    private_if_present(&path)?;
    fs::remove_file(path)?;
    File::open(&layout.directory)?.sync_all()?;
    Ok(())
}

pub(super) fn read_cutover(layout: &Layout) -> ServiceResult<Option<cutover::Cutover>> {
    read_cutover_in(&layout.directory)
}

fn read_cutover_in(directory: &Path) -> ServiceResult<Option<cutover::Cutover>> {
    match read_private(&directory.join("cutover.json"), MAX_MANIFEST_BYTES) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn save_cutover(layout: &Layout, cutover: &cutover::Cutover) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(cutover)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "the takeover record exceeds its size limit".into(),
        ));
    }
    atomic_write(&layout.directory.join("cutover.json"), &bytes, false)
}

pub(super) fn remove_cutover(layout: &Layout) -> ServiceResult<()> {
    let path = layout.directory.join("cutover.json");
    private_if_present(&path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(File::open(&layout.directory)?.sync_all()?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn read_chat_import(
    layout: &Layout,
) -> ServiceResult<Option<chat_import::PendingChatImport>> {
    match read_private(
        &layout.directory.join(CHAT_IMPORT_RECORD),
        MAX_MANIFEST_BYTES,
    ) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn begin_chat_import(
    layout: &Layout,
    import: &chat_import::PendingChatImport,
    entries: usize,
) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(import)?;
    // Reserve room for the receipts and escaped failure text before any chat commits.
    let maximum = bytes
        .len()
        .saturating_add(entries.saturating_mul(256))
        .saturating_add(6 * 1024);
    if maximum > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "reviewed chats exceed the import record limit".into(),
        ));
    }
    atomic_write(&layout.directory.join(CHAT_IMPORT_RECORD), &bytes, true)
}

pub(super) fn save_chat_import(
    layout: &Layout,
    import: &chat_import::PendingChatImport,
) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(import)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "chat import record exceeds size limit".into(),
        ));
    }
    atomic_write(&layout.directory.join(CHAT_IMPORT_RECORD), &bytes, false)
}

pub(super) fn remove_chat_import(layout: &Layout) -> ServiceResult<()> {
    let path = layout.directory.join(CHAT_IMPORT_RECORD);
    private_if_present(&path)?;
    fs::remove_file(path)?;
    File::open(&layout.directory)?.sync_all()?;
    Ok(())
}

/// Read only enough untrusted identity to derive the installation's layout.
/// The caller must still validate it with `read` before using its authority.
pub(super) fn candidate(paths: &RuntimePaths) -> ServiceResult<Manifest> {
    Ok(serde_json::from_slice(&read_private(
        &paths.config.join("service/owner.json"),
        MAX_MANIFEST_BYTES,
    )?)?)
}

pub(super) fn save(layout: &Layout, manifest: &Manifest) -> ServiceResult<()> {
    let bytes = serde_json::to_vec(manifest)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ServiceError::Invalid(
            "service manifest exceeds size limit".into(),
        ));
    }
    atomic_write(&layout.manifest, &bytes, false)
}

pub(super) fn check_registration(layout: &Layout, manifest: &Manifest) -> ServiceResult<()> {
    let found = registration_file(layout, &manifest.current, None)?;
    if (found == RegistrationFile::Current) != manifest.current.installed {
        return Err(ServiceError::Ownership(
            "service registration presence differs from its manifest".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RegistrationFile {
    Missing,
    Current,
    Previous,
}

/// An interrupted installation can leave either recorded registration in
/// place. Reject every other file before calling a service manager.
pub(super) fn registration_file(
    layout: &Layout,
    current: &Registration,
    previous: Option<&Registration>,
) -> ServiceResult<RegistrationFile> {
    let actual = match read_private(&layout.identity.registration, 128 * 1024) {
        Ok(actual) => actual,
        Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RegistrationFile::Missing);
        }
        Err(error) => return Err(error),
    };
    let matches = |registration: &Registration| {
        registration.installed && actual == registration.contents.as_bytes()
    };
    if matches(current) {
        Ok(RegistrationFile::Current)
    } else if previous.is_some_and(matches) {
        Ok(RegistrationFile::Previous)
    } else {
        Err(ServiceError::Ownership(
            "service registration was changed outside this installation".into(),
        ))
    }
}

pub(super) fn activate_file(
    layout: &Layout,
    registration: &Registration,
    create_new: bool,
) -> ServiceResult<()> {
    atomic_write(
        &layout.identity.registration,
        registration.contents.as_bytes(),
        create_new,
    )
}

pub(super) fn remove_registration(layout: &Layout, manifest: &Manifest) -> ServiceResult<()> {
    if registration_file(layout, &manifest.current, None)? == RegistrationFile::Current {
        fs::remove_file(&layout.identity.registration)?;
    }
    File::open(
        layout
            .identity
            .registration
            .parent()
            .expect("registration parent"),
    )?
    .sync_all()?;
    Ok(())
}

pub(super) fn remove_manifest(layout: &Layout) -> ServiceResult<()> {
    private_if_present(&layout.manifest)?;
    fs::remove_file(&layout.manifest)?;
    File::open(&layout.directory)?.sync_all()?;
    Ok(())
}

pub(super) fn prepare_logs(layout: &Layout) -> ServiceResult<()> {
    for path in [&layout.stdout, &layout.stderr] {
        private_if_present(path)?;
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)?
            .sync_all()?;
    }
    File::open(layout.stdout.parent().expect("log parent"))?.sync_all()?;
    Ok(())
}

pub(super) fn executable(path: &Path) -> ServiceResult<PathBuf> {
    if !path.is_absolute() {
        return Err(ServiceError::Invalid(
            "service executable must be absolute".into(),
        ));
    }
    let path = fs::canonicalize(path)?;
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(ServiceError::Invalid(
            "service executable must be an executable regular file".into(),
        ));
    }
    Ok(path)
}

/// Keep the service executable independent of a build tree or later CLI update.
/// A generation is addressed by its bytes and retained for registration rollback.
pub(super) fn stage_executable(layout: &Layout, source: &Path) -> ServiceResult<PathBuf> {
    stage_executable_with_digest(layout, source, None)
}

pub(super) fn stage_executable_with_digest(
    layout: &Layout,
    source: &Path,
    expected_digest: Option<&str>,
) -> ServiceResult<PathBuf> {
    if let Some(digest) = expected_digest {
        validate_digest(digest)?;
    }
    let source = executable(source)?;
    let mut source =
        File::from(rustix::fs::open(&source, READ_FLAGS, Mode::empty()).map_err(io::Error::from)?);
    let before = source.metadata()?;
    if !before.is_file()
        || before.mode() & 0o111 == 0
        || before.len() == 0
        || before.len() > MAX_EXECUTABLE_BYTES
    {
        return Err(ServiceError::Invalid(
            "service executable is empty, too large, or not an executable regular file".into(),
        ));
    }
    let bin = layout.directory.join("bin");
    create_directory(&bin, true)?;
    let directory = File::from(
        rustix::fs::open(&bin, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
            .map_err(io::Error::from)?,
    );
    let temporary = format!(".strapon-executable-{}.tmp", CommandId::new());
    let mut target = File::from(
        rustix::fs::openat(
            &directory,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_bits_retain(0o700),
        )
        .map_err(io::Error::from)?,
    );
    let result = (|| {
        let (digest, length) = copy_and_hash(&mut source, &mut target)?;
        if length != before.len() || !same_contents(&before, &source.metadata()?) {
            return Err(ServiceError::Invalid(
                "service executable changed while it was being copied".into(),
            ));
        }
        if expected_digest.is_some_and(|expected| expected != digest) {
            return Err(ServiceError::Invalid(
                "service executable SHA-256 differs from the approved candidate".into(),
            ));
        }
        target.set_permissions(fs::Permissions::from_mode(0o700))?;
        target.sync_all()?;
        let generation = bin.join(&digest);
        create_directory(&generation, true)?;
        let generation_directory = File::from(
            rustix::fs::open(&generation, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?,
        );
        let path = generation.join(layout.name.as_str());
        match rustix::fs::renameat_with(
            &directory,
            temporary.as_str(),
            &generation_directory,
            layout.name.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => {
                let mut existing = open_private(&path)?;
                let existing_metadata = existing.metadata()?;
                if existing_metadata.mode() & 0o777 != 0o700 {
                    return Err(ServiceError::Ownership(
                        "staged service executable permissions differ".into(),
                    ));
                }
                let (existing_digest, existing_length) =
                    copy_and_hash(&mut existing, &mut io::sink())?;
                if existing_digest != digest
                    || existing_length != length
                    || !same_contents(&existing_metadata, &existing.metadata()?)
                {
                    return Err(ServiceError::Ownership(
                        "staged service executable contents differ".into(),
                    ));
                }
                existing.sync_all()?;
                rustix::fs::unlinkat(&directory, temporary.as_str(), AtFlags::empty())
                    .map_err(io::Error::from)?;
            }
            Err(error) => return Err(io::Error::from(error).into()),
        }
        generation_directory.sync_all()?;
        directory.sync_all()?;
        Ok(fs::canonicalize(path)?)
    })();
    if result.is_err() {
        let _ = rustix::fs::unlinkat(&directory, temporary.as_str(), AtFlags::empty());
    }
    result
}

pub(super) fn verify_staged_executable(layout: &Layout, digest: &str) -> ServiceResult<PathBuf> {
    validate_digest(digest)?;
    let bin = layout.directory.join("bin");
    owned_directory(&bin, true)?;
    let generation = bin.join(digest);
    owned_directory(&generation, true)?;
    let path = layout.generation_executable(digest);
    let mut file = open_private(&path)?;
    let before = file.metadata()?;
    if before.mode() & 0o777 != 0o700 || before.len() == 0 {
        return Err(ServiceError::Ownership(
            "staged service executable permissions or size differ".into(),
        ));
    }
    let (actual, length) = copy_and_hash(&mut file, &mut io::sink())?;
    if actual != digest
        || length != before.len()
        || !same_contents(&before, &file.metadata()?)
        || !same_contents(&before, &fs::symlink_metadata(&path)?)
    {
        return Err(ServiceError::Ownership(
            "staged service executable contents differ".into(),
        ));
    }
    Ok(path)
}

/// Recovery uses the running candidate's own journal preflight. Check that a
/// private copy of the candidate was invoked, including when outside the store.
pub(super) fn verify_recovery_cli(path: &Path, expected: &str) -> ServiceResult<()> {
    verify_open_executable(open_private(path)?, expected, None)
}

pub(super) fn verify_launcher(path: &Path, expected: &str) -> ServiceResult<()> {
    let file =
        File::from(rustix::fs::open(path, READ_FLAGS, Mode::empty()).map_err(io::Error::from)?);
    verify_open_executable(file, expected, None)
}

/// Compare the open executable we actually hash with the process image.
/// A replacement at the same pathname must never attest the previous inode.
pub(super) fn verify_process(path: &Path, digest: &str, pid: u32) -> ServiceResult<()> {
    let executable = format!("/proc/{pid}/exe");
    let image = fs::metadata(&executable)?;
    verify_open_executable(open_private(path)?, digest, Some(&image))?;
    if !same_contents(&image, &fs::metadata(&executable)?)
        || !same_contents(&image, &fs::metadata(path)?)
    {
        return Err(ServiceError::Ownership(
            "the running executable changed during verification".into(),
        ));
    }
    Ok(())
}

fn verify_open_executable(
    mut file: File,
    expected: &str,
    image: Option<&Metadata>,
) -> ServiceResult<()> {
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != rustix::process::geteuid().as_raw()
        || before.mode() & 0o022 != 0
    {
        return Err(ServiceError::Ownership(
            "untrusted update executable".into(),
        ));
    }
    let (digest, length) = copy_and_hash(&mut file, &mut io::sink())?;
    if image.is_some_and(|image| image.dev() != before.dev() || image.ino() != before.ino())
        || before.mode() & 0o111 == 0
        || digest != expected
        || length != before.len()
        || !same_contents(&before, &file.metadata()?)
    {
        return Err(ServiceError::Ownership(
            "the update executable differs from the approved generation".into(),
        ));
    }
    Ok(())
}

fn validate_digest(digest: &str) -> ServiceResult<()> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(ServiceError::Invalid(
            "expected a lowercase SHA-256 digest".into(),
        ))
    }
}

fn copy_and_hash(reader: &mut impl Read, writer: &mut impl Write) -> ServiceResult<(String, u64)> {
    let mut digest = Sha256::new();
    let mut length = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        length += count as u64;
        if length > MAX_EXECUTABLE_BYTES {
            return Err(ServiceError::Invalid(
                "service executable exceeds its size limit".into(),
            ));
        }
        writer.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
    }
    Ok((hex(&digest.finalize()), length))
}

fn same_contents(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.len() == second.len()
        && first.mode() == second.mode()
        && first.uid() == second.uid()
        && first.nlink() == second.nlink()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
        && first.ctime() == second.ctime()
        && first.ctime_nsec() == second.ctime_nsec()
}

fn create_directory(path: &Path, private: bool) -> ServiceResult<()> {
    create_directory_with_sync(path, private, &mut |directory| {
        File::open(directory)?.sync_all()
    })
}

fn create_directory_with_sync(
    path: &Path,
    private: bool,
    sync_directory: &mut impl FnMut(&Path) -> io::Result<()>,
) -> ServiceResult<()> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match fs::metadata(existing) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(ServiceError::Ownership(
                    "service directory path is occupied by another resource".into(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing);
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    // Retrying after a crash must persist the deepest existing ancestor before
    // creating descendants. A previous attempt may have stopped after mkdir.
    if let Some(parent) = existing.parent() {
        sync_directory(parent)?;
    }
    for directory in missing.into_iter().rev() {
        match fs::DirBuilder::new()
            .mode(if private { 0o700 } else { 0o755 })
            .create(directory)
        {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                owned_directory(directory, private)?
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(parent) = directory.parent() {
            sync_directory(parent)?;
        }
    }
    owned_directory(path, private)?;
    sync_directory(path)?;
    Ok(())
}

pub(super) fn owned_directory(path: &Path, private: bool) -> ServiceResult<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || (private && metadata.permissions().mode() & 0o077 != 0)
    {
        return Err(ServiceError::Ownership(
            "service directory ownership or permissions differ".into(),
        ));
    }
    Ok(())
}

fn private_if_present(path: &Path) -> ServiceResult<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(metadata) => private_metadata(&metadata),
    }
}

fn private_metadata(metadata: &Metadata) -> ServiceResult<()> {
    if metadata.is_file()
        && metadata.nlink() == 1
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.permissions().mode() & 0o077 == 0
    {
        Ok(())
    } else {
        Err(ServiceError::Ownership(
            "service file is not a private regular file owned by this user".into(),
        ))
    }
}

pub(super) fn open_private(path: &Path) -> ServiceResult<File> {
    private_if_present(path)?;
    let file =
        File::from(rustix::fs::open(path, READ_FLAGS, Mode::empty()).map_err(io::Error::from)?);
    private_metadata(&file.metadata()?)?;
    Ok(file)
}

pub(super) fn read_private(path: &Path, limit: usize) -> ServiceResult<Vec<u8>> {
    let file = open_private(path)?;
    if file.metadata()?.len() > limit as u64 {
        return Err(ServiceError::Ownership(
            "service file exceeds its size limit".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(ServiceError::Ownership(
            "service file exceeds its size limit".into(),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
std::thread_local! {
    pub(super) static FAIL_SYNC:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
}

pub(super) fn sync_registration(layout: &Layout, manifest: &Manifest) -> ServiceResult<()> {
    check_registration(layout, manifest)?;
    let parent = layout
        .identity
        .registration
        .parent()
        .ok_or_else(|| ServiceError::Invalid("missing unit directory".into()))?;
    let directory = File::from(
        rustix::fs::open(parent, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
            .map_err(io::Error::from)?,
    );
    #[cfg(test)]
    if FAIL_SYNC.replace(false) {
        return Err(io::Error::other("interrupted registration sync").into());
    }
    directory.sync_all()?;
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8], create_new: bool) -> ServiceResult<()> {
    if !create_new {
        private_if_present(path)?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| ServiceError::Invalid("service file needs a parent".into()))?;
    let directory = File::from(
        rustix::fs::open(parent, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
            .map_err(io::Error::from)?,
    );
    let name = path
        .file_name()
        .ok_or_else(|| ServiceError::Invalid("service file needs a name".into()))?;
    let temporary = format!(".strapon-service-{}.tmp", CommandId::new());
    let result = (|| {
        let mut file = File::from(
            rustix::fs::openat(
                &directory,
                temporary.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::from_bits_retain(0o600),
            )
            .map_err(io::Error::from)?,
        );
        file.write_all(bytes)?;
        file.sync_all()?;
        if create_new {
            // A single atomic rename cannot leave a published two-link file
            // if the installer dies between publication and temporary cleanup.
            rustix::fs::renameat_with(
                &directory,
                temporary.as_str(),
                &directory,
                name,
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
        } else {
            rustix::fs::renameat(&directory, temporary.as_str(), &directory, name)
                .map_err(io::Error::from)?;
        }
        directory.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = rustix::fs::unlinkat(&directory, temporary.as_str(), AtFlags::empty());
    }
    result
}

pub(super) fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
#[test]
fn equal_bytes_at_another_inode_cannot_verify_the_process() {
    let root = tempfile::tempdir().unwrap();
    let original = root.path().join("original");
    let replacement = root.path().join("replacement");
    for path in [&original, &replacement] {
        fs::write(path, b"same executable").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let image = fs::metadata(&original).unwrap();
    let digest = hash(b"same executable");
    verify_open_executable(open_private(&original).unwrap(), &digest, Some(&image)).unwrap();
    assert!(
        verify_open_executable(open_private(&replacement).unwrap(), &digest, Some(&image)).is_err()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn layout(root: &Path) -> Layout {
        let directory = root.join("config/service");
        create_directory(&directory, true).unwrap();
        Layout {
            name: InstallationName::Strapon,
            identity: Identity {
                service_id: "io.strapon.daemon.fixture".into(),
                platform: ServicePlatform::Systemd,
                uid: rustix::process::geteuid().as_raw(),
                state: root.join("state"),
                config: root.join("config"),
                home: root.to_owned(),
                registration: root.join("fixture.service"),
            },
            manifest: directory.join("owner.json"),
            directory,
            stdout: root.join("stdout.log"),
            stderr: root.join("stderr.log"),
        }
    }

    fn manifest(layout: &Layout) -> Manifest {
        let contents = "owned service registration\n".to_owned();
        Manifest {
            application: "strapon".into(),
            version: 1,
            drained_generation: None,
            identity: layout.identity.clone(),
            generation: 1,
            current: Registration {
                executable: "/bin/true".into(),
                digest: hash(contents.as_bytes()),
                contents,
                installed: true,
                enabled: false,
                inhibited: true,
            },
            previous: None,
            pending: None,
            shutdown_ticket: None,
            operation_before: None,
        }
    }

    fn write_executable(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn no_replace_publication_has_one_link_and_preserves_foreign_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("owned.service");
        atomic_write(&path, b"first", true).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().nlink(), 1);
        assert_eq!(read_private(&path, 5).unwrap(), b"first");
        assert!(
            matches!(atomic_write(&path, b"replacement", true), Err(ServiceError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn private_reads_reject_links_public_permissions_and_non_regular_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        atomic_write(&path, b"private", true).unwrap();
        let symbolic = root.path().join("symbolic");
        symlink(&path, &symbolic).unwrap();
        assert!(matches!(
            read_private(&symbolic, 16),
            Err(ServiceError::Ownership(_))
        ));
        let hard = root.path().join("hard");
        fs::hard_link(&path, &hard).unwrap();
        assert!(matches!(
            read_private(&hard, 16),
            Err(ServiceError::Ownership(_))
        ));
        fs::remove_file(&hard).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_private(&path, 16),
            Err(ServiceError::Ownership(_))
        ));
        assert!(matches!(
            read_private(root.path(), 16),
            Err(ServiceError::Ownership(_))
        ));
    }

    #[test]
    fn candidate_rejects_oversized_or_linked_manifest_before_parsing() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let paths = RuntimePaths {
            remote: false,
            launch: Default::default(),
            state: layout.identity.state.clone(),
            config: layout.identity.config.clone(),
        };
        let expected = manifest(&layout);
        save(&layout, &expected).unwrap();
        assert_eq!(candidate(&paths).unwrap(), expected);
        let file = OpenOptions::new()
            .write(true)
            .open(&layout.manifest)
            .unwrap();
        file.set_len(MAX_MANIFEST_BYTES as u64 + 1).unwrap();
        assert!(matches!(candidate(&paths), Err(ServiceError::Ownership(_))));
        fs::remove_file(&layout.manifest).unwrap();
        symlink(root.path().join("missing"), &layout.manifest).unwrap();
        assert!(matches!(candidate(&paths), Err(ServiceError::Ownership(_))));
        assert!(matches!(read(&layout), Err(ServiceError::Ownership(_))));
    }

    #[test]
    fn creates_and_persists_each_registration_ancestor_in_order() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join(".config");
        let second = first.join("systemd");
        let leaf = second.join("user");
        let mut synchronized = Vec::new();
        create_directory_with_sync(&leaf, false, &mut |directory| {
            synchronized.push(directory.to_owned());
            if directory == root.path().parent().unwrap() {
                assert!(!first.exists());
            }
            if directory == root.path() {
                assert!(first.is_dir());
                assert!(!second.exists());
            }
            if directory == first {
                assert!(second.is_dir());
                assert!(!leaf.exists());
            }
            if directory == second {
                assert!(leaf.is_dir());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            synchronized,
            [
                root.path().parent().unwrap(),
                root.path(),
                &first,
                &second,
                &leaf
            ]
        );
    }

    #[test]
    fn every_interrupted_directory_barrier_is_retried() {
        for failure in 0..5 {
            let root = tempfile::tempdir().unwrap();
            let first = root.path().join(".config");
            let second = first.join("systemd");
            let leaf = second.join("user");
            let mut count = 0;
            let mut failed_path = PathBuf::new();
            let result = create_directory_with_sync(&leaf, true, &mut |directory| {
                let current = count;
                count += 1;
                if current == failure {
                    failed_path = directory.to_owned();
                    Err(io::Error::other("injected directory fsync failure"))
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            let mut retry = Vec::new();
            create_directory_with_sync(&leaf, true, &mut |directory| {
                retry.push(directory.to_owned());
                Ok(())
            })
            .unwrap();
            assert!(
                retry.contains(&failed_path),
                "barrier {failure} was not retried"
            );
            if failure < 4 {
                assert_eq!(retry[0], failed_path);
            }
            for directory in [&first, &second, &leaf] {
                assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o700);
            }
        }
    }

    #[test]
    fn staged_generations_survive_source_changes_and_are_reused() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let source = root.path().join("build-output");
        write_executable(&source, b"first executable generation");
        let first = stage_executable(&layout, &source).unwrap();
        assert_eq!(
            first.parent().unwrap().file_name().unwrap(),
            hash(b"first executable generation").as_str()
        );
        assert_eq!(stage_executable(&layout, &source).unwrap(), first);
        assert_eq!(fs::metadata(&first).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&first).unwrap().nlink(), 1);
        write_executable(&source, b"second executable generation");
        let second = stage_executable(&layout, &source).unwrap();
        assert_ne!(second, first);
        fs::remove_file(source).unwrap();
        assert_eq!(fs::read(first).unwrap(), b"first executable generation");
        assert_eq!(fs::read(second).unwrap(), b"second executable generation");
    }

    #[test]
    fn staging_rejects_modified_generation_without_overwriting_it() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let source = root.path().join("build-output");
        write_executable(&source, b"original executable");
        let staged = stage_executable(&layout, &source).unwrap();
        fs::write(&staged, b"changed by somebody else").unwrap();
        assert!(matches!(
            stage_executable(&layout, &source),
            Err(ServiceError::Ownership(_))
        ));
        assert_eq!(fs::read(&staged).unwrap(), b"changed by somebody else");
        let entries: Vec<_> = fs::read_dir(layout.directory.join("bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            1,
            "failed copies must remove their own temporary"
        );
    }

    #[test]
    fn staging_rejects_empty_and_oversized_sources_without_copying() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let source = root.path().join("build-output");
        write_executable(&source, b"");
        assert!(matches!(
            stage_executable(&layout, &source),
            Err(ServiceError::Invalid(_))
        ));
        OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(MAX_EXECUTABLE_BYTES + 1)
            .unwrap();
        assert!(matches!(
            stage_executable(&layout, &source),
            Err(ServiceError::Invalid(_))
        ));
        assert!(!layout.directory.join("bin").exists());
    }
    #[test]
    fn operation_lock_releases_even_if_the_file_description_is_still_open() {
        let root = tempfile::tempdir().unwrap();
        let layout = layout(root.path());
        let held = lock(&layout).unwrap();
        let duplicate = held.file.try_clone().unwrap();
        assert!(matches!(lock(&layout), Err(ServiceError::Busy(_))));

        drop(held);
        // Keep the duplicate alive across reacquisition, like a forked child
        // that has not yet reached exec and closed its inherited descriptor.
        let reacquired = lock(&layout);
        drop(duplicate);
        reacquired.unwrap();
    }
}
