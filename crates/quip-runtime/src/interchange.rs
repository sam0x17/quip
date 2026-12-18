//! Daemon side of Claude Code and Codex imports: verifying an uploaded
//! bundle, converting it once per inspection, and committing it as a new
//! chat.
//!
//! The client reads the user's files and uploads them as one bundle; the
//! daemon never opens a path from a transcript, and only the daemon
//! decompresses a `.jsonl.zst` rollout. A conversion is cached on the
//! connection under a key covering everything it depends on, so a commit
//! that follows its inspection reuses it and anything else converts again.

use crate::{
    environment::EnvironmentStore,
    execution::{ImportDestination, protocol, store_error},
    lifecycle::Activity,
    now_ms,
    transfer::{StagedFile, TransferServices, blocking},
};
use quip_agent::{
    compaction::{CompactionPolicy, FixedContextCosts},
    interchange::{
        fit::{fit_import, index_import, quip_capacity},
        import::{
            CONVERTER_VERSION, ImportError, ImportOptions, ImportSource, prepare_antigravity,
            prepare_claude, prepare_codex,
        },
        ledger::{
            SourceFacts, claude_facts, codex_facts, finding_counts, ledger_nodes, missing_sidecars,
        },
    },
    secrets::KnownSecrets,
};
use quip_external_session::{
    bundle::{self, BundleAgent, BundleError, DecodedBundle, Encoding},
    claude::read as claude,
    codex::read as codex,
    lines::{self, LineLimits, WindowLimits},
    sanitize,
};
use quip_store::{
    BlobStore, ForeignCheckpoint, ForeignImportDetails, ForeignImportRequest,
    ForeignImportRevision, ForeignSourceIdentity, PreparedForeignImport, PreparedForeignNode,
};
use quip_types::*;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{BufRead, Read},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Semaphore;

type Reply<T> = std::result::Result<T, ProtocolError>;

/// The Quip chat an import is fitted to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImportTarget {
    pub(crate) capacity: TargetCapacity,
    pub(crate) image_tokens: u64,
}

impl ImportTarget {
    pub(crate) fn new(
        policy: CompactionPolicy,
        fixed: FixedContextCosts,
        image_tokens: u64,
    ) -> Self {
        Self {
            capacity: quip_capacity(policy, fixed, false),
            image_tokens,
        }
    }

    /// A daemon without inference fits imports to a 64 Ki-token chat.
    pub(crate) fn fallback() -> Self {
        let policy = CompactionPolicy::for_capacity(65_536, 8_192)
            .expect("the fallback import capacity is a valid policy");
        Self::new(
            policy,
            FixedContextCosts::default(),
            quip_models::vision::ImageTokenProfile::default().unknown_image_tokens(),
        )
    }
}

/// What the daemon needs for foreign imports besides the journal.
#[derive(Clone)]
pub(crate) struct ForeignServices {
    /// `None` for a daemon without inference.
    destination: Option<Arc<ImportDestination>>,
    pub(crate) environments: Option<Arc<EnvironmentStore>>,
    /// How many conversions ran; tests check that a commit reuses one.
    pub(crate) conversions: Arc<AtomicU64>,
    /// What one transcript may hold, and the window of turns that become
    /// nodes.
    pub(crate) lines: LineLimits,
    pub(crate) window: WindowLimits,
}

impl ForeignServices {
    pub(crate) fn new(
        destination: Option<ImportDestination>,
        environments: Option<EnvironmentStore>,
    ) -> Self {
        Self {
            destination: destination.map(Arc::new),
            environments: environments.map(Arc::new),
            conversions: Arc::new(AtomicU64::new(0)),
            lines: LineLimits::default(),
            window: WindowLimits::default(),
        }
    }

    /// The chat an import inspected or committed now is fitted to. It
    /// follows the custom prompt saved settings give the next turn, and may
    /// read the settings file, so it runs on a blocking thread.
    async fn target(&self, permits: &Arc<Semaphore>) -> Reply<ImportTarget> {
        let Some(destination) = self.destination.clone() else {
            return Ok(ImportTarget::fallback());
        };
        blocking(permits, move || Ok(destination.target())).await
    }
}

/// The parts of a conversion the commit turns into a chat.
#[derive(Clone, Debug)]
pub(crate) struct Parts {
    entries: Vec<PreparedForeignNode>,
    checkpoint: Option<ForeignCheckpoint>,
    details: ForeignImportDetails,
    title: Option<String>,
    source_cwd: Option<String>,
    created_at: Option<TimestampMs>,
    materialized_from_turn: u64,
    read_only: bool,
    policy: Option<FitPolicy>,
}

/// One inspection's result, cached on the connection.
#[derive(Clone, Debug)]
pub(crate) struct Converted {
    pub(crate) key: String,
    pub(crate) identity: ForeignSourceIdentity,
    pub(crate) source_file: String,
    pub(crate) consumed_bytes: u64,
    pub(crate) preview: ForeignImportPreview,
    /// `None` when the same bytes were imported before.
    pub(crate) parts: Option<Parts>,
}

/// The foreign import staged on a connection after its first inspection.
#[derive(Debug)]
pub(crate) struct ForeignStage {
    pub(crate) inspect: ForeignInspect,
    pub(crate) bundle_sha256: String,
    pub(crate) converted: Option<Converted>,
}

fn invalid(message: impl Into<String>) -> ProtocolError {
    protocol(ErrorCode::InvalidRequest, message)
}

fn internal(error: impl std::fmt::Display) -> ProtocolError {
    protocol(ErrorCode::Internal, error.to_string())
}

fn changed() -> ProtocolError {
    protocol(
        ErrorCode::Conflict,
        "The file changed during import; try again.",
    )
}

fn agent_of(agent: BundleAgent) -> ExternalAgent {
    match agent {
        BundleAgent::ClaudeCode => ExternalAgent::ClaudeCode,
        BundleAgent::Codex => ExternalAgent::Codex,
        BundleAgent::Antigravity => ExternalAgent::Antigravity,
    }
}

/// The import format a bundle header names.
pub(crate) fn format_of(agent: BundleAgent) -> SessionImportFormat {
    match agent {
        BundleAgent::ClaudeCode => SessionImportFormat::ClaudeCode,
        BundleAgent::Codex => SessionImportFormat::Codex,
        BundleAgent::Antigravity => SessionImportFormat::Antigravity,
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Identifies one conversion: the staged upload, the bundle, the converter,
/// the destination and every input of the conversion and its checks.
pub(crate) fn prepared_key(
    nonce: &str,
    bundle_sha256: &str,
    inspect: &ForeignInspect,
    target: &ImportTarget,
) -> String {
    let inputs = serde_json::to_vec(&(
        "quip-foreign-import-v1",
        nonce,
        bundle_sha256,
        CONVERTER_VERSION,
        inspect,
        &target.capacity,
        target.image_tokens,
    ))
    .expect("conversion inputs serialize");
    hex(&Sha256::digest(inputs))
}

/// Reads and verifies a staged bundle without decompressing it.
pub(crate) fn read_bundle(reader: impl BufRead) -> Reply<DecodedBundle> {
    bundle::decode(reader).map_err(|error| match error {
        BundleError::Io(error) => internal(error),
        error => invalid(error.to_string()),
    })
}

fn too_large(limit: u64) -> ProtocolError {
    invalid(format!(
        "the transcript is larger than {} MiB",
        limit / (1024 * 1024)
    ))
}

/// Decompresses every zstd frame of a rollout, refusing more than `limit`
/// bytes of output.
fn decompress(bytes: &[u8], limit: u64) -> Reply<Vec<u8>> {
    let corrupt = || invalid("the compressed rollout is not valid zstd");
    let mut source = bytes;
    let mut output = Vec::new();
    while !source.is_empty() {
        let decoder =
            ruzstd::decoding::StreamingDecoder::new(&mut source).map_err(|_| corrupt())?;
        let remaining = (limit + 1).saturating_sub(output.len() as u64);
        decoder
            .take(remaining)
            .read_to_end(&mut output)
            .map_err(|_| corrupt())?;
        if output.len() as u64 > limit {
            return Err(too_large(limit));
        }
    }
    Ok(output)
}

/// The transcript bytes the reader gets: decompressed, and cut at the last
/// complete line.
pub(crate) fn transcript_bytes(bundle: &DecodedBundle) -> Reply<Vec<u8>> {
    let limit = bundle::MAX_TRANSCRIPT_BYTES;
    let mut bytes = match bundle.transcript.encoding {
        Encoding::Identity => bundle.transcript.bytes.to_vec(),
        // A compressed rollout is uploaded whole, so a writer's partial last
        // line is cut here rather than by the client.
        Encoding::Zstd => decompress(&bundle.transcript.bytes, limit)?,
    };
    if bytes.len() as u64 > limit {
        return Err(too_large(limit));
    }
    // A replay is one sealed document. Reject a partial line rather
    // than accepting a prefix of a corrupted transmission.
    if bundle.header.agent != BundleAgent::Antigravity {
        bytes.truncate(lines::snapshot_len(&bytes));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(invalid("the transcript has no complete lines"));
    }
    Ok(bytes)
}

/// The ledger identity of a bundle's transcript.
pub(crate) fn identity_of(bundle: &DecodedBundle) -> ForeignSourceIdentity {
    ForeignSourceIdentity {
        format: agent_of(bundle.header.agent),
        external_session_id: bundle.header.external_session_id.clone(),
        source_path_sha256: bundle.transcript.source.source_path_sha256.clone(),
        consumed_sha256: bundle.transcript_sha256.clone(),
        converter_version: CONVERTER_VERSION,
    }
}

pub(crate) fn valid_cwd(cwd: &str) -> bool {
    cwd.len() <= 16_384 && !cwd.contains('\0') && std::path::Path::new(cwd).is_absolute()
}

/// Checks an inspection's folder against the folder the transcript
/// recorded, as the daemon parsed it.
fn check_cwd(inspect: &ForeignInspect, recorded: Option<&str>) -> Reply<()> {
    if !valid_cwd(&inspect.cwd) {
        return Err(invalid(
            "an import requires an absolute bounded working directory",
        ));
    }
    if let Some(reported) = &inspect.reported_recorded_cwd
        && Some(reported.as_str()) != recorded
    {
        return Err(changed());
    }
    if inspect.cwd_source.is_recorded() && recorded != Some(inspect.cwd.as_str()) {
        return Err(invalid(
            "the chat's folder is not the folder the transcript records",
        ));
    }
    Ok(())
}

/// The credential values of an environment snapshot, which imports and
/// exports redact. No snapshot means no known values.
pub(crate) fn secrets(
    services: &ForeignServices,
    environment: Option<EnvironmentId>,
) -> Reply<KnownSecrets> {
    let Some(id) = environment else {
        return Ok(KnownSecrets::default());
    };
    let store = services
        .environments
        .as_ref()
        .ok_or_else(|| internal("this daemon keeps no environment snapshots"))?;
    let variables = store
        .load(id)
        .map_err(|_| invalid("the chat's environment snapshot is unavailable"))?;
    Ok(KnownSecrets::from_vars(variables.iter().filter_map(
        |(name, value)| Some((name.to_str()?, value.to_str()?)),
    )))
}

/// The preview of bytes that were imported before; nothing is converted.
/// It shows the existing chat's folder, which the import does not change.
fn unchanged(
    key: String,
    bundle: &DecodedBundle,
    inspect: &ForeignInspect,
    revision: &ForeignImportRevision,
) -> Reply<Converted> {
    check_cwd(inspect, revision.source_cwd.as_deref())?;
    let details = &revision.details;
    let mut notices = vec![format!(
        "These bytes were already imported as chat {}; no new chat is created.",
        revision.session_id
    )];
    if revision.cwd != inspect.cwd {
        notices.push(format!(
            "Chat {} runs in {}, not in {}: an existing chat keeps its folder.",
            revision.session_id, revision.cwd, inspect.cwd
        ));
    }
    let preview = ForeignImportPreview {
        agent: agent_of(bundle.header.agent),
        external_session_id: bundle.header.external_session_id.clone(),
        source_file: bundle.transcript.source.source_file.clone(),
        title: revision.title.clone(),
        recorded_cwd: revision.source_cwd.clone(),
        cwd: revision.cwd.clone(),
        cwd_source: revision.cwd_source,
        folder_trusted: false,
        turns: details.turns,
        entries: revision.entry_count,
        materialized_from_turn: revision.materialized_from_turn,
        spliced_harness: details.spliced_harness,
        findings: details.findings,
        redactions: details.redactions,
        read_only: revision.read_only,
        status: ReimportStatus::Unchanged {
            session: revision.session_id,
        },
        fit: None,
        notices,
        prepared_key: key.clone(),
    };
    Ok(Converted {
        key,
        identity: identity_of(bundle),
        source_file: bundle.transcript.source.source_file.clone(),
        consumed_bytes: bundle.transcript.source.consumed_bytes,
        preview,
        parts: None,
    })
}

/// What the readers report beyond the shared facts.
struct ReadExtras {
    recorded: Option<String>,
    missing_sidecars: u32,
    prior: bool,
    compacted: usize,
    unmaterialized: usize,
    oversized_lines: u32,
}

fn conversion_error(error: ImportError) -> ProtocolError {
    match error {
        ImportError::Store(error) => store_error(error),
        error => invalid(error.to_string()),
    }
}

/// Converts a verified bundle: read, convert, check, scrub and fit. Blobs
/// the history references are written to the store; nothing is written to
/// the journal.
fn convert(
    services: &ForeignServices,
    target: &ImportTarget,
    blobs: &BlobStore,
    key: String,
    bundle: &DecodedBundle,
    inspect: &ForeignInspect,
    status: ReimportStatus,
) -> Reply<Converted> {
    services.conversions.fetch_add(1, Ordering::Relaxed);
    let agent = agent_of(bundle.header.agent);
    if !inspect.policy.is_valid() {
        return Err(invalid("the fill share must be from 0.2 to 0.95"));
    }
    let transcript = transcript_bytes(bundle)?;
    let secrets = secrets(services, inspect.environment)?;
    let mut options = ImportOptions::new(&secrets, now_ms());
    for sidecar in &bundle.sidecars {
        options
            .store_sidecar(blobs, sidecar.id.clone(), &sidecar.bytes)
            .map_err(store_error)?;
    }
    let source = ImportSource {
        agent,
        file_name: bundle.transcript.source.source_file.clone(),
        sha256: bundle.transcript_sha256.clone(),
    };
    let (lines, window) = (services.lines, services.window);
    let unreadable = |error: lines::ReadError| invalid(error.to_string());
    let (prepared, facts, extras) = match bundle.header.agent {
        BundleAgent::Antigravity => {
            let read = quip_external_session::antigravity::decode(&transcript)
                .map_err(|e| invalid(e.to_string()))?;
            drop(transcript);
            if read.session_id != bundle.header.external_session_id {
                return Err(invalid(
                    "the replay belongs to a different Antigravity session",
                ));
            }
            check_cwd(inspect, Some(&read.cwd))?;
            let prepared =
                prepare_antigravity(&read, source, blobs, &options).map_err(conversion_error)?;
            let facts = SourceFacts {
                turns: read.turns,
                materialized_from_turn: 1,
                ..SourceFacts::default()
            };
            let extras = ReadExtras {
                recorded: Some(read.cwd),
                missing_sidecars: 0,
                prior: false,
                compacted: 0,
                unmaterialized: 0,
                oversized_lines: 0,
            };
            (prepared, facts, extras)
        }
        BundleAgent::ClaudeCode => {
            let read = claude::read(&transcript, &claude::ReadOptions { lines, window })
                .map_err(unreadable)?;
            drop(transcript);
            check_cwd(inspect, read.cwd.as_deref())?;
            let prepared =
                prepare_claude(&read, source, blobs, &options).map_err(conversion_error)?;
            let extras = ReadExtras {
                recorded: read.cwd.clone(),
                missing_sidecars: missing_sidecars(&read, &prepared.attached_sidecars),
                prior: read.prior.is_some(),
                compacted: read.compacted.len(),
                unmaterialized: read.unmaterialized.len(),
                oversized_lines: read.stats.oversized_lines,
            };
            (prepared, claude_facts(&read), extras)
        }
        BundleAgent::Codex => {
            let read = codex::read(
                &transcript,
                &codex::ReadOptions {
                    lines,
                    window,
                    expected_thread_id: Some(bundle.header.external_session_id.clone()),
                },
            )
            .map_err(unreadable)?;
            drop(transcript);
            if read.stats.thread_id_mismatch {
                return Err(invalid(
                    "the rollout records a different thread id than its file name",
                ));
            }
            check_cwd(inspect, read.meta.cwd.as_deref())?;
            let prepared =
                prepare_codex(&read, source, blobs, &options).map_err(conversion_error)?;
            let extras = ReadExtras {
                recorded: read.meta.cwd.clone(),
                missing_sidecars: 0,
                prior: read.prior.is_some(),
                compacted: read.compacted.len(),
                unmaterialized: read.unmaterialized.len(),
                oversized_lines: read.stats.oversized_lines,
            };
            (prepared, codex_facts(&read), extras)
        }
    };
    if prepared.entries.len() >= quip_store::MAX_FOREIGN_NODES {
        return Err(invalid(format!(
            "the converted history has more than {} entries",
            quip_store::MAX_FOREIGN_NODES
        )));
    }
    let read_only = prepared.read_only();
    let mut findings = finding_counts(&facts, &prepared, extras.missing_sidecars);
    // A read-only chat gets no checkpoint, so the prompts that would only
    // be indexed are not in it.
    if read_only {
        let dropped = u32::try_from(prepared.indexed.len()).unwrap_or(u32::MAX);
        findings.lossy = findings.lossy.saturating_add(dropped);
    }
    let fitted = inspect.fit == FitMode::Auto && !read_only;
    // An import that is not fitted still lists the prompts the source's own
    // compaction or the window left out, in a checkpoint holding only them.
    let indexed = inspect.fit == FitMode::None && !read_only && !prepared.indexed.is_empty();
    let (fit, checkpoint) = if fitted || indexed {
        let session = SessionId::new();
        let branch = BranchId::new();
        let nodes: Vec<ConversationNode> = prepared
            .entries
            .iter()
            .cloned()
            .map(|entry| entry.into_node(session, branch))
            .collect();
        let (capacity, image_tokens) = (&target.capacity, target.image_tokens);
        let fit = if fitted {
            fit_import(
                &prepared,
                &nodes,
                blobs,
                capacity,
                inspect.policy,
                image_tokens,
                &secrets,
            )
            .map(Some)
        } else {
            index_import(
                &prepared,
                &nodes,
                blobs,
                capacity,
                inspect.policy,
                image_tokens,
                &secrets,
            )
        }
        .map_err(|error| invalid(format!("the import cannot be fitted: {error}")))?;
        let checkpoint = fit
            .as_ref()
            .and_then(|fit| fit.checkpoint.clone())
            .map(|checkpoint| ForeignCheckpoint {
                id: NodeId::new(),
                summary: checkpoint.summary,
                first_kept: checkpoint.first_kept,
                system_checkpoint: SystemPatch::default(),
            });
        (fit.filter(|_| fitted).map(|fit| fit.summary), checkpoint)
    } else {
        (None, None)
    };

    let notices = notices(
        (services.lines, services.window),
        agent,
        &facts,
        &extras,
        &status,
        read_only,
        inspect,
    );
    let mut issue_counts = BTreeMap::new();
    for (kind, count) in &prepared.issue_counts {
        let name = serde_json::to_value(kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{kind:?}"));
        issue_counts.insert(name, *count as u64);
    }
    let created_at = prepared.entries.first().map(|entry| entry.created_at);
    let title = prepared.title.clone();
    let source_cwd = prepared.source_cwd.clone();
    let redactions = prepared.redactions;
    let entries = ledger_nodes(prepared.entries);
    // What the commit's transaction would refuse is refused here, before
    // the user confirms anything.
    let source_file = &bundle.transcript.source.source_file;
    quip_store::check_foreign_descriptors(source_file, title.as_deref(), source_cwd.as_deref())
        .and_then(|()| quip_store::check_foreign_entries(&entries, checkpoint.as_ref(), read_only))
        .map_err(|error| match error {
            quip_store::StoreError::Invalid(reason) => invalid(format!(
                "the converted history cannot be imported: {reason}"
            )),
            error => store_error(error),
        })?;
    let total = entries.len() as u64 + u64::from(checkpoint.is_some());
    let details = ForeignImportDetails {
        turns: facts.turns,
        spliced_harness: facts.spliced_harness,
        findings,
        redactions,
        issue_counts,
        sidecars: options.sidecars.values().cloned().collect(),
        fit,
    };
    let preview = ForeignImportPreview {
        agent,
        external_session_id: bundle.header.external_session_id.clone(),
        source_file: bundle.transcript.source.source_file.clone(),
        title: title.clone(),
        recorded_cwd: extras.recorded.clone(),
        cwd: inspect.cwd.clone(),
        cwd_source: inspect.cwd_source,
        folder_trusted: false,
        turns: facts.turns,
        entries: total,
        materialized_from_turn: facts.materialized_from_turn,
        spliced_harness: facts.spliced_harness,
        findings,
        redactions,
        read_only,
        status,
        fit,
        notices,
        prepared_key: key.clone(),
    };
    Ok(Converted {
        key,
        identity: identity_of(bundle),
        source_file: bundle.transcript.source.source_file.clone(),
        consumed_bytes: bundle.transcript.source.consumed_bytes,
        preview,
        parts: Some(Parts {
            entries,
            checkpoint,
            details,
            title,
            source_cwd,
            created_at,
            materialized_from_turn: facts.materialized_from_turn,
            read_only,
            policy: (fitted || indexed).then_some(inspect.policy),
        }),
    })
}

fn notices(
    (lines, window): (LineLimits, WindowLimits),
    agent: ExternalAgent,
    facts: &SourceFacts,
    extras: &ReadExtras,
    status: &ReimportStatus,
    read_only: bool,
    inspect: &ForeignInspect,
) -> Vec<String> {
    let mut notices = Vec::new();
    if let ReimportStatus::EarlierImportExists { session } = status {
        notices.push(format!(
            "An earlier import of this session is chat {session}; this creates a new chat (incremental re-import arrives later)."
        ));
    }
    // A read-only chat gets no checkpoint to list earlier prompts in.
    let (listed, turns_listed) = if read_only {
        (
            "are not in this read-only chat",
            "are not in this read-only chat",
        )
    } else {
        (
            "are listed by text only",
            "are listed by their prompts only",
        )
    };
    if extras.prior {
        notices.push(format!(
            "{} compacted this session; its latest summary opens the imported history and the {} prompts before it {listed}.",
            agent.display_name(),
            extras.compacted
        ));
    }
    if extras.unmaterialized > 0 {
        notices.push(format!(
            "The session is larger than one import holds ({} entries or {} MiB of lines), so turns {} to {} became messages and the {} turns before them {turns_listed}.",
            window.max_entries,
            window.max_bytes / (1024 * 1024),
            facts.materialized_from_turn,
            facts.turns,
            extras.unmaterialized
        ));
    }
    if extras.oversized_lines > 0 {
        notices.push(format!(
            "{} lines over {} MiB were skipped.",
            extras.oversized_lines,
            lines.max_line_bytes / (1024 * 1024)
        ));
    }
    if extras.missing_sidecars > 0 {
        notices.push(format!(
            "{} tool results mention full output that did not come with the upload; their previews are kept.",
            extras.missing_sidecars
        ));
    }
    if read_only {
        notices.push(
            "Quip could not check this history as runnable, so the chat is read-only: you can read it but not continue it."
                .into(),
        );
    } else if inspect.fit == FitMode::None {
        notices.push(
            "The history was not fitted; Quip compacts it before the first turn if it is too large."
                .into(),
        );
    }
    if inspect.cwd_source == CwdSource::Client {
        notices.push(
            "The chat runs in this folder, not the folder the transcript records; pass --use-recorded-cwd to use that one."
                .into(),
        );
    }
    if inspect.environment.is_none() && agent == ExternalAgent::Antigravity {
        notices.push(
            "Quip removed token-shaped secrets and known client credentials before staging this preview."
                .into(),
        );
    } else if inspect.environment.is_none() {
        notices.push(
            "This preview redacted token-shaped secrets only; the import also redacts this shell's credential values."
                .into(),
        );
    }
    notices
}

/// Verifies the staged bundle and converts it, or finds the chat that
/// already holds its bytes. Returns the bundle's digest with the result.
pub(crate) async fn inspect(
    services: &TransferServices,
    file: Arc<StagedFile>,
    inspect: ForeignInspect,
) -> Reply<(String, Converted)> {
    let target = services.foreign.target(&services.permits).await?;
    inspect_for(services, file, inspect, target).await
}

/// `inspect`, fitting to `target`.
async fn inspect_for(
    services: &TransferServices,
    file: Arc<StagedFile>,
    inspect: ForeignInspect,
    target: ImportTarget,
) -> Reply<(String, Converted)> {
    let staged = file.clone();
    let bundle = blocking(&services.permits, move || {
        read_bundle(staged.reader().map_err(internal)?)
    })
    .await?;
    let identity = identity_of(&bundle);
    let (existing, status) = services
        .journal
        .call(move |store| {
            let existing = store.find_foreign_import(&identity)?;
            let status = match &existing {
                Some(revision) => ReimportStatus::Unchanged {
                    session: revision.session_id,
                },
                None => store.foreign_import_status(&identity)?,
            };
            Ok((existing, status))
        })
        .await
        .map_err(store_error)?;
    let digest = bundle.sha256.clone();
    let key = prepared_key(file.id(), &digest, &inspect, &target);
    if let Some(revision) = existing {
        return Ok((digest, unchanged(key, &bundle, &inspect, &revision)?));
    }
    let foreign = services.foreign.clone();
    let blobs = services.blobs.clone();
    let converted = blocking(&services.permits, move || {
        convert(&foreign, &target, &blobs, key, &bundle, &inspect, status)
    })
    .await?;
    Ok((digest, converted))
}

/// The conversion a commit uses: the cached one when the commit names it and
/// changes none of its inputs, else a fresh one.
pub(crate) async fn conversion_for_commit(
    services: &TransferServices,
    file: Arc<StagedFile>,
    stage: &mut ForeignStage,
    commit: &ForeignImportCommit,
) -> Reply<Converted> {
    if !valid_cwd(&commit.cwd) {
        return Err(invalid(
            "an import requires an absolute bounded working directory",
        ));
    }
    // Bytes imported before open their chat as it is, whatever folder the
    // commit names; its preview shows that chat's folder.
    if let Some(converted) = stage
        .converted
        .take_if(|converted| converted.parts.is_none() && converted.key == commit.prepared_key)
    {
        return Ok(converted);
    }
    let effective = ForeignInspect {
        cwd: commit.cwd.clone(),
        cwd_source: commit.cwd_source,
        environment: commit.environment,
        ..stage.inspect.clone()
    };
    // The destination is read again, so a prompt saved since the inspection
    // changes the key and the import is fitted to the new prompt.
    let target = services.foreign.target(&services.permits).await?;
    let key = prepared_key(file.id(), &stage.bundle_sha256, &effective, &target);
    if commit.prepared_key == key
        && let Some(converted) = stage.converted.take_if(|converted| converted.key == key)
    {
        return Ok(converted);
    }
    stage.converted = None;
    let (digest, converted) = inspect_for(services, file, effective, target).await?;
    if digest != stage.bundle_sha256 {
        return Err(changed());
    }
    Ok(converted)
}

/// Writes the sanitized source and commits a conversion as a new chat, or
/// returns the chat that already holds its bytes.
pub(crate) async fn commit(
    services: &TransferServices,
    file: Arc<StagedFile>,
    converted: Converted,
    commit: &ForeignImportCommit,
    activity: Option<Activity>,
) -> Reply<ForeignImportReceipt> {
    let agent = converted.preview.agent;
    let Some(parts) = converted.parts else {
        let identity = converted.identity.clone();
        let (revision, session) = services
            .journal
            .call(move |store| {
                let revision = store.find_foreign_import(&identity)?.ok_or_else(|| {
                    quip_store::StoreError::Conflict(
                        "the earlier import of these bytes is unavailable".into(),
                    )
                })?;
                let session = store.get_session(revision.session_id)?;
                Ok((revision, session))
            })
            .await
            .map_err(store_error)?;
        return Ok(ForeignImportReceipt {
            session,
            agent,
            source_id: revision.source_id,
            revision: revision.revision,
            applied: false,
            checkpoint: revision.checkpoint.is_some(),
        });
    };
    let Some(environment) = commit.environment else {
        return Err(invalid(
            "a new import requires a captured environment and a working directory",
        ));
    };
    let consumed = converted.identity.consumed_sha256.clone();
    let blobs = services.blobs.clone();
    let state = services.state.clone();
    let stored = blocking(&services.permits, move || {
        crate::transfer::check_snapshot(&state, environment)?;
        let bundle = read_bundle(file.reader().map_err(internal)?)?;
        if bundle.transcript_sha256 != consumed {
            return Err(changed());
        }
        let transcript = transcript_bytes(&bundle)?;
        drop(bundle);
        let sanitized = match agent {
            ExternalAgent::ClaudeCode => sanitize::claude(&transcript),
            ExternalAgent::Codex => sanitize::codex(&transcript),
            // The validated replay already omits account and client metadata.
            ExternalAgent::Antigravity => std::borrow::Cow::Borrowed(transcript.as_slice()),
        };
        blobs
            .put(
                &sanitized[..],
                "application/x-ndjson",
                sanitized.len() as u64,
            )
            .map_err(store_error)
    })
    .await?;
    let request = ForeignImportRequest {
        command_id: commit.command_id,
        cwd: commit.cwd.clone(),
        cwd_source: commit.cwd_source,
        environment,
        policy: parts.policy,
    };
    let prepared = PreparedForeignImport {
        identity: converted.identity,
        source_file: converted.source_file,
        consumed_bytes: converted.consumed_bytes,
        stored,
        materialized_from_turn: parts.materialized_from_turn,
        read_only: parts.read_only,
        title: parts.title,
        source_cwd: parts.source_cwd,
        created_at: parts.created_at,
        entries: parts.entries,
        checkpoint: parts.checkpoint,
        details: parts.details,
    };
    let outcome = services
        .journal
        .call(move |store| {
            let _activity = activity;
            store.import_foreign(&request, prepared, now_ms())
        })
        .await
        .map_err(store_error)?;
    Ok(ForeignImportReceipt {
        session: outcome.session,
        agent,
        source_id: outcome.revision.source_id,
        revision: outcome.revision.revision,
        applied: outcome.applied,
        checkpoint: outcome.revision.checkpoint.is_some(),
    })
}

#[cfg(test)]
#[path = "interchange_tests.rs"]
mod tests;
