use super::super::tests::attached;
use super::*;
use crate::network::Update;
use quip_types::{
    Appearance, Collapse, ContentBlock, ConversationNode, Message, NodeId, NodePayload, Role,
    ToolSummary,
};
use ratatui::{Terminal, backend::TestBackend};

const PATCH: &str = "--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n-old line\n+new line\n same\n";

/// An attached app that draws edits in the full box, with the `changes` switch
/// off, so they show their diffs.
fn boxed_edits() -> App {
    let mut app = attached();
    app.apply_appearance(Appearance {
        collapse: Collapse {
            changes: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    });
    app
}

/// `count` edits, each answered, with facts saying each has a patch.
fn edits(app: &mut App, count: usize) -> Vec<ToolSummary> {
    let (nodes, summaries) = edit_nodes(app, count);
    app.update(Update::History {
        branch: app.branch.clone().unwrap(),
        nodes,
        older: false,
        summaries: summaries.clone(),
        names: Default::default(),
    });
    summaries
}

/// The nodes of `count` answered edits, two per edit, and their facts.
fn edit_nodes(app: &App, count: usize) -> (Vec<ConversationNode>, Vec<ToolSummary>) {
    let branch = app.branch.clone().unwrap();
    let node = |message| ConversationNode {
        step_ms: None,
        id: NodeId::new(),
        parent: None,
        session_id: branch.session_id,
        branch_id: branch.id,
        created_at: 1,
        payload: NodePayload::Message(message),
    };
    let mut nodes = Vec::new();
    let mut summaries = Vec::new();
    for index in 0..count {
        let call_id = format!("call_{index:02}");
        nodes.push(node(Message {
            content: vec![ContentBlock::ToolCall {
                call_id: call_id.clone(),
                name: "edit".into(),
                arguments: serde_json::json!({"path": format!("file_{index:02}.txt")}),
                item: None,
            }],
            ..Message::text(Role::Assistant, "")
        }));
        nodes.push(node(Message {
            tool_call_id: Some(call_id.clone()),
            ..Message::text(Role::Tool, "Replaced 1 block(s).")
        }));
        summaries.push(ToolSummary {
            call_id,
            tool_id: ToolInvocationId::new(),
            run_id: None,
            name: "edit".into(),
            state: ToolState::Settled,
            is_error: Some(false),
            uncertain: false,
            exit_code: None,
            wall_ms: None,
            lines: None,
            diff: None,
            created: None,
            has_patch: true,
            job: None,
        });
    }
    (nodes, summaries)
}

fn draw(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(usize::from(buffer.area.width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tool IDs of every patch list sent, oldest first.
fn sent(received: &mut mpsc::Receiver<Action>) -> Vec<Vec<ToolInvocationId>> {
    std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|action| match action {
            Action::ToolPatches { tool_ids, .. } => Some(tool_ids),
            _ => None,
        })
        .collect()
}

#[test]
fn an_edit_shows_that_its_diff_is_loading_until_the_patch_arrives() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 1);
    let tool_id = summaries[0].tool_id;
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [vec![tool_id]]);
    let screen = draw(&mut app, 80, 24);
    assert!(screen.contains(" edit file_00.txt"), "{screen}");
    assert!(screen.contains(" Loading diff…"), "{screen}");
    // The same list is not sent again.
    app.sync_patches(&actions);
    assert!(sent(&mut received).is_empty());

    app.update(Update::ToolPatch {
        tool_id,
        view: Some(Arc::new(DiffView::new(PATCH, false, None, None))),
        serial: 1,
    });
    app.sync_patches(&actions);
    let screen = draw(&mut app, 80, 24);
    assert!(!screen.contains("Loading diff"), "{screen}");
    assert!(screen.contains(" -1 old line"), "{screen}");
    assert!(screen.contains(" +1 new line"), "{screen}");
    assert!(screen.contains("  2 same"), "{screen}");
    assert_eq!(sent(&mut received), [Vec::<ToolInvocationId>::new()]);
}

#[test]
fn write_boxes_load_the_saved_diff_and_keep_legacy_overwrites_as_text() {
    for (created, patch) in [
        (true, Some("@@ -0,0 +1,1 @@\n+new line\n")),
        (false, Some(PATCH)),
        (false, None),
    ] {
        let mut app = attached();
        app.apply_appearance(Appearance::default());
        app.fullscreen = true;
        let (actions, mut received) = mpsc::channel(16);
        let (mut nodes, mut summaries) = edit_nodes(&app, 1);
        let NodePayload::Message(message) = &mut nodes[0].payload else {
            unreachable!()
        };
        let ContentBlock::ToolCall {
            name, arguments, ..
        } = &mut message.content[0]
        else {
            unreachable!()
        };
        *name = "write".into();
        *arguments = serde_json::json!({"path":"missing.txt", "content":"new line\n"});
        let summary = &mut summaries[0];
        summary.name = "write".into();
        summary.created = Some(created);
        summary.has_patch = patch.is_some();
        summary.diff = patch.map(quip_types::DiffStat::of_patch);
        let tool_id = summary.tool_id;
        let row = Item::Row {
            node: nodes[0].id,
            section: 0,
        };
        app.update(Update::History {
            branch: app.branch.clone().unwrap(),
            nodes,
            older: false,
            summaries,
            names: Default::default(),
        });
        let collapsed = draw(&mut app, 80, 24);
        let verb = if created { "Created" } else { "Wrote" };
        assert!(
            collapsed.contains(&format!("{verb} missing.txt")),
            "{collapsed}"
        );
        if patch.is_some() {
            let counts = if created { "+1 -0" } else { "+1 -1" };
            assert!(collapsed.contains(counts), "{collapsed}");
        }
        assert!(app.transcript.edits().is_empty());
        app.change_display(Change::Item(row));
        draw(&mut app, 80, 24);
        app.sync_patches(&actions);
        let requests = sent(&mut received);
        if let Some(patch) = patch {
            assert_eq!(requests, [vec![tool_id]]);
            let screen = draw(&mut app, 80, 24);
            assert!(
                screen.contains("Loading diff…") && !screen.contains("new line"),
                "{screen}"
            );
            app.update(Update::ToolPatch {
                tool_id,
                view: Some(Arc::new(DiffView::new(patch, false, None, None))),
                serial: 1,
            });
            app.sync_patches(&actions);
        } else {
            assert!(requests.iter().all(Vec::is_empty));
        }
        let screen = draw(&mut app, 80, 24);
        assert!(screen.contains(" write missing.txt"), "{screen}");
        assert_eq!(screen.matches("new line").count(), 1, "{screen}");
        assert_eq!(screen.contains("+1 new line"), patch.is_some(), "{screen}");
        assert_eq!(
            screen.contains("-1 old line"),
            patch.is_some() && !created,
            "{screen}"
        );
    }
}

/// The worker's patch task, one request at a time: it takes the latest list
/// and answers the first patch it has not answered since the terminal last
/// took one in. The terminal syncs after each answer, as after every update,
/// and draws after every fourth. Returns how often each patch was fetched.
fn serve(
    app: &mut App,
    actions: &mpsc::Sender<Action>,
    received: &mut mpsc::Receiver<Action>,
    answer: impl Fn(ToolInvocationId) -> Arc<DiffView>,
) -> HashMap<ToolInvocationId, usize> {
    let (mut list, mut answered, mut serial) = (Vec::new(), HashMap::new(), 0);
    let mut fetched = HashMap::new();
    for _ in 0..200 {
        while let Ok(action) = received.try_recv() {
            if let Action::ToolPatches { tool_ids, seen, .. } = action {
                answered.retain(|id, answer| *answer > seen && tool_ids.contains(id));
                list = tool_ids;
            }
        }
        let Some(&tool_id) = list.iter().find(|id| !answered.contains_key(*id)) else {
            return fetched;
        };
        serial += 1;
        answered.insert(tool_id, serial);
        *fetched.entry(tool_id).or_default() += 1;
        app.update(Update::ToolPatch {
            tool_id,
            view: Some(answer(tool_id)),
            serial,
        });
        app.sync_patches(actions);
        if serial % 4 == 0 {
            draw(app, 80, 24);
            app.sync_patches(actions);
        }
    }
    panic!("the patches were never all fetched: {fetched:?}");
}

/// Large diffs fill the cache before the window is fetched. The newest
/// edits, on screen, are never dropped and never fetched again, and the
/// rest of the window is asked for only while the cache has room, so each
/// patch is fetched at most once.
#[test]
fn a_window_of_large_diffs_is_fetched_once_and_keeps_the_edits_on_screen() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(64);
    let summaries = edits(&mut app, 30);
    let line = format!("-{}\n", "x".repeat(600));
    let large = Arc::new(DiffView::new(
        &format!("@@ -1,1000 +1,0 @@\n{}", line.repeat(1000)),
        false,
        None,
        None,
    ));
    let small = Arc::new(DiffView::new(PATCH, false, None, None));
    let newest = [summaries[28].tool_id, summaries[29].tool_id];
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let fetched = serve(&mut app, &actions, &mut received, |tool_id| {
        if newest.contains(&tool_id) {
            small.clone()
        } else {
            large.clone()
        }
    });
    assert!(fetched.values().all(|count| *count == 1), "{fetched:?}");
    let fits = MAX_PATCH_CACHE_BYTES / large.bytes();
    assert!(fetched.len() <= 2 + fits + 2, "{} fetched", fetched.len());
    for tool_id in newest {
        assert!(matches!(app.patches.get(tool_id), Some(Some(_))));
    }
    // The cache keeps the newest edits of the window.
    let kept = summaries
        .iter()
        .rev()
        .take_while(|summary| app.patches.get(summary.tool_id).is_some())
        .count();
    assert!(kept >= fits, "{kept} of the newest kept, {fits} fit");
    assert!(app.patches.bytes() <= MAX_PATCH_CACHE_BYTES);
    let screen = draw(&mut app, 80, 24);
    assert!(!screen.contains("Loading diff"), "{screen}");
    assert!(screen.contains("edit file_29.txt"), "{screen}");
}

/// A patch the terminal took in, dropped from its cache and listed again is
/// sent with the serial of that answer, so the patch task asks for it again
/// even if it never saw a list without it.
#[test]
fn a_list_carries_the_serial_of_the_last_patch_taken_in() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 1);
    let tool_id = summaries[0].tool_id;
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let seen = |received: &mut mpsc::Receiver<Action>| {
        std::iter::from_fn(|| received.try_recv().ok())
            .filter_map(|action| match action {
                Action::ToolPatches { tool_ids, seen, .. } => Some((tool_ids, seen)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(seen(&mut received), [(vec![tool_id], 0)]);
    app.update(Update::ToolPatch {
        tool_id,
        view: Some(Arc::new(DiffView::new(PATCH, false, None, None))),
        serial: 7,
    });
    app.sync_patches(&actions);
    assert_eq!(seen(&mut received), [(Vec::new(), 7)]);
    // Dropped and on screen: asked for again, after answer 7.
    app.patches.cache.clear();
    app.patches.bytes = 0;
    app.sync_patches(&actions);
    assert_eq!(seen(&mut received), [(vec![tool_id], 7)]);
}

#[test]
fn edits_on_screen_are_asked_for_first_then_the_rest_of_the_window_newest_first() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 30);
    let ids = summaries
        .iter()
        .map(|summary| summary.tool_id)
        .collect::<Vec<_>>();
    // At the end of the chat the newest edits are on screen.
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let lists = sent(&mut received);
    let newest_first = ids.iter().rev().copied().collect::<Vec<_>>();
    assert_eq!(lists, std::slice::from_ref(&newest_first));

    // Scrolled to the top, the oldest edits come first.
    app.scroll.scroll_to_start();
    let screen = draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let list = sent(&mut received).pop().expect("a new list");
    let shown = ids
        .iter()
        .enumerate()
        .filter(|(index, _)| screen.contains(&format!("edit file_{index:02}.txt")))
        .map(|(_, id)| *id)
        .collect::<Vec<_>>();
    assert!(!shown.is_empty() && shown.len() < 30, "{screen}");
    let on_screen = shown.iter().rev().copied().collect::<Vec<_>>();
    assert_eq!(list[..on_screen.len()], on_screen[..]);
    let rest = newest_first
        .iter()
        .filter(|id| !shown.contains(id))
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(list[on_screen.len()..], rest[..]);
}

#[test]
fn the_cache_stays_under_its_bound_and_asks_again_only_for_evicted_edits_on_screen() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 30);
    // Each patch is about 600 KiB once converted.
    let line = format!("-{}\n", "x".repeat(600));
    let patch = format!("@@ -1,1000 +1,0 @@\n{}", line.repeat(1000));
    let large = DiffView::new(&patch, false, None, None);
    assert!(large.bytes() > 512 * 1024, "{}", large.bytes());
    let large = Arc::new(large);
    for summary in &summaries {
        app.update(Update::ToolPatch {
            tool_id: summary.tool_id,
            view: Some(large.clone()),
            serial: 0,
        });
        assert!(app.patches.bytes() <= MAX_PATCH_CACHE_BYTES);
    }
    assert!(app.patches.bytes() > MAX_PATCH_CACHE_BYTES / 2);
    // The oldest were evicted. Smaller patches for the rest keep the
    // transcript short enough to scroll through.
    let evicted = summaries
        .iter()
        .filter(|summary| app.patches.evicted.contains(&summary.tool_id))
        .map(|summary| summary.tool_id)
        .collect::<Vec<_>>();
    assert_eq!(evicted.len(), 30 - MAX_PATCH_CACHE_BYTES / large.bytes());
    assert!(evicted.contains(&summaries[0].tool_id));
    let small = Arc::new(DiffView::new(PATCH, false, None, None));
    for summary in &summaries[evicted.len()..] {
        app.update(Update::ToolPatch {
            tool_id: summary.tool_id,
            view: Some(small.clone()),
            serial: 0,
        });
    }
    // Off screen, evicted patches are not asked for.
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let list = sent(&mut received).pop().expect("a list");
    assert!(list.is_empty(), "{list:?}");
    // Scrolled into view, they are.
    app.scroll.scroll_to_start();
    let screen = draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let list = sent(&mut received).pop().expect("a list");
    assert!(list.contains(&summaries[0].tool_id), "{screen}");
    assert!(list.iter().all(|tool_id| evicted.contains(tool_id)));
    assert!(screen.contains("Loading diff…"), "{screen}");
}

#[test]
fn a_daemon_too_old_for_patches_shows_that_diffs_are_unavailable() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    edits(&mut app, 1);
    app.update(Update::ToolPatchSupport(false));
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [Vec::<ToolInvocationId>::new()]);
    let screen = draw(&mut app, 100, 24);
    assert!(
        screen.contains(" Diff unavailable from this daemon; quip restart to update"),
        "{screen}"
    );
    // Without facts, an edit cannot be fetched either.
    app.tool_summaries.clear();
    app.sync_patches(&actions);
    assert!(draw(&mut app, 100, 24).contains("Diff unavailable"));

    // A newer daemon after a reconnection.
    app.update(Update::History {
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        older: false,
        summaries: Vec::new(),
        names: Default::default(),
    });
    let summaries = edits(&mut app, 1);
    app.update(Update::ToolPatchSupport(true));
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received).pop(), Some(vec![summaries[0].tool_id]));
    assert!(draw(&mut app, 80, 24).contains("Loading diff…"));
}

#[test]
fn a_patch_the_daemon_could_not_send_says_so_until_it_may_be_asked_again() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 1);
    let tool_id = summaries[0].tool_id;
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [vec![tool_id]]);
    app.update(Update::ToolPatchFailed(tool_id));
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [Vec::<ToolInvocationId>::new()]);
    let screen = draw(&mut app, 80, 24);
    assert!(
        screen.contains(" Diff unavailable: the daemon could not send it"),
        "{screen}"
    );
    assert!(!screen.contains("Loading diff"), "{screen}");
    // The worker reconnected.
    app.update(Update::ToolPatchSupport(true));
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [vec![tool_id]]);
    assert!(draw(&mut app, 80, 24).contains("Loading diff…"));
}

#[test]
fn failed_and_unsettled_edits_and_other_tools_ask_for_nothing() {
    let mut app = boxed_edits();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let mut summaries = edits(&mut app, 3);
    summaries[0].has_patch = false;
    summaries[1].is_error = Some(true);
    summaries[2].state = ToolState::Started;
    app.update(Update::ToolSummaries(summaries));
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [Vec::<ToolInvocationId>::new()]);
    assert!(!draw(&mut app, 80, 24).contains("Loading diff"));
}

#[test]
fn edits_on_change_rows_ask_for_no_patch_until_they_show_their_box() {
    let mut app = attached();
    app.fullscreen = true;
    let (actions, mut received) = mpsc::channel(16);
    let summaries = edits(&mut app, 2);
    let screen = draw(&mut app, 80, 24);
    assert!(screen.contains(" Edited file_00.txt"), "{screen}");
    assert!(!screen.contains("Loading diff"), "{screen}");
    app.sync_patches(&actions);
    assert_eq!(sent(&mut received), [Vec::<ToolInvocationId>::new()]);
    // Ctrl+O shows every box, and with it the diffs, newest first.
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('o'),
            crossterm::event::KeyModifiers::CONTROL,
        ),
        &actions,
    );
    draw(&mut app, 80, 24);
    app.sync_patches(&actions);
    let lists = sent(&mut received);
    assert_eq!(
        lists.last().map(Vec::len),
        Some(2),
        "{lists:?} for {:?}",
        summaries
            .iter()
            .map(|summary| summary.tool_id)
            .collect::<Vec<_>>()
    );
}

/// TX-12/TX-16 (design 3.13): in regular mode, Ctrl+O waits at most two
/// seconds for the patches of the boxes it shows. Patches that miss the
/// deadline show `Loading diff…` and are held until all of them are in, so
/// they take at most one more full reprint, however they arrive. After
/// every draw the terminal shows the document.
#[test]
fn late_patches_take_at_most_one_more_reprint_in_regular_mode() {
    use crate::{
        app::render::Clock,
        terminal::{InlinePlan, model::Replay},
    };
    let (width, height) = (80, 24);
    let mut app = attached();
    app.clock = Clock::Fixed {
        since_start: Duration::ZERO,
        now_ms: 0,
    };
    let (actions, mut received) = mpsc::channel(64);
    // The oldest edits' boxes are above the screen.
    let summaries = edits(&mut app, 20);
    let ids: Vec<ToolInvocationId> = summaries.iter().map(|summary| summary.tool_id).collect();
    let mut replay = Replay::new(width, height);
    let mut fulls = 0;
    let mut draw = |app: &mut App, fulls: &mut usize| {
        app.poll_prefetch();
        let lines = app.inline_document(width, height);
        let plan = replay.draw(lines.clone());
        app.inline_drawn(width, lines.len() - replay.rows_on_screen());
        replay
            .check(&lines)
            .expect("the terminal shows the document");
        app.sync_patches(&actions);
        *fulls += usize::from(plan == InlinePlan::Full);
        lines
            .iter()
            .filter(|line| line.to_string().contains("Loading diff"))
            .count()
    };
    let answer = |app: &mut App, tool_id, serial| {
        app.update(Update::ToolPatch {
            tool_id,
            view: Some(Arc::new(DiffView::new(PATCH, false, None, None))),
            serial,
        });
        app.poll_prefetch();
        app.sync_patches(&actions);
    };
    draw(&mut app, &mut fulls);
    sent(&mut received);
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('o'),
            crossterm::event::KeyModifiers::CONTROL,
        ),
        &actions,
    );
    assert_eq!(draw(&mut app, &mut fulls), 0, "nothing changes yet");
    // The waiting change's patches are asked for first, newest first.
    let lists = sent(&mut received);
    let newest: Vec<_> = ids.iter().rev().copied().collect();
    assert_eq!(lists.last(), Some(&newest), "{lists:?}");
    answer(&mut app, ids[19], 1);
    answer(&mut app, ids[18], 2);
    assert!(app.prefetch.is_some(), "the change waits for the rest");
    app.clock = Clock::Fixed {
        since_start: PREFETCH_DEADLINE + Duration::from_millis(100),
        now_ms: 0,
    };
    assert_eq!(draw(&mut app, &mut fulls), 18);
    assert!(app.prefetch.is_none());
    assert_eq!(fulls, 1, "the change itself");

    // A late patch shows nothing yet; the last of them shows them all.
    answer(&mut app, ids[0], 3);
    assert_eq!(draw(&mut app, &mut fulls), 18);
    assert_eq!(fulls, 1);
    for (serial, &tool_id) in ids[1..18].iter().enumerate() {
        answer(&mut app, tool_id, 4 + serial as u64);
        if serial % 5 == 0 {
            draw(&mut app, &mut fulls);
        }
    }
    assert_eq!(draw(&mut app, &mut fulls), 0);
    assert_eq!(fulls, 2, "one more for the late patches");
    draw(&mut app, &mut fulls);
    assert_eq!(fulls, 2);
}

/// A regular-mode terminal: the app's document drawn into a replayed
/// terminal after each change, as the app's loop does.
struct Regular {
    width: u16,
    height: u16,
    replay: crate::terminal::model::Replay,
    actions: mpsc::Sender<Action>,
    received: mpsc::Receiver<Action>,
    /// The latest patch list sent, and the patches answered from it.
    list: Vec<ToolInvocationId>,
    answered: HashSet<ToolInvocationId>,
    serial: u64,
}

impl Regular {
    fn new(app: &mut App) -> Self {
        app.clock = crate::app::render::Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: 0,
        };
        let (actions, received) = mpsc::channel(256);
        let (width, height) = (80, 24);
        Self {
            width,
            height,
            replay: crate::terminal::model::Replay::new(width, height),
            actions,
            received,
            list: Vec::new(),
            answered: HashSet::new(),
            serial: 0,
        }
    }

    /// Draw a frame and sync the patches. Returns the document's rows.
    fn draw(&mut self, app: &mut App) -> Vec<String> {
        app.poll_prefetch();
        let lines = app.inline_document(self.width, self.height);
        self.replay.draw(lines.clone());
        app.inline_drawn(self.width, lines.len() - self.replay.rows_on_screen());
        self.replay
            .check(&lines)
            .expect("the terminal shows the document");
        app.sync_patches(&self.actions);
        lines.iter().map(ToString::to_string).collect()
    }

    fn ctrl_o(&mut self, app: &mut App) {
        app.key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('o'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
            &self.actions,
        );
    }

    /// Answer every patch the terminal asks for, one at a time as the patch
    /// task does, drawing after each. Returns how many were answered.
    fn serve(
        &mut self,
        app: &mut App,
        answer: impl Fn(ToolInvocationId) -> Arc<DiffView>,
    ) -> usize {
        for _ in 0..200 {
            while let Ok(action) = self.received.try_recv() {
                if let Action::ToolPatches { tool_ids, .. } = action {
                    self.list = tool_ids;
                }
            }
            let Some(&tool_id) = self.list.iter().find(|id| !self.answered.contains(*id)) else {
                return self.answered.len();
            };
            self.answered.insert(tool_id);
            self.serial += 1;
            app.update(Update::ToolPatch {
                tool_id,
                view: Some(answer(tool_id)),
                serial: self.serial,
            });
            self.draw(app);
        }
        panic!("the patches were never all answered");
    }
}

/// Past the deadline the clock reads `PREFETCH_DEADLINE` and a bit more.
fn after_deadline(app: &mut App) {
    app.clock = crate::app::render::Clock::Fixed {
        since_start: PREFETCH_DEADLINE + Duration::from_millis(100),
        now_ms: 0,
    };
}

/// Ctrl+O in regular mode on a window of large diffs that cannot all be
/// cached, with no patch in by the deadline. Once the cache is full the
/// terminal stops asking for the edits off screen, whose patches will then
/// never come, so the late patches that did come are not held for them:
/// the edits on screen show their diffs.
#[test]
fn late_patches_are_not_held_for_edits_no_longer_asked_for() {
    let mut app = attached();
    let mut terminal = Regular::new(&mut app);
    let summaries = edits(&mut app, 30);
    let line = format!("-{}\n", "x".repeat(600));
    let large = Arc::new(DiffView::new(
        &format!("@@ -1,1000 +1,0 @@\n{}", line.repeat(1000)),
        false,
        None,
        None,
    ));
    let small = Arc::new(DiffView::new(PATCH, false, None, None));
    let newest: Vec<ToolInvocationId> = summaries[27..]
        .iter()
        .map(|summary| summary.tool_id)
        .collect();
    terminal.draw(&mut app);
    terminal.ctrl_o(&mut app);
    terminal.draw(&mut app);
    assert!(app.prefetch.is_some(), "the change waits for its patches");
    after_deadline(&mut app);
    terminal.draw(&mut app);
    assert!(app.prefetch.is_none());
    assert_eq!(app.patches.late.len(), 30, "every patch is late");

    let answered = terminal.serve(&mut app, |tool_id| {
        if newest.contains(&tool_id) {
            small.clone()
        } else {
            large.clone()
        }
    });
    assert!(
        answered < 30,
        "the window does not fit: {answered} answered"
    );
    assert!(app.patches.late.is_empty(), "{:?}", app.patches.late);
    let rows = terminal.draw(&mut app);
    let last = rows
        .iter()
        .rposition(|row| row.contains("edit file_29.txt"))
        .expect("the newest edit's box");
    assert!(
        !rows[last..].iter().any(|row| row.contains("Loading diff")),
        "{:#?}",
        &rows[last..]
    );
    assert!(
        rows[last..].iter().any(|row| row.contains(" +1 new line")),
        "{:#?}",
        &rows[last..]
    );
}

/// Ctrl+O in regular mode with no patch in by the deadline, then new
/// history in which the oldest edits left the window. Their patches are no
/// longer asked for and will not come, so the rest show once they are in.
#[test]
fn late_patches_are_not_held_for_edits_that_left_the_window() {
    let mut app = attached();
    let mut terminal = Regular::new(&mut app);
    let (nodes, summaries) = edit_nodes(&app, 20);
    app.update(Update::History {
        branch: app.branch.clone().unwrap(),
        nodes: nodes.clone(),
        older: false,
        summaries: summaries.clone(),
        names: Default::default(),
    });
    terminal.draw(&mut app);
    terminal.ctrl_o(&mut app);
    terminal.draw(&mut app);
    after_deadline(&mut app);
    terminal.draw(&mut app);
    assert_eq!(app.patches.late.len(), 20, "every patch is late");

    // The first five edits leave the window.
    app.update(Update::History {
        branch: app.branch.clone().unwrap(),
        nodes: nodes[10..].to_vec(),
        older: false,
        summaries: summaries[5..].to_vec(),
        names: Default::default(),
    });
    terminal.draw(&mut app);
    let small = Arc::new(DiffView::new(PATCH, false, None, None));
    assert_eq!(terminal.serve(&mut app, |_| small.clone()), 15);
    assert!(app.patches.late.is_empty(), "{:?}", app.patches.late);
    let rows = terminal.draw(&mut app);
    assert!(
        !rows.iter().any(|row| row.contains("Loading diff")),
        "{rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.contains(" +1 new line"))
            .count(),
        15
    );
}

/// In fullscreen there is no scrollback to reprint, so Ctrl+O shows its
/// boxes at once, each with `Loading diff…` until its patch arrives.
#[test]
fn fullscreen_ctrl_o_does_not_wait_for_patches() {
    let mut app = attached();
    app.fullscreen = true;
    let (actions, _received) = mpsc::channel(16);
    edits(&mut app, 2);
    app.key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('o'),
            crossterm::event::KeyModifiers::CONTROL,
        ),
        &actions,
    );
    assert!(app.prefetch.is_none());
    let screen = draw(&mut app, 80, 24);
    assert!(screen.contains("Loading diff"), "{screen}");
}
