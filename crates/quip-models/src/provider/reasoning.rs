//! Give a looping Qwen generation a chance to finish its own reply.
//! The pinned llama.cpp router addresses a completion by model and SSE
//! id. Closing its thinking block does not cancel or replay the request.

use super::{OpenAiProvider, ProxyPolicy, repetition::Repetition};
use crate::{CompletionRequest, PartialResponse, ProviderProtocol, catalog::ReasoningLevel};
use quip_types::ReasoningSettings;
use serde_json::Value;
use std::{net::IpAddr, pin::Pin, time::Duration};

type SendControl = Pin<Box<dyn Future<Output = ()> + Send>>;

pub(super) struct Control {
    model: String,
    id: Option<String>,
    detector: Repetition,
    request: Option<reqwest::RequestBuilder>,
    pending: Option<SendControl>,
}

impl Control {
    pub(super) fn new(
        provider: &OpenAiProvider,
        request: &CompletionRequest,
        settings: ReasoningSettings,
    ) -> Option<Self> {
        let config = &provider.config;
        let mut url = config.endpoint.clone();
        if !settings.loop_guard
            || !provider.profile.qwen_reasoning
            || provider.profile.protocol != ProviderProtocol::LlamaCpp
            || request.reasoning.unwrap_or_default() == ReasoningLevel::Off
            || request.ignore_eos
            || !matches!(config.proxy, ProxyPolicy::Disabled)
            || url.scheme() != "http"
            || url.path() != "/v1/chat/completions"
            || url.query().is_some()
            || !url.host_str()?.parse::<IpAddr>().ok()?.is_loopback()
        {
            return None;
        }
        let key = config.api_key.as_deref().filter(|key| !key.is_empty())?;
        url.set_path("/v1/chat/completions/control");
        url.set_query(Some("autoload=false"));
        let request = provider
            .client
            .post(url)
            .bearer_auth(key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(Duration::from_secs(2));
        Some(Self {
            model: provider.profile.model.clone(),
            id: None,
            detector: Repetition::new(settings.loop_window_bytes as usize),
            request: Some(request),
            pending: None,
        })
    }

    // A missing or inconsistent server ID disables only the optional
    // intervention. Never substitute a slot, chat ID, or tool call ID.
    pub(super) fn observe_id(&mut self, chunk: &Value) -> bool {
        let Some(id) = chunk.get("id").and_then(Value::as_str) else {
            return false;
        };
        if let Some(known) = &self.id {
            return known == id;
        }
        if !id.strip_prefix("chatcmpl-").is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) {
            return false;
        }
        self.id = Some(id.to_owned());
        true
    }

    pub(super) fn observe(&mut self, partial: &PartialResponse) -> bool {
        if !partial.text.is_empty()
            || !partial.tool_calls.is_empty()
            || partial.finish_reason.is_some()
        {
            return false;
        }
        if self.pending.is_none()
            && self.detector.detected(&partial.thinking)
            && let (Some(request), Some(id)) = (self.request.take(), &self.id)
        {
            let body = serde_json::json!({
                "model": self.model,
                "id": id,
                "action": "reasoning_end",
            });
            self.pending = Some(Box::pin(async move {
                // Even an acknowledgement doesn't settle the slot. Only the
                // original SSE stream can supply the answer and tool calls.
                let _ = request.body(body.to_string()).send().await;
            }));
        }
        true
    }

    pub(super) fn pending(&mut self) -> Option<&mut SendControl> {
        self.pending.as_mut()
    }
}
