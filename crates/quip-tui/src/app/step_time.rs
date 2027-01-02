//! Timings for steps observed by this terminal. Never infer a duration from
//! neighbouring journal timestamps: a gap can include a retry, a pause, or
//! the entire time the user took to reply.

use super::App;
use quip_types::{ConversationNode, Message, NodePayload, Role, TurnPhase, TurnPreview};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Steps {
    thinking: Option<Span>,
    tool: Option<(String, Duration)>,
    compacting: Option<Duration>,
}

struct Span {
    started: Duration,
    end: Option<Duration>,
}

impl Steps {
    /// A generation's first thinking run ends as soon as the model starts
    /// its answer or requests a tool. All three fields accumulate in the
    /// preview, even after a step has finished.
    pub(super) fn observe(
        &mut self,
        previous: Option<&TurnPreview>,
        next: &TurnPreview,
        now: Duration,
    ) {
        if previous.is_none_or(|prev| prev.lease != next.lease || prev.stream_id != next.stream_id)
        {
            self.thinking = None;
            self.compacting = None;
        }
        if next.phase == TurnPhase::Generating && next.text.is_empty() && next.tools.is_empty() {
            if !next.thinking.is_empty() {
                self.thinking.get_or_insert(Span {
                    started: now,
                    end: None,
                });
            }
        } else if let Some(span) = &mut self.thinking {
            span.end.get_or_insert(now);
        }

        // The executor names only the one call that is executing. Other
        // calls in its message are still waiting their turn.
        if let Some(call) = next
            .tools
            .first()
            .filter(|call| next.phase == TurnPhase::ExecutingTool && !call.call_id.is_empty())
        {
            if self.tool.as_ref().is_none_or(|(id, _)| *id != call.call_id) {
                self.tool = Some((call.call_id.clone(), now));
            }
        } else {
            self.tool = None;
        }
        // Each summary chunk can queue for a model slot. Time spent
        // waiting is part of the same compaction.
        match next.phase {
            TurnPhase::Compacting => {
                self.compacting.get_or_insert(now);
            }
            TurnPhase::WaitingForModel => {}
            _ => self.compacting = None,
        }
    }

    pub(super) fn thinking(&self, now: Duration) -> Option<Duration> {
        let span = self.thinking.as_ref()?;
        Some(span.end.unwrap_or(now).saturating_sub(span.started))
    }

    pub(super) fn tool(&self, id: &str, now: Duration) -> Option<Duration> {
        let (current, started) = self.tool.as_ref()?;
        (id == current).then(|| now.saturating_sub(*started))
    }

    pub(super) fn compacting(&self, now: Duration) -> Option<Duration> {
        Some(now.saturating_sub(self.compacting?))
    }

    fn finish(&mut self, node: &ConversationNode, now: Duration) -> Option<Duration> {
        match &node.payload {
            NodePayload::Message(message) if message.role == Role::Tool => {
                let elapsed = self.tool(message.tool_call_id.as_deref()?, now)?;
                self.tool = None;
                Some(elapsed)
            }
            NodePayload::Compaction { .. } => {
                let elapsed = self.compacting(now)?;
                self.compacting = None;
                Some(elapsed)
            }
            NodePayload::Message(Message {
                role: Role::Assistant,
                ..
            })
            | NodePayload::InterruptedAssistant { .. } => {
                let elapsed = self.thinking(now)?;
                self.thinking = None;
                Some(elapsed)
            }
            _ => None,
        }
    }
}

impl App {
    /// The worker reads the live branch before the next preview. Only
    /// additions to the same branch can complete an observed step.
    pub(super) fn finish_steps(&mut self, nodes: &[ConversationNode]) {
        let start = match self.nodes.last() {
            Some(tip) => match nodes.iter().rposition(|node| node.id == tip.id) {
                Some(index) => index + 1,
                None => {
                    self.steps = Steps::default();
                    return;
                }
            },
            None => 0,
        };
        let now = self.clock.since(self.started);
        for node in &nodes[start..] {
            if matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Tool)
                && let Some(run) = &self.run
            {
                self.input.goal_commands.after_tool(run.lease());
            }
            let elapsed = self
                .compaction
                .as_ref()
                .and_then(|state| state.finished(node.id, now))
                .or_else(|| self.steps.finish(node, now));
            if let Some(elapsed) = elapsed {
                self.transcript.observed_time(node.id, elapsed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        render::Clock,
        tests::{attached, drawn_screen, running},
    };
    use crate::network::{Action, SummaryUpdate, Update};
    use quip_types::{Appearance, ContentBlock, NodeId, PreviewToolCall, RunState};
    use tokio::sync::mpsc;

    fn at(app: &mut App, seconds: u64) {
        // The wall clock intentionally stands still.
        app.clock = Clock::Fixed {
            since_start: Duration::from_secs(seconds),
            now_ms: 1000,
        };
    }

    fn screen(app: &mut App) -> String {
        app.inline_document(100, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn start() -> (App, TurnPreview) {
        let mut app = attached();
        app.apply_appearance(Appearance::default());
        at(&mut app, 0);
        let run = running(&app);
        app.update(Update::Run(Some(run.clone())));
        let preview = TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "one".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: String::new(),
            thinking: "First step.".into(),
            tools: Vec::new(),
            usage: Default::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        };
        (app, preview)
    }

    fn append(app: &mut App, id: NodeId, payload: NodePayload, step_ms: Option<u64>) {
        let mut branch = app.branch.clone().unwrap();
        let mut nodes = app.nodes.clone();
        nodes.push(ConversationNode {
            id,
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: branch.head,
            created_at: 1,
            payload,
            step_ms,
        });
        branch.head = Some(id);
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    #[test]
    fn goal_commands_follow_tool_settlement_while_viewing_older_messages() {
        use crate::app::tests::prime_patch_subscription;
        use crate::goal::{Action as GoalAction, Change};
        use quip_types::{GoalCard, GoalId, GoalStatusKind};
        let (mut app, mut preview) = start();
        let id = GoalId::new();
        app.goal_loaded = true;
        app.goal = Some(GoalCard {
            id: Some(id),
            objective: "first".into(),
            status: GoalStatusKind::Running,
            blocked_on: None,
        });
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        preview.settled_tools = Some(4);
        app.update(Update::Preview(preview.clone()));
        let draft = "/goal edit revised";
        app.editor.set_text(draft).unwrap();
        app.command(draft, &tx);
        app.editor.set_text("keep this draft").unwrap();
        let branch = app.branch.clone().unwrap();
        app.worker_update(
            Update::History {
                branch,
                nodes: Vec::new(),
                older: true,
                summaries: vec![],
                names: Default::default(),
            },
            &tx,
        );
        // A retry or a phase change need not settle a call.
        preview.stream_id = "retry".into();
        preview.revision += 1;
        app.worker_update(Update::Preview(preview.clone()), &tx);
        assert!(rx.try_recv().is_err());
        // A preview of the next generation can be the first update the client
        // sees after a whole group of calls. The original lease must match.
        let mut foreign = preview.clone();
        foreign.lease.epoch += 1;
        foreign.settled_tools = Some(8);
        app.worker_update(Update::Preview(foreign), &tx);
        assert!(rx.try_recv().is_err());
        preview.stream_id = "answer".into();
        preview.revision += 5;
        preview.settled_tools = Some(6);
        app.worker_update(Update::Preview(preview.clone()), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
            action: GoalAction::Change(Some(target), Change::Edit(_)), ..
        }) if target == id));
        app.worker_update(Update::GoalNotice("Edited".into()), &tx);
        app.worker_update(Update::Preview(preview.clone()), &tx);
        assert!(app.older);
        assert!(app.nodes.is_empty());
        assert_eq!(app.editor.text(), "keep this draft");
        assert!(rx.try_recv().is_err());
        // A new command waits for a new result. Showing a delayed page or
        // replaying a previous cursor must not release it.
        let draft = "/goal queue later";
        app.editor.set_text(draft).unwrap();
        app.command(draft, &tx);
        app.worker_update(Update::Preview(preview.clone()), &tx);
        app.input.goal_commands.after_tool(preview.lease);
        app.follow_goal_commands(&tx);
        assert!(rx.try_recv().is_err());
        preview.settled_tools = Some(7);
        preview.revision += 1;
        app.worker_update(Update::Preview(preview), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: GoalAction::Queue(_),
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn goal_commands_wait_for_a_recorded_tool_then_dispatch_in_order() {
        use crate::app::tests::prime_patch_subscription;
        use crate::goal::{Action as GoalAction, Change};
        use quip_types::{GoalCard, GoalId, GoalStatusKind};
        let (mut app, preview) = start();
        let id = GoalId::new();
        app.goal_loaded = true;
        app.goal = Some(GoalCard {
            id: Some(id),
            objective: "first".into(),
            status: GoalStatusKind::Running,
            blocked_on: None,
        });
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        app.update(Update::Preview(preview));
        for command in ["/goal edit revise this", "/goal queue later"] {
            app.editor.set_text(command).unwrap();
            assert!(!app.command(command, &tx));
            assert!(app.editor.is_empty());
        }
        app.editor.set_text("another draft").unwrap();
        assert!(screen(&mut app).contains("After the next tool call"));
        assert!(rx.try_recv().is_err());
        let mut branch = app.branch.clone().unwrap();
        let mut message = Message::text(Role::Tool, "done");
        message.tool_call_id = Some("one".into());
        let node = ConversationNode {
            id: NodeId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: branch.head,
            created_at: 1,
            payload: NodePayload::Message(message),
            step_ms: Some(151),
        };
        branch.head = Some(node.id);
        app.worker_update(
            Update::History {
                branch,
                nodes: vec![node],
                older: false,
                summaries: vec![],
                names: Default::default(),
            },
            &tx,
        );
        assert!(
            matches!(rx.try_recv(),Ok(Action::Goal {action:GoalAction::Change(Some(target),Change::Edit(_)),..}) if target==id)
        );
        assert!(rx.try_recv().is_err());
        app.worker_update(Update::GoalNotice("Updated".into()), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: GoalAction::Queue(_),
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "another draft");
    }

    #[test]
    fn a_goal_can_start_after_an_ordinary_reply_without_tools() {
        use crate::app::tests::prime_patch_subscription;
        let (mut app, preview) = start();
        app.goal_loaded = true;
        prime_patch_subscription(&mut app);
        let (tx, mut rx) = mpsc::channel(8);
        app.update(Update::Preview(preview));
        app.editor.set_text("/goal do the work").unwrap();
        app.command("/goal do the work", &tx);
        // The daemon must have the objective before the reply finishes.
        // An idle notification can be overtaken by another running turn.
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Goal {
                action: crate::goal::Action::Queue(spec),
                ..
            }) if spec.objective == "do the work"
        ));
        assert!(app.queued_goal_previews().next().is_none());
        app.worker_update(Update::Run(None), &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn thinking_excludes_prefill_and_stops_before_the_answer() {
        let (mut app, mut preview) = start();
        preview.thinking.push_str("\n\nSecond step.\n\nThird step.");
        app.update(Update::Preview(TurnPreview {
            thinking: String::new(),
            ..preview.clone()
        }));
        at(&mut app, 64);
        preview.revision += 1;
        app.update(Update::Preview(preview.clone()));
        assert!(screen(&mut app).contains("Thinking..."));
        at(&mut app, 216);
        preview.thinking.push_str(" More.");
        preview.revision += 1;
        app.update(Update::Preview(preview.clone()));
        assert!(screen(&mut app).contains("Thinking (2m 32s)..."));
        preview.revision += 1;
        preview.text = "Answer".into();
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 300);
        assert!(screen(&mut app).contains("Thinking (2m 32s)..."));

        let mut reply = Message::text(Role::Assistant, &preview.text);
        reply
            .content
            .insert(0, ContentBlock::thinking(preview.thinking));
        append(&mut app, NodeId::new(), NodePayload::Message(reply), None);
        let mut run = app.run.clone().unwrap();
        run.state = RunState::Completed;
        app.update(Update::Run(Some(run)));
        at(&mut app, 600);
        let final_screen = screen(&mut app);
        assert_eq!(
            final_screen
                .matches("[+] Thinking... (2m 32s, finished just now)")
                .count(),
            1,
            "{final_screen}"
        );
        assert!(!final_screen.contains("First step."));
    }

    #[test]
    fn completed_thinking_refreshes_only_when_the_displayed_age_changes() {
        let (mut app, _) = start();
        let mut reply = Message::text(Role::Assistant, "Done");
        reply.content.insert(0, ContentBlock::thinking("Checking."));
        append(
            &mut app,
            NodeId::new(),
            NodePayload::Message(reply),
            Some(272_000),
        );
        let mut render = |age| {
            app.clock = Clock::Fixed {
                since_start: Duration::from_secs(1),
                now_ms: 1 + age,
            };
            (screen(&mut app), app.transcript.renders())
        };
        let (fresh, draws) = render(0_u64);
        assert!(
            fresh.contains("Thinking... (4m 32s, finished just now)"),
            "{fresh}"
        );
        assert!(fresh.contains("Checking."), "{fresh}");
        assert!(!fresh.contains("[+] Thinking"), "{fresh}");
        assert_eq!(render(59_999).1, draws);
        let (older, aged) = render(3 * 3_600_000);
        assert!(
            older.contains("Thinking... (4m 32s, finished 3 hours ago)"),
            "{older}"
        );
        assert!(aged > draws);
        assert_eq!(render(3 * 3_600_000 + 1).1, aged);
        let (old, _) = render(8 * 86_400_000);
        assert!(old.contains("Thinking... (4m 32s, finished on "), "{old}");
        assert!(render(60_000).0.contains("finished 1 minute ago"));
    }

    fn finish_screen(app: &mut App, now_ms: u64, height: u16) -> String {
        app.clock = Clock::Fixed {
            since_start: Duration::from_millis(now_ms),
            now_ms,
        };
        drawn_screen(app, 120, height)
    }

    #[test]
    fn fullscreen_wakes_for_the_visible_tool_and_catches_up_when_scrolled_or_resized() {
        let mut app = attached();
        app.fullscreen = true;
        app.apply_appearance(Appearance::default());
        let mut request = Message::text(Role::Assistant, "Checking.");
        request.content.push(ContentBlock::tool_call(
            "first",
            "bash",
            serde_json::json!({"command":"echo first"}),
        ));
        append(&mut app, NodeId::new(), NodePayload::Message(request), None);
        let mut result = Message::text(Role::Tool, "first");
        result.tool_call_id = Some("first".into());
        append(
            &mut app,
            NodeId::new(),
            NodePayload::Message(result),
            Some(20),
        );
        app.transcript.add_notice("Report line\n".repeat(48), false);

        finish_screen(&mut app, 20_000, 24);
        // A result whose call is outside this page has no click region.
        let mut result = Message::text(Role::Tool, "second");
        result.tool_call_id = Some("separate".into());
        let branch = app.branch.as_ref().unwrap();
        app.transcript.append(&ConversationNode {
            id: NodeId::new(),
            session_id: branch.session_id,
            branch_id: branch.id,
            parent: branch.head,
            created_at: 20_001,
            payload: NodePayload::Message(result),
            step_ms: Some(3000),
        });
        // A focus key can arrive before the next frame, even when the
        // remote finish time is still in the future on this client.
        app.refresh_transcript();
        let early = finish_screen(&mut app, 20_000, 24);
        assert!(!early.contains("finished"), "{early}");
        assert!(app.transcript.finish_labels_due(20_001));
        let tail = finish_screen(&mut app, 20_001, 24);
        assert!(!tail.contains("echo first"), "{tail}");
        assert!(tail.contains("Tool result separate"), "{tail}");
        assert!(tail.contains("3s, finished just now"), "{tail}");
        assert!(!app.transcript.finish_labels_due(60_001));
        assert!(app.transcript.finish_labels_due(80_001));

        // Moving the viewport alone must update the idle deadline.
        let draws = app.transcript.renders();
        app.scroll.scroll_to(app.view.transcript.start, true);
        finish_screen(&mut app, 20_001, 24);
        assert_eq!(app.transcript.renders(), draws);
        assert!(app.transcript.finish_labels_due(60_001));
        app.scroll.scroll_to_end();
        finish_screen(&mut app, 20_001, 24);
        assert!(!app.transcript.finish_labels_due(60_001));

        app.scroll.scroll_to(app.view.transcript.start, true);
        let head = finish_screen(&mut app, 60_001, 24);
        assert!(head.contains("echo first"), "{head}");
        assert!(head.contains("finished 1 minute ago"), "{head}");
        assert!(!head.contains("Tool result separate"), "{head}");
        assert!(!app.transcript.finish_labels_due(80_001));
        assert!(app.transcript.finish_labels_due(120_001));

        let both = finish_screen(&mut app, 80_001, 120);
        assert_eq!(both.matches("finished 1 minute ago").count(), 2, "{both}");
        assert!(app.transcript.finish_labels_due(20_001)); // wall clock moved back
    }

    #[test]
    fn fullscreen_search_keeps_offscreen_finish_labels_current() {
        let mut app = attached();
        app.fullscreen = true;
        append(&mut app, NodeId::new(), checkpoint(), Some(1000));
        app.transcript.add_notice("Report line\n".repeat(48), false);
        let tail = finish_screen(&mut app, 1, 24);
        assert!(!tail.contains("finished"), "{tail}");
        assert!(!app.transcript.finish_labels_due(60_001));
        let mut search = crate::app::search::Search::default();
        search.paste("1 minute ago");
        app.search = Some(search);
        assert!(finish_screen(&mut app, 1, 24).contains("No matches"));
        assert!(app.transcript.finish_labels_due(60_001));
        assert!(finish_screen(&mut app, 60_001, 24).contains("1/1"));
        app.search = None;
        finish_screen(&mut app, 60_001, 24);
        assert!(!app.transcript.finish_labels_due(120_001));
        let all = finish_screen(&mut app, 120_001, 120);
        assert!(
            all.contains("[compaction] (1s, finished 2 minutes ago)"),
            "{all}"
        );
    }

    #[test]
    fn a_slow_answer_keeps_the_thinking_end_time_when_the_row_returns() {
        let (mut app, _) = start();
        let mut reply = Message::text(Role::Assistant, "Done");
        reply.content.insert(0, ContentBlock::thinking("Checking."));
        reply.usage = Some(quip_types::TokenUsage {
            generation: Some(Box::new(quip_types::GenerationSample {
                thinking_finished_at: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        });
        let transcript = &mut app.transcript;
        transcript.append(&ConversationNode {
            id: NodeId::new(),
            session_id: app.session.as_ref().unwrap().id,
            branch_id: app.branch.as_ref().unwrap().id,
            parent: None,
            created_at: 180_001,
            payload: NodePayload::Message(reply),
            step_ms: Some(272_000),
        });
        let label = |t: &mut crate::transcript::Transcript| {
            t.rows(100)
                .iter()
                .map(ToString::to_string)
                .find(|s| s.contains("Thinking"))
                .unwrap()
        };
        transcript.refresh_finish_labels(180_001, 0, 100);
        assert!(label(transcript).contains("finished 3 minutes ago"));
        assert!(transcript.finish_labels_due(240_001));
        transcript.begin_frame();
        assert!(!transcript.finish_labels_due(240_001));
        transcript.refresh_finish_labels(240_001, 100, 100);
        assert!(label(transcript).contains("finished 3 minutes ago"));
        assert!(!transcript.finish_labels_due(300_001));
        transcript.refresh_finish_labels(300_001, 0, 100);
        assert!(label(transcript).contains("finished 5 minutes ago"));
    }

    #[test]
    fn an_expanded_thinking_clock_does_not_rewrite_scrollback() {
        let (mut app, mut preview) = start();
        app.fullscreen = false;
        app.apply_appearance(Appearance::full());
        preview.thinking = "More detail.

"
        .repeat(100);
        app.update(Update::Preview(preview));
        at(&mut app, 7);
        assert!(screen(&mut app).contains("Thinking (7s)..."));
        at(&mut app, 9);
        assert!(screen(&mut app).contains("Thinking (7s)..."));
        assert_eq!(
            app.steps.thinking(Duration::from_secs(9)),
            Some(Duration::from_secs(9))
        );
    }

    #[test]
    fn a_new_stream_and_new_lease_each_start_fresh() {
        let (mut app, mut preview) = start();
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 180);
        preview.stream_id = "two".into();
        preview.revision += 1;
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 185);
        assert!(screen(&mut app).contains("Thinking (5s)..."));
        let mut resume = app.run.clone().unwrap();
        resume.epoch += 1;
        preview.lease = resume.lease();
        app.update(Update::Run(Some(resume)));
        app.update(Update::Preview(preview));
        at(&mut app, 186);
        assert!(screen(&mut app).contains("Thinking (1s)..."));
    }

    #[test]
    fn the_tool_has_its_own_clock_and_the_recorded_duration_wins() {
        let (mut app, mut preview) = start();
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 12);
        let args = serde_json::json!({"path":"README.md"});
        preview.tools.push(PreviewToolCall {
            index: 0,
            call_id: "read1".into(),
            name: "read".into(),
            arguments: args.to_string(),
            arguments_offset: 0,
        });
        preview.revision += 1;
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 15);
        let mut reply = Message::text(Role::Assistant, "");
        reply.content = vec![
            ContentBlock::thinking(&preview.thinking),
            ContentBlock::tool_call("read1", "read", args),
        ];
        append(
            &mut app,
            NodeId::new(),
            NodePayload::Message(reply),
            Some(14_500),
        );
        preview.phase = TurnPhase::ExecutingTool;
        preview.revision += 1;
        app.update(Update::Preview(preview));
        at(&mut app, 22);
        let live = screen(&mut app);
        assert!(live.contains("Reading README.md · 7s"), "{live}");
        let mut result = Message::text(Role::Tool, "hello");
        result.tool_call_id = Some("read1".into());
        append(&mut app, NodeId::new(), NodePayload::Message(result), None);
        at(&mut app, 41);
        let done = screen(&mut app);
        assert!(
            done.contains("Thinking... (14s, finished just now)"),
            "{done}"
        );
        assert!(done.contains("First step."), "{done}");
        assert!(
            done.contains("Read README.md (7s, finished just now)"),
            "{done}"
        );
    }

    fn checkpoint() -> NodePayload {
        NodePayload::Compaction {
            summary: "Retained context".into(),
            first_kept: None,
            source_revision: 1,
            system_checkpoint: Default::default(),
            controller_notes: None,
        }
    }

    #[test]
    fn enter_after_the_checkpoint_needs_a_visible_retry_after_the_compaction_receipt() {
        use crate::app::tests::{key, prime_patch_subscription};
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        assert!(app.start_compaction("", &tx));
        let Action::Compact(request) = rx.try_recv().unwrap() else {
            panic!("expected a compaction request");
        };
        append(&mut app, request.summary_node_id, checkpoint(), None);
        assert!(screen(&mut app).contains("[compaction]"));
        prime_patch_subscription(&mut app);

        let draft = "  Check λ again  ";
        app.editor.set_text(draft).unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), draft);
        assert!(rx.try_recv().is_err());
        app.update(Update::Compaction {
            id: quip_types::CommandId::new(),
            state: SummaryUpdate::Finished("Context compacted"),
        });
        assert!(app.pending && !app.show_unsent_hint());

        app.worker_update(
            Update::Compaction {
                id: request.id,
                state: SummaryUpdate::Finished("Context compacted"),
            },
            &tx,
        );
        app.worker_update(Update::Status("Connected".into()), &tx);
        let shown = drawn_screen(&mut app, 82, 24);
        assert!(
            shown.contains("Draft not sent. Press Enter again."),
            "{shown}"
        );
        assert_eq!(app.editor.text(), draft);
        assert!(rx.try_recv().is_err());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, .. }) if text == draft));
        assert!(!app.show_unsent_hint());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn compaction_elapsed_time_belongs_to_just_one_stream_and_lease() {
        let (_, mut preview) = start();
        let mut steps = Steps::default();
        preview.phase = TurnPhase::Compacting;
        steps.observe(None, &preview, Duration::ZERO);
        let mut next = preview.clone();
        next.stream_id = "next".into();
        steps.observe(Some(&preview), &next, Duration::from_secs(10));
        assert_eq!(
            steps.compacting(Duration::from_secs(11)),
            Some(Duration::from_secs(1))
        );
        preview = next.clone();
        next.lease.epoch += 1;
        next.phase = TurnPhase::WaitingForModel;
        steps.observe(Some(&preview), &next, Duration::from_secs(12));
        assert_eq!(steps.compacting(Duration::from_secs(13)), None);
    }

    #[test]
    fn compaction_clock_tracks_the_operation_and_its_own_card() {
        let (mut app, mut preview) = start();
        at(&mut app, 60);
        preview.phase = TurnPhase::Compacting;
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 65);
        preview.revision += 1;
        preview.phase = TurnPhase::WaitingForModel;
        app.update(Update::Preview(preview.clone()));
        preview.revision += 1;
        preview.wait = Some(quip_types::TurnWait::queued(2));
        app.update(Update::Preview(preview.clone()));
        at(&mut app, 80);
        preview.revision += 1;
        preview.wait = None;
        preview.phase = TurnPhase::Compacting;
        app.update(Update::Preview(preview.clone()));
        let plain = "Auto-compacting (20s)... (escape to cancel)";
        assert!(screen(&mut app).contains(plain));
        preview.revision += 1;
        let before = app.inline_document(80, 40).len();
        preview.summarized_bytes = Some(192_000);
        app.update(Update::Preview(preview));
        assert!(
            screen(&mut app)
                .contains("Auto-compacting (20s)... 192.0 kB summarized (escape to cancel)")
        );
        assert!(
            app.inline_document(55, 40)
                .iter()
                .any(|row| row.to_string().contains(plain))
        );
        let after = app.inline_document(80, 40);
        assert_eq!(after.len(), before);
        assert!(after.iter().any(|row| row.to_string().contains(plain)));
        append(&mut app, NodeId::new(), checkpoint(), Some(23_456));
        app.update(Update::Run(None));
        assert!(screen(&mut app).contains("[compaction] (23s, finished just now)"));

        let (tx, mut rx) = mpsc::channel(4);
        assert!(app.start_compaction("", &tx));
        let Action::Compact(request) = rx.try_recv().unwrap() else {
            panic!()
        };
        at(&mut app, 153);
        assert!(screen(&mut app).contains("Compacting context (1m 13s)... (escape to cancel)"));
        append(&mut app, request.summary_node_id, checkpoint(), None);
        app.update_compaction(request.id, SummaryUpdate::Finished("Context compacted"));
        at(&mut app, 400);
        let done = screen(&mut app);
        assert!(
            done.contains("[compaction] (1m 13s, finished just now)"),
            "{done}"
        );
        assert!(
            done.contains("[compaction] (23s, finished just now)"),
            "{done}"
        );
    }
}
