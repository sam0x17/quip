//! Read-only model storage diagnostics. Check weight identities and only
//! hash the small set of reviewed repository code files.

use super::*;
use crate::models::{read_jobs, storage};
#[cfg(target_os = "linux")]
use platform_weights::LlamaWeightsError as VerificationError;
#[cfg(not(target_os = "linux"))]
use platform_weights::OmlxError as VerificationError;

/// A storage finding for `quip doctor`.
#[derive(Debug)]
pub enum StoreCheck {
    Verified(String),
    Notice(String),
    Failed(String),
}

fn bytes(path: &Path, partials: bool) -> io::Result<u64> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::other("expected a directory, not a link"));
    }
    let mut size = 0u64;
    for entry in fs::read_dir(path)? {
        let item = entry?;
        if partials
            && item
                .path()
                .extension()
                .is_none_or(|extension| extension != "part")
        {
            continue;
        }
        let metadata = fs::symlink_metadata(item.path())?;
        if metadata.is_file() {
            size = size.saturating_add(metadata.len());
        }
    }
    Ok(size)
}

fn leftovers(checks: &mut Vec<StoreCheck>, path: &Path, id: &str, partials: bool) {
    let kind = if partials {
        "partial downloads"
    } else {
        "trash"
    };
    match bytes(path, partials) {
        Ok(0) => {}
        Ok(size) => checks.push(StoreCheck::Notice(format!(
            "{id} has {} in {kind}.",
            human_bytes(size)
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => checks.push(StoreCheck::Notice(format!(
            "Cannot inspect {id} {kind}: {error}."
        ))),
    }
}

/// A default repair must leave a different installation intact, even if
/// its weights file has disappeared and only its receipt remains.
fn separate_download(config: &Path, entry: &CatalogEntry, path: &Path) -> Option<String> {
    let reason = storage::check_default_download(config, entry, path).err()?;
    Some(format!(
        "Cannot download here because {reason}. To install {} elsewhere, run quip model download {} --destination DIRECTORY.",
        storage::model_name(entry),
        entry.id
    ))
}

/// Inspect every curated store, including a receipt whose directory has
/// disappeared, without adopting anything or changing a download.
pub fn inspect(paths: &RuntimePaths) -> Vec<StoreCheck> {
    let config = &paths.config;
    let mut checks = Vec::new();
    let Ok(saved) = SettingsStore::open(config).and_then(|store| settings(&store)) else {
        return vec![StoreCheck::Notice(
            "Model storage is unavailable until the settings can be read.".into(),
        )];
    };
    let Ok(Some(records)) = Directory::open(config) else {
        return checks;
    };
    let jobs = read_jobs(&paths.state).unwrap_or_default();
    let root = ModelStorage {
        directory: saved.model_storage.directory.clone(),
        ..Default::default()
    };
    for entry in MODEL_CATALOG {
        let id = entry.id;
        let Ok(path) = saved.model_storage.destination(config, id) else {
            checks.push(StoreCheck::Failed(format!(
                "The model directory for {id} cannot be resolved."
            )));
            continue;
        };
        let canonical = existing_location(&path).unwrap_or_else(|_| path.clone());
        if !matches!(
            records.read(&Retirement::pending(id, &canonical), 65536),
            Ok(None)
        ) {
            checks.push(StoreCheck::Notice(format!(
                "{id} has an unfinished removal. Quip will retry on the next service start."
            )));
        }
        match weight_removal::registered(&records, id, &canonical) {
            Ok(true) => match platform_weights::ready_model_path(config, id, &path) {
                Ok(_) => checks.push(StoreCheck::Verified(format!(
                    "{id} matches its receipt and remote-code policy."
                ))),
                Err(reason) => {
                    let advice = separate_download(config, entry, &path).unwrap_or_else(|| {
                        if let VerificationError::Io(error) = &reason
                            && crate::engine::is_unpinned_entry(error)
                        {
                            format!(
                                "Check the directory for extra files. To install in an empty \
                                 directory, run quip model download {id} --destination DIRECTORY."
                            )
                        } else {
                            format!("Run quip model download {id} to repair it.")
                        }
                    });
                    checks.push(StoreCheck::Failed(format!(
                        "{id} failed verification: {reason}. {advice}"
                    )));
                }
            },
            Err(reason) => checks.push(StoreCheck::Failed(format!(
                "Cannot read the verification receipt for {id}: {reason}."
            ))),
            Ok(false) if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) => {
                if let Some(advice) = separate_download(config, entry, &path) {
                    checks.push(StoreCheck::Notice(format!(
                        "{id} has files without a verification receipt. {advice}"
                    )));
                } else if let Ok(size) = bytes(&path, false)
                    && size != 0
                {
                    checks.push(StoreCheck::Notice(format!(
                        "{id} has {} of files without a verification receipt.",
                        human_bytes(size)
                    )));
                }
            }
            Ok(false) => {}
        }
        if !jobs
            .iter()
            .any(|job| job.model == id && !job.phase.is_finished())
            && fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir())
        {
            leftovers(&mut checks, &path.join(STAGING), id, true);
        }
        if let Ok(location) = root.destination(config, id)
            && let Some(parent) = location.parent()
            && fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir())
        {
            let trash = parent.join(TRASH);
            match fs::symlink_metadata(&trash) {
                Ok(meta) if meta.is_dir() => leftovers(&mut checks, &trash.join(id), id, false),
                Ok(_) => checks.push(StoreCheck::Failed(
                    "The model trash path is not a directory. No files were followed.".into(),
                )),
                Err(_) => {}
            }
        }
    }
    checks
}
