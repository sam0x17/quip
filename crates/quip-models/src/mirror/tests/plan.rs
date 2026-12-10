use super::super::{
    api::{MAX_HASHES_PER_REQUEST, Outage},
    bencode,
    plan::{
        LicenceGate, LookupCache, MAX_QUANT_LOOKUPS, MirrorPlan, MissingFile, MissingReason, Pin,
        PlanError, PlanRequest, PlannedTorrent, plan,
    },
    torrent::{MAX_TORRENT_BYTES, Torrent},
};
use super::{
    Answer, KIB, ListingJson, Site, SiteFixture, TorrentBuilder, content, pin, sha256_hex,
};
use crate::download::DownloadCancellation;
use std::collections::BTreeSet;

const CATALOG: &str = "org/model";
const REVISION: &str = "pinned-revision";
const PIECE: u64 = 16 * KIB;
/// Indexable by SHA-256 (at least 1 MiB) and not a whole number of pieces.
const LARGE: usize = 1024 * 1024 + 5 * 1024;
const SMALL: usize = 3000;
const PIRATE_FACE_UDP: &str = "udp://tracker.pirateface.co:6969/announce";

fn large(seed: u8) -> Vec<u8> {
    content(seed, LARGE)
}

fn small(seed: u8) -> Vec<u8> {
    content(seed, SMALL)
}

fn sha(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

async fn plan_with(
    fixture: &SiteFixture,
    cache: &mut LookupCache,
    pins: &[Pin],
    rejected: &BTreeSet<String>,
) -> Result<MirrorPlan, PlanError> {
    let request = PlanRequest {
        repository: CATALOG,
        revision: REVISION,
        pins,
        rejected,
    };
    plan(&fixture.api, cache, request, &DownloadCancellation::new()).await
}

async fn plan_once(fixture: &SiteFixture, pins: &[Pin]) -> Result<MirrorPlan, PlanError> {
    plan_with(fixture, &mut LookupCache::default(), pins, &BTreeSet::new()).await
}

/// `(pin index, torrent path)` for each planned file.
fn mapped(planned: &PlannedTorrent) -> Vec<(usize, &str)> {
    planned
        .files
        .iter()
        .map(|(pin, file)| (*pin, planned.torrent.files()[*file].path.as_str()))
        .collect()
}

fn repositories(plan: &MirrorPlan) -> Vec<&str> {
    plan.torrents
        .iter()
        .map(|planned| planned.repository.as_str())
        .collect()
}

/// A listing of `repository` for `torrent`, naming every file it holds.
fn list(site: &mut Site, repository: &str, torrent: &TorrentBuilder) -> String {
    let infohash = site.serve(torrent);
    let files = torrent
        .files
        .iter()
        .map(|entry| (entry.path.join("/"), sha(&entry.data)))
        .collect::<Vec<_>>();
    let json = ListingJson::new(
        repository,
        files
            .iter()
            .map(|(path, hash)| (path.as_str(), hash.clone()))
            .collect(),
        Some(&infohash),
    );
    site.listing(repository, None, vec![json.answer()]);
    infohash
}

fn not_mirrored(result: Result<MirrorPlan, PlanError>) -> (Vec<MissingFile>, Vec<String>) {
    match result {
        Err(PlanError::NotMirrored { missing, found_in }) => (missing, found_in),
        other => panic!("expected NotMirrored, got {other:?}"),
    }
}

#[tokio::test]
async fn content_matches_across_paths_and_revisions() {
    let (a, tokenizer, extra) = (large(1), small(2), small(9));
    let pins = [pin("a.bin", &a), pin("tokenizer.json", &tokenizer)];
    let torrent = TorrentBuilder::new(PIECE)
        .file("weights/a.bin", &a)
        .file("extra.bin", &extra)
        .file("tok/tokenizer.json", &tokenizer)
        .hybrid();
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    let mut json = ListingJson::new(
        CATALOG,
        vec![
            ("weights/a.bin", sha(&a)),
            ("extra.bin", sha(&extra)),
            ("tok/tokenizer.json", sha(&tokenizer)),
        ],
        Some(&infohash),
    );
    json.revision = "another-revision";
    json.seeders = 2;
    site.listing(CATALOG, None, vec![json.answer()]);
    let fixture = SiteFixture::start(site).await;

    let plan = plan_once(&fixture, &pins).await.unwrap();
    assert_eq!(plan.torrents.len(), 1);
    let planned = &plan.torrents[0];
    assert_eq!(planned.infohash, infohash);
    assert_eq!(planned.repository, CATALOG);
    assert_eq!(planned.listed_seeders, 2);
    assert_eq!(
        mapped(planned),
        [(0, "weights/a.bin"), (1, "tok/tokenizer.json")]
    );

    let rebuilt = Torrent::parse(&planned.metainfo).unwrap();
    assert_eq!(rebuilt.infohash(), infohash, "the info bytes are kept");
    assert_eq!(rebuilt.trackers(), [PIRATE_FACE_UDP]);
    let root = bencode::parse(&planned.metainfo).unwrap();
    for key in [&b"comment"[..], b"created by", b"url-list", b"piece layers"] {
        assert!(root.get(key).is_none(), "{}", String::from_utf8_lossy(key));
    }

    assert_eq!(fixture.listing_requests(), [(CATALOG.to_owned(), None)]);
    assert!(fixture.index_requests().is_empty(), "every pin was listed");
    assert_eq!(fixture.torrent_requests(), 1);
    assert_eq!(fixture.count("/api/trackers"), 1);
}

#[tokio::test]
async fn the_quant_at_the_pinned_revision_is_fetched_first() {
    let (a, b) = (large(1), large(2));
    let pins = [pin("a.bin", &a), pin("b.bin", &b)];
    let main = TorrentBuilder::new(PIECE).file("a.bin", &a);
    let quant = TorrentBuilder::new(PIECE).file("b.bin", &b);
    let mut site = Site::default();
    let main_hash = site.serve(&main);
    let quant_hash = site.serve(&quant);
    let mut listing = ListingJson::new(CATALOG, vec![("a.bin", sha(&a))], Some(&main_hash));
    listing.quant = Some("q-main");
    listing.quants = vec![
        ("q-main", "rev-main", vec![("a.bin", sha(&a))]),
        ("q-other", "rev-other", vec![("b.bin", sha(&b))]),
        ("q-pinned", REVISION, vec![("b.bin", sha(&b))]),
    ];
    site.listing(CATALOG, None, vec![listing.answer()]);
    let mut pinned = ListingJson::new(CATALOG, vec![("b.bin", sha(&b))], Some(&quant_hash));
    pinned.quant = Some("q-pinned");
    site.listing(CATALOG, Some("q-pinned"), vec![pinned.answer()]);
    let fixture = SiteFixture::start(site).await;

    let plan = plan_once(&fixture, &pins).await.unwrap();
    let mut quants: Vec<_> = plan
        .torrents
        .iter()
        .map(|planned| (planned.quant.as_deref(), mapped(planned)))
        .collect();
    quants.sort();
    assert_eq!(
        quants,
        [
            (Some("q-main"), vec![(0, "a.bin")]),
            (Some("q-pinned"), vec![(1, "b.bin")])
        ]
    );
    assert_eq!(
        fixture.listing_requests(),
        [
            (CATALOG.to_owned(), None),
            (CATALOG.to_owned(), Some("q-pinned".to_owned()))
        ],
        "q-other holds nothing new once q-pinned is listed"
    );
    assert!(fixture.index_requests().is_empty());
}

#[tokio::test]
async fn at_most_four_other_quants_are_fetched() {
    let files: Vec<Vec<u8>> = (1..=8).map(small).collect();
    let pins: Vec<Pin> = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| pin(&format!("s{index}.json"), bytes))
        .collect();
    let entry = |index: usize| ("f.json", sha(&files[index]));
    let mut listing = ListingJson::new(CATALOG, Vec::new(), None);
    listing.quant = Some("q-main");
    listing.quants = vec![
        ("q-c", "rev", vec![entry(4)]),
        ("q-big", "rev", vec![entry(1), entry(2), entry(3)]),
        ("q-pinned", REVISION, vec![entry(0)]),
        ("q/../evil", "rev", (0..8).map(entry).collect()),
        ("q-e", "rev", vec![entry(6)]),
        ("q-d", "rev", vec![entry(5)]),
        ("q-f", "rev", vec![entry(7)]),
    ];
    let mut site = Site::default();
    site.listing(CATALOG, None, vec![listing.answer()]);
    let fixture = SiteFixture::start(site).await;

    let (missing, found_in) = not_mirrored(plan_once(&fixture, &pins).await);
    assert_eq!(missing.len(), 8);
    assert!(
        missing
            .iter()
            .all(|file| file.reason == MissingReason::NotListed)
    );
    assert!(found_in.is_empty());
    let quants: Vec<Option<String>> = fixture
        .listing_requests()
        .into_iter()
        .map(|(_, quant)| quant)
        .collect();
    assert_eq!(quants.len(), 1 + MAX_QUANT_LOOKUPS);
    assert_eq!(
        quants,
        [
            None,
            Some("q-pinned"),
            Some("q-big"),
            Some("q-c"),
            Some("q-d")
        ]
        .map(|quant| quant.map(str::to_owned))
    );
    assert!(
        fixture.index_requests().is_empty(),
        "small files are not indexed"
    );
    assert_eq!(fixture.torrent_requests(), 0);
}

#[tokio::test]
async fn quants_skipped_without_a_request_do_not_use_up_the_lookups() {
    let files: Vec<Vec<u8>> = (1..=3).map(small).collect();
    let pins: Vec<Pin> = files
        .iter()
        .enumerate()
        .map(|(index, bytes)| pin(&format!("s{index}.json"), bytes))
        .collect();
    let entry = |index: usize| (["s0.json", "s1.json", "s2.json"][index], sha(&files[index]));
    let mut site = Site::default();
    let pinned = TorrentBuilder::new(PIECE)
        .file("s0.json", &files[0])
        .file("s1.json", &files[1]);
    let pinned_hash = site.serve(&pinned);
    let last = TorrentBuilder::new(PIECE).file("s2.json", &files[2]);
    let last_hash = site.serve(&last);
    let mut listing = ListingJson::new(CATALOG, Vec::new(), None);
    listing.quant = Some("q-main");
    // After q-pinned, three quants hold only its pins and are skipped; the
    // fifth in order is the only one holding s2.json.
    listing.quants = vec![
        ("q-pinned", REVISION, vec![entry(0), entry(1)]),
        ("q-a", "rev", vec![entry(0), entry(1)]),
        ("q-b", "rev", vec![entry(0), entry(1)]),
        ("q-c", "rev", vec![entry(0), entry(1)]),
        ("q-last", "rev", vec![entry(2)]),
    ];
    site.listing(CATALOG, None, vec![listing.answer()]);
    let mut quant = ListingJson::new(CATALOG, vec![entry(0), entry(1)], Some(&pinned_hash));
    quant.quant = Some("q-pinned");
    site.listing(CATALOG, Some("q-pinned"), vec![quant.answer()]);
    let mut quant = ListingJson::new(CATALOG, vec![entry(2)], Some(&last_hash));
    quant.quant = Some("q-last");
    site.listing(CATALOG, Some("q-last"), vec![quant.answer()]);
    let fixture = SiteFixture::start(site).await;

    let plan = plan_once(&fixture, &pins).await.unwrap();
    let mut quants: Vec<_> = plan
        .torrents
        .iter()
        .map(|planned| planned.quant.clone().unwrap_or_default())
        .collect();
    quants.sort();
    assert_eq!(quants, ["q-last", "q-pinned"]);
    assert_eq!(
        fixture.listing_requests(),
        [
            (CATALOG.to_owned(), None),
            (CATALOG.to_owned(), Some("q-pinned".to_owned())),
            (CATALOG.to_owned(), Some("q-last".to_owned()))
        ]
    );
}

#[tokio::test]
async fn by_sha256_finds_repositories_the_catalog_one_is_not_listed_under() {
    let (first, second, tokenizer) = (large(1), large(2), small(3));
    let pins = [
        pin("model-00001.safetensors", &first),
        pin("model-00002.safetensors", &second),
        pin("tokenizer.json", &tokenizer),
    ];
    let two = TorrentBuilder::new(PIECE)
        .file("s1.bin", &first)
        .file("s2.bin", &second)
        .file("tok.json", &tokenizer);
    let one = TorrentBuilder::new(PIECE).file("s2.bin", &second);
    let mut site = Site::default();
    let two_hash = list(&mut site, "org/two", &two);
    list(&mut site, "org/one", &one);
    site.indexed(&sha(&first), "org/two", "s1.bin");
    site.indexed(&sha(&first), "bad repo!", "s1.bin");
    site.indexed(&sha(&first), "../evil", "s1.bin");
    site.indexed(&sha(&first), "org/x/y", "s1.bin");
    site.indexed(&sha(&second), "org/two", "s2.bin");
    site.indexed(&sha(&second), "org/one", "s2.bin");
    site.indexed(&sha(&second), CATALOG, "s2.bin");
    let fixture = SiteFixture::start(site).await;

    let plan = plan_once(&fixture, &pins).await.unwrap();
    assert_eq!(repositories(&plan), ["org/two"]);
    assert_eq!(plan.torrents[0].infohash, two_hash);
    assert_eq!(
        mapped(&plan.torrents[0]),
        [(0, "s1.bin"), (1, "s2.bin"), (2, "tok.json")]
    );
    assert_eq!(
        fixture.listing_requests(),
        [
            (CATALOG.to_owned(), None),
            ("org/two".to_owned(), None),
            ("org/one".to_owned(), None)
        ],
        "ranked by pins held; invalid ids and the catalog repository are not fetched again"
    );
    assert_eq!(
        fixture.index_requests(),
        [vec![sha(&first), sha(&second)]],
        "only pins of at least 1 MiB are posted"
    );
    assert_eq!(
        fixture.torrent_requests(),
        1,
        "greedy cover needs one torrent"
    );

    // Privacy: nothing but the client name identifies the caller, and only
    // pinned hashes are posted.
    let pinned: BTreeSet<String> = pins.iter().map(|pin| pin.sha256.clone()).collect();
    for request in fixture.requests() {
        assert_eq!(
            request.header("user-agent"),
            Some(concat!("quip/", env!("CARGO_PKG_VERSION")))
        );
        for header in ["cookie", "authorization", "accept-language", "referer"] {
            assert_eq!(request.header(header), None, "{header}");
        }
        let expected = if request.path() == "/api/files/by-sha256" {
            "POST"
        } else {
            "GET"
        };
        assert_eq!(request.method, expected, "{}", request.target);
    }
    for hashes in fixture.index_requests() {
        assert!(hashes.iter().all(|hash| pinned.contains(hash)));
    }
}

#[tokio::test]
async fn by_sha256_queries_are_split_at_the_request_limit() {
    let pins: Vec<Pin> = (0..70u32)
        .map(|index| Pin {
            path: format!("shard-{index}.bin"),
            size: 2 * 1024 * 1024,
            sha256: format!("{index:064x}"),
        })
        .collect();
    let fixture = SiteFixture::start(Site::default()).await;
    let (missing, _) = not_mirrored(plan_once(&fixture, &pins).await);
    assert_eq!(missing.len(), 70);
    let sizes: Vec<usize> = fixture.index_requests().iter().map(Vec::len).collect();
    assert_eq!(sizes, [MAX_HASHES_PER_REQUEST, 70 - MAX_HASHES_PER_REQUEST]);
}

#[tokio::test]
async fn greedy_cover_prefers_the_catalog_then_coverage_then_seeders() {
    let (a, b) = (large(1), large(2));
    let pins = [pin("a.bin", &a), pin("b.bin", &b)];

    // The catalog repository's torrent goes first even though org/x covers
    // more; for the rest, equal coverage falls to listed seeders.
    let mut site = Site::default();
    list(
        &mut site,
        CATALOG,
        &TorrentBuilder::new(PIECE).file("a.bin", &a),
    );
    let x = TorrentBuilder::new(PIECE)
        .file("a.bin", &a)
        .file("b.bin", &b);
    list(&mut site, "org/x", &x);
    let y = TorrentBuilder::new(PIECE).file("b.bin", &b);
    let y_hash = site.serve(&y);
    let mut listing = ListingJson::new("org/y", vec![("b.bin", sha(&b))], Some(&y_hash));
    listing.seeders = 10;
    site.listing("org/y", None, vec![listing.answer()]);
    site.indexed(&sha(&b), "org/x", "b.bin");
    site.indexed(&sha(&b), "org/y", "b.bin");
    let fixture = SiteFixture::start(site).await;
    let plan = plan_once(&fixture, &pins).await.unwrap();
    assert_eq!(repositories(&plan), [CATALOG, "org/y"]);
    assert_eq!(fixture.index_requests(), [vec![sha(&b)]]);
    assert_eq!(fixture.torrent_requests(), 2);

    // Without a catalog listing, the torrent holding both pins wins over a
    // better-seeded one holding one.
    let mut site = Site::default();
    list(&mut site, "org/x", &x);
    let single = TorrentBuilder::new(PIECE).file("a.bin", &a);
    let single_hash = site.serve(&single);
    let mut listing = ListingJson::new("org/y", vec![("a.bin", sha(&a))], Some(&single_hash));
    listing.seeders = 100;
    site.listing("org/y", None, vec![listing.answer()]);
    site.indexed(&sha(&a), "org/x", "a.bin");
    site.indexed(&sha(&a), "org/y", "a.bin");
    site.indexed(&sha(&b), "org/x", "b.bin");
    let fixture = SiteFixture::start(site).await;
    let plan = plan_once(&fixture, &pins).await.unwrap();
    assert_eq!(repositories(&plan), ["org/x"]);
    assert_eq!(fixture.torrent_requests(), 1);
}

#[tokio::test]
async fn duplicate_and_invalid_pins_send_no_request() {
    let fixture = SiteFixture::start(Site::default()).await;
    let bytes = large(1);
    let pins = [pin("a.bin", &bytes), pin("copy/a.bin", &bytes)];
    assert_eq!(
        plan_once(&fixture, &pins).await.unwrap_err(),
        PlanError::DuplicateContent {
            first: "a.bin".into(),
            second: "copy/a.bin".into()
        }
    );
    let mut upper = pin("a.bin", &bytes);
    upper.sha256 = upper.sha256.to_uppercase();
    assert!(matches!(
        plan_once(&fixture, &[upper]).await,
        Err(PlanError::InvalidRequest(_))
    ));
    assert!(matches!(
        plan_once(&fixture, &[]).await,
        Err(PlanError::InvalidRequest(_))
    ));
    for repository in ["model", "../evil/x", "org/", "org/a b"] {
        let request = PlanRequest {
            repository,
            revision: REVISION,
            pins: &pins[..1],
            rejected: &BTreeSet::new(),
        };
        let result = plan(
            &fixture.api,
            &mut LookupCache::default(),
            request,
            &DownloadCancellation::new(),
        )
        .await;
        assert!(
            matches!(result, Err(PlanError::InvalidRequest(_))),
            "{repository}"
        );
    }
    let cancelled = DownloadCancellation::new();
    cancelled.cancel();
    let request = PlanRequest {
        repository: CATALOG,
        revision: REVISION,
        pins: &pins[..1],
        rejected: &BTreeSet::new(),
    };
    assert_eq!(
        plan(
            &fixture.api,
            &mut LookupCache::default(),
            request,
            &cancelled
        )
        .await
        .unwrap_err(),
        PlanError::Cancelled
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn missing_files_stop_the_plan_before_any_torrent_is_fetched() {
    let (a, b, tokenizer) = (large(1), large(2), small(3));
    let pins = [
        pin("a.bin", &a),
        pin("b.bin", &b),
        pin("tokenizer.json", &tokenizer),
    ];
    let mut site = Site::default();
    list(
        &mut site,
        CATALOG,
        &TorrentBuilder::new(PIECE).file("a.bin", &a),
    );
    let fixture = SiteFixture::start(site).await;

    let (missing, found_in) = not_mirrored(plan_once(&fixture, &pins).await);
    assert_eq!(
        missing,
        [
            MissingFile {
                path: "b.bin".into(),
                size: LARGE as u64,
                reason: MissingReason::NotListed
            },
            MissingFile {
                path: "tokenizer.json".into(),
                size: SMALL as u64,
                reason: MissingReason::NotListed
            }
        ]
    );
    assert_eq!(found_in, [CATALOG]);
    assert_eq!(fixture.index_requests(), [vec![sha(&b)]]);
    assert_eq!(fixture.torrent_requests(), 0);
    assert_eq!(fixture.count("/api/trackers"), 0);
    assert_eq!(
        PlanError::NotMirrored { missing, found_in }.to_string(),
        "Pirate Face does not have every file (2 missing)"
    );
}

#[tokio::test]
async fn licence_gates_stop_the_plan() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    let torrent = TorrentBuilder::new(PIECE).file("a.bin", &a);
    let gate = |repository: &str, gate| PlanError::LicenceRequired {
        repository: repository.into(),
        gate,
    };

    // The catalog repository's listing answers a JSON 401 or 403.
    for status in [401, 403] {
        let mut site = Site::default();
        site.listing(
            CATALOG,
            None,
            vec![Answer::Json(status, r#"{"error":"license"}"#.into())],
        );
        let fixture = SiteFixture::start(site).await;
        assert_eq!(
            plan_once(&fixture, &pins).await.unwrap_err(),
            gate(CATALOG, LicenceGate::Status(status))
        );
        assert_eq!(fixture.requests().len(), 1);
    }

    // The catalog listing matches the pins but publishes no torrent.
    let mut site = Site::default();
    let json = ListingJson::new(CATALOG, vec![("a.bin", sha(&a))], None);
    site.listing(CATALOG, None, vec![json.answer()]);
    let fixture = SiteFixture::start(site).await;
    let error = plan_once(&fixture, &pins).await.unwrap_err();
    assert_eq!(error, gate(CATALOG, LicenceGate::NoTorrent));
    assert_eq!(
        error.to_string(),
        "Pirate Face lists org/model only after its licence is accepted"
    );
    assert_eq!(fixture.requests().len(), 1);

    // A candidate from the index that holds a missing file is gated, by
    // status or by publishing no torrent.
    for (answer, expected) in [
        (
            Answer::Json(403, r#"{"error":"license"}"#.into()),
            LicenceGate::Status(403),
        ),
        (
            ListingJson::new("org/gated", vec![("a.bin", sha(&a))], None).answer(),
            LicenceGate::NoTorrent,
        ),
    ] {
        let mut site = Site::default();
        site.listing("org/gated", None, vec![answer]);
        site.indexed(&sha(&a), "org/gated", "a.bin");
        let fixture = SiteFixture::start(site).await;
        assert_eq!(
            plan_once(&fixture, &pins).await.unwrap_err(),
            gate("org/gated", expected)
        );
        assert_eq!(fixture.torrent_requests(), 0);
    }

    // A gated candidate that is the first to offer a pin stops the plan,
    // although a later candidate lists the same content openly.
    let gated_first = || {
        let mut site = Site::default();
        site.listing(
            "org/gated",
            None,
            vec![Answer::Json(401, r#"{"error":"license"}"#.into())],
        );
        site.indexed(&sha(&a), "org/gated", "a.bin");
        site
    };
    let mut site = gated_first();
    list(&mut site, "org/open", &torrent);
    site.indexed(&sha(&a), "org/open", "a.bin");
    let fixture = SiteFixture::start(site).await;
    assert_eq!(
        plan_once(&fixture, &pins).await.unwrap_err(),
        gate("org/gated", LicenceGate::Status(401))
    );
    assert_eq!(
        fixture.listing_requests(),
        [(CATALOG.to_owned(), None), ("org/gated".to_owned(), None)],
        "no other route to the gated content is looked up"
    );
    assert_eq!(fixture.torrent_requests(), 0);

    // A gated candidate ranked after one that already offers its pins is
    // not needed and is skipped.
    let mut site = gated_first();
    let open_hash = list(&mut site, "org/a-open", &torrent);
    site.indexed(&sha(&a), "org/a-open", "a.bin");
    let fixture = SiteFixture::start(site).await;
    assert_eq!(
        repositories(&plan_once(&fixture, &pins).await.unwrap()),
        ["org/a-open"]
    );

    // If that open listing's torrent is withdrawn, the skipped gate holds
    // the missing pin and is reported.
    let mut site = gated_first();
    list(&mut site, "org/a-open", &torrent);
    site.torrent(&open_hash, vec![Answer::not_listed()]);
    site.indexed(&sha(&a), "org/a-open", "a.bin");
    let fixture = SiteFixture::start(site).await;
    assert_eq!(
        plan_once(&fixture, &pins).await.unwrap_err(),
        gate("org/gated", LicenceGate::Status(401))
    );

    // A candidate whose own torrent holds one pin, and whose gated quant
    // lists another pin no listing offers, stops the plan for that quant.
    let tokenizer = small(2);
    let both = [pin("a.bin", &a), pin("tokenizer.json", &tokenizer)];
    let mut site = Site::default();
    let infohash = site.serve(&torrent);
    let mut listing = ListingJson::new("org/q", vec![("a.bin", sha(&a))], Some(&infohash));
    listing.quant = Some("q-main");
    listing.quants = vec![("q-gated", "rev", vec![("tokenizer.json", sha(&tokenizer))])];
    site.listing("org/q", None, vec![listing.answer()]);
    site.listing(
        "org/q",
        Some("q-gated"),
        vec![Answer::Json(403, r#"{"error":"license"}"#.into())],
    );
    site.indexed(&sha(&a), "org/q", "a.bin");
    let fixture = SiteFixture::start(site).await;
    assert_eq!(
        plan_once(&fixture, &both).await.unwrap_err(),
        gate("org/q", LicenceGate::Status(403))
    );
    assert_eq!(fixture.torrent_requests(), 0);

    // The planned `.torrent` answers a JSON 403.
    let mut site = Site::default();
    let infohash = list(&mut site, CATALOG, &torrent);
    site.torrent(
        &infohash,
        vec![Answer::Json(403, r#"{"error":"license"}"#.into())],
    );
    let fixture = SiteFixture::start(site).await;
    assert_eq!(
        plan_once(&fixture, &pins).await.unwrap_err(),
        gate(CATALOG, LicenceGate::Status(403))
    );
}

#[tokio::test]
async fn a_withdrawn_torrent_is_skipped_for_another_candidate() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    for withdrawn in [Answer::not_listed(), Answer::Status(410)] {
        let status = if matches!(withdrawn, Answer::Status(410)) {
            410
        } else {
            404
        };
        for alternative in [false, true] {
            let mut site = Site::default();
            let infohash = list(
                &mut site,
                CATALOG,
                &TorrentBuilder::new(PIECE).file("a.bin", &a),
            );
            site.torrent(&infohash, vec![withdrawn.clone()]);
            if alternative {
                let mut other = TorrentBuilder::new(PIECE).file("a.bin", &a);
                other.name = "alternative".into();
                list(&mut site, "org/alt", &other);
                site.indexed(&sha(&a), "org/alt", "a.bin");
            }
            let fixture = SiteFixture::start(site).await;
            let result = plan_once(&fixture, &pins).await;
            assert_eq!(fixture.index_requests(), [vec![sha(&a)]]);
            if alternative {
                assert_eq!(repositories(&result.unwrap()), ["org/alt"]);
                assert_eq!(fixture.torrent_requests(), 2);
            } else {
                let (missing, _) = not_mirrored(result);
                assert_eq!(
                    missing[0].reason,
                    MissingReason::Unusable(format!("torrent withdrawn (HTTP {status})"))
                );
                assert_eq!(fixture.torrent_requests(), 1);
            }
        }
    }
}

#[tokio::test]
async fn site_outages_end_the_plan() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    let torrent = TorrentBuilder::new(PIECE).file("a.bin", &a);
    let unavailable = |outage| PlanError::Unavailable(outage);

    for (answer, outage) in [
        (Answer::Html(200), Outage::WebPage),
        (Answer::Html(401), Outage::WebPage),
        (Answer::Html(503), Outage::Status(503)),
        (Answer::Status(503), Outage::Status(503)),
        (Answer::Redirect("/elsewhere".into()), Outage::Status(302)),
        (Answer::Json(200, "{".into()), Outage::Unreadable),
        (
            Answer::Oversize("application/json", super::super::api::MAX_JSON_BYTES),
            Outage::Unreadable,
        ),
    ] {
        let mut site = Site::default();
        site.listing(CATALOG, None, vec![answer.clone()]);
        let fixture = SiteFixture::start(site).await;
        assert_eq!(
            plan_once(&fixture, &pins).await.unwrap_err(),
            unavailable(outage),
            "{answer:?}"
        );
        assert_eq!(fixture.torrent_requests(), 0);
    }

    for (answer, outage) in [
        (Answer::Html(200), Outage::WebPage),
        (Answer::Status(503), Outage::Status(503)),
    ] {
        let mut site = Site::default();
        let infohash = list(&mut site, CATALOG, &torrent);
        site.torrent(&infohash, vec![answer.clone()]);
        let fixture = SiteFixture::start(site).await;
        assert_eq!(
            plan_once(&fixture, &pins).await.unwrap_err(),
            unavailable(outage),
            "{answer:?}"
        );
    }

    let site = Site {
        index_answer: Some(Answer::Html(200)),
        ..Site::default()
    };
    let fixture = SiteFixture::start(site).await;
    let error = plan_once(&fixture, &pins).await.unwrap_err();
    assert_eq!(error, unavailable(Outage::WebPage));
    assert_eq!(
        error.to_string(),
        "Pirate Face is unavailable (returned a web page instead of its API)"
    );
}

#[tokio::test]
async fn an_unreadable_candidate_listing_is_skipped() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    let defective = [
        (
            Answer::Oversize("application/json", super::super::api::MAX_JSON_BYTES),
            "its listing is unreadable",
        ),
        (Answer::Json(200, "{".into()), "its listing is unreadable"),
        (Answer::Status(410), "its listing is unreadable"),
        (
            Answer::Json(410, r#"{"error":"gone"}"#.into()),
            "its listing answered HTTP 410",
        ),
    ];
    for (answer, reason) in defective {
        // Ranked first by name, then a good alternative.
        let mut site = Site::default();
        site.listing("org/broken", None, vec![answer.clone()]);
        site.indexed(&sha(&a), "org/broken", "a.bin");
        let mut good = TorrentBuilder::new(PIECE).file("a.bin", &a);
        good.name = "good".into();
        let good_hash = list(&mut site, "org/good", &good);
        site.indexed(&sha(&a), "org/good", "a.bin");
        let fixture = SiteFixture::start(site).await;
        let mut cache = LookupCache::default();
        let plan = plan_with(&fixture, &mut cache, &pins, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(repositories(&plan), ["org/good"], "{answer:?}");
        assert_eq!(plan.torrents[0].infohash, good_hash);
        let before = fixture.requests().len();
        plan_with(&fixture, &mut cache, &pins, &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(
            fixture.requests().len(),
            before,
            "{answer:?}: the defective listing is kept for the run"
        );

        // Alone, it leaves the pin unusable with the reason.
        let mut site = Site::default();
        site.listing("org/broken", None, vec![answer.clone()]);
        site.indexed(&sha(&a), "org/broken", "a.bin");
        let fixture = SiteFixture::start(site).await;
        let (missing, _) = not_mirrored(plan_once(&fixture, &pins).await);
        assert_eq!(
            missing[0].reason,
            MissingReason::Unusable(reason.into()),
            "{answer:?}"
        );
    }

    // A candidate's quant listing that is unreadable is skipped the same way.
    let tokenizer = small(2);
    let both = [pin("a.bin", &a), pin("tokenizer.json", &tokenizer)];
    let mut site = Site::default();
    let infohash = site.serve(&TorrentBuilder::new(PIECE).file("a.bin", &a));
    let mut listing = ListingJson::new("org/q", vec![("a.bin", sha(&a))], Some(&infohash));
    listing.quant = Some("q-main");
    listing.quants = vec![("q-broken", "rev", vec![("tokenizer.json", sha(&tokenizer))])];
    site.listing("org/q", None, vec![listing.answer()]);
    site.listing(
        "org/q",
        Some("q-broken"),
        vec![Answer::Json(200, "[]".into())],
    );
    site.indexed(&sha(&a), "org/q", "a.bin");
    let fixture = SiteFixture::start(site).await;
    let (missing, found_in) = not_mirrored(plan_once(&fixture, &both).await);
    assert_eq!(
        missing,
        [MissingFile {
            path: "tokenizer.json".into(),
            size: SMALL as u64,
            reason: MissingReason::Unusable("its listing is unreadable".into())
        }]
    );
    assert_eq!(found_in, ["org/q"]);

    // A web page, a 5xx, a 429 or a transport failure from a candidate's
    // listing is still the site's outage.
    for (answer, outage) in [
        (Answer::Html(200), Outage::WebPage),
        (Answer::Html(404), Outage::WebPage),
        (Answer::Status(503), Outage::Status(503)),
        (Answer::Status(429), Outage::Status(429)),
    ] {
        let mut site = Site::default();
        site.listing("org/broken", None, vec![answer.clone()]);
        site.indexed(&sha(&a), "org/broken", "a.bin");
        list(
            &mut site,
            "org/good",
            &TorrentBuilder::new(PIECE).file("a.bin", &a),
        );
        site.indexed(&sha(&a), "org/good", "a.bin");
        let fixture = SiteFixture::start(site).await;
        assert_eq!(
            plan_once(&fixture, &pins).await.unwrap_err(),
            PlanError::Unavailable(outage),
            "{answer:?}"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Defect {
    InfohashMismatch,
    ForeignTorrentPath,
    ListedInfohashDiffers,
    WrongLength,
    Unaligned,
    PathNotFound,
    TooLarge,
    Unparseable,
}

impl Defect {
    const ALL: [Self; 8] = [
        Self::InfohashMismatch,
        Self::ForeignTorrentPath,
        Self::ListedInfohashDiffers,
        Self::WrongLength,
        Self::Unaligned,
        Self::PathNotFound,
        Self::TooLarge,
        Self::Unparseable,
    ];

    fn reason(self) -> &'static str {
        match self {
            Self::InfohashMismatch => "torrent rejected: its infohash differs from its listing",
            Self::ForeignTorrentPath | Self::ListedInfohashDiffers => {
                "its listing names no valid torrent"
            }
            Self::WrongLength => {
                "torrent layout unsupported: torrent file length differs from the pinned size"
            }
            Self::Unaligned => {
                "torrent layout unsupported: torrent file does not end on a piece boundary"
            }
            Self::PathNotFound => {
                "torrent layout unsupported: the torrent has no file at the listed path"
            }
            Self::TooLarge => "torrent too large",
            Self::Unparseable => "torrent rejected: ",
        }
    }

    /// Whether the planner fetches the defective `.torrent` at all.
    fn fetched(self) -> bool {
        !matches!(self, Self::ForeignTorrentPath | Self::ListedInfohashDiffers)
    }

    /// The catalog repository lists the pin `a.bin` in a torrent with this defect.
    fn site(self, a: &[u8], b: &[u8]) -> Site {
        let mut site = Site::default();
        let good = TorrentBuilder::new(PIECE).file("a.bin", a).file("b.bin", b);
        let mut torrent = good.clone();
        let mut listed_path = "a.bin";
        let mut listed_infohash = None;
        let mut torrent_path = None;
        match self {
            Self::WrongLength => {
                torrent = TorrentBuilder::new(PIECE)
                    .file("a.bin", &a[..a.len() - 1])
                    .file("b.bin", b);
            }
            Self::Unaligned => torrent = good.clone().unaligned(),
            Self::PathNotFound => listed_path = "weights/a.bin",
            Self::ListedInfohashDiffers => {
                listed_infohash = Some("0".repeat(40));
                torrent_path = Some(format!("/api/torrents/{}.torrent", good.infohash()));
            }
            Self::ForeignTorrentPath => {
                torrent_path = Some(format!(
                    "https://evil.example/api/torrents/{}.torrent",
                    good.infohash()
                ));
            }
            _ => {}
        }
        let infohash = torrent.infohash();
        match self {
            Self::InfohashMismatch => {
                let other = TorrentBuilder::new(PIECE).file("a.bin", a);
                site.torrent(&infohash, vec![Answer::Bytes(200, other.build())]);
            }
            Self::TooLarge => site.torrent(
                &infohash,
                vec![Answer::Oversize(
                    "application/x-bittorrent",
                    MAX_TORRENT_BYTES,
                )],
            ),
            Self::Unparseable => {
                site.torrent(&infohash, vec![Answer::Bytes(200, b"d4:infoi1ee".to_vec())]);
            }
            _ => {
                site.serve(&torrent);
            }
        }
        let mut json = ListingJson::new(
            CATALOG,
            vec![(listed_path, sha(a)), ("b.bin", sha(b))],
            Some(listed_infohash.as_deref().unwrap_or(&infohash)),
        );
        json.torrent = torrent_path.as_deref();
        site.listing(CATALOG, None, vec![json.answer()]);
        site
    }
}

#[tokio::test]
async fn unusable_torrents_are_skipped_with_a_reason() {
    let (a, b) = (large(1), small(2));
    let pins = [pin("a.bin", &a)];
    for defect in Defect::ALL {
        // No other candidate: the pin is reported with the reason.
        let fixture = SiteFixture::start(defect.site(&a, &b)).await;
        let (missing, found_in) = not_mirrored(plan_once(&fixture, &pins).await);
        assert_eq!(missing.len(), 1, "{defect:?}");
        let MissingReason::Unusable(reason) = &missing[0].reason else {
            panic!("{defect:?}: {missing:?}")
        };
        assert!(reason.starts_with(defect.reason()), "{defect:?}: {reason}");
        assert!(found_in.is_empty(), "{defect:?}");
        assert_eq!(
            fixture.torrent_requests(),
            usize::from(defect.fetched()),
            "{defect:?}: the lookup cache fetches each torrent once"
        );
        assert_eq!(fixture.index_requests(), [vec![sha(&a)]], "{defect:?}");

        // Another repository's torrent replaces it.
        let mut site = defect.site(&a, &b);
        let mut other = TorrentBuilder::new(PIECE).file("a.bin", &a);
        other.name = "alternative".into();
        let other_hash = list(&mut site, "org/alt", &other);
        site.indexed(&sha(&a), "org/alt", "a.bin");
        let fixture = SiteFixture::start(site).await;
        let plan = plan_once(&fixture, &pins).await.unwrap();
        assert_eq!(repositories(&plan), ["org/alt"], "{defect:?}");
        assert_eq!(plan.torrents[0].infohash, other_hash);
    }
}

#[tokio::test]
async fn rejected_torrents_are_never_candidates() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    let mut site = Site::default();
    let rejected_hash = list(
        &mut site,
        CATALOG,
        &TorrentBuilder::new(PIECE).file("a.bin", &a),
    );
    let rejected = BTreeSet::from([rejected_hash.clone()]);
    let fixture = SiteFixture::start(site).await;
    let (missing, _) =
        not_mirrored(plan_with(&fixture, &mut LookupCache::default(), &pins, &rejected).await);
    assert_eq!(
        missing[0].reason,
        MissingReason::Unusable("its torrent delivered content that did not match before".into())
    );
    assert_eq!(fixture.torrent_requests(), 0);

    let mut site = Site::default();
    list(
        &mut site,
        CATALOG,
        &TorrentBuilder::new(PIECE).file("a.bin", &a),
    );
    let mut other = TorrentBuilder::new(PIECE).file("a.bin", &a);
    other.name = "alternative".into();
    let other_hash = list(&mut site, "org/alt", &other);
    site.indexed(&sha(&a), "org/alt", "a.bin");
    let fixture = SiteFixture::start(site).await;
    let plan = plan_with(&fixture, &mut LookupCache::default(), &pins, &rejected)
        .await
        .unwrap();
    assert_eq!(repositories(&plan), ["org/alt"]);
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|request| request.path().ends_with(".torrent"))
            .map(|request| request.path().to_owned())
            .collect::<Vec<_>>(),
        [format!("/api/torrents/{other_hash}.torrent")]
    );
}

#[tokio::test]
async fn a_replan_after_a_rejection_reuses_the_lookups() {
    let (a, b) = (large(1), large(2));
    let pins = [pin("a.bin", &a), pin("b.bin", &b)];
    let mut site = Site::default();
    let both = TorrentBuilder::new(PIECE)
        .file("a.bin", &a)
        .file("b.bin", &b);
    let both_hash = list(&mut site, "org/both", &both);
    list(
        &mut site,
        "org/a",
        &TorrentBuilder::new(PIECE).file("a.bin", &a),
    );
    list(
        &mut site,
        "org/b",
        &TorrentBuilder::new(PIECE).file("b.bin", &b),
    );
    for repository in ["org/both", "org/a"] {
        site.indexed(&sha(&a), repository, "a.bin");
    }
    for repository in ["org/both", "org/b"] {
        site.indexed(&sha(&b), repository, "b.bin");
    }
    let fixture = SiteFixture::start(site).await;
    let mut cache = LookupCache::default();

    let first = plan_with(&fixture, &mut cache, &pins, &BTreeSet::new())
        .await
        .unwrap();
    assert_eq!(repositories(&first), ["org/both"]);
    let before = fixture.requests().len();
    assert_eq!(fixture.index_requests().len(), 1);

    let rejected = BTreeSet::from([both_hash]);
    let second = plan_with(&fixture, &mut cache, &pins, &rejected)
        .await
        .unwrap();
    let mut chosen = repositories(&second);
    chosen.sort_unstable();
    assert_eq!(chosen, ["org/a", "org/b"]);
    let replan: Vec<String> = fixture.requests()[before..]
        .iter()
        .map(|request| request.path().to_owned())
        .collect();
    assert_eq!(replan.len(), 2, "{replan:?}");
    assert!(
        replan.iter().all(|path| path.ends_with(".torrent")),
        "only the new torrents are fetched: {replan:?}"
    );
}

#[tokio::test]
async fn trackers_are_filtered_and_the_infohash_kept() {
    let a = large(1);
    let pins = [pin("a.bin", &a)];
    let torrent = TorrentBuilder::new(PIECE).file("a.bin", &a).trackers(&[
        "http://127.0.0.1:8080/announce",
        "udp://10.0.0.1:6969/announce",
        "https://93.184.216.34/announce",
        "udp://tracker.elsewhere.example:6969/announce",
        "http://tracker.pirateface.co:6969/announce",
        "udp://TRACKER.pirateface.co:6969/announce",
        "https://localhost/announce",
    ]);
    let cases = [
        (None, vec![PIRATE_FACE_UDP]),
        (
            Some(Answer::Bytes(
                200,
                b"udp://tracker.pirateface.co:6969/announce\nhttps://tracker.extra.example/announce\nhttp://plain.example/announce\nudp://127.0.0.1:1/announce\n"
                    .to_vec(),
            )),
            vec![PIRATE_FACE_UDP, "https://tracker.extra.example/announce"],
        ),
        (Some(Answer::Status(503)), vec![PIRATE_FACE_UDP]),
        (Some(Answer::Html(200)), vec![PIRATE_FACE_UDP]),
    ];
    for (answer, expected) in cases {
        let mut site = Site {
            trackers: answer.clone(),
            ..Site::default()
        };
        let infohash = list(&mut site, CATALOG, &torrent);
        let fixture = SiteFixture::start(site).await;
        let plan = plan_once(&fixture, &pins).await.unwrap();
        let rebuilt = Torrent::parse(&plan.torrents[0].metainfo).unwrap();
        assert_eq!(rebuilt.infohash(), infohash, "{answer:?}");
        assert_eq!(rebuilt.trackers(), expected, "{answer:?}");
        assert_eq!(
            plan.torrents[0].torrent.trackers().len(),
            7,
            "the checked torrent keeps its original list"
        );
    }
}
