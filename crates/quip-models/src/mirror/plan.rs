//! Find torrents on Pirate Face that hold content equal to Quip's pins.
//!
//! Pins are matched by SHA-256 only, never by path or revision label. The
//! plan covers every pin or fails before any swarm traffic:
//!
//! 1. The catalog repository's listing, then up to four of its other quants.
//! 2. `POST /api/files/by-sha256` for pins of at least 1 MiB, then the listings
//!    of the eight repositories that hold the most of them. Such a listing
//!    that is unreadable on its own is skipped; a licence-gated one stops the
//!    plan when it is the first listing to offer a pin.
//! 3. Small files match any listing fetched in steps 1 and 2.
//! 4. Torrents are chosen by greedy cover (the catalog repository's first),
//!    each one fetched and checked by [`Torrent::parse`] and
//!    [`Torrent::check_selected`], and rebuilt with only allowlisted trackers.

use super::{
    api::{
        IndexedFile, ListingAnswer, MAX_HASHES_PER_REQUEST, MIN_INDEXED_BYTES, Outage, PirateFace,
        TorrentAnswer, valid_infohash,
    },
    torrent::{Torrent, TrackerAllowlist, select_trackers},
};
use crate::download::{Artifact, DownloadCancellation};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    sync::Arc,
};

/// Torrents in one plan.
pub const MAX_TORRENTS: usize = 8;
/// Extra `&quant=` listing requests per repository.
pub const MAX_QUANT_LOOKUPS: usize = 4;
/// Repositories named by the by-SHA-256 index whose listings are fetched.
pub const MAX_INDEXED_REPOSITORIES: usize = 8;

/// A file to fetch, as Quip pins it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub path: String,
    pub size: u64,
    /// 64 lowercase hex digits.
    pub sha256: String,
}

impl From<&Artifact> for Pin {
    fn from(artifact: &Artifact) -> Self {
        Self {
            path: artifact.path().to_owned(),
            size: artifact.size(),
            sha256: artifact.sha256().to_owned(),
        }
    }
}

/// What to plan: the pins still unverified, the catalog pin of the model, and
/// torrents that delivered wrong bytes before.
#[derive(Clone, Copy, Debug)]
pub struct PlanRequest<'a> {
    pub repository: &'a str,
    /// Only orders the catalog repository's quants; matching is by content.
    pub revision: &'a str,
    pub pins: &'a [Pin],
    /// Infohashes never used again.
    pub rejected: &'a BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct MirrorPlan {
    pub torrents: Vec<PlannedTorrent>,
}

#[derive(Clone, Debug)]
pub struct PlannedTorrent {
    pub infohash: String,
    pub repository: String,
    pub quant: Option<String>,
    /// The checked torrent, with its original trackers.
    pub torrent: Arc<Torrent>,
    /// Metainfo rebuilt around the original `info` bytes with only the kept trackers.
    pub metainfo: Vec<u8>,
    /// `(pin index, torrent file index)` pairs.
    pub files: Vec<(usize, usize)>,
    /// From the listing; informational only.
    pub listed_seeders: u64,
}

/// Why a pin has no torrent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MissingReason {
    /// No fetched listing holds its SHA-256.
    NotListed,
    /// Listings hold it, but no torrent could be used for it.
    Unusable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingFile {
    pub path: String,
    pub size: u64,
    pub reason: MissingReason,
}

/// Which kind of licence gate stopped the lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LicenceGate {
    /// A JSON 401 or 403.
    Status(u16),
    /// The listing matches needed pins but carries no torrent for anonymous clients.
    NoTorrent,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("the pins hold the same content at {first} and {second}")]
    DuplicateContent { first: String, second: String },
    #[error("Pirate Face does not have every file ({} missing)", missing.len())]
    NotMirrored {
        missing: Vec<MissingFile>,
        /// Repositories whose torrents held other pins.
        found_in: Vec<String>,
    },
    #[error("Pirate Face lists {repository} only after its licence is accepted")]
    LicenceRequired {
        repository: String,
        gate: LicenceGate,
    },
    #[error("Pirate Face is unavailable ({0})")]
    Unavailable(Outage),
    #[error("invalid mirror request: {0}")]
    InvalidRequest(&'static str),
    #[error("mirror lookup cancelled")]
    Cancelled,
}

impl From<Outage> for PlanError {
    fn from(outage: Outage) -> Self {
        Self::Unavailable(outage)
    }
}

#[derive(Clone, Debug)]
enum TorrentFetch {
    Usable(Arc<Torrent>),
    Unusable(String),
    Gated(u16),
}

/// Answers kept for one fetch run, so planning again after a rejected
/// torrent sends no repeated lookups. Site outages are never kept; a listing
/// that is unreadable on its own, or answers a 4xx other than 408 and 429, is.
#[derive(Default)]
pub struct LookupCache {
    listings: HashMap<(String, Option<String>), Result<ListingAnswer, Outage>>,
    indexed: HashMap<String, Vec<IndexedFile>>,
    torrents: HashMap<String, TorrentFetch>,
    trackers: Option<Vec<String>>,
}

impl fmt::Debug for LookupCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LookupCache")
            .field("listings", &self.listings.len())
            .field("indexed", &self.indexed.len())
            .field("torrents", &self.torrents.len())
            .finish()
    }
}

impl LookupCache {
    async fn listing(
        &mut self,
        api: &PirateFace,
        repository: &str,
        quant: Option<&str>,
    ) -> Result<ListingAnswer, Outage> {
        let key = (repository.to_owned(), quant.map(str::to_owned));
        if let Some(answer) = self.listings.get(&key) {
            return answer.clone();
        }
        let answer = api.listing(repository, quant).await;
        if answer
            .as_ref()
            .err()
            .is_none_or(|outage| listing_defect(*outage).is_some())
        {
            self.listings.insert(key, answer.clone());
        }
        answer
    }

    async fn indexed(
        &mut self,
        api: &PirateFace,
        hashes: &[&str],
    ) -> Result<BTreeMap<String, Vec<IndexedFile>>, Outage> {
        let unknown: Vec<&str> = hashes
            .iter()
            .copied()
            .filter(|hash| !self.indexed.contains_key(*hash))
            .collect();
        for batch in unknown.chunks(MAX_HASHES_PER_REQUEST) {
            let mut answer = api.by_sha256(batch).await?;
            for hash in batch {
                self.indexed
                    .insert((*hash).to_owned(), answer.remove(*hash).unwrap_or_default());
            }
        }
        Ok(hashes
            .iter()
            .map(|hash| ((*hash).to_owned(), self.indexed[*hash].clone()))
            .collect())
    }

    async fn torrent(&mut self, api: &PirateFace, infohash: &str) -> Result<TorrentFetch, Outage> {
        if let Some(fetch) = self.torrents.get(infohash) {
            return Ok(fetch.clone());
        }
        let fetch = match api.torrent(infohash).await? {
            TorrentAnswer::LicenceRequired { status } => TorrentFetch::Gated(status),
            TorrentAnswer::Withdrawn { status } => {
                TorrentFetch::Unusable(format!("torrent withdrawn (HTTP {status})"))
            }
            TorrentAnswer::TooLarge => TorrentFetch::Unusable("torrent too large".into()),
            TorrentAnswer::Metainfo(bytes) => match Torrent::parse(&bytes) {
                Err(error) => TorrentFetch::Unusable(format!("torrent rejected: {error}")),
                Ok(torrent) if torrent.infohash() != infohash => TorrentFetch::Unusable(
                    "torrent rejected: its infohash differs from its listing".into(),
                ),
                Ok(torrent) => TorrentFetch::Usable(Arc::new(torrent)),
            },
        };
        self.torrents.insert(infohash.to_owned(), fetch.clone());
        Ok(fetch)
    }

    async fn trackers(&mut self, api: &PirateFace) -> Vec<String> {
        if self.trackers.is_none() {
            // Any failure leaves the built-in allowlist in place.
            self.trackers = Some(api.trackers().await.unwrap_or_default());
        }
        self.trackers.clone().unwrap_or_default()
    }
}

/// One listed torrent that holds some pins.
#[derive(Debug)]
struct Candidate {
    repository: String,
    quant: Option<String>,
    infohash: Option<String>,
    seeders: u64,
    catalog: bool,
    /// Pin index to the listing's path for that content.
    holds: BTreeMap<usize, String>,
}

/// Plan a fetch of `request.pins` from Pirate Face.
pub async fn plan(
    api: &PirateFace,
    cache: &mut LookupCache,
    request: PlanRequest<'_>,
    cancellation: &DownloadCancellation,
) -> Result<MirrorPlan, PlanError> {
    if cancellation.is_cancelled() {
        return Err(PlanError::Cancelled);
    }
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(PlanError::Cancelled),
        result = Planner::new(api, cache, request)?.run() => result,
    }
}

struct Planner<'a> {
    api: &'a PirateFace,
    cache: &'a mut LookupCache,
    request: PlanRequest<'a>,
    by_hash: BTreeMap<&'a str, usize>,
    candidates: Vec<Candidate>,
    /// Repositories whose listings were added as candidates.
    visited: BTreeSet<String>,
    /// Pins already sent to the by-SHA-256 index.
    queried: BTreeSet<usize>,
    /// Repositories that are licence-gated, with the pins the index says they hold.
    gated: BTreeMap<String, (LicenceGate, BTreeSet<usize>)>,
    /// Why a candidate that held a pin could not be used for it.
    unusable: BTreeMap<usize, String>,
}

impl<'a> Planner<'a> {
    fn new(
        api: &'a PirateFace,
        cache: &'a mut LookupCache,
        request: PlanRequest<'a>,
    ) -> Result<Self, PlanError> {
        if request.pins.is_empty() {
            return Err(PlanError::InvalidRequest("no files to look up"));
        }
        if !valid_repository(request.repository) {
            return Err(PlanError::InvalidRequest("invalid catalog repository"));
        }
        let mut by_hash = BTreeMap::new();
        for (index, pin) in request.pins.iter().enumerate() {
            if pin.sha256.len() != 64
                || !pin
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(PlanError::InvalidRequest(
                    "pins need 64 lowercase hex digits",
                ));
            }
            if let Some(first) = by_hash.insert(pin.sha256.as_str(), index) {
                return Err(PlanError::DuplicateContent {
                    first: request.pins[first].path.clone(),
                    second: pin.path.clone(),
                });
            }
        }
        Ok(Self {
            api,
            cache,
            request,
            by_hash,
            candidates: Vec::new(),
            visited: BTreeSet::new(),
            queried: BTreeSet::new(),
            gated: BTreeMap::new(),
            unusable: BTreeMap::new(),
        })
    }

    async fn run(mut self) -> Result<MirrorPlan, PlanError> {
        self.catalog_repository().await?;
        let mut pass = 0;
        let mut query = self.unheld();
        let chosen = loop {
            pass += 1;
            // Ask the index about large pins no usable candidate holds, then
            // stop before fetching any torrent if a pin is still unheld.
            self.indexed_repositories(&query).await?;
            let unheld = self.unheld();
            if !unheld.is_empty() {
                return Err(self.uncovered(&unheld, &[]));
            }
            let chosen = self.cover().await?;
            let covered: BTreeSet<usize> = chosen
                .iter()
                .flat_map(|planned| planned.files.iter().map(|(pin, _)| *pin))
                .collect();
            let missing: BTreeSet<usize> = (0..self.request.pins.len())
                .filter(|pin| !covered.contains(pin))
                .collect();
            if missing.is_empty() {
                break chosen;
            }
            // Torrents of the listings found so far could not be used for
            // some pins. The index may still name other repositories for them.
            let fresh = missing
                .iter()
                .any(|pin| !self.queried.contains(pin) && self.indexable(*pin));
            if pass > 1 || !fresh {
                return Err(self.uncovered(&missing, &chosen));
            }
            query = missing;
        };
        let site = self.cache.trackers(self.api).await;
        let mut allow = TrackerAllowlist::default();
        allow.extend_from_site(&site);
        let torrents = chosen
            .into_iter()
            .map(|mut planned| {
                let trackers = select_trackers(planned.torrent.trackers(), &site, &allow);
                planned.metainfo = planned.torrent.rebuild(&trackers);
                planned
            })
            .collect();
        Ok(MirrorPlan { torrents })
    }

    /// Whether a candidate's torrent may still be used: its listing names a
    /// valid torrent that is not rejected and not known to be unusable.
    fn usable(&self, candidate: &Candidate) -> bool {
        candidate.infohash.as_ref().is_some_and(|infohash| {
            !self.request.rejected.contains(infohash)
                && !matches!(
                    self.cache.torrents.get(infohash),
                    Some(TorrentFetch::Unusable(_))
                )
        })
    }

    /// Pins no usable candidate holds.
    fn unheld(&self) -> BTreeSet<usize> {
        let held: BTreeSet<usize> = self
            .candidates
            .iter()
            .filter(|candidate| self.usable(candidate))
            .flat_map(|candidate| candidate.holds.keys().copied())
            .collect();
        (0..self.request.pins.len())
            .filter(|pin| !held.contains(pin))
            .collect()
    }

    /// The by-SHA-256 index only holds files of at least 1 MiB.
    fn indexable(&self, pin: usize) -> bool {
        self.request.pins[pin].size >= MIN_INDEXED_BYTES
    }

    /// Pin indices whose content appears in `files`, with the listed paths.
    fn holdings<'f>(
        &self,
        files: impl IntoIterator<Item = &'f super::api::ListedFile>,
    ) -> BTreeMap<usize, String> {
        let mut holds = BTreeMap::new();
        for file in files {
            if let Some(&pin) = self.by_hash.get(file.sha256.as_str()) {
                holds.entry(pin).or_insert_with(|| file.path.clone());
            }
        }
        holds
    }

    async fn catalog_repository(&mut self) -> Result<(), PlanError> {
        let repository = self.request.repository;
        self.visited.insert(repository.to_owned());
        match self.listing(repository, None).await? {
            ListingAnswer::NotListed => Ok(()),
            ListingAnswer::LicenceRequired { status } => Err(PlanError::LicenceRequired {
                repository: repository.to_owned(),
                gate: LicenceGate::Status(status),
            }),
            ListingAnswer::Found(listing) => {
                if let Some(gate) = self.add_listing(repository, None, &listing, true) {
                    return Err(PlanError::LicenceRequired {
                        repository: repository.to_owned(),
                        gate,
                    });
                }
                if let Some((gate, _)) = self.other_quants(repository, &listing, true).await? {
                    return Err(PlanError::LicenceRequired {
                        repository: repository.to_owned(),
                        gate,
                    });
                }
                Ok(())
            }
        }
    }

    /// Fetch other quants of a listing whose files hold pins no candidate
    /// holds yet, with at most [`MAX_QUANT_LOOKUPS`] listing lookups. The
    /// quant at the pinned revision goes first, then the others by how many
    /// such pins they hold. Returns the gate of a licence-gated quant, with
    /// the pins its listed files hold. For another repository than the
    /// catalog one, a quant listing that is unreadable on its own is skipped.
    async fn other_quants(
        &mut self,
        repository: &str,
        listing: &super::api::Listing,
        catalog: bool,
    ) -> Result<Option<(LicenceGate, BTreeSet<usize>)>, PlanError> {
        let mut order: Vec<(bool, usize, String)> = Vec::new();
        let unheld = self.unheld();
        for quant in &listing.quants {
            if listing.quant.as_deref() == Some(quant.quant.as_str()) || !valid_quant(&quant.quant)
            {
                continue;
            }
            let count = self
                .holdings(&quant.files)
                .keys()
                .filter(|pin| unheld.contains(pin))
                .count();
            if count > 0 {
                let pinned = catalog && quant.revision.as_deref() == Some(self.request.revision);
                order.push((pinned, count, quant.quant.clone()));
            }
        }
        order.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        // Quants whose pins an earlier quant already holds are skipped
        // without a request, so only the lookups count against the limit.
        let mut lookups = 0;
        for (_, _, quant) in order {
            if lookups == MAX_QUANT_LOOKUPS {
                break;
            }
            let held: BTreeSet<usize> = listing
                .quants
                .iter()
                .find(|candidate| candidate.quant == quant)
                .map(|candidate| self.holdings(&candidate.files).into_keys().collect())
                .unwrap_or_default();
            let unheld = self.unheld();
            if !held.iter().any(|pin| unheld.contains(pin)) {
                continue;
            }
            lookups += 1;
            let answer = match self.cache.listing(self.api, repository, Some(&quant)).await {
                Ok(answer) => answer,
                Err(outage) => match listing_defect(outage).filter(|_| !catalog) {
                    Some(reason) => {
                        self.unusable_for(held.iter().copied(), &reason);
                        continue;
                    }
                    None => return Err(outage.into()),
                },
            };
            match answer {
                ListingAnswer::NotListed => {}
                ListingAnswer::LicenceRequired { status } => {
                    return Ok(Some((LicenceGate::Status(status), held)));
                }
                ListingAnswer::Found(found) => {
                    if let Some(gate) = self.add_listing(repository, Some(quant), &found, catalog) {
                        let mut pins = held;
                        pins.extend(self.holdings(&found.files).into_keys());
                        return Ok(Some((gate, pins)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Add a listing's torrent as a candidate. Returns a gate when the listing
    /// matches pins but publishes no torrent.
    fn add_listing(
        &mut self,
        repository: &str,
        quant: Option<String>,
        listing: &super::api::Listing,
        catalog: bool,
    ) -> Option<LicenceGate> {
        let holds = self.holdings(&listing.files);
        if holds.is_empty() {
            return None;
        }
        let Some(path) = listing.torrent.as_deref() else {
            return Some(LicenceGate::NoTorrent);
        };
        // The torrent must be on the same origin, at its infohash; a listing
        // whose fields disagree is not used.
        let infohash = torrent_path_infohash(path).filter(|infohash| {
            listing
                .infohash
                .as_deref()
                .is_none_or(|listed| listed.eq_ignore_ascii_case(infohash))
        });
        let unusable = match infohash {
            None => Some("its listing names no valid torrent"),
            Some(infohash) if self.request.rejected.contains(infohash) => {
                Some("its torrent delivered content that did not match before")
            }
            Some(_) => None,
        };
        if let Some(reason) = unusable {
            self.unusable_for(holds.keys().copied(), reason);
        }
        self.candidates.push(Candidate {
            repository: repository.to_owned(),
            quant: quant.or_else(|| listing.quant.clone()),
            infohash: infohash.map(str::to_owned),
            seeders: listing.seeders,
            catalog,
            holds,
        });
        None
    }

    /// Ask the by-SHA-256 index about `pins` (only those of at least 1 MiB,
    /// each once per plan) and add the listings of the repositories that
    /// hold the most of them.
    async fn indexed_repositories(&mut self, pins: &BTreeSet<usize>) -> Result<(), PlanError> {
        let request = self.request;
        let large: Vec<&str> = pins
            .iter()
            .copied()
            .filter(|pin| self.indexable(*pin) && self.queried.insert(*pin))
            .map(|pin| request.pins[pin].sha256.as_str())
            .collect();
        if large.is_empty() {
            return Ok(());
        }
        let found = self.cache.indexed(self.api, &large).await?;
        let mut repositories: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (hash, files) in &found {
            let Some(&pin) = self.by_hash.get(hash.as_str()) else {
                continue;
            };
            for file in files {
                if valid_repository(&file.repository)
                    && file.repository != self.request.repository
                    && !self.visited.contains(&file.repository)
                {
                    repositories
                        .entry(file.repository.clone())
                        .or_default()
                        .insert(pin);
                }
            }
        }
        let mut ranked: Vec<(String, BTreeSet<usize>)> = repositories.into_iter().collect();
        ranked.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        for (repository, holds) in ranked.into_iter().take(MAX_INDEXED_REPOSITORIES) {
            self.visited.insert(repository.clone());
            // Anyone can list a repository that claims the public pins, so
            // one unreadable listing must not block the others. A web page or
            // a transport failure is the site's outage and still ends the plan.
            let answer = match self.cache.listing(self.api, &repository, None).await {
                Ok(answer) => answer,
                Err(outage) => match listing_defect(outage) {
                    Some(reason) => {
                        self.unusable_for(holds.iter().copied(), &reason);
                        continue;
                    }
                    None => return Err(outage.into()),
                },
            };
            match answer {
                ListingAnswer::NotListed => {}
                ListingAnswer::LicenceRequired { status } => {
                    self.gate(repository, LicenceGate::Status(status), holds)?;
                }
                ListingAnswer::Found(listing) => {
                    if let Some(gate) = self.add_listing(&repository, None, &listing, false) {
                        let mut pins = holds;
                        pins.extend(self.holdings(&listing.files).into_keys());
                        self.gate(repository, gate, pins)?;
                        continue;
                    }
                    if let Some((gate, quant_pins)) =
                        self.other_quants(&repository, &listing, false).await?
                    {
                        let mut pins = holds;
                        pins.extend(quant_pins);
                        self.gate(repository, gate, pins)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A candidate repository is licence-gated for `pins`: the pins the index
    /// says it holds and those its fetched listings match. When it holds a
    /// pin no usable candidate holds yet, it is the first listing to offer
    /// that content, and the plan stops: Quip never takes gated content from
    /// another listing instead. Otherwise every pin it holds already has a
    /// source, and the gate is remembered in case one of them ends up
    /// without a torrent.
    fn gate(
        &mut self,
        repository: String,
        gate: LicenceGate,
        pins: BTreeSet<usize>,
    ) -> Result<(), PlanError> {
        let unheld = self.unheld();
        if pins.iter().any(|pin| unheld.contains(pin)) {
            return Err(PlanError::LicenceRequired { repository, gate });
        }
        self.gated.insert(repository, (gate, pins));
        Ok(())
    }

    /// Record why a candidate could not be used for `pins`, unless an earlier
    /// reason is known.
    fn unusable_for(&mut self, pins: impl IntoIterator<Item = usize>, reason: &str) {
        for pin in pins {
            self.unusable
                .entry(pin)
                .or_insert_with(|| reason.to_owned());
        }
    }

    /// The catalog repository's listings are strict: any outage ends the plan.
    async fn listing(
        &mut self,
        repository: &str,
        quant: Option<&str>,
    ) -> Result<ListingAnswer, PlanError> {
        Ok(self.cache.listing(self.api, repository, quant).await?)
    }

    /// Choose torrents by greedy cover and check each one. Records, per pin,
    /// why candidates that held it could not be used.
    async fn cover(&mut self) -> Result<Vec<PlannedTorrent>, PlanError> {
        let mut remaining: BTreeSet<usize> = (0..self.request.pins.len()).collect();
        let mut tried = vec![false; self.candidates.len()];
        let mut chosen = Vec::new();
        while !remaining.is_empty() && chosen.len() < MAX_TORRENTS {
            let Some(index) = self.next_candidate(&remaining, &tried) else {
                break;
            };
            tried[index] = true;
            let candidate = &self.candidates[index];
            let (repository, quant, seeders) = (
                candidate.repository.clone(),
                candidate.quant.clone(),
                candidate.seeders,
            );
            let infohash = candidate
                .infohash
                .clone()
                .expect("next_candidate returns usable candidates");
            let holds: Vec<(usize, String)> = candidate
                .holds
                .iter()
                .filter(|(pin, _)| remaining.contains(pin))
                .map(|(pin, path)| (*pin, path.clone()))
                .collect();
            let torrent = match self.cache.torrent(self.api, &infohash).await? {
                TorrentFetch::Gated(status) => {
                    return Err(PlanError::LicenceRequired {
                        repository,
                        gate: LicenceGate::Status(status),
                    });
                }
                TorrentFetch::Unusable(reason) => {
                    self.unusable_for(holds.iter().map(|(pin, _)| *pin), &reason);
                    continue;
                }
                TorrentFetch::Usable(torrent) => torrent,
            };
            let mut files = Vec::new();
            let mut used = BTreeSet::new();
            for (pin, path) in holds {
                let size = self.request.pins[pin].size;
                let checked = torrent
                    .find(&path)
                    .ok_or("the torrent has no file at the listed path")
                    .and_then(|file| torrent.check_selected(file, size).map(|()| file))
                    .and_then(|file| {
                        used.insert(file)
                            .then_some(file)
                            .ok_or("the listing names one torrent file for two pins")
                    });
                match checked {
                    Ok(file) => files.push((pin, file)),
                    Err(reason) => {
                        self.unusable
                            .entry(pin)
                            .or_insert_with(|| format!("torrent layout unsupported: {reason}"));
                    }
                }
            }
            if files.is_empty() {
                continue;
            }
            for (pin, _) in &files {
                remaining.remove(pin);
            }
            chosen.push(PlannedTorrent {
                infohash,
                repository,
                quant,
                torrent,
                metainfo: Vec::new(),
                files,
                listed_seeders: seeders,
            });
        }
        Ok(chosen)
    }

    /// The best untried candidate: the catalog repository's torrents first,
    /// then the most remaining pins, more listed seeders, and the lower
    /// infohash. Rejected torrents are never candidates.
    fn next_candidate(&self, remaining: &BTreeSet<usize>, tried: &[bool]) -> Option<usize> {
        self.candidates
            .iter()
            .enumerate()
            .filter(|(index, candidate)| !tried[*index] && self.usable(candidate))
            .map(|(index, candidate)| {
                let count = candidate
                    .holds
                    .keys()
                    .filter(|pin| remaining.contains(pin))
                    .count();
                (index, candidate, count)
            })
            .filter(|(_, _, count)| *count > 0)
            .min_by(|(_, a, a_count), (_, b, b_count)| {
                b.catalog
                    .cmp(&a.catalog)
                    .then(b_count.cmp(a_count))
                    .then(b.seeders.cmp(&a.seeders))
                    .then(a.infohash.cmp(&b.infohash))
            })
            .map(|(index, _, _)| index)
    }

    /// The error for `missing` pins: the licence gate of a repository that
    /// holds one of them, else "not mirrored".
    fn uncovered(&self, missing: &BTreeSet<usize>, chosen: &[PlannedTorrent]) -> PlanError {
        if let Some((repository, (gate, _))) = self
            .gated
            .iter()
            .find(|(_, (_, holds))| holds.iter().any(|pin| missing.contains(pin)))
        {
            return PlanError::LicenceRequired {
                repository: repository.clone(),
                gate: *gate,
            };
        }
        // After a cover, the chosen torrents; before one (a pin no listing
        // holds stops the plan before any torrent is fetched), the usable
        // candidates that hold the other pins.
        let found_in: BTreeSet<String> = if chosen.is_empty() {
            self.candidates
                .iter()
                .filter(|candidate| {
                    self.usable(candidate)
                        && candidate.holds.keys().any(|pin| !missing.contains(pin))
                })
                .map(|candidate| candidate.repository.clone())
                .collect()
        } else {
            chosen
                .iter()
                .map(|planned| planned.repository.clone())
                .collect()
        };
        PlanError::NotMirrored {
            missing: missing
                .iter()
                .map(|&pin| MissingFile {
                    path: self.request.pins[pin].path.clone(),
                    size: self.request.pins[pin].size,
                    reason: self
                        .unusable
                        .get(&pin)
                        .map_or(MissingReason::NotListed, |reason| {
                            MissingReason::Unusable(reason.clone())
                        }),
                })
                .collect(),
            found_in: found_in.into_iter().collect(),
        }
    }
}

/// Why one candidate's listing cannot be used when the failure is that
/// listing's own: an unreadable answer (over the size cap, not JSON, or not
/// the expected shape) or a 4xx status other than 408 and 429. `None` for a
/// site outage: a transport failure, a web page, a 5xx, 408, 429 or 3xx.
fn listing_defect(outage: Outage) -> Option<String> {
    match outage {
        Outage::Unreadable => Some("its listing is unreadable".into()),
        Outage::Status(status @ 400..=499) if !matches!(status, 408 | 429) => {
            Some(format!("its listing answered HTTP {status}"))
        }
        Outage::Status(_) | Outage::Transport(_) | Outage::WebPage => None,
    }
}

/// The infohash in a listing's `torrent` path, which must be exactly
/// `/api/torrents/<40 lowercase hex>.torrent` on the site's own origin.
fn torrent_path_infohash(path: &str) -> Option<&str> {
    path.strip_prefix("/api/torrents/")?
        .strip_suffix(".torrent")
        .filter(|infohash| valid_infohash(infohash))
}

/// `owner/name`, each part one alphanumeric then up to 95 of `A-Za-z0-9._-`.
pub fn valid_repository(repository: &str) -> bool {
    let part = |part: &str| {
        (1..=96).contains(&part.len())
            && part.as_bytes()[0].is_ascii_alphanumeric()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

fn valid_quant(quant: &str) -> bool {
    (1..=128).contains(&quant.len())
        && quant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}
