//! The crates.io sparse index entry for `quip-cli`, and the choice of the
//! release to offer from it.

use crate::cargo_install::PACKAGE;
use reqwest::{StatusCode, header};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, cmp::Ordering, path::PathBuf, time::Duration};

/// The sparse index places a name of four or more characters at
/// `<first two>/<next two>/<name>`.
pub(super) const URL: &str = "https://index.crates.io/qu/ip/quip-cli";
/// Each index line carries the release's full dependency list, so this
/// leaves room for thousands of releases.
const BODY_LIMIT: usize = 16 << 20;
const ETAG_LIMIT: usize = 256;

/// A published, non-yanked release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Release {
    pub(super) version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rust_version: Option<String>,
}

#[derive(Deserialize)]
struct Line {
    name: String,
    vers: String,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    rust_version: Option<String>,
}

/// The non-yanked releases in an index body. Lines for another package, with
/// a version that is not SemVer, or that are not JSON are skipped, so a body
/// with no usable line is an error. A body whose every release is yanked
/// lists none.
pub(super) fn parse(body: &[u8]) -> Result<Vec<Release>, &'static str> {
    let mut usable = false;
    let mut releases = Vec::new();
    for line in body.split(|byte| *byte == b'\n') {
        let Ok(line) = serde_json::from_slice::<Line>(line) else {
            continue;
        };
        if line.name != PACKAGE || Version::parse(&line.vers).is_err() {
            continue;
        }
        usable = true;
        if !line.yanked {
            releases.push(Release {
                version: line.vers,
                rust_version: line.rust_version,
            });
        }
    }
    if usable {
        Ok(releases)
    } else {
        Err("the index entry lists no quip-cli release")
    }
}

/// The highest release newer than `current` by SemVer precedence. A stable
/// `current` ignores pre-releases. A release whose `rust_version` is newer
/// than a known `rustc` is ignored; Cargo checks it again at install time.
pub(super) fn select(
    releases: &[Release],
    current: &Version,
    rustc: Option<&str>,
) -> Option<Version> {
    let rustc = rustc.and_then(rust_triple);
    releases
        .iter()
        .filter_map(|release| {
            let version = Version::parse(&release.version).ok()?;
            if version.cmp_precedence(current) != Ordering::Greater
                || (current.pre.is_empty() && !version.pre.is_empty())
            {
                return None;
            }
            let required = release.rust_version.as_deref().and_then(rust_triple);
            if let (Some(rustc), Some(required)) = (rustc, required)
                && required > rustc
            {
                return None;
            }
            Some(version)
        })
        .max_by(|left, right| left.cmp_precedence(right))
}

/// `1.89`, `1.89.0` or `1.94.0-nightly` as a comparable triple; a missing
/// patch is 0 and a channel suffix is dropped.
fn rust_triple(version: &str) -> Option<(u64, u64, u64)> {
    let base = version.split_once('-').map_or(version, |(base, _)| base);
    let mut parts = base.split('.').map(str::parse::<u64>);
    let major = parts.next()?.ok()?;
    let minor = parts.next()?.ok()?;
    let patch = parts.next().transpose().ok()?.unwrap_or(0);
    parts.next().is_none().then_some((major, minor, patch))
}

/// `rustc 1.92.0 (ded5c06cf 2025-12-08)` as `1.92.0`; beta and nightly
/// compilers count as their base version.
pub(super) fn parse_rustc(output: &str) -> Option<String> {
    let version = output.trim().strip_prefix("rustc ")?.split(' ').next()?;
    let (major, minor, patch) = rust_triple(version)?;
    Some(format!("{major}.{minor}.{patch}"))
}

/// The compiler `cargo install` would use from `directory`, which has no
/// `rust-toolchain.toml` of its own. If one above it names a toolchain that
/// is not installed, rustup reports an error instead of downloading it.
pub(super) async fn probe_rustc(directory: PathBuf) -> Option<String> {
    let mut command = tokio::process::Command::new("rustc");
    command
        .current_dir(directory)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .arg("--version");
    let output =
        crate::source_update::run(command, "rustc --version", Some(Duration::from_secs(5)))
            .await
            .ok()?;
    parse_rustc(std::str::from_utf8(&output).ok()?)
}

/// What the index answered.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    Releases {
        releases: Vec<Release>,
        etag: Option<String>,
    },
    NotModified,
    /// Not published, or removed: 404, 410 or 451, as Cargo treats them.
    Missing,
}

/// Where and how to ask. Tests point it at a fake server on loopback,
/// without the environment's proxy.
#[derive(Clone, Debug)]
pub(super) struct Endpoint {
    pub(super) url: Cow<'static, str>,
    pub(super) environment_proxy: bool,
    pub(super) timeout: Duration,
}

pub(super) const CRATES_IO: Endpoint = Endpoint {
    url: Cow::Borrowed(URL),
    environment_proxy: true,
    timeout: Duration::from_secs(5),
};

/// One GET of the index entry. It sends only a `User-Agent` naming Quip and
/// its version, and `If-None-Match` when a previous answer had an `ETag`.
/// Errors are short, fixed descriptions.
pub(super) async fn fetch(endpoint: &Endpoint, etag: Option<&str>) -> Result<Answer, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("quip/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(endpoint.timeout.min(Duration::from_secs(3)))
        .timeout(endpoint.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .referer(false);
    if !endpoint.environment_proxy {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|_| "could not start an HTTP client")?;
    let mut get = client.get(endpoint.url.as_ref());
    if let Some(etag) = etag {
        get = get.header(header::IF_NONE_MATCH, etag);
    }
    let mut response = get.send().await.map_err(describe)?;
    let status = response.status();
    match status {
        StatusCode::OK => {}
        StatusCode::NOT_MODIFIED if etag.is_some() => return Ok(Answer::NotModified),
        StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
            return Ok(Answer::Missing);
        }
        status => return Err(format!("the index answered HTTP {}", status.as_u16())),
    }
    let etag = response
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.len() <= ETAG_LIMIT)
        .map(str::to_owned);
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if body.len() + chunk.len() > BODY_LIMIT {
            return Err("the index entry is too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    let releases = parse(&body)?;
    Ok(Answer::Releases { releases, etag })
}

fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "the index request timed out"
    } else if error.is_connect() {
        "could not connect to the index"
    } else {
        "the index request failed"
    }
    .into()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    pub(in crate::release_update) fn line(
        name: &str,
        version: &str,
        yanked: bool,
        rust: Option<&str>,
    ) -> String {
        let mut value = serde_json::json!({
            "name": name, "vers": version, "deps": [{"name": "tokio", "req": "^1"}],
            "cksum": "00", "features": {}, "yanked": yanked, "v": 2,
        });
        if let Some(rust) = rust {
            value["rust_version"] = rust.into();
        }
        value.to_string()
    }

    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            rust_version: None,
        }
    }

    fn versions(releases: &[Release]) -> Vec<&str> {
        releases.iter().map(|r| r.version.as_str()).collect()
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn keeps_unyanked_quip_releases_and_skips_unusable_lines() {
        let body = [
            line(PACKAGE, "0.1.0", false, Some("1.89")),
            "{not json".into(),
            line("quip", "9.0.0", false, None),
            line(PACKAGE, "not-semver", false, None),
            line(PACKAGE, "0.1.1", true, None),
            String::new(),
            line(PACKAGE, "0.1.2", false, None),
        ]
        .join("\n");
        let releases = parse(body.as_bytes()).unwrap();
        assert_eq!(versions(&releases), ["0.1.0", "0.1.2"]);
        assert_eq!(releases[0].rust_version.as_deref(), Some("1.89"));
        let yanked = [
            line(PACKAGE, "0.1.0", true, None),
            line(PACKAGE, "0.1.1", true, None),
        ];
        assert_eq!(parse(yanked.join("\n").as_bytes()).unwrap(), []);
        for unusable in ["", "\n\n", "{not json", &line("quip", "1.0.0", false, None)] {
            assert!(parse(unusable.as_bytes()).is_err(), "{unusable:?}");
        }
    }

    #[test]
    fn offers_the_highest_newer_release_by_precedence() {
        let releases: Vec<_> = ["0.9.0", "0.10.0", "0.2.0", "0.10.0+build.5", "0.1.0"]
            .map(release)
            .into();
        let offer = select(&releases, &v("0.2.0"), None).unwrap();
        assert_eq!(offer.cmp_precedence(&v("0.10.0")), Ordering::Equal);
        assert_eq!(select(&releases, &v("0.10.0"), None), None);
        assert_eq!(select(&releases, &v("0.10.0+local"), None), None);
        assert_eq!(select(&releases, &v("1.0.0"), None), None);
        assert_eq!(select(&[], &v("0.1.0"), None), None);
        let mut garbage = releases.clone();
        garbage.push(release("latest"));
        assert!(select(&garbage, &v("0.2.0"), None).is_some());
    }

    #[test]
    fn offers_pre_releases_only_to_a_pre_release() {
        let releases: Vec<_> = ["1.4.0", "1.5.0-beta.1", "1.5.0-beta.2"]
            .map(release)
            .into();
        assert_eq!(select(&releases, &v("1.4.0"), None), None);
        assert_eq!(
            select(&releases, &v("1.5.0-beta.1"), None),
            Some(v("1.5.0-beta.2"))
        );
        assert_eq!(
            select(&releases, &v("1.3.0-alpha.1"), None),
            Some(v("1.5.0-beta.2"))
        );
        let mut released = releases.clone();
        released.push(release("1.5.0"));
        assert_eq!(
            select(&released, &v("1.5.0-beta.2"), None),
            Some(v("1.5.0"))
        );
        assert_eq!(select(&released, &v("1.4.0"), None), Some(v("1.5.0")));
    }

    #[test]
    fn ignores_releases_that_need_a_newer_rustc() {
        let releases = vec![
            release("1.4.1"),
            Release {
                version: "1.5.0".into(),
                rust_version: Some("1.89".into()),
            },
            Release {
                version: "1.6.0".into(),
                rust_version: Some("1.90.2".into()),
            },
        ];
        let current = v("1.4.0");
        assert_eq!(
            select(&releases, &current, Some("1.88.0")),
            Some(v("1.4.1"))
        );
        assert_eq!(
            select(&releases, &current, Some("1.89.0")),
            Some(v("1.5.0"))
        );
        assert_eq!(
            select(&releases, &current, Some("1.90.1")),
            Some(v("1.5.0"))
        );
        assert_eq!(
            select(&releases, &current, Some("1.90.2")),
            Some(v("1.6.0"))
        );
        assert_eq!(
            select(&releases, &current, Some("1.90.0-nightly")),
            Some(v("1.5.0"))
        );
        assert_eq!(select(&releases, &current, None), Some(v("1.6.0")));
        assert_eq!(
            select(&releases, &current, Some("unknown")),
            Some(v("1.6.0"))
        );
    }

    #[test]
    fn reads_the_compiler_version_from_each_channel() {
        for (output, expected) in [
            ("rustc 1.92.0 (ded5c06cf 2025-12-08)\n", Some("1.92.0")),
            ("rustc 1.93.0-beta.3 (1a2b3c4d5 2026-01-02)", Some("1.93.0")),
            (
                "rustc 1.94.0-nightly (abcdef012 2026-01-10)",
                Some("1.94.0"),
            ),
            ("rustc 1.100.0", Some("1.100.0")),
            ("cargo 1.92.0", None),
            ("rustc", None),
            ("rustc 1.x.0", None),
            ("rustc 1.2.3.4", None),
            ("", None),
        ] {
            assert_eq!(parse_rustc(output).as_deref(), expected, "{output:?}");
        }
    }

    /// A loopback server that answers each connection with the next canned
    /// response and reports the request head it read.
    pub(in crate::release_update) fn serve(
        responses: Vec<Vec<u8>>,
    ) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/qu/ip/quip-cli", listener.local_addr().unwrap());
        let (heads, received) = mpsc::channel();
        thread::spawn(move || {
            for response in responses {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let _ = heads.send(head.to_ascii_lowercase());
                let mut stream = reader.into_inner();
                if response.is_empty() {
                    // Stall: hold the connection without answering.
                    let _ = stream.read(&mut [0; 1]);
                    continue;
                }
                let _ = stream.write_all(&response);
            }
        });
        (url, received)
    }

    pub(in crate::release_update) fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    pub(in crate::release_update) fn local(url: &str) -> Endpoint {
        Endpoint {
            url: url.to_owned().into(),
            environment_proxy: false,
            timeout: Duration::from_millis(500),
        }
    }

    #[tokio::test]
    async fn fetches_with_an_etag_and_maps_each_status() {
        let body = [
            line(PACKAGE, "0.1.0", false, None),
            line(PACKAGE, "0.2.0", false, None),
        ]
        .join("\n");
        let (url, heads) = serve(vec![
            response("200 OK", "etag: \"abc\"\r\n", body.as_bytes()),
            response("304 Not Modified", "", b""),
            response("404 Not Found", "", b"not found"),
            response("410 Gone", "", b""),
            response("451 Unavailable For Legal Reasons", "", b""),
            response("500 Internal Server Error", "", b""),
            response(
                "302 Found",
                "location: http://127.0.0.1:9/elsewhere\r\n",
                b"",
            ),
            response("200 OK", "", b"<html>"),
        ]);
        let answer = fetch(&local(&url), None).await.unwrap();
        assert_eq!(
            answer,
            Answer::Releases {
                releases: vec![release("0.1.0"), release("0.2.0")],
                etag: Some("\"abc\"".into()),
            }
        );
        let head = heads.recv().unwrap();
        assert!(
            head.starts_with("get /qu/ip/quip-cli http/1.1\r\n"),
            "{head}"
        );
        assert!(
            head.contains(&format!(
                "user-agent: quip/{}\r\n",
                env!("CARGO_PKG_VERSION")
            )),
            "{head}"
        );
        assert!(!head.contains("if-none-match"), "{head}");
        assert!(
            !head.contains("cookie") && !head.contains("referer"),
            "{head}"
        );

        let answer = fetch(&local(&url), Some("\"abc\"")).await.unwrap();
        assert_eq!(answer, Answer::NotModified);
        assert!(heads.recv().unwrap().contains("if-none-match: \"abc\"\r\n"));
        for _ in 0..3 {
            assert_eq!(fetch(&local(&url), None).await.unwrap(), Answer::Missing);
        }
        assert_eq!(
            fetch(&local(&url), None).await.unwrap_err(),
            "the index answered HTTP 500"
        );
        assert_eq!(
            fetch(&local(&url), None).await.unwrap_err(),
            "the index answered HTTP 302"
        );
        assert_eq!(
            fetch(&local(&url), None).await.unwrap_err(),
            "the index entry lists no quip-cli release"
        );
    }

    #[tokio::test]
    async fn a_stalled_oversized_or_refused_request_is_an_error() {
        let mut oversized = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
        oversized.resize(oversized.len() + BODY_LIMIT + 1, b'\n');
        let (url, _heads) = serve(vec![Vec::new(), oversized]);
        let started = std::time::Instant::now();
        assert_eq!(
            fetch(&local(&url), None).await.unwrap_err(),
            "the index request timed out"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut long = local(&url);
        long.timeout = Duration::from_secs(20);
        assert_eq!(
            fetch(&long, None).await.unwrap_err(),
            "the index entry is too large"
        );
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/qu/ip/quip-cli", closed.local_addr().unwrap());
        drop(closed);
        assert_eq!(
            fetch(&local(&url), None).await.unwrap_err(),
            "could not connect to the index"
        );
    }
}
