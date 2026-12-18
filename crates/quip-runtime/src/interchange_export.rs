//! Client half of conversation exports.
//!
//! The client resolves the target from the user's own configuration, as a
//! `claude` or `codex` started in the current folder would see it: the
//! store, the model and its window, the CLI version and, for Codex, the
//! configured provider. The daemon fits and renders the chat; the client
//! reads the staged bytes and writes them as a new file with
//! [`create_new`], which never replaces an existing file.

use crate::{
    Client, RuntimeError, RuntimePaths,
    interchange_client::{EnvView, ExternalListError, Notice},
    interchange_import::{canonical_dir, store_dir},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_external_config::{
    Fs, Platform, RealFs, Spawner,
    capacity::{CapacityTarget, target_capacity},
    claude as claude_config,
    claude::{
        models::{ModelSource, resolve_model},
        settings::{ClaudeSettings, project_notice},
        windows::working_window,
    },
    codex as codex_config,
    codex::{
        catalog::{self, ASSUMED_CONTEXT_WINDOW, CatalogEntry, CatalogSource, CodexWindow},
        layers::{CodexConfigView, CodexInput, MANAGED_CONFIG, REQUIREMENTS, SYSTEM_CONFIG},
        provider::{ProviderChoice, ProviderSource, effective_provider, override_provider},
    },
    guidance,
    spawn::{claude_version, codex_version},
};
use quip_external_session::{
    DiscoveryLimits, Scope,
    claude::{ProjectsDir, discover as claude_discover, projects_dir},
    codex::discover as codex_discover,
    fs::{Created, PinnedDirectory, create_new},
};
use quip_types::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// The version Codex resumes when `codex --version` is unavailable.
pub const UNKNOWN_CODEX_VERSION: &str = "0.0.0";

/// How many recent interactive Codex threads the provider check reads.
const RECENT_THREADS: usize = 20;

/// `quip session export CHAT --to claude|codex` options.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalExportOptions {
    pub agent: ExternalAgent,
    /// `--model`: sizes the export and, for Claude Code, is written on its
    /// messages.
    pub model: Option<String>,
    /// `--codex-provider`: a configured provider id to stamp instead of the
    /// one Codex resolves.
    pub codex_provider: Option<String>,
    /// The client's offset east of UTC, for Codex file names.
    pub utc_offset_seconds: i32,
}

/// Why an export could not start or finish.
#[derive(Debug)]
pub enum ExternalExportError {
    /// No such store or chat: exit code 7.
    NotFound(String),
    /// The target cannot be used, or the daemon refused: exit code 3.
    Refused(String),
    /// A file with the export's name already exists with other bytes.
    Exists(PathBuf),
    Runtime(RuntimeError),
}

impl ExternalExportError {
    pub fn is_not_found(&self) -> bool {
        match self {
            Self::NotFound(_) => true,
            Self::Runtime(RuntimeError::Remote(error)) => error.code == ErrorCode::NotFound,
            _ => false,
        }
    }

    /// The target or the daemon refused the export as asked.
    pub fn is_refused(&self) -> bool {
        match self {
            Self::Refused(_) => true,
            Self::Runtime(RuntimeError::Remote(error)) => {
                matches!(error.code, ErrorCode::InvalidRequest | ErrorCode::Conflict)
            }
            _ => false,
        }
    }
}

impl fmt::Display for ExternalExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(message) | Self::Refused(message) => f.write_str(message),
            Self::Exists(path) => write!(
                f,
                "A file named {} already exists; nothing was overwritten.",
                path.display()
            ),
            Self::Runtime(RuntimeError::Remote(error)) => f.write_str(&error.message),
            Self::Runtime(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ExternalExportError {}

impl From<RuntimeError> for ExternalExportError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<io::Error> for ExternalExportError {
    fn from(error: io::Error) -> Self {
        Self::Runtime(RuntimeError::Io(error))
    }
}

impl From<ExternalListError> for ExternalExportError {
    fn from(error: ExternalListError) -> Self {
        if error.is_not_found() {
            Self::NotFound(error.to_string())
        } else {
            Self::Refused(error.to_string())
        }
    }
}

fn refused(message: impl Into<String>) -> ExternalExportError {
    ExternalExportError::Refused(message.into())
}

/// Where the new file goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    /// A Claude Code projects directory, or Quip's own directory when the
    /// folder's slug is too long to compute (`fallback`).
    Claude { dir: PathBuf, fallback: bool },
    /// The Codex home; the date folders under `sessions/` come with the
    /// rendered file.
    Codex { home: PathBuf },
    /// A new file in the folder the user selected.
    Antigravity { dir: PinnedDirectory },
}

/// The Codex provider an export stamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderReport {
    pub choice: ProviderChoice,
    /// Recent interactive threads that were checked.
    pub recent_checked: usize,
    /// The provider most of them use when it differs from the stamped one.
    pub recent_other: Option<String>,
}

/// An export target as the client resolved it. Nothing has reached the
/// daemon.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedExport {
    pub agent: ExternalAgent,
    pub destination: Destination,
    /// The folder the session is recorded in and resumed from.
    pub cwd: String,
    pub capacity: TargetCapacity,
    /// The model that sized the export, as shown.
    pub model: String,
    /// Where the model came from, as shown.
    pub model_source: String,
    /// The window details for the JSON report.
    pub window: Value,
    pub provider: Option<ProviderReport>,
    pub notices: Vec<Notice>,
    pub warnings: Vec<String>,
    pub target: ExternalTarget,
}

/// `name` without a `claude/` or `codex/` provider prefix, as Quip names
/// external models.
fn strip_prefix(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("claude/")
        .or_else(|| name.strip_prefix("codex/"))
        .unwrap_or(name)
}

fn layer_notices(errors: &[quip_external_config::ConfigError]) -> Vec<Notice> {
    errors
        .iter()
        .map(|error| Notice {
            code: guidance::CONFIG_LAYER_IGNORED.code,
            text: guidance::CONFIG_LAYER_IGNORED.render(&[("error", &error.to_string())]),
        })
        .collect()
}

/// Reads at most 4 KiB of a small text file.
fn read_small(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// The checked-out branch of the repository holding `cwd`, read from its
/// `HEAD` without running git. A detached head has no branch.
pub fn git_branch(cwd: &Path) -> Option<String> {
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(metadata) = std::fs::metadata(&dot_git) else {
            continue;
        };
        let git_dir = if metadata.is_dir() {
            dot_git
        } else {
            let pointer = read_small(&dot_git)?;
            let target = pointer.trim().strip_prefix("gitdir:")?.trim();
            dir.join(target)
        };
        let head = read_small(&git_dir.join("HEAD"))?;
        let branch = head.trim().strip_prefix("ref: refs/heads/")?;
        let plain = !branch.is_empty()
            && branch.len() <= 1_024
            && !branch.chars().any(|c| c.is_control() || c == ' ');
        return plain.then(|| branch.to_owned());
    }
    None
}

/// The directory a Claude Code export goes to.
fn claude_destination(
    config_dir: &Path,
    cwd: &Path,
    paths: &RuntimePaths,
) -> Result<(PathBuf, bool), ExternalExportError> {
    let fallback = || (paths.state.join("interchange/claude-sessions"), true);
    match projects_dir(config_dir, cwd).map_err(|error| refused(error.to_string()))? {
        ProjectsDir::Exact { path, .. } => Ok((path, false)),
        // Long slugs end in a hash Quip cannot compute. A directory that
        // already holds a session recorded here is this folder's.
        ProjectsDir::Existing { .. } => {
            let listing = claude_discover::list(
                config_dir,
                &Scope::Cwd(cwd.to_owned()),
                1,
                DiscoveryLimits::default(),
            )
            .map_err(|error| refused(error.to_string()))?;
            Ok(listing
                .sessions
                .first()
                .and_then(|listed| listed.file.path.parent().map(Path::to_owned))
                .map_or_else(fallback, |dir| (dir, false)))
        }
        ProjectsDir::Unresolved { .. } => Ok(fallback()),
    }
}

fn claude_model_source(source: ModelSource) -> String {
    match source {
        ModelSource::Requested => "flag".to_owned(),
        ModelSource::AnthropicModel(from) => format!("ANTHROPIC_MODEL ({})", from.label()),
        ModelSource::Setting(layer) => format!("model ({})", layer.label()),
        ModelSource::AnthropicDefaultModel(from) => {
            format!("ANTHROPIC_DEFAULT_MODEL ({})", from.label())
        }
        ModelSource::Default => "default".to_owned(),
    }
}

fn resolve_claude(
    env: &EnvView,
    options: &ExternalExportOptions,
    cwd: &Path,
    paths: &RuntimePaths,
    spawner: &dyn Spawner,
) -> Result<ResolvedExport, ExternalExportError> {
    let (config_dir, _) = store_dir(env, ExternalAgent::ClaudeCode)?;
    let cwd_text = canonical_dir(cwd).map_err(ExternalExportError::Refused)?;
    let cwd = Path::new(&cwd_text);
    let settings = ClaudeSettings::load(&RealFs, &config_dir, Platform::current(), env);
    let mut notices = layer_notices(&settings.errors);
    let effective = claude_config::env::effective(env, &settings);
    let requested = options.model.as_deref().map(strip_prefix);
    let model = resolve_model(requested, &effective, &settings);
    let window = working_window(&model, &effective, &settings);
    if !window.known_model {
        notices.push(Notice {
            code: "claude.unknown_model",
            text: format!(
                "Unknown Claude model {}; sizing for {}K.",
                model.id,
                window.context / 1_000
            ),
        });
    }
    notices.extend(project_notice(&RealFs, cwd, env));
    let capacity = target_capacity(CapacityTarget::Claude(&window));
    let (dir, fallback) = claude_destination(&config_dir, cwd, paths)?;
    if fallback {
        notices.push(Notice {
            code: "claude.long_slug",
            text: format!(
                "This folder's Claude Code project directory cannot be computed, so the session is written to {} and resumed by its path.",
                dir.display()
            ),
        });
    }
    let target = ExternalTarget::ClaudeCode {
        cwd: cwd_text.clone(),
        model: requested
            .filter(|model| !model.is_empty())
            .map(str::to_owned),
        version: claude_version(spawner, env),
        git_branch: git_branch(cwd),
    };
    Ok(ResolvedExport {
        agent: ExternalAgent::ClaudeCode,
        destination: Destination::Claude { dir, fallback },
        cwd: cwd_text,
        capacity,
        model: model.id.clone(),
        model_source: claude_model_source(model.source),
        window: json!(window),
        provider: None,
        notices,
        warnings: Vec::new(),
        target,
    })
}

/// Milliseconds since the epoch of the newest Codex configuration file.
fn newest_config_ms(view: &CodexConfigView) -> u64 {
    let mut files: Vec<PathBuf> = view.layers.iter().map(|layer| layer.path.clone()).collect();
    files.push(view.home.join("config.toml"));
    files.extend([SYSTEM_CONFIG, MANAGED_CONFIG, REQUIREMENTS].map(PathBuf::from));
    files
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
        .filter_map(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX))
        .max()
        .unwrap_or(0)
}

/// The providers of the newest interactive threads written after the
/// configuration last changed, newest first. Quip's own exports are not
/// evidence of what the user runs.
fn recent_providers(view: &CodexConfigView) -> Vec<String> {
    let since = newest_config_ms(view);
    let Ok(listing) = codex_discover::list(
        &view.home,
        &Scope::All,
        false,
        RECENT_THREADS * 4,
        DiscoveryLimits::default(),
    ) else {
        return Vec::new();
    };
    listing
        .sessions
        .into_iter()
        .filter(|row| row.file.modified_ms > since)
        .filter(|row| matches!(row.summary.source.as_deref(), Some("cli" | "vscode")))
        .filter(|row| row.summary.originator.as_deref() != Some("quip"))
        .filter_map(|row| row.summary.model_provider)
        .take(RECENT_THREADS)
        .collect()
}

/// The most common provider in `recent` other than `chosen`, if any thread
/// disagrees. Ties go to the newer thread.
fn disagreeing(recent: &[String], chosen: &str) -> Option<String> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (age, id) in recent.iter().enumerate() {
        if id != chosen {
            let entry = counts.entry(id).or_insert((0, age));
            entry.0 += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.0.cmp(&b.1.0).then(b.1.1.cmp(&a.1.1)))
        .map(|(id, _)| id.to_owned())
}

/// Provider ids come from files: show only plain ids.
fn shown_id(id: &str) -> &str {
    let plain = (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if plain { id } else { "<id>" }
}

/// The provider an export stamps: `requested` when it is configured and not
/// against a pinned provider, else the one Codex resolves, which must be
/// configured. Either way Codex could resume the thread.
fn choose_provider(
    view: &CodexConfigView,
    requested: Option<&str>,
) -> Result<ProviderChoice, ExternalExportError> {
    let choice = match requested {
        Some(id) => override_provider(view, id).map_err(|error| refused(error.to_string()))?,
        None => effective_provider(view),
    };
    if !choice.configured {
        return Err(refused(format!(
            "Codex selects provider \"{}\", but no configuration for it is readable; Codex would refuse to resume this thread.",
            shown_id(&choice.id)
        )));
    }
    Ok(choice)
}

fn codex_model(
    options: &ExternalExportOptions,
    view: &CodexConfigView,
    entries: &[CatalogEntry],
    config: &catalog::WindowConfig,
) -> (Option<String>, String, Option<CatalogEntry>) {
    let find = |slug: &str| entries.iter().find(|entry| entry.slug == slug).cloned();
    if let Some(model) = options.model.as_deref().map(strip_prefix)
        && !model.is_empty()
    {
        return (Some(model.to_owned()), "flag".to_owned(), find(model));
    }
    if let Some((model, layer)) = view.model() {
        return (
            Some(model.to_owned()),
            format!("model ({})", layer.kind.label()),
            find(model),
        );
    }
    let defaults = catalog::default_model(entries, None);
    if let Some(entry) = defaults.agreed() {
        return (
            Some(entry.slug.clone()),
            "default".to_owned(),
            Some(entry.clone()),
        );
    }
    // Which default applies depends on the login type, which Quip does not
    // read; the smaller window is the safe one.
    let smaller = [defaults.chatgpt, defaults.api]
        .into_iter()
        .flatten()
        .min_by_key(|entry| catalog::window(Some(entry), config).working);
    match smaller {
        Some(entry) => (
            Some(entry.slug.clone()),
            "default (depends on login type)".to_owned(),
            Some(entry.clone()),
        ),
        None => (None, "default".to_owned(), None),
    }
}

fn resolve_codex(
    env: &EnvView,
    options: &ExternalExportOptions,
    cwd: &Path,
    spawner: &dyn Spawner,
) -> Result<ResolvedExport, ExternalExportError> {
    let (home_path, _) = store_dir(env, ExternalAgent::Codex)?;
    let home = codex_config::home(env, &RealFs).map_err(ExternalListError::from)?;
    let cwd_text = canonical_dir(cwd).map_err(ExternalExportError::Refused)?;
    let cwd = Path::new(&cwd_text);
    let fs: &dyn Fs = &RealFs;
    let view = CodexConfigView::load(&CodexInput {
        env,
        fs,
        home: &home,
        cwd,
        platform: Platform::current(),
        profile: None,
    });
    if let Err(error) = view.check_profiles(None) {
        return Err(refused(view.legacy_profile_text(
            &error,
            env,
            guidance::CODEX_LEGACY_PROFILE_EXPORT,
        )));
    }
    let choice = choose_provider(&view, options.codex_provider.as_deref())?;
    let mut notices = view.notices.clone();
    notices.extend(layer_notices(&view.errors));
    let mut warnings = Vec::new();
    let recent = recent_providers(&view);
    let recent_other = disagreeing(&recent, &choice.id);
    if let Some(other) = &recent_other
        && choice.source != ProviderSource::Override
    {
        let (other, chosen) = (shown_id(other), shown_id(&choice.id));
        warnings.push(format!(
            "your recent Codex threads use provider \"{other}\"; Codex's config selects \"{chosen}\", and the export uses \"{chosen}\". If you run Codex with -c model_provider={other} or through managed settings, export again with --codex-provider {other}."
        ));
    }
    let version = codex_version(spawner, env);
    let loaded = catalog::load(&view, fs, spawner, env, version.as_deref());
    notices.extend(layer_notices(&loaded.errors));
    let config = view.window_config();
    let (model, model_source, entry) = codex_model(options, &view, &loaded.entries, &config);
    let (window, assumed): (CodexWindow, bool) = if loaded.source == CatalogSource::Unavailable {
        notices.push(Notice {
            code: "codex.catalog_unavailable",
            text: "Codex model catalog unavailable; assuming 272K.".to_owned(),
        });
        let assumed = CatalogEntry {
            context_window: Some(ASSUMED_CONTEXT_WINDOW),
            ..CatalogEntry::default()
        };
        (catalog::window(Some(&assumed), &config), true)
    } else {
        if entry.is_none()
            && let Some(model) = &model
        {
            notices.push(Notice {
                code: "codex.unknown_model",
                text: format!(
                    "Model {model} is not in the Codex catalog; sizing for {}K.",
                    catalog::FALLBACK_CONTEXT_WINDOW / 1_000
                ),
            });
        }
        let window = catalog::window(entry.as_ref(), &config);
        (window, window.assumed)
    };
    let capacity = target_capacity(CapacityTarget::Codex {
        window: &window,
        config: &config,
        max_items: None,
    });
    let target = ExternalTarget::Codex {
        cwd: cwd_text.clone(),
        model_provider: choice.id.clone(),
        cli_version: version.unwrap_or_else(|| UNKNOWN_CODEX_VERSION.to_owned()),
        utc_offset_seconds: options.utc_offset_seconds,
    };
    Ok(ResolvedExport {
        agent: ExternalAgent::Codex,
        destination: Destination::Codex { home: home_path },
        cwd: cwd_text,
        capacity,
        model: model.unwrap_or_else(|| "unknown".to_owned()),
        model_source,
        window: json!({
            "context_window": window.context_window,
            "effective": window.effective,
            "auto_compact": window.auto_compact,
            "working": window.working,
            "catalog": loaded.source,
            "assumed": assumed,
        }),
        provider: Some(ProviderReport {
            choice,
            recent_checked: recent.len(),
            recent_other,
        }),
        notices,
        warnings,
        target,
    })
}

/// Antigravity has no history-seeding API or known destination window.
/// Size a local handoff against the user's requested document budget.
pub fn antigravity_target(cwd: &Path, budget: u64) -> Result<ResolvedExport, ExternalExportError> {
    if !(MIN_USABLE_TOKENS..=MAX_BUDGET_TOKENS).contains(&budget) {
        return Err(ExternalExportError::Refused(format!(
            "Choose a history budget of {MIN_USABLE_TOKENS} to {MAX_BUDGET_TOKENS} tokens."
        )));
    }
    let cwd = canonical_dir(cwd).map_err(ExternalExportError::Refused)?;
    let dir = PinnedDirectory::open(Path::new(&cwd))?;
    Ok(ResolvedExport {
        agent: ExternalAgent::Antigravity,
        destination: Destination::Antigravity { dir },
        target: ExternalTarget::Antigravity { cwd: cwd.clone() },
        cwd,
        capacity: TargetCapacity {
            limit_tokens: budget,
            overhead_tokens: 0,
            first_turn_tokens: 0,
            item_cap: None,
            counter: TokenCounter::QuipConservative,
            image_tier: None,
            source: CapacitySource::User,
        },
        model: "unknown".into(),
        model_source: "local document".into(),
        window: Value::Null,
        provider: None,
        notices: vec![Notice {
            code: "antigravity.markdown",
            text: "Creates a private Markdown file in this folder. Select it in Antigravity's @ menu. Quip will leave the file here and send nothing to Antigravity.".into(),
        }],
        warnings: vec![],
    })
}

/// Resolves what the user's Claude Code or Codex would use in `cwd`. Only
/// `claude --version`, `codex --version` and `codex debug models --bundled`
/// are run, each with a fresh empty home.
pub fn resolve_export_target(
    env: &EnvView,
    options: &ExternalExportOptions,
    cwd: &Path,
    paths: &RuntimePaths,
    spawner: &dyn Spawner,
) -> Result<ResolvedExport, ExternalExportError> {
    match options.agent {
        ExternalAgent::ClaudeCode => resolve_claude(env, options, cwd, paths, spawner),
        ExternalAgent::Codex => resolve_codex(env, options, cwd, spawner),
        ExternalAgent::Antigravity => Err(ExternalExportError::Refused(
            "Use antigravity_target with an explicit document budget.".into(),
        )),
    }
}

/// One export: the chat, the node it ends at, the fit, and the identity
/// that makes a repeat render the same bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalExportRequestOptions {
    pub session_id: SessionId,
    pub node: Option<NodeId>,
    pub policy: FitPolicy,
    pub command_id: CommandId,
    pub created_at: TimestampMs,
    /// The export runs in a process of the chat itself: `QUIP_SESSION_ID`
    /// names `session_id` ([`ExternalExportRequest::from_chat`]).
    pub from_chat: bool,
}

async fn transfer(
    client: &mut Client,
    action: SessionTransferAction,
) -> Result<SessionTransferResult, ExternalExportError> {
    match client
        .request(ClientAction::SessionTransfer(Box::new(action)))
        .await?
    {
        ServerResult::SessionTransfer(result) => Ok(*result),
        _ => Err(
            RuntimeError::State("daemon returned an unexpected transfer response".into()).into(),
        ),
    }
}

/// Has the daemon render the export. Unless it is a dry run, the bytes stay
/// staged on this connection for [`write_external_export`].
pub async fn prepare_external_export(
    client: &mut Client,
    resolved: &ResolvedExport,
    request: ExternalExportRequestOptions,
    dry_run: bool,
) -> Result<ExternalExportPrepared, ExternalExportError> {
    let action = SessionTransferAction::ExportExternal(Box::new(ExternalExportRequest {
        command_id: request.command_id,
        session_id: request.session_id,
        node: request.node,
        target: resolved.target.clone(),
        capacity: resolved.capacity.clone(),
        policy: request.policy,
        created_at: request.created_at,
        dry_run,
        from_chat: request.from_chat,
    }));
    match transfer(client, action).await? {
        SessionTransferResult::ExportedExternal(prepared)
            if prepared.agent == resolved.agent && prepared.staged != dry_run =>
        {
            Ok(*prepared)
        }
        _ => Err(RuntimeError::State("daemon returned an unexpected export result".into()).into()),
    }
}

/// The written file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenExport {
    pub path: PathBuf,
    /// False when a retry found the same bytes already there.
    pub written: bool,
}

fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
}

/// Reads the staged export, checks it, and writes it as a new file. An
/// identical file already there counts as written; any other file there is
/// left alone and the export fails.
pub async fn write_external_export(
    client: &mut Client,
    resolved: &ResolvedExport,
    prepared: &ExternalExportPrepared,
) -> Result<WrittenExport, ExternalExportError> {
    let mut bytes = Vec::with_capacity(usize::try_from(prepared.length).unwrap_or(0));
    while (bytes.len() as u64) < prepared.length {
        let offset = bytes.len() as u64;
        let length = (prepared.length - offset).min(SESSION_TRANSFER_CHUNK_BYTES as u64) as u32;
        let SessionTransferResult::Data {
            offset: returned,
            base64,
        } = transfer(client, SessionTransferAction::Read { offset, length }).await?
        else {
            return Err(
                RuntimeError::State("daemon returned unexpected export data".into()).into(),
            );
        };
        let chunk = STANDARD
            .decode(base64)
            .map_err(|_| RuntimeError::State("daemon returned invalid export data".into()))?;
        if returned != offset || chunk.is_empty() || chunk.len() > length as usize {
            return Err(RuntimeError::State("daemon returned misplaced export data".into()).into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let _ = transfer(client, SessionTransferAction::Close).await;
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if bytes.len() as u64 != prepared.length || digest != prepared.sha256 {
        return Err(RuntimeError::State("the export changed while it was read".into()).into());
    }
    publish_export(
        &resolved.destination,
        prepared.agent,
        &prepared.file_name,
        prepared.date_dirs.as_ref(),
        &bytes,
    )
}

fn publish_export(
    destination: &Destination,
    agent: ExternalAgent,
    name: &str,
    date_dirs: Option<&[String; 3]>,
    bytes: &[u8],
) -> Result<WrittenExport, ExternalExportError> {
    if !safe_component(name) {
        return Err(RuntimeError::State("daemon named an unusable export file".into()).into());
    }
    let write = |dir: &Path| {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        create_new(dir, name, bytes)
    };
    let created = match (destination, date_dirs) {
        (Destination::Claude { dir, .. }, None) => write(dir)?,
        (Destination::Antigravity { dir }, None)
            if agent == ExternalAgent::Antigravity && name.ends_with(".md") =>
        {
            dir.create_new(name, bytes)?
        }
        (Destination::Codex { home }, Some(parts)) if parts.iter().all(|p| safe_component(p)) => {
            let dir = parts
                .iter()
                .fold(home.join("sessions"), |dir, part| dir.join(part));
            write(&dir)?
        }
        _ => {
            return Err(
                RuntimeError::State("daemon returned an export for another target".into()).into(),
            );
        }
    };
    match created {
        Created::Written { path } => Ok(WrittenExport {
            path,
            written: true,
        }),
        Created::AlreadyExists {
            path,
            same_bytes: true,
        } => Ok(WrittenExport {
            path,
            written: false,
        }),
        Created::AlreadyExists { path, .. } => Err(ExternalExportError::Exists(path)),
    }
}

/// Discards a staged export without writing anything.
pub async fn close_external_export(client: &mut Client) -> Result<(), ExternalExportError> {
    transfer(client, SessionTransferAction::Close).await?;
    Ok(())
}

/// The command that continues the export, as argv. A session outside
/// Claude Code's projects directory is resumed by its path.
pub fn resume_command(
    resolved: &ResolvedExport,
    prepared: &ExternalExportPrepared,
    written: Option<&WrittenExport>,
) -> Vec<String> {
    match (&resolved.destination, written) {
        (Destination::Antigravity { .. }, _) => Vec::new(),
        (Destination::Claude { fallback: true, .. }, Some(written)) => vec![
            "claude".into(),
            "--resume".into(),
            written.path.display().to_string(),
        ],
        (Destination::Claude { .. }, _) => vec![
            "claude".into(),
            "--resume".into(),
            prepared.external_session_id.clone(),
        ],
        (Destination::Codex { .. }, _) => vec![
            "codex".into(),
            "resume".into(),
            prepared.external_session_id.clone(),
        ],
    }
}

/// The JSON report of an export or a dry run (`written` is `None`).
pub fn export_report(
    session_id: SessionId,
    resolved: &ResolvedExport,
    prepared: &ExternalExportPrepared,
    written: Option<&WrittenExport>,
) -> Value {
    let (verbatim, condensed, summarized, over_budget) = match prepared.fit.outcome {
        FitOutcome::Verbatim | FitOutcome::AllFull => (prepared.turns, 0, 0, false),
        FitOutcome::Tiered {
            full_turns,
            conversation_turns,
            elided_turns,
            over_budget,
            ..
        } => (full_turns, conversation_turns, elided_turns, over_budget),
    };
    let plan = match prepared.fit.outcome {
        FitOutcome::Verbatim => "verbatim",
        FitOutcome::AllFull => "all_full",
        FitOutcome::Tiered { .. } => "tiered",
    };
    let mut notices: Vec<String> = resolved
        .notices
        .iter()
        .map(|notice| notice.text.clone())
        .collect();
    notices.extend(prepared.notices.iter().cloned());
    let mut report = json!({
        "type": "export_result",
        "target": match resolved.agent {
            ExternalAgent::ClaudeCode => "claude",
            ExternalAgent::Codex => "codex",
            ExternalAgent::Antigravity => "antigravity",
        },
        "chat_id": session_id,
        "head": prepared.head,
        "external_session_id": prepared.external_session_id,
        "file": prepared.file_name,
        "capacity": {
            "limit_tokens": resolved.capacity.limit_tokens,
            "usable_tokens": resolved.capacity.usable_tokens(),
            "source": resolved.capacity.source,
            "model": resolved.model,
            "model_source": resolved.model_source,
            "window": resolved.window,
        },
        "fit": {
            "plan": plan,
            "budget_tokens": prepared.fit.budget_tokens,
            "estimated_tokens": prepared.fit.estimated_tokens,
            "counter": prepared.fit.counter,
            "turns": prepared.turns,
            "verbatim_turns": verbatim,
            "condensed_turns": condensed,
            "summarized_turns": summarized,
            "items": prepared.items,
            "over_budget": over_budget,
            "condensed": prepared.condensed,
            "summary": {"kind": if summarized > 0 { "extractive" } else { "none" }},
        },
        "warnings": resolved.warnings,
        "notices": notices,
        "redactions": prepared.redactions,
        "images_omitted": prepared.images_omitted,
        "stored_omitted": prepared.stored_omitted,
        "thinking_omitted": prepared.thinking_omitted,
        "in_flight_excluded": prepared.in_flight_excluded,
        "length": prepared.length,
        "sha256": prepared.sha256,
        "resume_cwd": resolved.cwd,
    });
    if let Some(provider) = &resolved.provider {
        report["provider"] = json!({
            "id": provider.choice.id,
            "source": provider.choice.source,
            "configured": provider.choice.configured,
            "recent_threads_checked": provider.recent_checked,
            "recent_threads_agree": provider.recent_other.is_none(),
            "recent_threads_provider": provider.recent_other,
        });
    }
    match written {
        Some(written) => {
            report["path"] = json!(written.path);
            report["written"] = json!(written.written);
            report["resume"] = json!(resume_command(resolved, prepared, Some(written)));
        }
        None => {
            report["dry_run"] = json!(true);
            report["resume"] = Value::Null;
        }
    }
    if resolved.agent == ExternalAgent::Antigravity {
        report["external_session_id"] = Value::Null;
        report["resume"] = Value::Null;
        report["format"] = json!("markdown");
        report["next_step"] =
            json!("Select this file in Antigravity's @ menu and give a new instruction.");
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_refuses_a_folder_exchanged_after_preview() {
        use std::os::unix::fs::symlink;
        for replacement in ["missing", "fresh", "link"] {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path().join("chosen");
            let moved = root.path().join("moved");
            let other = root.path().join("other");
            std::fs::create_dir(&folder).unwrap();
            std::fs::create_dir(&other).unwrap();
            let preview = antigravity_target(&folder, 32_000).unwrap();
            std::fs::rename(&folder, &moved).unwrap();
            match replacement {
                "missing" => {}
                "fresh" => std::fs::create_dir(&folder).unwrap(),
                _ => symlink(&other, &folder).unwrap(),
            }
            let result = publish_export(
                &preview.destination,
                ExternalAgent::Antigravity,
                "chat.md",
                None,
                b"private",
            );
            assert!(result.unwrap_err().to_string().contains("folder changed"));
            assert_eq!(folder.exists(), replacement != "missing");
            for path in [&moved, &other, &folder] {
                if path.exists() {
                    assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
                }
            }
        }
    }

    #[test]
    fn a_handoff_is_private_and_never_replaces_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let preview = antigravity_target(root.path(), 32_000).unwrap();
        let save = |bytes: &[u8]| {
            publish_export(
                &preview.destination,
                ExternalAgent::Antigravity,
                "chat.md",
                None,
                bytes,
            )
        };
        let file = save(b"private").unwrap();
        assert!(file.written);
        assert_eq!(file.path, Path::new(&preview.cwd).join("chat.md"));
        let mode = std::fs::metadata(&file.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!save(b"private").unwrap().written);
        assert!(matches!(
            save(b"different"),
            Err(ExternalExportError::Exists(_))
        ));
        assert_eq!(std::fs::read(&file.path).unwrap(), b"private");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn the_branch_comes_from_head_without_running_git() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(git_branch(&nested).as_deref(), Some("feature/x"));
        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(&nested), None);
        // A worktree's `.git` file points at its own git directory.
        let worktree = root.path().join("worktree");
        let git_dir = root.path().join("gitdirs/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/work\n").unwrap();
        assert_eq!(git_branch(&worktree).as_deref(), Some("work"));
        assert_eq!(git_branch(&root.path().join("gitdirs")), None);
    }

    #[test]
    fn the_most_common_disagreeing_provider_is_named() {
        let ids = |list: &[&str]| list.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        assert_eq!(disagreeing(&ids(&["a", "a"]), "a"), None);
        assert_eq!(disagreeing(&[], "a"), None);
        assert_eq!(
            disagreeing(&ids(&["b", "c", "c", "a"]), "a").as_deref(),
            Some("c")
        );
        // A tie goes to the newer thread.
        assert_eq!(
            disagreeing(&ids(&["c", "b", "b", "c"]), "a").as_deref(),
            Some("c")
        );
        assert_eq!(shown_id("lb-1.local"), "lb-1.local");
        assert_eq!(shown_id("bad id\n"), "<id>");
    }

    #[test]
    fn model_prefixes_are_stripped() {
        assert_eq!(strip_prefix("claude/claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(strip_prefix(" codex/gpt-5.5 "), "gpt-5.5");
        assert_eq!(strip_prefix("opus"), "opus");
    }

    fn codex_view(files: &[(&str, &str)]) -> (tempfile::TempDir, CodexConfigView) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("home/u/.codex")).unwrap();
        std::fs::create_dir_all(root.path().join("work")).unwrap();
        for (path, text) in files {
            let host = root.path().join(path.trim_start_matches('/'));
            std::fs::create_dir_all(host.parent().unwrap()).unwrap();
            std::fs::write(host, text).unwrap();
        }
        let fs = quip_external_config::RootedFs::new(root.path()).unwrap();
        let env = EnvView::new().with("HOME", "/home/u");
        let home = codex_config::home(&env, &fs).unwrap();
        let view = CodexConfigView::load(&CodexInput {
            env: &env,
            fs: &fs,
            home: &home,
            cwd: Path::new("/work"),
            platform: Platform::Linux,
            profile: None,
        });
        (root, view)
    }

    #[test]
    fn only_configured_unpinned_providers_are_stamped() {
        const USER: &str = "/home/u/.codex/config.toml";
        let (_root, view) = codex_view(&[(
            USER,
            "model_provider = \"lb\"\n[model_providers.lb]\n[model_providers.spare]\n",
        )]);
        assert_eq!(choose_provider(&view, None).unwrap().id, "lb");
        assert_eq!(choose_provider(&view, Some("spare")).unwrap().id, "spare");
        assert_eq!(choose_provider(&view, Some("openai")).unwrap().id, "openai");
        let unconfigured = choose_provider(&view, Some("ghost")).unwrap_err();
        assert!(unconfigured.is_refused(), "{unconfigured}");
        assert!(unconfigured.to_string().contains("\"ghost\""));

        let (_root, view) = codex_view(&[(USER, "model_provider = \"ghost\"\n")]);
        let error = choose_provider(&view, None).unwrap_err();
        assert!(error.is_refused());
        assert_eq!(
            error.to_string(),
            "Codex selects provider \"ghost\", but no configuration for it is readable; Codex would refuse to resume this thread."
        );

        let (_root, view) = codex_view(&[
            (
                "/etc/codex/requirements.toml",
                "model_provider = \"corp\"\n",
            ),
            (
                USER,
                "model_provider = \"lb\"\n[model_providers.lb]\n[model_providers.corp]\n",
            ),
        ]);
        assert_eq!(choose_provider(&view, None).unwrap().id, "corp");
        let pinned = choose_provider(&view, Some("lb")).unwrap_err();
        assert!(pinned.is_refused());
        assert!(pinned.to_string().contains("pin"), "{pinned}");
    }
}
