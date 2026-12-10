//! A fake OpenAI-compatible model endpoint.

use crate::{
    bounded::DEFAULT,
    http::{Exchange, FakeHttp, Reply, url_address},
};
use serde_json::{Value, json};
use std::{io, time::Duration};

/// The chat-completions path.
pub const COMPLETIONS_PATH: &str = "/v1/chat/completions";
/// The token-count path, with oMLX's response shape.
pub const TOKENIZE_PATH: &str = "/v1/tokenize";

/// A [`FakeHttp`] that answers `POST /v1/chat/completions` with scripted
/// replies in order, and optionally `POST /v1/tokenize`.
pub struct FakeProvider {
    http: FakeHttp,
}

impl FakeProvider {
    /// Answers completion requests with `replies`, in order.
    pub async fn start(replies: Vec<Reply>) -> Self {
        Self {
            http: FakeHttp::start(script(replies, Vec::new())).await,
        }
    }

    /// Also answers token-count requests with `counts`, in order. The two
    /// routes are independent, so counts and completions may interleave.
    pub async fn with_tokenizer(replies: Vec<Reply>, counts: Vec<Reply>) -> Self {
        Self {
            http: FakeHttp::start(script(replies, counts)).await,
        }
    }

    /// Starts on the address of `endpoint`, for example one from
    /// [`crate::http::refused_endpoint`] that earlier requests found closed.
    pub async fn start_on(endpoint: &str, replies: Vec<Reply>) -> io::Result<Self> {
        Ok(Self {
            http: FakeHttp::start_on(url_address(endpoint), script(replies, Vec::new())).await?,
        })
    }

    /// The completions URL.
    pub fn endpoint(&self) -> String {
        self.http.url(COMPLETIONS_PATH)
    }

    /// The token-count URL.
    pub fn tokenizer_endpoint(&self) -> String {
        self.http.url(TOKENIZE_PATH)
    }

    /// The underlying server, for raw requests and other routes' waits.
    pub fn http(&self) -> &FakeHttp {
        &self.http
    }

    /// The JSON bodies of the completion requests so far: the model context
    /// each request carried.
    pub fn request_bodies(&self) -> Vec<Value> {
        completions(&self.http.requests())
    }

    /// How many completion requests so far contain `needle`, either as
    /// written or as it appears inside a JSON string.
    pub fn count_containing(&self, needle: &str) -> usize {
        let escaped = serde_json::to_string(needle).expect("JSON string");
        let escaped = &escaped.as_bytes()[1..escaped.len() - 1];
        self.http
            .requests()
            .iter()
            .filter(|request| request.path() == COMPLETIONS_PATH)
            .filter(|request| {
                contains(&request.body, needle.as_bytes()) || contains(&request.body, escaped)
            })
            .count()
    }

    /// Waits up to [`DEFAULT`] for the `n`th completion request (counting
    /// from one) and returns its body. The reply may not have been sent yet.
    pub async fn wait_for_request(&self, n: usize) -> Value {
        self.wait_for_request_within(n, DEFAULT).await
    }

    /// [`Self::wait_for_request`] with another bound.
    pub async fn wait_for_request_within(&self, n: usize, timeout: Duration) -> Value {
        assert!(n > 0, "requests are counted from one");
        let requests = self
            .http
            .wait_for(&format!("model request {n}"), timeout, |requests| {
                completions(requests).len() >= n
            })
            .await;
        completions(&requests).swap_remove(n - 1)
    }

    /// Waits until every scripted reply was requested and sent, stops the
    /// server and returns the completion bodies. Panics on an unexpected,
    /// oversized or missing request, as [`FakeHttp::finish`] does.
    pub async fn finish(self) -> Vec<Value> {
        completions(&self.http.finish().await)
    }
}

/// An oMLX `/tokenize` response counting `count` tokens.
pub fn token_count(count: u64) -> Reply {
    let tokens = vec![1; usize::try_from(count).expect("token count fits in memory")];
    Reply::json(200, json!({"count": count, "tokens": tokens}))
}

fn script(replies: Vec<Reply>, counts: Vec<Reply>) -> Vec<Exchange> {
    replies
        .into_iter()
        .map(|reply| Exchange::post(COMPLETIONS_PATH, reply))
        .chain(
            counts
                .into_iter()
                .map(|reply| Exchange::post(TOKENIZE_PATH, reply)),
        )
        .collect()
}

fn completions(requests: &[crate::http::CapturedRequest]) -> Vec<Value> {
    requests
        .iter()
        .filter(|request| request.path() == COMPLETIONS_PATH)
        .map(crate::http::CapturedRequest::json)
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}
