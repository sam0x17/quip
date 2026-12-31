//! The footer's token totals.

use crate::network::totals::{add, counted};
use quip_types::{
    ConversationNode, DecodeSpeed, DisplayProfile, GenerationHardware, NodeId, NodePayload, Role,
    SessionId, TokenUsage,
};

/// The footer's `↑`, `↓`, `R` and `W`. The network worker reads the whole
/// chat's totals from the daemon in the background, every branch and
/// the history before the window included, and keeps them current. Until
/// they arrive, or when the daemon could not count them, the footer counts
/// the nodes this client has read on the active branch, by the same rules.
#[derive(Debug, Default)]
pub(super) struct Totals {
    /// The worker's, and the chat they count.
    chat: Option<(SessionId, TokenUsage)>,
    counting: Option<SessionId>,
    /// The nodes read since the chat or branch was shown, and the last.
    read: TokenUsage,
    tail: Option<NodeId>,
    /// The latest run of replies with the same generation settings. The
    /// worker delivers the newest page before it knows the chat's profile.
    speed: Option<Speed>,
}

#[derive(Debug)]
struct Speed {
    model: String,
    effort: Option<String>,
    context_tokens: u64,
    backend: String,
    hardware: Option<GenerationHardware>,
    samples: DecodeSpeed,
}

impl Totals {
    /// The worker's totals for `session`; `None` when the daemon could not
    /// count them.
    pub(super) fn chat(&mut self, session: SessionId, usage: Option<TokenUsage>, counting: bool) {
        self.counting = counting.then_some(session);
        // Keep a previous whole-chat count while refreshing that same
        // anonymous chat. On failure, fall back to marked window totals.
        if !counting || usage.is_some() || self.chat.as_ref().is_none_or(|(id, _)| *id != session) {
            self.chat = usage.map(|usage| (session, usage));
        }
    }

    pub(super) fn anonymous_label(&self, session: SessionId) -> Option<&'static str> {
        if self.counting == Some(session) {
            Some("counting…")
        } else if self.chat.as_ref().is_none_or(|(id, _)| *id != session) {
            Some("partial")
        } else {
            None
        }
    }

    /// Counts read nodes from nothing again, for another chat or branch.
    /// The worker's totals stay: they name their chat.
    pub(super) fn restart(&mut self) {
        self.read = TokenUsage::default();
        self.tail = None;
        self.reset_speed();
    }

    pub(super) fn reset_speed(&mut self) {
        self.speed = None;
    }

    /// Wait for this chat's actual selection before showing a restored
    /// sample. The launch default and the most recent reply can both differ.
    pub(super) fn rate(&self, profile: Option<&DisplayProfile>) -> Option<f64> {
        let profile = profile?;
        let speed = self.speed.as_ref()?;
        let same_effort = match speed.effort.as_deref() {
            Some(effort) => effort == profile.thinking,
            None => matches!(profile.thinking.as_str(), "off" | "auto"),
        };
        if speed.model != profile.model
            || !same_effort
            || speed.context_tokens != profile.context_tokens
        {
            return None;
        }
        speed.samples.average()
    }

    fn measure(&mut self, node: &ConversationNode, usage: &TokenUsage) {
        let (NodePayload::Message(message), Some(sample)) = (&node.payload, &usage.generation)
        else {
            return;
        };
        if message.role != Role::Assistant {
            return;
        }
        let Some(model) = &message.model else {
            self.reset_speed();
            return;
        };
        if let Some(speed) = &mut self.speed
            && speed.model == *model
            && speed.effort == sample.effort
            && speed.context_tokens == sample.context_tokens
            && speed.backend == sample.backend
            && speed.hardware == sample.hardware
        {
            speed.samples.record(usage);
            return;
        }
        let mut samples = DecodeSpeed::default();
        samples.record(usage);
        self.speed = Some(Speed {
            model: model.clone(),
            effort: sample.effort.clone(),
            context_tokens: sample.context_tokens,
            backend: sample.backend.clone(),
            hardware: sample.hardware,
            samples,
        });
    }

    /// Counts the nodes of a new window of the active branch that follow the
    /// last node counted, or all of them when it is not in the window.
    /// Returns true when the previously counted tail falls before a gap.
    pub(super) fn read(&mut self, nodes: &[ConversationNode]) -> bool {
        let start = self
            .tail
            .and_then(|tail| nodes.iter().position(|node| node.id == tail))
            .map_or(0, |index| index + 1);
        // A disjoint window may include old replies. Establish a new
        // baseline instead of replaying those into a fresh selection.
        let gap = start == 0
            && self.tail.is_some()
            && nodes.first().is_some_and(|first| first.parent != self.tail);
        if gap {
            self.reset_speed();
        }
        for node in &nodes[start..] {
            if let Some(usage) = counted(node) {
                add(&mut self.read, &usage);
                if !gap {
                    self.measure(node, &usage);
                }
            }
        }
        self.tail = nodes.last().map(|node| node.id).or(self.tail);
        gap
    }

    /// What the footer shows for the chat `session`: the worker's totals
    /// when they count it, else the nodes read. Input leaves out the cached
    /// part of the prompt, which `R` and `W` show.
    pub(super) fn shown(&self, session: Option<SessionId>) -> TokenUsage {
        let usage = match &self.chat {
            Some((chat, usage)) if Some(*chat) == session => usage,
            _ => &self.read,
        };
        TokenUsage {
            input: usage
                .input
                .saturating_sub(usage.cache_read)
                .saturating_sub(usage.cache_write),
            ..usage.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        App, Update,
        models::tests::installed_state,
        tests::{attached, chat_model_update, drawn_screen, model_state},
    };
    use quip_types::{
        ConversationNode, GenerationSample, ImportedMetadata, Message, NodeId, NodePayload, Role,
        SessionId, TokenUsage,
    };

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
        TokenUsage {
            input,
            output,
            cache_read,
            cache_write,
            generation: None,
        }
    }

    /// The footer's statistics line.
    fn footer(app: &mut App) -> String {
        let screen = drawn_screen(app, 120, 24);
        let line = screen
            .lines()
            .find(|line| line.contains("?/0"))
            .unwrap_or_else(|| panic!("{screen}"));
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Shows a window of the active branch ending in `payloads`.
    fn read(app: &mut App, payloads: Vec<NodePayload>) {
        let mut branch = app.branch.clone().unwrap();
        let mut nodes = app.nodes.clone();
        let mut parent = nodes.last().map(|node| node.id);
        nodes.extend(payloads.into_iter().map(|payload| {
            let node = ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                parent,
                session_id: branch.session_id,
                branch_id: branch.id,
                created_at: 1,
                payload,
            };
            parent = Some(node.id);
            node
        }));
        nodes.drain(..nodes.len().saturating_sub(100));
        branch.head = parent;
        branch.context_revision += 1;
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    fn reply(usage: TokenUsage) -> NodePayload {
        NodePayload::Message(Message {
            usage: Some(usage),
            ..Message::text(Role::Assistant, "reply")
        })
    }

    fn timed(backend: &str, output: u64, decode_us: u64) -> NodePayload {
        let mut usage = usage(40, output, 0, 0);
        usage.generation = Some(Box::new(GenerationSample {
            backend: backend.into(),
            effort: Some("high".into()),
            context_tokens: 1_048_576,
            first_output_ms: Some(500),
            decode_us: Some(decode_us),
            thinking_finished_at: None,
            hardware: None,
        }));
        NodePayload::Message(Message {
            model: Some("qwen-abliterated".into()),
            usage: Some(usage),
            ..Message::text(Role::Assistant, "reply")
        })
    }

    fn reattach(app: &mut App) {
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(app.session.clone().unwrap()),
            branch: app.branch.clone().unwrap(),
            nodes: app.nodes.clone(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    #[test]
    fn restored_speed_waits_for_the_chat_profile_and_counts_new_replies_once() {
        let mut app = attached();
        let mut state = model_state(&app);
        read(
            &mut app,
            vec![
                timed("llama.cpp", 401, 1_000_000),
                timed("oMLX", 101, 1_000_000),
            ],
        );
        // Start the client with this page already saved.
        app.totals.restart();
        reattach(&mut app);
        assert!(!drawn_screen(&mut app, 180, 24).contains("tok/s"));
        read(&mut app, vec![timed("oMLX", 121, 3_000_000)]);
        assert!(!drawn_screen(&mut app, 180, 24).contains("tok/s"));
        chat_model_update(&mut app, &state, None);
        assert!(drawn_screen(&mut app, 180, 24).contains("55.0tok/s"));

        reattach(&mut app);
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, None);
        assert!(!drawn_screen(&mut app, 180, 24).contains("tok/s"));
        state.display.thinking = "high".into();
        state.preferences.revision += 1;
        chat_model_update(&mut app, &state, None);
        assert!(!drawn_screen(&mut app, 180, 24).contains("tok/s"));
        reattach(&mut app);
        chat_model_update(&mut app, &state, None);
        assert!(!drawn_screen(&mut app, 180, 24).contains("tok/s"));
    }

    #[test]
    fn combined_rate_replaces_the_solo_sample_only_while_agents_work() {
        use quip_types::{ActiveAgent, AgentState, MailboxSummary, RunId};
        let mut app = attached();
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        read(&mut app, vec![timed("oMLX", 101, 1_000_000)]);
        let id = app.session.as_ref().unwrap().id;
        let summary = |session_id, rate| Update::MailboxSummary {
            session_id,
            summary: Some(Box::new(MailboxSummary {
                combined_milli_tokens_per_second: rate,
                active_agents: vec![ActiveAgent {
                    agent_id: SessionId::new(),
                    assignment_event: Some(17),
                    name: "Helper".into(),
                    model: None,
                    effort: None,
                    context_tokens: None,
                    run_id: Some(RunId::new()),
                    started_at_ms: 1,
                    model_wait_started_at_ms: None,
                    phase: None,
                    state: AgentState::Running,
                }],
                ..Default::default()
            })),
        };
        app.update(summary(id, None));
        assert!(drawn_screen(&mut app, 180, 24).contains("100.0tok/s"));
        app.update(summary(id, Some(147_864)));
        app.update(summary(SessionId::new(), Some(999_000)));
        let wide = drawn_screen(&mut app, 180, 24);
        assert!(wide.contains("147.9tok/s combined"), "{wide}");
        assert_eq!(wide.matches("tok/s").count(), 1);
        assert!(!drawn_screen(&mut app, 52, 24).contains("tok/s"));
        app.pending_context = Some("Compacted · awaiting count");
        for width in 40..=120 {
            let screen = drawn_screen(&mut app, width, 24);
            let stats = screen.lines().last().unwrap();
            assert_eq!(
                stats.contains("tok/s"),
                stats.contains("147.9tok/s combined"),
                "{width}: {stats}"
            );
            if width == 85 {
                assert!(stats.contains("147.9tok/s combined"), "{stats}");
            }
        }
        app.pending_context = None;
        app.update(Update::MailboxSummary {
            session_id: id,
            summary: None,
        });
        let solo = drawn_screen(&mut app, 180, 24);
        assert!(solo.contains("100.0tok/s") && !solo.contains("combined"));
    }

    #[test]
    fn idle_countdown_keeps_usage_counters_before_the_first_speed_sample() {
        let mut app = attached();
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        read(&mut app, vec![reply(usage(40, 101, 0, 0))]);
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            load: quip_types::ModelLoad::Idle {
                remaining_ms: 297_000,
            },
            observed: std::time::Instant::now(),
        });
        for width in 100..=150 {
            let screen = drawn_screen(&mut app, width, 24);
            let stats = screen.lines().last().unwrap();
            assert!(stats.contains("↑40 ↓101"), "{width}: {stats}");
            if width >= 119 {
                assert!(
                    stats.contains("automatically unloading in"),
                    "{width}: {stats}"
                );
            }
        }
    }

    #[test]
    fn connected_long_chat_keeps_speed_before_optional_model_and_idle_details() {
        use quip_types::{GenerationHardware, ModelLoad, ReasoningLevel};
        let mut app = attached();
        let mut paths = quip_runtime::RuntimePaths::new("/state", "/config").unwrap();
        paths.remote = true;
        app.paths = Some(paths);
        let mut state = installed_state(&app);
        state.display.thinking = "xhigh".into();
        state.preferences.thinking = Some(ReasoningLevel::Xhigh);
        let imported =
            NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage(4_000, 100, 0, 0)));
        read(&mut app, vec![imported; 100]);
        reattach(&mut app);
        chat_model_update(&mut app, &state, None);
        for output in [81, 101, 81, 101, 91] {
            let mut payload = timed("oMLX", output, 1_000_000);
            let NodePayload::Message(message) = &mut payload else {
                unreachable!()
            };
            message.model = Some(state.display.model.clone());
            let usage = message.usage.as_mut().unwrap();
            usage.input = 200_000;
            usage.cache_read = 190_000;
            let sample = usage.generation.as_mut().unwrap();
            sample.hardware = GenerationHardware::apple("Apple M5 Max");
            sample.context_tokens = 262_144;
            sample.effort = Some("xhigh".into());
            read(&mut app, vec![payload]);
        }
        assert_eq!(app.nodes.len(), 100);
        app.update(Update::Totals {
            session_id: state.session_id,
            counting: false,
            usage: Some(usage(172_000_000, 206_000, 163_000_000, 100_000)),
        });
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            load: ModelLoad::Idle {
                remaining_ms: 900_000,
            },
            observed: std::time::Instant::now(),
        });
        for width in [100, 120, 140, 180] {
            let screen = drawn_screen(&mut app, width, 24);
            let line = screen.lines().last().unwrap();
            assert!(
                line.contains("↑8.9M ↓206k R163M W100k CH95.0% 90.0tok/s"),
                "{line}"
            );
            assert!(line.contains("xhigh • 256K"), "{line}");
            if width == 180 {
                assert!(line.contains("automatically unloading in"), "{line}");
                assert!(line.contains(&state.models[0].name), "{line}");
            }
        }
        assert!(!drawn_screen(&mut app, 80, 24).contains("tok/s"));
    }

    #[test]
    fn footer_resets_when_only_the_assigned_hardware_changes() {
        let mut app = attached();
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let reply = |cards, output| {
            let mut payload = timed("llama.cpp", output, 1_000_000);
            let NodePayload::Message(message) = &mut payload else {
                unreachable!()
            };
            let usage = message.usage.as_mut().unwrap();
            usage.generation.as_mut().unwrap().hardware =
                quip_types::GenerationHardware::rtx_4090(cards);
            payload
        };
        read(&mut app, vec![reply(1, 41), reply(1, 61)]);
        assert_eq!(app.totals.rate(app.models.profile()), Some(50.0));
        read(&mut app, vec![reply(2, 21)]);
        assert_eq!(app.totals.rate(app.models.profile()), Some(20.0));
        read(&mut app, vec![reply(0, 11)]);
        assert_eq!(app.totals.rate(app.models.profile()), Some(10.0));
    }

    #[test]
    fn footer_weights_new_replies_once_and_keeps_backends_separate() {
        let mut app = attached();
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        read(&mut app, vec![timed("llama.cpp", 101, 1_000_000)]);
        let first = app.nodes.clone();
        app.observe_messages(&first);
        read(&mut app, vec![timed("llama.cpp", 121, 3_000_000)]);
        assert_eq!(app.totals.rate(app.models.profile()), Some(55.0));
        assert!(drawn_screen(&mut app, 120, 24).contains("55.0tok/s"));
        let narrow = drawn_screen(&mut app, 26, 24);
        assert!(!narrow.contains("55.0") && !narrow.contains("tok/"));
        for width in [32, 48, 60, 72, 80, 90, 105, 120] {
            let with = drawn_screen(&mut app, width, 24);
            let before = app.totals.speed.take();
            let without = drawn_screen(&mut app, width, 24);
            if !with.contains("55.0tok/s") {
                assert_eq!(with.lines().last(), without.lines().last(), "{width}");
            }
            app.totals.speed = before;
        }
        chat_model_update(&mut app, &state, None);
        assert_eq!(app.totals.rate(app.models.profile()), Some(55.0));
        read(&mut app, vec![timed("oMLX", 21, 1_000_000)]);
        assert_eq!(app.totals.rate(app.models.profile()), Some(20.0));

        // A gap clears the average. A new attachment starts from its own page.
        app.observe_messages(&first);
        assert_eq!(app.totals.rate(app.models.profile()), None);
        app.totals.restart();
        app.observe_messages(&first);
        assert_eq!(app.totals.rate(app.models.profile()), Some(100.0));
    }

    #[test]
    fn selecting_the_previous_model_effort_or_context_does_not_replay_samples() {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        for field in ["model", "effort", "context"] {
            read(&mut app, vec![timed("llama.cpp", 101, 1_000_000)]);
            assert_eq!(app.totals.rate(app.models.profile()), Some(100.0));
            let mut changed = state.clone();
            match field {
                "model" => changed.display.model = "qwen-standard".into(),
                "effort" => changed.display.thinking = "low".into(),
                _ => changed.display.context_tokens /= 2,
            }
            changed.preferences.revision += 1;
            chat_model_update(&mut app, &changed, None);
            assert_eq!(app.totals.rate(app.models.profile()), None);
            read(&mut app, vec![timed("llama.cpp", 21, 1_000_000)]);
            assert_eq!(app.totals.rate(app.models.profile()), None);
            state.preferences.revision += 2;
            chat_model_update(&mut app, &state, None);
            let replay = app.nodes.clone();
            app.observe_messages(&replay);
            assert_eq!(app.totals.rate(app.models.profile()), None);
        }
    }

    /// The whole chat's totals: input leaves out the cached part of the
    /// prompt, which `R` and `W` show.
    #[test]
    fn the_footer_shows_the_whole_chats_totals_with_input_uncached() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(50, 6, 8, 3)),
        });
        assert!(footer(&mut app).starts_with("?/0 ↑39 ↓6 R8 W3 "));
    }

    /// Until the chat's totals arrive, when the daemon could not count
    /// them, and for another chat's, the footer counts the replies read.
    #[test]
    fn without_the_chats_totals_the_footer_counts_the_replies_read() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        read(
            &mut app,
            vec![
                reply(usage(100, 10, 60, 0)),
                NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage(5, 1, 2, 0))),
            ],
        );
        let counted = "?/0 ↑45 ↓11 R62 ";
        assert!(
            footer(&mut app).starts_with(counted),
            "{}",
            footer(&mut app)
        );
        app.update(Update::Totals {
            counting: false,
            session_id: SessionId::new(),
            usage: Some(usage(9_000, 900, 0, 0)),
        });
        assert!(footer(&mut app).starts_with(counted));
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: None,
        });
        assert!(footer(&mut app).starts_with(counted));
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(9_000, 900, 0, 0)),
        });
        assert!(footer(&mut app).starts_with("?/0 ↑9.0k ↓900 "));
    }

    #[test]
    fn anonymous_totals_mark_a_refresh_and_never_reuse_another_chats_count() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.anonymous.id = Some(id);
        read(&mut app, vec![reply(usage(7, 2, 0, 0))]);
        let totals = |session_id, usage, counting| Update::Totals {
            session_id,
            usage,
            counting,
        };
        app.update(totals(SessionId::new(), Some(usage(999, 0, 0, 0)), false));
        app.update(totals(id, None, true));
        assert!(footer(&mut app).starts_with("?/0 counting… ↑7 ↓2 "));
        app.update(totals(id, Some(usage(90, 10, 0, 0)), false));
        assert!(footer(&mut app).starts_with("?/0 ↑90 ↓10 "));
        app.update(totals(id, None, true));
        assert!(footer(&mut app).starts_with("?/0 counting… ↑90 ↓10 "));
        app.update(totals(id, None, false));
        assert!(footer(&mut app).starts_with("?/0 partial ↑7 ↓2 "));
    }

    #[test]
    fn a_checkpoint_hides_stale_context_until_the_next_measured_reply() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.display.context_tokens = 262_144;
        chat_model_update(&mut app, &state, None);
        let previous = usage(196_608, 4096, 180_224, 0);
        read(&mut app, vec![reply(previous.clone())]);
        let screen = drawn_screen(&mut app, 180, 24);
        assert!(
            screen.contains("76.6%") && screen.contains("CH91.7%"),
            "{screen}"
        );

        let run = super::super::tests::running(&app);
        app.preview = Some(quip_types::TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: Some(false),
            lease: run.lease(),
            stream_id: "old".into(),
            revision: 2,
            phase: quip_types::TurnPhase::Compacting,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: previous,
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        });
        read(
            &mut app,
            vec![NodePayload::Compaction {
                summary: "Saved".into(),
                first_kept: None,
                source_revision: 1,
                system_checkpoint: Default::default(),
                controller_notes: None,
            }],
        );
        let screen = drawn_screen(&mut app, 180, 24);
        assert!(screen.contains("Compacted · awaiting count"), "{screen}");
        assert!(
            !screen.contains("76.6%") && !screen.contains("CH91.7%"),
            "{screen}"
        );
        assert_eq!(app.context_used(), 0);
        assert_eq!(
            app.totals.shown(app.session.as_ref().map(|s| s.id)).input,
            16_384
        );

        // A visible page can contain both the checkpoint and the old reply.
        reattach(&mut app);
        chat_model_update(&mut app, &state, None);
        read(&mut app, vec![reply(usage(0, 13, 0, 0))]);
        assert!(drawn_screen(&mut app, 180, 24).contains("Compacted · awaiting count"));
        // Reconnect after the checkpoint has scrolled out of the newest
        // page. The client can no longer say why the count is missing.
        read(&mut app, vec![reply(usage(0, 1, 0, 0)); 100]);
        reattach(&mut app);
        chat_model_update(&mut app, &state, None);
        let screen = drawn_screen(&mut app, 180, 24);
        assert!(
            screen.contains("Awaiting context count") && !screen.contains("0.0%"),
            "{screen}"
        );

        read(&mut app, vec![reply(usage(40_960, 2048, 32_768, 0))]);
        let screen = drawn_screen(&mut app, 180, 24);
        assert!(
            screen.contains("16.4%") && !screen.contains("awaiting count"),
            "{screen}"
        );
        assert_eq!(app.context_used(), 43_008);
    }

    #[test]
    fn cache_hit_rate_and_context_follow_the_reply_model() {
        let mut app = attached();
        let from = |model: &str, usage| {
            NodePayload::Message(Message {
                model: Some(model.into()),
                usage: Some(usage),
                ..Message::text(Role::Assistant, "reply")
            })
        };
        read(&mut app, vec![from("local-qwen4", usage(100, 10, 80, 0))]);
        assert_eq!(app.context_used(), 110);
        assert!(footer(&mut app).contains("CH80.0%"));
        read(
            &mut app,
            vec![from("codex/gpt-5.5", usage(14, 41, 4096, 322))],
        );
        assert_eq!(app.context_used(), 4473);
        assert!(footer(&mut app).contains("CH92.4%"));
        read(
            &mut app,
            vec![from("local-qwen4", usage(u64::MAX, 1, 2, 0))],
        );
        assert_eq!(app.context_used(), u64::MAX);
        assert!(footer(&mut app).contains("CH0.0%"));
    }

    /// Claude and Codex replies keep the cached part of the prompt apart
    /// from their input, so `↑` is their input as recorded, on the counted
    /// replies as on the whole chat's totals, which hold the whole prompt.
    #[test]
    fn claude_and_codex_replies_show_their_recorded_input() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let from = |model: &str, usage: TokenUsage| {
            NodePayload::Message(Message {
                model: Some(model.into()),
                usage: Some(usage),
                ..Message::text(Role::Assistant, "reply")
            })
        };
        read(
            &mut app,
            vec![
                from("claude/claude-opus-5-5", usage(14, 41, 4_096, 322)),
                from("codex/gpt-5.5", usage(1_104, 58, 4_096, 0)),
            ],
        );
        let shown = "?/0 ↑1.1k ↓99 R8.2k W322 ";
        assert!(footer(&mut app).starts_with(shown), "{}", footer(&mut app));
        // The daemon's statistics for the same replies.
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(9_632, 99, 8_192, 322)),
        });
        assert!(footer(&mut app).starts_with(shown), "{}", footer(&mut app));
    }
}
