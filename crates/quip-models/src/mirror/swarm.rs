//! Fetch planned torrent files from the Pirate Face BitTorrent swarm.
//!
//! `transfer` runs one librqbit session for a [`MirrorPlan`]. Each torrent
//! fetches only its assigned files, through [`super::storage`], into the
//! same partial slots the HTTP path uses. A file is published once librqbit has
//! every piece of it: the slot is sealed, re-hashed from disk and checked
//! against the pin's size and SHA-256, then moved to its final name. A torrent
//! is deleted from the session as soon as its files are published, so it stops
//! serving pieces, and the session stops after the last one. Nothing is
//! seeded after the download.
//!
//! A torrent whose file fails its pin, or whose storage refused a write, is
//! added to the destination's reject list and never planned again. The
//! caller may name other torrents for its unpublished files, which join the
//! running session; otherwise the transfer ends.
//!
//! Only [`super::fetch`] starts a transfer, after its notice gate allowed it.

use super::{
    plan::{MAX_TORRENTS, MirrorPlan, PlannedTorrent},
    storage::{PinnedShared, PinnedStorageFactory, StorageAbort},
    torrent::Torrent,
};
use crate::download::{
    Artifact, Cache, DownloadCancellation, DownloadError, DownloadProgress, RejectedTorrent,
    SwarmPhase, SwarmProgress, SwarmSlot, blocking, check_artifact_paths,
};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, TorrentStatsState,
    api::TorrentIdOrHash, storage::StorageFactoryExt,
};
use std::{
    collections::{HashSet, VecDeque},
    fmt,
    net::Ipv6Addr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// How long the swarm may take to deliver its first verified byte after the
/// existing partial files were checked.
pub const FIRST_DATA_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the swarm may go without a new verified byte once data arrived.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(600);
/// Peer connections for one session, split evenly across its torrents.
pub const PEER_BUDGET: usize = 64;
/// The fewest peer connections a torrent gets.
pub const MIN_PEERS_PER_TORRENT: usize = 8;
/// The most peer connections a run can hold at once. A plan stays within
/// [`PEER_BUDGET`], but torrents that replace a rejected one get at least
/// [`MIN_PEERS_PER_TORRENT`] each ([`replacement_peer_limit`]). The worst case
/// is a plan of 3 torrents at 21 peers: one is rejected, and 5 replacements
/// at 8 join the 2 left, for 42 + 40.
pub const MAX_PEER_SOCKETS: usize = 82;
/// The peer blocklist written into the staging directory for each session.
pub const BLOCKLIST_FILE: &str = "mirror-blocklist.txt";
const TICK: Duration = Duration::from_secs(1);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
const SPEED_WINDOW: Duration = Duration::from_secs(5);

/// The peer limit of each torrent in a session of `torrents`. librqbit limits
/// peers per torrent only, so this keeps the session within [`PEER_BUDGET`]
/// sockets for up to eight torrents.
pub fn peer_limit(torrents: usize) -> usize {
    (PEER_BUDGET / torrents.max(1)).max(MIN_PEERS_PER_TORRENT)
}

/// The peer limit of each of `torrents` torrents that replace a rejected one,
/// while the session's live torrents hold `live` peer slots: what they leave
/// of [`PEER_BUDGET`], split evenly, and at least [`MIN_PEERS_PER_TORRENT`].
/// The floor can take a run past the budget, up to [`MAX_PEER_SOCKETS`].
pub fn replacement_peer_limit(live: usize, torrents: usize) -> usize {
    (PEER_BUDGET.saturating_sub(live) / torrents.max(1)).max(MIN_PEERS_PER_TORRENT)
}

/// The destination's staging directory, held under its exclusive lock, and
/// the pins a swarm transfer fetches. The plan's pin indices refer to `pins`.
pub(crate) struct SwarmSlots {
    cache: Arc<Cache>,
    pins: Vec<Artifact>,
}

impl fmt::Debug for SwarmSlots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmSlots")
            .field("pins", &self.pins)
            .finish_non_exhaustive()
    }
}

impl SwarmSlots {
    /// Lock the destination's staging directory for `pins`, whose final files
    /// the caller found missing or wrong. Pins must have distinct paths, as
    /// in an [`crate::download::ArtifactManifest`].
    #[cfg(test)]
    pub(crate) async fn open(
        destination: &Path,
        pins: Vec<Artifact>,
    ) -> Result<Self, DownloadError> {
        let destination = destination.to_path_buf();
        let cache = blocking(move || Cache::open(&destination).map(Arc::new)).await?;
        Self::with_cache(cache, pins)
    }

    /// Slots in a cache the caller already holds, so one lock can span the
    /// HTTP and swarm phases. Two pins with the same path, or paths that only
    /// differ in ASCII case, would share one partial slot, so they are
    /// refused.
    pub(crate) fn with_cache(
        cache: Arc<Cache>,
        pins: Vec<Artifact>,
    ) -> Result<Self, DownloadError> {
        check_artifact_paths(&pins)?;
        Ok(Self { cache, pins })
    }

    #[cfg(test)]
    pub(crate) fn pins(&self) -> &[Artifact] {
        &self.pins
    }

    /// Infohashes of torrents that delivered wrong bytes or wrote outside
    /// their pins in an earlier transfer into this destination. A planner
    /// must never choose them again.
    #[cfg(test)]
    pub(crate) async fn rejected(
        &self,
    ) -> Result<std::collections::BTreeSet<String>, DownloadError> {
        let cache = Arc::clone(&self.cache);
        let rejected = blocking(move || cache.rejected()).await?;
        Ok(rejected.into_iter().map(|entry| entry.infohash).collect())
    }
}

/// What a finished swarm transfer did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwarmSummary {
    /// Files verified and installed, including any whose slot was already
    /// complete before the session.
    pub published_files: usize,
    pub published_bytes: u64,
    /// Payload of pieces that arrived and passed their hash in this run.
    pub transferred_bytes: u64,
    /// Every payload byte received, including pieces that failed their hash.
    pub fetched_bytes: u64,
}

/// What the swarm offered when no verified data arrived in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoPeersDetail {
    NoneFound,
    NoneConnected { found: u32 },
    NoneSentData { connected: u32 },
}

pub(crate) fn peers(count: u32) -> String {
    if count == 1 {
        "1 peer".into()
    } else {
        format!("{count} peers")
    }
}

impl fmt::Display for NoPeersDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoneFound => f.write_str("no peers found"),
            Self::NoneConnected { found } => {
                write!(f, "found {} but could not connect to any", peers(*found))
            }
            Self::NoneSentData { connected } => {
                write!(f, "connected to {}, none sent data", peers(*connected))
            }
        }
    }
}

/// Why a torrent was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegrityCause {
    /// Every piece matched the torrent, but the file does not match the pin.
    DigestMismatch,
    /// The torrent's storage refused a write and gave up on the torrent.
    Storage(StorageAbort),
}

pub(crate) fn span(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        60 => "1 minute".into(),
        seconds if seconds >= 60 && seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        1 => "1 second".into(),
        seconds => format!("{seconds} seconds"),
    }
}

pub(crate) fn integrity_message(
    path: &str,
    repository: &str,
    infohash: &str,
    cause: &IntegrityCause,
    kept: usize,
    unlisted: Option<&str>,
) -> String {
    // What happened to the torrent's files: the failed one, then any that
    // passed their pins earlier in the run and stay installed.
    let mut outcome = match (cause, kept) {
        (IntegrityCause::DigestMismatch, _) => "the file was discarded".to_owned(),
        (IntegrityCause::Storage(_), 0) => "nothing was installed from it".to_owned(),
        (IntegrityCause::Storage(_), _) => String::new(),
    };
    if kept > 0 {
        let source = match cause {
            IntegrityCause::DigestMismatch => "that torrent",
            IntegrityCause::Storage(_) => "it",
        };
        let kept = match kept {
            1 => format!("1 verified file from {source} was kept"),
            kept => format!("{kept} verified files from {source} were kept"),
        };
        outcome = if outcome.is_empty() {
            kept
        } else {
            format!("{outcome}, {kept}")
        };
    }
    let fate = match unlisted {
        None => format!("{outcome} and the torrent will not be used again"),
        Some(error) => format!(
            "{outcome}; the torrent could not be added to the reject list, so a later download may try it again: {error}"
        ),
    };
    match cause {
        IntegrityCause::DigestMismatch => format!(
            "{path} from Pirate Face ({repository}, torrent {infohash}) does not match the pinned SHA-256; {fate}"
        ),
        IntegrityCause::Storage(abort) => {
            format!("Pirate Face torrent {infohash} ({repository}) was dropped: {abort}; {fate}")
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SwarmError {
    /// No verified byte arrived within the first-data timeout.
    #[error(
        "no data from Pirate Face peers after {} ({detail}; listed seeders: {listed_seeders}); partial files were kept",
        span(*waited)
    )]
    NoPeers {
        detail: NoPeersDetail,
        listed_seeders: u32,
        waited: Duration,
    },
    /// No new verified byte arrived within the stall timeout.
    #[error(
        "the Pirate Face swarm sent no verified data for {} ({}, {seeders} seeders); {available} of {total} bytes are kept for the next download from Pirate Face",
        span(*waited),
        peers(*live)
    )]
    Stalled {
        live: u32,
        seeders: u32,
        available: u64,
        total: u64,
        waited: Duration,
    },
    /// A torrent delivered a file that fails its pin, or wrote outside its
    /// pinned files. It is on the reject list unless `unlisted` says why not.
    #[error(
        "{}",
        integrity_message(path, repository, infohash, cause, *kept, unlisted.as_deref())
    )]
    Integrity {
        path: String,
        repository: String,
        infohash: String,
        cause: IntegrityCause,
        /// Files from the torrent published earlier in the run. Each passed
        /// its pin, so they stay installed.
        kept: usize,
        /// Why the torrent could not be added to the reject list.
        unlisted: Option<String>,
    },
    /// librqbit stopped a torrent, for example after a failed disk write.
    #[error("Pirate Face torrent {infohash} stopped: {reason}")]
    Torrent { infohash: String, reason: String },
    #[error("the BitTorrent session could not start: {0}")]
    Session(String),
    #[error("invalid swarm plan: {0}")]
    InvalidPlan(&'static str),
    #[error("swarm transfer cancelled")]
    Cancelled,
    /// A local failure: the staging directory, a slot or a publish.
    #[error(transparent)]
    Download(DownloadError),
}

impl From<DownloadError> for SwarmError {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Cancelled => Self::Cancelled,
            error => Self::Download(error),
        }
    }
}

/// A torrent the transfer dropped: it delivered a file that fails its pin, or
/// its storage refused a write. It is on the reject list unless `unlisted`
/// says why not, and it left the session before this was reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rejection {
    /// The pinned file that failed, or the first one still pending.
    pub path: String,
    pub repository: String,
    pub infohash: String,
    pub cause: IntegrityCause,
    /// Files from the torrent published earlier in the run.
    pub kept: usize,
    pub unlisted: Option<String>,
    /// The pins, as indices into the transfer's slots, that the torrent was
    /// assigned and had not published, the failed one included.
    pub pending: Vec<usize>,
}

impl Rejection {
    /// The error that ends the transfer when nothing replaces the torrent.
    pub(crate) fn into_error(self) -> SwarmError {
        SwarmError::Integrity {
            path: self.path,
            repository: self.repository,
            infohash: self.infohash,
            cause: self.cause,
            kept: self.kept,
            unlisted: self.unlisted,
        }
    }
}

/// What a transfer reports while it runs.
#[derive(Debug)]
pub(crate) enum SwarmEvent {
    Progress(DownloadProgress),
    /// A torrent was dropped, and the torrents in `by`, given as repository
    /// and infohash, now fetch its pending pins in the same session.
    Replaced {
        rejection: Rejection,
        by: Vec<(String, String)>,
    },
}

/// The answer to a rejection: the torrents for exactly the rejection's
/// pending pins, or `None` to end the transfer with the rejection's integrity
/// error.
pub(crate) type Replacement = Result<Option<Vec<PlannedTorrent>>, SwarmError>;

/// The future of one [`Replace::replace`] call. It is boxed and `Send`, so the
/// transfer's future stays `Send` whatever the replacer borrows: an async
/// closure here would make the compiler check `Send` for every lifetime of its
/// borrows, which it cannot prove.
pub(crate) type ReplaceFuture<'a> = Pin<Box<dyn Future<Output = Replacement> + Send + 'a>>;

/// How [`transfer`] asks for torrents to replace a rejected one.
pub(crate) trait Replace {
    fn replace<'a>(&'a mut self, rejection: &'a Rejection) -> ReplaceFuture<'a>;
}

/// Replaces nothing: a rejected torrent ends the transfer.
#[cfg(test)]
pub(crate) struct NoReplacement;

#[cfg(test)]
impl Replace for NoReplacement {
    fn replace<'a>(&'a mut self, _: &'a Rejection) -> ReplaceFuture<'a> {
        Box::pin(std::future::ready(Ok(None)))
    }
}

/// Why a step of the transfer stopped.
enum Interrupt {
    Rejected(Box<Rejection>),
    Failed(SwarmError),
}

impl From<SwarmError> for Interrupt {
    fn from(error: SwarmError) -> Self {
        Self::Failed(error)
    }
}

impl From<DownloadError> for Interrupt {
    fn from(error: DownloadError) -> Self {
        Self::Failed(error.into())
    }
}

/// How a transfer runs. Production uses [`SwarmConfig::default`]; tests
/// shorten the timers and keep the network on loopback.
#[derive(Clone)]
pub(crate) struct SwarmConfig {
    pub first_data: Duration,
    pub stall: Duration,
    pub tick: Duration,
    pub network: SwarmNetwork,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            first_data: FIRST_DATA_TIMEOUT,
            stall: STALL_TIMEOUT,
            tick: TICK,
            network: SwarmNetwork::Public,
        }
    }
}

#[derive(Clone)]
pub(crate) enum SwarmNetwork {
    /// DHT, allowlisted trackers, a listener on every interface and the
    /// peer blocklist.
    Public,
    #[cfg(any(test, feature = "test-fixtures"))]
    Loopback(LoopbackNetwork),
}

/// The test network: no DHT, a listener on 127.0.0.1, peers given directly.
#[cfg(any(test, feature = "test-fixtures"))]
#[derive(Clone, Default)]
pub(crate) struct LoopbackNetwork {
    /// Peers given to every torrent.
    pub peers: Vec<std::net::SocketAddr>,
    /// Peers given only to the torrent with this infohash.
    pub peers_for: std::collections::HashMap<String, Vec<std::net::SocketAddr>>,
    /// Announce to the trackers in the metainfo.
    pub trackers: bool,
    /// Load the production peer blocklist.
    pub blocklist: bool,
    /// Run the production in-memory DHT, bootstrapped only from these
    /// addresses, instead of no DHT.
    pub dht_bootstrap: Option<Vec<String>>,
    /// Called with the session once it exists.
    pub on_session: Option<SessionHook>,
    /// Called with each torrent's infohash and storage state once the
    /// torrent is in the session.
    pub on_torrent: Option<TorrentHook>,
}

#[cfg(any(test, feature = "test-fixtures"))]
pub(crate) type SessionHook = Arc<dyn Fn(&Arc<Session>) + Send + Sync>;
#[cfg(any(test, feature = "test-fixtures"))]
pub(crate) type TorrentHook = Arc<dyn Fn(&str, &Arc<PinnedShared>) + Send + Sync>;

/// Address ranges no swarm peer may have: loopback, unspecified, private
/// (RFC 1918), shared (CGNAT), link-local, multicast and reserved IPv4 and
/// their IPv4-mapped IPv6 forms, and IPv6 loopback, unspecified, unique local,
/// link-local and multicast. Trackers, the DHT and other peers can name any
/// address, and none of them may point Quip at a local service.
///
/// librqbit reads `name:start-end` lines and stores `start..end + 1`, with a
/// saturating add, so the last address of the space (the IPv4 limited
/// broadcast, to which TCP cannot connect) stays outside the list.
pub(crate) fn blocklist() -> String {
    const V4: [(&str, &str, &str); 9] = [
        ("this-network", "0.0.0.0", "0.255.255.255"),
        ("private-10", "10.0.0.0", "10.255.255.255"),
        ("shared-cgnat", "100.64.0.0", "100.127.255.255"),
        ("loopback", "127.0.0.0", "127.255.255.255"),
        ("link-local", "169.254.0.0", "169.254.255.255"),
        ("private-172", "172.16.0.0", "172.31.255.255"),
        ("private-192", "192.168.0.0", "192.168.255.255"),
        ("multicast", "224.0.0.0", "239.255.255.255"),
        ("reserved", "240.0.0.0", "255.255.255.255"),
    ];
    const V6: [(&str, &str, &str); 5] = [
        ("unspecified6", "::", "::"),
        ("loopback6", "::1", "::1"),
        (
            "unique-local6",
            "fc00::",
            "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ),
        (
            "link-local6",
            "fe80::",
            "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ),
        (
            "multicast6",
            "ff00::",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ),
    ];
    let mut text = String::from("# Written by Quip for one Pirate Face swarm session.\n");
    for (name, start, end) in V4 {
        text.push_str(&format!("{name}:{start}-{end}\n"));
    }
    for (name, start, end) in V4 {
        text.push_str(&format!("mapped-{name}:::ffff:{start}-::ffff:{end}\n"));
    }
    for (name, start, end) in V6 {
        text.push_str(&format!("{name}:{start}-{end}\n"));
    }
    text
}

/// The librqbit session options. Nothing persists outside the destination:
/// the DHT and the session keep no state on disk, and there is no fast resume.
/// Local service discovery and UPnP are off, the TCP listener takes an
/// ephemeral port, the session adds no trackers of its own, and trackers and
/// peers see librqbit's default client name.
pub(crate) fn session_options(
    network: &SwarmNetwork,
    blocklist_url: Option<String>,
) -> SessionOptions {
    #[cfg_attr(
        not(any(test, feature = "test-fixtures")),
        expect(unused_mut, reason = "only tests change the network")
    )]
    let mut options = SessionOptions {
        dht: Some(DhtSessionConfig {
            bootstrap_addrs: None,
            port: None,
            persistence: None,
        }),
        disable_trackers: false,
        fastresume: false,
        persistence: None,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: (Ipv6Addr::UNSPECIFIED, 0).into(),
            enable_upnp_port_forwarding: false,
            announce_port: None,
            ..ListenerOptions::default()
        }),
        blocklist_url,
        allowlist_url: None,
        trackers: HashSet::new(),
        peer_limit: None,
        disable_local_service_discovery: true,
        client_name_and_version: None,
        ..SessionOptions::default()
    };
    match network {
        SwarmNetwork::Public => {}
        #[cfg(any(test, feature = "test-fixtures"))]
        SwarmNetwork::Loopback(loopback) => {
            options.dht = loopback
                .dht_bootstrap
                .clone()
                .map(|bootstrap| DhtSessionConfig {
                    bootstrap_addrs: Some(bootstrap),
                    port: None,
                    persistence: None,
                });
            options.disable_trackers = !loopback.trackers;
            options.listen = Some(ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                enable_upnp_port_forwarding: false,
                ipv4_only: true,
                ..ListenerOptions::default()
            });
        }
    }
    options
}

/// Fetch every pin in `slots` from the torrents of `plan` and publish each
/// one once it matches its pin. `plan` must assign every pin of `slots` to
/// exactly one torrent file, as [`super::plan::plan`] does for the same pins.
///
/// Progress covers only the pins in `slots`. The run fails with
/// [`SwarmError::NoPeers`] when no verified byte arrives within two minutes
/// after the existing partial files were checked, and with
/// [`SwarmError::Stalled`] after ten minutes without a new one. Partial
/// files are kept on every failure except a rejected file. A partial file
/// the swarm never wrote to stays as the HTTP path left it, resumable over
/// HTTP; one it wrote to resumes only in a later swarm transfer.
///
/// When a torrent is rejected, `replace` is asked for torrents that hold its
/// pending pins. They join the running session, with fresh slots for those
/// pins, and [`SwarmEvent::Replaced`] reports them. If no byte was verified
/// since the rejection, the first-data timer starts again when their check
/// ends. `None` ends the run with the rejection's [`SwarmError::Integrity`].
/// The run holds at most [`MAX_TORRENTS`] torrents, rejected ones included.
///
/// Every librqbit task of the run stops when the future completes or is
/// dropped, so the session never outlives the call.
pub(crate) async fn transfer(
    config: &SwarmConfig,
    plan: &MirrorPlan,
    slots: &SwarmSlots,
    cancellation: &DownloadCancellation,
    mut on_event: impl FnMut(SwarmEvent),
    replace: &mut impl Replace,
) -> Result<SwarmSummary, SwarmError> {
    check_plan(plan, &slots.pins)?;
    if cancellation.is_cancelled() {
        return Err(SwarmError::Cancelled);
    }
    // librqbit runs the listener, the DHT, the trackers and every torrent and
    // peer under this token. The listener task holds the session, so dropping
    // the session stops none of them. If this future is dropped at any await
    // point instead of cancelled, the guard cancels them all, so nothing keeps
    // listening or uploading once the caller stops polling.
    let session_token = CancellationToken::new();
    let _stop_on_drop = session_token.clone().drop_guard();
    let mut meter = Meter::new(plan, &slots.pins);
    on_event(SwarmEvent::Progress(
        meter.progress(&[], SwarmPhase::Checking),
    ));

    let cache = Arc::clone(&slots.cache);
    let pins = slots.pins.clone();
    let blocklist_wanted = match &config.network {
        SwarmNetwork::Public => true,
        #[cfg(any(test, feature = "test-fixtures"))]
        SwarmNetwork::Loopback(loopback) => loopback.blocklist,
    };
    // librqbit reads the list once, while the session starts.
    let _blocklist = blocklist_wanted.then(|| StagingFile {
        cache: Arc::clone(&slots.cache),
        name: BLOCKLIST_FILE,
    });
    let (opened, staging, blocklist_url) = blocking(move || {
        let opened = pins
            .iter()
            .map(|pin| cache.swarm_slot(pin).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()?;
        let staging = cache.staging_path()?;
        let blocklist_url = if blocklist_wanted {
            let path = cache.write_staging_file(BLOCKLIST_FILE, blocklist().as_bytes())?;
            Some(file_url(&path)?)
        } else {
            None
        };
        Ok((opened, staging, blocklist_url))
    })
    .await?;

    let mut options = session_options(&config.network, blocklist_url);
    options.cancellation_token = Some(session_token.child_token());
    let session = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(SwarmError::Cancelled),
        session = Session::new_with_opts(staging.clone(), options) => {
            session.map_err(|error| SwarmError::Session(format!("{error:#}")))?
        }
    };
    #[cfg(any(test, feature = "test-fixtures"))]
    if let SwarmNetwork::Loopback(LoopbackNetwork {
        on_session: Some(hook),
        ..
    }) = &config.network
    {
        hook(&session);
    }
    let mut swarm = Swarm {
        session,
        torrents: Vec::new(),
        wake: Arc::new(Notify::new()),
        slots: opened,
        pins: &slots.pins,
        cache: &slots.cache,
        staging,
    };
    let result = swarm
        .run(
            config,
            plan,
            cancellation,
            &mut meter,
            &mut on_event,
            replace,
        )
        .await;
    swarm.shutdown().await;
    result
}

/// [`transfer`] with progress only and no replacement: a rejected torrent
/// ends the run.
#[cfg(test)]
pub(crate) async fn transfer_with(
    config: &SwarmConfig,
    plan: &MirrorPlan,
    slots: &SwarmSlots,
    cancellation: &DownloadCancellation,
    mut on_progress: impl FnMut(DownloadProgress),
) -> Result<SwarmSummary, SwarmError> {
    transfer(
        config,
        plan,
        slots,
        cancellation,
        |event| {
            if let SwarmEvent::Progress(progress) = event {
                on_progress(progress);
            }
        },
        &mut NoReplacement,
    )
    .await
}

/// A file in staging that one transfer writes and removes again, on every
/// way out of the transfer, a dropped future included.
struct StagingFile {
    cache: Arc<Cache>,
    name: &'static str,
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        // Best effort, and one unlink, so cheap enough to run in place.
        let _ = self.cache.remove_staging_file(self.name);
    }
}

fn file_url(path: &Path) -> Result<String, DownloadError> {
    reqwest::Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| DownloadError::UnsafeDestination("staging path is not absolute"))
}

/// Check that the plan assigns every pin to one file of one torrent that
/// fits it, and that every metainfo still passes Quip's torrent limits, so
/// no librqbit code reads unchecked bytes.
fn check_plan(plan: &MirrorPlan, pins: &[Artifact]) -> Result<(), SwarmError> {
    if plan.torrents.is_empty() || plan.torrents.len() > MAX_TORRENTS {
        return Err(SwarmError::InvalidPlan(
            "a plan needs one to eight torrents",
        ));
    }
    check_torrents(&plan.torrents, pins, &vec![true; pins.len()])
}

/// Check torrents that replace a rejected one: new to the run, within the
/// run's torrent limit, and covering exactly its pending pins.
fn check_replacement(
    torrents: &[PlannedTorrent],
    pins: &[Artifact],
    pending: &[usize],
    running: &[Running],
) -> Result<(), SwarmError> {
    if torrents.is_empty() || running.len() + torrents.len() > MAX_TORRENTS {
        return Err(SwarmError::InvalidPlan("a run holds one to eight torrents"));
    }
    if torrents.iter().any(|planned| {
        running
            .iter()
            .any(|torrent| torrent.infohash == planned.infohash)
    }) {
        return Err(SwarmError::InvalidPlan(
            "a replacement torrent is already in the run",
        ));
    }
    let mut wanted = vec![false; pins.len()];
    for &pin in pending {
        *wanted
            .get_mut(pin)
            .ok_or(SwarmError::InvalidPlan("a pin index is out of range"))? = true;
    }
    check_torrents(torrents, pins, &wanted)
}

/// Check that `torrents` assign every pin marked in `wanted`, and no other,
/// to one fitting file of one torrent, and that every metainfo still passes
/// Quip's torrent limits.
fn check_torrents(
    torrents: &[PlannedTorrent],
    pins: &[Artifact],
    wanted: &[bool],
) -> Result<(), SwarmError> {
    let mut infohashes = HashSet::new();
    let mut assigned = vec![false; pins.len()];
    for planned in torrents {
        let torrent = Torrent::parse(&planned.metainfo)
            .map_err(|_| SwarmError::InvalidPlan("metainfo fails the torrent limits"))?;
        if torrent.infohash() != planned.infohash || planned.torrent.infohash() != planned.infohash
        {
            return Err(SwarmError::InvalidPlan("metainfo has another infohash"));
        }
        if !infohashes.insert(planned.infohash.as_str()) {
            return Err(SwarmError::InvalidPlan("a torrent appears twice"));
        }
        if planned.files.is_empty() {
            return Err(SwarmError::InvalidPlan("a torrent has no assigned file"));
        }
        let mut files = HashSet::new();
        for &(pin, file) in &planned.files {
            let Some(artifact) = pins.get(pin).filter(|_| wanted[pin]) else {
                return Err(SwarmError::InvalidPlan("a pin index is out of range"));
            };
            if std::mem::replace(&mut assigned[pin], true) || !files.insert(file) {
                return Err(SwarmError::InvalidPlan("a pin or file is assigned twice"));
            }
            torrent
                .check_selected(file, artifact.size())
                .map_err(SwarmError::InvalidPlan)?;
        }
    }
    if assigned != wanted {
        return Err(SwarmError::InvalidPlan("the plan does not cover every pin"));
    }
    Ok(())
}

struct Assigned {
    pin: usize,
    file: usize,
    size: u64,
    published: bool,
    /// Bytes of the file in pieces that passed their hash.
    available: u64,
}

struct Running {
    infohash: String,
    repository: String,
    /// `None` once deleted from the session.
    id: Option<usize>,
    handle: Arc<ManagedTorrent>,
    storage: Arc<PinnedShared>,
    files: Vec<Assigned>,
    checking: bool,
    /// The highest `downloaded_and_checked_bytes` seen, kept after deletion.
    checked_bytes: u64,
    /// The assigned pins' total size. Checked bytes count whole pieces,
    /// pad bytes included, so they are capped at this.
    payload: u64,
    /// The peer limit librqbit was given for the torrent.
    peer_limit: usize,
    listed_seeders: u64,
    /// Dropped from the run; its unpublished files went to other torrents.
    rejected: bool,
}

impl Running {
    /// Whether nothing more is expected from the torrent.
    fn done(&self) -> bool {
        self.rejected || self.files.iter().all(|file| file.published)
    }

    /// Files whose bytes count for this run: all of them, or only those
    /// published before the torrent was rejected.
    fn counted(&self) -> impl Iterator<Item = &Assigned> {
        self.files
            .iter()
            .filter(|file| file.published || !self.rejected)
    }

    /// Read librqbit's verified-payload counter while the torrent is live.
    fn observe_checked(&mut self) {
        if let Some(live) = self.handle.live() {
            self.checked_bytes = self.checked_bytes.max(live.get_downloaded_bytes());
        }
    }
}

struct Swarm<'a> {
    session: Arc<Session>,
    torrents: Vec<Running>,
    wake: Arc<Notify>,
    slots: Vec<Arc<SwarmSlot>>,
    pins: &'a [Artifact],
    cache: &'a Arc<Cache>,
    staging: PathBuf,
}

impl Swarm<'_> {
    async fn run(
        &mut self,
        config: &SwarmConfig,
        plan: &MirrorPlan,
        cancellation: &DownloadCancellation,
        meter: &mut Meter,
        on_event: &mut impl FnMut(SwarmEvent),
        replace: &mut impl Replace,
    ) -> Result<SwarmSummary, SwarmError> {
        let limit = peer_limit(plan.torrents.len());
        for planned in &plan.torrents {
            self.add(config, planned, limit, cancellation).await?;
        }
        let mut tick = tokio::time::interval(config.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let changed = match self.step(cancellation).await {
                Ok(published) => published,
                Err(Interrupt::Failed(error)) => return Err(error),
                Err(Interrupt::Rejected(rejection)) => {
                    self.replace(config, *rejection, cancellation, meter, on_event, replace)
                        .await?;
                    true
                }
            };
            let snapshot = self.session.stats_snapshot();
            meter.observe(&self.torrents, &snapshot);
            if self.torrents.iter().all(Running::done) {
                let summary = meter.summary(&self.torrents);
                on_event(SwarmEvent::Progress(
                    meter.progress(&self.torrents, SwarmPhase::Downloading),
                ));
                return Ok(summary);
            }
            let checking = self
                .torrents
                .iter()
                .any(|torrent| torrent.id.is_some() && torrent.checking);
            let phase = meter.timers(config, checking, &self.torrents)?;
            if changed || meter.due() {
                on_event(SwarmEvent::Progress(meter.progress(&self.torrents, phase)));
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(SwarmError::Cancelled),
                _ = self.wake.notified() => {}
                _ = tick.tick() => {}
            }
        }
    }

    async fn add(
        &mut self,
        config: &SwarmConfig,
        planned: &PlannedTorrent,
        peer_limit: usize,
        cancellation: &DownloadCancellation,
    ) -> Result<(), SwarmError> {
        let pins = self.pins;
        let storage = Arc::new(PinnedShared::new(
            planned.torrent.files().len(),
            planned
                .files
                .iter()
                .map(|&(pin, file)| (file, pin, pins[pin].size(), Arc::clone(&self.slots[pin]))),
            Arc::clone(&self.wake),
        ));
        #[cfg_attr(
            not(any(test, feature = "test-fixtures")),
            expect(unused_mut, reason = "only tests give peers")
        )]
        let mut options = AddTorrentOptions {
            only_files: Some(planned.files.iter().map(|&(_, file)| file).collect()),
            overwrite: true,
            output_folder: Some(self.staging.to_string_lossy().into_owned()),
            storage_factory: Some(PinnedStorageFactory::new(Arc::clone(&storage)).boxed()),
            peer_limit: Some(peer_limit),
            ..AddTorrentOptions::default()
        };
        match &config.network {
            SwarmNetwork::Public => {}
            #[cfg(any(test, feature = "test-fixtures"))]
            SwarmNetwork::Loopback(loopback) => {
                let mut peers = loopback.peers.clone();
                if let Some(more) = loopback.peers_for.get(&planned.infohash) {
                    peers.extend(more);
                }
                options.initial_peers = (!peers.is_empty()).then_some(peers);
            }
        }
        let added = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(SwarmError::Cancelled),
            added = self.session.add_torrent(
                AddTorrent::from_bytes(planned.metainfo.clone()),
                Some(options),
            ) => added,
        };
        let (id, handle) = match added {
            Ok(AddTorrentResponse::Added(id, handle)) => (id, handle),
            Ok(_) => return Err(SwarmError::InvalidPlan("a torrent appears twice")),
            Err(error) => {
                return Err(SwarmError::Torrent {
                    infohash: planned.infohash.clone(),
                    reason: format!("{error:#}"),
                });
            }
        };
        self.torrents.push(Running {
            infohash: planned.infohash.clone(),
            repository: planned.repository.clone(),
            id: Some(id),
            handle,
            storage,
            files: planned
                .files
                .iter()
                .map(|&(pin, file)| Assigned {
                    pin,
                    file,
                    size: pins[pin].size(),
                    published: false,
                    available: 0,
                })
                .collect(),
            checking: true,
            checked_bytes: 0,
            payload: planned.files.iter().map(|&(pin, _)| pins[pin].size()).sum(),
            peer_limit,
            listed_seeders: planned.listed_seeders,
            rejected: false,
        });
        #[cfg(any(test, feature = "test-fixtures"))]
        if let SwarmNetwork::Loopback(LoopbackNetwork {
            on_torrent: Some(hook),
            ..
        }) = &config.network
        {
            hook(
                &planned.infohash,
                &self.torrents[self.torrents.len() - 1].storage,
            );
        }
        Ok(())
    }

    /// Sample every torrent, reject a misbehaving one, publish ready files
    /// and delete torrents whose files are all published. Returns whether a
    /// file was published.
    async fn step(&mut self, cancellation: &DownloadCancellation) -> Result<bool, Interrupt> {
        let mut published = false;
        for index in 0..self.torrents.len() {
            if self.torrents[index].id.is_none() {
                continue;
            }
            let stats = self.torrents[index].handle.stats();
            // librqbit adds a verified piece to this counter before it adds
            // the piece to its file's progress, and `stats()` reads the
            // counter before the file progress. Read after the sample, the
            // counter covers every piece the sample's file progress holds, so
            // a file is never published with its last pieces uncounted.
            self.torrents[index].observe_checked();
            // Checked after sampling: a write the storage refused can also be
            // what moved the torrent into librqbit's error state.
            if let Some((abort, file)) = self.torrents[index].storage.aborted() {
                return Err(Interrupt::Rejected(Box::new(
                    self.reject(index, IntegrityCause::Storage(abort), file)
                        .await,
                )));
            }
            let torrent = &mut self.torrents[index];
            match stats.state {
                TorrentStatsState::Initializing { .. } => torrent.checking = true,
                // Only a transition: the transfer never pauses a torrent.
                TorrentStatsState::Paused => torrent.checking = false,
                TorrentStatsState::Live => {
                    torrent.checking = false;
                    for file in &mut torrent.files {
                        if !file.published {
                            file.available = stats
                                .file_progress
                                .get(file.file)
                                .copied()
                                .unwrap_or(0)
                                .min(file.size);
                        }
                    }
                    if let Some(live) = &stats.live {
                        torrent.checked_bytes = torrent
                            .checked_bytes
                            .max(live.snapshot.downloaded_and_checked_bytes);
                    }
                }
                TorrentStatsState::Error => {
                    return Err(SwarmError::Torrent {
                        infohash: torrent.infohash.clone(),
                        reason: stats.error.unwrap_or_else(|| "unknown error".into()),
                    }
                    .into());
                }
            }
            if self.torrents[index].checking {
                continue;
            }
            for position in 0..self.torrents[index].files.len() {
                let file = &self.torrents[index].files[position];
                if file.published || file.available < file.size {
                    continue;
                }
                let (pin, file_index) = (file.pin, file.file);
                self.publish(index, pin, file_index, cancellation).await?;
                self.torrents[index].files[position].published = true;
                published = true;
            }
            if self.torrents[index].done() {
                // Stop serving the torrent's pieces as soon as its files are in place.
                self.delete(index).await;
            }
        }
        Ok(published)
    }

    /// Delete a torrent from the session, after a last read of its counter,
    /// which stops with it.
    async fn delete(&mut self, index: usize) {
        let torrent = &mut self.torrents[index];
        if let Some(id) = torrent.id.take() {
            torrent.observe_checked();
            let _ = self.session.delete(TorrentIdOrHash::Id(id), false).await;
        }
    }

    async fn publish(
        &mut self,
        index: usize,
        pin: usize,
        file_index: usize,
        cancellation: &DownloadCancellation,
    ) -> Result<(), Interrupt> {
        self.torrents[index].storage.seal(file_index);
        let slot = Arc::clone(&self.slots[pin]);
        let artifact = self.pins[pin].clone();
        let token = cancellation.clone();
        match blocking(move || slot.publish(&artifact, &token)).await {
            Ok(()) => Ok(()),
            Err(DownloadError::DigestMismatch) => Err(Interrupt::Rejected(Box::new(
                self.reject(index, IntegrityCause::DigestMismatch, Some(file_index))
                    .await,
            ))),
            Err(error) => Err(error.into()),
        }
    }

    /// Delete the torrent from the session, refuse every later write through
    /// its storage, and add it to the reject list.
    async fn reject(
        &mut self,
        index: usize,
        cause: IntegrityCause,
        file_index: Option<usize>,
    ) -> Rejection {
        self.delete(index).await;
        let torrent = &mut self.torrents[index];
        torrent.rejected = true;
        // A peer task that outlived the deletion can no longer write into the
        // slots, which a replacement takes over.
        torrent.storage.seal_all();
        let pin = file_index
            .and_then(|file| torrent.storage.mapped(file))
            .map(|mapped| mapped.pin)
            .or_else(|| {
                torrent
                    .files
                    .iter()
                    .find(|file| !file.published)
                    .map(|file| file.pin)
            })
            .unwrap_or(torrent.files[0].pin);
        let artifact = &self.pins[pin];
        let entry = RejectedTorrent {
            infohash: torrent.infohash.clone(),
            repository: torrent.repository.clone(),
            path: artifact.path().to_owned(),
            sha256: artifact.sha256().to_owned(),
        };
        let cache = Arc::clone(self.cache);
        // A list that cannot be written only costs one more attempt at the
        // torrent on a later run, which is checked the same way; the
        // integrity failure is what the caller must see, with the reason the
        // torrent was not listed.
        let unlisted = blocking(move || cache.reject(entry))
            .await
            .err()
            .map(|error| error.to_string());
        let torrent = &self.torrents[index];
        Rejection {
            path: artifact.path().to_owned(),
            repository: torrent.repository.clone(),
            infohash: torrent.infohash.clone(),
            cause,
            kept: torrent.files.iter().filter(|file| file.published).count(),
            unlisted,
            pending: torrent
                .files
                .iter()
                .filter(|file| !file.published)
                .map(|file| file.pin)
                .collect(),
        }
    }

    /// Ask for torrents that replace a rejected one and add them to the
    /// session, or end the run with the rejection when there are none.
    async fn replace(
        &mut self,
        config: &SwarmConfig,
        rejection: Rejection,
        cancellation: &DownloadCancellation,
        meter: &mut Meter,
        on_event: &mut impl FnMut(SwarmEvent),
        replace: &mut impl Replace,
    ) -> Result<(), SwarmError> {
        let replaced = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(SwarmError::Cancelled),
            replaced = replace.replace(&rejection) => replaced?,
        };
        let Some(torrents) = replaced else {
            return Err(rejection.into_error());
        };
        check_replacement(&torrents, self.pins, &rejection.pending, &self.torrents)?;
        // Fresh slots for the pending pins: the rejected torrent's storage
        // still holds the old ones, and a discarded part file is gone.
        let cache = Arc::clone(self.cache);
        let pending: Vec<(usize, Artifact)> = rejection
            .pending
            .iter()
            .map(|&pin| (pin, self.pins[pin].clone()))
            .collect();
        let opened = blocking(move || {
            pending
                .iter()
                .map(|(pin, artifact)| Ok((*pin, Arc::new(cache.swarm_slot(artifact)?))))
                .collect::<Result<Vec<_>, DownloadError>>()
        })
        .await?;
        for (pin, slot) in opened {
            self.slots[pin] = slot;
        }
        // The rest of the peer budget, split across the new torrents.
        let live: usize = self
            .torrents
            .iter()
            .filter(|torrent| torrent.id.is_some())
            .map(|torrent| torrent.peer_limit)
            .sum();
        let limit = replacement_peer_limit(live, torrents.len());
        for planned in &torrents {
            self.add(config, planned, limit, cancellation).await?;
        }
        meter.replaced(&self.torrents);
        on_event(SwarmEvent::Replaced {
            rejection,
            by: torrents
                .iter()
                .map(|planned| (planned.repository.clone(), planned.infohash.clone()))
                .collect(),
        });
        Ok(())
    }

    /// Keep the partial files, delete every torrent and stop the session,
    /// which closes the listener and the DHT.
    async fn shutdown(&mut self) {
        let slots = self.slots.clone();
        let _ = blocking(move || {
            for slot in &slots {
                let _ = slot.sync();
            }
            Ok(())
        })
        .await;
        for index in 0..self.torrents.len() {
            self.delete(index).await;
        }
        self.session.stop().await;
    }
}

/// Totals, peer maxima, timers and speed for progress.
struct Meter {
    total_bytes: u64,
    total_files: usize,
    listed_seeders: u32,
    peers_live: u32,
    seeders_live: u32,
    peers_seen_max: u32,
    peers_connected_max: u32,
    /// Outgoing connections established in the session so far.
    connections: u64,
    /// Connections established before the first-data timer last started
    /// again, which no longer count.
    connections_before: u64,
    fetched_bytes: u64,
    /// When the last torrent finished checking existing partial files.
    checked_at: Option<Instant>,
    verified_payload: u64,
    /// When the verified payload last grew.
    data_at: Option<Instant>,
    /// The verified payload when a rejected torrent was replaced. If it has
    /// not grown when the replacement's check ends, the first-data timer
    /// starts again.
    restart: Option<u64>,
    speed: VecDeque<(Instant, u64)>,
    emitted_at: Option<Instant>,
}

impl Meter {
    fn new(plan: &MirrorPlan, pins: &[Artifact]) -> Self {
        Self {
            total_bytes: pins.iter().map(Artifact::size).sum(),
            total_files: pins.len(),
            listed_seeders: seeders(plan.torrents.iter().map(|torrent| torrent.listed_seeders)),
            peers_live: 0,
            seeders_live: 0,
            peers_seen_max: 0,
            peers_connected_max: 0,
            connections: 0,
            connections_before: 0,
            fetched_bytes: 0,
            checked_at: None,
            verified_payload: 0,
            data_at: None,
            restart: None,
            speed: VecDeque::new(),
            emitted_at: None,
        }
    }

    /// Torrents replaced a rejected one.
    fn replaced(&mut self, torrents: &[Running]) {
        self.listed_seeders = seeders(
            torrents
                .iter()
                .filter(|torrent| !torrent.rejected)
                .map(|torrent| torrent.listed_seeders),
        );
        self.restart = Some(self.verified_payload);
    }

    fn observe(
        &mut self,
        torrents: &[Running],
        snapshot: &librqbit::session_stats::snapshot::SessionStatsSnapshot,
    ) {
        let peers = &snapshot.peers;
        let connections = &snapshot.connections;
        self.connections = [&connections.tcp, &connections.utp, &connections.socks]
            .iter()
            .map(|kind| kind.v4.successes + kind.v6.successes)
            .sum();
        self.peers_live = peers.live;
        self.seeders_live = peers.live_seeders;
        self.peers_seen_max = self.peers_seen_max.max(peers.seen);
        // An outgoing connection counts once it is established, even if the
        // peer dropped it again before a sample saw it live.
        let established = self
            .connections
            .saturating_sub(self.connections_before)
            .min(u64::from(peers.seen)) as u32;
        self.peers_connected_max = self.peers_connected_max.max(peers.live).max(established);
        self.fetched_bytes = snapshot.counters.fetched_bytes;
        let now = Instant::now();
        self.speed.push_back((now, self.fetched_bytes));
        while self
            .speed
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > SPEED_WINDOW)
        {
            self.speed.pop_front();
        }
        let payload = verified_payload(torrents);
        if payload > self.verified_payload {
            self.verified_payload = payload;
            self.data_at = Some(now);
        }
    }

    /// The phase, or the error when a timer ran out. Both timers start when
    /// the last torrent finished checking and count only verified payload,
    /// so a peer that sends bad pieces or nothing cannot hold them open.
    fn timers(
        &mut self,
        config: &SwarmConfig,
        checking: bool,
        torrents: &[Running],
    ) -> Result<SwarmPhase, SwarmError> {
        if checking {
            return Ok(SwarmPhase::Checking);
        }
        let now = Instant::now();
        if let Some(payload) = self.restart.take()
            && payload == self.verified_payload
        {
            // Nothing arrived since the rejection: the replacement gets its
            // own wait for first data, and its own peer counts for the message.
            self.checked_at = Some(now);
            self.data_at = None;
            self.peers_seen_max = 0;
            self.peers_connected_max = 0;
            self.connections_before = self.connections;
        }
        let checked_at = *self.checked_at.get_or_insert(now);
        match self.data_at {
            None => {
                let waited = now.duration_since(checked_at);
                if waited >= config.first_data {
                    let detail = if self.peers_seen_max == 0 {
                        NoPeersDetail::NoneFound
                    } else if self.peers_connected_max == 0 {
                        NoPeersDetail::NoneConnected {
                            found: self.peers_seen_max,
                        }
                    } else {
                        NoPeersDetail::NoneSentData {
                            connected: self.peers_connected_max,
                        }
                    };
                    return Err(SwarmError::NoPeers {
                        detail,
                        listed_seeders: self.listed_seeders,
                        waited: config.first_data,
                    });
                }
                Ok(SwarmPhase::LookingForPeers {
                    remaining: config.first_data - waited,
                })
            }
            Some(data_at) if now.duration_since(data_at) >= config.stall => {
                Err(SwarmError::Stalled {
                    live: self.peers_live,
                    seeders: self.seeders_live,
                    available: available_bytes(torrents),
                    total: self.total_bytes,
                    waited: config.stall,
                })
            }
            Some(_) => Ok(SwarmPhase::Downloading),
        }
    }

    fn due(&mut self) -> bool {
        let now = Instant::now();
        if self
            .emitted_at
            .is_some_and(|at| now.duration_since(at) < PROGRESS_INTERVAL)
        {
            return false;
        }
        self.emitted_at = Some(now);
        true
    }

    fn bytes_per_second(&self) -> f64 {
        match (self.speed.front(), self.speed.back()) {
            (Some((first_at, first)), Some((last_at, last))) if last_at > first_at => {
                last.saturating_sub(*first) as f64 / last_at.duration_since(*first_at).as_secs_f64()
            }
            _ => 0.0,
        }
    }

    fn progress(&mut self, torrents: &[Running], phase: SwarmPhase) -> DownloadProgress {
        self.emitted_at = Some(Instant::now());
        let files = torrents.iter().flat_map(Running::counted);
        let mut available_bytes = 0;
        let mut verified_bytes = 0;
        let mut verified_files = 0;
        for file in files {
            if file.published {
                verified_files += 1;
                verified_bytes += file.size;
                available_bytes += file.size;
            } else {
                available_bytes += file.available;
            }
        }
        let bytes_per_second = self.bytes_per_second();
        let eta = if verified_files == self.total_files {
            Some(Duration::ZERO)
        } else if bytes_per_second > 0.0 && self.total_bytes > available_bytes {
            Duration::try_from_secs_f64(
                (self.total_bytes - available_bytes) as f64 / bytes_per_second,
            )
            .ok()
        } else {
            None
        };
        DownloadProgress {
            total_bytes: self.total_bytes,
            available_bytes,
            verified_bytes,
            transferred_bytes: verified_payload(torrents),
            total_files: self.total_files,
            verified_files,
            bytes_per_second,
            eta,
            swarm: Some(SwarmProgress {
                phase,
                peers_live: self.peers_live,
                seeders_live: self.seeders_live,
                peers_seen_max: self.peers_seen_max,
                peers_connected_max: self.peers_connected_max,
                listed_seeders: self.listed_seeders,
                fetched_bytes: self.fetched_bytes,
            }),
        }
    }

    fn summary(&self, torrents: &[Running]) -> SwarmSummary {
        let published = torrents
            .iter()
            .flat_map(|torrent| &torrent.files)
            .filter(|file| file.published);
        SwarmSummary {
            published_files: published.clone().count(),
            published_bytes: published.map(|file| file.size).sum(),
            transferred_bytes: verified_payload(torrents),
            fetched_bytes: self.fetched_bytes,
        }
    }
}

/// Listed seeders summed for progress, which counts them in a `u32`.
fn seeders(listed: impl Iterator<Item = u64>) -> u32 {
    listed.sum::<u64>().min(u64::from(u32::MAX)) as u32
}

/// Bytes of every pin in pieces that passed their hash, published files
/// whole. A rejected torrent's unpublished files belong to its replacement.
fn available_bytes(torrents: &[Running]) -> u64 {
    torrents
        .iter()
        .flat_map(Running::counted)
        .map(|file| {
            if file.published {
                file.size
            } else {
                file.available
            }
        })
        .sum()
}

/// Verified payload of every torrent in this run, counted once.
fn verified_payload(torrents: &[Running]) -> u64 {
    torrents
        .iter()
        .map(|torrent| torrent.checked_bytes.min(torrent.payload))
        .sum()
}
