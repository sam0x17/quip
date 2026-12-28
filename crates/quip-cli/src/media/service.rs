//! Operator-selected loopback services. Never follow a URL in a model or service response.
use super::Result;
use reqwest::{Client, Response};
use serde_json::Value;
use std::time::Duration;

const OFFLINE: &str = "Check that the local media service is running on the configured port.";
const REJECTED: &str =
    "The media service rejected the request. Check the service and installed model files.";

pub(super) struct Service {
    client: Client,
    pub(super) port: u16,
}

impl Service {
    pub(super) fn new(port: u16) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "Cannot configure a local media connection.")?;
        Ok(Self { client, port })
    }

    fn url(&self, path: &str) -> String {
        debug_assert!(path.starts_with('/'));
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        let response = self
            .client
            .get(self.url(path))
            .send()
            .await
            .map_err(|_| OFFLINE)?;
        Self::json(response).await
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let request = self
            .client
            .post(self.url(path))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        // A lost or unreadable reply can follow a successful submission.
        let response = request.send().await.map_err(|error| {
            if error.is_connect() {
                OFFLINE
            } else {
                super::UNCONFIRMED
            }
        })?;
        if response.status().is_client_error() {
            return Err(REJECTED);
        }
        Self::json(response).await.map_err(|_| super::UNCONFIRMED)
    }

    pub(super) async fn download(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max: usize,
    ) -> Result<Vec<u8>> {
        let response = self
            .client
            .get(self.url(path))
            .query(query)
            .send()
            .await
            .map_err(|_| OFFLINE)?;
        Self::read(response, max).await
    }

    async fn json(response: Response) -> Result<Value> {
        let bytes = Self::read(response, 2 * 1024 * 1024).await?;
        serde_json::from_slice(&bytes).map_err(|_| "The media service returned invalid JSON.")
    }

    async fn read(mut response: Response, max: usize) -> Result<Vec<u8>> {
        if !response.status().is_success() {
            return Err(REJECTED);
        }
        const TOO_LARGE: &str = "The media service response exceeds the size limit.";
        if response
            .content_length()
            .is_some_and(|length| length > max as u64)
        {
            return Err(TOO_LARGE);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Media download interrupted.")?
        {
            if chunk.len() > max - bytes.len() {
                return Err(TOO_LARGE);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}
