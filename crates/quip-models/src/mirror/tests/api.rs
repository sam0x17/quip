use super::super::api::{
    IndexedFile, ListingAnswer, MAX_JSON_BYTES, Outage, PirateFace, TorrentAnswer,
};
use super::super::torrent::MAX_TORRENT_BYTES;
use super::{Answer, ListingJson, Site, SiteFixture};
use crate::{
    download::TransportFailure,
    test_http::{Action, Server},
};

const REPOSITORY: &str = "org/model";
const HASH: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const MIXED: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const INFOHASH: &str = "848c7bcebda7c8cc9a9b201532bf4ab14aa5637f";

async fn listing_with(answers: Vec<Answer>) -> (SiteFixture, Result<ListingAnswer, Outage>) {
    let mut site = Site::default();
    site.listing(REPOSITORY, None, answers);
    let fixture = SiteFixture::start(site).await;
    let answer = fixture.api.listing(REPOSITORY, None).await;
    (fixture, answer)
}

#[tokio::test]
async fn a_listing_reads_optional_torrent_fields_and_quants() {
    let mut json = ListingJson::new(REPOSITORY, vec![("a.bin", HASH.into())], Some(INFOHASH));
    json.seeders = 3;
    json.quant = Some("q1");
    json.quants = vec![("q2", "rev2", vec![("b.bin", MIXED.to_uppercase())])];
    let (_, answer) = listing_with(vec![json.answer()]).await;
    let ListingAnswer::Found(listing) = answer.unwrap() else {
        panic!("listing")
    };
    assert_eq!(listing.repository, REPOSITORY);
    assert_eq!(
        listing.torrent.as_deref(),
        Some(format!("/api/torrents/{INFOHASH}.torrent").as_str())
    );
    assert_eq!(listing.infohash.as_deref(), Some(INFOHASH));
    assert_eq!(listing.seeders, 3);
    assert_eq!(listing.quant.as_deref(), Some("q1"));
    assert_eq!(listing.quants[0].quant, "q2");
    assert_eq!(listing.quants[0].revision.as_deref(), Some("rev2"));
    assert_eq!(
        listing.quants[0].files[0].sha256, MIXED,
        "hashes are lowercased"
    );
    assert_eq!(
        listing.magnet.as_deref(),
        Some(format!("magnet:?xt=urn:btih:{INFOHASH}").as_str())
    );

    // A licence-gated listing can answer 200 with files and nothing to download.
    let json = ListingJson::new(
        REPOSITORY,
        vec![("a.bin", HASH.into()), ("bad", "zz".into())],
        None,
    );
    let (_, answer) = listing_with(vec![json.answer()]).await;
    let ListingAnswer::Found(listing) = answer.unwrap() else {
        panic!("listing")
    };
    assert_eq!(listing.torrent, None);
    assert_eq!(listing.infohash, None);
    assert_eq!(
        listing.files.len(),
        1,
        "a file without a valid SHA-256 is ignored"
    );
}

#[tokio::test]
async fn listing_answers_follow_the_classification_table() {
    let cases: Vec<(Vec<Answer>, Result<ListingAnswer, Outage>)> = vec![
        (vec![Answer::not_listed()], Ok(ListingAnswer::NotListed)),
        (
            vec![Answer::Json(401, r#"{"error":"license"}"#.into())],
            Ok(ListingAnswer::LicenceRequired { status: 401 }),
        ),
        (
            vec![Answer::Json(403, r#"{"error":"license"}"#.into())],
            Ok(ListingAnswer::LicenceRequired { status: 403 }),
        ),
        (vec![Answer::Html(200)], Err(Outage::WebPage)),
        (vec![Answer::Html(401)], Err(Outage::WebPage)),
        (vec![Answer::Html(403)], Err(Outage::WebPage)),
        (vec![Answer::Html(404)], Err(Outage::WebPage)),
        (vec![Answer::Html(503)], Err(Outage::Status(503))),
        (vec![Answer::Status(500)], Err(Outage::Status(500))),
        (vec![Answer::Status(408)], Err(Outage::Status(408))),
        (vec![Answer::Status(429)], Err(Outage::Status(429))),
        (
            vec![Answer::Redirect("http://127.0.0.1:9/elsewhere".into())],
            Err(Outage::Status(302)),
        ),
        (
            vec![Answer::Json(200, "{not json".into())],
            Err(Outage::Unreadable),
        ),
        (
            vec![Answer::Json(200, "[]".into())],
            Err(Outage::Unreadable),
        ),
        (
            vec![Answer::Json(200, r#"{"files":[]}"#.into())],
            Err(Outage::Unreadable),
        ),
        (
            vec![Answer::Oversize("application/json", MAX_JSON_BYTES)],
            Err(Outage::Unreadable),
        ),
        (vec![Answer::Status(404)], Err(Outage::Unreadable)),
        (
            vec![Answer::Json(400, "{}".into())],
            Err(Outage::Status(400)),
        ),
    ];
    for (answers, expected) in cases {
        let description = format!("{answers:?}");
        let (fixture, answer) = listing_with(answers).await;
        assert_eq!(answer, expected, "{description}");
        let retried = matches!(expected, Err(Outage::Status(status)) if status >= 500 || status == 408 || status == 429 || (300..400).contains(&status));
        assert_eq!(
            fixture.listing_requests().len(),
            if retried { 2 } else { 1 },
            "{description}"
        );
    }
}

#[tokio::test]
async fn a_retryable_answer_is_tried_once_more() {
    let json = ListingJson::new(REPOSITORY, vec![("a.bin", HASH.into())], Some(INFOHASH));
    let (fixture, answer) = listing_with(vec![Answer::Status(503), json.answer()]).await;
    assert!(matches!(answer, Ok(ListingAnswer::Found(_))));
    assert_eq!(fixture.listing_requests().len(), 2);
}

#[tokio::test]
async fn a_redirect_is_never_followed() {
    let target = Server::start(|_| Action::json(200, "{}")).await;
    let (_, answer) = listing_with(vec![Answer::Redirect(target.url("/api/torrents"))]).await;
    assert_eq!(answer, Err(Outage::Status(302)));
    assert!(target.requests().is_empty());
}

#[tokio::test]
async fn an_unreachable_site_is_an_outage() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", closed.local_addr().unwrap());
    drop(closed);
    let api = PirateFace::for_tests(&base);
    assert_eq!(
        api.listing(REPOSITORY, None).await,
        Err(Outage::Transport(TransportFailure::Connect))
    );
    assert_eq!(
        Outage::Transport(TransportFailure::Dns).to_string(),
        "DNS lookup failed"
    );
    assert_eq!(Outage::Status(503).to_string(), "HTTP 503");
    assert_eq!(
        Outage::WebPage.to_string(),
        "returned a web page instead of its API"
    );
    assert_eq!(
        Outage::Unreadable.to_string(),
        "returned an unreadable answer"
    );
}

#[tokio::test]
async fn by_sha256_returns_the_indexed_files_per_hash() {
    let mut site = Site::default();
    site.indexed(HASH, "org/one", "weights/a.bin");
    site.indexed(HASH, "org/two", "a.bin");
    let fixture = SiteFixture::start(site).await;
    let other = "2".repeat(64);
    let found = fixture.api.by_sha256(&[HASH, &other]).await.unwrap();
    assert_eq!(
        found[HASH],
        [
            IndexedFile {
                repository: "org/one".into(),
                path: "weights/a.bin".into()
            },
            IndexedFile {
                repository: "org/two".into(),
                path: "a.bin".into()
            }
        ]
    );
    assert!(!found.contains_key(&other));
    let request = &fixture.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(fixture.index_requests(), [vec![HASH.to_owned(), other]]);

    for (answer, expected) in [
        (Answer::Html(200), Err(Outage::WebPage)),
        (Answer::Json(200, "[]".into()), Err(Outage::Unreadable)),
        (Answer::Json(200, r#"{"x":"y"}"#.into()), Ok(0)),
        (Answer::not_listed(), Ok(0)),
        (Answer::Status(503), Err(Outage::Status(503))),
    ] {
        let site = Site {
            index_answer: Some(answer.clone()),
            ..Site::default()
        };
        let fixture = SiteFixture::start(site).await;
        let result = fixture
            .api
            .by_sha256(&[HASH])
            .await
            .map(|found| found.len());
        assert_eq!(result, expected, "{answer:?}");
    }
}

async fn torrent_with(answers: Vec<Answer>) -> (SiteFixture, Result<TorrentAnswer, Outage>) {
    let mut site = Site::default();
    site.torrent(INFOHASH, answers);
    let fixture = SiteFixture::start(site).await;
    let answer = fixture.api.torrent(INFOHASH).await;
    (fixture, answer)
}

#[tokio::test]
async fn torrent_answers_follow_the_status_table() {
    let cases = vec![
        (
            vec![Answer::Bytes(200, b"d4:infode".to_vec())],
            Ok(TorrentAnswer::Metainfo(b"d4:infode".to_vec())),
        ),
        (
            vec![Answer::Json(403, r#"{"error":"license"}"#.into())],
            Ok(TorrentAnswer::LicenceRequired { status: 403 }),
        ),
        (
            vec![Answer::Json(401, r#"{"error":"license"}"#.into())],
            Ok(TorrentAnswer::LicenceRequired { status: 401 }),
        ),
        (
            vec![Answer::Status(403)],
            Ok(TorrentAnswer::Withdrawn { status: 403 }),
        ),
        (
            vec![Answer::not_listed()],
            Ok(TorrentAnswer::Withdrawn { status: 404 }),
        ),
        (
            vec![Answer::Status(410)],
            Ok(TorrentAnswer::Withdrawn { status: 410 }),
        ),
        (
            vec![Answer::Oversize(
                "application/x-bittorrent",
                MAX_TORRENT_BYTES,
            )],
            Ok(TorrentAnswer::TooLarge),
        ),
        (vec![Answer::Html(200)], Err(Outage::WebPage)),
        (vec![Answer::Html(403)], Err(Outage::WebPage)),
        (vec![Answer::Status(503)], Err(Outage::Status(503))),
        (vec![Answer::Status(429)], Err(Outage::Status(429))),
    ];
    for (answers, expected) in cases {
        let description = format!("{answers:?}");
        let (fixture, answer) = torrent_with(answers).await;
        assert_eq!(answer, expected, "{description}");
        assert_eq!(
            fixture.requests()[0].path(),
            format!("/api/torrents/{INFOHASH}.torrent")
        );
    }
}

#[tokio::test]
async fn trackers_are_read_as_whitespace_separated_urls() {
    let fixture = SiteFixture::start(Site::default()).await;
    assert_eq!(
        fixture.api.trackers().await.unwrap(),
        [
            "udp://tracker.pirateface.co:6969/announce",
            "http://tracker.pirateface.co:6969/announce"
        ]
    );
    for answer in [
        Answer::Html(200),
        Answer::Status(404),
        Answer::Oversize("text/plain", 64 * 1024),
    ] {
        let site = Site {
            trackers: Some(answer.clone()),
            ..Site::default()
        };
        let fixture = SiteFixture::start(site).await;
        assert!(fixture.api.trackers().await.is_err(), "{answer:?}");
    }
}

#[tokio::test]
async fn requests_carry_no_user_identifiers() {
    let mut site = Site::default();
    site.listing(
        REPOSITORY,
        None,
        vec![ListingJson::new(REPOSITORY, vec![("a.bin", HASH.into())], Some(INFOHASH)).answer()],
    );
    let fixture = SiteFixture::start(site).await;
    fixture.api.listing(REPOSITORY, Some("q-1")).await.unwrap();
    fixture.api.listing(REPOSITORY, None).await.unwrap();
    fixture.api.by_sha256(&[HASH]).await.unwrap();
    fixture.api.torrent(INFOHASH).await.unwrap();
    fixture.api.trackers().await.unwrap();
    let requests = fixture.requests();
    assert_eq!(requests.len(), 5);
    for request in &requests {
        assert_eq!(
            request.header("user-agent"),
            Some(concat!("quip/", env!("CARGO_PKG_VERSION")))
        );
        for header in ["cookie", "authorization", "accept-language", "referer"] {
            assert_eq!(request.header(header), None, "{header} in {request:?}");
        }
    }
    assert_eq!(requests[0].query("repo").as_deref(), Some(REPOSITORY));
    assert_eq!(requests[0].query("quant").as_deref(), Some("q-1"));
    assert_eq!(
        requests[0].target,
        "/api/torrents?repo=org%2Fmodel&quant=q-1"
    );
}

#[test]
fn production_clients_only_talk_to_pirateface_co() {
    let api = PirateFace::new().unwrap();
    assert!(format!("{api:?}").contains("https://pirateface.co/"));
}

/// Four listing GETs for the catalog repositories, and nothing else: no
/// `.torrent`, no swarm, no weights. Run by hand with `--ignored`.
#[tokio::test]
#[ignore = "sends four requests to pirateface.co"]
async fn live_pirate_face_catalog_listings() {
    use crate::catalog::{MODEL_CATALOG, linux_download_manifest, mac_download_manifest};

    const LISTED: [&str; 2] = [
        "mlx-community/Qwen4-35B-A3B-oQ8e-mtp",
        "bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF",
    ];
    let api = PirateFace::new().unwrap();
    let mut listed = Vec::new();
    for entry in MODEL_CATALOG {
        for (repository, manifest) in [
            (
                entry.mac_artifact.repository,
                mac_download_manifest(&entry).unwrap(),
            ),
            (
                entry.linux_candidate.model_artifact.repository,
                linux_download_manifest(&entry).unwrap(),
            ),
        ] {
            let answer = api.listing(repository, None).await.unwrap();
            let ListingAnswer::Found(listing) = answer else {
                println!("{repository}: {answer:?}");
                continue;
            };
            let hashes: std::collections::BTreeSet<&str> = listing
                .files
                .iter()
                .chain(listing.quants.iter().flat_map(|quant| &quant.files))
                .map(|file| file.sha256.as_str())
                .collect();
            let covered = manifest
                .artifacts()
                .iter()
                .filter(|artifact| hashes.contains(artifact.sha256()))
                .count();
            println!(
                "{repository}: listed at {:?}, {covered} of {} pins by SHA-256, seeders {}, infohash {:?}",
                listing.revision,
                manifest.artifacts().len(),
                listing.seeders,
                listing.infohash
            );
            if LISTED.contains(&repository) {
                assert_eq!(covered, manifest.artifacts().len(), "{repository}");
                let magnet = listing.magnet.as_deref().unwrap_or_default();
                // Hybrid torrents: a v1 and a v2 infohash.
                assert!(magnet.contains("xt=urn:btih:"), "{repository}: {magnet}");
                assert!(magnet.contains("xt=urn:btmh:"), "{repository}: {magnet}");
            }
            listed.push(repository);
        }
    }
    for repository in LISTED {
        assert!(
            listed.contains(&repository),
            "{repository} is no longer listed"
        );
    }
}

/// Trimmed copies of two real listings (three files each).
#[tokio::test]
async fn captured_listing_shapes_parse() {
    for (body, repository, infohash, quant) in [
        (
            include_str!("../../../tests/fixtures/pirate-face/listing-mlx-community.json"),
            "mlx-community/Qwen4-35B-A3B-oQ8e-mtp",
            "848c7bcebda7c8cc9a9b201532bf4ab14aa5637f",
            "9784f851be4fbf5206c7eff2ff709925",
        ),
        (
            include_str!("../../../tests/fixtures/pirate-face/listing-bartowski.json"),
            "bartowski/OpenUncensored_Qwen4-35B-A3B-Uncensored-GGUF",
            "73a2088e39f24e082203038d24e1b63d8ad24886",
            "22593ed58fde1e34e612413651fce333",
        ),
    ] {
        let mut site = Site::default();
        site.listing(repository, None, vec![Answer::Json(200, body.into())]);
        let fixture = SiteFixture::start(site).await;
        let ListingAnswer::Found(listing) = fixture.api.listing(repository, None).await.unwrap()
        else {
            panic!("{repository}")
        };
        assert_eq!(listing.repository, repository);
        assert_eq!(listing.revision.as_ref().map(String::len), Some(40));
        assert_eq!(listing.infohash.as_deref(), Some(infohash));
        assert_eq!(
            listing.torrent,
            Some(format!("/api/torrents/{infohash}.torrent"))
        );
        assert_eq!(listing.quant.as_deref(), Some(quant));
        assert_eq!(listing.files.len(), 3);
        assert_eq!(listing.quants.len(), 1);
        assert_eq!(listing.quants[0].files, listing.files);
        assert_eq!(listing.on_hugging_face, Some(true));
        let magnet = listing.magnet.unwrap();
        assert!(magnet.contains(&format!("xt=urn:btih:{infohash}")));
        assert!(magnet.contains("xt=urn:btmh:1220"));
    }
}
