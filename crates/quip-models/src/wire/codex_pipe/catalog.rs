//! The pure catalog (CP §4.4): the catalog the user's Codex uses, for the
//! models Quip lists, with the fields that would let Codex add tools, agents,
//! truncation or compaction of its own replaced.
//!
//! Every other field of an entry is kept as it was, so Codex still speaks
//! each model's request shape (Responses Lite and code-mode models among
//! them). The file is named by its content and written once per content,
//! owner-only, so threads with the same catalog share it; the daemon reads it
//! on `thread/start` through the `model_catalog_json` override. Each write of
//! a catalog already on disk only marks it used, and removes the catalogs no
//! write has used for [`CATALOG_RETENTION`]; a thread whose catalog went
//! missing writes it again before it starts ([`CatalogFile::restore`]).
//! Quip's own context estimate and compaction keep using the real catalog's
//! windows.
//!
//! The override is required: without it, or for a model the file doesn't
//! list, Codex falls back to its own catalog, which can wrap Quip's tools in
//! code mode, add agent tools, truncate tool results and pre-compact with a
//! request of its own. A pipe provider therefore takes a [`CatalogFile`],
//! which only [`PureCatalog::write`] makes, and runs only the models it lists.

use super::encode::ImageDetail;
use crate::{ErrorKind, ModelError, Result};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

/// Tells apart temporary files written at once by one process.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// How long a pure catalog, or a temporary file a write left behind, stays
/// on disk after a write last used it. A catalog changes only when Codex's
/// catalog or the listed models do, so the directory holds a few files.
pub const CATALOG_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The window the pure catalog gives every model, so that Codex never
/// pre-compacts: it would add a request once history passed 90% of the
/// window (CP §4.4). An overflow surfaces as `contextWindowExceeded`.
pub const PURE_CONTEXT_WINDOW: u64 = 10_000_000;

/// The tool-output byte limit Codex applies under the pure catalog: far
/// beyond any output Quip's own caps let through.
pub const PURE_TRUNCATION_BYTES: u64 = 1_000_000_000;

/// The pure catalog's entry for one model, from `entry`: the replaced fields
/// of CP §4.4's table, everything else as it was.
pub fn pure_entry(entry: &Map<String, Value>) -> Map<String, Value> {
    let mut entry = entry.clone();
    for (key, value) in [
        ("tool_mode", json!("direct")),
        ("multi_agent_version", json!("disabled")),
        ("experimental_supported_tools", json!([])),
        ("apply_patch_tool_type", Value::Null),
        (
            "truncation_policy",
            json!({"mode": "bytes", "limit": PURE_TRUNCATION_BYTES}),
        ),
        ("context_window", json!(PURE_CONTEXT_WINDOW)),
        ("max_context_window", json!(PURE_CONTEXT_WINDOW)),
        ("auto_compact_token_limit", Value::Null),
    ] {
        entry.insert(key.to_owned(), value);
    }
    entry
}

/// A pure catalog, as the bytes of `{"models": [...]}`.
#[derive(Clone, PartialEq, Eq)]
pub struct PureCatalog {
    bytes: Vec<u8>,
    name: String,
    /// The slugs of its entries, in order.
    models: Arc<[String]>,
    /// The slugs of the entries on the Responses Lite shape.
    lite: Arc<[String]>,
    /// The slugs of the entries that support original image detail.
    original_detail: Arc<[String]>,
}

impl std::fmt::Debug for PureCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PureCatalog")
            .field("name", &self.name)
            .field("models", &self.models.len())
            .finish()
    }
}

/// A pure catalog written to disk ([`PureCatalog::write`]): the file a
/// thread's `model_catalog_json` names, and the models it lists.
#[derive(Clone, PartialEq, Eq)]
pub struct CatalogFile {
    path: PathBuf,
    /// The contents, for [`Self::restore`].
    bytes: Arc<[u8]>,
    models: Arc<[String]>,
    lite: Arc<[String]>,
    original_detail: Arc<[String]>,
}

impl std::fmt::Debug for CatalogFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogFile")
            .field("path", &self.path)
            .field("models", &self.models.len())
            .finish()
    }
}

impl CatalogFile {
    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the file has an entry for `slug`.
    pub fn lists(&self, slug: &str) -> bool {
        self.models.iter().any(|model| model == slug)
    }

    /// Whether `slug`'s entry sets `use_responses_lite`: Codex then sends
    /// the model's tools as an `additional_tools` input item instead of the
    /// request's `tools` (CP §12.1).
    pub fn lite(&self, slug: &str) -> bool {
        self.lite.iter().any(|model| model == slug)
    }

    /// Whether `slug`'s entry sets `supports_image_detail_original`.
    pub fn original_detail(&self, slug: &str) -> bool {
        self.original_detail.iter().any(|model| model == slug)
    }

    /// The detail Codex prepares `slug`'s images at (CP §6.4).
    pub fn image_detail(&self, slug: &str) -> ImageDetail {
        ImageDetail::for_model(self.lite(slug), self.original_detail(slug))
    }

    /// How many models it lists.
    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// Writes the file again if it is gone, as after another Quip removed it
    /// unused for [`CATALOG_RETENTION`], so that a thread never starts on a
    /// `model_catalog_json` that names no file.
    pub fn restore(&self) -> std::io::Result<()> {
        if fs::symlink_metadata(&self.path).is_ok() {
            return Ok(());
        }
        let Some(directory) = self.path.parent() else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        create_private_dir(directory)?;
        place(directory, &self.path, &self.bytes)
    }
}

impl PureCatalog {
    /// Builds the pure catalog from a catalog's bytes: `models_cache.json`,
    /// an object with a `models` array (the shape of `model_catalog_json`
    /// and `codex debug models --bundled`), or a bare array. Only the
    /// entries whose `slug` is in `slugs` are kept, in the catalog's order;
    /// every entry with a slug when `slugs` is empty. Nothing but `models`
    /// is read, so a cache's `etag` and `fetched_at` never reach the file.
    pub fn build(source: &[u8], slugs: &[&str]) -> Result<Self> {
        let invalid = || {
            ModelError::new(
                ErrorKind::InvalidRequest,
                "the Codex model catalog isn't a list of models",
            )
        };
        let value: Value = serde_json::from_slice(source).map_err(|_| invalid())?;
        let models = match &value {
            Value::Object(object) => object.get("models").and_then(Value::as_array),
            Value::Array(models) => Some(models),
            _ => None,
        }
        .ok_or_else(invalid)?;
        let mut listed = Vec::new();
        let mut lite = Vec::new();
        let mut original_detail = Vec::new();
        let entries: Vec<Value> = models
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|entry| {
                let slug = entry.get("slug").and_then(Value::as_str)?;
                (!slug.is_empty() && (slugs.is_empty() || slugs.contains(&slug)))
                    .then_some((slug, entry))
            })
            .map(|(slug, entry)| {
                listed.push(slug.to_owned());
                let set = |key: &str| entry.get(key).and_then(Value::as_bool) == Some(true);
                if set("use_responses_lite") {
                    lite.push(slug.to_owned());
                }
                if set("supports_image_detail_original") {
                    original_detail.push(slug.to_owned());
                }
                Value::Object(pure_entry(entry))
            })
            .collect();
        let bytes = serde_json::to_vec(&json!({ "models": entries })).map_err(|_| invalid())?;
        let digest = Sha256::digest(&bytes);
        let name = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            bytes,
            name,
            models: listed.into(),
            lite: lite.into(),
            original_detail: original_detail.into(),
        })
    }

    /// The file's contents.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// How many models it holds.
    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// The file name: the first 16 hex characters of the SHA-256 of the
    /// contents, then `.json`.
    pub fn file_name(&self) -> String {
        format!("{}.json", self.name)
    }

    /// Writes the catalog to `directory` (normally
    /// `$QUIP_STATE/codex-pipe/catalog`), created owner-only if missing, as
    /// [`Self::file_name`] with mode 0600. The write goes to a temporary file
    /// in the same directory that is then renamed over the name, so the
    /// daemon never reads a partial file. A file already there with these
    /// contents and mode is kept and only marked used. Then every other
    /// catalog, and every temporary file, unused for [`CATALOG_RETENTION`] is
    /// removed. Returns the file, for the pipe's settings.
    pub fn write(&self, directory: &Path) -> std::io::Result<CatalogFile> {
        create_private_dir(directory)?;
        let path = directory.join(self.file_name());
        if !mark_used(&path, &self.bytes) {
            place(directory, &path, &self.bytes)?;
        }
        prune(directory, &path, SystemTime::now());
        Ok(CatalogFile {
            path,
            bytes: self.bytes.as_slice().into(),
            models: Arc::clone(&self.models),
            lite: Arc::clone(&self.lite),
            original_detail: Arc::clone(&self.original_detail),
        })
    }
}

/// Writes `bytes` to `path` in `directory` with mode 0600, through a
/// temporary file renamed over it.
fn place(directory: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = directory.join(format!(
        ".{stem}.{}.{}.tmp",
        std::process::id(),
        TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Whether `path` is a regular owner-only file holding exactly `bytes`;
/// if so its modification time becomes now, which keeps [`prune`] off it.
fn mark_used(path: &Path, bytes: &[u8]) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o777 != 0o600
        || metadata.len() != bytes.len() as u64
        || fs::read(path).ok().as_deref() != Some(bytes)
    {
        return false;
    }
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()))
        .is_ok()
}

/// Removes from `directory` every catalog other than `keep`, and every
/// temporary file, last modified [`CATALOG_RETENTION`] or more before
/// `now`. Other files are left alone; a removal that fails is skipped.
fn prune(directory: &Path, keep: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !is_catalog_file(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= CATALOG_RETENTION);
        if stale {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Whether `name` is one [`PureCatalog::write`] makes: `<16 hex>.json`, or
/// a `.<16 hex>.….tmp` temporary file.
fn is_catalog_file(name: &str) -> bool {
    let hex = |stem: &str| stem.len() == 16 && stem.bytes().all(|byte| byte.is_ascii_hexdigit());
    if let Some(stem) = name.strip_suffix(".json") {
        return hex(stem);
    }
    name.strip_prefix('.')
        .filter(|rest| rest.ends_with(".tmp"))
        .and_then(|rest| rest.get(..16))
        .is_some_and(hex)
}

/// Creates `directory` and its missing parents with mode 0700, and sets the
/// mode of `directory` itself to 0700.
pub(crate) fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "client_version": "0.175.0",
            "etag": "W/\"etag-not-copied\"",
            "fetched_at": "2026-12-01T00:00:00Z",
            "models": [
                {"slug": "gpt-test", "display_name": "GPT Test", "context_window": 272000,
                 "max_context_window": 400000, "auto_compact_token_limit": 250000,
                 "tool_mode": "code_mode_only", "multi_agent_version": "v2",
                 "experimental_supported_tools": ["exec"], "apply_patch_tool_type": "freeform",
                 "truncation_policy": {"mode": "tokens", "limit": 10000},
                 "use_responses_lite": true, "priority": 3},
                {"slug": "gpt-other", "context_window": 128000},
                {"slug": "gpt-original", "supports_image_detail_original": true},
                {"display_name": "no slug"},
                "not an object"
            ]
        }))
        .unwrap()
    }

    #[test]
    fn the_pure_catalog_replaces_only_the_fields_of_the_table() {
        let catalog = PureCatalog::build(&cache(), &["gpt-test"]).unwrap();
        assert_eq!(catalog.len(), 1);
        let value: Value = serde_json::from_slice(catalog.bytes()).unwrap();
        assert_eq!(
            value,
            json!({"models": [{
                "slug": "gpt-test", "display_name": "GPT Test",
                "context_window": PURE_CONTEXT_WINDOW,
                "max_context_window": PURE_CONTEXT_WINDOW,
                "auto_compact_token_limit": null,
                "tool_mode": "direct", "multi_agent_version": "disabled",
                "experimental_supported_tools": [], "apply_patch_tool_type": null,
                "truncation_policy": {"mode": "bytes", "limit": PURE_TRUNCATION_BYTES},
                "use_responses_lite": true, "priority": 3,
            }]})
        );
        let text = String::from_utf8(catalog.bytes().to_vec()).unwrap();
        assert!(!text.contains("etag-not-copied"), "{text}");
        assert!(!text.contains("fetched_at"), "{text}");
    }

    #[test]
    fn every_entry_with_a_slug_is_kept_without_a_filter() {
        let catalog = PureCatalog::build(&cache(), &[]).unwrap();
        assert_eq!(catalog.len(), 3);
        let bare = serde_json::to_vec(&json!([{"slug": "gpt-test"}])).unwrap();
        assert_eq!(PureCatalog::build(&bare, &[]).unwrap().len(), 1);
        let wrapped = serde_json::to_vec(&json!({"models": [{"slug": "gpt-test"}]})).unwrap();
        assert_eq!(
            PureCatalog::build(&wrapped, &[]).unwrap(),
            PureCatalog::build(&bare, &[]).unwrap()
        );
        for source in [&b"{"[..], b"{\"models\": 3}", b"\"text\""] {
            let error = PureCatalog::build(source, &[]).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidRequest);
        }
    }

    #[test]
    fn the_file_is_named_by_its_content_and_owner_only() {
        let state = tempfile::tempdir().unwrap();
        let directory = state.path().join("codex-pipe/catalog");
        let catalog = PureCatalog::build(&cache(), &["gpt-test"]).unwrap();
        let file = catalog.write(&directory).unwrap();
        let path = file.path().to_owned();
        assert_eq!(path, directory.join(catalog.file_name()));
        assert!(file.lists("gpt-test"));
        assert!(!file.lists("gpt-other"));
        assert_eq!(file.len(), 1);
        assert_eq!(catalog.file_name().len(), "0123456789abcdef.json".len());
        assert_eq!(fs::read(&path).unwrap(), catalog.bytes());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&directory), 0o700);
        // The same content lands on the same name; other content on another.
        assert_eq!(catalog.write(&directory).unwrap(), file);
        let other = PureCatalog::build(&cache(), &[]).unwrap();
        let other = other.write(&directory).unwrap();
        assert_ne!(other.path(), path);
        assert!(other.lists("gpt-other"));
        // Codex gives a Lite model, or one that supports original detail,
        // original detail; any other model high.
        assert!(other.lite("gpt-test") && !other.original_detail("gpt-test"));
        assert_eq!(other.image_detail("gpt-test"), ImageDetail::Original);
        assert!(!other.lite("gpt-original") && other.original_detail("gpt-original"));
        assert_eq!(other.image_detail("gpt-original"), ImageDetail::Original);
        assert_eq!(other.image_detail("gpt-other"), ImageDetail::High);
        let names: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "no temporary file is left: {names:?}");
        assert!(!format!("{catalog:?}").contains("gpt-test"));
        assert!(!format!("{file:?}").contains("gpt-test"));
    }

    fn age(path: &Path, by: Duration) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    fn modified(path: &Path) -> SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn a_catalog_already_on_disk_is_only_marked_used() {
        use std::os::unix::fs::MetadataExt;
        let state = tempfile::tempdir().unwrap();
        let directory = state.path().join("catalog");
        let catalog = PureCatalog::build(&cache(), &["gpt-test"]).unwrap();
        let file = catalog.write(&directory).unwrap();
        let inode = fs::metadata(file.path()).unwrap().ino();
        age(file.path(), Duration::from_secs(3600));
        let before = modified(file.path());
        assert_eq!(catalog.write(&directory).unwrap(), file);
        assert_eq!(
            fs::metadata(file.path()).unwrap().ino(),
            inode,
            "not rewritten"
        );
        assert!(modified(file.path()) > before, "marked used");
        // A file under the name with other contents, or another mode, is
        // written again.
        fs::write(file.path(), b"{}").unwrap();
        catalog.write(&directory).unwrap();
        assert_eq!(fs::read(file.path()).unwrap(), catalog.bytes());
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o644)).unwrap();
        catalog.write(&directory).unwrap();
        let mode = fs::metadata(file.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_write_removes_the_catalogs_unused_for_the_retention() {
        let state = tempfile::tempdir().unwrap();
        let directory = state.path().join("catalog");
        let old = PureCatalog::build(&cache(), &["gpt-other"]).unwrap();
        let old = old.write(&directory).unwrap();
        let recent = PureCatalog::build(&cache(), &["gpt-original"]).unwrap();
        let recent = recent.write(&directory).unwrap();
        let leftover = directory.join(".0123456789abcdef.1.0.tmp");
        let other = directory.join("notes.json");
        for path in [&leftover, &other] {
            fs::write(path, b"x").unwrap();
            age(path, CATALOG_RETENTION + Duration::from_secs(60));
        }
        age(old.path(), CATALOG_RETENTION + Duration::from_secs(60));
        age(recent.path(), CATALOG_RETENTION - Duration::from_secs(3600));

        let current = PureCatalog::build(&cache(), &["gpt-test"]).unwrap();
        let current = current.write(&directory).unwrap();
        assert!(current.path().exists());
        assert!(!old.path().exists(), "unused past the retention");
        assert!(!leftover.exists(), "a temporary file left behind");
        assert!(recent.path().exists(), "used within the retention");
        assert!(other.exists(), "not a file the catalog writes");
        // The catalog being written is kept however old it was.
        age(current.path(), CATALOG_RETENTION * 2);
        let again = PureCatalog::build(&cache(), &["gpt-test"]).unwrap();
        assert_eq!(again.write(&directory).unwrap(), current);
        assert!(current.path().exists());

        // A route whose catalog went missing writes it again before its
        // thread starts.
        fs::remove_file(old.path()).ok();
        old.restore().unwrap();
        assert_eq!(
            fs::read(old.path()).unwrap(),
            PureCatalog::build(&cache(), &["gpt-other"])
                .unwrap()
                .bytes()
        );
        let mode = fs::metadata(old.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let inode = |path: &Path| {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(path).unwrap().ino()
        };
        let before = inode(old.path());
        old.restore().unwrap();
        assert_eq!(
            inode(old.path()),
            before,
            "a file still there is left alone"
        );
    }

    #[test]
    fn only_the_files_a_write_makes_count_as_catalog_files() {
        assert!(is_catalog_file("0123456789abcdef.json"));
        assert!(is_catalog_file(".0123456789abcdef.42.7.tmp"));
        for name in [
            "0123456789abcde.json",
            "0123456789abcdefa.json",
            "0123456789abcdeg.json",
            "0123456789abcdef.toml",
            ".0123456789abcdef.42.7",
            ".short.tmp",
            "provider-notices.json",
        ] {
            assert!(!is_catalog_file(name), "{name}");
        }
    }
}
