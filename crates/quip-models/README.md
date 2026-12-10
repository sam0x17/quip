# quip-models

Bounded model streaming, over OpenAI-compatible Chat Completions and the Anthropic Messages API, for the [Quip workspace](https://github.com/sam0x17/quip). Publication is disabled.

`OpenAiProvider` accepts a full chat-completions URL, an explicit capability profile, and transport limits. `ProviderProfile::qwen_omlx` preserves the existing Qwen settings: `off`, `low`, `high`, or `xhigh` reasoning, `max_tokens`, streaming usage, tools, and images. Reasoning defaults to high. Generic profiles opt in to optional capabilities; neither profile sends a developer role or `store` field.

```rust,no_run
use quip_models::{
    CompletionRequest, EndpointConfig, OpenAiProvider, ProviderProfile,
    RequestMessage, StreamLimits,
};

async fn example() -> quip_models::Result<()> {
    let provider = OpenAiProvider::new(
        EndpointConfig::new("http://127.0.0.1:8000/v1/chat/completions")?,
        ProviderProfile::qwen_omlx("local-qwen4"),
        StreamLimits::default(),
    )?;
    let request = CompletionRequest {
        messages: vec![RequestMessage::user("Explain this project.")],
        ..Default::default()
    };
    let mut stream = provider.stream(request).await?;
    while let Some(event) = stream.next_event().await? {
        // Display or journal text, thinking, tool fragments, usage, and finish.
        let _ = event;
    }
    let completed = stream.into_result()?;
    // Dispatch only the validated completed.tool_calls.
    let _ = completed;
    Ok(())
}
```

An assistant message in history is a list of `AssistantPart`s in the order the model produced them: thinking (with its `ReasoningSeal`, if any), text, and tool calls. Chat Completions sends them as before, with the text parts concatenated into `content` and the thinking parts joined by newlines into `reasoning_content`; `RequestMessage::chat_assistant` returns that form. A sealed thinking part belongs to the hosted provider that issued it, so Chat Completions leaves it out, and a model without reasoning replay accepts history whose only reasoning is sealed. `ModelEvent::Boundary` marks the start of a content block and `ModelEvent::Seal` seals the thinking block that started last; only a provider whose wire format has separate blocks sends them, and such a provider also returns its blocks in order in `AssistantResponse::parts`. Chat Completions streams never send either event and leave `parts` empty.

`ModelProvider` is the request-side provider the agent and runtime hold: generation, token counting, summary reasoning, and the per-request output limit go through it. `ModelProvider::OpenAiChat` wraps an `OpenAiProvider` and sends the same bytes; `ModelProvider::Anthropic` wraps an `AnthropicProvider`. `CompletionStream` holds either kind of stream behind the same methods. `request_output_tokens(output_reserve, input_tokens)` returns the `max_tokens` to send: a local model is asked for the full reserve, as before, and Claude for its output limit capped so the input, the output and a 1,024-token margin fit the API window. `summary_reasoning` turns Qwen reasoning off for summaries, and `without_cache_store` keeps a private request out of oMLX's durable cache store; a private Claude request is identical to any other, since the API's prompt cache lives only minutes.

`wire::anthropic::AnthropicProvider` streams Claude over the Anthropic Messages API with an API key or bearer token resolved by `quip-external-config`. Every request goes through `external::http::HttpClient::send`, which refuses a subscription-shaped token before sending a byte, takes proxies (http or https only, as Claude Code requires), extra CA roots and a client certificate only from the resolved transport variables, marks credential headers sensitive, never lets a custom header replace a protocol header the request sets, never follows a redirect, and reads error bodies up to 64 KiB. The request builder follows the thinking table (adaptive thinking with an effort, or a token budget for Haiku 4.5), sends each beta only with the field that needs it, puts up to three prompt-cache breakpoints with the configured TTL, and replays a thinking block's signature only to the endpoint and model family that issued it. `sse::EventMapper` maps one parsed Messages event at a time onto `ModelEvent`s, so the Claude-session transport can reuse it; a refused response carries no executable tool call. `error::ApiError` classifies error bodies and SSE `error` events: overloaded, rate limits with `retry-after`, spend, usage and billing quotas (`QuotaExhausted`, never retried, with `resets_at` when known), authentication naming the credential's source, context overflow and invalid requests. Provider messages, codes and refusal categories are scrubbed with the endpoint's secrets before they are cut. A 400 about thinking or signatures on a request that replayed signatures is retried once without them inside the same call, and a custom base URL that answers 404 is retried once with `?beta=true`; both outcomes are reported or remembered per endpoint. `count_tokens` asks `/v1/messages/count_tokens` within five seconds and `discover` lists `/v1/models` within ten, cached ten minutes; a gateway without them falls back to the model table, and a capability a listing leaves out keeps the table's value. `vision::ImageTokenProfile::{AnthropicHighRes, AnthropicStandard}` count a Claude image as `ceil(w/28) * ceil(h/28)` after the tier's resize fit.

Partial text, thinking, usage, and raw tool fragments remain available through `partial()` after an error. A finish event alone does not authorize tool execution: `result()` appears only after terminal stream validation and complete object-shaped JSON arguments. Length truncation, missing completion markers, malformed frames, and capacity errors remain distinct. `require_done = false` explicitly permits endpoints that end cleanly after a finish reason without sending `[DONE]`.

Each `ModelError` says where it can be retried. `transient` is set at the site that observed the failure: `Connect` for a refused or dropped connection before any response, `Timeout` for response headers or stream inactivity past the read timeout and for a 408, `StreamReset` for a transport failure after response bytes, `StreamTruncated` for a stream that ends without its completion marker or mid-event, `ServerError` for a 500, 502, 503, 504, 520, 524, 525 or 529 and for a status-less error body with server-error or transient wording, `EngineBusy` for a model that is still loading (oMLX's 409 "is already being loaded", llama.cpp's 503 `unavailable_error`), `RateLimited` for a 429, and `ProviderFinishError` for `finish_reason: "error"` or `"network_error"`. Authentication, invalid requests (including oMLX's other 409s), quota and billing wording, memory and context capacity, protocol and limit violations, cancellation, and length truncation are never transient. A llama.cpp 500 needs transient wording, because llama.cpp reports any handler exception as a 500. Other load wording, such as llama.cpp's "error loading model: ...", is not `EngineBusy`. A body `code` from 400 to 599, llama.cpp's integer or a gateway's string, stands in for a missing status, and `exceed_context_size_error` is a context overflow. Other 4xx statuses decide even when the body has transient wording. Pi's wording is matched with `-`, `_` and whitespace ignored, and a status-less body that names 429, 500, 502, 503, 504, 520, 524 or 525, or a socket error code such as `ECONNRESET` or `EPIPE`, as a whole token is transient. Matching uses Pi 1.8's retry wording on the whole diagnostic body (at most 64 KiB), which is matched but never shown; the error's message stays the redacted 4 KiB prefix. `retry_after_ms` holds a delta-seconds `Retry-After`, capped at ten minutes; HTTP dates are ignored. The crate only classifies: it never repeats a request itself.

Dropping a request future or stream cancels its network work; `cancel()` records a typed cancellation and keeps partial output. No background request task survives its owner. Redirects and ambient proxies are disabled by default. Proxy use is explicit. Authentication, query credentials, and URLs are omitted or redacted from diagnostics. The configurable read timeout measures inactivity, so continued streaming does not hit a total-duration limit.

Callers supply image bytes or validated inline data URLs. The provider performs no file reads or remote image fetching. Tool-result images follow their complete tool-reply group, with a source call ID labeling each image group. Request bytes, image bytes/count, SSE lines/events, total stream bytes/events, output text/thinking, and tool calls/arguments have separate bounds.

The catalog pins both Mac Qwen variants and preserves the configured 1,048,576-token context and 32,768-token output limits. Hardware admission remains a separate responsibility. Linux GGUF entries are candidates with no qualified context or selected quantization. This crate does not install or manage inference engines.

Exact text/tool counting is optional. Configure the matching backend explicitly with `EndpointConfig::with_tokenizer_endpoint("http://127.0.0.1:8000/v1/tokenize")`, then call `provider.count_tokens(&request).await`. No tokenizer route is inferred for generic endpoints. Counting reuses the inference message/tool preparation and translates Qwen reasoning into the tokenizer's template kwargs. The result includes input tokens, the backend's configured context limit, and its accuracy. Backend limits still require hardware admission checks.

The pinned oMLX route uses Qwen4's native segmented tokenization; rendering a string and encoding it again can produce different IDs. Its public tokenizer route rejects images, so `count_tokens` never sends image bytes. It counts the request without its image parts and adds the profile's estimate for each image, reporting `BackendTextAndToolsWithEstimatedImages` instead of `BackendTextAndTools`. `vision::read_image_dimensions` reads the size from a PNG, JPEG, GIF, or WebP header, and `ProviderProfile::image_tokens` converts it into the Qwen4 vision tokens that backend produces, or into its largest image when the size is unknown. Counting can load and lease model weights; the runtime must hold inference admission for it. Response bytes are bounded and returned token IDs are validated without retaining their array. No independent live-backend qualification is implied by this API.

Use `download::Downloader` with an `ArtifactManifest` to fetch pinned files into an existing owner-only generation directory. Each file needs its relative path, exact byte count, and SHA256. The downloader verifies existing files for reuse, resumes interrupted transfers with a matching strong ETag, and renames new files into place after verifying them. The caller can activate the generation after the manifest succeeds.

The progress callback receives aggregate staged and verified bytes, network bytes, transfer rate, and estimated remaining transfer time. It runs on the caller and leaves terminal rendering to the CLI. Cancelling a transfer keeps eligible partial files for the next attempt.

Tests use local fake HTTP/SSE servers and require no model download or GPU. Run `cargo test -p quip-models`. The Anthropic request goldens in `tests/fixtures/external/anthropic/` are rewritten with `QUIP_UPDATE_GOLDENS=1`.
