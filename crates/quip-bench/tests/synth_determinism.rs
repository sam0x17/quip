//! The generator's output is fixed by profile and seed, sized as the profile
//! says, and valid for the journal and the request builder.

use quip_agent::{
    bridge::{RequestOptions, stored_image_dimensions},
    compaction::CompactionPolicy,
};
use quip_bench::synth::{
    self, CwdRef, DEFAULT_SEED, Event, MAX_WINDOW_IMAGES, MODEL_CONTEXT_TOKENS, MemorySink,
    Profile, SseScriptSink, TAIL_NODES, max_window_image_bytes, tail_marker,
};
use quip_models::vision::ImageDimensions;
use quip_store::{BlobStore, validate_record_size};
use quip_types::{
    ContentBlock, ConversationNode, Message, NodePayload, Role, SessionId, TimestampMs,
    image_media_type,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Changes to the generator or to payload serialization change these on
/// purpose; bump `SYNTH_VERSION` with them.
const TINY_DIGEST: &str = "59d0f5c55b3a1ae0970d2092c62566d1f4278f276f3ae7ee793fc0447f13c53d";
const TAIL_DIGEST: &str = "9dc2e241554d755f8d5ea25fc4edc893fdcd45c3e678cf173a5a05eb9b11ece2";

fn memory(profile: Profile) -> (synth::Summary, MemorySink) {
    let mut sink = MemorySink::new();
    let summary = synth::generate(profile, DEFAULT_SEED, &mut sink).expect("generate");
    (summary, sink)
}

#[test]
fn digests_are_pinned_and_repeatable() {
    let tiny = synth::summarize(Profile::Tiny, DEFAULT_SEED).unwrap();
    let tail = synth::summarize(Profile::Tail, DEFAULT_SEED).unwrap();
    assert_eq!(tiny.digest, TINY_DIGEST);
    assert_eq!(tail.digest, TAIL_DIGEST);
    assert_eq!(synth::summarize(Profile::Tiny, DEFAULT_SEED).unwrap(), tiny);
    // The tail does not depend on the seed, but the session around it does.
    let other = synth::summarize(Profile::Tail, 2).unwrap();
    assert_ne!(other.digest, tail.digest);
    // Its timestamps are the tail's and the session's, so they do not.
    assert_eq!(other.times, tail.times);
    assert_eq!(tail.times.len(), 64);
    assert_ne!(
        synth::summarize(Profile::Tiny, 2).unwrap().digest,
        tiny.digest
    );
}

#[test]
fn every_sink_sees_the_same_stream() {
    let (summary, sink) = memory(Profile::Tiny);
    assert_eq!(sink.sessions.len(), summary.stats.sessions);
    assert_eq!(sink.nodes.len(), summary.stats.nodes);
    let path = sink.path(summary.target.session_id);
    assert_eq!(path.len(), summary.target.nodes);
    assert_eq!(path.last().unwrap().id, summary.target.head);
    assert!(matches!(path[0].payload, NodePayload::SystemPatch(_)));
    assert!(path[0].parent.is_none());
    for pair in path.windows(2) {
        assert_eq!(pair[1].parent, Some(pair[0].id));
        assert!(pair[1].created_at > pair[0].created_at);
        assert!(
            pair[1].id.0 > pair[0].id.0,
            "UUIDv7 order follows the clock"
        );
    }
}

/// The tail as it appears after `profile`'s prefix: IDs, payloads and times,
/// with the first node's parent left out.
fn tail_of(profile: Profile) -> Vec<String> {
    let (summary, sink) = memory(profile);
    let path = sink.path(summary.target.session_id);
    path[path.len() - TAIL_NODES..]
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let parent = if index == 0 { None } else { node.parent };
            serde_json::to_string(&(node.id, parent, &node.payload, node.created_at)).unwrap()
        })
        .collect()
}

#[test]
fn every_history_profile_ends_with_the_same_tail() {
    let tail = tail_of(Profile::Tail);
    assert_eq!(tail.len(), TAIL_NODES);
    assert!(tail.last().unwrap().contains(&tail_marker()));
    assert_eq!(tail_of(Profile::Small), tail);
    assert_eq!(tail_of(Profile::Medium), tail);
    assert_eq!(tail_of(Profile::Active(64_000)), tail);
    // The tail profile is the system patch and the tail.
    assert_eq!(memory(Profile::Tail).0.target.nodes, TAIL_NODES + 1);
}

#[test]
fn totals_land_on_the_profile_size() {
    for profile in [
        Profile::Tiny,
        Profile::Small,
        Profile::Medium,
        Profile::Long,
        Profile::LongActive,
        Profile::Active(Profile::MIN_ACTIVE),
        Profile::Active(400_000),
    ] {
        let summary = synth::summarize(profile, DEFAULT_SEED).unwrap();
        let want = profile.target_tokens().unwrap();
        let got = summary.target.nominal_tokens;
        assert!(
            got.abs_diff(want) * 200 <= want,
            "{profile}: {got} nominal tokens for {want}"
        );
    }
    let tail = synth::summarize(Profile::Tail, DEFAULT_SEED).unwrap();
    assert!((24_000..27_000).contains(&tail.target.nominal_tokens));
    let tiny = synth::summarize(Profile::Tiny, DEFAULT_SEED).unwrap();
    assert!(
        (100..=140).contains(&tiny.target.nodes),
        "{}",
        tiny.target.nodes
    );
}

#[test]
fn the_xl_profile_reaches_ten_million_tokens_with_two_children() {
    let (summary, sink) = memory(Profile::Xl);
    let want = 10_000_000;
    assert!(summary.target.nominal_tokens.abs_diff(want) * 200 <= want);
    assert!(summary.target.active_tokens <= 250_000);
    let children: Vec<_> = sink
        .sessions
        .iter()
        .filter(|session| session.parent_id == Some(summary.target.session_id))
        .collect();
    assert_eq!(children.len(), 2);
    assert_eq!(sink.mail.len(), 4);
    for child in children {
        let question = sink
            .mail
            .iter()
            .find(|mail| mail.mail.to == child.id)
            .expect("the parent asks");
        let answer = sink
            .mail
            .iter()
            .find(|mail| mail.mail.from == child.id)
            .expect("the child answers");
        assert_eq!(question.mail.from, summary.target.session_id);
        assert_eq!(answer.mail.reply_to, Some(question.mail.id));
        assert!(answer.at > question.at);
    }
    let compactions = sink
        .path(summary.target.session_id)
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count();
    assert!(compactions >= 40, "{compactions} checkpoints");
}

/// One compaction on a target's path, measured the way projection reads it.
#[derive(Debug)]
struct Checkpoint {
    /// Path index of the first kept node.
    first_kept: usize,
    /// Context tokens of the window just before the compaction.
    window: u64,
    /// Context tokens of the nodes it keeps.
    kept: u64,
}

/// The target's checkpoints and the context tokens of its final window.
fn checkpoints(profile: Profile, seed: u64) -> (synth::Summary, Vec<Checkpoint>, u64) {
    let mut sink = MemorySink::new();
    let summary = synth::generate(profile, seed, &mut sink).unwrap();
    let path = sink.path(summary.target.session_id);
    let position: HashMap<_, _> = path
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();
    let tokens = |nodes: &[&ConversationNode]| -> u64 {
        nodes
            .iter()
            .map(|node| synth::context_tokens(&node.payload))
            .sum()
    };
    let system = tokens(&path[..1]);
    let mut window = 0;
    let mut found = Vec::new();
    for (index, node) in path.iter().enumerate() {
        if let NodePayload::Compaction { first_kept, .. } = &node.payload {
            let first_kept = position[&first_kept.expect("a checkpoint keeps recent turns")];
            let kept = tokens(&path[first_kept..index]);
            found.push(Checkpoint {
                first_kept,
                window,
                kept,
            });
            window = system + synth::context_tokens(&node.payload) + kept;
        } else {
            window += synth::context_tokens(&node.payload);
        }
    }
    (summary, found, window)
}

/// Each checkpoint fires as the window nears its threshold and summarizes
/// most of it, keeping recent groups near Quip's 16,384-token default.
fn assert_checkpoints(name: &str, found: &[Checkpoint], threshold: u64) {
    for checkpoint in found {
        assert!(
            (threshold * 7 / 8..threshold).contains(&checkpoint.window),
            "{name}: {checkpoint:?}"
        );
        assert!(checkpoint.first_kept > 1, "{name}: {checkpoint:?}");
        assert!(checkpoint.kept <= 2 * 16_384, "{name}: {checkpoint:?}");
        assert!(
            checkpoint.kept * 4 < checkpoint.window,
            "{name}: {checkpoint:?}"
        );
    }
}

#[test]
fn checkpointed_profiles_keep_the_active_window_bounded() {
    let policy = CompactionPolicy::for_capacity(1_048_576, 32_768).unwrap();
    let margin = policy.trigger_tokens() * 98 / 100;
    for seed in 1..=4 {
        let (long, found, window) = checkpoints(Profile::Long, seed);
        assert_eq!(long.target.active_tokens, window, "long s{seed}");
        assert!(window <= 250_000, "long s{seed}: {long:?}");
        assert!(found.len() >= 4, "long s{seed}: {found:?}");
        assert_checkpoints(&format!("long s{seed}"), &found, 200_000);
        let active = synth::summarize(Profile::LongActive, seed).unwrap();
        assert!(active.target.active_tokens <= margin, "long-active s{seed}");
    }
    // The single checkpoint of a medium history removes about 100K tokens,
    // whatever the seed.
    for seed in 1..=8 {
        let (medium, found, window) = checkpoints(Profile::Medium, seed);
        assert_eq!(found.len(), 1, "medium s{seed}");
        assert_checkpoints(&format!("medium s{seed}"), &found, 112_000);
        assert_eq!(medium.target.active_tokens, window, "medium s{seed}");
        assert!(window < 180_000, "medium s{seed}: {found:?}");
    }
    let (summary, sink) = memory(Profile::LongActive);
    assert!(
        sink.path(summary.target.session_id)
            .iter()
            .all(|node| !matches!(node.payload, NodePayload::Compaction { .. }))
    );
    assert_eq!(summary.target.active_tokens, {
        let path = sink.path(summary.target.session_id);
        path.iter()
            .map(|node| synth::context_tokens(&node.payload))
            .sum::<u64>()
    });
}

/// Checks that each assistant message reports the window before it as its
/// prompt, up to the model's window. The tail's messages count the system
/// patch and the tail so far, so the tail stays the same in every profile.
/// Returns the largest prompt reported before the tail.
fn check_usage(profile: Profile) -> u64 {
    let (summary, sink) = memory(profile);
    let path = sink.path(summary.target.session_id);
    let position: HashMap<_, _> = path
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();
    let tokens = |nodes: &[&ConversationNode]| -> u64 {
        nodes
            .iter()
            .map(|node| synth::context_tokens(&node.payload))
            .sum()
    };
    let system = tokens(&path[..1]);
    let tail = if profile.has_tail() {
        path.len() - TAIL_NODES
    } else {
        path.len()
    };
    let mut window = 0;
    let mut largest = 0;
    for (index, node) in path.iter().enumerate() {
        if index == tail {
            window = system;
        }
        let usage = match &node.payload {
            NodePayload::Message(message) => message.usage.as_ref(),
            NodePayload::InterruptedAssistant { usage, .. } => usage.as_ref(),
            _ => None,
        };
        if let Some(usage) = usage {
            assert_eq!(
                usage.input,
                window.min(MODEL_CONTEXT_TOKENS),
                "{profile}: node {index}"
            );
            if index < tail {
                largest = largest.max(usage.input);
            }
        }
        if let NodePayload::Compaction { first_kept, .. } = &node.payload {
            let first_kept = position[&first_kept.expect("a checkpoint keeps recent turns")];
            window =
                system + synth::context_tokens(&node.payload) + tokens(&path[first_kept..index]);
        } else {
            window += synth::context_tokens(&node.payload);
        }
    }
    largest
}

#[test]
fn usage_reports_the_active_window() {
    check_usage(Profile::Tiny);
    check_usage(Profile::Tail);
    assert!(check_usage(Profile::Small) > 50_000);
    assert!(check_usage(Profile::Medium) < 180_000);
    assert!(check_usage(Profile::Long) < 200_000);
    // A footer reading the last prefix answer shows most of a 1M window.
    assert!(check_usage(Profile::LongActive) > 800_000);
    assert!(check_usage(Profile::Xl) < 200_000);
    assert_eq!(
        check_usage(Profile::Active(2_000_000)),
        MODEL_CONTEXT_TOKENS
    );
}

fn images(node: &ConversationNode) -> Vec<&quip_types::BlobRef> {
    let NodePayload::Message(message) = &node.payload else {
        return Vec::new();
    };
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { source } => Some(source),
            _ => None,
        })
        .collect()
}

/// Walks the original branch the way projection does: a checkpoint drops
/// everything before its first kept node.
fn check_image_windows(profile: Profile) {
    let (summary, sink) = memory(profile);
    let path = sink.path(summary.target.session_id);
    let position: HashMap<_, _> = path
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();
    let options = RequestOptions::default();
    let blobs = BlobStore::in_memory();
    let mut window: Vec<(usize, u64)> = Vec::new();
    let mut total = 0;
    for (index, node) in path.iter().enumerate() {
        if let NodePayload::Compaction { first_kept, .. } = &node.payload {
            let kept = first_kept.map_or(index, |id| position[&id]);
            window.retain(|(at, _)| *at >= kept);
        }
        for source in images(node) {
            total += 1;
            window.push((index, source.byte_length));
            let bytes = sink.blob_bytes(source).expect("image bytes");
            assert_eq!(image_media_type(bytes), Some("image/png"));
            assert!(source.byte_length <= quip_types::MAX_UPLOAD_IMAGE_BYTES as u64);
            assert!((10_000..=200_000).contains(&source.byte_length));
            let stored = blobs
                .put(bytes, &source.media_type, source.byte_length)
                .unwrap();
            assert_eq!(&stored, source, "the store computes the same reference");
            assert_eq!(
                stored_image_dimensions(&blobs, source),
                Some(ImageDimensions {
                    width: 512,
                    height: 512
                })
            );
        }
        let bytes: u64 = window.iter().map(|(_, bytes)| bytes).sum();
        assert!(window.len() <= MAX_WINDOW_IMAGES, "{profile}: {window:?}");
        assert!(window.len() < options.max_images);
        assert!(
            bytes <= max_window_image_bytes(),
            "{profile}: {bytes} image bytes"
        );
    }
    assert_eq!(total, summary.target.images);
    assert!(total > 0, "{profile} has images");
}

#[test]
fn images_stay_within_the_request_limits() {
    for profile in [
        Profile::Tiny,
        Profile::Tail,
        Profile::Small,
        Profile::Long,
        Profile::LongActive,
    ] {
        check_image_windows(profile);
    }
}

#[test]
fn every_record_fits_the_journal() {
    for profile in [Profile::Tiny, Profile::Medium, Profile::Long] {
        let (_, sink) = memory(profile);
        for node in &sink.nodes {
            validate_record_size(node).unwrap_or_else(|error| {
                panic!("{profile}: node {} does not fit: {error}", node.id)
            });
        }
        for blob in sink.blobs.values() {
            assert_eq!(blob.reference.byte_length, blob.bytes.len() as u64);
        }
    }
}

#[test]
fn long_histories_carry_every_kind_of_node() {
    let (summary, sink) = memory(Profile::Xl);
    let (_, long) = memory(Profile::Long);
    let nodes: Vec<_> = sink.nodes.iter().chain(&long.nodes).collect();
    let mut kinds = HashSet::new();
    for node in &nodes {
        let kind = match &node.payload {
            NodePayload::Message(message) => {
                for block in &message.content {
                    kinds.insert(match block {
                        ContentBlock::Image { .. } => "image",
                        ContentBlock::TextBlob {
                            kind: quip_types::TextBlobKind::Thinking,
                            ..
                        } => "thinking blob",
                        ContentBlock::TextBlob { .. } => "text blob",
                        ContentBlock::ToolCall { .. } => "tool call",
                        ContentBlock::Thinking { .. } => "thinking",
                        _ => "text",
                    });
                }
                match message.role {
                    Role::Tool => "tool result",
                    Role::User => "user",
                    _ => "assistant",
                }
            }
            NodePayload::UserShell(_) => "user shell",
            NodePayload::InterruptedAssistant { .. } => "interrupted",
            NodePayload::SystemPatch(_) => "system patch",
            NodePayload::Compaction { .. } => "compaction",
            NodePayload::CustomMessage { .. } => "custom",
            NodePayload::ImportedMetadata(_) => "label",
            _ => "other",
        };
        kinds.insert(kind);
    }
    for kind in [
        "image",
        "thinking blob",
        "text blob",
        "tool call",
        "thinking",
        "tool result",
        "user",
        "assistant",
        "user shell",
        "interrupted",
        "system patch",
        "compaction",
        "custom",
        "label",
    ] {
        assert!(kinds.contains(kind), "xl and long have no {kind}");
    }
    assert!(!kinds.contains("other"));
    assert!(summary.stats.forks > 0);
    for fork in &sink.forks {
        let nodes = sink
            .nodes
            .iter()
            .filter(|node| node.branch_id == fork.branch_id)
            .count();
        assert!((2..=6).contains(&nodes), "fork of {nodes} nodes");
    }
    let rare = [
        "\u{200d}", // emoji ZWJ sequences
        "\u{301}",  // combining marks
    ];
    let text: String = nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(Message {
                role: Role::User,
                content,
                ..
            }) => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    for needle in rare {
        assert!(text.contains(needle), "no {needle:?} in prompts");
    }
    assert!(
        text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
        "no CJK text in prompts"
    );
    assert!(
        text.split_whitespace().any(|word| word.len() >= 10_000),
        "no long line"
    );
}

/// Rebuilds an assistant message from its stream.
#[derive(Default)]
struct Replayed {
    reasoning: String,
    text: String,
    calls: Vec<(String, String, String)>,
    finish: Option<String>,
    usage: Option<(u64, u64)>,
    done: bool,
}

fn replay(events: &[String]) -> Replayed {
    let mut replayed = Replayed::default();
    for event in events {
        let data = event
            .strip_prefix("data: ")
            .and_then(|data| data.strip_suffix("\n\n"))
            .expect("one SSE data event");
        if data == "[DONE]" {
            replayed.done = true;
            continue;
        }
        let value: Value = serde_json::from_str(data).unwrap();
        if let Some(usage) = value.get("usage") {
            replayed.usage = Some((
                usage["prompt_tokens"].as_u64().unwrap(),
                usage["completion_tokens"].as_u64().unwrap(),
            ));
        }
        let Some(choice) = value["choices"].get(0) else {
            continue;
        };
        if let Some(reason) = choice["finish_reason"].as_str() {
            replayed.finish = Some(reason.into());
        }
        let delta = &choice["delta"];
        if let Some(text) = delta["reasoning_content"].as_str() {
            replayed.reasoning.push_str(text);
        }
        if let Some(text) = delta["content"].as_str() {
            replayed.text.push_str(text);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = call["index"].as_u64().unwrap() as usize;
            if index == replayed.calls.len() {
                replayed.calls.push((
                    call["id"].as_str().unwrap().into(),
                    call["function"]["name"].as_str().unwrap().into(),
                    String::new(),
                ));
            }
            replayed.calls[index]
                .2
                .push_str(call["function"]["arguments"].as_str().unwrap());
        }
    }
    replayed
}

#[test]
fn scripts_stream_each_assistant_message_back() {
    let (_, memory) = memory(Profile::Small);
    let mut scripts = SseScriptSink::new();
    let summary = synth::generate(Profile::Small, DEFAULT_SEED, &mut scripts).unwrap();
    let assistants: Vec<_> = memory
        .nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                Some((node, message))
            }
            _ => None,
        })
        .collect();
    let scripts: Vec<_> = scripts.for_session(summary.target.session_id).collect();
    assert_eq!(scripts.len(), assistants.len());
    for (script, (node, message)) in scripts.iter().zip(assistants) {
        assert_eq!(script.node_id, node.id);
        let replayed = replay(&script.events());
        assert!(replayed.done);
        let usage = message.usage.clone().unwrap();
        assert_eq!(replayed.usage, Some((usage.input, usage.output)));
        let mut reasoning = String::new();
        let mut text = String::new();
        let mut calls = Vec::new();
        for block in &message.content {
            match block {
                ContentBlock::Thinking { text, .. } => reasoning.push_str(text),
                ContentBlock::TextBlob { source, .. } => reasoning
                    .push_str(std::str::from_utf8(memory.blob_bytes(source).unwrap()).unwrap()),
                ContentBlock::Text { text: part, .. } => text.push_str(part),
                ContentBlock::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => calls.push((call_id.clone(), name.clone(), arguments.to_string())),
                _ => {}
            }
        }
        assert_eq!(replayed.reasoning, reasoning);
        assert_eq!(replayed.text, text);
        let finish = if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        assert_eq!(replayed.finish.as_deref(), Some(finish));
        assert_eq!(replayed.calls, calls);
    }
}

#[test]
fn profiles_parse_and_print() {
    for profile in Profile::FIXED {
        assert_eq!(profile.to_string().parse::<Profile>().unwrap(), profile);
    }
    assert_eq!(
        "active@200000".parse::<Profile>().unwrap(),
        Profile::Active(200_000)
    );
    for bad in ["active@100", "active@x", "huge", "active@20000000"] {
        assert!(bad.parse::<Profile>().is_err(), "{bad}");
    }
}

/// Collects a profile's events, with node payloads emptied.
struct Collect<'a>(&'a mut Vec<Event>);

impl synth::Sink for Collect<'_> {
    fn session(&mut self, value: &synth::SessionSpec) -> Result<(), quip_bench::Error> {
        self.0.push(Event::Session(value.clone()));
        Ok(())
    }
    fn blob(&mut self, _: &synth::BlobSpec) -> Result<(), quip_bench::Error> {
        Ok(())
    }
    fn node(&mut self, value: &synth::NodeSpec) -> Result<(), quip_bench::Error> {
        self.0.push(Event::Node(Box::new(synth::NodeSpec {
            payload: NodePayload::Message(Message::text(Role::User, "")),
            ..value.clone()
        })));
        Ok(())
    }
    fn fork(&mut self, value: &synth::ForkSpec) -> Result<(), quip_bench::Error> {
        self.0.push(Event::Fork(value.clone()));
        Ok(())
    }
    fn mail(&mut self, value: &synth::MailSpec) -> Result<(), quip_bench::Error> {
        self.0.push(Event::Mail(value.clone()));
        Ok(())
    }
    fn archive(&mut self, value: &synth::ArchiveSpec) -> Result<(), quip_bench::Error> {
        self.0.push(Event::Archive(value.clone()));
        Ok(())
    }
}

/// When each session last changed: its creation or its newest node.
fn last_changes(events: &[Event]) -> HashMap<SessionId, TimestampMs> {
    let mut last_at = HashMap::new();
    for event in events {
        match event {
            Event::Session(session) => {
                last_at.insert(session.id, session.at);
            }
            Event::Node(node) => {
                last_at.insert(node.session_id, node.at);
            }
            _ => {}
        }
    }
    last_at
}

#[test]
fn the_host_profile_surrounds_its_target_with_other_chats() {
    let mut events = Vec::new();
    let summary =
        synth::generate(Profile::HostHeavy, DEFAULT_SEED, &mut Collect(&mut events)).unwrap();
    assert_eq!(summary.stats.sessions, 4_160);
    assert_eq!(summary.stats.archived, 64);
    assert_eq!(summary.stats.mail, 64);
    let long = synth::summarize(Profile::Long, DEFAULT_SEED).unwrap();
    assert_eq!(
        summary.target, long.target,
        "the target is the long profile"
    );

    let last_at = last_changes(&events);
    let sessions: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Session(session) => Some(session),
            _ => None,
        })
        .collect();
    let archived: HashSet<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Archive(archive) => Some(archive.session_id),
            _ => None,
        })
        .collect();
    let target_at = last_at[&summary.target.session_id];
    let newer: Vec<_> = sessions
        .iter()
        .filter(|session| !archived.contains(&session.id) && last_at[&session.id] > target_at)
        .collect();
    let elsewhere = newer
        .iter()
        .filter(|session| matches!(session.cwd, CwdRef::Elsewhere(_)))
        .count();
    assert_eq!(elsewhere, 4_000);
    assert_eq!(
        newer.len(),
        4_000 + 32,
        "children are newer than the target"
    );
    assert!(
        sessions
            .iter()
            .filter(|session| matches!(session.cwd, CwdRef::Fixture))
            .count()
            == 4_160 - 4_000
    );
    let children = sessions
        .iter()
        .filter(|session| session.parent_id.is_some())
        .count();
    assert_eq!(children, 32);
    let mut names = HashSet::new();
    assert!(sessions.iter().all(|session| names.insert(&session.name)));
    // Every visible session is shorter than the 4-40 node bound except the
    // medium and long ones.
    let mut counts: HashMap<_, usize> = HashMap::new();
    for event in &events {
        if let Event::Node(node) = event {
            *counts.entry(node.session_id).or_default() += 1;
        }
    }
    let large = counts.values().filter(|count| **count > 41).count();
    assert_eq!(large, 16 + 1 + 1);
}

#[test]
fn a_host_of_n_chats_puts_the_target_last_in_its_directory() {
    for (value, sessions) in [("host@2", 2), ("host@20", 20), ("host@4096", 4_096)] {
        assert_eq!(value.parse::<Profile>().unwrap(), Profile::Host(sessions));
        assert_eq!(Profile::Host(sessions).to_string(), value);
    }
    for bad in ["host@1", "host@4097", "host@", "host@x"] {
        assert!(bad.parse::<Profile>().is_err(), "{bad}");
    }
    let mut events = Vec::new();
    let summary =
        synth::generate(Profile::Host(20), DEFAULT_SEED, &mut Collect(&mut events)).unwrap();
    assert_eq!(summary.profile, "host@20");
    assert_eq!((summary.stats.sessions, summary.stats.archived), (20, 0));
    let long = synth::summarize(Profile::Long, DEFAULT_SEED).unwrap();
    assert_eq!(
        summary.target, long.target,
        "the target is the long profile"
    );

    let last_at = last_changes(&events);
    let target_at = last_at[&summary.target.session_id];
    let mut older = 0;
    let mut newer = 0;
    for event in &events {
        let Event::Session(session) = event else {
            continue;
        };
        if session.id == summary.target.session_id {
            assert_eq!(session.name, "Synthetic host@20 chat");
            assert!(matches!(session.cwd, CwdRef::Fixture));
            continue;
        }
        let number: u32 = session
            .name
            .strip_prefix("Synthetic chat ")
            .and_then(|number| number.parse().ok())
            .unwrap_or_else(|| panic!("unexpected name {:?}", session.name));
        assert!((1..=19).contains(&number));
        if last_at[&session.id] < target_at {
            // Older chats share the target's directory.
            assert!(matches!(session.cwd, CwdRef::Fixture), "{number}");
            assert!(number <= 9);
            older += 1;
        } else {
            assert!(matches!(session.cwd, CwdRef::Elsewhere(_)), "{number}");
            newer += 1;
        }
    }
    assert_eq!((older, newer), (9, 10));
    assert_eq!(synth::other_marker(19), "⟦quip-other-19⟧");
}
