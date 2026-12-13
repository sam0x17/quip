//! Codex configuration layers, read through an allowlist.
//!
//! Layers, lowest precedence first: `/etc/codex/config.toml`,
//! `$CODEX_HOME/config.toml`, the profile Quip's `[providers.codex] profile`
//! selects (`$CODEX_HOME/<name>.config.toml`), the trusted
//! `.codex/config.toml` project layers from the project root down to the
//! cwd, and `/etc/codex/managed_config.toml`. `/etc/codex/requirements.toml`
//! can pin the provider, and so can the managed layer, which nothing
//! overrides. Only the keys in [`LayerValues`] are read; provider tables
//! contribute their ids and never their contents, which hold base URLs,
//! headers and tokens. With the `credentials` feature,
//! `codex::credentials::CodexConfig` reads those contents from the same
//! single read of each file.

use super::{CodexHome, catalog::AutoCompactScope, catalog::WindowConfig};
use crate::{
    ConfigError, ConfigErrorKind, EnvView, FileKind, Fs, Notice, PathLabel, Platform, ProfileLabel,
    ReadError, claude::settings::read_error, guidance, label,
};
use std::path::{Path, PathBuf};
use toml_edit::{Item, TableLike};

/// Configuration files larger than this are reported and skipped.
pub const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

pub const SYSTEM_CONFIG: &str = "/etc/codex/config.toml";
pub const MANAGED_CONFIG: &str = "/etc/codex/managed_config.toml";
pub const REQUIREMENTS: &str = "/etc/codex/requirements.toml";
const MACOS_MANAGED_PREFERENCES: &str = "/Library/Managed Preferences/com.openai.codex.plist";
const DEFAULT_ROOT_MARKERS: [&str; 1] = [".git"];

/// A configuration layer, in precedence order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerKind {
    System,
    User,
    /// `$CODEX_HOME/<name>.config.toml`, read only when Quip's
    /// `[providers.codex] profile` names it.
    Profile,
    Project,
    Managed,
}

impl LayerKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "system config",
            Self::User => "user config",
            Self::Profile => "profile config",
            Self::Project => "project config",
            Self::Managed => "managed config",
        }
    }
}

/// A `[projects."<path>"]` trust entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustLevel {
    Trusted,
    Untrusted,
    Other,
}

/// The allowlisted keys of one layer. Project layers fill only `model`, the
/// window keys and the reasoning keys: Codex strips the provider, base URL
/// and profile keys from them, and nothing else is needed here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayerValues {
    /// A legacy top-level `profile = "x"`.
    pub profile: Option<String>,
    /// The names of legacy `[profiles.<name>]` tables.
    pub profile_tables: Vec<String>,
    pub model: Option<String>,
    pub model_provider: Option<String>,
    /// The ids of `[model_providers.<id>]` tables.
    pub provider_tables: Vec<String>,
    pub model_context_window: Option<u64>,
    pub model_auto_compact_token_limit: Option<u64>,
    pub auto_compact_scope: Option<AutoCompactScope>,
    pub model_reasoning_effort: Option<String>,
    pub model_reasoning_summary: Option<String>,
    pub model_verbosity: Option<String>,
    pub model_catalog_json: Option<String>,
    pub project_root_markers: Option<Vec<String>>,
    pub projects: Vec<(String, TrustLevel)>,
    /// The names of `[mcp_servers.<name>]` tables, never their contents:
    /// the Codex pipe turns each off for its threads (CP §9.2).
    pub mcp_servers: Vec<String>,
    /// Whether the layer has an `[otel]` table, which observes the daemon's
    /// threads, the pipe's among them (CP §14.4).
    pub otel: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexLayer {
    pub kind: LayerKind,
    pub file: PathLabel,
    pub path: PathBuf,
    pub values: LayerValues,
}

/// A provider pin from `requirements.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderPin {
    pub id: String,
    pub file: PathLabel,
}

/// The inputs for loading Codex configuration.
pub struct CodexInput<'a> {
    pub env: &'a EnvView,
    pub fs: &'a dyn Fs,
    pub home: &'a CodexHome,
    /// The folder a `codex` started here would run in.
    pub cwd: &'a Path,
    pub platform: Platform,
    /// Quip's `[providers.codex] profile`: Codex's `--profile <name>`. Only a
    /// [`is_profile_name`] name is read.
    pub profile: Option<&'a str>,
}

/// Codex 0.175's profile names: `^[A-Za-z0-9_-]+$`.
pub fn is_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Which file a [`LayerVisitor`] is shown.
#[cfg_attr(not(feature = "credentials"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisitedFile {
    Requirements,
    Layer(LayerKind),
}

/// Shown each parsed file's document once, in the same read, so the
/// credential pass never reads a file a second time: what it is, its path
/// (for paths relative to it), its label, its text and its root table.
pub(crate) type LayerVisitor<'v> =
    dyn FnMut(VisitedFile, &Path, &PathLabel, &str, &dyn TableLike) + 'v;

/// Everything Quip reads from Codex configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexConfigView {
    pub home: PathBuf,
    /// Applied layers, lowest precedence first.
    pub layers: Vec<CodexLayer>,
    pub pin: Option<ProviderPin>,
    pub project_root: Option<PathBuf>,
    /// Whether Codex trusts the cwd, so project layers apply.
    pub trusted: bool,
    pub notices: Vec<Notice>,
    /// Unreadable or invalid files (skipped) and wrong-typed keys (dropped).
    pub errors: Vec<ConfigError>,
    /// The first of `errors` that Codex 0.175 refuses to start with: a
    /// requirements or layer file it can't read or parse, or a key of the
    /// wrong type. Codex exits on any of them, so nothing read here may be
    /// used while one is set.
    pub refusal: Option<ConfigError>,
}

impl CodexConfigView {
    /// Reads every layer. Problems become `errors` and notices. A broken
    /// layer is skipped and recorded in `refusal`, because Codex 0.175
    /// refuses to start with it (`load_config_toml_for_required_layer_raw`).
    pub fn load(input: &CodexInput<'_>) -> Self {
        Self::load_visiting(input, &mut |_, _, _, _, _| {})
    }

    /// [`Self::load`], showing `visit` each parsed requirements and layer
    /// file.
    pub(crate) fn load_visiting(input: &CodexInput<'_>, visit: &mut LayerVisitor<'_>) -> Self {
        let mut view = Self {
            home: input.home.path.clone(),
            layers: Vec::new(),
            pin: None,
            project_root: None,
            trusted: false,
            notices: Vec::new(),
            errors: Vec::new(),
            refusal: None,
        };
        let mut problems = Problems::default();
        let mut read = |path: PathBuf, kind: VisitedFile, problems: &mut Problems| {
            read_layer(input, path, kind, problems, visit)
        };
        if let Some(layer) = read(
            PathBuf::from(REQUIREMENTS),
            VisitedFile::Requirements,
            &mut problems,
        ) && let Some(id) = layer.values.model_provider
        {
            view.pin = Some(ProviderPin {
                id,
                file: layer.file,
            });
        }
        let system = read(
            PathBuf::from(SYSTEM_CONFIG),
            VisitedFile::Layer(LayerKind::System),
            &mut problems,
        );
        let user = read(
            input.home.path.join("config.toml"),
            VisitedFile::Layer(LayerKind::User),
            &mut problems,
        );
        let profile = input
            .profile
            .filter(|name| is_profile_name(name))
            .and_then(|name| {
                read(
                    input.home.path.join(format!("{name}.config.toml")),
                    VisitedFile::Layer(LayerKind::Profile),
                    &mut problems,
                )
            });
        let managed = read(
            PathBuf::from(MANAGED_CONFIG),
            VisitedFile::Layer(LayerKind::Managed),
            &mut problems,
        );
        view.layers.extend(system);
        view.layers.extend(user);
        view.layers.extend(profile);

        let markers = view
            .layers
            .iter()
            .chain(managed.iter())
            .filter_map(|layer| layer.values.project_root_markers.clone())
            .next_back()
            .unwrap_or_else(|| DEFAULT_ROOT_MARKERS.map(str::to_owned).to_vec());
        let trust: Vec<(PathBuf, TrustLevel)> = view
            .layers
            .iter()
            .chain(managed.iter())
            .filter(|layer| layer.kind != LayerKind::System)
            .flat_map(|layer| layer.values.projects.iter())
            .map(|(path, level)| {
                let path = Path::new(path);
                let path = input
                    .fs
                    .canonicalize(path)
                    .unwrap_or_else(|_| path.to_owned());
                (path, *level)
            })
            .collect();
        let cwd = input
            .fs
            .canonicalize(input.cwd)
            .unwrap_or_else(|_| input.cwd.to_owned());
        let root = project_root(input.fs, &cwd, &markers);
        view.trusted = is_trusted(&cwd, &root, &trust);
        let home = input
            .fs
            .canonicalize(&input.home.path)
            .unwrap_or_else(|_| input.home.path.clone());
        for dir in dirs_from_root(&root, &cwd) {
            let dot_codex = dir.join(".codex");
            if input
                .fs
                .canonicalize(&dot_codex)
                .is_ok_and(|path| path == home)
            {
                continue;
            }
            let path = dot_codex.join("config.toml");
            if !matches!(input.fs.kind(&path), Ok(FileKind::File)) {
                continue;
            }
            if view.trusted {
                view.layers.extend(read(
                    path,
                    VisitedFile::Layer(LayerKind::Project),
                    &mut problems,
                ));
            } else {
                view.notices.push(Notice {
                    code: guidance::CODEX_PROJECT_UNTRUSTED.code,
                    text: guidance::CODEX_PROJECT_UNTRUSTED.render(&[
                        ("file", label(&path, input.env).as_str()),
                        ("dir", label(&cwd, input.env).as_str()),
                    ]),
                });
            }
        }
        view.project_root = Some(root);
        view.layers.extend(managed);
        view.errors = problems.errors;
        view.refusal = problems.refusal;
        if input.platform == Platform::MacOs
            && input.fs.kind(Path::new(MACOS_MANAGED_PREFERENCES)).is_ok()
        {
            view.notices.push(Notice {
                code: guidance::CODEX_MANAGED_MAY_APPLY.code,
                text: guidance::CODEX_MANAGED_MAY_APPLY.text.to_owned(),
            });
        }
        view
    }

    /// The layers that may set the provider and profiles: every layer but the
    /// project layers.
    pub fn base_layers(&self) -> impl Iterator<Item = &CodexLayer> {
        self.layers
            .iter()
            .filter(|layer| layer.kind != LayerKind::Project)
    }

    /// Codex 0.175 refuses a legacy top-level `profile = "x"` in the merged
    /// system, user and managed layers, and refuses a selected profile while
    /// a same-named `[profiles.x]` table exists. Either is
    /// [`ConfigErrorKind::CodexLegacyProfile`].
    pub fn check_profiles(&self, selected: Option<&str>) -> Result<(), ConfigError> {
        if let Some(layer) = self
            .base_layers()
            .filter(|layer| layer.values.profile.is_some())
            .last()
        {
            let name = layer.values.profile.as_deref().unwrap_or_default();
            return Err(legacy_profile(layer, name));
        }
        if let Some(selected) = selected
            && let Some(layer) = self
                .base_layers()
                .filter(|layer| {
                    layer
                        .values
                        .profile_tables
                        .iter()
                        .any(|name| name == selected)
                })
                .last()
        {
            return Err(legacy_profile(layer, selected));
        }
        Ok(())
    }

    /// The highest layer's `model`.
    pub fn model(&self) -> Option<(&str, &CodexLayer)> {
        self.layers
            .iter()
            .filter_map(|layer| layer.values.model.as_deref().map(|model| (model, layer)))
            .next_back()
    }

    /// The highest layer's `model_reasoning_effort`, `model_reasoning_summary`
    /// and `model_verbosity`, project layers included.
    pub fn reasoning(&self) -> ReasoningConfig<'_> {
        let last = |key: fn(&LayerValues) -> Option<&String>| {
            self.layers
                .iter()
                .filter_map(|layer| key(&layer.values).map(String::as_str))
                .next_back()
        };
        ReasoningConfig {
            effort: last(|values| values.model_reasoning_effort.as_ref()),
            summary: last(|values| values.model_reasoning_summary.as_ref()),
            verbosity: last(|values| values.model_verbosity.as_ref()),
        }
    }

    /// The window keys from the highest layers that set them. The scope comes
    /// from base layers only.
    pub fn window_config(&self) -> WindowConfig {
        WindowConfig {
            model_context_window: self
                .layers
                .iter()
                .filter_map(|layer| layer.values.model_context_window)
                .next_back(),
            model_auto_compact_token_limit: self
                .layers
                .iter()
                .filter_map(|layer| layer.values.model_auto_compact_token_limit)
                .next_back(),
            scope: self
                .base_layers()
                .filter_map(|layer| layer.values.auto_compact_scope)
                .last()
                .unwrap_or_default(),
        }
    }

    /// The MCP servers the base layers define, by name, sorted: the ones a
    /// Codex pipe thread, which loads no project layer, would start.
    pub fn mcp_server_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .base_layers()
            .flat_map(|layer| layer.values.mcp_servers.iter().cloned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// The highest base layer with an `[otel]` table.
    pub fn otel_layer(&self) -> Option<&PathLabel> {
        self.base_layers()
            .filter(|layer| layer.values.otel)
            .map(|layer| &layer.file)
            .last()
    }

    /// `model_catalog_json` from the highest base layer, resolved against
    /// that layer's directory.
    pub fn model_catalog_json(&self) -> Option<PathBuf> {
        self.base_layers()
            .filter_map(|layer| {
                layer.values.model_catalog_json.as_ref().map(|path| {
                    let path = Path::new(path);
                    if path.is_absolute() {
                        path.to_owned()
                    } else {
                        layer
                            .path
                            .parent()
                            .unwrap_or_else(|| Path::new("/"))
                            .join(path)
                    }
                })
            })
            .last()
    }

    /// The legacy-profile guidance with the real `CODEX_HOME`, followed by
    /// `suffix` (one of the `guidance::CODEX_LEGACY_PROFILE_*` sentences).
    pub fn legacy_profile_text(&self, error: &ConfigError, env: &EnvView, suffix: &str) -> String {
        let name = match &error.kind {
            ConfigErrorKind::CodexLegacyProfile { name } => name.to_string(),
            _ => return error.to_string(),
        };
        let home = label(&self.home, env);
        let text = guidance::CODEX_LEGACY_PROFILE.render(&[
            ("file", error.file.as_str()),
            ("name", &name),
            ("CODEX_HOME", home.as_str()),
        ]);
        format!("{text} {}", suffix.replace("<name>", &name))
    }
}

/// The reasoning keys Codex's layers set, as written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReasoningConfig<'a> {
    pub effort: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub verbosity: Option<&'a str>,
}

fn legacy_profile(layer: &CodexLayer, name: &str) -> ConfigError {
    ConfigError::new(
        layer.file.clone(),
        ConfigErrorKind::CodexLegacyProfile {
            name: ProfileLabel::new(name),
        },
    )
}

/// What reading the layers found wrong.
#[derive(Default)]
struct Problems {
    errors: Vec<ConfigError>,
    /// The first error Codex refuses to start with.
    refusal: Option<ConfigError>,
}

impl Problems {
    /// An error Codex 0.175 refuses to start with.
    fn refuse(&mut self, error: ConfigError) {
        if self.refusal.is_none() {
            self.refusal = Some(error.clone());
        }
        self.errors.push(error);
    }
}

/// Reads one file. Codex reads every one of these strictly: one it can't
/// read or parse is fatal (`load_config_toml_for_required_layer_raw`,
/// `read_config_from_path`, `load_requirements_toml`, and a trusted project
/// layer in `load_project_layers`), so each such failure is a refusal.
fn read_layer(
    input: &CodexInput<'_>,
    path: PathBuf,
    visited: VisitedFile,
    problems: &mut Problems,
    visit: &mut LayerVisitor<'_>,
) -> Option<CodexLayer> {
    let kind = match visited {
        VisitedFile::Requirements => LayerKind::Managed,
        VisitedFile::Layer(kind) => kind,
    };
    let file = label(&path, input.env);
    let bytes = match input.fs.read(&path, MAX_CONFIG_BYTES) {
        Ok(bytes) => bytes,
        Err(ReadError::NotFound) => return None,
        Err(error) => {
            problems.refuse(read_error(file, error));
            return None;
        }
    };
    let Ok(text) = String::from_utf8(bytes) else {
        problems.refuse(ConfigError::new(file, ConfigErrorKind::InvalidToml));
        return None;
    };
    let document = match toml_edit::Document::parse(text.as_str()) {
        Ok(document) => document,
        Err(error) => {
            problems.refuse(ConfigError::from_toml(file, &text, &error));
            return None;
        }
    };
    let parsed = parse_document(&document, &text, &file, kind);
    if let Some(refusal) = parsed.refusal
        && problems.refusal.is_none()
    {
        problems.refusal = Some(refusal);
    }
    problems.errors.extend(parsed.problems);
    visit(visited, &path, &file, &text, document.as_table());
    Some(CodexLayer {
        kind,
        file,
        path,
        values: parsed.values,
    })
}

/// Parses one layer's allowlisted keys. A syntax error rejects the file; a
/// wrong type on an allowlisted key drops that key and is reported.
pub fn parse_layer(
    text: &str,
    file: &PathLabel,
    kind: LayerKind,
) -> Result<(LayerValues, Vec<ConfigError>), ConfigError> {
    let document = toml_edit::Document::parse(text)
        .map_err(|error| ConfigError::from_toml(file.clone(), text, &error))?;
    let parsed = parse_document(&document, text, file, kind);
    Ok((parsed.values, parsed.problems))
}

/// One parsed layer's allowlisted keys and problems.
struct Parsed {
    values: LayerValues,
    problems: Vec<ConfigError>,
    /// The first problem Codex refuses to start with.
    refusal: Option<ConfigError>,
}

fn parse_document(
    document: &toml_edit::Document<&str>,
    text: &str,
    file: &PathLabel,
    kind: LayerKind,
) -> Parsed {
    let mut reader = Reader {
        text,
        file,
        problems: Vec::new(),
        refusal: None,
    };
    let root: &dyn TableLike = document.as_table();
    let mut values = LayerValues {
        model: reader.string(root, "model", "model"),
        model_context_window: reader.count(root, "model_context_window"),
        model_auto_compact_token_limit: reader.count(root, "model_auto_compact_token_limit"),
        model_reasoning_effort: reader.string(
            root,
            "model_reasoning_effort",
            "model_reasoning_effort",
        ),
        model_reasoning_summary: reader.string(
            root,
            "model_reasoning_summary",
            "model_reasoning_summary",
        ),
        model_verbosity: reader.string(root, "model_verbosity", "model_verbosity"),
        ..LayerValues::default()
    };
    if kind != LayerKind::Project {
        values.profile = reader.string(root, "profile", "profile");
        values.profile_tables = reader.table_keys(root, "profiles");
        values.model_provider = reader.string(root, "model_provider", "model_provider");
        values.provider_tables = reader.table_keys(root, "model_providers");
        values.auto_compact_scope = reader
            .string(
                root,
                "model_auto_compact_token_limit_scope",
                "model_auto_compact_token_limit_scope",
            )
            .map(|scope| match scope.as_str() {
                "body_after_prefix" => AutoCompactScope::BodyAfterPrefix,
                _ => AutoCompactScope::Total,
            });
        values.model_catalog_json = reader.string(root, "model_catalog_json", "model_catalog_json");
        values.project_root_markers = reader.strings(root, "project_root_markers");
        values.projects = reader.projects(root);
        // Read leniently: these only inform the pipe and doctor.
        values.mcp_servers = root
            .get("mcp_servers")
            .and_then(Item::as_table_like)
            .map(|servers| servers.iter().map(|(name, _)| name.to_owned()).collect())
            .unwrap_or_default();
        values.otel = root.get("otel").is_some_and(Item::is_table_like);
    }
    Parsed {
        values,
        problems: reader.problems,
        refusal: reader.refusal,
    }
}

struct Reader<'a> {
    text: &'a str,
    file: &'a PathLabel,
    problems: Vec<ConfigError>,
    refusal: Option<ConfigError>,
}

impl Reader<'_> {
    /// A value of the wrong TOML type, which Codex's typed configuration
    /// refuses to deserialize, so Codex refuses to start.
    fn wrong(&mut self, item: &Item, key_path: &str) {
        let error = self.problem(item, key_path);
        if self.refusal.is_none() {
            self.refusal = Some(error);
        }
    }

    /// Records a dropped key and returns its error.
    fn problem(&mut self, item: &Item, key_path: &str) -> ConfigError {
        let kind = ConfigErrorKind::WrongType {
            key_path: key_path.to_owned(),
        };
        let error = match item.span() {
            Some(span) => ConfigError::at_offset(self.file.clone(), self.text, span.start, kind),
            None => ConfigError::new(self.file.clone(), kind),
        };
        self.problems.push(error.clone());
        error
    }

    fn string(&mut self, table: &dyn TableLike, key: &str, key_path: &str) -> Option<String> {
        let item = table.get(key)?;
        match item.as_str() {
            Some(value) => Some(value.to_owned()),
            None => {
                self.wrong(item, key_path);
                None
            }
        }
    }

    /// A token count. Codex reads these as `i64`, so a negative integer is
    /// dropped and reported here but doesn't stop Codex.
    fn count(&mut self, table: &dyn TableLike, key: &str) -> Option<u64> {
        let item = table.get(key)?;
        match item.as_integer() {
            Some(value) => match u64::try_from(value) {
                Ok(value) => Some(value),
                Err(_) => {
                    self.problem(item, key);
                    None
                }
            },
            None => {
                self.wrong(item, key);
                None
            }
        }
    }

    fn strings(&mut self, table: &dyn TableLike, key: &str) -> Option<Vec<String>> {
        let item = table.get(key)?;
        let values = item.as_array().and_then(|array| {
            array
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        });
        if values.is_none() {
            self.wrong(item, key);
        }
        values
    }

    /// The keys of a table, never its values.
    fn table_keys(&mut self, table: &dyn TableLike, key: &str) -> Vec<String> {
        let Some(item) = table.get(key) else {
            return Vec::new();
        };
        match item.as_table_like() {
            Some(inner) => inner.iter().map(|(name, _)| name.to_owned()).collect(),
            None => {
                self.wrong(item, key);
                Vec::new()
            }
        }
    }

    fn projects(&mut self, table: &dyn TableLike) -> Vec<(String, TrustLevel)> {
        let Some(item) = table.get("projects") else {
            return Vec::new();
        };
        let Some(projects) = item.as_table_like() else {
            self.wrong(item, "projects");
            return Vec::new();
        };
        projects
            .iter()
            .filter_map(|(path, entry)| {
                let level = entry.as_table_like()?.get("trust_level")?.as_str()?;
                let level = match level {
                    "trusted" => TrustLevel::Trusted,
                    "untrusted" => TrustLevel::Untrusted,
                    _ => TrustLevel::Other,
                };
                Some((path.to_owned(), level))
            })
            .collect()
    }
}

/// The nearest ancestor of `cwd` (or `cwd` itself) holding a marker; `cwd`
/// when none does or no markers are configured.
fn project_root(fs: &dyn Fs, cwd: &Path, markers: &[String]) -> PathBuf {
    if markers.is_empty() {
        return cwd.to_owned();
    }
    cwd.ancestors()
        .find(|dir| {
            markers.iter().any(|marker| {
                !marker.is_empty() && !marker.contains('/') && fs.kind(&dir.join(marker)).is_ok()
            })
        })
        .unwrap_or(cwd)
        .to_owned()
}

/// The directories from `root` down to `cwd`, inclusive.
fn dirs_from_root(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = cwd
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .map(Path::to_owned)
        .collect();
    dirs.reverse();
    dirs
}

/// The nearest trust entry from `cwd` up to the project root decides.
fn is_trusted(cwd: &Path, root: &Path, trust: &[(PathBuf, TrustLevel)]) -> bool {
    for dir in cwd.ancestors().take_while(|dir| dir.starts_with(root)) {
        if let Some((_, level)) = trust.iter().rev().find(|(path, _)| path == dir) {
            return *level == TrustLevel::Trusted;
        }
    }
    false
}
