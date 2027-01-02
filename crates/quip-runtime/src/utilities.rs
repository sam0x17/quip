//! Private fallback commands for shells. Install missing commands independently
//! and append their verified directories after the user's own search path.

mod pins;
#[cfg(test)]
mod tests;

use crate::settings::filesystem::{Directory, FileKey};
use flate2::read::GzDecoder;
use pins::Tool;
use quip_models::download::{ArtifactManifest, DownloadCancellation, DownloadOptions, Downloader};
use rustix::fs::{Access, Mode, OFlags, RenameFlags};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

const MAX_TAR_BYTES: u64 = 8 * 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Quip utility installation",
    )
}

fn private(path: &Path) -> io::Result<Directory> {
    if !path.is_absolute() || path.components().any(|p| p == Component::ParentDir) {
        return Err(invalid());
    }
    // Strip trailing slashes and dots before the no-follow open.
    let path = path.components().collect::<PathBuf>();
    let dir = Directory::open(&path)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    env::join_paths([dir.path()]).map_err(io::Error::other)?;
    Ok(dir)
}

fn generation(tool: Tool) -> String {
    format!("utilities-{}-{}", tool.name, tool.sha256)
}

// Nothing else may appear on PATH alongside this executable. Its private file
// identity and change time must still match the post-verification receipt.
fn receipt(bin: &Directory, tool: Tool) -> io::Result<Vec<u8>> {
    for entry in fs::read_dir(bin.path())? {
        if entry?.file_name() != tool.name {
            return Err(invalid());
        }
    }
    let (key, _) = bin
        .read_unless(tool.name, 0, |_| true)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    if key.size != tool.bytes {
        return Err(invalid());
    }
    rustix::fs::accessat(
        bin.descriptor(),
        tool.name,
        Access::EXEC_OK,
        rustix::fs::AtFlags::empty(),
    )?;
    Ok(serde_json::to_vec(&key)?)
}

fn generation_dir(state: &Directory, tool: Tool) -> io::Result<Option<Directory>> {
    state
        .child(&generation(tool), false)
        .map_err(io::Error::other)
}

fn installed(state: &Directory, tool: Tool) -> io::Result<Option<PathBuf>> {
    generation_dir(state, tool)?
        .map(|root| check_installation(&root, tool, None))
        .transpose()
}

fn check_installation(
    root: &Directory,
    tool: Tool,
    setup: Option<&DownloadCancellation>,
) -> io::Result<PathBuf> {
    let bin = root
        .child("bin", false)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let expected = root
        .read("receipt.json", 2048)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let current = receipt(&bin, tool)?;
    if current != expected {
        // An identical copy has a different file identity. Only setup may
        // renew a recognized receipt, after checking the pinned bytes again.
        let cancel = setup.ok_or_else(invalid)?;
        check_cancelled(cancel)?;
        let old: FileKey = serde_json::from_slice(&expected)?;
        if old.size != tool.bytes
            || serde_json::to_vec(&old)? != expected
            || root
                .read("NOTICE", tool.notice.len())
                .map_err(io::Error::other)?
                .as_deref()
                != Some(tool.notice)
        {
            return Err(invalid());
        }
        verify_copy(&bin, tool, &current)?;
        check_cancelled(cancel)?;
        root.write("receipt.json", &current, || {
            check_cancelled(cancel)?;
            let saved = root.read("receipt.json", 2048)?.ok_or_else(invalid)?;
            // A peer may already have renewed the same receipt.
            if (saved != expected && saved != current) || receipt(&bin, tool)? != current {
                return Err(invalid().into());
            }
            Ok(())
        })
        .map_err(io::Error::other)?;
    }
    Ok(bin.path().to_owned())
}

// The key and bytes come from one open file. A replacement during verification
// must never inherit the check performed on its predecessor.
fn verify_copy(bin: &Directory, tool: Tool, current: &[u8]) -> io::Result<()> {
    let mode = fs::symlink_metadata(bin.path().join(tool.name))?
        .permissions()
        .mode();
    if !matches!(mode & 0o7777, 0o500 | 0o700) {
        return Err(invalid());
    }
    let Some((key, Some(bytes))) = bin
        .read_unless(tool.name, tool.bytes as usize, |_| false)
        .map_err(io::Error::other)?
    else {
        return Err(invalid());
    };
    if serde_json::to_vec(&key)? != current || digest(&bytes) != tool.sha256 {
        return Err(invalid());
    }
    Ok(())
}

/// Return the valid directories to append to PATH, in command order. Never
/// create, download or hash executables during a shell launch.
pub fn bin_dirs(state_dir: &Path) -> Vec<PathBuf> {
    let Some(pins) = pins::host() else {
        return Vec::new();
    };
    directories(state_dir, pins)
}

fn directories(state_dir: &Path, pins: &[Tool; 2]) -> Vec<PathBuf> {
    let Ok(state) = private(state_dir) else {
        return Vec::new();
    };
    pins.iter()
        .filter_map(|&tool| installed(&state, tool).ok().flatten())
        .collect()
}

fn on_path(path: &OsStr, name: &str) -> bool {
    env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .any(|dir| {
            let file = dir.join(name);
            file.is_file() && rustix::fs::access(file, Access::EXEC_OK).is_ok()
        })
}

/// Provision missing ripgrep and jq executables under an existing private
/// Quip state directory. If one fails, the other can still be installed.
/// Other platforms keep their normal PATH unchanged.
pub async fn provision(state_dir: &Path, cancel: &DownloadCancellation) -> io::Result<()> {
    let Some(pins) = pins::host() else {
        return Ok(());
    };
    let path = env::var_os("PATH").unwrap_or_default();
    install(state_dir, &path, pins, cancel).await
}

/// Capture a Git update at managed readiness. The updater itself can be an
/// older binary. Run the returned work separately so the updater can finish.
pub fn ripgrep_after_update(
    paths: &crate::RuntimePaths,
    executable: &Path,
    follows_main: fn(&Path) -> io::Result<bool>,
) -> Option<impl Future<Output = io::Result<()>> + Send + use<>> {
    activation_install(
        paths,
        executable,
        crate::build_identity().commit()?,
        env::var_os("PATH").unwrap_or_default(),
        pins::host()?[0],
        follows_main,
    )
}

fn activation_install(
    paths: &crate::RuntimePaths,
    executable: &Path,
    revision: &str,
    path: std::ffi::OsString,
    tool: Tool,
    follows_main: fn(&Path) -> io::Result<bool>,
) -> Option<impl Future<Output = io::Result<()>> + Send + use<>> {
    let activation = crate::update_queue::SourceActivation::capture(paths, executable, revision)?;
    let state = paths.state.clone();
    Some(async move {
        if let Some(launcher) = activation.published().await
            && tokio::task::spawn_blocking(move || follows_main(&launcher))
                .await
                .is_ok_and(|result| matches!(result, Ok(true)))
        {
            install_one(&state, &path, tool, &DownloadCancellation::new()).await?;
        }
        Ok(())
    })
}

fn check_cancelled(cancel: &DownloadCancellation) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "utility installation cancelled",
        ));
    }
    Ok(())
}

async fn install(
    state_dir: &Path,
    path: &OsStr,
    pins: &[Tool; 2],
    cancel: &DownloadCancellation,
) -> io::Result<()> {
    // Wait for both independent downloads, even when one fails. Their time
    // limits run concurrently and a caller cancellation reaches both.
    let (rg, jq) = tokio::join!(
        install_one(state_dir, path, pins[0], cancel),
        install_one(state_dir, path, pins[1], cancel),
    );
    check_cancelled(cancel)?;
    rg.and(jq)
}

async fn install_one(
    state_dir: &Path,
    path: &OsStr,
    tool: Tool,
    cancel: &DownloadCancellation,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    if on_path(path, tool.name) {
        return Ok(());
    }
    let state = private(state_dir)?;
    let worker = cancel.child_token();
    let _stop_on_drop = worker.clone().drop_guard();
    if let Some(root) = generation_dir(&state, tool)? {
        return tokio::task::spawn_blocking(move || {
            check_installation(&root, tool, Some(&worker)).map(|_| ())
        })
        .await
        .map_err(io::Error::other)?;
    }
    let artifact = tool.artifact().map_err(io::Error::other)?;
    let manifest =
        ArtifactManifest::new(generation(tool), vec![artifact]).map_err(io::Error::other)?;
    let temporary = tempfile::Builder::new()
        .prefix(".utilities-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(state.path())?;
    let stage = private(temporary.path())?;
    let downloader = Downloader::new(DownloadOptions::default()).map_err(io::Error::other)?;
    {
        let transfer = downloader.download(&manifest, stage.path(), &worker, |_| {});
        tokio::pin!(transfer);
        let outcome = tokio::time::timeout(Duration::from_secs(45), &mut transfer).await;
        let Ok(result) = outcome else {
            // Let the downloader close its files before removing the stage.
            worker.cancel();
            let _ = transfer.await;
            return Err(io::ErrorKind::TimedOut.into());
        };
        check_cancelled(cancel)?;
        result.map_err(io::Error::other)?;
    }
    tokio::task::spawn_blocking(move || {
        let _cleanup = temporary;
        publish(&state, &stage, tool, &worker)
    })
    .await
    .map_err(io::Error::other)?
}

fn publish(
    state: &Directory,
    stage: &Directory,
    tool: Tool,
    cancel: &DownloadCancellation,
) -> io::Result<()> {
    check_cancelled(cancel)?;
    rustix::fs::mkdirat(stage.descriptor(), "ready", Mode::from_bits_retain(0o700))?;
    let ready = stage
        .child("ready", false)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let bin = ready
        .child("bin", true)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let max = tool.archive.map_or(tool.bytes, |archive| archive.bytes);
    let asset = stage
        .read(tool.name, max as usize)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let bytes = extract(tool, asset)?;
    if bytes.len() as u64 != tool.bytes || digest(&bytes) != tool.sha256 {
        return Err(invalid());
    }
    check_cancelled(cancel)?;
    let mut file = File::from(rustix::fs::openat(
        bin.descriptor(),
        tool.name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_retain(0o700),
    )?);
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    drop(bytes);
    bin.descriptor().sync_all()?;
    ready
        .write("NOTICE", tool.notice, || Ok(()))
        .map_err(io::Error::other)?;
    let current = receipt(&bin, tool)?;
    verify_copy(&bin, tool, &current)?;
    ready
        .write("receipt.json", &current, || Ok(()))
        .map_err(io::Error::other)?;
    check_cancelled(cancel)?;
    // A concurrent setup may have published the same generation first.
    if let Err(error) = rustix::fs::renameat_with(
        stage.descriptor(),
        "ready",
        state.descriptor(),
        generation(tool),
        RenameFlags::NOREPLACE,
    ) && (error != rustix::io::Errno::EXIST || installed(state, tool)?.is_none())
    {
        return Err(error.into());
    }
    state.descriptor().sync_all()
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn extract(tool: Tool, asset: Vec<u8>) -> io::Result<Vec<u8>> {
    let Some(archive) = tool.archive else {
        return Ok(asset);
    };
    // Both releases use short, literal member names. Read raw headers so
    // extensions (including sparse files) cannot expand into unbounded data.
    let mut tar = tar::Archive::new(GzDecoder::new(&asset[..]).take(MAX_TAR_BYTES));
    let mut found = None;
    for (index, entry) in tar.entries()?.raw(true).enumerate() {
        if index >= 64 {
            return Err(invalid());
        }
        let mut entry = entry?;
        if entry.path_bytes().as_ref() != archive.member.as_bytes() {
            continue;
        }
        if found.is_some() || !entry.header().entry_type().is_file() || entry.size() != tool.bytes {
            return Err(invalid());
        }
        let mut bytes = vec![0; tool.bytes as usize];
        entry.read_exact(&mut bytes)?;
        found = Some(bytes);
    }
    if tar.into_inner().limit() == 0 {
        return Err(invalid());
    }
    found.ok_or_else(invalid)
}
