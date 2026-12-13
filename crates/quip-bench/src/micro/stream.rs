//! `stream`: a model response from the wire to its events.

use super::{Case, Context, Scale, Throughput, timed, timed_async};
use crate::{
    Error,
    fake_backend::{BackendConfig, Chunking, FakeBackend, Rate, Response},
    synth::{SplitMix64, corpus, token_pieces},
};
use quip_models::{
    CompletionRequest, EndpointConfig, OpenAiProvider, RequestMessage, StreamLimits,
};
use quip_test_support::sse;
use serde_json::{Value, json};
use std::{hint::black_box, rc::Rc, time::Duration};

/// Transport chunk sizes the decoder is fed in.
const CHUNKS: [usize; 4] = [1, 64, 1024, 16 * 1024];
/// Bytes of each tool argument fragment, about sixteen tokens.
const ARGUMENT_FRAGMENT: usize = 64;

/// A stream of `bytes` of text or reasoning, one delta per nominal token.
fn prose_stream(bytes: usize, delta: fn(&str) -> String) -> Vec<u8> {
    let text = corpus::prose(&mut SplitMix64::new(0x57_2e_a3), bytes);
    let mut events: Vec<String> = token_pieces(&text)
        .iter()
        .map(|piece| delta(piece))
        .collect();
    events.extend([
        sse::finish("stop"),
        sse::usage(bytes as u64 / 4, bytes as u64 / 4),
        sse::done(),
    ]);
    events.concat().into_bytes()
}

/// A stream of one tool call whose arguments, `bytes` of JSON, arrive in
/// fragments.
fn tool_stream(bytes: usize) -> Vec<u8> {
    // Escapes make the serialized arguments longer than the text, and the
    // assembler refuses arguments over its limit, so the text shrinks until
    // they fit.
    let mut text = corpus::prose(&mut SplitMix64::new(0x70_01), bytes);
    let arguments = loop {
        let arguments = json!({"path": "src/lib.rs", "text": text}).to_string();
        if arguments.len() <= bytes {
            break arguments;
        }
        let mut end = text.len().saturating_sub(arguments.len() - bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    };
    let mut events = Vec::new();
    for (index, fragment) in fragments(&arguments, ARGUMENT_FRAGMENT).enumerate() {
        let entry = if index == 0 {
            json!({"index": 0, "id": "call_write", "type": "function",
                   "function": {"name": "write", "arguments": fragment}})
        } else {
            json!({"index": 0, "function": {"arguments": fragment}})
        };
        events.push(sse::delta(json!({"tool_calls": [entry]}), Value::Null));
    }
    events.extend([sse::finish("tool_calls"), sse::done()]);
    events.concat().into_bytes()
}

/// `text` in pieces of about `size` bytes, never inside a character.
fn fragments(text: &str, size: usize) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = size.min(rest.len());
        while !rest.is_char_boundary(end) {
            end += 1;
        }
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let scale = context.scale();
    let prose = scale.pick(4 * 1024, 64 * 1024);
    let arguments = scale.pick(16 * 1024, 1024 * 1024 - 1024);
    let streams = [
        ("text", prose_stream(prose, sse::text)),
        ("reasoning", prose_stream(prose, sse::thinking)),
        ("tool_args_1mib", tool_stream(arguments)),
    ];
    let mut cases = Vec::new();
    for (name, bytes) in &streams {
        // Decoding must succeed before it is timed.
        quip_models::bench::assemble(
            &quip_models::bench::decode_sse([bytes])
                .map_err(|error| Error::Fixture(format!("{name}: {error}")))?,
        )
        .map_err(|error| Error::Fixture(format!("{name}: {error}")))?;
        let bytes = Rc::new(bytes.clone());
        for size in CHUNKS {
            let bytes = bytes.clone();
            cases.push(Case::new(
                format!("sse_decode/{name}/{size}"),
                Some(Throughput::Bytes(bytes.len() as u64)),
                move |iterations| {
                    timed(iterations, || {
                        black_box(
                            quip_models::bench::decode_sse(bytes.chunks(size)).expect("decode_sse"),
                        );
                    })
                },
            ));
        }
    }
    let events = quip_models::bench::decode_sse([&streams[2].1]).expect("decoded above");
    cases.push(Case::new(
        "assemble/tool_fragments",
        Some(Throughput::Elements(events.len() as u64)),
        move |iterations| {
            timed(iterations, || {
                black_box(quip_models::bench::assemble(&events).expect("assemble"));
            })
        },
    ));
    cases.push(provider_e2e(scale)?);
    Ok(cases)
}

/// A response from the fake backend at its maximum rate through the
/// provider's own stream, event by event.
fn provider_e2e(scale: Scale) -> Result<Case, Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let backend = runtime.block_on(FakeBackend::start(BackendConfig {
        ttft: Duration::ZERO,
        rate: Rate::Max,
        chunking: Chunking::Events,
        ..BackendConfig::default()
    }));
    let endpoint = EndpointConfig::new(&backend.endpoint())
        .map_err(|error| Error::Fixture(format!("fake backend endpoint: {error}")))?;
    let provider = OpenAiProvider::new(
        endpoint,
        super::projection::profile(),
        StreamLimits::default(),
    )
    .map_err(|error| Error::Fixture(format!("provider: {error}")))?;
    let text = corpus::prose(&mut SplitMix64::new(0xe2e), scale.pick(256, 8 * 1024));
    let response = Response::text(&text).with_usage(1_000, text.len() as u64 / 4);
    let deltas = response.deltas() as u64;
    let request = CompletionRequest {
        messages: vec![
            RequestMessage::system("Answer."),
            RequestMessage::user("Go on."),
        ],
        ..Default::default()
    };
    Ok(Case::new(
        "provider_e2e",
        Some(Throughput::Elements(deltas)),
        move |iterations| {
            timed_async(&runtime, iterations, async || {
                backend.push(response.clone());
                let mut stream = provider.stream(request.clone()).await.expect("stream");
                while let Some(event) = stream.next_event().await.expect("next_event") {
                    black_box(event);
                }
                black_box(stream.into_result().expect("a complete response"));
            })
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_decode_to_the_sizes_they_promise() {
        let text = quip_models::bench::assemble(
            &quip_models::bench::decode_sse([prose_stream(4096, sse::text)]).unwrap(),
        )
        .unwrap();
        assert_eq!(text.response.text.len(), 4096);
        let tool = quip_models::bench::assemble(
            &quip_models::bench::decode_sse([tool_stream(1024 * 1024 - 1024)]).unwrap(),
        )
        .unwrap();
        let arguments = tool.response.tool_calls[0].arguments.to_string();
        assert!(
            (1_000_000..=1024 * 1024 - 1024).contains(&arguments.len()),
            "{}",
            arguments.len()
        );
    }
}
