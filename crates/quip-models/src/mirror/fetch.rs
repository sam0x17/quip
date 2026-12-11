//! Fetch a pinned model from Hugging Face, and from the Pirate Face swarm when
//! Hugging Face cannot serve it.
//!
//! [`fetch_model`] holds the destination's cache lock for the whole run. The
//! HTTP phase downloads the manifest. When it ends, its report decides, in
//! this order:
//!
//! 1. A file that failed its pinned size or SHA-256 ends the run with that
//!    integrity error. Quip never falls back for one.
//! 2. Any other failure that does not allow a mirror
//!    ([`DownloadError::fallback_reason`]) ends the run unchanged.
//! 3. A run the caller cancelled ends as cancelled, and a run that verified
//!    every file is done without contacting Pirate Face.
//! 4. With the fallback off, the Hugging Face failure ends the run.
//! 5. Otherwise every pin not yet verified is checked on disk, and only the
//!    pins that still fail go to the lookup ([`super::plan`]). The caller's
//!    notice gate must return [`NoticeDecision::Proceed`] before any swarm
//!    session exists; then [`super::swarm`] fetches and verifies the files.
//!
//! A torrent rejected during the transfer is replaced within the run when the
//! lookup finds other torrents for its files: at most [`MAX_REPLACEMENTS`]
//! times, and at most [`MAX_TORRENTS`] torrents in a run. When a licence gate
//! is the first route left to its files, the run ends with that gate.

use super::{
    api::{Outage, PirateFace},
    plan::{
        LicenceGate, LookupCache, MAX_TORRENTS, MissingFile, MissingReason, Pin, PlanError,
        PlanRequest, plan,
    },
    swarm::{
        IntegrityCause, NoPeersDetail, Rejection, Replace, ReplaceFuture, Replacement, SwarmConfig,
        SwarmError, SwarmEvent, SwarmSlots, SwarmSummary, integrity_message, peers, span, transfer,
    },
};
use crate::{
    catalog::PinnedArtifact,
    download::{
        Artifact, ArtifactManifest, Cache, DownloadCancellation, DownloadError, DownloadOptions,
        DownloadProgress, DownloadReport, DownloadSummary, Downloader, FallbackReason, FileOutcome,
        Network, blocking,
    },
};
use std::{collections::BTreeSet, fmt, path::Path, sync::Arc, time::Duration};
use tokio::task::JoinSet;

/// Torrents that may replace rejected ones in one run.
pub const MAX_REPLACEMENTS: usize = 2;

/// Whether a model download may continue from Pirate Face.
pub enum Fallback<G> {
    /// Hugging Face only. A caller that cannot show the privacy notice to the
    /// user must choose this.
    Off,
    /// Continue from the Pirate Face swarm when Hugging Face fails in a way
    /// that allows it, once the gate returns [`NoticeDecision::Proceed`] for
    /// the run's [`SwarmNotice`]. The gate is called at most once per run,
    /// before the swarm session exists.
    On(G),
}

impl<G> fmt::Debug for Fallback<G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "Off",
            Self::On(_) => "On(..)",
        })
    }
}

/// The gate type of [`Fallback::off`].
pub type NoGate = fn(&SwarmNotice) -> std::future::Ready<NoticeDecision>;

impl Fallback<NoGate> {
    /// [`Fallback::Off`] without a gate type to name.
    pub fn off() -> Self {
        Self::Off
    }
}

/// The gate's answer to the privacy notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeDecision {
    Proceed,
    /// End the run as cancelled, with nothing sent to the swarm.
    Cancel,
}

#[derive(Debug)]
pub struct FetchOptions<G> {
    /// The model's name in notices and messages, such as its catalog name.
    pub model: String,
    /// How the Hugging Face phase downloads.
    pub download: DownloadOptions,
    pub fallback: Fallback<G>,
}

impl<G> FetchOptions<G> {
    pub fn new(model: impl Into<String>, fallback: Fallback<G>) -> Self {
        Self {
            model: model.into(),
            download: DownloadOptions::default(),
            fallback,
        }
    }
}

/// A torrent the swarm phase would use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeTorrent {
    /// The repository whose listing named the torrent.
    pub repository: String,
    pub infohash: String,
    /// From the listing; informational only.
    pub listed_seeders: u64,
}

/// What the user must be told before Quip joins the swarm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwarmNotice {
    pub model: String,
    /// How Hugging Face failed.
    pub reason: FallbackReason,
    /// Files the swarm phase fetches, and their size.
    pub files: usize,
    pub bytes: u64,
    pub torrents: Vec<NoticeTorrent>,
}

/// The notice in four lines: why, what the swarm can see, what Quip checks,
/// and how to turn the fallback off.
impl fmt::Display for SwarmNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Hugging Face {}, so Quip is downloading {} ({}) from the Pirate Face BitTorrent swarm.",
            self.reason,
            self.model,
            human_bytes(self.bytes)
        )?;
        writeln!(
            f,
            "Trackers, DHT nodes and peers in the swarm can see your IP address and which model you are downloading."
        )?;
        writeln!(
            f,
            "Quip checks every file against its own pinned SHA-256 before installing it, and stops sharing each torrent as soon as all of its files are verified."
        )?;
        write!(
            f,
            "To turn this fallback off: quip settings set pirate_face_fallback false"
        )
    }
}

/// Something the user should read during a fetch, in the order it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchNotice {
    /// Hugging Face failed in a way that allows the fallback; the lookup starts.
    LookingOnPirateFace {
        model: String,
        reason: FallbackReason,
    },
    /// Pirate Face has every file still needed. The privacy notice follows.
    Found {
        /// Files the swarm phase fetches.
        files: usize,
        /// Files of the manifest verified before the swarm phase: by the
        /// Hugging Face phase, or found on disk after it failed.
        verified: usize,
        /// Repositories whose torrents the swarm phase uses.
        repositories: Vec<String>,
        listed_seeders: u64,
    },
    /// A torrent delivered a file that fails its pin, or wrote outside its
    /// files. It is dropped, and torrents from `replaced_by` fetch its files.
    TorrentRejected {
        path: String,
        repository: String,
        infohash: String,
        cause: IntegrityCause,
        /// Why the torrent could not be added to the reject list, if so.
        unlisted: Option<String>,
        /// Empty when nothing replaces the torrent: the run then ends with
        /// the error that stopped the replacement, such as a licence gate.
        replaced_by: Vec<String>,
    },
}

fn files(count: usize) -> String {
    if count == 1 {
        "1 file".into()
    } else {
        format!("{count} files")
    }
}

impl fmt::Display for FetchNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LookingOnPirateFace { model, reason } => {
                write!(
                    f,
                    "Hugging Face {reason}. Looking for {model} on Pirate Face…"
                )
            }
            Self::Found {
                files: count,
                verified,
                repositories,
                listed_seeders,
            } => {
                let found = if *verified == 0 {
                    format!("{count} of {}", files(*count))
                } else {
                    format!("the {} still needed", files(*count))
                };
                write!(
                    f,
                    "Found {found} on Pirate Face in {} (listed seeders: {listed_seeders}).",
                    repositories.join(", ")
                )?;
                if *verified > 0 {
                    write!(
                        f,
                        " {} already verified.",
                        match verified {
                            1 => "1 file was".to_owned(),
                            count => format!("{count} files were"),
                        }
                    )?;
                }
                Ok(())
            }
            Self::TorrentRejected {
                path,
                repository,
                infohash,
                cause,
                unlisted,
                replaced_by,
            } => {
                match cause {
                    IntegrityCause::DigestMismatch => write!(
                        f,
                        "{path} from Pirate Face ({repository}, torrent {infohash}) does not match the pinned SHA-256 and was discarded"
                    )?,
                    IntegrityCause::Storage(abort) => write!(
                        f,
                        "Pirate Face torrent {infohash} ({repository}) was dropped: {abort}"
                    )?,
                }
                match unlisted {
                    None => f.write_str("; Quip will not use that torrent again")?,
                    Some(error) => {
                        write!(f, "; it could not be added to the reject list ({error})")?
                    }
                }
                if replaced_by.is_empty() {
                    f.write_str(".")
                } else {
                    write!(f, ". Continuing with {}.", replaced_by.join(", "))
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum FetchUpdate {
    /// Totals over the whole manifest, from the HTTP phase, the check of
    /// files on disk or the swarm (with [`DownloadProgress::swarm`] set).
    Progress(DownloadProgress),
    Notice(FetchNotice),
}

/// What a successful fetch did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchSummary {
    /// The Hugging Face phase.
    pub http: DownloadSummary,
    /// How Hugging Face failed, when the run continued without it.
    pub fallback: Option<FallbackReason>,
    /// Files found verified on disk after Hugging Face failed. Those the
    /// Hugging Face phase verified are counted in `http`.
    pub verified_on_disk: usize,
    /// The swarm phase, when one ran.
    pub swarm: Option<SwarmSummary>,
    /// Torrents rejected and replaced within the run.
    pub replacements: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// Hugging Face failed and the run did not fall back: the failure does
    /// not allow it (`reason` is `None`), or the fallback is off. Also local
    /// failures such as a busy or unsafe destination.
    #[error("{}", source_message(reason.as_ref(), error))]
    Source {
        reason: Option<FallbackReason>,
        error: DownloadError,
    },
    #[error("{}", not_mirrored_message(model, reason, missing))]
    NotMirrored {
        model: String,
        reason: FallbackReason,
        missing: Vec<MissingFile>,
        /// Repositories whose torrents hold the other files.
        found_in: Vec<String>,
    },
    /// A licence-gated listing or torrent is the first route to a file, in
    /// the first lookup or after a rejected torrent left the run.
    #[error("{}", licence_message(repository, *gate))]
    LicenceRequired {
        repository: String,
        gate: LicenceGate,
    },
    #[error(
        "Hugging Face {reason}, and Pirate Face is unavailable too ({outage}). Try again later."
    )]
    MirrorUnavailable {
        reason: FallbackReason,
        outage: Outage,
    },
    #[error(
        "No data from Pirate Face peers for {model} after {} ({detail}; listed seeders: {listed_seeders}). Partial files were kept.",
        span(*waited)
    )]
    NoPeers {
        model: String,
        detail: NoPeersDetail,
        listed_seeders: u32,
        waited: Duration,
    },
    #[error(
        "The Pirate Face swarm sent no verified data for {model} in {} ({}, {seeders} seeders). {} of {} are kept for the next download from Pirate Face.",
        span(*waited),
        peers(*live),
        human_bytes(*available),
        human_bytes(*total)
    )]
    Stalled {
        model: String,
        live: u32,
        seeders: u32,
        available: u64,
        total: u64,
        waited: Duration,
    },
    /// A torrent delivered a file that fails its pin, or wrote outside its
    /// files, and nothing could replace it.
    #[error(
        "{}",
        integrity_message(path, repository, infohash, cause, *kept, unlisted.as_deref())
    )]
    MirrorIntegrity {
        path: String,
        repository: String,
        infohash: String,
        cause: IntegrityCause,
        kept: usize,
        unlisted: Option<String>,
    },
    #[error(
        "{model} pins the same content at {first} and {second}; the Pirate Face fallback does not support that."
    )]
    DuplicateContent {
        model: String,
        first: String,
        second: String,
    },
    /// Any other failure of the swarm phase, such as a session that could not
    /// start or a local file operation.
    #[error("Pirate Face download failed: {0}")]
    Swarm(SwarmError),
    #[error("download cancelled")]
    Cancelled,
}

impl FetchError {
    /// A failure on the destination or before the HTTP phase.
    fn local(error: DownloadError) -> Self {
        match error {
            DownloadError::Cancelled => Self::Cancelled,
            error => Self::Source {
                reason: None,
                error,
            },
        }
    }

    fn plan(error: PlanError, model: &str, reason: &FallbackReason) -> Self {
        match error {
            PlanError::DuplicateContent { first, second } => Self::DuplicateContent {
                model: model.to_owned(),
                first,
                second,
            },
            PlanError::NotMirrored { missing, found_in } => Self::NotMirrored {
                model: model.to_owned(),
                reason: reason.clone(),
                missing,
                found_in,
            },
            PlanError::LicenceRequired { repository, gate } => {
                Self::LicenceRequired { repository, gate }
            }
            PlanError::Unavailable(outage) => Self::MirrorUnavailable {
                reason: reason.clone(),
                outage,
            },
            PlanError::InvalidRequest(problem) => Self::Swarm(SwarmError::InvalidPlan(problem)),
            PlanError::Cancelled => Self::Cancelled,
        }
    }

    fn swarm(error: SwarmError, model: &str) -> Self {
        match error {
            SwarmError::NoPeers {
                detail,
                listed_seeders,
                waited,
            } => Self::NoPeers {
                model: model.to_owned(),
                detail,
                listed_seeders,
                waited,
            },
            SwarmError::Stalled {
                live,
                seeders,
                available,
                total,
                waited,
            } => Self::Stalled {
                model: model.to_owned(),
                live,
                seeders,
                available,
                total,
                waited,
            },
            SwarmError::Integrity {
                path,
                repository,
                infohash,
                cause,
                kept,
                unlisted,
            } => Self::MirrorIntegrity {
                path,
                repository,
                infohash,
                cause,
                kept,
                unlisted,
            },
            SwarmError::Cancelled => Self::Cancelled,
            error => Self::Swarm(error),
        }
    }
}

fn source_message(reason: Option<&FallbackReason>, error: &DownloadError) -> String {
    match reason {
        Some(_) => format!("{error}\nPirate Face fallback is off (pirate_face_fallback = false)."),
        None if error.is_integrity_failure() => format!(
            "{error}\nThis is an integrity failure; Quip does not fall back to a mirror for it."
        ),
        None => error.to_string(),
    }
}

fn not_mirrored_message(model: &str, reason: &FallbackReason, missing: &[MissingFile]) -> String {
    const SHOWN: usize = 5;
    let paths: Vec<&str> = missing
        .iter()
        .take(SHOWN)
        .map(|file| file.path.as_str())
        .collect();
    let bytes = human_bytes(missing.iter().map(|file| file.size).sum());
    let more = match missing.len().saturating_sub(SHOWN) {
        0 => bytes,
        more => format!("+{more} more, {bytes}"),
    };
    let mut message = format!(
        "Hugging Face {reason}, and Pirate Face does not have every file of {model}. Missing: {} ({more}).",
        paths.join(", ")
    );
    if let Some((path, why)) = missing.iter().find_map(|file| match &file.reason {
        MissingReason::Unusable(why) => Some((&file.path, why)),
        MissingReason::NotListed => None,
    }) {
        message.push_str(&format!(" Pirate Face lists {path}, but {why}."));
    }
    message.push_str(" Nothing was downloaded from the swarm.");
    message
}

fn licence_message(repository: &str, gate: LicenceGate) -> String {
    let first = match gate {
        LicenceGate::Status(status) => format!(
            "Pirate Face lists {repository} only for signed-in users who accepted its licence (HTTP {status})."
        ),
        LicenceGate::NoTorrent => format!(
            "Pirate Face lists {repository} but publishes no torrent for it to anonymous clients."
        ),
    };
    format!(
        "{first}\nSign in at https://pirateface.co, accept the terms on https://pirateface.co/{repository}, then run the download again."
    )
}

/// A byte count in decimal units with one decimal, such as `62.1 GB`.
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["kB", "MB", "GB", "TB", "PB", "EB"] {
        if value < 999.95 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    format!("{value:.1} {unit}")
}

/// How a fetch reaches its sources. Production uses the system resolver,
/// `https://pirateface.co` and the public swarm; tests use loopback fixtures.
#[derive(Clone)]
pub(crate) struct FetchNetwork {
    pub http: Network,
    /// `None` for `https://pirateface.co`, whose client is built only when a
    /// run falls back.
    pub mirror: Option<PirateFace>,
    pub swarm: SwarmConfig,
}

impl FetchNetwork {
    fn production() -> Self {
        Self {
            http: Network::system(),
            mirror: None,
            swarm: SwarmConfig::default(),
        }
    }
}

/// Download `manifest` into `destination`, a private directory, from Hugging
/// Face, and continue from the Pirate Face swarm when Hugging Face fails in a
/// way that allows it and `options.fallback` is on.
///
/// `source` is the catalog pin of the model; its repository is looked up on
/// Pirate Face first. Files are matched to the manifest's pins by SHA-256
/// only, and every file passes the same size and SHA-256 check as an HTTP
/// download before it is installed. No credential is sent to Pirate Face: its
/// client is anonymous, whatever the manifest's artifacts carry.
///
/// Updates arrive on the caller's task. The destination stays locked for the
/// whole run, and partial files are kept on failure as in
/// [`Downloader::download`].
pub async fn fetch_model<G>(
    manifest: &ArtifactManifest,
    source: &PinnedArtifact,
    destination: &Path,
    options: FetchOptions<G>,
    cancellation: &DownloadCancellation,
    on_update: impl FnMut(FetchUpdate),
) -> Result<FetchSummary, FetchError>
where
    G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
{
    fetch_with(
        &FetchNetwork::production(),
        manifest,
        source,
        destination,
        options,
        cancellation,
        on_update,
    )
    .await
}

pub(crate) async fn fetch_with<G>(
    network: &FetchNetwork,
    manifest: &ArtifactManifest,
    source: &PinnedArtifact,
    destination: &Path,
    options: FetchOptions<G>,
    cancellation: &DownloadCancellation,
    mut on_update: impl FnMut(FetchUpdate),
) -> Result<FetchSummary, FetchError>
where
    G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
{
    let FetchOptions {
        model,
        download,
        fallback,
    } = options;
    // The handover checks files on disk as concurrently as the HTTP phase.
    let concurrency = download.max_concurrency;
    let downloader =
        Downloader::with_network(download, &network.http).map_err(FetchError::local)?;
    if cancellation.is_cancelled() {
        return Err(FetchError::Cancelled);
    }
    let path = destination.to_path_buf();
    // One lock for both phases: nothing else changes the destination between
    // the HTTP report, the check of files on disk and the swarm.
    let cache = blocking(move || Cache::open(&path).map(Arc::new))
        .await
        .map_err(FetchError::local)?;
    let report = downloader
        .download_into(&cache, manifest, cancellation, |progress| {
            on_update(FetchUpdate::Progress(progress))
        })
        .await;
    let (reason, http, unverified, gate) = match decide(report, cancellation.is_cancelled())? {
        Decision::Done(http) => {
            return Ok(FetchSummary {
                http,
                ..FetchSummary::default()
            });
        }
        Decision::Eligible {
            reason,
            error,
            summary,
            unverified,
        } => match fallback {
            Fallback::Off => {
                return Err(FetchError::Source {
                    reason: Some(reason),
                    error,
                });
            }
            Fallback::On(gate) => (reason, summary, unverified, gate),
        },
    };
    on_update(FetchUpdate::Notice(FetchNotice::LookingOnPirateFace {
        model: model.clone(),
        reason: reason.clone(),
    }));
    let needed = handover(
        &cache,
        manifest,
        &unverified,
        http.transferred_bytes,
        concurrency,
        cancellation,
        &mut on_update,
    )
    .await?;
    let mut summary = FetchSummary {
        http,
        fallback: Some(reason.clone()),
        verified_on_disk: unverified.len() - needed.len(),
        ..FetchSummary::default()
    };
    if needed.is_empty() {
        return Ok(summary);
    }
    let mirror = Mirror {
        network,
        source,
        model: &model,
        reason: &reason,
        cache: &cache,
        manifest,
        needed: &needed,
    };
    let (swarm, replacements) = mirror
        .run(
            gate,
            manifest.artifacts().len() - needed.len(),
            http.transferred_bytes,
            cancellation,
            &mut on_update,
        )
        .await?;
    summary.swarm = Some(swarm);
    summary.replacements = replacements;
    Ok(summary)
}

/// What the HTTP phase's report allows.
#[derive(Debug)]
pub(super) enum Decision {
    /// Every file is verified.
    Done(DownloadSummary),
    /// Every failure allows a mirror; `error` is the one that ended the phase.
    Eligible {
        reason: FallbackReason,
        error: DownloadError,
        summary: DownloadSummary,
        /// Manifest indices of the files not verified.
        unverified: Vec<usize>,
    },
}

/// Apply the outcome rules to the HTTP phase's report. Integrity failures win
/// over every other outcome, then other failures that do not allow a mirror,
/// then the caller's cancellation. Errors are taken in completion order
/// where the report knows it, then in manifest order.
pub(super) fn decide(report: DownloadReport, cancelled: bool) -> Result<Decision, FetchError> {
    let DownloadReport {
        summary,
        mut outcomes,
        first_failure,
    } = report;
    let order: Vec<usize> = first_failure.into_iter().chain(0..outcomes.len()).collect();
    let find = |outcomes: &[FileOutcome], test: &dyn Fn(&DownloadError) -> bool| {
        order
            .iter()
            .copied()
            .find(|&index| matches!(&outcomes[index], FileOutcome::Failed(error) if test(error)))
    };
    let take = |outcomes: &mut [FileOutcome], index: usize| match std::mem::replace(
        &mut outcomes[index],
        FileOutcome::NotStarted,
    ) {
        FileOutcome::Failed(error) => error,
        _ => DownloadError::WorkerStopped,
    };
    if let Some(index) = find(&outcomes, &DownloadError::is_integrity_failure)
        .or_else(|| find(&outcomes, &|error| error.fallback_reason().is_none()))
    {
        return Err(FetchError::Source {
            reason: None,
            error: take(&mut outcomes, index),
        });
    }
    if cancelled {
        return Err(FetchError::Cancelled);
    }
    let unverified: Vec<usize> = (0..outcomes.len())
        .filter(|&index| !matches!(outcomes[index], FileOutcome::Verified))
        .collect();
    if unverified.is_empty() {
        return Ok(Decision::Done(summary));
    }
    // Only failures that allow a mirror are left. A run with none was
    // cancelled before a worker failed.
    let Some(index) = find(&outcomes, &|_| true) else {
        return Err(FetchError::Cancelled);
    };
    let error = take(&mut outcomes, index);
    let Some(reason) = error.fallback_reason() else {
        return Err(FetchError::local(error));
    };
    Ok(Decision::Eligible {
        reason,
        error,
        summary,
        unverified,
    })
}

/// Check the final file of every pin the HTTP phase did not verify, as the
/// HTTP path checks them before each transfer, with up to `concurrency`
/// checks at once, and return the manifest indices of those that still fail,
/// in manifest order. Pins the HTTP phase verified are not hashed again.
///
/// The first failed check stops the others, and every check has ended when
/// this returns. If the future is dropped instead, the checks still running
/// stop at their next cancellation check.
pub(super) async fn handover(
    cache: &Arc<Cache>,
    manifest: &ArtifactManifest,
    unverified: &[usize],
    transferred: u64,
    concurrency: usize,
    cancellation: &DownloadCancellation,
    on_update: &mut impl FnMut(FetchUpdate),
) -> Result<Vec<usize>, FetchError> {
    let artifacts = manifest.artifacts();
    let mut tally = Tally::new(manifest, unverified, transferred);
    on_update(FetchUpdate::Progress(tally.progress()));
    let token = cancellation.child_token();
    let _stop_on_drop = token.clone().drop_guard();
    let mut pending = unverified.iter().copied();
    let mut checks = JoinSet::new();
    let mut needed = Vec::new();
    let mut failure = None;
    loop {
        while failure.is_none() && checks.len() < concurrency.max(1) {
            let Some(index) = pending.next() else {
                break;
            };
            let (cache, artifact, token) =
                (Arc::clone(cache), artifacts[index].clone(), token.clone());
            checks.spawn_blocking(move || (index, cache.verify_final(&artifact, &token)));
        }
        let Some(joined) = checks.join_next().await else {
            break;
        };
        match joined {
            Ok((index, Ok(true))) => {
                tally.files += 1;
                tally.bytes += artifacts[index].size();
                on_update(FetchUpdate::Progress(tally.progress()));
            }
            Ok((index, Ok(false))) => needed.push(index),
            // The first failure is the one reported; the checks it cancels
            // end as cancelled.
            Ok((_, Err(error))) => {
                token.cancel();
                failure.get_or_insert(error);
            }
            Err(_) => {
                token.cancel();
                failure.get_or_insert(DownloadError::WorkerStopped);
            }
        }
    }
    if let Some(error) = failure {
        return Err(FetchError::local(error));
    }
    needed.sort_unstable();
    Ok(needed)
}

/// Files and bytes verified so far in a run, to report progress over the
/// whole manifest after the HTTP phase.
#[derive(Clone, Copy)]
struct Tally {
    total_files: usize,
    total_bytes: u64,
    files: usize,
    bytes: u64,
    /// Bytes the HTTP phase transferred.
    transferred: u64,
}

impl Tally {
    /// Everything outside `unverified` is verified.
    fn new(manifest: &ArtifactManifest, unverified: &[usize], transferred: u64) -> Self {
        let artifacts = manifest.artifacts();
        let pending: u64 = unverified
            .iter()
            .map(|&index| artifacts[index].size())
            .sum();
        Self {
            total_files: artifacts.len(),
            total_bytes: manifest.total_bytes(),
            files: artifacts.len() - unverified.len(),
            bytes: manifest.total_bytes() - pending,
            transferred,
        }
    }

    fn progress(&self) -> DownloadProgress {
        DownloadProgress {
            total_bytes: self.total_bytes,
            available_bytes: self.bytes,
            verified_bytes: self.bytes,
            transferred_bytes: self.transferred,
            total_files: self.total_files,
            verified_files: self.files,
            bytes_per_second: 0.0,
            eta: None,
            swarm: None,
        }
    }

    /// The swarm's progress over its own pins, with the files verified
    /// before it added.
    fn with_swarm(&self, swarm: DownloadProgress) -> DownloadProgress {
        DownloadProgress {
            total_bytes: self.total_bytes,
            available_bytes: swarm.available_bytes.saturating_add(self.bytes),
            verified_bytes: swarm.verified_bytes.saturating_add(self.bytes),
            transferred_bytes: swarm.transferred_bytes.saturating_add(self.transferred),
            total_files: self.total_files,
            verified_files: swarm.verified_files + self.files,
            ..swarm
        }
    }
}

/// The Pirate Face phase of one run.
struct Mirror<'a> {
    network: &'a FetchNetwork,
    source: &'a PinnedArtifact,
    model: &'a str,
    reason: &'a FallbackReason,
    cache: &'a Arc<Cache>,
    manifest: &'a ArtifactManifest,
    /// Manifest indices of the pins to fetch.
    needed: &'a [usize],
}

impl Mirror<'_> {
    /// Plan, ask the gate, then transfer. `verified` counts the manifest's
    /// files verified before the swarm phase. Returns the transfer's summary
    /// and the replacements it used.
    async fn run<G>(
        &self,
        mut gate: G,
        verified: usize,
        transferred: u64,
        cancellation: &DownloadCancellation,
        on_update: &mut impl FnMut(FetchUpdate),
    ) -> Result<(SwarmSummary, usize), FetchError>
    where
        G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
    {
        let api = match &self.network.mirror {
            Some(api) => api.clone(),
            None => PirateFace::new().map_err(|outage| FetchError::MirrorUnavailable {
                reason: self.reason.clone(),
                outage,
            })?,
        };
        let cache = Arc::clone(self.cache);
        let rejected: BTreeSet<String> = blocking(move || cache.rejected())
            .await
            .map_err(FetchError::local)?
            .into_iter()
            .map(|entry| entry.infohash)
            .collect();
        let artifacts: Vec<Artifact> = self
            .needed
            .iter()
            .map(|&index| self.manifest.artifacts()[index].clone())
            .collect();
        let pins: Vec<Pin> = artifacts.iter().map(Pin::from).collect();
        let mut lookups = LookupCache::default();
        let found = plan(
            &api,
            &mut lookups,
            PlanRequest {
                repository: self.source.repository,
                revision: self.source.revision,
                pins: &pins,
                rejected: &rejected,
            },
            cancellation,
        )
        .await
        .map_err(|error| FetchError::plan(error, self.model, self.reason))?;

        let torrents: Vec<NoticeTorrent> = found
            .torrents
            .iter()
            .map(|planned| NoticeTorrent {
                repository: planned.repository.clone(),
                infohash: planned.infohash.clone(),
                listed_seeders: planned.listed_seeders,
            })
            .collect();
        let mut repositories: Vec<String> = Vec::new();
        for torrent in &torrents {
            if !repositories.contains(&torrent.repository) {
                repositories.push(torrent.repository.clone());
            }
        }
        on_update(FetchUpdate::Notice(FetchNotice::Found {
            files: artifacts.len(),
            verified,
            repositories,
            listed_seeders: torrents.iter().map(|torrent| torrent.listed_seeders).sum(),
        }));
        let notice = SwarmNotice {
            model: self.model.to_owned(),
            reason: self.reason.clone(),
            files: artifacts.len(),
            bytes: artifacts.iter().map(Artifact::size).sum(),
            torrents,
        };
        // The only way to the swarm: no session exists until the gate allows it.
        let decision = tokio::select! {
            biased;
            _ = cancellation.cancelled() => NoticeDecision::Cancel,
            decision = gate(&notice) => decision,
        };
        if decision == NoticeDecision::Cancel || cancellation.is_cancelled() {
            return Err(FetchError::Cancelled);
        }

        let tally = Tally::new(self.manifest, self.needed, transferred);
        let slots = SwarmSlots::with_cache(Arc::clone(self.cache), artifacts.clone())
            .map_err(FetchError::local)?;
        let mut excluded = rejected;
        excluded.extend(
            found
                .torrents
                .iter()
                .map(|planned| planned.infohash.clone()),
        );
        let mut replacer = Replacer {
            api: &api,
            lookups: &mut lookups,
            source: self.source,
            artifacts: &artifacts,
            cancellation,
            excluded,
            replacements: 0,
            torrents: found.torrents.len(),
            gated: None,
        };
        let result = transfer(
            &self.network.swarm,
            &found,
            &slots,
            cancellation,
            |event| match event {
                SwarmEvent::Progress(progress) => {
                    on_update(FetchUpdate::Progress(tally.with_swarm(progress)))
                }
                SwarmEvent::Replaced { rejection, by } => {
                    let mut replaced_by: Vec<String> = Vec::new();
                    for (repository, _) in by {
                        if !replaced_by.contains(&repository) {
                            replaced_by.push(repository);
                        }
                    }
                    on_update(FetchUpdate::Notice(FetchNotice::TorrentRejected {
                        path: rejection.path,
                        repository: rejection.repository,
                        infohash: rejection.infohash,
                        cause: rejection.cause,
                        unlisted: rejection.unlisted,
                        replaced_by,
                    }))
                }
            },
            &mut replacer,
        )
        .await;
        match (result, replacer.gated.take()) {
            (Ok(summary), _) => Ok((summary, replacer.replacements)),
            // Only a licence gate stands between the rejected torrent's files
            // and another torrent: the user must accept the terms, as when
            // the first lookup meets the gate (design section 7).
            (
                Err(SwarmError::Integrity {
                    path,
                    repository,
                    infohash,
                    cause,
                    unlisted,
                    ..
                }),
                Some((gated, gate)),
            ) => {
                on_update(FetchUpdate::Notice(FetchNotice::TorrentRejected {
                    path,
                    repository,
                    infohash,
                    cause,
                    unlisted,
                    replaced_by: Vec::new(),
                }));
                Err(FetchError::LicenceRequired {
                    repository: gated,
                    gate,
                })
            }
            (Err(error), _) => Err(FetchError::swarm(error, self.model)),
        }
    }
}

/// Plans torrents for a rejected torrent's pending pins from the run's
/// lookups, which keeps every answer, so a replacement repeats no request.
struct Replacer<'a> {
    api: &'a PirateFace,
    lookups: &'a mut LookupCache,
    source: &'a PinnedArtifact,
    /// The transfer's pins.
    artifacts: &'a [Artifact],
    cancellation: &'a DownloadCancellation,
    /// Never planned again: torrents rejected before the run and every
    /// torrent this run used.
    excluded: BTreeSet<String>,
    replacements: usize,
    /// Torrents in the run so far, rejected ones included.
    torrents: usize,
    /// The licence gate that stopped the last replacement plan, with its
    /// repository. The rejection then ends the run with that gate.
    gated: Option<(String, LicenceGate)>,
}

impl Replace for Replacer<'_> {
    fn replace<'a>(&'a mut self, rejection: &'a Rejection) -> ReplaceFuture<'a> {
        Box::pin(self.plan_replacement(rejection))
    }
}

impl Replacer<'_> {
    async fn plan_replacement(&mut self, rejection: &Rejection) -> Replacement {
        self.gated = None;
        self.excluded.insert(rejection.infohash.clone());
        if self.replacements >= MAX_REPLACEMENTS
            || self.torrents >= MAX_TORRENTS
            || rejection.pending.is_empty()
        {
            return Ok(None);
        }
        let pins: Vec<Pin> = rejection
            .pending
            .iter()
            .map(|&pin| Pin::from(&self.artifacts[pin]))
            .collect();
        let request = PlanRequest {
            repository: self.source.repository,
            revision: self.source.revision,
            pins: &pins,
            rejected: &self.excluded,
        };
        let found = match plan(self.api, self.lookups, request, self.cancellation).await {
            Ok(found) => found,
            Err(PlanError::Cancelled) => return Err(SwarmError::Cancelled),
            // A gated listing or torrent is now the first route to one of the
            // files, such as a gated candidate skipped while the rejected
            // torrent held its pins. The run stops with the gate.
            Err(PlanError::LicenceRequired { repository, gate }) => {
                self.gated = Some((repository, gate));
                return Ok(None);
            }
            // Not mirrored elsewhere, or the site is gone: the rejection
            // ends the run, and a later run plans again.
            Err(_) => return Ok(None),
        };
        if self.torrents + found.torrents.len() > MAX_TORRENTS {
            return Ok(None);
        }
        self.replacements += 1;
        self.torrents += found.torrents.len();
        let torrents = found
            .torrents
            .into_iter()
            .map(|mut planned| {
                // The plan's pin indices refer to `pins`, the pending ones.
                for (pin, _) in &mut planned.files {
                    *pin = rejection.pending[*pin];
                }
                self.excluded.insert(planned.infohash.clone());
                planned
            })
            .collect();
        Ok(Some(torrents))
    }
}
