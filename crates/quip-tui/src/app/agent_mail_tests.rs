//! The pending area's agent lines, below the upstream queued-input lines.

use super::*;
use ratatui::{Terminal, backend::TestBackend};

fn screen(app: &mut App) -> Vec<String> {
    screen_at(app, 100, 40)
}

fn screen_at(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(usize::from(buffer.area.width))
        .map(|row| {
            row.iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn row(screen: &[String], text: &str) -> usize {
    screen
        .iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("{text:?} is not on screen:\n{}", screen.join("\n")))
}

fn line(kind: MailKind, from: &str, to: &str, preview: &str) -> MailLine {
    MailLine {
        id: MailId::new(),
        kind,
        origin: AgentMailOrigin::Agent,
        from: SessionId::new(),
        from_name: from.into(),
        to: SessionId::new(),
        to_name: to.into(),
        preview: preview.into(),
        accepted_at: None,
        read: false,
        undelivered: None,
        waiting: false,
        external: None,
    }
}

fn queue(app: &mut App) {
    let branch_id = app.branch.as_ref().unwrap().id;
    app.update(Update::InputQueue {
        branch_id,
        items: vec![
            QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: None,
                goal_id: None,
                kind: QueuedInputKind::Steering,
                preview: "Check the tests too.".into(),
            },
            QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: None,
                goal_id: None,
                kind: QueuedInputKind::FollowUp,
                preview: "Then summarize.".into(),
            },
        ],
    });
}

fn mailbox(app: &mut App, summary: MailboxSummary) {
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::MailboxSummary {
        session_id,
        summary: Some(Box::new(summary)),
    });
}

#[test]
fn quiet_observations_arrive_between_turns_without_hiding_timers_or_the_draft() {
    let mut app = super::tests::attached();
    app.clock = render::Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 10_515_000,
    };
    let session = app.session.as_ref().unwrap().id;
    let job = JobId::new();
    let id = MailId::new();
    let mut summary = MailboxSummary {
        running_jobs: 2,
        jobs: vec![
            BackgroundJob {
                id: job,
                label: "monitor-preview".into(),
                started_at: 10_501_000,
                last_line: None,
                recent_lines: vec![],
            },
            BackgroundJob {
                id: JobId::new(),
                label: "cargo test".into(),
                started_at: 10_501_000,
                last_line: None,
                recent_lines: vec![],
            },
        ],
        monitor: Some(MonitorProgress {
            job,
            count: 1,
            started_at: 10_501_000,
            timeout_at: 10_681_000,
            every_seconds: Some(60),
            last_reading_at: Some(10_503_000),
        }),
        monitor_readings: vec![MonitorReading {
            id,
            job,
            body: "Monitor event: 7/7 · requests".into(),
            accepted_at: 10_503_000,
            offset: 8,
        }],
        wake_timers: vec![WakeTimer {
            invocation: ToolInvocationId::new(),
            name: "reminder".into(),
            prompt: "Check again".into(),
            next_at: 10_575_000,
            every_seconds: None,
        }],
        ..Default::default()
    };
    app.editor.set_text("a normal draft").unwrap();
    mailbox(&mut app, summary.clone());
    let rows = screen(&mut app).join("\n");
    for expected in [
        "02:55:03Z · Monitor ",
        "7/7 · requests",
        "Monitoring + 1 job · last 12s ago · next in 46s",
        "Background: cargo test",
        "a normal draft",
        "Wake in 1m 00s · reminder",
    ] {
        assert!(rows.contains(expected), "{expected}: {rows}");
    }
    assert!(!rows.contains("monitor-preview") && !rows.contains("Working ("));
    assert!(!app.is_working());
    assert!(app.refresh_monitor_clock());
    // A waking observation can also appear in the normal unread list.
    summary.unread = vec![MailLine {
        id,
        from: session,
        to: session,
        origin: AgentMailOrigin::System,
        ..line(MailKind::Status, "", "", "7/7 · requests")
    }];
    mailbox(&mut app, summary.clone());
    assert_eq!(screen(&mut app).join("\n").matches("7/7").count(), 1);
    summary.unread.clear();
    summary.monitor = None;
    summary.running_jobs = 1;
    summary.jobs.remove(0);
    mailbox(&mut app, summary);
    let rows = screen(&mut app).join("\n");
    assert!(!rows.contains("Monitoring"));
    assert!(rows.contains("7/7 · requests") && rows.contains("1 background terminal"));
    assert!(!app.refresh_monitor_clock());
    let history = |older| Update::History {
        branch: app.branch.as_ref().unwrap().clone(),
        nodes: Vec::new(),
        older,
        summaries: Vec::new(),
        names: Default::default(),
    };
    let older = history(true);
    let latest = history(false);
    app.update(older);
    assert!(!screen(&mut app).join("\n").contains("7/7"));
    app.update(latest);
    assert!(screen(&mut app).join("\n").contains("7/7"));
    mailbox(&mut app, MailboxSummary::default());
    assert!(!screen(&mut app).join("\n").contains("7/7"));
    assert_eq!(app.editor.text(), "a normal draft");
}

/// The two queue sections and the editing shortcut.
fn queue_block(screen: &[String]) -> Vec<String> {
    let hint = row(screen, "Alt+Up edit all queued messages");
    screen[row(screen, "• Messages for the next turn")..=hint].to_vec()
}

#[test]
fn model_decision_wraps_the_destination_and_cost_before_both_commands() {
    let (mut app, mut terminal) = super::tests::fullscreen_chat(0, 34, 40);
    let id = CommandId::new();
    let code = crate::agents::short(id);
    let endpoint = "provider-with-a-very-long-endpoint-name.example.invalid";
    let model = "claude/fixture-with-a-very-long-model-name";
    mailbox(
        &mut app,
        MailboxSummary {
            unread: vec![line(MailKind::Update, "Tester", "A chat", "Tests pass.")],
            child_model_review: Some(ChildModelReview {
                id,
                model: model.into(),
                effort: "max".into(),
                endpoint: endpoint.into(),
                cost: "metered".into(),
                task: "Review the plan for scope, correctness and \u{1b}[31mcoverage.".into(),
            }),
            ..Default::default()
        },
    );
    super::tests::redraw(&mut app, &mut terminal);
    let rows = super::tests::screen(&terminal);
    let text = rows.iter().map(|line| line.trim()).collect::<String>();
    for detail in [model, "(max)", "coverage.", endpoint, "metered"] {
        assert!(text.contains(detail), "missing {detail} in {text}");
    }
    assert!(!text.contains("[31m"));
    let allow = row(&rows, &format!("/agents allow {code}"));
    let deny = row(&rows, &format!("/agents deny {code}"));
    assert!(row(&rows, "Agent update") < row(&rows, "Allow one agent"));
    assert!(row(&rows, "metered") < allow && allow < deny);
}

#[test]
fn pending_area_shows_an_agent_question_below_the_input_queue() {
    let mut app = super::tests::attached();
    queue(&mut app);
    mailbox(
        &mut app,
        MailboxSummary {
            questions: vec![line(
                MailKind::Question,
                "Builder",
                "A chat",
                "Should I keep the old API?",
            )],
            open_questions: 1,
            unread: vec![line(MailKind::Update, "Tester", "A chat", "Tests pass.")],
            unread_count: 2,
            ..MailboxSummary::default()
        },
    );
    let screen = screen(&mut app);
    let hint = row(&screen, "Alt+Up edit all queued messages");
    let question = row(&screen, "Agent question (Builder · ");
    assert!(screen[question].ends_with("): Should I keep the old API?"));
    assert!(question > hint, "{}", screen.join("\n"));
    assert!(screen[question + 1].contains("↳ /agents reply <answer>"));
    assert!(screen[question + 2].contains("Agent update (Tester): Tests pass."));
}

#[test]
fn mail_keeps_both_queue_sections_and_the_older_service_edit_hint_together() {
    let mut app = super::tests::attached();
    queue(&mut app);
    let before = screen(&mut app);
    let expected = [
        "• Messages for the next turn",
        "↳ Check the tests too.",
        "",
        "• Queued follow-ups",
        "↳ Then summarize.",
        "Alt+Up edit all queued messages",
    ];
    let block = queue_block(&before);
    assert_eq!(block.len(), expected.len());
    for (row, text) in block.iter().zip(expected) {
        assert_eq!(row.trim(), text);
    }
    mailbox(
        &mut app,
        MailboxSummary {
            questions: vec![line(MailKind::Question, "Builder", "A chat", "Which file?")],
            open_questions: 1,
            ..MailboxSummary::default()
        },
    );
    let after = screen(&mut app);
    assert_eq!(queue_block(&after), block);
    // Agent lines never sit between the queue and its hint.
    assert!(row(&after, "Agent question (Builder · ") > row(&after, "Alt+Up"));
}

#[test]
fn pending_area_shows_held_deferred_and_background_lines() {
    let mut app = super::tests::attached();
    let now = quip_runtime::now_ms();
    let until = now + 30_000;
    mailbox(
        &mut app,
        MailboxSummary {
            held: Some(MailHold {
                reason: HoldReason::UserPaused,
                messages: 2,
                detail: None,
            }),
            deferred: Some(MailDeferral {
                until,
                senders: vec!["Builder".into()],
            }),
            jobs: vec![BackgroundJob {
                id: "0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f".parse().unwrap(),
                label: "cargo test".into(),
                started_at: now - 45_200,
                last_line: None,
                recent_lines: vec![],
            }],
            ..MailboxSummary::default()
        },
    );
    let shown = screen(&mut app);
    row(&shown, "Held: chat paused. Resume to deliver 2 messages.");
    row(
        &shown,
        &format!(
            "Deferred until {}: rate limit (Builder)",
            crate::agent_lines::clock(until)
        ),
    );
    row(&shown, "Background: cargo test (job 3c4d5e6f, 45 s)");

    for (reason, detail, text) in [
        (
            HoldReason::UnknownEffect,
            Some("bash `cargo build`"),
            "Held: the outcome of bash `cargo build` is unknown.",
        ),
        (
            HoldReason::Blocked {
                reason: "provider error".into(),
            },
            None,
            "Held: chat blocked (provider error). Resume to retry.",
        ),
    ] {
        mailbox(
            &mut app,
            MailboxSummary {
                held: Some(MailHold {
                    reason,
                    messages: 1,
                    detail: detail.map(Into::into),
                }),
                ..MailboxSummary::default()
            },
        );
        row(&screen(&mut app), text);
    }
}

#[test]
fn background_job_output_tracks_each_command_and_expands_in_place() {
    use super::tests::{key, wheel};
    use crossterm::event::MouseButton;
    let mut app = super::tests::attached();
    app.fullscreen = true;
    app.tools = false;
    app.editor.set_text("keep this draft").unwrap();
    let (tx, _rx) = mpsc::channel(8);
    let mut summary = MailboxSummary {
        running_jobs: 2,
        jobs: vec![
            BackgroundJob {
                id: JobId::new(),
                label: "cargo build".into(),
                started_at: 1,
                last_line: Some("   Compiling crate-b".into()),
                recent_lines: vec!["Compiling crate-a".into(), "   Compiling crate-b".into()],
            },
            BackgroundJob {
                id: JobId::new(),
                label: "cargo test".into(),
                started_at: 2,
                last_line: Some("two tests passed".into()),
                recent_lines: vec!["one test passed".into(), "two tests passed".into()],
            },
        ],
        ..Default::default()
    };
    mailbox(&mut app, summary.clone());
    let rows = screen(&mut app);
    let build = row(&rows, "[+] Background: cargo build");
    assert_eq!(row(&rows, "↳ Compiling crate-b"), build + 1);
    assert_eq!(row(&rows, "↳ two tests passed"), build + 3);
    assert!(!rows.join("\n").contains("crate-a"));

    // Click only the first job. Updates and reordering follow the job ID.
    for kind in [
        MouseEventKind::Moved,
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.event(wheel(kind, 1, build as u16), &tx);
        if kind == MouseEventKind::Moved {
            assert!(app.hand_pointer());
        }
    }
    let job = &mut summary.jobs[0];
    job.last_line = Some("Compiling crate-c".into());
    job.recent_lines.push("Compiling crate-c".into());
    summary.jobs.reverse();
    mailbox(&mut app, summary.clone());
    let rows = screen(&mut app);
    let build = row(&rows, "[-] Background: cargo build");
    assert_eq!(row(&rows, "crate-a"), build + 1);
    assert_eq!(row(&rows, "crate-c"), build + 3);
    assert!(!rows.join("\n").contains("one test passed"));
    row(&rows, "[+] Background: cargo test");

    // The existing expand-tools binding controls both jobs.
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
    let rows = screen_at(&mut app, 100, 100);
    row(&rows, "one test passed");
    row(&rows, "crate-a");
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
    let rows = screen(&mut app);
    row(&rows, "↳ Compiling crate-c");
    assert!(!rows.join("\n").contains("crate-a"));
    row(&rows, "keep this draft");
    mailbox(&mut app, MailboxSummary::default());
    assert!(!screen(&mut app).join("\n").contains("Compiling"));
}

#[test]
fn background_job_headers_toggle_independently_through_the_last_job() {
    use super::tests::{key, wheel};
    use crossterm::event::MouseButton;

    for count in [3, 4] {
        let mut app = super::tests::attached();
        app.fullscreen = true;
        app.tools = false;
        let (tx, _rx) = mpsc::channel(8);
        let mut summary = MailboxSummary {
            running_jobs: count,
            jobs: (1..=count)
                .map(|n| BackgroundJob {
                    id: JobId::new(),
                    label: format!("build {n}"),
                    started_at: 1,
                    last_line: Some(format!("latest {n}")),
                    recent_lines: vec![format!("earlier {n}"), format!("latest {n}")],
                })
                .collect(),
            ..Default::default()
        };
        // A restarted command can look identical between press and release.
        mailbox(&mut app, summary.clone());
        let first = row(&screen_at(&mut app, 48, 40), "Background: build 1") as u16;
        app.event(
            wheel(MouseEventKind::Down(MouseButton::Left), 8, first),
            &tx,
        );
        summary.jobs[0].id = JobId::new();
        mailbox(&mut app, summary);
        let mut rows = screen_at(&mut app, 48, 40);
        app.event(wheel(MouseEventKind::Up(MouseButton::Left), 8, first), &tx);
        assert!(app.job_toggles.is_empty());
        for n in 1..=count {
            let header = row(&rows, &format!("[+] Background: build {n}"));
            assert_eq!(row(&rows, &format!("latest {n}")), header + 1);
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                app.event(wheel(kind, 1, header as u16), &tx);
            }
            rows = screen_at(&mut app, 48, 40);
            for i in 1..=n {
                let header = row(&rows, &format!("[-] Background: build {i}"));
                assert_eq!(row(&rows, &format!("earlier {i}")), header + 1);
                assert_eq!(row(&rows, &format!("latest {i}")), header + 2);
            }
            assert_eq!(app.job_toggles.len(), n as usize);
        }

        // Inline terminals use the keyboard and never expose click targets.
        app.fullscreen = false;
        let earlier = format!("earlier {count}");
        let inline = app.inline_document(48, 40);
        assert!(
            inline
                .iter()
                .any(|line| line.to_string().contains(&earlier))
        );
        assert!(app.view.job_rows.is_empty());
        for expanded in [true, false] {
            app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
            let inline = app.inline_document(48, 40);
            assert_eq!(
                inline
                    .iter()
                    .any(|line| line.to_string().contains(&earlier)),
                expanded
            );
        }
    }
}

#[test]
fn background_job_preview_is_one_safe_row_even_on_a_narrow_terminal() {
    let mut app = super::tests::attached();
    app.fullscreen = true;
    app.tools = false;
    let preview = format!(
        "\x1b]52;c;hidden\x07\x1b[31mCompiling\x1b[0m {}",
        "界".repeat(80)
    );
    mailbox(
        &mut app,
        MailboxSummary {
            jobs: vec![BackgroundJob {
                id: JobId::new(),
                label: "cargo build".into(),
                started_at: 1,
                last_line: Some(preview),
                recent_lines: vec![],
            }],
            ..Default::default()
        },
    );
    let rows = screen_at(&mut app, 36, 40);
    let header = row(&rows, "Background: cargo build");
    assert_eq!(row(&rows, "↳ Compiling"), header + 1);
    assert!(rows[header + 1].ends_with('…'));
    assert_eq!(rows.iter().filter(|line| line.contains('界')).count(), 1);
    assert!(!rows.join("\n").contains("hidden"));
}

#[test]
fn sent_then_read_by_wording() {
    let mut app = super::tests::attached();
    let mut sent = line(MailKind::Update, "A chat", "Builder", "Use the new API.");
    sent.origin = AgentMailOrigin::User;
    mailbox(
        &mut app,
        MailboxSummary {
            sent: vec![sent.clone()],
            ..MailboxSummary::default()
        },
    );
    let waiting = screen(&mut app);
    row(&waiting, "Sent to Builder: Use the new API.");
    sent.read = true;
    mailbox(
        &mut app,
        MailboxSummary {
            sent: vec![sent],
            ..MailboxSummary::default()
        },
    );
    let read = screen(&mut app);
    row(&read, "Read by Builder: Use the new API.");
    assert!(!read.iter().any(|row| row.contains("Sent to Builder")));
    // A summary for another chat changes nothing here.
    app.update(Update::MailboxSummary {
        session_id: SessionId::new(),
        summary: None,
    });
    row(&screen(&mut app), "Read by Builder: Use the new API.");
}

#[test]
fn mail_a_cancelled_agent_never_read_is_not_delivered() {
    let mut app = super::tests::attached();
    let mut sent = line(MailKind::Update, "A chat", "Builder", "Use the new API.");
    sent.origin = AgentMailOrigin::User;
    sent.undelivered = Some(UndeliveredCause::Cancelled);
    mailbox(
        &mut app,
        MailboxSummary {
            sent: vec![sent],
            ..MailboxSummary::default()
        },
    );
    let shown = screen(&mut app);
    row(
        &shown,
        "Not delivered to Builder (cancelled): Use the new API.",
    );
    assert!(!shown.iter().any(|row| row.contains("Sent to Builder")));
    assert_eq!(
        crate::agent_lines::state_label(&MailState::Undelivered {
            cause: UndeliveredCause::Deleted
        }),
        "not delivered: recipient deleted"
    );
}

#[test]
fn resume_rows_show_mail_badges() {
    let session = super::tests::attached().session.unwrap();
    let mut app = App {
        launch_cwd: session.cwd.clone().into(),
        ..App::default()
    };
    let mut parent = PickerRow {
        ephemeral: false,
        shell: None,
        session: Session {
            name: "Parent chat".into(),
            ..session
        },
        run: None,
        goal: None,
        first_prompt: None,
        message_count: 4,
        coordination: Default::default(),
    };
    parent.coordination.mail = Some(MailBadges {
        held: 2,
        open_questions: 1,
        deferred: 0,
        mail_turns: 0,
    });
    app.update(Update::Picker(vec![parent]));
    let screen = screen(&mut app);
    let chat = row(&screen, "Parent chat");
    assert!(
        screen[chat].contains("2 held messages · 1 open question · /project with spaces 4 "),
        "{}",
        screen.join("\n")
    );
}

#[test]
fn steering_in_a_chat_with_a_blocked_goal_is_pending_for_the_active_turn() {
    let mut app = super::tests::attached();
    let goal = GoalId::new();
    app.goal = Some(GoalCard {
        id: Some(goal),
        objective: "Finish the project".into(),
        status: GoalStatusKind::Blocked,
        blocked_on: None,
    });
    app.update(Update::Run(Some(super::tests::running(&app))));
    queue(&mut app);
    let (_, items) = app.input_queue.as_mut().unwrap();
    items[0].id = Some(NodeId::new());
    items[0].preview = "Add charts\nthen test\nthen report\nnot visible".into();
    items[1].id = Some(NodeId::new());
    items[1].goal_id = Some(goal);
    let shown = screen(&mut app);
    let heading = row(&shown, "• Queued for the next response");
    assert_eq!(shown[heading + 1].trim(), "↳ Add charts");
    assert_eq!(shown[heading + 2].trim(), "then test");
    assert_eq!(shown[heading + 3].trim(), "then report");
    assert_eq!(shown[heading + 4].trim(), "…");
    assert!(row(&shown, "Queued goal follow-ups") > heading);
    row(&shown, "Shift+Left choose a queued message to edit");
}
