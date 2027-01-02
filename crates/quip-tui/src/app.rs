#[cfg(test)]
mod agent_mail_tests;
mod anonymous;
mod attachments;
#[cfg(feature = "bench")]
pub mod bench;
#[cfg(test)]
mod chat_flags_tests;
mod close;
mod collate;
mod compaction;
pub(crate) mod completion;
mod connection;
mod debug;
mod delete;
mod dialog;
mod directory;
mod engine;
mod environment;
mod extensions;
mod focus;
mod frame_trace;
mod fresh;
mod gent;
mod git;
mod goal_commands;
#[cfg(test)]
mod golden;
mod images;
mod input;
mod interrupt;
mod keyboard;
#[cfg(test)]
pub(crate) use keyboard::read_after_cancelled_wait;
#[cfg(test)]
mod links_tests;
pub(crate) mod listing;
mod live_agents;
mod login;
mod mcp;
mod media;
mod memory_migration;
mod models;
mod observer;
mod patches;
mod permissions;
mod picker;
mod preferences;
mod probe;
#[cfg(any(test, feature = "native-secrets"))]
mod protected;
#[cfg(test)]
pub(crate) use protected::{ConsentSurface, fixture_entry};
#[path = "app/protected/destination.rs"]
mod destination;
#[path = "app/protected/public.rs"]
mod public_input;
pub(crate) mod queued_draft;
pub(crate) mod reload;
pub(crate) mod render;
mod retry;
mod saved;
mod schedule;
mod scroll;
mod search;
mod selection;
mod service;
mod settings;
pub use settings::immediate::is_immediate_preference;
mod shell;
mod step_time;
mod steps;
mod stream;
mod supersede;
mod timers;
mod title;
mod totals;
mod transfer;
mod tree;
mod trust;
mod update_notes;
pub(crate) mod upgrade;

use crate::{
    Launch, LaunchMode, TerminalMode, TuiError, agents,
    editor::{Editor, MAX_INPUT_BYTES, QueuedText},
    external_editor, goal,
    keymap::{Action as KeyAction, Keymap, Platform},
    network::{self, Action, PickerRow, Update},
    palette::Probe,
    presentation,
    terminal::TerminalGuard,
    terminal_caps::{self, TerminalCapabilities},
    theme::{
        controller::{self, ThemeController},
        registry::Registry,
    },
    transcript::{Transcript, TranscriptTheme, safe_text},
};
use crossterm::event::{Event, KeyEventKind, MouseEventKind};
#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};
use frame_trace::Cause;
use quip_runtime::{RuntimePaths, prompt::UserPrompt};
use quip_types::*;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    sync::mpsc,
};

/// Transcript rows per mouse wheel event.
const WHEEL_ROWS: isize = 3;
const COUNTING_CHAT: &str = "Reading chat statistics…";
const CANCELLING_PROBE: &str = "Cancelling the hardware probe…";
const PROBE_NOT_SENT: &str = "Probe request not sent. Try again shortly.";
const CANCEL_NOT_SENT: &str = "Probe cancellation not sent. Check /probe status and try again.";
/// Image headers the worker reads per request, each at most 64 KiB.
const IMAGE_READS_PER_BATCH: usize = 8;

pub(crate) async fn run(
    paths: RuntimePaths,
    launch: Launch,
    requested_mode: Option<TerminalMode>,
    mut options: crate::ClientOptions,
) -> Result<(), TuiError> {
    // Ends the trace, if QUIP_PERF_TRACE started one, however the client exits.
    let _trace = quip_runtime::perf_trace::start("tui");
    // Leaving an anonymous chat starts with fresh channels and a fresh
    // editor. No old worker, delayed upload or terminal history can reach
    // the next chat. Retain launch preferences, never the launch prompt.
    let mut launch = launch;
    if let Some(drafts) = &options.drafts {
        launch.setup = drafts.restored_setup(paths.is_remote())?;
    }
    let mut setup = launch.setup.clone();
    setup.initial_id = None;
    setup.name = None;
    let ephemeral = matches!(
        launch.mode,
        LaunchMode::New {
            ephemeral: true,
            ..
        }
    );
    loop {
        let mut outcome = Box::pin(run_client(
            paths.clone(),
            launch,
            requested_mode,
            &mut options,
            keyboard::Mode::Standard,
            #[cfg(any(test, feature = "native-secrets"))]
            None,
        ))
        .await;
        if let Err(TuiError::Reopen(change)) = &mut outcome {
            change.drafts.keep_limits(&setup, paths.is_remote());
        }
        let Some(mut mode) = outcome? else {
            return Ok(());
        };
        if let LaunchMode::New {
            ephemeral: private, ..
        } = &mut mode
        {
            *private = ephemeral;
        }
        launch = Launch {
            mode,
            setup: setup.clone(),
            warnings: Vec::new(),
        };
    }
}

/// The daemon default can describe a new chat. A saved chat has its own
/// model, effort and window, and launch flags can override all three.
/// Wait for the bound chat's model in those cases. This also removes a
/// round trip before the terminal can accept input on resume.
pub(crate) async fn startup_profile(
    client: &mut quip_runtime::Client,
    launch: &Launch,
) -> Option<DisplayProfile> {
    if !matches!(launch.mode, LaunchMode::New { .. }) || launch.setup.models != Default::default() {
        return None;
    }
    match tokio::time::timeout(
        Duration::from_millis(250),
        client.request(ClientAction::GetDisplayProfile),
    )
    .await
    {
        Ok(Ok(ServerResult::DisplayProfile(profile))) => profile,
        _ => None,
    }
}

/// Open a saved local root chat with the exclusive foreground reader.
/// The installed daemon must verify the client on both connections. A
/// fresh F10 after the verified offer enables review, then each turn
/// requires its own confirmation on the same terminal.
#[cfg(feature = "native-secrets")]
pub async fn run_native_secrets(
    paths: RuntimePaths,
    root: SessionId,
    branch: BranchId,
    mut options: crate::ClientOptions,
) -> Result<(), TuiError> {
    if !cfg!(any(target_os = "linux", target_os = "macos"))
        || paths.is_remote()
        || *paths.launch != LaunchResources::default()
        || root.0.is_nil()
        || branch.0.is_nil()
        || !options.registered_client
        || options.source.is_none()
        || options.drafts.is_some()
        || options.login.is_some()
        || options.connect_command.is_some()
        || options.gpus.is_some()
        || options.remote_refresh.is_some()
        || options.update_status.is_some()
        || [
            quip_runtime::TOOL_PROCESS_VARIABLE,
            "SSH_CLIENT",
            "SSH_CONNECTION",
            "SSH_TTY",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return Err(TuiError::Message(
            "Secret review requires an installed local client and a saved root chat.".into(),
        ));
    }
    crate::terminal::foreground::require_local_display().await?;
    // Never reopen this reader via an update or carry a draft across it.
    options.updated_client = None;
    options.manual_update = None;
    let launch = LaunchMode::Resume {
        session: Some(root),
        initial_prompt: None,
    };
    let next = Box::pin(run_client(
        paths,
        launch.into(),
        Some(TerminalMode::Fullscreen),
        &mut options,
        keyboard::Mode::Protected,
        Some(protected::LaunchReview {
            root,
            branch,
            target: protected::Endpoint::Commands,
        }),
    ))
    .await?;
    if next.is_some() {
        return Err(TuiError::Message(
            "Secret review ended after the chat changed.".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn run_protected(paths: RuntimePaths, root: SessionId) -> Result<(), TuiError> {
    run_fixture(paths, root, None).await
}

#[cfg(test)]
pub(crate) async fn run_review(
    paths: RuntimePaths,
    root: SessionId,
    branch: BranchId,
    stream: tokio::io::DuplexStream,
) -> Result<(), TuiError> {
    run_fixture(
        paths,
        root,
        Some(protected::LaunchReview {
            root,
            branch,
            target: protected::Endpoint::Workflow(stream),
        }),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_native(
    paths: RuntimePaths,
    root: SessionId,
    branch: BranchId,
) -> Result<(), TuiError> {
    run_fixture(
        paths,
        root,
        Some(protected::LaunchReview {
            root,
            branch,
            target: protected::Endpoint::Commands,
        }),
    )
    .await
}

#[cfg(test)]
async fn run_fixture(
    paths: RuntimePaths,
    root: SessionId,
    review: Option<protected::LaunchReview>,
) -> Result<(), TuiError> {
    let launch = LaunchMode::Resume {
        session: Some(root),
        initial_prompt: None,
    };
    let result = Box::pin(run_client(
        paths,
        launch.into(),
        Some(TerminalMode::Fullscreen),
        &mut crate::ClientOptions::default(),
        if review.is_some() {
            keyboard::Mode::Protected
        } else {
            keyboard::Mode::CaptureFixture
        },
        review,
    ))
    .await?;
    assert!(result.is_none());
    Ok(())
}

async fn run_client(
    paths: RuntimePaths,
    launch: Launch,
    requested_mode: Option<TerminalMode>,
    options: &mut crate::ClientOptions,
    keyboard: keyboard::Mode,
    #[cfg(any(test, feature = "native-secrets"))] review: Option<protected::LaunchReview>,
) -> Result<Option<LaunchMode>, TuiError> {
    use keyboard::Incoming;
    let settings_source = options.source.clone().filter(|_| !paths.is_remote());
    let presentation = options.presentation.clone();
    let login = options.login.as_ref();
    let remote_gpus = options.gpus.clone();
    let mut upgrade = upgrade::Pending::default();
    // An update or restart of the user service leaves no daemon for a
    // while; the chat waits for the next one, saying what it waits for,
    // before the terminal changes.
    let mut client = quip_runtime::daemon_state::connect_waiting(&paths, |state| {
        eprintln!("quip: {}…", state.label());
    })
    .await
    .map_err(|error| network::binding::launch_unavailable(&paths, *error))?;
    let profile = startup_profile(&mut client, &launch).await;
    let directory_question =
        !paths.is_remote() && network::asks_at_launch(&mut client, &launch.mode).await;
    drop(client);
    let ephemeral = matches!(
        launch.mode,
        LaunchMode::New {
            ephemeral: true,
            ..
        }
    );
    let standalone_picker = matches!(launch.mode, LaunchMode::Resume { session: None, .. });
    // Read the settings before the terminal changes: `[ui].tui_mode` picks
    // the layout when the command line names none.
    let startup_settings = settings_source.as_deref().map(|source| source.open(&paths));
    let update_notes = options
        .update_notes
        .clone()
        .and_then(update_notes::Notes::load);
    let mut terminal_mode = preferences::startup_layout(requested_mode, startup_settings.as_ref());
    let mut layout = if standalone_picker || directory_question {
        TerminalMode::Regular
    } else {
        terminal_mode
    };
    let mut interrupts = signal(SignalKind::interrupt())?;
    let mut suspends = signal(SignalKind::from_raw(rustix::process::Signal::TSTP.as_raw()))?;
    let mut terminal = TerminalGuard::enter(layout)?;
    let (actions, action_rx) = mpsc::channel(16);
    let (updates, mut update_rx) = mpsc::channel(8);
    let rebind = options.drafts.as_ref().and_then(crate::Drafts::session);
    let opening_resume = upgrade::opening_resume(&launch, rebind);
    let mut preview_update = upgrade::Preview::new(
        &launch.setup,
        options.registered_client && options.updated_client.is_some() && !paths.is_remote(),
    );
    #[cfg(any(test, feature = "native-secrets"))]
    let (pin, binding) = if review.is_some() {
        let (send, receive) = tokio::sync::oneshot::channel();
        (Some(send), Some(receive))
    } else {
        (None, None)
    };
    let (opening, work) = network::prepare(
        paths.clone(),
        launch,
        rebind,
        options.connect_command.clone(),
        action_rx,
        updates,
        #[cfg(any(test, feature = "native-secrets"))]
        pin,
    );
    let worker = tokio::spawn(work);
    struct Worker(tokio::task::JoinHandle<()>);
    impl Drop for Worker {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut worker = Worker(worker);
    let mut update_status = options.update_status.take();
    let mut app = App {
        ephemeral,
        opening_resume,
        update_notes,
        manual_update: options.manual_update.clone(),
        service_notice: update_status.as_mut().and_then(|rx| {
            rx.borrow_and_update()
                .clone()
                .map(network::ServiceNotice::Connection)
        }),
        fresh: fresh::State::launch(opening),
        show_default_model: profile.is_some(),
        profile,
        probe: probe::Probe::new(Some(&paths.state)),
        remote_gpus,
        remote_settings: options.remote_settings.clone(),
        ssh_keybindings: login.map(|ssh| ssh.keybindings_dir.clone()),
        ssh_tip: !paths.is_remote()
            && ["SSH_TTY", "SSH_CLIENT", "SSH_CONNECTION"]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty())),
        paths: Some(paths),
        settings_source,
        picker_all: standalone_picker,
        screen: if standalone_picker {
            Screen::Picker
        } else {
            Screen::Chat
        },
        // Nothing is drawn before the question.
        directory_startup: directory_question,
        ..App::default()
    };
    app.fullscreen = layout == TerminalMode::Fullscreen;
    // Key bindings, display preferences and the theme apply before the first frame, including
    // on resume. A file theme shows at once; the system theme is solved when the terminal
    // reports its colors.
    let platform = Platform::detect();
    app.set_keymap(Keymap::defaults(platform));
    // The settings read before the terminal changed name the theme and the saved
    // `theme_paths`; settings that cannot be read load the theme directories and flags only.
    let saved = startup_settings
        .as_ref()
        .and_then(|settings| settings.as_ref().ok());
    let loaded = app.paths.as_ref().map(|paths| {
        presentation::load(
            presentation::Directories::new(paths, app.ssh_keybindings.as_deref()),
            saved,
            &presentation,
            platform,
            &[],
        )
    });
    let setting = saved.and_then(|snapshot| snapshot.draft.appearance.theme.clone());
    let mut registry = Registry::default();
    if let Some(loaded) = loaded {
        app.client_resources = reload::presentation_resources(&loaded);
        app.apply_keybindings(loaded.keybindings);
        registry = loaded.themes;
        app.theme_paths = loaded.theme_paths;
    }
    if let Some(snapshot) = startup_settings {
        app.apply_startup_settings(snapshot);
    }
    app.refresh_security();
    app.theme = ThemeController::new(
        registry,
        setting,
        presentation.use_theme.clone(),
        std::env::var("COLORFGBG").ok(),
    );
    // `/reload` reads the theme files again with the same flags.
    app.presentation = presentation;
    // What the terminal can show, from its environment and `[ui.terminal]`, before the first
    // frame and the first theme. tmux is not asked here: only links depend on its answer, and
    // `App::capabilities` asks it when they are first needed.
    app.detect_terminal(terminal_caps::Detector::current());
    app.measure_cells();
    // Initialize the ordinary decoder before probing. The private
    // reader owns stdin exclusively and never uses the standard decoder.
    let mut events = keyboard.open(&mut app)?;
    let remote = app.paths.as_ref().is_some_and(RuntimePaths::is_remote);
    let (mut probe, mut query_on_attach) = if events.standard() {
        crate::terminal::events::input_ready()?;
        app.start_palette(options.drafts.as_ref(), remote)
    } else {
        (Probe::restored(), false)
    };
    app.apply_theme();
    #[cfg(any(test, feature = "native-secrets"))]
    if let (keyboard::Events::Protected(source, _), Some(start)) = (&mut events, review) {
        match &start.target {
            protected::Endpoint::Commands => app.protected.start_native(),
            #[cfg(test)]
            protected::Endpoint::Workflow(_) => {}
        }
        source.launch(start);
        source.expect_binding(binding.expect("the review was requested"));
    }
    #[cfg(any(test, feature = "native-secrets"))]
    let mut held_update = None;
    let mut schedule = schedule::Schedule::default();
    let mut title_at = None;
    let mut expiry = tokio::time::interval(Duration::from_secs(1));
    expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut git_tick = tokio::time::interval(git::WATCH_INTERVAL);
    git_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut theme_watch = tokio::time::interval(controller::WATCH_INTERVAL);
    theme_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut theme_read: Option<tokio::task::JoinHandle<controller::Reloaded>> = None;
    // Check for an installed generation independently of source discovery.
    // A working SSH session also needs a fresh compatibility check.
    let observe_installed = if remote {
        options.remote_refresh.is_some()
    } else {
        options.updated_client.is_some()
    };
    let mut installed = tokio::time::interval(Duration::from_secs(5));
    installed.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Saved agent permissions another terminal changed reach this chat's
    // extension commands within a second, also while it is idle.
    let mut settings_watch = tokio::time::interval(Duration::from_secs(1));
    settings_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut model_label = None;
    let mut dirty = true;
    let mut frames = frame_trace::Frames::new(quip_runtime::perf_trace::get());
    let mut paste_read: Option<attachments::Read> = None;
    'ui: loop {
        let previous_hover = app.hover_cell;
        let mut painted = false;
        if events.standard() {
            if let Some(check) = app.gent_check() {
                let mut target = Box::pin(crate::terminal::gent::target()).await.ok();
                if matches!(check, gent::Check::Open(_)) {
                    // Refuse before claiming Open if focus, attachment or
                    // queued input could have changed during the check.
                    drop(events);
                    if target.is_none()
                        || paste_read.is_some()
                        || upgrade.required()
                        || probe.needs_tick()
                        || !crate::terminal::gent::reader_idle()
                        || !update_rx.is_empty()
                    {
                        target = None;
                    }
                    events = keyboard.open(&mut app)?;
                }
                app.gent_checked(check, target, &actions);
                dirty = true;
            }
            preview_update.sync(&app, &actions);
        }
        let next_logo_frame = app.logo_deadline(&mut frames, &mut dirty);
        if app.screen != Screen::Picker {
            app.picker_watch = Default::default();
        }
        let pointer_deadline = app.pointer_deadline();
        let upgrade_at = upgrade.retry_at();
        let gent_at = app.gent.deadline();
        let palette_ready = probe.can_handoff();
        let wait = events.wait(&mut app, &mut schedule, &mut dirty, palette_ready)?;
        let tick_at = wait.tick_at;
        tokio::select! {
            _ = sleep_until(title_at), if title_at.is_some() => {
                let (title, next) = app.title_frame();
                terminal.set_title(title)?;
                title_at = next;
            }
            _ = sleep_until(next_logo_frame), if next_logo_frame.is_some() => {},
            _ = sleep_until(pointer_deadline), if pointer_deadline.is_some() => {
                frames.receive(Cause::Tick, dirty);
                dirty |= app.poll_pointer(Instant::now());
            }
            _ = interrupts.recv() => {
                #[cfg(any(test, feature = "native-secrets"))]
                if let keyboard::Events::Protected(source, _) = &mut events
                    && source.interrupt(&mut app)? {
                    dirty = true;
                    continue;
                }
                if !app.gent.intercept_signal() && app.interrupt_signal(&actions) {
                    break;
                }
                dirty = true;
            }
            _ = suspends.recv() => {
                if app.gent.intercept_signal() {
                    dirty = true;
                } else {
                    app.input.suspend = true;
                }
            }
            insert_single = app.input.menu.wait_for_paths(&app.editor.text()[..app.editor.cursor()]) => {
                frames.receive(Cause::Update, dirty);
                if insert_single {
                    app.complete_selection();
                }
                dirty = true;
            }
            _ = sleep_until(app.input.close_deadline) => {
                if app.input.close_deadline_elapsed() {
                    break;
                }
                frames.receive(Cause::Tick, dirty);
                dirty = true;
            }
            slot = actions.reserve(), if app.needs_close_slot() => {
                // The foreground loop is the only sender. Return this
                // slot for the close path to recheck the pinned target.
                let Ok(permit) = slot else { break };
                drop(permit);
                if app.finish_close(&actions) {
                    break;
                }
                dirty = true;
            }
            result = app.stream.read(), if app.stream.loading() => {
                frames.receive(Cause::Update, dirty);
                app.received_stream(result);
                dirty = true;
            }
            result = app.saved.read(), if app.saved.loading() => {
                frames.receive(Cause::Update, dirty);
                app.received_saved(result);
                dirty = true;
            }
            result = async { paste_read.as_mut().expect("active paste").future.as_mut().await }, if paste_read.is_some() => {
                frames.receive(Cause::Paste, dirty);
                let read = paste_read.take().expect("completed paste");
                if app.session.as_ref().is_some_and(|s| s.id == read.target) {
                    match result {
                        Ok(pasted) => {
                            app.status.clear();
                            if !app.finish_paste(read.target, pasted) {
                                app.attachments.discard_submits(&app.keymap);
                            }
                        }
                        Err(error) => {
                            app.attachments.discard_submits(&app.keymap);
                            if let Some(text) = read.dropped_text { app.restore_drop_text(read.target, &text); }
                            app.status = safe_text(&error);
                        }
                    }
                } else {
                    app.attachments.cancel();
                }
                app.attachments.reading = false;
                dirty = true;
            }
            _ = expiry.tick(), if app.refresh_agent_clock() || app.refresh_wake_clock()
                || app.refresh_monitor_clock()
                || app.anonymous.wait_since_ms.is_some()
                || (app.screen == Screen::Picker && !app.pending && !app.switching && app.rows.iter().any(|row| row.ephemeral)) => {
                if app.screen == Screen::Picker {
                    let _ = actions.try_send(Action::CheckEphemeral);
                } else {
                    // Idle countdowns and long waits need one redraw per second.
                    frames.receive(Cause::Tick, dirty);
                    dirty = true;
                }
            }
            cards = app.picker_watch.next(app.paths.as_ref().expect("running terminal paths")),
                if app.screen == Screen::Picker && !app.switching && !app.pending
                    && app.picker_rename.is_none() && app.picker_delete.is_none() => {
                if app.refresh_picker_cards(cards) {
                    frames.receive(Cause::Update, dirty);
                    dirty = true;
                }
            }
            changed = app.git_watch.refresh(&mut git_tick, &mut app.git_branch),
                if app.screen == Screen::Chat && app.session.is_some() && !app.switching
                    && !app.paths.as_ref().is_some_and(RuntimePaths::is_remote) => {
                if changed {
                    frames.receive(Cause::Update, dirty);
                    dirty = true;
                }
            }
            // The theme watcher: look at the shown custom theme's file, and read it again off
            // the UI thread once a change has settled.
            _ = theme_watch.tick(), if theme_read.is_none() && app.theme.watching() => {
                let mut stamps = Vec::new();
                for file in app.theme.watched_files() {
                    let metadata = tokio::fs::metadata(&file).await.ok();
                    stamps.push(metadata.as_ref().and_then(controller::Stamp::of));
                }
                if let Some(read) = app.theme.watch_tick(&stamps) {
                    theme_read = Some(tokio::task::spawn_blocking(move || read.run()));
                }
            }
            reloaded = async { theme_read.as_mut().expect("a theme read").await }, if theme_read.is_some() => {
                theme_read = None;
                frames.receive(Cause::Settings, dirty);
                if let Ok(reloaded) = reloaded {
                    dirty |= app.theme_file_changed(reloaded);
                }
            }
            _ = settings_watch.tick(), if app.screen == Screen::Chat && !app.switching => {
                frames.receive(Cause::Settings, dirty);
                #[cfg(any(test, feature = "native-secrets"))]
                if let keyboard::Events::Protected(source, _) = &mut events
                    && source.commands_enabled() && app.has_running_secret_tool()
                {
                    // A child's call may be absent from the parent's history.
                    // Keep the existing one-second check behind the same boundary.
                    dirty |= source.schedule_review(&mut app, &actions, true);
                }
                dirty |= app.watch_permissions();
                // Count down on the existing idle tick. A stale sample can
                // also change its label once without an incoming message.
                dirty |= app.transcript.finish_labels_due(app.clock.now_ms());
                dirty |= app.models.refresh_load_label(&mut model_label, Instant::now());
            }
            _ = sleep_until(gent_at), if gent_at.is_some() => {
                // Poll can report an empty queue halfway through a paste.
                // Check the decoder before releasing any Gent review.
                let idle = if app.gent.needs_probe() {
                    drop(events);
                    let clean = crate::terminal::gent::reader_idle();
                    events = keyboard.open(&mut app)?;
                    clean
                } else {
                    // Leave arriving bytes in the kernel during detach or
                    // an explicit manual return without cursor reports.
                    (!app.gent.reader_paused() || rustix::io::ioctl_fionread(std::io::stdin()).is_ok_and(|n| n == 0))
                        && matches!(crate::terminal::events::input_ready(), Ok(false))
                };
                if app.gent.check_idle(Instant::now(), idle && !probe.needs_tick()) {
                    break 'ui;
                }
                dirty = true;
            }
            // F10 and the final Esc both leave the reader idle for a
            // synchronous check. No asynchronous read may race either one.
            event = events.next(wait), if wait.read_input() && !app.gent.reader_paused() => match event? {
                #[cfg(any(test, feature = "native-secrets"))]
                Some(Incoming::Review(change)) => {
                    if let keyboard::Events::Protected(source, resize) = &mut events {
                        let watch = protected::Watch {
                            interrupts: &mut interrupts, suspends: &mut suspends, resize,
                            updates: &mut update_rx, held: &mut held_update,
                            settings: &mut settings_watch,
                        };
                        Box::pin(source.transition(*change,&mut app,&mut terminal,watch)).await;
                        dirty = true;
                    }
                }
                #[cfg(any(test, feature = "native-secrets"))]
                Some(Incoming::Readable) => {
                    upgrade.input();
                    let (exit, changed) = events.dispatch(&mut app, &actions, &mut schedule).await?;
                    dirty |= changed;
                    if exit { break; }
                    if let keyboard::Events::Protected(source, resize) = &mut events
                        && source.command_requested()
                    {
                        let watch = protected::Watch {
                            interrupts: &mut interrupts, suspends: &mut suspends, resize,
                            updates: &mut update_rx, held: &mut held_update,
                            settings: &mut settings_watch,
                        };
                        Box::pin(source.confirm_command(&mut app, &mut terminal, &actions, watch)).await;
                        dirty = true;
                    }
                }
                #[cfg(any(test, feature = "native-secrets"))]
                Some(Incoming::Event(Event::Resize(0, 0))) if !events.standard() => {
                    if let keyboard::Events::Protected(source, _) = &mut events {
                        dirty |= source.interrupt(&mut app)?;
                    }
                }
                Some(Incoming::Event(Event::Key(key))) if !app.gent.busy() && login.is_some() && app.connection.is_some()
                    && app.keymap.first_match(&[KeyAction::AppSuspend, KeyAction::AppSshLogin], &key) == Some(KeyAction::AppSshLogin)
                    && key.kind == KeyEventKind::Press => {
                    app.before_terminal_stop();
                    drop(events);
                    terminal.switch_layout(layout)?;
                    terminal.suspend()?;
                    let (done, mut finished) = tokio::sync::oneshot::channel();
                    if let Some(login) = login {
                        let _ = login.request.send(done).await;
                    }
                    loop {
                        tokio::select! {
                            biased;
                            // Interrupting OpenSSH must not stop a remote turn.
                            _ = interrupts.recv() => {},
                            _ = suspends.recv() => crate::terminal::stop_job().await?,
                            _ = &mut finished => break,
                        }
                    }
                    terminal = TerminalGuard::enter(layout)?;
                    events = keyboard.open(&mut app)?;
                    frames.resumed();
                    dirty = true;
                }
                Some(Incoming::Event(event)) => {
                    let mut exit = false;
                    probe.filter(event, |event| {
                        preview_update.delivered(&event, &app, &actions, &mut upgrade);
                        frames.receive(Cause::of(&event), dirty);
                        schedule.receive(&event);
                        let (quit, redraw) = app.event(event, &actions);
                        exit |= quit;
                        dirty |= redraw;
                    });
                    if exit { break; }
                    frames.receive(Cause::Palette, dirty);
                    dirty |= app.take_palette(&mut probe);
                    let (title, next) = app.title_frame();
                    terminal.set_title(title)?;
                    title_at = next;
                }
                None => break,
            },
            changed = async { update_status.as_mut().expect("an SSH update channel").changed().await }, if update_status.is_some() => {
                if changed.is_err() {
                    update_status = None;
                }
                let notice = update_status.as_mut().and_then(|rx| {
                    rx.borrow_and_update().clone().map(network::ServiceNotice::Connection)
                });
                if notice != app.service_notice {
                    frames.receive(Cause::Update, dirty);
                    app.update(Update::ServiceNotice(notice));
                    dirty = true;
                }
            }
            changed = async { app.checking_update.as_mut().expect("an explicit update").changed().await }, if app.checking_update.is_some() => {
                if changed.is_err() {
                    app.checking_update = None;
                } else {
                    frames.receive(Cause::Update, dirty);
                    app.show_update_check();
                    dirty = true;
                }
            }
            _ = installed.tick(), if observe_installed => {
                upgrade.observe(options, &app);
            }
            _ = sleep_until(upgrade_at), if upgrade_at.is_some() => {
                upgrade.check(options.updated_client.as_ref(), &mut app);
            }
            executable = upgrade.resolved(), if !app.attachments.reading && app.attachments.paste.is_none() && palette_ready => {
                if let Some(executable) = executable
                    && upgrade.may_reopen(&app)
                    && (upgrade.required() || update_rx.is_empty())
                    && events.can_reopen(&mut app)?
                    && let Some(drafts) = app.handoff(&mut options.drafts)
                {
                    app.hide_terminal_notice();
                    app.release_images();
                    drop(events);
                    terminal.suspend()?;
                    return Err(TuiError::Reopen(Box::new(crate::Reopen {
                        required: upgrade.required(), executable, drafts, terminal: terminal_mode,
                    })));
                }
                if upgrade.required() {
                    app.status = app.update_unavailable();
                    dirty = true;
                }
            }
            update = async {
                #[cfg(any(test, feature = "native-secrets"))]
                if let Some(update) = held_update.take() { return update; }
                update_rx.recv().await
            } => match update {
                #[cfg(any(test, feature = "native-secrets"))]
                Some(Update::ReviewBoundary(id)) => {
                    if let keyboard::Events::Protected(source, _) = &mut events {
                        dirty |= source.review_boundary(id);
                    }
                }
                Some(Update::GentEntry(mut entry)) => {
                    // Relinquish the only event reader before the verified
                    // helper takes the foreground terminal. Keep the editor,
                    // draft and original layout in this process.
                    if events.standard() && paste_read.is_none() && !upgrade.required() && app.gent_can_launch(&entry) {
                        drop(events);
                        if crate::terminal::gent::reader_idle() && update_rx.is_empty() && app.gent_can_launch(&entry)
                            && let Some(target) = app.gent.take_target(entry.review.id) {
                            app.before_terminal_stop();
                            terminal.switch_layout(layout)?;
                            let mut spawned = false;
                            terminal.private_entry(gent::handoff(
                                &mut entry, &target, &mut interrupts, &mut suspends, &mut spawned
                            )).await?;
                            app.gent.handed_off(spawned);
                            frames.resumed();
                        }
                        events = keyboard.open(&mut app)?;
                    }
                    if events.standard() { app.gent.require_resume(); }
                    let _ = entry.finished.send(());
                    dirty = true;
                }
                Some(update) if app.unchanged_mcp_view(&update) => {}
                Some(update @ Update::ModelLoad { .. }) => {
                    app.update(update);
                    if app.screen == Screen::Chat && app.models.refresh_load_label(&mut model_label, Instant::now()) {
                        frames.receive(Cause::Update, dirty);
                        dirty = true;
                    }
                }
                Some(update) => {
                    #[cfg(any(test, feature = "native-secrets"))]
                    let tool_changed = matches!(update,
                        Update::History { .. } | Update::ToolSummaries(_) |
                        Update::MailboxSummary { .. } | Update::Run(_)
                    );
                    frames.receive(Cause::Update, dirty);
                    // The alternate screen keeps private rows out of normal
                    // terminal scrollback, even in a regular-mode launch.
                    if matches!(update, Update::AnonymousOpened(_)) {
                        terminal_mode = TerminalMode::Fullscreen;
                    }
                    if matches!(update, Update::Attached { .. } | Update::AnonymousOpened(_)) && layout != terminal_mode {
                        terminal.activate_fullscreen()?;
                        layout = terminal_mode;
                        app.fullscreen = layout == TerminalMode::Fullscreen;
                    }
                    let newer = matches!(update, Update::Upgrade { .. });
                    let attached = matches!(update, Update::Attached { .. } | Update::Picker(_));
                    if matches!(update, Update::Connection(Some(_))) {
                        upgrade.cancel_remote();
                    }
                    if app.worker_update(update, &actions) { break; }
                    #[cfg(any(test, feature = "native-secrets"))]
                    if let keyboard::Events::Protected(source, _) = &mut events {
                        source.schedule_review(&mut app, &actions, tool_changed);
                    }
                    if newer {
                        upgrade.check(options.updated_client.as_ref(), &mut app);
                    } else if attached {
                        upgrade.cancel();
                        if std::mem::take(&mut query_on_attach) {
                            probe.requery(app.theme.reports().clone());
                        }
                        if let Some(drafts) = options.drafts.take() {
                            app.restore_after_update(drafts);
                        }
                    }
                    dirty = true;
                },
                None if app.input.closing => break,
                None => {
                    #[cfg(any(test, feature = "native-secrets"))]
                    events.finish(&mut app, &mut terminal).await?;
                    return Err(TuiError::Message("terminal client worker stopped".into()));
                }
            },
            _ = schedule::until(tick_at), if tick_at.is_some() => {
                schedule.ticked(Instant::now());
                #[cfg(any(test, feature = "native-secrets"))]
                if let keyboard::Events::Protected(source, _) = &mut events {
                    dirty |= source.prepare(&mut app)?;
                }
                let mut exit = false;
                if events.standard() && !app.gent.reader_paused() {
                    probe.tick(Instant::now(), crate::terminal::events::input_ready, |event| {
                        preview_update.delivered(&event, &app, &actions, &mut upgrade);
                        frames.receive(Cause::of(&event), dirty);
                        let (quit, redraw) = app.event(event, &actions);
                        exit |= quit;
                        dirty |= redraw;
                    })?;
                }
                if exit { break; }
                frames.receive(Cause::Palette, dirty);
                dirty |= app.take_palette(&mut probe);
                let (title, next) = app.title_frame();
                terminal.set_title(title)?;
                title_at = next;
                #[cfg(any(test, feature = "native-secrets"))]
                let mut displayed = None;
                app.draw_tick(&actions, &mut frames, dirty, |app, frames, dirty| {
                    painted = true;
                    schedule.drew(Instant::now());
                    // The viewer borrows the alternate screen without changing
                    // the chat layout or rewriting the terminal's scrollback.
                    let display = if app.image_viewer_ready() { TerminalMode::Fullscreen } else { layout };
                    terminal.switch_layout(display)?;
                    #[cfg(any(test, feature = "native-secrets"))]
                    if let keyboard::Events::Protected(source, _) = &mut events {
                        displayed = source.size()?;
                        if displayed.is_none() {
                            source.interrupt(app)?;
                            return Ok(());
                        }
                    }
                    if display == TerminalMode::Regular {
                        let size = terminal.terminal.size()?;
                        frames.draw_inline(app, size, dirty, |lines, links, images| {
                            terminal.draw_inline_linked(size.width, size.height, lines, links, images)
                        })
                    } else {
                        Ok(frames.draw_fullscreen(&mut terminal.terminal, app, dirty)?)
                    }
                })?;
                dirty = app.search.as_mut().is_some_and(search::Search::take_pending);
                #[cfg(any(test, feature = "native-secrets"))]
                if let (keyboard::Events::Protected(source, resize), Some(size)) = (&mut events, displayed) {
                    if source.size()? == Some(size) {
                        dirty |= source.displayed(&mut app, size.0, size.1)?;
                        // A drained queue alone can be a gap between two reads.
                        if source.review_due() && !dirty {
                            if held_update.is_some() || !update_rx.is_empty() {
                                dirty = true;
                            } else {
                                let watch = protected::Watch {
                                    interrupts: &mut interrupts, suspends: &mut suspends, resize,
                                    updates: &mut update_rx, held: &mut held_update,
                                    settings: &mut settings_watch,
                                };
                                dirty |= Box::pin(source.review_ask(&mut app, &mut terminal, &actions, watch)).await;
                            }
                        }
                    } else {
                        dirty = true;
                    }
                }
            },
        }
        if app.anonymous.next.is_some() || app.anonymous.lost {
            break;
        }
        dirty |= app.sync_theme_preview();
        // `/reload` asks the terminal for its colors again, keeping those it reported before.
        if std::mem::take(&mut app.query_colors) && events.standard() {
            probe.requery(app.theme.reports().clone());
        }
        match app.directory_step(&actions, &mut terminal, layout) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                #[cfg(any(test, feature = "native-secrets"))]
                events.finish(&mut app, &mut terminal).await?;
                return Err(error);
            }
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if let keyboard::Events::Protected(source, _) = &mut events {
            if app.attachments.paste.take().is_some() || app.attachments.reading {
                paste_read = None;
                app.attachments.cancel();
                app.status = "Use a terminal paste while protected input is active.".into();
                dirty = true;
            }
            if app.input.edit_external {
                app.input.edit_external = false;
                app.status = "The external editor is unavailable during protected input.".into();
                dirty = true;
            }
            if app.input.suspend && source.interrupt(&mut app)? {
                app.input.suspend = false;
                dirty = true;
            }
        }
        if !app.attachments.reading && events.standard() {
            paste_read = None;
            while app.attachments.paste.is_none()
                && !app.input.edit_external
                && !app.input.suspend
                && let Some(event) = app.attachments.next_event()
            {
                frames.receive(Cause::of(&event), dirty);
                schedule.receive(&event);
                let (exit, changed) = app.event(event, &actions);
                if exit {
                    break 'ui;
                }
                dirty |= changed;
            }
        }
        if let Some(paste) = app.attachments.paste.take()
            && let Some(session) = &app.session
        {
            upgrade.cancel_remote();
            frames.receive(Cause::Paste, dirty);
            app.attachments.reading = true;
            app.status = "Reading attachment…".into();
            let remote = app
                .paths
                .as_ref()
                .filter(|p| p.is_remote() && !app.ephemeral)
                .cloned();
            paste_read = Some(attachments::Read::start(
                session.id,
                paste,
                remote,
                &app.editor,
                &mut app.attachments,
            ));
            dirty = true;
        }
        if std::mem::take(&mut app.input.suspend) && !app.gent.intercept_signal() {
            upgrade.cancel_remote();
            app.before_terminal_stop();
            drop(events);
            terminal.switch_layout(layout)?;
            terminal.suspend()?;
            crate::terminal::stop_job().await?;
            terminal = TerminalGuard::enter(layout)?;
            events = keyboard.open(&mut app)?;
            dirty = true;
            frames.resumed();
        }
        if std::mem::take(&mut app.input.edit_external) {
            upgrade.cancel_remote();
            match app.prepare_external_editor() {
                Ok(edit) => {
                    app.before_terminal_stop();
                    drop(events);
                    terminal.suspend()?;
                    println!(
                        "Launching external editor: {}\nQuip will resume when the editor exits.",
                        safe_text(&edit.program().to_string_lossy())
                    );
                    let result = wait_for_editor(
                        edit,
                        &mut interrupts,
                        &mut suspends,
                        app.external_editor_limit(),
                    )
                    .await;
                    terminal = TerminalGuard::enter(layout)?;
                    events = keyboard.open(&mut app)?;
                    app.finish_external_edit(result);
                }
                Err(error) => app.notice(error),
            }
            dirty = true;
            frames.resumed();
        }
        if !app.anonymous.active()
            && app.switch_layout(&mut terminal, &mut layout, &mut terminal_mode)?
        {
            dirty = true;
            frames.resumed();
        }
        // Mouse movement alone need not repaint. Recheck the last position
        // after drawing too, since streaming or scrolling moves the targets.
        if previous_hover != app.hover_cell || (painted && app.hover_cell.is_some()) {
            terminal.set_pointer(app.hand_pointer())?;
        }
    }
    // Retire values at once. Keep the raw reader through shutdown work
    // and check for late bytes immediately before restoring the terminal.
    #[cfg(any(test, feature = "native-secrets"))]
    if let keyboard::Events::Protected(source, _) = &mut events {
        source.withdraw(&mut app)?;
    }
    // The worker checks this before a first submission can commit. Closing
    // the editor must take effect before preference writes finish.
    if app.fresh.has_first_turn() {
        update_rx.close();
    }
    app.hide_terminal_notice();
    if app.anonymous.active() || app.anonymous.lost {
        // Drop the owning socket before any new client can start.
        worker.0.abort();
        let _ = (&mut worker.0).await;
    }
    app.finish_preference_writes(&actions).await;
    if layout == TerminalMode::Fullscreen || app.viewing_image() {
        app.release_images();
    }
    let size = terminal.terminal.size()?;
    if app.anonymous.active() || app.anonymous.lost {
        #[cfg(any(test, feature = "native-secrets"))]
        events.finish(&mut app, &mut terminal).await?;
        terminal.finish(size.width, size.height, Vec::new(), Vec::new(), Vec::new())?;
        if app.anonymous.lost {
            eprintln!("Quip lost the anonymous connection. The private chat was discarded.");
        }
        return Ok(app.anonymous.next.take());
    }
    // Only ordinary sessions print their transcript back to the main screen.
    let warning = app.exit_warning();
    let mut lines = app.exit_document(size.width, size.height);
    let images = app.inline_images(&mut lines);
    let links = app.composed_links();
    #[cfg(any(test, feature = "native-secrets"))]
    events.finish(&mut app, &mut terminal).await?;
    terminal.finish(size.width, size.height, lines, links, images)?;
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    // Both layouts crop document rows at the terminal width. Let the
    // terminal wrap a long command naturally so copying it keeps the ID.
    if let Some(command) = app.exit_connect_command(options.connect_command.as_deref()) {
        println!("Reconnect to this chat with\n{command}");
    }
    Ok(None)
}

/// Sleep until `deadline`, or forever without one.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Hold the front face between turns. The event loop sleeps until the next
/// distinct frame and stops scheduling frames when the glyph scrolls away.
fn logo_timing(elapsed: Duration) -> (usize, Duration) {
    const HOLD_MS: u64 = 1_750;
    const FRAME_MS: u64 = 75;
    let period = HOLD_MS + FRAME_MS * render::LOGO_FRAMES as u64;
    let offset = (elapsed.as_millis() % u128::from(period)) as u64;
    if offset < HOLD_MS {
        return (0, Duration::from_millis(HOLD_MS - offset + FRAME_MS));
    }
    let motion = offset - HOLD_MS;
    (
        (motion / FRAME_MS) as usize,
        Duration::from_millis(FRAME_MS - motion % FRAME_MS),
    )
}

async fn wait_for_editor(
    edit: external_editor::Edit,
    interrupts: &mut Signal,
    suspends: &mut Signal,
    limit: usize,
) -> Result<String, external_editor::Error> {
    let edit = edit.run(limit + '\u{feff}'.len_utf8() + "\r\n".len());
    tokio::pin!(edit);
    loop {
        tokio::select! {
            biased;
            // Foreground terminal interrupts also reach the editor. Leave the
            // draft alone until it exits and reports whether it saved the file.
            _ = interrupts.recv() => {},
            _ = suspends.recv() => crate::terminal::stop_job().await?,
            result = &mut edit => return result,
        }
    }
}

#[derive(Default, PartialEq)]
enum Screen {
    #[default]
    Chat,
    Picker,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PickerSort {
    #[default]
    Threaded,
    Recent,
    Fuzzy,
}

impl PickerSort {
    fn next(self) -> Self {
        match self {
            Self::Threaded => Self::Recent,
            Self::Recent => Self::Fuzzy,
            Self::Fuzzy => Self::Threaded,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Threaded => "Threaded",
            Self::Recent => "Recent",
            Self::Fuzzy => "Fuzzy",
        }
    }
}

struct App {
    #[cfg(any(test, feature = "native-secrets"))]
    protected: protected::Composer,
    public_input: public_input::Guard,
    attachments: attachments::Attachments,
    ephemeral: bool,
    anonymous: anonymous::State,
    fresh: fresh::State,
    input: input::Input,
    paths: Option<RuntimePaths>,
    ssh_tip: bool,
    settings_source: Option<Arc<dyn crate::settings::Source>>,
    gpu_settings: bool,
    remote_gpus: Option<Arc<crate::settings::GpuOpen>>,
    remote_settings: Option<Arc<crate::settings::RemoteSettings>>,
    loading_settings: Option<settings::RemoteRead>,
    settings: Option<settings::Modal>,
    /// The `/mcp` manager and the server messages it keeps for the chat.
    mcp: mcp::Manager,
    /// The `/reload` waiting for the daemon and the terminal's own files.
    reload: Option<reload::Reload>,
    /// The saved Show thinking choice last applied or saved here: at
    /// startup, by a `/settings` save, or by a save of Ctrl+T or Show
    /// thinking that landed. Such a save can be refused, which leaves only
    /// `thinking` changed, so `/reload` applies the saved choice only when
    /// the file changed it since.
    saved_hide_thinking: Option<bool>,
    models: models::Controls,
    /// `/login`'s selector or provider panel, and the chat's Rechecks.
    login: login::Login,
    permissions: permissions::Permissions,
    tree: Option<tree::Picker>,
    preference_writes: settings::immediate::PreferenceWrites,
    compaction: Option<compaction::State>,
    shells: Vec<UserShellRecord>,
    rename_dialog: Option<Editor>,
    /// The chat pinned when `/delete` opened its confirmation.
    delete_dialog: Option<Session>,
    restart: engine::Restart,
    import_prompt: Option<transfer::Prompt>,
    /// The question for a chat whose directory is missing.
    directory_prompt: Option<directory::Prompt>,
    /// The question was asked at launch, so until a chat is shown the
    /// surface holds only it.
    directory_startup: bool,
    /// How the launch question ended the client before any chat was shown.
    launch_end: Option<directory::LaunchEnd>,
    /// A command refused for a missing directory, sent again once the
    /// chat chosen for it is shown.
    directory_resend: Option<directory::Resend>,
    /// Project trust: the question, `/trust` and the chat's latest view.
    trust: trust::Trust,
    editor: Editor,
    transcript: Transcript,
    /// The history page the transcript was built from, oldest first. `/debug` writes it.
    nodes: Vec<ConversationNode>,
    /// An exact launch target, only until the worker shows its first chat or picker.
    opening_resume: Option<SessionId>,
    session: Option<Session>,
    branch: Option<Branch>,
    run: Option<Run>,
    // Fallback start time when attached to an older service.
    run_seen_at: Option<TimestampMs>,
    goal: Option<GoalCard>,
    /// Whether the worker reported the goal card since the chat was shown.
    goal_loaded: bool,
    /// Just accepted by the daemon, until its next goal card.
    started_goal: Option<GoalId>,
    agent: Option<AgentCard>,
    /// The attached chat's agent mail, for the pending area.
    mailbox: Option<Box<MailboxSummary>>,
    /// Individual job toggles relative to the current tool expansion setting.
    job_toggles: HashSet<JobId>,
    gent: gent::Panel,
    agent_panel: live_agents::Panel,
    preview: Option<TurnPreview>,
    stream: stream::Inspection,
    saved: saved::Inspection,
    /// For older daemons, keep the first observed model's accounting.
    preview_cache_apart: Option<bool>,
    /// Only a preview still ahead of the same history can be an unsaved reply.
    preview_head: Option<NodeId>,
    /// The provider notices already shown for a run attempt (CP §3.4).
    preview_notices: (Option<RunLease>, Vec<String>),
    /// Why the run's model dispatch waits for the GPU.
    gpu_wait: Option<String>,
    /// When the attached run's current wait began.
    wait_seen: connection::WaitSeen,
    /// Local keyboard configuration for a connection offering SSH login.
    ssh_keybindings: Option<PathBuf>,
    /// The daemon stopped answering, and what its service is doing.
    connection: Option<network::ConnectionView>,
    /// The footer's note on the user service's update queue.
    manual_update: Option<crate::UpdateCheck>,
    checking_update: Option<tokio::sync::watch::Receiver<String>>,
    service_notice: Option<network::ServiceNotice>,
    /// The conservative context ceiling this process last announced, or
    /// found as it attached the chat, so each is said once.
    conservative_context: Option<u64>,
    /// Capacity, the `/probe` modal, its footer segment and the banner.
    probe: probe::Probe,
    rows: Vec<PickerRow>,
    picker_watch: network::PickerWatch,
    selected: usize,
    screen: Screen,
    status: String,
    pending: bool,
    input_queue: Option<(BranchId, Vec<QueuedInputPreview>)>,
    restoring_inputs: bool,
    /// Escape's pause, followed until the turn's queue is back in the editor.
    pause_restore: Option<interrupt::Restore>,
    /// The fullscreen transcript viewport.
    scroll: scroll::Scroll,
    thinking: bool,
    tools: bool,
    /// Whether the startup header and the listing below it are expanded.
    /// Ctrl+O sets it with the tool output, but it starts collapsed whatever
    /// `expand_tool_output` says, so the header stays on screen at startup.
    startup_expanded: bool,
    older: bool,
    drafts: HashMap<SessionId, String>,
    // Text from a remote chat archived by another client. Never insert
    // it into the picker or a different chat, even under the same name.
    orphaned_draft: Option<String>,
    saved_queue_sources: HashMap<SessionId, QueuedText>,
    submitted_queue_source: Option<QueuedText>,
    prompt_in_transit: Option<(SessionId, String)>,
    upgrade_required: bool,
    rejected_for_update: Option<(SessionId, String, Option<QueuedText>)>,
    switching: bool,
    model: Option<String>,
    usage: Option<TokenUsage>,
    /// Why the saved reading and any overlapping preview are unusable.
    pending_context: Option<&'static str>,
    totals: totals::Totals,
    /// Only an unmodified new chat can display the daemon profile
    /// while waiting for its own. Settings can use it on any chat.
    show_default_model: bool,
    profile: Option<DisplayProfile>,
    resources: ResourceInventory,
    migration: memory_migration::Migration,
    media: media::Panel,
    update_notes: Option<update_notes::Notes>,
    /// This chat's extension commands, without names reserved by built-ins.
    extension_commands: Vec<ExtensionCommandInfo>,
    /// Sanitized extension diagnostics, shown under `[Extension issues]`.
    extension_issues: Vec<String>,
    /// The terminal's own theme and keybinding loads: their files, and
    /// their diagnostics, listed after the chat's resources.
    client_resources: listing::ClientResources,
    header: render::HeaderCache,
    /// The listing's rows from the last frame.
    listing: listing::ListingCache,
    /// The extension command waiting for its outcome. Escape cancels it.
    extension_running: Option<String>,
    git_branch: Option<String>,
    git_watch: git::Watch,
    picker_all: bool,
    picker_named: bool,
    picker_paths: bool,
    picker_collapsed: HashSet<SessionId>,
    picker_sort: PickerSort,
    launch_cwd: PathBuf,
    /// The home directory, which a tool's `~` path names in its link.
    home: Option<String>,
    picker_rename: Option<(Session, String)>,
    /// The picker row awaiting a delete confirmation, and whether it is ephemeral.
    picker_delete: Option<(Session, bool)>,
    /// Shown instead of the picker's search hint when the picker next opens.
    picker_notice: Option<String>,
    /// A picker delete's outcome, shown for a moment in the picker header.
    picker_flash: Option<delete::Flash>,
    started: Instant,
    /// The clock drawing and the retry countdown read.
    clock: render::Clock,
    /// The retry-end or blocked-run error, until the History that may hold the run's last attempt.
    retry_end: Option<retry::RetryEnd>,
    /// Step timers start when this client first observes the work.
    steps: step_time::Steps,
    /// How long the last frame showed on the streaming thinking header.
    thinking_drawn: Option<Duration>,
    /// Each call last drawn live, with its first document row and the time
    /// it was drawn at, which regular mode keeps while the row is in
    /// scrollback, where a change would take a reprint.
    live_drawn: HashMap<String, (usize, Duration)>,
    logo_frame: usize,
    editor_logo_frame: usize,
    logo_visible: bool,
    /// The live layout: the standalone picker stays on the main screen
    /// until it attaches, even when the chat will be fullscreen.
    fullscreen: bool,
    /// Terminals may report focus changes. Until the first event, treat the
    /// terminal as active so prompts also work without focus reporting.
    terminal_unfocused: bool,
    /// Last unmodified mouse position, for the controls in the current frame.
    hover_cell: Option<(u16, u16)>,
    /// The terminal's last known columns and rows. A zero width during a resize keeps the
    /// previous size.
    screen_size: Option<(u16, u16)>,
    search: Option<search::Search>,
    view: render::TranscriptView,
    history_cells: render::HistoryCells,
    preferences: preferences::Preferences,
    /// Display facts for the window's tool calls, by call ID. They arrive
    /// with the history they describe.
    tool_summaries: HashMap<String, ToolSummary>,
    /// The window's edit patches.
    patches: patches::Patches,
    /// A change waiting for the patches of the edits it shows.
    prefetch: Option<patches::Prefetch>,
    /// The transcript item Alt+O focused.
    focus: Option<focus::Focus>,
    /// The rows regular mode's last draw highlighted for that focus.
    printed: focus::Printed,
    /// The fullscreen mouse selection over the transcript.
    selection: selection::Selection,
    /// The target of the link under the left press in progress, which opens if the press
    /// ends as a click.
    pressed_link: Option<std::sync::Arc<str>>,
    /// A mailbox refresh can replace a job under a stationary pointer.
    pressed_job: Option<JobId>,
    /// Fullscreen flashes at the top right, oldest first.
    flashes: Vec<selection::Flash>,
    /// A fullscreen press in the prompt editor and the clicks before it.
    composer_pointer: selection::ComposerPointer,
    /// The selection copy the worker is writing, and the last copy's error.
    copying: selection::Copying,
    /// The pending copy of the last reply came from Ctrl+X in fullscreen,
    /// which is confirmed with a flash.
    copy_flash: bool,
    /// The theme setting, the loaded themes and the terminal's color reports, which together
    /// decide the styles drawn.
    theme: ThemeController,
    /// Errors raised while the picker hides the transcript, such as the startup theme fallback.
    /// Opening a chat clears the transcript's notices, so these are shown after that, ahead of
    /// the chat's history, where upstream shows them after its own picker.
    held_errors: Vec<String>,
    /// What the terminal can show: inline images, OSC 8 links and 24-bit color. Inside tmux,
    /// links here stay off until `App::capabilities` has asked tmux, so read them through it.
    capabilities: TerminalCapabilities,
    /// Tool-result images the client read and what the terminal holds of them.
    images: images::Images,
    /// Resolves `capabilities` again when `[ui.terminal]` changes. `run` sets it; without it,
    /// as in tests, the capabilities stay as they are.
    detector: Option<terminal_caps::Detector>,
    /// This run's theme flags, which `/reload` reads the theme files with again.
    presentation: crate::Presentation,
    /// The saved `theme_paths` the themes in use were loaded from, which `/reload` loads again
    /// when the settings cannot be read, as the reference agent keeps its last settings.
    theme_paths: Vec<PathBuf>,
    /// Set when the terminal's colors should be asked for again, as `/reload` does.
    query_colors: bool,
    /// The effective client bindings and their display labels.
    keymap: Keymap,
    /// The keybinding file read on the last attempt, even if parsing failed.
    keybinding_file: Option<PathBuf>,
    /// What is wrong with the keybinding file, without its path: `keybinding_file` heads the
    /// list wherever it is shown.
    keybinding_issues: Vec<String>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            #[cfg(any(test, feature = "native-secrets"))]
            protected: Default::default(),
            public_input: Default::default(),
            attachments: Default::default(),
            ephemeral: false,
            anonymous: anonymous::State::default(),
            fresh: Default::default(),
            input: input::Input::default(),
            paths: None,
            ssh_tip: false,
            settings_source: None,
            gpu_settings: false,
            remote_gpus: None,
            remote_settings: None,
            loading_settings: None,
            settings: None,
            mcp: mcp::Manager::default(),
            reload: None,
            saved_hide_thinking: None,
            models: models::Controls::default(),
            login: login::Login::default(),
            permissions: permissions::Permissions::default(),
            tree: None,
            preference_writes: settings::immediate::PreferenceWrites::default(),
            compaction: None,
            shells: Vec::new(),
            rename_dialog: None,
            delete_dialog: None,
            restart: Default::default(),
            import_prompt: None,
            directory_prompt: None,
            directory_startup: false,
            launch_end: None,
            directory_resend: None,
            trust: trust::Trust::default(),
            editor: Editor::new(),
            transcript: {
                let mut transcript = Transcript::new();
                let appearance = quip_types::Appearance::default();
                transcript.set_visibility(!appearance.hide_thinking, appearance.expand_tool_output);
                transcript.set_collapse(appearance.collapse);
                transcript
            },
            nodes: Vec::new(),
            opening_resume: None,
            session: None,
            branch: None,
            run: None,
            run_seen_at: None,
            goal: None,
            goal_loaded: false,
            started_goal: None,
            agent: None,
            mailbox: None,
            job_toggles: HashSet::new(),
            gent: Default::default(),
            agent_panel: Default::default(),
            preview: None,
            stream: stream::Inspection::default(),
            saved: saved::Inspection::default(),
            preview_cache_apart: None,
            preview_head: None,
            preview_notices: (None, Vec::new()),
            gpu_wait: None,
            wait_seen: connection::WaitSeen::default(),
            ssh_keybindings: None,
            connection: None,
            manual_update: None,
            checking_update: None,
            service_notice: None,
            conservative_context: None,
            probe: probe::Probe::default(),
            rows: Vec::new(),
            picker_watch: Default::default(),
            selected: 0,
            screen: Screen::Chat,
            status: "Connecting to daemon...".into(),
            pending: false,
            input_queue: None,
            restoring_inputs: false,
            pause_restore: None,
            scroll: scroll::Scroll::default(),
            thinking: !quip_types::Appearance::default().hide_thinking,
            tools: quip_types::Appearance::default().expand_tool_output,
            startup_expanded: false,
            older: false,
            drafts: HashMap::new(),
            orphaned_draft: None,
            saved_queue_sources: HashMap::new(),
            submitted_queue_source: None,
            prompt_in_transit: None,
            upgrade_required: false,
            rejected_for_update: None,
            switching: false,
            model: None,
            usage: None,
            pending_context: None,
            totals: Default::default(),
            show_default_model: true,
            profile: None,
            resources: ResourceInventory::default(),
            migration: Default::default(),
            media: Default::default(),
            update_notes: None,
            extension_commands: Vec::new(),
            extension_issues: Vec::new(),
            client_resources: listing::ClientResources::default(),
            header: render::HeaderCache::default(),
            listing: listing::ListingCache::default(),
            extension_running: None,
            git_branch: None,
            git_watch: git::Watch::default(),
            picker_all: false,
            picker_named: false,
            picker_paths: false,
            picker_collapsed: HashSet::new(),
            picker_sort: PickerSort::default(),
            launch_cwd: std::env::current_dir()
                .map(|cwd| cwd.canonicalize().unwrap_or(cwd))
                .unwrap_or_default(),
            home: std::env::var("HOME").ok().filter(|home| !home.is_empty()),
            picker_rename: None,
            picker_delete: None,
            picker_notice: None,
            picker_flash: None,
            started: Instant::now(),
            clock: render::Clock::System,
            retry_end: None,
            steps: step_time::Steps::default(),
            thinking_drawn: None,
            live_drawn: HashMap::new(),
            logo_frame: 0,
            editor_logo_frame: 0,
            logo_visible: false,
            fullscreen: false,
            terminal_unfocused: false,
            hover_cell: None,
            screen_size: None,
            search: None,
            view: render::TranscriptView::default(),
            history_cells: render::HistoryCells::default(),
            preferences: preferences::Preferences::default(),
            tool_summaries: HashMap::new(),
            patches: Default::default(),
            prefetch: None,
            focus: None,
            printed: Default::default(),
            selection: selection::Selection::default(),
            pressed_link: None,
            pressed_job: None,
            flashes: Vec::new(),
            composer_pointer: Default::default(),
            copying: Default::default(),
            copy_flash: false,
            theme: ThemeController::default(),
            held_errors: Vec::new(),
            capabilities: TerminalCapabilities::default(),
            images: images::Images::default(),
            detector: None,
            presentation: crate::Presentation::default(),
            theme_paths: Vec::new(),
            query_colors: false,
            // `run` replaces this with the detected platform's keymap before the first frame.
            keymap: Keymap::defaults(Platform::default()),
            keybinding_file: None,
            keybinding_issues: Vec::new(),
        }
    }
}

impl App {
    /// Only the visible header and child-only activity need a separate
    /// timer. During work, draw_tick samples the same clock on each draw.
    fn logo_deadline(
        &mut self,
        frames: &mut frame_trace::Frames,
        dirty: &mut bool,
    ) -> Option<Instant> {
        if self.work_animates() {
            return None;
        }
        let (frame, delay) = logo_timing(self.clock.since(self.started));
        if self.advance_logos(frame) {
            frames.receive(Cause::Logo, *dirty);
            *dirty = true;
        }
        self.animating_logo().then(|| Instant::now() + delay)
    }

    fn set_keymap(&mut self, keymap: Keymap) {
        self.transcript.set_hints(&keymap.hints);
        if let Some(search) = &mut self.search {
            search.set_labels(&keymap);
        }
        self.keymap = keymap;
    }

    /// Use a freshly read keybinding file. A file that cannot be read keeps the current keymap
    /// (the platform's defaults at startup) and becomes the last issue.
    fn apply_keybindings(&mut self, loaded: presentation::Keybindings) {
        let mut issues = loaded.issues;
        match loaded.keymap {
            Ok(keymap) => self.set_keymap(keymap),
            Err(error) => issues.push(error),
        }
        self.keybinding_file = loaded.path;
        self.keybinding_issues = issues;
    }

    /// Only a fresh client asks the terminal for colors. SSH can fail or
    /// negotiate an upgrade before a chat or picker has even opened.
    fn start_palette(&mut self, drafts: Option<&crate::Drafts>, remote: bool) -> (Probe, bool) {
        let mut probe = Probe::restored();
        if let Some(drafts) = drafts {
            self.theme.on_reports(drafts.colors.clone());
            return (probe, false);
        }
        if !remote {
            probe.requery(self.theme.reports().clone());
        }
        (probe, remote)
    }

    /// Apply the terminal's color reports when they changed. Returns whether the styles did.
    fn take_palette(&mut self, probe: &mut Probe) -> bool {
        let Some(reports) = probe.take_changed() else {
            return false;
        };
        self.theme.on_reports(reports);
        self.update_theme();
        true
    }

    /// Install the theme the setting names, or the system theme with the upstream notice when
    /// it cannot load, and redraw the transcript with it.
    fn apply_theme(&mut self) {
        let notice = self.theme.apply();
        self.theme_applied(notice);
    }

    /// Show the theme just installed, and the upstream notice when the setting's theme could
    /// not load.
    fn theme_applied(&mut self, notice: Option<String>) {
        if let Some(notice) = notice {
            let error = format!("Error: {notice}");
            if self.screen == Screen::Picker {
                self.held_errors.push(error);
            } else {
                self.transcript.add_error(error);
            }
        }
        self.update_theme();
    }

    /// The theme watch read the shown theme's file again. Returns whether the styles changed.
    fn theme_file_changed(&mut self, reloaded: controller::Reloaded) -> bool {
        let changed = self.theme.reloaded(reloaded);
        if changed {
            self.update_theme();
        }
        changed
    }

    fn update_theme(&mut self) {
        self.transcript.set_theme(TranscriptTheme::current());
    }

    /// Reads `[security]` so its notice toggles apply from the next prompt,
    /// as the runtime applies them from the next model request.
    fn refresh_security(&mut self) {
        if let (Some(source), Some(paths)) = (&self.settings_source, &self.paths)
            && let Some(security) = source.security(paths)
        {
            self.transcript.set_security(security);
        }
    }

    fn apply_appearance(&mut self, appearance: quip_types::Appearance) {
        self.saved_hide_thinking = Some(appearance.hide_thinking);
        self.thinking = !appearance.hide_thinking;
        if self.tools != appearance.expand_tool_output {
            self.job_toggles.clear();
        }
        self.tools = appearance.expand_tool_output;
        self.transcript.set_visibility(self.thinking, self.tools);
        self.transcript.set_collapse(appearance.collapse);
    }

    /// Send the capacity requests the probe state queued, read the open
    /// chat's limits again after a probe applied a new ceiling, and ask for
    /// the daemon's capacity in the background once a chat is open, for
    /// the banner, and whenever the probe state wants it read again.
    fn send_probe_requests(&mut self, actions: &mpsc::Sender<Action>) {
        if self.probe.status.is_none()
            && !self.probe.asked
            && self.session.is_some()
            && self.paths.is_some()
        {
            self.probe.asked = true;
            self.probe.check = true;
        }
        for command in std::mem::take(&mut self.probe.requests) {
            let cancel = matches!(
                command,
                CapacityCommand::CancelObserved { .. } | CapacityCommand::CancelRun { .. }
            );
            let Ok(slot) = actions.try_reserve() else {
                self.status = if cancel {
                    CANCEL_NOT_SENT
                } else {
                    self.probe.modal = None;
                    PROBE_NOT_SENT
                }
                .into();
                continue;
            };
            slot.send(Action::Capacity(command));
            if cancel {
                self.status = CANCELLING_PROBE.into();
            } else {
                self.probe.review_run();
                if matches!(self.status.as_str(), PROBE_NOT_SENT | CANCEL_NOT_SENT) {
                    self.status.clear();
                }
            }
        }
        self.send_probe_reads(actions);
    }

    /// Background reads wait behind model installs, stops and replacements.
    /// A silent drain can resume these reads, never a start or cancellation.
    fn send_probe_reads(&mut self, actions: &mpsc::Sender<Action>) {
        if actions.is_closed() {
            self.probe.check = false;
            self.probe.refetch = false;
        } else if !self.install_requests_pending() {
            if self.probe.check && actions.try_send(Action::CapacityCheck).is_ok() {
                self.probe.check = false;
            }
            if self.probe.refetch
                && let Some(session) = &self.session
                && actions.try_send(Action::ReadChatModels(session.id)).is_ok()
            {
                self.probe.refetch = false;
            }
        }
        self.probe.retry_reads = self.probe.check || (self.probe.refetch && self.session.is_some());
    }

    /// The probe modal's loader turns while a probe runs.
    fn probe_animating(&self) -> bool {
        self.probe.modal.is_some() && self.probe.running().is_some()
    }

    /// Open the hardware probe plan from /settings. Only Enter starts it.
    fn open_probe_plan(&mut self, actions: &mpsc::Sender<Action>) {
        self.probe.plan();
        self.send_probe_requests(actions);
    }

    /// The `/probe instances` decision `quip probe --instances-only` makes,
    /// when the host can make it here.
    fn probe_instances(&mut self) {
        let check = match (self.paths.as_ref(), self.settings_source.as_deref()) {
            (Some(paths), Some(source)) => source.instances_only(paths),
            _ => None,
        };
        match self.probe.instances(check) {
            Ok(Some(message)) => self.notice(safe_text(&message)),
            Ok(None) => {}
            Err(error) => self.status = safe_text(&error),
        }
    }

    fn settings_pending(&self) -> bool {
        let attached = self.session.is_some();
        self.settings
            .as_ref()
            .is_some_and(|modal| modal.polling(attached))
            || self.loading_remote_gpus()
            || self.loading_settings.is_some()
            || self
                .input
                .observer
                .as_ref()
                .is_some_and(observer::Dialog::pending)
            || self.permissions_pending()
    }

    fn poll_settings(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let polled = self.poll_preference_writes(actions)
            | self.poll_observer()
            | self.poll_permissions(actions)
            | self.poll_remote_gpus()
            | self.poll_remote_settings()
            | self.refresh_settings_download();
        let Some(modal) = self.settings.as_mut() else {
            return polled;
        };
        let Some(outcome) = modal.take_outcome() else {
            return modal.progress_changed() || polled;
        };
        if modal.remote_host.is_some() {
            // Keep this terminal's appearance, theme and permissions separate
            // from the host defaults. Refresh only the connected daemon's data.
            if outcome.close {
                self.settings = None;
                self.read_resources_after_save(actions);
                if let Some(session) = &self.session {
                    let _ = actions.try_send(Action::ReadChatModels(session.id));
                }
                self.probe.check = true;
                self.send_probe_requests(actions);
                self.notice(safe_text(&outcome.message));
            }
            return true;
        }
        // A partial save keeps the modal open and shows what it saved now.
        let appearance = if outcome.close {
            modal.changed_appearance()
        } else {
            outcome.appearance
        };
        if let Some(profile) = outcome.profile {
            self.profile = Some(profile);
            if let Some(session) = &self.session {
                let _ = actions.try_send(Action::ReadChatModels(session.id));
            }
        }
        if outcome.close {
            self.settings = None;
        }
        // The save may have changed the agent permissions.
        self.check_permissions();
        if let Some(appearance) = appearance {
            self.change_display(patches::Change::Appearance(appearance));
        }
        // A theme chosen in the panel applies once a save wrote it, a partial
        // save too, and ends `--use-theme`, as the reference agent's
        // `onThemeChange` does. A save that chose none leaves the theme
        // alone; `sync_theme_preview` ends the panel's preview.
        if let Some(theme) = outcome.theme {
            if let Some(notice) = self.theme.save(theme) {
                self.transcript.add_error(format!("Error: {notice}"));
            }
            self.update_theme();
        }
        if outcome.close {
            self.refresh_security();
            let message = safe_text(&outcome.message);
            // "Apply saved settings / reload resources" reloads as `/reload`
            // does; any other save reads the chat's resources again quietly.
            if outcome.reload {
                self.reload_after_apply(actions, message);
            } else {
                self.read_resources_after_save(actions);
                self.notice(message);
            }
        }
        // A save may restart the daemon or change its memory mode.
        self.probe.check = true;
        self.send_probe_requests(actions);
        true
    }

    /// Show the settings panel's theme preview: the Theme submenu's highlight, or a theme
    /// chosen there and not saved yet. Once the panel closes or the preview ends, the theme the
    /// settings name shows again. Returns whether the styles changed.
    fn sync_theme_preview(&mut self) -> bool {
        let wanted = self
            .settings
            .as_ref()
            .and_then(settings::Modal::theme_preview);
        if wanted.as_deref() == self.theme.previewing() {
            return false;
        }
        self.theme.preview(wanted);
        self.update_theme();
        true
    }

    fn open_settings(&mut self) {
        if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            self.open_remote_settings();
            return;
        }
        let (Some(paths), Some(source)) = (self.paths.as_ref(), self.settings_source.as_deref())
        else {
            self.status = "Global settings are unavailable.".into();
            return;
        };
        match settings::Modal::open(source, paths, self.profile.as_ref()) {
            Ok(mut modal) => {
                modal.set_themes(self.settings_themes());
                modal.follow_daemon(self.models.state(), source.display_profile(paths));
                modal.follow_pool(self.probe.pool);
                modal.wait_for_writes(self.preference_writes.watch());
                self.settings = Some(modal);
                self.prepare_preferences();
                self.status.clear();
            }
            Err(error) => self.status = safe_text(&error),
        }
    }

    /// The themes, terminal appearance and theme setting in use that the settings panel's
    /// Appearance page shows.
    fn settings_themes(&self) -> settings::Themes {
        let mut keybindings = self.keybinding_file.as_deref().map_or_else(
            || "defaults".to_owned(),
            |path| render::short_path(&path.to_string_lossy()),
        );
        match self.keybinding_issues.len() {
            0 => {}
            1 => keybindings.push_str(" (1 issue)"),
            count => keybindings.push_str(&format!(" ({count} issues)")),
        }
        settings::Themes {
            keybindings,
            names: self
                .theme
                .registry()
                .names()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            terminal: self.theme.terminal_appearance(),
            run_theme: self
                .theme
                .run_override()
                .or(self.theme.setting())
                .map(str::to_owned),
        }
    }

    /// The agent permissions the settings allow now, read from the saved
    /// file each time, as the daemon reads them.
    fn agent_permissions(&self) -> Option<AgentPermissions> {
        let (Some(paths), Some(source)) = (self.paths.as_ref(), self.settings_source.as_deref())
        else {
            return None;
        };
        source.agent_permissions(paths)
    }

    fn prepare_external_editor(&mut self) -> Result<external_editor::Edit, String> {
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reader || self.protected.holding() {
            return Err("The external editor is unavailable during protected input.".into());
        }
        if self.public_input.blocked {
            return Err(public_input::DISCARDED.into());
        }
        if let Some(edit) = self.take_prompt_edit() {
            return Ok(edit);
        }
        if self.session.is_none() || self.switching {
            return Err("Wait for the chat to open before launching an external editor.".into());
        }
        if self.ephemeral && self.fresh.id.is_none() {
            return Err("Use the built-in editor for an ephemeral chat. External editors write the draft to a file.".into());
        }
        let command = match (&self.paths, &self.settings_source) {
            (Some(paths), Some(source)) => source.external_editor(paths)?,
            _ => None,
        };
        let editor = self
            .tree
            .as_ref()
            .and_then(tree::Picker::summary_editor)
            .unwrap_or(&self.editor);
        if crate::terminal::markers::marked(editor.text()) {
            return Err("Cannot open secret input in the external editor.".into());
        }
        external_editor::Edit::prepare(editor.text(), "prompt.md", command.as_deref(), "nano")
            .map_err(|error| format!("External editor failed: {error}"))
    }

    fn external_editor_limit(&self) -> usize {
        if self.edits_prompt() {
            return settings::PROMPT_READ_LIMIT;
        }
        if self
            .tree
            .as_ref()
            .and_then(tree::Picker::summary_editor)
            .is_some()
        {
            MAX_BRANCH_SUMMARY_INSTRUCTIONS_BYTES
        } else {
            MAX_INPUT_BYTES
        }
    }

    fn finish_external_edit(&mut self, result: Result<String, external_editor::Error>) {
        if let Ok(text) = &result
            && self.reject_public_draft(text)
        {
            self.discard_prompt_edit();
            if let Ok(mut text) = result {
                zeroize::Zeroize::zeroize(&mut text);
            }
            return;
        }
        if self.edits_prompt() {
            return self.finish_prompt_edit(result);
        }
        let result = result.map_err(|error| error.to_string()).and_then(|text| {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let text = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(text);
            let limit = self.external_editor_limit();
            if text.len() > limit {
                return Err(format!("Input exceeds the {limit}-byte editor limit"));
            }
            let editor = self
                .tree
                .as_mut()
                .and_then(tree::Picker::summary_editor_mut)
                .unwrap_or(&mut self.editor);
            editor
                .set_draft(text, editor.queued)
                .map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            self.notice(format!("External editor failed: {error}"));
        }
    }

    fn event(&mut self, event: Event, actions: &mpsc::Sender<Action>) -> (bool, bool) {
        self.hover_cell = match &event {
            Event::Mouse(mouse)
                if mouse.modifiers.is_empty() && !matches!(mouse.kind, MouseEventKind::Drag(_)) =>
            {
                Some((mouse.column, mouse.row))
            }
            _ => None,
        };
        let result = self.handle_terminal_event(event, actions);
        self.retire_stale_read();
        result
    }

    fn handle_terminal_event(
        &mut self,
        event: Event,
        actions: &mpsc::Sender<Action>,
    ) -> (bool, bool) {
        if self.public_event(&event) {
            if let Event::Paste(mut text) = event {
                zeroize::Zeroize::zeroize(&mut text);
            }
            return (false, true);
        }
        if self.loading_settings.is_some() && matches!(event, Event::Paste(_) | Event::Mouse(_)) {
            return (false, false);
        }
        if self.gent_input(&event, actions) {
            return (false, true);
        }
        if let Event::Key(key) = &event
            && self.keymap.matches(KeyAction::AppSuspend, key)
        {
            self.input.disarm_close();
            self.input.suspend = true;
            self.before_terminal_stop();
            return (false, true);
        }
        if self.images.dismissed && matches!(event, Event::Mouse(_)) {
            return (false, true);
        }
        if self.viewing_image() {
            match event {
                Event::Paste(_) => return (false, false),
                Event::Mouse(mouse) => return (false, self.image_viewer_mouse(mouse)),
                _ => {}
            }
        }
        if self.attachments.reading && matches!(event, Event::Key(_) | Event::Paste(_)) {
            let cancel = matches!(&event, Event::Key(key)
                if self.keymap.matches(KeyAction::TuiSelectCancel, key));
            if !cancel {
                if let Err(error) = self.attachments.queue(event) {
                    self.status = error.into();
                }
                return (false, true);
            }
            self.status = "Paste cancelled.".into();
            // A shared cancel/clear binding still clears the editor and arms double-press exit.
            if !matches!(&event, Event::Key(key) if self.keymap.matches(KeyAction::AppClear, key)) {
                self.cancel_paste();
                return (false, true);
            }
            self.attachments.cancel();
            // This clear explicitly cancels an unfinished paste, even
            // while we are waiting for an earlier send's receipt.
            if self.screen == Screen::Chat
                && matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Press)
            {
                self.editor.clear();
            }
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let quit = self.dispatch_key(key, actions);
                // Such as the read when /model opens.
                self.send_probe_requests(actions);
                (quit, true)
            }
            Event::Paste(text) => {
                self.cancel_early_enter();
                self.dismiss_reduction();
                // A paste is input other than a focus key, so it leaves
                // Alt+O's item focus, as a typed character does.
                self.focus = None;
                self.agent_panel.focus = None;
                let had_hint = self.input.close_deadline.is_some();
                self.input.disarm_close();
                if self.restoring_inputs
                    || self.input.queue_picker.is_some()
                    || self.input.wake_picker.is_some()
                    || self.input.observer.is_some()
                    || self.media.open()
                    || self.migration.review.is_some()
                    || self.restart.open()
                {
                    return (false, had_hint);
                }
                if self.directory_prompt.is_some()
                    || self.trust_open()
                    || self.anonymous.prompt.is_some()
                    || (self.screen != Screen::Picker && self.probe.modal.is_some())
                {
                    // Keep pasted text and file drops out of the hidden composer.
                    return (false, had_hint);
                }
                if let Some(search) = &mut self.search {
                    search.paste(&text);
                } else if let Some(editor) = &mut self.rename_dialog {
                    if !self.pending {
                        if text.contains(['\n', '\r']) {
                            self.status = "Enter the chat name on one line.".into();
                        } else if let Err(error) = editor.insert(&text) {
                            self.status = error.to_string();
                        } else {
                            self.status.clear();
                        }
                    }
                } else if self.import_prompt.is_some() {
                    // The selector ignores pasted text. It must not reach the
                    // editor hidden behind the question either.
                } else if self.delete_dialog.is_some() || self.picker_delete.is_some() {
                    // Pasted or dropped text is never a confirmation, and it must
                    // not land in the editor behind the dialog.
                    if !self.pending {
                        self.cancel_delete();
                    }
                } else if self.login.dialog.is_some() && self.screen != Screen::Picker {
                    self.paste_login_search(&text);
                } else if (self.models.install_open() || self.models.removal.is_some())
                    && self.screen != Screen::Picker
                {
                    // Model install and removal screens take no text.
                } else if self.models.modal.is_some() && self.screen != Screen::Picker {
                    self.paste_model_search(&text);
                } else if self.permissions.selector.is_some() && self.screen != Screen::Picker {
                    self.paste_permissions_search(&text);
                } else if let Some(modal) = self
                    .settings
                    .as_mut()
                    .filter(|_| self.screen != Screen::Picker)
                {
                    modal.paste(&text);
                } else if self.mcp_takes_paste() || self.reload_shown() {
                    // The `/mcp` manager and the reload box ignore it.
                } else if let Some(tree) = &mut self.tree
                    && !tree.summary_running()
                {
                    tree.paste(&text);
                } else if self.screen == Screen::Chat
                    && (self.session.is_some() || self.fresh.opening.is_some())
                    && !self.switching
                    && let Some(paths) = attachments::dropped_paths(&text)
                {
                    if self.session.is_some() {
                        self.attachments.paste = Some(attachments::Paste::Drop { text, paths });
                    } else {
                        self.paste_before_open();
                    }
                } else {
                    self.insert(&text);
                }
                (false, true)
            }
            Event::Mouse(mouse) => {
                if mouse.kind == MouseEventKind::Down(crossterm::event::MouseButton::Left)
                    && self.flash_at(mouse.column, mouse.row)
                {
                    return (false, false);
                }
                let (consumed, hover) = self
                    .search
                    .as_mut()
                    .map_or((false, false), |search| search.mouse(mouse));
                if consumed {
                    return (false, true);
                }
                let redraw = self.mouse(mouse, actions) || hover;
                self.sync_saved(actions);
                // A click on the settings probe row opens the plan.
                self.send_probe_requests(actions);
                (false, redraw)
            }
            Event::Resize(width, height) => {
                self.media.disarm();
                self.hide_terminal_notice();
                self.removal_visible(false);
                self.restart.visible(false);
                self.reduction_visible(false);
                self.note_size(width, height);
                self.measure_cells();
                (false, true)
            }
            Event::FocusLost => {
                self.media.disarm();
                self.terminal_unfocused = true;
                self.hide_terminal_notice();
                self.removal_visible(false);
                self.restart.visible(false);
                self.reduction_visible(false);
                (false, self.focus_lost())
            }
            Event::FocusGained => {
                let was_unfocused = std::mem::take(&mut self.terminal_unfocused);
                let redraw = self.gent.checked_for_focus()
                    || (was_unfocused
                        && (self
                            .mailbox
                            .as_ref()
                            .is_some_and(|m| m.gent_secret.is_some())
                            || self.gent.busy()
                            || self.models.removal.is_some()
                            || self.restart.open()
                            || self.media.open()
                            || self.reduction_open()
                            || self.terminal_notice().is_some()));
                (false, redraw)
            }
            _ => (false, false),
        }
    }

    /// Close transcript search and drop the mouse selection and flashes
    /// before the terminal leaves fullscreen for a suspend or an external
    /// editor.
    fn before_terminal_stop(&mut self) {
        self.media.disarm();
        self.gent.lost_terminal();
        self.close_image_viewer();
        self.cancel_early_enter();
        self.hide_terminal_notice();
        self.removal_visible(false);
        self.restart.visible(false);
        self.reduction_visible(false);
        self.search = None;
        self.reset_pointer();
        if self.fullscreen {
            self.release_images();
        }
    }

    /// Settings modal clicks and wheel, then the jump button, mouse selection
    /// and transcript wheel scrolling. Returns whether the screen needs a
    /// redraw.
    fn mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        use crossterm::event::MouseButton;
        if self.restart.open() {
            return false;
        }
        if let Some(dialog) = &mut self.input.observer {
            return dialog.mouse(mouse);
        }
        if self.media.open() {
            return self.media_mouse(mouse);
        }
        if let Some(review) = &mut self.migration.review {
            return match mouse.kind {
                MouseEventKind::ScrollUp => review.scroll(-WHEEL_ROWS),
                MouseEventKind::ScrollDown => review.scroll(WHEEL_ROWS),
                _ => false,
            };
        }
        if self.input.wake_picker.is_some() {
            return match mouse.kind {
                MouseEventKind::ScrollUp => self.wake_picker_wheel(false),
                MouseEventKind::ScrollDown => self.wake_picker_wheel(true),
                _ => false,
            };
        }
        if let Some(picker) = &mut self.input.queue_picker {
            return match mouse.kind {
                MouseEventKind::ScrollUp => picker.list.wheel(false),
                MouseEventKind::ScrollDown => picker.list.wheel(true),
                _ => false,
            };
        }
        if self.screen != Screen::Picker && self.models.install_open() {
            return false;
        }
        if self.screen != Screen::Picker
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.click_allocation_tab(mouse.column, mouse.row)
        {
            return true;
        }
        if let Some(modal) = self
            .settings
            .as_mut()
            .filter(|_| self.screen != Screen::Picker)
        {
            let effect = match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => modal.click_at(mouse.column, mouse.row),
                MouseEventKind::Drag(MouseButton::Left) => return modal.drag_gpu(mouse.column),
                MouseEventKind::Up(MouseButton::Left) => {
                    modal.release_gpu();
                    return false;
                }
                MouseEventKind::ScrollUp => modal.wheel(false),
                MouseEventKind::ScrollDown => modal.wheel(true),
                _ => return false,
            };
            self.settings_effect(effect, actions);
            return true;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some((row, columns)) = &self.view.jump_button
            && mouse.row == *row
            && columns.contains(&mouse.column)
            && self.image_at(mouse.column, mouse.row).is_none()
        {
            self.scroll.scroll_to_end();
            return true;
        }
        if self.fullscreen && self.draft_image_mouse(mouse) {
            return true;
        }
        let focused_agent = self.agent_panel.focus.is_some();
        if self.agent_click(mouse, actions) {
            return true;
        }
        let closed_panel = focused_agent && self.agent_panel.focus.is_none();
        if let Some(redraw) = self.composer_mouse(mouse, actions) {
            return redraw || closed_panel;
        }
        if let Some(redraw) = self.select_mouse(mouse, actions) {
            return redraw || closed_panel;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.scroll.scroll_by(WHEEL_ROWS),
            _ => return closed_panel,
        }
        true
    }

    fn clickable_row(&self, column: u16, row: u16) -> Option<usize> {
        let width = self
            .view
            .width
            .saturating_sub(u16::from(self.view.scrollbar));
        if self.screen != Screen::Chat || !self.fullscreen || column >= width {
            return None;
        }
        let row = self.view.shown.start + usize::from(row.checked_sub(self.view.area.y)?);
        self.view.shown.contains(&row).then_some(row)
    }

    fn job_button(&self, row: usize, column: u16) -> Option<JobId> {
        let &(_, id) = self
            .view
            .job_rows
            .iter()
            .find(|(header, _)| *header == row)?;
        if usize::from(column) >= self.view.document.get(row)?.width() {
            return None;
        }
        // A new mailbox sample may already have retired the displayed job.
        crate::agent_lines::background_jobs(self.mailbox.as_ref()?)
            .any(|job| job.id == id)
            .then_some(id)
    }

    fn listing_button(&self, row: usize) -> bool {
        // Blank lines between expanded sections do not toggle the listing.
        self.view.listing.contains(&row)
            && self.view.document.get(row).is_some_and(|line| {
                line.spans
                    .iter()
                    .any(|span| !span.content.trim().is_empty())
            })
    }

    /// Show one more level of the transcript item at a fullscreen cell: a
    /// row opens into its boxes, and a settled tool box, thinking run, or
    /// skill, compaction or branch-summary card toggles as the upstream click does.
    /// A row of the startup listing, collapsed or expanded, expands or
    /// collapses it as Ctrl+O does. Returns whether one was there.
    fn click(&mut self, column: u16, row: u16) -> bool {
        let Some(row) = self.clickable_row(column, row) else {
            return false;
        };
        if let Some(id) = self.job_button(row, column) {
            if !self.job_toggles.remove(&id) {
                self.job_toggles.insert(id);
            }
            return true;
        }
        if self.listing_button(row) {
            self.toggle_tool_output();
            return true;
        }
        if !self.view.transcript.contains(&row) {
            return false;
        }
        self.transcript
            .click(row - self.view.transcript.start, column, self.view.width)
    }

    fn observe_run(&mut self, run: Option<Run>) {
        if self.run.as_ref().map(Run::lease) != run.as_ref().map(Run::lease) {
            self.run_seen_at = run.as_ref().map(|_| self.clock.now_ms());
            self.steps = step_time::Steps::default();
        }
        self.run = run;
    }

    fn is_working(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
    }

    fn sync_monitor_readings(&mut self) {
        let readings = self
            .mailbox
            .as_ref()
            .filter(|_| !self.older)
            .map_or(&[][..], |summary| summary.monitor_readings.as_slice());
        self.transcript
            .set_monitor_readings(self.session.as_ref().map(|chat| chat.id), readings);
    }

    fn finish_command_notice(&mut self, message: &str) {
        self.pending = false;
        self.status.clear();
        self.scroll.scroll_to_end();
        self.notice(safe_text(message));
    }

    fn update(&mut self, update: Update) {
        let update = match update {
            Update::Error { mut message, draft } if crate::terminal::markers::marked(&message) => {
                zeroize::Zeroize::zeroize(&mut message);
                Update::Error {
                    message: "Error detail hidden because it contains secret input.".into(),
                    draft,
                }
            }
            Update::Status(mut status) if crate::terminal::markers::marked(&status) => {
                zeroize::Zeroize::zeroize(&mut status);
                Update::Status("Status hidden because it contains secret input.".into())
            }
            update => update,
        };
        if matches!(
            update,
            Update::Attached { .. } | Update::Picker(_) | Update::AnonymousOpened(_)
        ) {
            self.input.observer = None;
            self.gent.invalidate();
            self.leave_image_frame();
            self.reset_upgrade();
        }
        match update {
            Update::Fresh { id, moved_from, .. } => {
                self.fresh.moved_from = moved_from.filter(|old| self.fresh.id == Some(*old));
                self.fresh.id = Some(id);
            }
            Update::ConfirmFirstTurn {
                target,
                trust,
                revision,
                branch,
                reply,
            } => self.confirm_first_turn(target, &trust, revision, branch, reply),
            Update::FirstTurnRefused { target, message } => {
                if self.fresh.saving(target) {
                    self.fresh.submitting = false;
                    self.update(Update::Error {
                        message,
                        draft: None,
                    });
                }
            }
            Update::FirstTurnDeleted { target, message } => {
                if self.fresh.submitting
                    && self.fresh.saving(target)
                    && let Some(draft) = self.session.clone()
                {
                    // The daemon accepted this input. Discard the preview
                    // without returning a prompt or command to the editor.
                    self.fresh = Default::default();
                    self.input.goal_commands.in_flight = None;
                    self.trust = Default::default();
                    self.submitted_queue_source = None;
                    self.forget_deleted_chat(&draft, &safe_text(&message));
                }
            }
            Update::AnonymousOpened(id) => self.anonymous_opened(id),
            Update::AnonymousLost => {
                self.input.goal_commands = Default::default();
                self.anonymous.wait_since_ms = None;
                self.anonymous.lost = true;
            }
            Update::AnonymousWait(since_ms) => self.anonymous.wait_since_ms = since_ms,
            Update::Attached {
                ephemeral,
                session,
                branch,
                nodes,
                run,
                summaries,
                names,
            } => {
                self.opening_resume = None;
                // The new goal's receipt and notice follow this attach.
                // Keep a pending Ctrl+C until its exact ID is known.
                let awaiting_goal = !ephemeral && self.fresh.attaching_goal(session.id);
                let preview_switch = self
                    .fresh
                    .id
                    .is_some_and(|id| !ephemeral || id == session.id);
                let first = self.bind_first(session.id, ephemeral);
                let awaiting_action = first && self.fresh.saving(session.id);
                if !first
                    && (self.ephemeral || ephemeral)
                    && let Some(old) = self.session.as_ref().filter(|old| old.id != session.id)
                {
                    if preview_switch {
                        // Passing through /new must not lose edits for saved
                        // chats. An abandoned preview cannot be resumed.
                        if self.ephemeral {
                            self.editor.forget_drafts(old.id);
                            self.drafts.remove(&old.id);
                            self.saved_queue_sources.remove(&old.id);
                            self.attachments.forget(old.id);
                        }
                        self.editor.reset_keeping_unsent();
                    } else {
                        self.editor = Editor::new();
                    }
                }
                self.editor.bind_history(session.id);
                // The worker cancels a command when it opens another chat but
                // keeps it when it reattaches the same one, where Esc must
                // still reach it.
                if self
                    .session
                    .as_ref()
                    .is_none_or(|current| current.id != session.id)
                {
                    self.extension_running = None;
                    // The worker stops polling another chat's manager.
                    self.mcp = Default::default();
                    // A reload of the chat left ends without a message.
                    self.reload = None;
                }
                self.ephemeral = ephemeral;
                self.history_cells = Default::default();
                self.transcript.set_ephemeral(ephemeral);
                if !first {
                    self.shells.clear();
                }
                self.resources = ResourceInventory::default();
                self.input.menu.set_inventory(&self.resources);
                self.extension_commands.clear();
                self.extension_issues.clear();
                self.input.menu.set_extension_commands(&[]);
                self.input.menu.close();
                // Summary navigation allows typing throughout. Anonymous
                // navigation cannot use the saved-chat draft cache.
                let keep_editor = (self.branch_summary_working()
                    || (ephemeral && self.anonymous.id == Some(session.id)))
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|current| current.id == session.id);
                self.tree = None;
                self.rename_dialog = None;
                self.delete_dialog = None;
                self.restart.cancel();
                self.picker_delete = None;
                self.picker_notice = None;
                self.picker_flash = None;
                self.focus = None;
                if self.session.is_some() || self.screen == Screen::Picker {
                    self.transcript.clear_notices();
                    if !keep_editor && !first {
                        self.restore_chat_draft(session.id);
                    }
                }
                self.model = None;
                self.models.reattached(session.id);
                self.login = login::Login::default();
                self.usage = None;
                self.pending_context = None;
                // A repeated attach at the same head must preserve a reset
                // after a settings change, even if the user switched back.
                if self
                    .branch
                    .as_ref()
                    .is_none_or(|old| old.id != branch.id || old.head != branch.head)
                {
                    self.totals.restart();
                }
                self.reset_checkout(session.effective_cwd());
                self.observe_messages(&nodes);
                self.agent_panel.attached(&session);
                self.orphaned_draft = None;
                self.session = Some(*session);
                self.branch = Some(branch);
                self.observe_run(run);
                self.input_queue = None;
                self.input.queue_picker = None;
                self.input.wake_picker = None;
                self.media = Default::default();
                self.migration.review = None;
                self.goal = None;
                self.goal_loaded = false;
                self.started_goal = None;
                if !first {
                    self.input.goal_pause = None;
                }
                self.agent = None;
                self.job_toggles.clear();
                self.mailbox = None;
                self.sync_monitor_readings();
                self.transcript.set_agent_names(&names);
                self.retry_stored_images_on_attach();
                self.transcript.replace(&nodes);
                self.replace_tool_summaries(summaries);
                for error in std::mem::take(&mut self.held_errors) {
                    self.transcript.add_error_before_history(error);
                }
                self.reset_selection();
                self.nodes = nodes;
                self.restore_recovery_block();
                self.steps = step_time::Steps::default();
                self.preview = None;
                self.stream = stream::Inspection::default();
                self.reset_saved();
                self.screen = Screen::Chat;
                self.scroll.scroll_to_end();
                self.older = false;
                self.pending = awaiting_action || awaiting_goal;
                self.permissions_attached();
                if self.anonymous.active() {
                    self.status.clear();
                    self.notice(anonymous::NOTICE.into());
                } else {
                    self.status = "Attached. /quit detaches. /pause pauses active work.".into();
                }
                self.show_startup_error();
                self.switching = awaiting_action;
                self.directory_attached();
            }
            Update::History {
                branch,
                nodes,
                older,
                summaries,
                names,
            } => {
                // New nodes on the live branch leave a scrolled or held view
                // where it is. Another branch or history page
                // starts at its end.
                let live = !older
                    && !self.older
                    && self
                        .branch
                        .as_ref()
                        .is_some_and(|current| current.id == branch.id);
                if !live {
                    self.leave_image_frame();
                }
                if !older {
                    if self
                        .branch
                        .as_ref()
                        .is_some_and(|current| current.id != branch.id)
                    {
                        self.totals.restart();
                        self.usage = None;
                        self.pending_context = None;
                        self.model = None;
                    }
                    self.observe_messages(&nodes);
                    // History can arrive a frame before the queue refresh.
                    // Both ordinary and answered inputs keep their IDs on delivery.
                    self.retain_queued_previews(Some(branch.id), |item| {
                        !nodes.iter().any(|node| Some(node.id) == item.id)
                    });
                }
                self.shells.retain(|record| {
                    record.request.branch_id == branch.id
                        && !nodes.iter().any(|node| node.id.0 == record.request.id.0)
                });
                if self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.id == branch.session_id)
                {
                    self.transcript.refresh_agent_names(&names);
                } else {
                    self.transcript.set_agent_names(&names);
                }
                self.branch = Some(branch);
                if live {
                    self.transcript.follow(&self.nodes, &nodes);
                    self.finish_steps(&nodes);
                } else {
                    self.steps = step_time::Steps::default();
                    self.transcript.replace(&nodes);
                }
                self.observe_history(&nodes, older);
                self.replace_tool_summaries(summaries);
                self.nodes = nodes;
                self.older = older;
                if !live {
                    self.sync_monitor_readings();
                }
                if live {
                    self.retain_saved();
                } else {
                    self.reset_saved();
                }
                if !live {
                    self.stream = stream::Inspection::default();
                    self.scroll.scroll_to_end();
                    self.reset_selection();
                }
                if older {
                    self.status = "Older history page. /older continues backward; /latest returns to the live tail.".into();
                }
            }
            Update::Session(session)
                if session.archived
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|current| current.id == session.id) =>
            {
                if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) && !self.ephemeral {
                    // Close the transfer while its original editor is
                    // still active, recovering edits but never queued Enter.
                    if self.attachments.reading {
                        self.cancel_paste();
                    }
                    self.orphaned_draft =
                        if self.screen == Screen::Chat && self.picker_rename.is_none() {
                            // Up can hide the only copy of an unfinished queue edit.
                            Some(self.editor.unfinished_draft().0.to_owned())
                        } else {
                            self.drafts.get(&session.id).cloned()
                        }
                        .filter(|text| !text.is_empty());
                }
                self.forget_deleted_chat(&session, "This chat was deleted in another client.");
            }
            Update::Session(session) => self.update_session_metadata(session),
            Update::Checkout {
                session_id,
                cwd,
                label,
            } => {
                if self.paths.as_ref().is_some_and(RuntimePaths::is_remote)
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.id == session_id && s.effective_cwd() == cwd)
                {
                    self.git_branch = label;
                }
            }
            Update::ReducedContext { request, result } => self.reduction_reply(request, result),
            Update::ModelLoad {
                session_id,
                model,
                load,
                observed,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.models.load = Some((model, load, observed));
                }
            }
            Update::ChatModels {
                session_id,
                state,
                change,
                error,
            } => {
                if let Some(error) = &error
                    && state.is_none()
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.id == session_id)
                {
                    self.login_unavailable(error);
                }
                self.chat_models_update(session_id, state, change, error);
            }
            Update::ProviderCheck {
                session_id,
                provider,
                result,
            } => self.provider_checked(session_id, provider, result),
            Update::SessionStatsFailed(session_id) => {
                if self.session.as_ref().is_some_and(|s| s.id == session_id) {
                    if self.status == COUNTING_CHAT {
                        self.status.clear();
                    }
                    self.notice("Could not read chat statistics. Try /session again.".into());
                }
            }
            Update::SessionStats { session_id, stats } => {
                if let Some(session) = self.session.as_ref().filter(|s| s.id == session_id) {
                    if self.status == COUNTING_CHAT {
                        self.status.clear();
                    }
                    let file = if self.ephemeral {
                        "In-memory".into()
                    } else {
                        self.paths.as_ref().map_or_else(
                            || "journal.sqlite3".into(),
                            |paths| paths.database().display().to_string(),
                        )
                    };
                    self.transcript
                        .show_session_stats(session, &file, stats, self.models.state());
                    self.scroll.scroll_to_end();
                }
            }
            Update::Renamed(session) => {
                // The picker renames another chat without a word in the open one, which keeps
                // an ephemeral chat's new name out of a persistent chat's debug log.
                if self
                    .session
                    .as_ref()
                    .is_some_and(|current| current.id == session.id)
                {
                    self.transcript.add_notice(
                        format!("Chat renamed to {}", safe_text(&session.name)),
                        false,
                    );
                }
                self.update_session_metadata(session);
                self.rename_dialog = None;
                self.finish_picker_rename();
            }
            Update::Deleted(session) => {
                let notice = format!("Deleted chat {}.", self.chat_label(&session));
                self.forget_deleted_chat(&session, &notice);
            }
            Update::Branch(branch) => {
                if self
                    .branch
                    .as_ref()
                    .is_none_or(|current| current.id != branch.id)
                {
                    self.leave_image_frame();
                }
                self.branch = Some(branch);
            }
            Update::Totals {
                session_id,
                usage,
                counting,
            } => self.totals.chat(session_id, usage, counting),
            Update::ToolSummaries(summaries) => {
                for summary in summaries {
                    self.tool_summaries.insert(summary.call_id.clone(), summary);
                }
                self.transcript.set_summaries(&self.tool_summaries);
            }
            Update::ToolPatch {
                tool_id,
                view,
                serial,
            } => self.patches.insert(tool_id, view, serial),
            Update::ToolPatchFailed(tool_id) => self.patches.failed(tool_id),
            Update::ToolPatchSupport(supported) => {
                self.patches.unsupported = !supported;
                if supported {
                    self.patches.retry();
                }
                self.patches.resend();
            }
            Update::Run(run) => {
                self.observe_interruption(run.as_ref());
                self.observe_retry_end(run.as_ref());
                self.permissions_after_run(run.as_ref());
                if self.preview.as_ref().is_some_and(|preview| {
                    run.as_ref().is_none_or(|run| run.lease() != preview.lease)
                }) {
                    self.clear_stream();
                }
                if run
                    .as_ref()
                    .is_none_or(|run| !matches!(run.state, RunState::Running | RunState::Waiting))
                {
                    self.clear_stream();
                    self.steps = step_time::Steps::default();
                    self.gpu_wait = None;
                }
                self.observe_run(run);
            }
            Update::EngineRestarted(result) => self.engine_restarted(result),
            Update::GpuWait(message) => self.gpu_wait = message,
            Update::Pool(pool) => {
                self.probe.pool = pool;
                self.probe.pool_notice(pool.and_then(PoolStatus::notice));
                if let Some(modal) = &mut self.settings {
                    modal.follow_pool(pool);
                }
            }
            Update::Capacity {
                status,
                generation,
                requested,
            } => {
                let refused = requested && status.is_err();
                let said = self.probe.update(
                    status,
                    generation,
                    requested,
                    self.clock.since(self.started),
                );
                if self.status == CANCELLING_PROBE && (refused || !self.probe.reviewed_run_active())
                {
                    self.status.clear();
                }
                match said {
                    Some(probe::Said::Notice(message))
                        if self.probe.modal.is_none() && !self.models.shown() =>
                    {
                        self.notice(safe_text(&message));
                    }
                    Some(probe::Said::Notice(message) | probe::Said::Status(message)) => {
                        self.status = safe_text(&message);
                    }
                    None => {}
                }
                self.models.probing = self.probe.running().is_some();
                self.models.memory = self.probe.memory();
                if let Some(modal) = &mut self.models.modal {
                    modal.probe_model = self.probe.model().map(str::to_owned);
                }
            }
            Update::ModelJobs(update) => self.model_jobs_update(update),
            Update::ModelRemoval { request, result } => self.model_removal_update(request, result),
            Update::Preview(preview) => {
                let Some(run) = self.run.as_ref().filter(|run| run.lease() == preview.lease) else {
                    return;
                };
                let running = matches!(run.state, RunState::Running | RunState::Waiting);
                self.run_notices(preview.lease, &preview.notices);
                if running {
                    if preview.settled_tools.is_some() {
                        self.input
                            .goal_commands
                            .advance(preview.lease, preview.settled_tools);
                    }
                    self.steps.observe(
                        self.preview.as_ref(),
                        &preview,
                        self.clock.since(self.started),
                    );
                    self.note_wait(&preview);
                    if preview.cache_apart.is_some()
                        || self.preview_cache_apart.is_none()
                        || self.preview.as_ref().is_none_or(|old| {
                            old.stream_id != preview.stream_id || old.lease != preview.lease
                        })
                    {
                        self.preview_cache_apart = preview.cache_apart.or_else(|| {
                            self.effective_profile()
                                .map(|profile| TokenUsage::cache_apart_for(Some(&profile.model)))
                        });
                    }
                    self.preview_head = self.transcript.latest_id();
                    if preview.phase != TurnPhase::Generating
                        || self.preview.as_ref().is_none_or(|before| {
                            before.stream_id != preview.stream_id || before.lease != preview.lease
                        })
                    {
                        self.end_stream();
                    }
                    self.preview = Some(preview);
                }
            }
            Update::EndedRunNotices { lease, notices } => self.run_notices(lease, &notices),
            Update::ActiveEphemeral(active) => {
                if self.screen == Screen::Picker {
                    let selected = self
                        .filtered_rows()
                        .get(self.selected)
                        .map(|row| row.session.id);
                    self.rows
                        .retain(|row| !row.ephemeral || active.contains(&row.session.id));
                    let rows = self.filtered_rows();
                    self.selected = selected
                        .and_then(|id| rows.iter().position(|row| row.session.id == id))
                        .unwrap_or_else(|| self.selected.min(rows.len().saturating_sub(1)));
                    if self
                        .picker_rename
                        .as_ref()
                        .is_some_and(|(s, _)| !self.rows.iter().any(|row| row.session.id == s.id))
                    {
                        self.finish_picker_rename();
                    }
                }
            }
            Update::Resources {
                session_id,
                inventory,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    let menu_open = self.input.menu.open();
                    self.input.menu.set_inventory(&inventory);
                    if menu_open {
                        self.refresh_completion();
                    }
                    self.resources = inventory;
                }
            }
            #[cfg(any(test, feature = "native-secrets"))]
            Update::ReviewBoundary(_) => {}
            // Only the event loop can hand off the real terminal. Dropping
            // an unhandled entry returns it to the worker for reconciliation.
            Update::GentEntry(_) => {}
            Update::GentFinished {
                session_id,
                review,
                acknowledged,
            } => {
                self.gent_finished(session_id, review, acknowledged);
            }
            Update::MemoryMigration { session_id, result } => {
                self.migration_answered(session_id, result)
            }
            Update::Reloaded { session_id, result } => self.reload_answered(session_id, result),
            update @ (Update::TrustQuestion { .. }
            | Update::TrustAnswered(_)
            | Update::TrustDialog { .. }
            | Update::TrustSaved { .. }
            | Update::Trust { .. }) => self.trust_update(update),
            Update::McpSession { session_id, update } => self.mcp_update(session_id, update),
            Update::ExtensionCommands { session_id, result } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.set_extension_commands(result);
                }
            }
            Update::ExtensionCommandsRefreshed { session_id, result } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.refresh_extension_commands(result);
                }
            }
            Update::ExtensionCommandCancelled {
                session_id,
                command,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.extension_running = None;
                    self.status = format!("Cancelled /{}.", safe_text(&command));
                }
            }
            Update::ExtensionCommand {
                session_id,
                command,
                result,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.show_extension_outcome(&command, result);
                }
            }
            Update::Picker(rows) => {
                self.opening_resume = None;
                self.input.menu.close();
                // A standalone resume searches every project. The picker
                // opened from a chat starts in the current folder.
                self.picker_all = self.session.is_none()
                    || self.paths.as_ref().is_some_and(RuntimePaths::is_remote);
                self.picker_collapsed = rows
                    .iter()
                    .filter(|row| row.coordination.history_only())
                    .map(|row| row.session.id)
                    .collect();
                self.picker_watch = network::PickerWatch::new(&rows);
                self.rows = rows;
                self.selected = 0;
                self.screen = Screen::Picker;
                self.editor.set_text("").expect("empty input");
                self.picker_rename = None;
                self.picker_delete = None;
                self.delete_dialog = None;
                self.restart.cancel();
                self.status = self.picker_notice.take().unwrap_or_else(|| {
                    "Search chats. Enter attaches without starting a turn; Esc returns.".into()
                });
                self.pending = false;
                self.switching = false;
            }
            Update::TreePage { page, after } => self.tree_page(*page, after),
            Update::TreeApplied {
                session_id,
                mutation,
                draft,
            } if self
                .session
                .as_ref()
                .is_some_and(|session| session.id == session_id) =>
            {
                if self.editor.is_empty()
                    && let Some(draft) = draft
                {
                    // History can contain imported messages and command-like
                    // text. Only a new draft should interpret command prefixes.
                    let _ = self.editor.set_draft(&draft, Some(QueuedText::Literal));
                }
                self.notice(
                    match mutation {
                        network::TreeMutation::Navigate(_) => "Navigated to selected point",
                        network::TreeMutation::Fork(_) => "Forked to new session",
                        network::TreeMutation::Clone => "Cloned to new session",
                    }
                    .into(),
                );
            }
            Update::TreeApplied { .. } => {}
            Update::Shell(record) => {
                self.accept_first_shell(&record.request);
                self.update_shell(*record);
            }
            Update::ShellProblem { request, message } => self.shell_problem(request, message),
            Update::Clipboard { message, copied } => {
                self.pending = false;
                // Ctrl+X in fullscreen confirms with a flash; `/copy`, the
                // tree and every failure keep the transcript notice.
                if std::mem::take(&mut self.copy_flash) && copied {
                    self.screen_flash(selection::COPIED, selection::FLASH_DURATION);
                } else {
                    self.notice(safe_text(&message));
                }
            }
            Update::TreeLabelSaved { node, branch } => self.tree_label_saved(*node, branch),
            Update::BranchSummary { id, state } => self.update_branch_summary(id, state),
            Update::Compaction { id, state } => self.update_compaction(id, state),
            Update::SubmittingAttachments(id, files) => {
                self.attachments.submitted = Some((id, files));
            }
            Update::Accepted | Update::SteeringAccepted { .. } => {
                self.prompt_in_transit = None;
                if let Update::SteeringAccepted {
                    waiting_for_workspace,
                    branch_id,
                    input_id,
                    preview,
                    images,
                } = update
                {
                    self.accept_steering(
                        branch_id,
                        input_id,
                        preview,
                        images,
                        waiting_for_workspace,
                    );
                }
                self.attachments.submitted = None;
                self.submitted_queue_source = None;
                if !self.attachments.is_empty()
                    && let Some(session) = &self.session
                {
                    let keep = self
                        .attachments
                        .editor_files(session.id, &self.editor, None);
                    self.attachments.replace(session.id, keep);
                }
                self.pending = false;
                self.status.clear();
            }
            Update::InputQueue { branch_id, items } => {
                let items = queued_draft::masked_previews(items);
                // A queue update can arrive between painting and choosing
                // the next image to fetch or enlarge from that frame.
                if self.input_queue.as_ref().is_some_and(|(id, old)| {
                    (*id != branch_id || old != &items)
                        && old.iter().any(|item| !item.images.is_empty())
                }) {
                    self.images.chat_frame = false;
                }
                // A changed queue must never turn an existing draft into a new send.
                // Keep its ID until the draft is explicitly cleared or accepted.
                if self.branch.as_ref().is_some_and(|b| b.id == branch_id)
                    && let Some(draft) = self.editing_queued()
                    && !Self::sole_draft(&items, draft)
                {
                    self.status = queued_draft::STALE.into();
                }
                self.input_queue = Some((branch_id, items));
            }
            Update::QueuedDraft {
                session_id,
                branch_id,
                draft,
                input,
            } => {
                self.offer_queued_draft(session_id, branch_id, draft, *input);
            }
            Update::RestoredInputs(items) => {
                if self.restore_filtered_queue(&items, None) {
                    return;
                }
                if let Some(session) = &self.session {
                    self.attachments.restore(
                        session.id,
                        items
                            .iter()
                            .flat_map(|i| i.attachments.iter().cloned())
                            .map(quip_runtime::prompt::Attachment::stored)
                            .collect(),
                    );
                }
                self.pending = false;
                self.restoring_inputs = false;
                if items.is_empty() {
                    self.status = "No queued messages to restore".into();
                } else {
                    self.retain_queued_previews(None, |preview| {
                        !items.iter().any(|input| Some(input.id) == preview.id)
                    });
                    self.restore_queue_text(&items, false);
                }
            }
            Update::RestoredAfterPause { branch_id, items } => {
                self.restore_after_pause(branch_id, items);
            }
            // The earlier Accepted already settled this command. A new
            // one can be waiting for its own receipt by now.
            Update::MailDelivery(message) => self.notice(safe_text(&message)),
            Update::AgentNotice(message) => self.finish_command_notice(&message),
            Update::GoalNotice(message) => {
                self.input.goal_commands.in_flight = None;
                self.finish_command_notice(&message);
            }
            Update::GoalQueued(session_id, id, message) => {
                self.input.goal_commands.in_flight = None;
                if let Some(branch) = self
                    .branch
                    .as_ref()
                    .filter(|branch| branch.session_id == session_id)
                {
                    self.input.goal_commands.queued(branch, id);
                }
                // Bind an early clear and release the editor together.
                // A later clear can use the refreshed waiting goal.
                self.finish_command_notice(&message);
            }
            Update::GoalStarted(session_id, id) => {
                self.input.goal_commands.in_flight = None;
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.started_goal = Some(id);
                    if let Some(branch) = &self.branch {
                        self.input.goal_commands.started(branch, id);
                    }
                    if let Some(interrupt::GoalPause::Starting { pause }) = self.input.goal_pause {
                        self.input.goal_pause =
                            pause.then_some(interrupt::GoalPause::AfterReceipt(session_id, id));
                    }
                }
            }
            Update::GoalCard { session_id, goal } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.goal = goal.clone();
                    self.goal_loaded = true;
                    self.started_goal = None;
                }
                if let Some(row) = self
                    .rows
                    .iter_mut()
                    .find(|row| row.session.id == session_id)
                {
                    row.goal = goal;
                }
            }
            Update::AgentCard { session_id, agent } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.agent = agent;
                }
            }
            Update::TimerCancelled { timer, cancelled } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.id == timer.session_id)
                {
                    self.pending = false;
                    if let Some(summary) = &mut self.mailbox
                        && summary.timer == Some(timer.invocation)
                    {
                        summary.timer = None;
                    }
                    self.status = if cancelled {
                        "Timer cancelled."
                    } else {
                        "That timer is no longer waiting. Check the current work."
                    }
                    .into();
                }
            }
            Update::AgentsCancelled {
                session_id,
                assignments,
                count,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|chat| chat.id == session_id)
                {
                    self.pending = false;
                    if let Some(summary) = &mut self.mailbox {
                        summary.combined_milli_tokens_per_second = None;
                        summary.active_agents.retain(|child| {
                            !child
                                .assignment_event
                                .is_some_and(|event| assignments.contains(&(child.agent_id, event)))
                        });
                    }
                    self.status = match count {
                        0 => "Those agents are no longer active.".into(),
                        1 => "Cancelled one agent and its children.".into(),
                        n => format!("Cancelled {n} agents and their children."),
                    };
                }
            }
            Update::WakeTimerCancelled { timer, cancelled } => {
                self.wake_cancelled(timer, cancelled);
            }
            Update::MailboxSummary {
                session_id,
                summary,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    if let Some(summary) = &summary {
                        self.transcript.fill_active_names(&summary.active_agents);
                    }
                    let readings_changed = self.mailbox.as_ref().map(|m| &m.monitor_readings)
                        != summary.as_ref().map(|m| &m.monitor_readings);
                    self.media
                        .refresh(summary.as_deref().and_then(|m| m.media_review));
                    self.job_toggles.retain(|id| {
                        summary
                            .as_ref()
                            .is_some_and(|mail| mail.jobs.iter().any(|job| job.id == *id))
                    });
                    self.mailbox = summary;
                    if readings_changed {
                        self.sync_monitor_readings();
                    }
                }
            }
            Update::Upgrade { draft } => {
                self.close_image_viewer();
                self.restart = Default::default();
                self.upgrade_required = true;
                if draft
                    .as_deref()
                    .is_some_and(crate::terminal::markers::marked)
                {
                    self.update(Update::Error {
                        message: String::new(),
                        draft,
                    });
                    return;
                }
                // A background refresh can lose the connection after Enter
                // but before the worker reads the queued prompt. Preserve
                // its receipt state until the worker replies or we reopen.
                if draft.is_none() && self.prompt_in_transit.is_some() {
                    self.status = "Quip updated. Reopening this chat…".into();
                    return;
                }
                // A refused prompt and a newly typed draft can coexist. Only
                // the latter fits in the live editor during replacement.
                if !self.editor.is_empty()
                    && !self.fresh.submitting
                    && let (Some(session), Some(text)) = (&self.session, &draft)
                {
                    self.rejected_for_update =
                        Some((session.id, text.clone(), self.submitted_queue_source));
                }
                self.update(Update::Error {
                    message: "Quip updated. Reopening this chat…".into(),
                    draft,
                });
            }
            Update::Error { message, .. } if self.fresh.submitting => {
                // An unrelated background failure must never release an
                // unresolved turn for resubmission under a different ID.
                self.status = safe_text(&message);
            }
            Update::Error { message, draft } => {
                self.prompt_in_transit = None;
                self.input.goal_commands.in_flight = None;
                self.directory_resend = None;
                let draft = self.reject_first().or(draft);
                let (message, draft) = if draft
                    .as_deref()
                    .is_some_and(crate::terminal::markers::marked)
                {
                    self.submitted_queue_source = None;
                    self.attachments.submitted = None;
                    self.discard_public_input();
                    (self.status.clone(), None)
                } else {
                    (message, draft)
                };
                self.compaction = None;
                self.delete_dialog = None;
                self.restart.cancel();
                self.copy_flash = false;
                if self.picker_delete.take().is_some() && self.screen == Screen::Picker {
                    // A failed picker delete shows in red in the header.
                    self.pending = false;
                    self.switching = false;
                    self.flash(safe_text(&message), delete::FlashKind::Error);
                    return;
                }
                // A failed picker reload after a delete must not leave its
                // notice behind for a later, unrelated picker.
                self.picker_notice = None;
                let draft = draft.filter(|text| !text.is_empty());
                if draft.is_some()
                    && let Some((id, files)) = self.attachments.submitted.take()
                {
                    if self.rejected_for_update.is_some() {
                        // The refused text is held outside the editor until
                        // reopening. Keep its labels reserved during pastes.
                        self.attachments.restore(id, files.clone());
                        self.attachments.submitted = Some((id, files));
                    } else {
                        self.attachments.restore(id, files);
                    }
                }
                self.pending = false;
                self.restoring_inputs = false;
                self.switching = false;
                self.status = safe_text(&message);
                if let Some(text) = draft {
                    let queued = self.submitted_queue_source.take();
                    if self.editor.is_empty() {
                        let _ = self.editor.set_draft(&text, queued);
                    } else if self.editor.history_draft().is_none()
                        || self.rejected_for_update.is_none()
                    {
                        // Reopening restores a refused prompt separately.
                        self.editor.record_recovered(&text, queued);
                        self.status
                            .push_str(" Previous prompt kept in input history.");
                    }
                }
            }
            Update::Status(status) => self.status = safe_text(&status),
            Update::Connection(view) => {
                let changed = self.connection.is_some() != view.is_some();
                if view.is_some() {
                    if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
                        self.git_branch = None;
                    }
                    self.close_image_viewer();
                    self.restart.cancel();
                }
                self.connection = view;
                if changed {
                    self.models.load = None;
                    self.catalog_connection_changed();
                }
            }
            Update::ServiceNotice(notice) => self.service_notice = notice,
            Update::SkillLoadFailed(message) => self.transcript.add_error(message),
            Update::Transferred(message) => {
                self.pending = false;
                self.switching = false;
                self.status.clear();
                self.transcript.add_notice(message, true);
            }
            Update::TransferFailed(message) => {
                self.pending = false;
                self.switching = false;
                self.status.clear();
                self.transcript.add_error(format!("Error: {message}"));
            }
            Update::ImportDirectoryMissing { recorded, fallback } => {
                self.ask_import_directory(recorded, fallback);
            }
            Update::ImageDimensions(read) => self.transcript.set_image_dimensions(read),
            Update::ImageFetched(sha256, protocol, outcome, scope) => {
                if self.owns_image_read(&scope) {
                    self.image_fetched(sha256, protocol, outcome);
                }
            }
            Update::ImageReadStopped(scope) => {
                if self.owns_image_read(&scope) {
                    self.leave_image_frame();
                }
            }
            Update::Copied(result) => self.copied(result),
            Update::LinkFailed(error) => self.link_failed(error),
            Update::DirectoryMissing(question) => {
                self.prompt_in_transit = None;
                self.ask_directory(question);
            }
            Update::DirectoryFailed { message, startup } => {
                self.directory_failed(message, startup);
            }
            Update::StatusNotice(message) => self.directory_notice(message),
            Update::Warning(message) => self.transcript.add_warning(message),
            Update::ChatFlagsFailed(message) => {
                self.transcript.add_error(format!("Error: {message}"));
            }
            Update::Environment(report) => self.show_environment(*report),
            Update::MoveUnchanged(message) => {
                self.pending = false;
                self.switching = false;
                self.status = safe_text(&message);
            }
            Update::EnvironmentRefreshed(message) => self.environment_refreshed(message),
        }
        self.transcript.set_streaming_reply(self.streaming_reply());
    }

    /// Ask the worker to read the dimensions of tool-result images that entered the
    /// transcript, one batch at a time, when its queue has room.
    fn read_image_dimensions(&mut self, actions: &mpsc::Sender<Action>) {
        if let Ok(permit) = actions.try_reserve() {
            let sources = self.transcript.image_reads(IMAGE_READS_PER_BATCH);
            if !sources.is_empty() {
                permit.send(Action::ImageDimensions(sources));
            }
        }
    }

    /// Copy the last assistant reply. With `flash`, a successful copy flashes
    /// `Copied!` instead of adding a notice, as Ctrl+X does in fullscreen.
    fn copy_last_assistant(&mut self, actions: &mpsc::Sender<Action>, flash: bool) -> bool {
        if self.pending {
            return false;
        }
        if let Some(session) = &self.session {
            self.pending = self.send(actions, Action::CopyLastAssistant(session.id));
            self.copy_flash = self.pending && flash;
            self.pending
        } else {
            self.notice("No agent messages to copy yet.".into());
            true
        }
    }

    fn notice(&mut self, message: String) {
        self.transcript.add_notice(message, false);
    }

    /// Leave a deleted chat (and any delegated rows below it) without keeping
    /// drafts, attachments, cards, or transcript state that belonged to it.
    fn forget_deleted_chat(&mut self, session: &Session, notice: &str) {
        self.input.goal_commands.forget(session.id);
        let family =
            |row: &PickerRow| row.session.id == session.id || row.session.root_id == session.id;
        let ephemeral = self
            .rows
            .iter()
            .any(|row| row.session.id == session.id && row.ephemeral);
        // A delegated chat can be attached before its picker row arrives.
        let leaving = self
            .session
            .as_ref()
            .filter(|current| current.id == session.id || current.root_id == session.id)
            .map(|current| current.id);
        let removed: HashSet<_> = self
            .rows
            .iter()
            .filter(|row| family(row))
            .map(|row| row.session.id)
            .chain([session.id])
            .chain(leaving)
            .collect();
        self.rows.retain(|row| !family(row));
        self.selected = self
            .selected
            .min(self.filtered_rows().len().saturating_sub(1));
        for &id in &removed {
            self.drafts.remove(&id);
            self.saved_queue_sources.remove(&id);
            self.attachments.forget(id);
            self.editor.forget_drafts(id);
            self.picker_collapsed.remove(&id);
        }
        if self
            .attachments
            .submitted
            .as_ref()
            .is_some_and(|(id, _)| removed.contains(id))
        {
            self.attachments.submitted = None;
        }
        let left = leaving.is_some();
        if left {
            self.leave_image_frame();
            self.input.disarm_close();
            self.session = None;
            self.history_cells = Default::default();
            self.branch = None;
            self.run = None;
            self.goal = None;
            self.started_goal = None;
            self.input.goal_pause = None;
            self.agent = None;
            self.job_toggles.clear();
            self.mailbox = None;
            self.sync_monitor_readings();
            self.agent_panel = Default::default();
            self.preview = None;
            self.stream = stream::Inspection::default();
            self.reset_saved();
            self.input_queue = None;
            self.input.queue_picker = None;
            self.input.wake_picker = None;
            self.input.observer = None;
            self.media = Default::default();
            self.migration.review = None;
            self.restoring_inputs = false;
            self.shells.clear();
            self.tree = None;
            self.compaction = None;
            self.rename_dialog = None;
            self.show_default_model = false;
            self.models = models::Controls::default();
            self.model = None;
            self.usage = None;
            self.pending_context = None;
            self.totals = Default::default();
            self.resources = ResourceInventory::default();
            self.input.menu.set_inventory(&self.resources);
            self.extension_commands.clear();
            self.extension_issues.clear();
            self.extension_running = None;
            self.input.menu.set_extension_commands(&[]);
            self.input.menu.close();
            self.transcript.replace(&[]);
            self.reset_selection();
            self.nodes.clear();
            self.transcript.clear_notices();
            self.editor.reset_keeping_unsent();
            self.ephemeral = false;
            self.transcript.set_ephemeral(false);
            self.git_branch = None;
            self.git_watch = git::Watch::default();
            self.older = false;
            self.scroll.scroll_to_end();
            // The picker replaces the transcript, so a search, an import
            // question, or settings over it would otherwise be hidden. The
            // worker drops a staged import. A settings save in flight keeps
            // its modal, which closes itself when the save finishes.
            self.search = None;
            self.import_prompt = None;
            self.mcp = Default::default();
            self.login = login::Login::default();
            self.directory_prompt = None;
            // The saves of settings that save at once still finish, and a
            // refused one still restores the value it replaced.
            self.loading_settings = None;
            if !self.settings_pending() {
                self.settings = None;
            }
        }
        if self
            .picker_rename
            .as_ref()
            .is_some_and(|(row, _)| row.id == session.id || row.root_id == session.id)
        {
            self.finish_picker_rename();
        }
        self.delete_dialog = None;
        self.restart.cancel();
        self.picker_delete = None;
        self.pending = false;
        self.switching = false;
        // Leaving the attached chat reloads the picker, which would replace
        // the notice. A picker row delete keeps the picker, its query, scope,
        // and nearest selection, so no reload follows it, and
        // its result shows for a moment in the header.
        if left {
            self.status = notice.to_owned();
            self.picker_notice = Some(notice.to_owned());
        } else {
            self.flash_naming(notice, delete::FlashKind::Done, ephemeral);
        }
    }

    fn reset_checkout(&mut self, cwd: &str) {
        // A remote path can exist on the client and point to unrelated work.
        self.git_branch = if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            None
        } else {
            self.git_watch.reset(Path::new(cwd))
        };
    }

    fn update_session_metadata(&mut self, session: Session) {
        if session.archived {
            self.input.goal_commands.forget(session.id);
        }
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.session.id == session.id)
        {
            row.session = session.clone();
        }
        if let Some(current) = self
            .session
            .as_ref()
            .filter(|current| current.id == session.id)
        {
            // Another client continued the chat in another directory, or a
            // refresh moved it: the footer's branch follows where it runs.
            let branch_changed = current.active_branch != session.active_branch;
            if current.effective_cwd() != session.effective_cwd() {
                self.reset_checkout(session.effective_cwd());
            }
            if branch_changed {
                self.leave_image_frame();
            }
            self.session = Some(session);
        }
    }

    /// The facts sent with a history window replace those of the last one.
    fn replace_tool_summaries(&mut self, summaries: Vec<ToolSummary>) {
        self.tool_summaries = summaries
            .into_iter()
            .map(|summary| (summary.call_id.clone(), summary))
            .collect();
        self.transcript.set_summaries(&self.tool_summaries);
    }

    fn observe_messages(&mut self, nodes: &[ConversationNode]) {
        let gap = self.totals.read(nodes);
        // Keep cumulative totals, but never look through a checkpoint
        // for a measurement of the new prompt. A checkpoint may be the
        // only new node, including on reattach after manual compaction.
        for node in nodes.iter().rev() {
            match &node.payload {
                NodePayload::Compaction { .. } => {
                    self.usage = None;
                    self.pending_context = Some("Compacted · awaiting count");
                    return;
                }
                NodePayload::Message(message) if message.role == Role::Assistant => {
                    let Some(usage) = &message.usage else {
                        continue;
                    };
                    if usage.prompt(TokenUsage::cache_apart_for(message.model.as_deref())) == 0 {
                        continue;
                    }
                    self.model = message.model.clone();
                    self.usage = Some(usage.clone());
                    self.pending_context = None;
                    return;
                }
                _ => {}
            }
        }
        // Reconnect can land more than a page past a checkpoint. If
        // this window has no measurement and misses part of the path,
        // neither zero nor an earlier window's count is trustworthy.
        if (gap || (self.usage.is_none() && self.pending_context.is_none()))
            && nodes.first().is_some_and(|node| node.parent.is_some())
        {
            self.usage = None;
            self.pending_context = Some("Awaiting context count");
        }
    }

    /// Switching with an empty editor or a submitted command consumes the
    /// current draft. Unclaimed edits displaced by an update still own
    /// their attachments while they wait in this chat's history.
    fn clear_cached_draft(&mut self, id: SessionId) {
        self.drafts.remove(&id);
        self.saved_queue_sources.remove(&id);
        let keep = self.unsent_files(id, None);
        self.attachments.replace(id, keep);
    }

    fn unsent_files(
        &self,
        id: SessionId,
        active: Option<&str>,
    ) -> Vec<quip_runtime::prompt::Attachment> {
        let unsent: Vec<_> = self
            .editor
            .unsent_for(id)
            .map(|(text, _)| text)
            .chain(active)
            .map(Some)
            .collect();
        self.attachments.selected_by_any(id, &unsent)
    }

    fn save_draft(&mut self) -> bool {
        if self.anonymous.active() {
            return true;
        }
        if let Some(session) = &self.session {
            let (text, source) = self.editor.unfinished_draft();
            if crate::terminal::markers::marked(text) {
                self.discard_public_input();
                return false;
            }
            if text.is_empty() {
                self.clear_cached_draft(session.id);
                return true;
            }
            let other_bytes: usize = self
                .drafts
                .iter()
                .filter(|(id, _)| **id != session.id)
                .map(|(_, text)| text.len())
                .sum();
            if other_bytes.saturating_add(text.len()) > 8 * 1024 * 1024
                || (self.drafts.len() >= 32 && !self.drafts.contains_key(&session.id))
            {
                self.status = "Draft cache is full (8 MiB/32 chats); save or clear this draft before switching.".into();
                return false;
            }
            self.drafts.insert(session.id, text.to_owned());
            if let Some(draft) = source {
                self.saved_queue_sources.insert(session.id, draft);
            } else {
                self.saved_queue_sources.remove(&session.id);
            }
        }
        true
    }

    fn insert(&mut self, text: &str) {
        if self.reject_public_insert(text) {
            return;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected_insert(text) {
            return;
        }
        if self.switching {
            self.status = "Opening chat; input was not inserted.".into();
            return;
        }
        if self.screen == Screen::Picker
            && self.editor.text().len().saturating_add(text.len()) > picker::INPUT_LIMIT
        {
            self.status = "Search query exceeds 1024 bytes; paste was not inserted.".into();
            return;
        }
        self.agent_panel.focus = None;
        self.input.menu.close();
        if let Err(error) = self.editor.insert(text) {
            self.status = error.to_string();
        }
        if self.screen == Screen::Picker && self.picker_rename.is_none() {
            self.selected = 0;
        }
    }

    fn send(&mut self, actions: &mpsc::Sender<Action>, action: Action) -> bool {
        self.send_with_command(actions, action, None)
    }

    /// Only a submitted switch command consumes the draft. A shortcut can
    /// switch chats while the editor holds an unfinished command.
    fn send_with_command(
        &mut self,
        actions: &mpsc::Sender<Action>,
        action: Action,
        command: Option<&str>,
    ) -> bool {
        if self.anonymous.active()
            && let Some(accepted) = self.anonymous_transition(&action)
        {
            return accepted;
        }
        if let Some(id) = self.fresh.id
            && fresh::owner(&action) == Some(id)
        {
            return self.stage_first(actions, id, action);
        }
        // An import attaches the chat it makes, so it saves the draft and
        // holds typing like any other switch.
        let switching = matches!(
            action,
            Action::New { .. }
                | Action::Anonymous { .. }
                | Action::Attach(_)
                | Action::AttachAgent(_)
                | Action::ApplyTree { .. }
                | Action::AgentActivity {
                    action: agents::Action::Open(_) | agents::Action::Parent,
                    ..
                }
                | Action::Move { .. }
                | Action::Picker
                | Action::Import { .. }
                | Action::CommitImport
                | Action::AnswerDirectory { .. }
        );
        // A navigation shortcut and a typed switch both replace the
        // model controls when the new chat attaches. Check before saving
        // or consuming the current draft.
        if switching && !self.switching && self.defer_chat_switch() {
            return false;
        }
        if switching {
            self.end_opening();
            self.restart.cancel();
        }
        // A recalled command consumes the command line only. Cache the
        // unfinished edit behind it exactly as a navigation shortcut would.
        let submitted = switching
            && command.is_some_and(|text| self.editor.text().trim_start() == text)
            && self
                .editor
                .history_draft()
                .is_none_or(|(draft, ..)| draft.is_empty());
        if switching && self.screen == Screen::Chat && !submitted && !self.save_draft() {
            return false;
        }
        if !matches!(action, Action::Delete { .. }) {
            self.delete_dialog = None;
            self.picker_delete = None;
        }
        match actions.try_send(action) {
            Ok(()) => {
                if submitted && let Some(session) = &self.session {
                    self.clear_cached_draft(session.id);
                }
                self.switching |= switching;
                true
            }
            Err(mpsc::error::TrySendError::Full(
                Action::QueueInput { .. } | Action::Submit { .. },
            )) => {
                self.status = "Draft not sent. Client queue is busy. Try again shortly.".into();
                false
            }
            Err(_) => {
                self.status = "Client queue is busy; try again shortly.".into();
                false
            }
        }
    }

    fn pause(&mut self, actions: &mpsc::Sender<Action>) {
        if self.pending {
            self.status = "Waiting for the command receipt.".into();
            return;
        }
        if let Some(run) = &self.run
            && matches!(run.state, RunState::Running | RunState::Waiting)
            && self.send(actions, Action::Pause(run.lease()))
        {
            self.pending = true;
            self.status = "Requesting pause; waiting for tool cleanup.".into();
        }
    }

    fn submit(&mut self, actions: &mpsc::Sender<Action>, kind: QueuedInputKind) -> bool {
        if self.cut_blocks_submit() {
            return false;
        }
        if self.public_input.blocked || crate::terminal::markers::marked(self.editor.text()) {
            self.discard_public_input();
            return false;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.native {
            // A failed connection or another submit binding must never
            // forward a protected draft to the ordinary worker.
            self.status = "Use the secret review prompt to start a turn.".into();
            return false;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reserved() {
            self.status = "Review or remove the secret before sending.".into();
            return false;
        }
        // Alt+Enter during a turn or compaction is the upstream `handleFollowUp`, which passes the text
        // on as a follow-up message, so neither `/debug` nor `!` runs there.
        let follow_up = kind == QueuedInputKind::FollowUp
            && (self.is_working()
                || self.compaction.is_some()
                || self.displayed_goal_id().is_some());
        let mut text = self.editor.text().to_owned();
        let input = text.trim_start();
        let files = self
            .session
            .as_ref()
            .map(|session| self.attachments.selected(session.id, &text))
            .unwrap_or_default();
        if attachments::blocked_files("", &files) {
            self.discard_public_input();
            return false;
        }
        // A queued message or attachment label can look like a command.
        // Remember that it was literal even after the file leaves the draft.
        let queued = self.editor.queued.or_else(|| {
            let attachment =
                input.starts_with(['/', '!']) && UserPrompt::starts_with_attachment(input, &files);
            (attachment || (follow_up && (input.starts_with('!') || debug::is_command(input))))
                .then_some(QueuedText::Literal)
        });
        // A required replacement cannot accept input on the old protocol.
        // Leave the editor live, including literal commands from the queue.
        if self.upgrade_required {
            if !follow_up && queued.is_none() && matches!(input.trim_end(), "/close" | "/quit") {
                return true;
            }
            // Alt+Enter can make a command literal for the first time.
            // Plain Enter after reopening must keep that interpretation.
            self.editor.queued = queued;
            self.status =
                "Quip updated. Press Enter after the chat reopens to send your draft.".into();
            return false;
        }
        if self.pending
            && self.prompt_in_transit.is_some()
            && (queued.is_some() || follow_up || !input.starts_with('/'))
        {
            self.status =
                "Draft not sent. Press Enter again after the previous message is confirmed.".into();
            return false;
        }
        if queued.is_some() && self.pending {
            self.status = "Waiting for the command receipt. Your draft is preserved.".into();
            return false;
        }
        if queued.is_none() && !follow_up && debug::is_command(&text) {
            self.editor.record_history(&text);
            // Upstream always has a session here. Without a chat, the screen may still name one just
            // deleted, which must not reach the file if it was ephemeral.
            if self.session.is_none() {
                self.status = debug::NO_CHAT.into();
                return false;
            }
            self.input.menu.close();
            self.editor.take();
            self.write_debug_log();
            return false;
        }
        if (!self.pending || self.compaction.is_some())
            && queued.is_none()
            && !follow_up
            && self.submit_shell(actions)
        {
            return false;
        }
        if self.pending {
            if !follow_up {
                let input = text.trim();
                let mut parts = input.split_whitespace();
                let verb = parts.next();
                let local = match verb {
                    Some("/close") => input == "/close",
                    Some("/update") => true,
                    Some("/quit") => self.compaction.is_some() && input == "/quit",
                    Some("/observer") => !self.switching && parts.next().is_none(),
                    Some(
                        "/goal" | "/permissions" | "/settings" | "/effort" | "/thinking"
                        | "/scoped-models" | "/engine",
                    ) => !self.switching,
                    Some("/model") => {
                        !self.switching && !matches!(parts.next(), Some("install" | "remove"))
                    }
                    _ => false,
                };
                if local {
                    return self.command(&text, actions);
                }
            }
            if let Some(quit) = self.reload_while_pending(&text, actions) {
                return quit;
            }
            // The new checkpoint can appear before the /compact receipt
            // clears this status. Keep a retry hint for a plain prompt.
            if self.compaction.is_some()
                && kind == QueuedInputKind::Steering
                && !input.is_empty()
                && !input.starts_with(['/', '!'])
                && let Some(session) = &self.session
            {
                self.remember_unsent(session.id);
            }
            self.status = "Waiting for the command receipt; your draft is preserved.".into();
            return false;
        }
        self.refresh_security();
        if input.is_empty() {
            return false;
        }
        // Direct and queued questions must reach the same reader. A file
        // or stored text blob would turn this into ordinary parent input.
        if let Some(("/observer", question)) = input.split_once(char::is_whitespace)
            && !question.trim().is_empty()
            && !UserPrompt::starts_with_attachment(input, &files)
        {
            if self.observer_session().is_none() {
                return false;
            }
            if !files.is_empty() {
                self.status =
                    "Remove attachments before asking /observer. Your draft is still here.".into();
                return false;
            }
            text = format!("/observer {}", question.trim_start());
            if !UserPrompt::fits_inline_queue(&text) {
                self.status = "Shorten the /observer question. Your draft is still here.".into();
                return false;
            }
        } else if queued.is_none() && input.starts_with('/') {
            // Built-ins resolve first, then extension commands, then templates.
            if let Some((extension, command, arguments)) = self.extension_command(input) {
                self.editor.record_history(&text);
                return self.run_extension_command(extension, command, arguments, actions);
            }
            // The reference agent sends every `/skill:` command for expansion,
            // also one for a skill the listing does not have.
            let template = crate::prompt_template_name(input).is_some_and(|name| {
                name.starts_with("skill:")
                    || self
                        .resources
                        .templates
                        .iter()
                        .any(|template| template.name == name)
            });
            if !template {
                return self.command(&text, actions);
            }
        }
        let (Some(session), Some(branch)) = (self.session.clone(), self.branch.clone()) else {
            self.enter_while_opening(kind, text);
            return false;
        };
        if let Err(error) = UserPrompt::new(text.clone(), files.clone()).validate_limits() {
            self.status = error.to_string();
            return false;
        }
        let id = session.id;
        let submitted = (!files.is_empty()).then(|| (id, files.clone()));
        let action = match self.prompt_action(session, branch, kind, text, files, queued) {
            Ok(action) => action,
            Err(status) => {
                self.status = status.into();
                return false;
            }
        };
        #[cfg(test)]
        let action = if self.has_review_start() {
            let mut action = action;
            let start = self.take_review_start();
            if let Action::Submit {
                review,
                from_queue: None,
                supersede: None,
                check_goal: None,
                attachments,
                ..
            } = &mut action
                && attachments.is_empty()
                && let Some(sender) = start
            {
                *review = Some(sender);
                action
            } else {
                self.status =
                    "Secret review needs a fresh text prompt. Your draft is preserved.".into();
                return false;
            }
        } else {
            action
        };
        let queueing = matches!(action, Action::QueueInput { .. });
        if self.send(actions, action) {
            self.submitted_queue_source = queued;
            self.attachments.submitted = submitted;
            let text = self.editor.take_prompt(queued);
            if !self.ephemeral {
                self.prompt_in_transit = Some((id, text));
            }
            self.pending = true;
            self.scroll.scroll_to_end();
            self.status = if queueing {
                "Queueing prompt..."
            } else if self.agent.is_some() {
                "Sending agent guidance..."
            } else {
                "Submitting prompt..."
            }
            .into();
        }
        false
    }

    fn restore_queued_inputs(&mut self, actions: &mpsc::Sender<Action>, id: Option<NodeId>) {
        if self.has_borrowed_draft() {
            self.status = "This queued message is already being edited.".into();
            return;
        }
        if self.pending {
            return;
        }
        let (Some(session), Some(branch)) = (&self.session, &self.branch) else {
            self.status = "No queued messages to restore".into();
            return;
        };
        if let Some((shown, items)) = &self.input_queue
            && *shown == branch.id
            && !items.is_empty()
            && items.iter().all(|item| item.reply_during_tool.is_some())
        {
            self.status = "No queued messages to restore".into();
            return;
        }
        let (draft, _) = self.editor.unfinished_draft();
        let occupied = if draft.is_empty() { 0 } else { draft.len() + 2 };
        let max_bytes = MAX_INPUT_BYTES.saturating_sub(occupied);
        let action = match id {
            Some(id) => Action::TakeQueuedInput {
                session_id: session.id,
                branch_id: branch.id,
                id,
                max_bytes,
            },
            None => Action::TakeQueuedInputs {
                session_id: session.id,
                branch_id: branch.id,
                max_bytes,
                after_pause: None,
            },
        };
        if self.send(actions, action) {
            self.pending = true;
            self.restoring_inputs = true;
        }
    }

    fn new_chat(&mut self, actions: &mpsc::Sender<Action>, command: Option<&str>) -> bool {
        let cwd = match self.session.as_ref() {
            // Where the chat runs, as the upstream runtime directory after
            // "Continue in".
            Some(session) => PathBuf::from(session.effective_cwd()),
            None => match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(error) => {
                    self.status = format!("Current project directory is unavailable: {error}");
                    return false;
                }
            },
        };
        self.pending = self.send_with_command(actions, Action::New { cwd, prompt: None }, command);
        self.pending
    }

    fn command(&mut self, text: &str, actions: &mpsc::Sender<Action>) -> bool {
        if self.reject_public_draft(text) {
            return false;
        }
        // Record the submitted line before a handler opens a dialog, queues
        // work, or returns early. Keyboard shortcuts bypass this path.
        self.editor.record_command(text);
        let text = text.trim_start();
        let (command, argument) = text
            .split_once(char::is_whitespace)
            .map_or((text, ""), |(a, b)| (a, b.trim()));
        let mut submits_input = false;
        match command {
            "/quit" => return true,
            "/close" if argument.is_empty() => return true,
            "/close" => return self.command_error("Usage: /close"),
            "/anon" if !argument.is_empty() => return self.command_error("Usage: /anon"),
            "/anon" => return self.anonymous_command(actions),
            "/clone" | "/fork" | "/move" | "/delete" | "/mcp" | "/login"
                if self.anonymous.active() =>
            {
                return self.command_error(anonymous::UNAVAILABLE);
            }
            "/update" if !argument.is_empty() => return self.command_error("Usage: /update"),
            "/update" => self.start_update_check(),
            "/reload" => {
                if !self.start_reload(actions) {
                    return false;
                }
            }
            "/timers" => {
                if !self.timers_command(argument, actions) {
                    return false;
                }
            }
            "/agents" | "/reconcile" | "/jobs" | "/ps" | "/stop" => {
                let parsed = match command {
                    "/reconcile" => agents::parse_reconcile(argument),
                    "/jobs" => agents::parse_jobs(argument),
                    "/ps" => agents::parse_ps(argument),
                    "/stop" => agents::parse_stop(argument),
                    _ => agents::Action::parse(argument),
                };
                let action = match parsed {
                    Ok(action) => action,
                    Err(message) => {
                        self.status = message.into();
                        return false;
                    }
                };
                let Some(session) = self.session.clone() else {
                    self.status = format!("Open a chat before using {command}.");
                    return false;
                };
                let ceiling = match action {
                    agents::Action::List(_) | agents::Action::History(_) => {
                        self.agent_permissions()
                    }
                    _ => None,
                };
                // Agent mail uses the same acceptance receipt as a prompt.
                // Keep the whole command until that receipt arrives.
                submits_input = matches!(
                    action,
                    agents::Action::Mail { .. } | agents::Action::Reply(_)
                );
                let id = session.id;
                if !self.send_with_command(
                    actions,
                    Action::AgentActivity {
                        session,
                        action,
                        draft: text.into(),
                        ceiling,
                    },
                    Some(text),
                ) {
                    return false;
                }
                if submits_input && !self.ephemeral {
                    self.prompt_in_transit = Some((id, self.editor.text().to_owned()));
                }
                self.pending = true;
                self.status = match command {
                    "/ps" => "Listing background commands in this chat...",
                    "/stop" => "Stopping background commands in this chat...",
                    _ => "Loading agent activity...",
                }
                .into();
            }
            "/goal" => {
                self.goal_command(actions, argument, text);
                return false;
            }
            "/mcp" => {
                if !self.open_mcp(argument, actions) {
                    return false;
                }
            }
            "/settings" => self.open_settings(),
            "/observer" => {
                if !self.open_observer(actions) {
                    return false;
                }
            }
            "/trust" => {
                if !self.open_trust(actions) {
                    return false;
                }
            }
            "/engine" if argument == "restart" => self.confirm_engine_restart(),
            "/engine" => self.status = "Usage: /engine restart".into(),
            "/probe" => {
                self.settings = None;
                self.models.modal = None;
                if matches!(argument, "instances" | "--instances-only") {
                    self.probe_instances();
                } else if let Some(message) = self.probe.command(argument) {
                    self.status = message;
                }
                self.send_probe_requests(actions);
            }
            "/model" if argument == "install" || argument.starts_with("install ") => {
                self.model_install_command(argument["install".len()..].trim(), actions);
            }
            "/model" if argument.split_whitespace().next() == Some("remove") => {
                self.model_remove_command(argument["remove".len()..].trim(), actions);
            }
            "/model" => {
                if !self.queue_chat_model(actions, models::Request::Model(argument.into())) {
                    return false;
                }
                self.send_install_requests(actions);
            }
            "/effort" => {
                if !self.queue_chat_model(actions, models::Request::Effort(argument.into())) {
                    return false;
                }
            }
            "/thinking" => {
                if !self.queue_chat_model(actions, models::Request::Thinking(argument.into())) {
                    return false;
                }
            }
            "/permissions" => self.permissions_command(argument),
            "/scoped-models" if argument.is_empty() => {
                if !self.queue_chat_model(actions, models::Request::Scope) {
                    return false;
                }
            }
            "/scoped-models" => self.status = "Usage: /scoped-models".into(),
            "/appearance" => {
                self.open_settings();
                if let Some(read) = &mut self.loading_settings {
                    read.appearance = true;
                }
                if let Some(modal) = &mut self.settings {
                    modal.open_appearance();
                }
            }
            "/compact" => {
                if !self.start_compaction(argument, actions) {
                    return false;
                }
            }
            "/tree" => self.open_tree(tree::Mode::Tree, actions),
            "/fork" => self.open_tree(tree::Mode::Fork, actions),
            "/clone" => {
                if !self.clone_session(text, actions) {
                    return false;
                }
            }
            "/share" => self.explain(service::SHARE),
            "/bug" => self.explain(service::BUG),
            "/login" => self.open_login(argument, actions),
            "/logout" => self.explain(service::LOGOUT),
            "/changelog" => self.show_changelog(),
            "/help" | "/hotkeys" => {
                self.status.clear();
                self.scroll.scroll_to_end();
                self.transcript
                    .show_hotkeys(self.keymap.hotkeys(self.fullscreen));
            }
            "/copy" if argument.is_empty() => {
                if !self.copy_last_assistant(actions, false) {
                    return false;
                }
            }
            "/delete" => {
                if !self.open_delete_dialog(argument) {
                    return false;
                }
            }
            "/name" | "/rename" => {
                let Some(session) = self.session.as_ref() else {
                    self.status = format!("Open a chat before using {command}.");
                    return false;
                };
                if argument.is_empty() && command == "/name" {
                    self.status = if session.name.is_empty() {
                        format!("Usage: {command} <name>")
                    } else {
                        format!("Session name: {}", session.name)
                    };
                    self.editor.finish_command();
                    return false;
                }
                if argument.is_empty() {
                    self.status.clear();
                    self.rename_dialog = Some(Editor::new());
                } else {
                    if !self.send(
                        actions,
                        Action::Rename {
                            ephemeral: self.ephemeral,
                            session: session.clone(),
                            name: argument.into(),
                        },
                    ) {
                        return false;
                    }
                    self.pending = true;
                }
            }
            "/new" => {
                if !self.new_chat(actions, Some(text)) {
                    return false;
                }
            }
            "/resume" if argument.is_empty() => {
                if !self.send_with_command(actions, Action::Picker, Some(text)) {
                    return false;
                }
            }
            "/resume" => match argument.parse() {
                Ok(id) => {
                    if !self.send_with_command(actions, Action::Attach(id), Some(text)) {
                        return false;
                    }
                }
                Err(_) => {
                    self.status = "Expected a session ID. /resume opens the picker.".into();
                    return false;
                }
            },
            "/pause" => self.interrupt(actions),
            "/run-resume" if self.started_goal.is_some() => {
                self.status = "This goal is starting. Use /goal to check its progress.".into();
                return false;
            }
            "/run-resume" if self.live_goal().is_some() => {
                let card = self.live_goal().expect("guard checked the goal");
                if !matches!(
                    card.status,
                    GoalStatusKind::Paused | GoalStatusKind::Blocked
                ) {
                    self.status = "This goal is active. Use /goal to check its progress.".into();
                    return false;
                }
                let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
                    return false;
                };
                if !self.send(
                    actions,
                    Action::Goal {
                        session_id,
                        action: goal::Action::Change(
                            card.id,
                            self.run
                                .as_ref()
                                .filter(|r| !r.state.is_terminal())
                                .map_or(goal::Change::Resume(None, None), |run| {
                                    goal::Change::ResumeRun(run.lease())
                                }),
                        ),
                        draft: text.into(),
                    },
                ) {
                    return false;
                }
                self.pending = true;
                self.input.goal_pause = Some(interrupt::GoalPause::Starting { pause: false });
                self.status = "Resuming…".into();
            }
            "/run-resume" => {
                if let Some(run) = self.run.clone().filter(|run| {
                    matches!(
                        run.state,
                        RunState::Paused | RunState::Blocked | RunState::Interrupted
                    )
                }) {
                    self.pending = self.send(actions, Action::Resume(run));
                } else {
                    self.status = "No paused, blocked, or interrupted run to resume.".into();
                }
            }
            "/export" => {
                let Some(session) = &self.session else {
                    return self.command_error("Open a chat before exporting it.");
                };
                if self.ephemeral {
                    return self
                        .command_error("Failed to export session: ephemeral chats are not saved");
                }
                // `~` and `file://` expand, and relative paths are written here.
                let path = path_argument(argument).map(|path| quip_runtime::normalize_path(&path));
                let format = path
                    .as_deref()
                    .map_or(SessionExportFormat::Html, SessionExportFormat::for_path);
                let path = path.unwrap_or_else(|| {
                    PathBuf::from(quip_runtime::default_export_name(
                        &session.id.to_string(),
                        format,
                    ))
                });
                let action = Action::Export {
                    session_id: session.id,
                    path,
                    format,
                };
                if !self.send(actions, action) {
                    return false;
                }
                self.pending = true;
                self.status = "Exporting session...".into();
            }
            "/import" => {
                let Some(path) = path_argument(argument) else {
                    return self.command_error("Usage: /import <path.jsonl>");
                };
                if self.ephemeral && self.fresh.id.is_none() {
                    return self.command_error("Failed to import session: start Quip without --ephemeral to import a saved chat",
                    );
                }
                self.confirm_import(path);
            }
            "/session" | "/statistics" => {
                if let Some(id) = self.session.as_ref().map(|session| session.id) {
                    if !self.send(actions, Action::SessionStats(id)) {
                        return false;
                    }
                    self.status = COUNTING_CHAT.to_owned();
                } else {
                    self.notice("No chat attached.".into());
                }
            }
            "/move" => {
                if !self.move_command(text, argument, actions) {
                    return false;
                }
            }
            "/env" => {
                if !self.environment_command(argument, actions) {
                    return false;
                }
            }
            "/older" => {
                if let Some(id) = self.transcript.oldest_id() {
                    self.send(actions, Action::Older(id));
                }
            }
            "/latest" => {
                self.send(actions, Action::Latest);
            }
            _ if completion::COMMANDS
                .iter()
                .any(|(name, _)| command.strip_prefix('/') == Some(*name)) =>
            {
                self.status = format!("{command} is unavailable in this build.");
            }
            _ if self.relisting_extension_commands(actions) => {
                self.status = format!(
                    "Agent permissions changed; listing extension commands again. Try {command} again in a moment."
                );
                return false;
            }
            _ => {
                self.status = format!("Unknown command {command}. Type / for commands.");
                return false;
            }
        }
        self.finish_command_input(submits_input);
        false
    }

    fn finish_command_input(&mut self, submits_input: bool) {
        // Mail and goal submissions own the input until their receipts.
        // Queries can return to the edit behind the recalled line.
        if submits_input {
            self.editor.take();
        } else {
            self.editor.finish_command();
        }
    }

    /// The upstream `showError` for a command it refuses: a red line in the
    /// transcript, and the refused command clears.
    fn command_error(&mut self, message: &str) -> bool {
        self.status.clear();
        self.transcript.add_error(format!("Error: {message}"));
        self.editor.finish_command();
        false
    }
}

/// The path argument: a quoted path up to its closing quote, or the first
/// whitespace-separated word. An unclosed quote yields no path.
fn path_argument(argument: &str) -> Option<String> {
    let argument = argument.trim_start();
    let mut characters = argument.chars();
    match characters.next()? {
        quote @ ('"' | '\'') => {
            let rest = &argument[1..];
            rest.find(quote)
                .map(|end| rest[..end].to_owned())
                .filter(|path| !path.is_empty())
        }
        _ => Some(
            argument
                .split(char::is_whitespace)
                .next()
                .unwrap_or_default()
                .to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::role;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        style::{Modifier, Style},
    };

    /// A chat opened with no daemon listening fails before it touches the
    /// terminal, with the error the CLI exits 8 for.
    #[tokio::test]
    async fn opening_a_chat_without_a_daemon_is_unreachable() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let mode = crate::LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        };
        let error = crate::run(paths, mode)
            .await
            .expect_err("no daemon is running");
        assert!(matches!(error, TuiError::Unreachable(_)), "{error}");
        assert!(error.to_string().contains("quip daemon run"), "{error}");
    }

    mod probe;

    #[test]
    fn logo_holds_the_front_face_then_wraps_after_one_turn() {
        let (front, hold) = logo_timing(Duration::ZERO);
        assert_eq!(front, 0);
        assert!(hold > Duration::from_secs(1));
        let (next, step) = logo_timing(hold);
        assert_eq!(next, 1);
        let (last, _) = logo_timing(hold + step * (render::LOGO_FRAMES as u32 - 2));
        assert_eq!(last, render::LOGO_FRAMES - 1);
        assert_eq!(
            logo_timing(hold + step * (render::LOGO_FRAMES as u32 - 1)).0,
            0
        );
    }

    #[test]
    fn remote_checkout_never_uses_an_identical_local_path_or_a_late_label() {
        let root = tempfile::tempdir().unwrap();
        let mut paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        paths.remote = true;
        let git = root.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/laptop\n").unwrap();

        let mut app = attached();
        app.paths = Some(paths);
        let mut chat = app.session.clone().unwrap();
        chat.cwd = root.path().to_string_lossy().into_owned();
        let cwd = chat.cwd.clone();
        let update = |session_id| Update::Checkout {
            session_id,
            cwd: cwd.clone(),
            label: Some("server • abcdef12".to_owned()),
        };
        app.update(Update::Session(chat.clone()));
        assert_eq!(app.git_branch, None);
        app.update(update(SessionId::new()));
        assert_eq!(app.git_branch, None);
        app.update(update(chat.id));
        let screen = drawn_screen(&mut app, 200, 24);
        assert!(
            screen.contains(&format!("{cwd} (server • abcdef12) • A chat")),
            "{screen}"
        );
        chat.cwd.push_str("/elsewhere");
        app.update(Update::Session(chat.clone()));
        assert_eq!(app.git_branch, None);
        app.update(update(chat.id));
        assert_eq!(app.git_branch, None);
    }

    pub(super) fn attached() -> App {
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let mut app = App::default();
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(Session {
                id: session_id,
                root_id: session_id,
                parent_id: None,
                copied_from: None,
                cwd: "/project with spaces".into(),
                name: "A chat".into(),
                environment: None,
                active_branch: branch_id,
                metadata_revision: 3,
                created_at: 1,
                updated_at: 2,
                archived: false,
                binding: None,
            }),
            branch: Branch {
                id: branch_id,
                session_id,
                head: None,
                context_revision: 8,
            },
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
        app
    }
    pub(super) fn running(app: &App) -> Run {
        Run {
            id: RunId::new(),
            session_id: app.session.as_ref().unwrap().id,
            branch_id: app.branch.as_ref().unwrap().id,
            epoch: 4,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: None,
        }
    }
    pub(super) fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    pub(super) fn model_state(app: &App) -> ChatModelState {
        use ReasoningLevel::*;
        ChatModelState {
            turn_preferences: None,
            session_id: app.session.as_ref().unwrap().id,
            preferences: ChatModelPreferences {
                revision: 5,
                thinking: Some(High),
                ..Default::default()
            },
            models: vec![
                ChatModel {
                    id: "qwen-abliterated".into(),
                    name: "Abliterated Qwen".into(),
                    provider: "local".into(),
                    thinking_levels: vec![Off, Low, High, Xhigh],
                    ..Default::default()
                },
                ChatModel {
                    id: "qwen-standard".into(),
                    name: "Standard Qwen".into(),
                    provider: "local".into(),
                    thinking_levels: vec![Off, Low, High, Xhigh],
                    ..Default::default()
                },
                ChatModel {
                    id: "non-reasoning".into(),
                    name: "Other model".into(),
                    provider: "external".into(),
                    thinking_levels: vec![Off],
                    ..Default::default()
                },
            ],
            display: DisplayProfile {
                model: "qwen-abliterated".into(),
                thinking: "high".into(),
                context_tokens: 1_048_576,
                automatic_compaction: true,
                context_policy: None,
            },
            context_limit: 1_048_576,
            context_choices: vec![16_384, 32_768, 65_536, 131_072, 262_144, 524_288, 1_048_576],
            context_reason: "configured backend limit".into(),
            context_hint: "Raising it requires a larger context_tokens in the backend settings."
                .into(),
            context_conservative: false,
            default_thinking: Some(ReasoningLevel::High),
            thinking_default: Some("high".into()),
            switch_thinking: Default::default(),
            switch_effort: Default::default(),
            providers: Vec::new(),
        }
    }

    pub(super) fn chat_model_update(
        app: &mut App,
        state: &ChatModelState,
        change: Option<ChatModelChange>,
    ) {
        app.update(Update::ChatModels {
            session_id: state.session_id,
            state: Some(Box::new(state.clone())),
            change,
            error: None,
        });
    }

    /// The conservative ceiling notice, as the transcript draws it at
    /// `width` columns.
    pub(super) fn ceiling_notice(app: &mut App, width: u16) -> Vec<String> {
        let rows: Vec<String> = app
            .transcript
            .rows(width)
            .iter()
            .map(|row| row.to_string().trim_end().to_owned())
            .collect();
        let Some(start) = rows
            .iter()
            .rposition(|row| row.starts_with(" Context ceiling: "))
        else {
            return Vec::new();
        };
        rows[start..]
            .iter()
            .take_while(|row| !row.is_empty())
            .cloned()
            .collect()
    }

    /// Make `state` the unmeasured host's conservative 262,144 tokens,
    /// below the 1,048,576 configured.
    pub(super) fn conservative(state: &mut ChatModelState) {
        state.context_limit = 262_144;
        state.display.context_tokens = 262_144;
        state.context_choices = vec![16_384, 32_768, 65_536, 131_072, 262_144];
        state.context_reason =
            "conservative automatic limit; not measured on this host; configured 1,048,576".into();
        state.context_conservative = true;
    }

    /// A daemon at an unmeasured host's conservative ceiling is announced
    /// once, with the compaction it causes and `/probe`, including one
    /// that an automatic update relaunched below the previous limit; a
    /// measured or configured ceiling is not, nor a new reason for the same
    /// ceiling. The notice takes one row at 120 columns and two at 80, and
    /// `/model` still says why the daemon chose the ceiling.
    #[test]
    fn a_conservative_context_ceiling_is_announced_once_per_ceiling() {
        let announced = |app: &mut App| -> usize {
            app.transcript
                .rows(2_000)
                .iter()
                .filter(|row| row.to_string().contains("Context ceiling: "))
                .count()
        };
        let mut app = attached();
        let mut state = model_state(&app);
        // The daemon before the update ran the configured limit.
        chat_model_update(&mut app, &state, None);
        assert_eq!(announced(&mut app), 0);

        // The relaunched daemon runs the fallback; refreshes repeat it.
        conservative(&mut state);
        chat_model_update(&mut app, &state, None);
        chat_model_update(&mut app, &state, None);
        assert_eq!(announced(&mut app), 1);
        assert_eq!(
            ceiling_notice(&mut app, 120),
            [" Context ceiling: 262,144 tokens. Longer chats compact on the next turn."]
        );
        assert_eq!(
            ceiling_notice(&mut app, 80),
            [" Context ceiling: 262,144 tokens. Longer chats compact on the next turn.",]
        );
        // The daemon's reason, which the notice leaves out, is in `/model`.
        let (actions, _messages) = mpsc::channel(8);
        app.command("/model", &actions);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let panel = panel_text(&app, 120)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            panel.contains(
                "Effective ceiling 262,144 tokens (conservative automatic limit; not measured on \
                 this host; configured 1,048,576)."
            ),
            "{panel}"
        );
        app.models.modal = None;
        // A new reason for the same ceiling, which the notice does not name,
        // is not said again.
        state.context_reason =
            "conservative automatic limit; the saved measurement is unusable; configured \
             1,048,576"
                .into();
        chat_model_update(&mut app, &state, None);
        assert_eq!(announced(&mut app), 1);

        // A measurement ends it, and a later fallback is announced again.
        state.context_conservative = false;
        state.context_reason = "measured on 2026-12-09; configured 1,048,576".into();
        chat_model_update(&mut app, &state, None);
        assert_eq!(announced(&mut app), 1);
        conservative(&mut state);
        chat_model_update(&mut app, &state, None);
        assert_eq!(announced(&mut app), 2);
    }

    #[test]
    fn fallback_notice_uses_the_chat_window_even_with_larger_manual_choices() {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        conservative(&mut state);
        state.context_limit = 872_448;
        state.context_choices.push(state.context_limit);
        chat_model_update(&mut app, &state, None);
        assert_eq!(
            ceiling_notice(&mut app, 120),
            [" Context ceiling: 262,144 tokens. Longer chats compact on the next turn."]
        );
    }

    #[test]
    fn the_footer_shows_why_a_working_run_waits_for_the_gpu() {
        let mut app = attached();
        let location = |app: &mut App| {
            let output = app.inline_document(240, 32);
            output[output.len() - 2].to_string()
        };
        let message = "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. \
                       Process 48213 (python3) uses 2,600 MiB.";
        app.update(Update::Run(Some(running(&app))));
        app.update(Update::GpuWait(Some(message.into())));
        assert!(
            location(&mut app).ends_with(&format!(" • waiting for GPU: {message}")),
            "{}",
            location(&mut app)
        );
        // The segment is truncated with the rest of the line.
        let narrow = app.inline_document(60, 32);
        let narrow = narrow[narrow.len() - 2].to_string();
        assert!(narrow.ends_with("..."), "{narrow}");

        app.update(Update::GpuWait(None));
        assert!(!location(&mut app).contains("waiting for GPU"));
        app.update(Update::GpuWait(Some(message.into())));
        let mut paused = running(&app);
        paused.state = RunState::Paused;
        app.update(Update::Run(Some(paused)));
        assert_eq!(app.gpu_wait, None);
        assert!(!location(&mut app).contains("waiting for GPU"));
    }

    #[test]
    fn thinking_selection_updates_footer_after_the_acknowledged_revision() {
        let mut app = attached();
        let mut state = model_state(&app);
        let (actions, mut messages) = mpsc::channel(4);
        chat_model_update(&mut app, &state, None);
        assert!(!app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions));
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a thinking update");
        };
        assert_eq!(update.expected_revision, 5);
        assert_eq!(
            update.change,
            ChatModelChange::Thinking(ReasoningLevel::Xhigh)
        );
        assert_eq!(app.effective_profile().unwrap().thinking, "high");
        state.preferences.revision = 6;
        state.preferences.thinking = Some(ReasoningLevel::Xhigh);
        state.display.thinking = "xhigh".into();
        chat_model_update(&mut app, &state, Some(update.change));
        let output = app.inline_document(120, 32);
        assert!(
            output
                .last()
                .unwrap()
                .to_string()
                .contains("qwen-abliterated • xhigh")
        );
        app.command("/thinking medium", &actions);
        assert!(app.status.contains("off, low, high, xhigh"));
        assert!(messages.try_recv().is_err());
    }

    #[test]
    fn model_search_defaults_to_scope_and_tab_exposes_the_rest() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.preferences.scoped_models = vec!["qwen-abliterated".into()];
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model stand", &actions);
        let contents = |app: &App| {
            app.model_rows(110, 25)
                .unwrap()
                .0
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(
                    "
",
                )
        };
        assert!(contents(&app).contains("No matches"));
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
        assert!(contents(&app).contains("qwen-standard"));
        choose_model(&mut app, &actions, "qwen-standard");
        assert!(messages.try_recv().is_err());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a model update");
        };
        assert_eq!(
            update.change,
            ChatModelChange::Model("qwen-standard".into())
        );
        assert_eq!(update.session_id, state.session_id);
        state.display.model = "qwen-standard".into();
        state.preferences.model = Some("qwen-standard".into());
        chat_model_update(&mut app, &state, Some(update.change));
        assert!(app.models.modal.is_none());
        assert_eq!(app.effective_profile().unwrap().model, "qwen-standard");
        app.key(key(KeyCode::Char('p'), KeyModifiers::CONTROL), &actions);
        assert!(
            matches!(messages.try_recv().unwrap(), Action::SetChatModels(ChatModelUpdate {
            change: ChatModelChange::Model(id), ..
        }) if id == "qwen-abliterated")
        );
    }

    pub(super) fn panel_text(app: &App, width: u16) -> String {
        app.model_rows(width, 40)
            .unwrap()
            .0
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Enter on a served model moves to its controls. Only the second
    /// confirmation can apply the model and any changes to those controls.
    pub(super) fn choose_model(
        app: &mut App,
        actions: &mpsc::Sender<Action>,
        label: &str,
    ) -> String {
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
        let text = panel_text(app, 110);
        assert!(text.contains("Reasoning effort"), "{text}");
        let shown = app
            .models
            .state()
            .unwrap()
            .models
            .iter()
            .find(|model| {
                model.id == label
                    && matches!(model.provider.as_str(), "oMLX" | "llama.cpp")
                    && !model.name.is_empty()
            })
            .map_or(label, |model| model.name.as_str());
        let model = format!("  Model  {shown}");
        assert!(text.lines().any(|line| line == model), "{text}");
        assert!(!text.lines().any(|line| line.starts_with("> ")), "{text}");
        text
    }

    pub(super) fn sent_change(messages: &mut mpsc::Receiver<Action>) -> ChatModelChange {
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a chat model update");
        };
        assert_eq!(update.expected_revision, 5);
        update.change
    }

    #[test]
    fn model_panel_applies_model_effort_and_context_together() {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        let text = panel_text(&app, 110);
        assert!(text.contains("Select Model"), "{text}");
        assert!(text.contains("→ ✓ qwen-abliterated"), "{text}");
        assert!(text.contains("enter next"), "{text}");
        assert!(
            !text.contains("●high") && !text.contains("Context  "),
            "{text}"
        );
        let press = |app: &mut App, code| {
            app.key(key(code, KeyModifiers::NONE), &actions);
        };
        let text = choose_model(&mut app, &actions, "qwen-abliterated");
        for expected in [
            "   off",
            "   low",
            "→ ●high",
            "   xhigh",
            "  Context  16K ─ 32K ─ 64K ─ 128K ─ 256K ─ 512K ─ ●1M (max)",
            "Effective ceiling 1,048,576 tokens (configured backend limit). Raising it requires a larger \
             context_tokens",
            "in the backend settings.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Down);
        choose_model(&mut app, &actions, "qwen-standard");
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        let text = panel_text(&app, 110);
        assert!(
            text.contains("→ Context  16K ─ 32K ─ 64K ─ 128K ─ ●256K"),
            "{text}"
        );
        assert!(text.contains("●low"), "{text}");
        assert!(
            messages.try_recv().is_err(),
            "nothing saves before the second Enter"
        );
        press(&mut app, KeyCode::Enter);
        let change = sent_change(&mut messages);
        assert_eq!(
            change,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
                ChatModelChange::Context(Some(262_144)),
            ])
        );
        state.preferences.revision = 6;
        state.preferences.model = Some("qwen-standard".into());
        state.preferences.thinking = Some(ReasoningLevel::Low);
        state.preferences.context_tokens = Some(262_144);
        state.display.model = "qwen-standard".into();
        state.display.thinking = "low".into();
        state.display.context_tokens = 262_144;
        chat_model_update(&mut app, &state, Some(change));
        assert!(app.models.modal.is_none());
        assert_eq!(
            app.status,
            "Model: qwen-standard · effort low · context 256K"
        );
        let footer = app.inline_document(120, 32).last().unwrap().to_string();
        assert!(footer.contains("% (auto-compact)"), "{footer}");
        assert!(
            footer.trim_end().ends_with("qwen-standard • low • 256K"),
            "{footer}"
        );
        // The daemon can serve a different window than the saved preference.
        state.display.context_tokens = 131_072;
        chat_model_update(&mut app, &state, None);
        let footer = app.inline_document(120, 32).last().unwrap().to_string();
        assert!(
            footer.trim_end().ends_with("qwen-standard • low • 128K"),
            "{footer}"
        );
    }

    #[test]
    fn model_panel_escape_discards_every_draft() {
        let mut app = attached();
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        for code in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Left,
        ] {
            app.key(key(code, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 110);
        assert!(text.contains("●xhigh") && text.contains("●512K"), "{text}");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("→   qwen-standard"));
        let text = choose_model(&mut app, &actions, "qwen-standard");
        assert!(
            text.contains("→ ●high") && text.contains("●1M (max)"),
            "{text}"
        );
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none());
        assert!(messages.try_recv().is_err());
        assert_eq!(app.effective_profile().unwrap().model, "qwen-abliterated");
        // Reopening starts from the saved values. Confirming without edits saves nothing.
        app.command("/model", &actions);
        assert!(choose_model(&mut app, &actions, "qwen-abliterated").contains("→ ●high"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none());
        assert!(messages.try_recv().is_err());
    }

    #[test]
    fn effort_opens_the_second_step_and_sets_levels_directly() {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/effort", &actions);
        let text = panel_text(&app, 110);
        assert!(text.contains("Reasoning effort"), "{text}");
        assert!(text.contains("  Model  qwen-abliterated"), "{text}");
        assert!(
            text.contains("→ ●high") && !text.contains("qwen-standard"),
            "{text}"
        );
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none() && messages.try_recv().is_err());
        app.command("/effort", &actions);
        app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("●xhigh"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
        state.preferences.thinking = Some(ReasoningLevel::Xhigh);
        state.display.thinking = "xhigh".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Effort: xhigh");

        app.command("/effort medium", &actions);
        assert_eq!(
            app.status,
            "Unknown effort level \"medium\". Available levels: off, low, high, xhigh."
        );
        assert!(messages.try_recv().is_err());
        app.command("/effort LOW", &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Low));
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Effort: low");
        // /thinking keeps the upstream wording and its own selector.
        app.command("/thinking", &actions);
        assert!(panel_text(&app, 110).contains("Thinking Level"));
    }

    #[test]
    fn a_model_with_only_off_does_not_inherit_an_abandoned_effort() {
        let mut app = attached();
        let state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        choose_model(&mut app, &actions, "qwen-abliterated");
        app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("→ ●xhigh"));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        // Up from the first row wraps within the model list.
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("→   non-reasoning"));
        let text = choose_model(&mut app, &actions, "non-reasoning");
        assert!(text.contains("●off") && !text.contains("●xhigh"), "{text}");
        app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("●off"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        // The daemon resolves the saved level to "off" for this model.
        assert_eq!(
            sent_change(&mut messages),
            ChatModelChange::Model("non-reasoning".into())
        );
    }

    /// `model_state` with Claude Opus 5.5 listed through a gateway (EP §6.2).
    pub(super) fn claude_state(app: &App) -> ChatModelState {
        let mut state = model_state(app);
        state.models.push(ChatModel {
            id: "claude/claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            provider: "Claude".into(),
            context_tokens: 1_000_000,
            output_tokens: 128_000,
            images: true,
            display_id: Some("claude-opus-5-5".into()),
            context: Some(ModelContext {
                choices: vec![200_000, 400_000, 1_000_000],
                default: 400_000,
                reason: "Claude Opus 5.5 supports 1M. 400K is Quip's default for it.".into(),
            }),
            external: Some(ExternalModelInfo {
                provider_id: ExternalProviderId::Claude,
                wire_model: "claude-opus-5-5".into(),
                api_window: 1_000_000,
                efforts: ["low", "medium", "high", "xhigh", "max"]
                    .map(|id| EffortOption {
                        id: id.into(),
                        label: id.into(),
                        description: String::new(),
                    })
                    .to_vec(),
                default_effort: Some("medium".into()),
                image_tier: Some(ImageTier::AnthropicHighRes),
                billing: Billing::Unknown,
                endpoint_label: "llm-gateway.example.com".into(),
                via: None,
                untested: false,
            }),
            ..Default::default()
        });
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: vec![CredentialSlot {
                header: "authorization".into(),
                source: "ANTHROPIC_AUTH_TOKEN".into(),
                layer: "user settings env".into(),
            }],
            endpoint: "llm-gateway.example.com".into(),
            transport: None,
        });
        state
    }

    /// The chat on Claude Opus 5.5 at its default effort and ceiling.
    pub(super) fn on_claude(state: &mut ChatModelState) {
        state.preferences.model = Some("claude/claude-opus-5-5".into());
        state.display.model = "claude/claude-opus-5-5".into();
        state.display.thinking = "medium".into();
        state.display.context_tokens = 400_000;
        state.context_limit = 1_000_000;
        state.context_choices = vec![200_000, 400_000, 1_000_000];
        state.context_reason = "Claude Opus 5.5 supports 1M. 400K is Quip's default for it.".into();
        state.context_hint = String::new();
    }

    #[test]
    fn a_highlighted_claude_row_shows_its_badge_efforts_and_recommended_context() {
        let mut app = attached();
        let mut state = claude_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        for _ in 0..3 {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 110);
        for expected in [
            "→   claude-opus-5-5  Claude Opus 5.5  [Claude]",
            "Model Name: Claude Opus 5.5 via llm-gateway.example.com",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(
            !text.contains("●medium") && !text.contains("Context  "),
            "{text}"
        );
        let text = choose_model(&mut app, &actions, "claude-opus-5-5");
        for expected in [
            "   low",
            "→ ●medium",
            "   high",
            "   xhigh",
            "   max",
            "  Context  200K ─ ●400K (Recommended) ─ 1M",
            "Claude Opus 5.5 supports 1M. 400K is Quip's default for it.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        // 1M is one keypress right of the default.
        app.key(key(KeyCode::End, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
        let text = panel_text(&app, 110);
        assert!(
            text.contains("→ Context  200K ─ 400K (Recommended) ─ ●1M"),
            "{text}"
        );
        assert!(text.contains("Home selects the default, 400K."), "{text}");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(
            change,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("claude/claude-opus-5-5".into()),
                ChatModelChange::Context(Some(1_000_000)),
            ])
        );
        on_claude(&mut state);
        state
            .preferences
            .context_by_model
            .insert("claude/claude-opus-5-5".into(), 1_000_000);
        state.display.context_tokens = 1_000_000;
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(
            app.status,
            "Model: claude-opus-5-5 · effort medium · context 1M"
        );
        assert!(app.transcript.rows(120).iter().any(|row| {
            row.to_string()
                .contains("Context window 1,048,576 → 1,000,000")
        }));

        // A local row keeps its own levels and ceilings.
        app.command("/model", &actions);
        for _ in 0..3 {
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 110);
        assert!(text.contains("→   qwen-abliterated"), "{text}");
        let text = choose_model(&mut app, &actions, "qwen-abliterated");
        assert!(text.contains("   off") && text.contains("   low"), "{text}");
        assert!(text.contains("(max)"), "{text}");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        // Search covers the provider and the label.
        app.command("/model claude/opus", &actions);
        let text = panel_text(&app, 110);
        assert!(text.contains("→ ✓ claude-opus-5-5"), "{text}");
        assert!(!text.contains("qwen"), "{text}");
    }

    #[test]
    fn on_a_claude_model_effort_and_context_send_external_changes() {
        let mut app = attached();
        let mut state = claude_state(&app);
        on_claude(&mut state);
        state
            .preferences
            .context_by_model
            .insert("claude/claude-opus-5-5".into(), 1_000_000);
        state.display.context_tokens = 1_000_000;
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        let footer = app.inline_document(120, 32).last().unwrap().to_string();
        assert!(
            footer.contains("(Claude) claude-opus-5-5 • medium"),
            "{footer}"
        );

        app.command("/model", &actions);
        let text = panel_text(&app, 110);
        assert!(text.contains("→ ✓ claude-opus-5-5"), "{text}");
        let text = choose_model(&mut app, &actions, "claude-opus-5-5");
        assert!(
            text.contains("  Context  200K ─ 400K (Recommended) ─ ●1M"),
            "{text}"
        );
        // Home returns to the default, which is sent as `None`.
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::End, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        let text = panel_text(&app, 110);
        assert!(text.contains("●400K (Recommended)"), "{text}");
        assert!(text.contains("●high"), "{text}");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(
            change,
            ChatModelChange::Batch(vec![
                ChatModelChange::Effort(Some("high".into())),
                ChatModelChange::Context(None),
            ])
        );
        state.preferences.effort = Some("high".into());
        state.preferences.context_by_model.clear();
        state.display.thinking = "high".into();
        state.display.context_tokens = 400_000;
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(
            app.status,
            "Model: claude-opus-5-5 · effort high · context default (400K)"
        );

        // Shift+Tab walks the efforts, and /effort names one.
        app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Effort(Some("xhigh".into())));
        state.preferences.effort = Some("xhigh".into());
        state.display.thinking = "xhigh".into();
        chat_model_update(&mut app, &state, Some(change));
        app.command("/effort MAX", &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Effort(Some("max".into())));
        state.preferences.effort = Some("max".into());
        state.display.thinking = "max".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Effort: max");
        app.command("/effort minimal", &actions);
        assert_eq!(
            app.status,
            "Unknown effort level \"minimal\". Available levels: low, medium, high, xhigh, max."
        );
        assert!(messages.try_recv().is_err());
    }

    /// A Codex row, as a gateway lists it (EP §5.6.2).
    pub(super) fn codex_row(slug: &str, name: &str, untested: bool) -> ChatModel {
        ChatModel {
            id: format!("codex/{slug}"),
            name: name.into(),
            provider: "Codex".into(),
            context_tokens: 258_400,
            output_tokens: 128_000,
            images: true,
            display_id: Some(slug.into()),
            context: Some(ModelContext {
                choices: vec![65_536, 131_072, 258_400],
                default: 258_400,
                reason: format!("{name} has a 272K window, 258K of it usable as Codex counts it."),
            }),
            external: Some(ExternalModelInfo {
                provider_id: ExternalProviderId::Codex,
                wire_model: slug.into(),
                api_window: 272_000,
                efforts: ["low", "medium", "high"]
                    .map(|id| EffortOption {
                        id: id.into(),
                        label: id.into(),
                        description: format!("{id} effort"),
                    })
                    .to_vec(),
                default_effort: Some("medium".into()),
                image_tier: Some(ImageTier::OpenAi),
                billing: Billing::Unknown,
                endpoint_label: "127.0.0.1".into(),
                via: Some("Codex provider gateway".into()),
                untested,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn codex_rows_carry_their_badge_efforts_default_context_and_untested_mark() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.models.push(codex_row("gpt-5.5", "GPT-5.5", false));
        state.models.push(codex_row("gpt-lite", "GPT Lite", true));
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Codex,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: "127.0.0.1".into(),
            transport: None,
        });
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        for _ in 0..3 {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 110);
        for expected in [
            "→   gpt-5.5  GPT-5.5  [Codex]",
            "    gpt-lite  GPT Lite  [Codex]  untested",
            "  ✓ qwen-abliterated",
            "enter next",
            "Model Name: GPT-5.5 via 127.0.0.1",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        let text = choose_model(&mut app, &actions, "gpt-5.5");
        assert!(messages.try_recv().is_err());
        for expected in [
            "   low",
            "→ ●medium",
            "   high",
            "  Context  64K ─ 128K ─ ●258400 (default)",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(!text.contains("Recommended"), "{text}");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert_eq!(
            sent_change(&mut messages),
            ChatModelChange::Model("codex/gpt-5.5".into())
        );
    }

    /// Through the Codex pipe, `/model`'s detail line names Codex's own
    /// login and, once Codex reported it, the plan usage the model draws on.
    #[test]
    fn a_codex_pipe_row_names_codexs_login_and_plan_usage_on_its_detail_line() {
        let mut app = attached();
        let mut state = model_state(&app);
        let mut row = codex_row("gpt-5.5", "GPT-5.5", false);
        if let Some(external) = row.external.as_mut() {
            external.endpoint_label = "Codex pipe".into();
            external.via = None;
        }
        state.models.push(row);
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Codex,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: "Codex pipe".into(),
            transport: Some(quip_types::ProviderTransport {
                transport: "codex-pipe".into(),
                kind: "chatgpt".into(),
                login: "ChatGPT login (plus)".into(),
                plan_usage: Some(quip_types::PlanUsage {
                    primary_percent: Some(12),
                    secondary_percent: Some(40),
                }),
            }),
        });
        chat_model_update(&mut app, &state, None);
        let (actions, _messages) = mpsc::channel(4);
        app.command("/model", &actions);
        for _ in 0..3 {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 140);
        let expected = "Model Name: GPT-5.5 via Codex pipe, ChatGPT login (plus), plan 12%/40%.";
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }

    #[test]
    fn an_unusable_provider_shows_one_dim_status_line_and_no_rows() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Unavailable,
            code: "claude.helper_not_yet".into(),
            guidance: "Claude Code gets its key from apiKeyHelper (user settings), which this \
                       version of Quip doesn't run yet."
                .into(),
            credentials: Vec::new(),
            endpoint: String::new(),
            transport: None,
        });
        chat_model_update(&mut app, &state, None);
        let (actions, _messages) = mpsc::channel(4);
        app.command("/model", &actions);
        let text = panel_text(&app, 200);
        assert!(!text.contains("[Claude]"), "{text}");
        assert!(
            text.contains(
                "  Claude unavailable: Claude Code gets its key from apiKeyHelper (user \
                 settings), which this version of Quip doesn't run yet. Run `quip provider \
                 check claude`."
            ),
            "{text}"
        );
    }

    /// While Quip is still asking `claude` which login it uses, `/model`
    /// says so in one muted line, with no advice to run a check, and lists
    /// no Claude row; a gateway route names the claude CLI session once.
    #[test]
    fn a_provider_still_checking_shows_a_short_state_and_a_gateway_route_its_session() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Unavailable,
            code: "claude.checking_login".into(),
            guidance: "Quip is still asking Claude Code which login it uses; its models are \
                       listed once it answers."
                .into(),
            credentials: Vec::new(),
            endpoint: String::new(),
            transport: None,
        });
        chat_model_update(&mut app, &state, None);
        let (actions, _messages) = mpsc::channel(4);
        app.command("/model", &actions);
        let text = panel_text(&app, 200);
        assert!(text.contains("  Claude • checking login…"), "{text}");
        assert!(!text.contains("unavailable"), "{text}");
        assert!(!text.contains("quip provider check"), "{text}");

        let mut app = attached();
        let mut state = model_state(&app);
        state.models.push(quip_types::ChatModel {
            id: "claude/claude-opus-5-5".into(),
            name: "Claude Opus 5.5".into(),
            provider: "Claude".into(),
            external: Some(quip_types::ExternalModelInfo {
                provider_id: ExternalProviderId::Claude,
                wire_model: "claude-opus-5-5".into(),
                api_window: 200_000,
                efforts: Vec::new(),
                default_effort: None,
                image_tier: None,
                billing: quip_types::Billing::Unknown,
                endpoint_label: "gw.example".into(),
                via: None,
                untested: false,
            }),
            ..Default::default()
        });
        state.providers.push(ProviderStatus {
            provider_id: ExternalProviderId::Claude,
            state: ProviderState::Ready,
            code: String::new(),
            guidance: String::new(),
            credentials: Vec::new(),
            endpoint: "gw.example".into(),
            transport: Some(quip_types::ProviderTransport {
                transport: "claude-session".into(),
                kind: "gateway_refused".into(),
                login: "claude CLI session (gateway refuses direct requests)".into(),
                plan_usage: None,
            }),
        });
        chat_model_update(&mut app, &state, None);
        let (actions, _messages) = mpsc::channel(4);
        app.command("/model", &actions);
        for _ in 0..3 {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        }
        let text = panel_text(&app, 200);
        let expected = "via gw.example, claude CLI session (gateway refuses direct requests).";
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        assert_eq!(text.matches("gw.example").count(), 1, "{text}");
    }

    #[test]
    fn a_scheduled_retry_counts_down_and_a_failed_one_leaves_an_error() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Waiting;
        let now = quip_runtime::now_ms();
        run.model_retry = Some(ModelRetry {
            attempt: 1,
            max_attempts: 3,
            cause: Some(TransientCause::Overloaded),
            error: "Claude is overloaded".into(),
            status: ModelRetryStatus::Scheduled {
                delay_ms: 5_000,
                scheduled_at: now,
                eligible_at: now + 4_500,
            },
        });
        app.update(Update::Run(Some(run.clone())));
        let dock = app
            .inline_document(120, 32)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(dock.contains("Retrying (1/3) in "), "{dock}");
        assert!(!dock.contains("Working"), "{dock}");

        let mut failed = run.clone();
        failed.state = RunState::Blocked;
        failed.model_retry = Some(ModelRetry {
            attempt: 3,
            status: ModelRetryStatus::Failed {
                retry_not_before: None,
                final_transient: true,
            },
            ..run.model_retry.clone().unwrap()
        });
        app.update(Update::Run(Some(failed.clone())));
        let text = app
            .inline_document(160, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Error: Retry failed after 3 attempts: Claude is overloaded"),
            "{text}"
        );
        // A refresh of the same failed run adds nothing.
        app.update(Update::Run(Some(failed.clone())));
        let text = app
            .inline_document(160, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text.matches("Error: Retry failed after 3 attempts").count(),
            1,
            "{text}"
        );
    }

    fn open_chat_context(app: &mut App, actions: &mpsc::Sender<Action>) {
        app.command("/model", actions);
        choose_model(app, actions, "qwen-abliterated");
        app.key(key(KeyCode::End, KeyModifiers::NONE), actions);
        let rows = panel_text(app, 110);
        assert!(rows.contains("→ Context  "), "{rows}");
    }

    #[test]
    fn managed_full_context_is_a_distinct_choice_even_at_the_current_maximum() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.models[0].local = Some(Default::default());
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        open_chat_context(&mut app, &actions);
        assert!(panel_text(&app, 120).contains("End pins 1M"));
        assert!(panel_text(&app, 120).contains("●1M (max)"));
        app.key(key(KeyCode::End, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 120).contains("●1M (pinned)"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Context(Some(1_048_576)));
        state.preferences.context_tokens = Some(1_048_576);
        state.preferences.revision += 1;
        chat_model_update(&mut app, &state, Some(change));
        open_chat_context(&mut app, &actions);
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 120).contains("●1M (max)"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let Action::SetChatModels(reset) = messages.try_recv().unwrap() else {
            panic!("expected a context reset");
        };
        assert_eq!(reset.expected_revision, state.preferences.revision);
        assert_eq!(reset.change, ChatModelChange::Context(None));
    }

    #[test]
    fn home_returns_to_a_smaller_automatic_window_after_a_full_context_request() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.models[0].local = Some(Default::default());
        state.models[0].context = Some(quip_types::ModelContext {
            choices: vec![32_768, 131_072, 1_048_576],
            default: 131_072,
            reason: "Measured on this host".into(),
        });
        state.preferences.context_tokens = Some(1_048_576);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        open_chat_context(&mut app, &actions);
        assert!(panel_text(&app, 120).contains("●1M (pinned)"));
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        let text = panel_text(&app, 120);
        assert!(text.contains("●128K (auto)"), "{text}");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert_eq!(sent_change(&mut messages), ChatModelChange::Context(None));
    }

    #[test]
    fn context_home_selects_auto_and_a_conflict_keeps_the_panel_open() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.preferences.context_tokens = Some(65_536);
        state.display.context_tokens = 65_536;
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        open_chat_context(&mut app, &actions);
        let text = panel_text(&app, 110);
        assert!(
            text.contains("→ Context  16K ─ 32K ─ ●64K ─ 128K"),
            "{text}"
        );
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("●1M (max)"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Context(None));

        // Another client saved first: the refreshed state arrives with the error.
        let mut current = state.clone();
        current.preferences.revision = 6;
        current.preferences.thinking = Some(ReasoningLevel::Low);
        current.display.thinking = "low".into();
        app.update(Update::ChatModels {
            session_id: state.session_id,
            state: Some(Box::new(current.clone())),
            change: Some(change),
            error: Some("Conflict: chat model settings changed".into()),
        });
        assert!(app.models.modal.is_some());
        assert!(
            app.status.contains("changed in another client"),
            "{}",
            app.status
        );
        let text = panel_text(&app, 110);
        assert!(
            text.contains("●1M (max)"),
            "the context draft survives: {text}"
        );
        assert!(
            text.contains("●low"),
            "untouched effort follows the refresh: {text}"
        );
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a retry");
        };
        assert_eq!(update.expected_revision, 6);
        assert_eq!(update.change, ChatModelChange::Context(None));
    }

    #[test]
    fn auto_clears_a_saved_ceiling_above_a_lowered_limit() {
        let mut app = attached();
        let mut state = model_state(&app);
        // The daemon restarted with a lower ceiling than the saved choice.
        state.preferences.context_tokens = Some(131_072);
        state.display.context_tokens = 100_000;
        state.context_limit = 100_000;
        state.context_choices = vec![16_384, 32_768, 65_536, 100_000];
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        open_chat_context(&mut app, &actions);
        let text = panel_text(&app, 110);
        assert!(
            text.contains("→ Context  16K ─ 32K ─ 64K ─ ●100K (max)"),
            "{text}"
        );
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(change, ChatModelChange::Context(None));

        // Once acknowledged, auto on auto saves nothing.
        state.preferences.context_tokens = None;
        state.preferences.revision += 1;
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Context ceiling: max (100K)");
        open_chat_context(&mut app, &actions);
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none());
        assert!(messages.try_recv().is_err());
    }

    #[test]
    fn a_conflict_retry_keeps_the_model_another_client_chose() {
        for refresh_first in [false, true] {
            let mut app = attached();
            let state = model_state(&app);
            chat_model_update(&mut app, &state, None);
            let (actions, mut messages) = mpsc::channel(4);
            app.command("/effort", &actions);
            app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
            let change = sent_change(&mut messages);
            assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));

            // Another client switched the chat's model before this save landed.
            let mut current = state.clone();
            current.preferences.revision = 6;
            current.preferences.model = Some("qwen-standard".into());
            current.display.model = "qwen-standard".into();
            if refresh_first {
                chat_model_update(&mut app, &current, None);
            }
            app.update(Update::ChatModels {
                session_id: state.session_id,
                state: Some(Box::new(current)),
                change: Some(change),
                error: Some("Conflict: chat model settings changed".into()),
            });
            assert!(app.models.modal.is_some());
            let text = panel_text(&app, 110);
            assert!(
                text.contains("  Model  qwen-standard"),
                "the controls follow the new model: {text}"
            );
            assert!(!text.contains("qwen-abliterated"), "{text}");
            assert!(text.contains("●xhigh"), "the effort draft survives: {text}");
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
            let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
                panic!("expected a retry");
            };
            assert_eq!(update.expected_revision, 6);
            assert_eq!(
                update.change,
                ChatModelChange::Thinking(ReasoningLevel::Xhigh),
                "the retry must not switch the model back"
            );
        }
    }

    #[test]
    fn a_chosen_model_survives_refreshes_by_id() {
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        // A refresh reorders the daemon's models; the choice stays put.
        state.models.reverse();
        state.preferences.revision = 6;
        chat_model_update(&mut app, &state, None);
        let text = panel_text(&app, 110);
        assert!(text.contains("→   qwen-standard"), "{text}");
        assert!(text.contains("  ✓ qwen-abliterated"), "{text}");
        choose_model(&mut app, &actions, "qwen-standard");
        assert!(messages.try_recv().is_err());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a model change");
        };
        assert_eq!(update.expected_revision, 6);
        assert_eq!(
            update.change,
            ChatModelChange::Model("qwen-standard".into())
        );

        // When another client saves the same model first, Enter has nothing to save.
        let mut app = attached();
        let mut state = model_state(&app);
        chat_model_update(&mut app, &state, None);
        app.command("/model", &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        state.preferences.revision = 6;
        state.preferences.model = Some("qwen-standard".into());
        state.display.model = "qwen-standard".into();
        chat_model_update(&mut app, &state, None);
        choose_model(&mut app, &actions, "qwen-standard");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none());
        assert!(messages.try_recv().is_err());
    }

    #[test]
    fn switching_models_leaves_an_unsaved_effort_preference_unpinned() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.preferences.thinking = None;
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/model", &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        assert!(choose_model(&mut app, &actions, "qwen-standard").contains("→ ●high"));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        // The daemon default is unavailable here, so it uses the first level.
        assert!(choose_model(&mut app, &actions, "non-reasoning").contains("●off"));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        choose_model(&mut app, &actions, "qwen-standard");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let change = sent_change(&mut messages);
        assert_eq!(
            change,
            ChatModelChange::Model("qwen-standard".into()),
            "an untouched effort row must not save a level"
        );
        state.preferences.revision = 6;
        state.preferences.model = Some("qwen-standard".into());
        state.display.model = "qwen-standard".into();
        chat_model_update(&mut app, &state, Some(change));
        assert_eq!(app.status, "Model: qwen-standard");

        // A chosen level that the daemon would not pick is saved with the model.
        app.command("/model", &actions);
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected a chat model update");
        };
        assert_eq!(
            update.change,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen-abliterated".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ])
        );
    }

    #[test]
    fn narrow_context_slider_keeps_the_choice_visible() {
        let mut app = attached();
        let mut state = model_state(&app);
        state.preferences.context_tokens = Some(32_768);
        state.display.context_tokens = 32_768;
        chat_model_update(&mut app, &state, None);
        let (actions, _messages) = mpsc::channel(4);
        app.command("/model", &actions);
        choose_model(&mut app, &actions, "qwen-abliterated");
        let text = panel_text(&app, 48);
        let slider = text
            .lines()
            .find(|line| line.contains("Context  "))
            .unwrap();
        assert!(slider.contains("●32K"), "{slider}");
        assert!(slider.ends_with(" ─ …"), "{slider}");
        assert!(
            unicode_width::UnicodeWidthStr::width(slider) <= 48,
            "{slider}"
        );
        app.key(key(KeyCode::End, KeyModifiers::NONE), &actions);
        assert!(panel_text(&app, 110).contains("→ Context"));
        // An older daemon reports no ceiling. Return focus to the levels.
        state.context_limit = 0;
        state.context_choices.clear();
        chat_model_update(&mut app, &state, None);
        let text = panel_text(&app, 110);
        assert!(!text.contains("Context  "), "{text}");
        assert!(
            text.contains("Reasoning effort") && text.contains("→ ●high"),
            "{text}"
        );
    }

    #[test]
    fn scoped_selector_saves_the_cycle_order_for_only_the_attached_chat() {
        let mut app = attached();
        let state = model_state(&app);
        let mut unrelated = state.clone();
        unrelated.session_id = SessionId::new();
        unrelated.display.model = "non-reasoning".into();
        chat_model_update(&mut app, &state, None);
        chat_model_update(&mut app, &unrelated, None);
        assert_eq!(app.effective_profile().unwrap().model, "qwen-abliterated");
        let (actions, mut messages) = mpsc::channel(4);
        app.command("/scoped-models", &actions);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
        app.key(key(KeyCode::Up, KeyModifiers::ALT), &actions);
        let Action::SetChatModels(update) = messages.try_recv().unwrap() else {
            panic!("expected an ordered scope update");
        };
        assert_eq!(update.session_id, state.session_id);
        assert_eq!(
            update.change,
            ChatModelChange::Scope(vec![
                "qwen-standard".into(),
                "qwen-abliterated".into(),
                "non-reasoning".into(),
            ])
        );
    }

    #[test]
    fn opening_the_model_picker_before_attach_snapshot_preserves_the_editor() {
        let mut app = attached();
        let state = model_state(&app);
        let (actions, mut messages) = mpsc::channel(4);
        app.editor.set_text("keep this draft").unwrap();
        app.key(key(KeyCode::Char('l'), KeyModifiers::CONTROL), &actions);
        assert!(
            matches!(messages.try_recv().unwrap(), Action::ReadChatModels(id) if id == state.session_id)
        );
        chat_model_update(&mut app, &state, None);
        app.apply_requested_chat_model(&actions);
        assert!(app.models.modal.is_some());
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
        assert!(app.models.modal.is_none());
        assert_eq!(app.editor.text(), "keep this draft");
    }

    #[test]
    fn a_late_model_panel_stays_closed_under_a_dialog_opened_meanwhile() {
        for dialog in ["/delete", "/import saved.jsonl", "/rename"] {
            let mut app = attached();
            let state = model_state(&app);
            let (actions, mut messages) = mpsc::channel(4);
            app.command("/model", &actions);
            assert!(matches!(
                messages.try_recv().unwrap(),
                Action::ReadChatModels(_)
            ));
            app.command(dialog, &actions);
            chat_model_update(&mut app, &state, None);
            app.apply_requested_chat_model(&actions);
            assert!(app.models.modal.is_none(), "{dialog}");
            // The dialog on screen still takes the keys.
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
            assert!(
                app.delete_dialog.is_none()
                    && app.import_prompt.is_none()
                    && app.rename_dialog.is_none(),
                "{dialog}"
            );
            assert!(messages.try_recv().is_err(), "{dialog}");
            // With the dialog closed, /model opens the panel at once.
            app.command("/model", &actions);
            assert!(app.models.modal.is_some(), "{dialog}");
        }
    }

    #[test]
    fn shell_enter_strips_bangs_and_runs_outside_the_agent_queue() {
        for (draft, command, excluded) in [
            ("  !  echo hello  ", "echo hello", false),
            ("!!printf 'a\nb' ", "printf 'a\nb'", true),
            ("!!!cmd", "!cmd", true),
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            app.run = Some(running(&app));
            app.editor.set_text(draft).unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            let Action::RunShell(request) = rx.try_recv().unwrap() else {
                panic!("expected direct shell");
            };
            assert_eq!(request.command, command);
            assert_eq!(request.exclude_from_context, excluded);
            assert_eq!(app.running_shell().unwrap().request.id, request.id);
            assert!(app.editor.is_empty());
            app.editor.history_previous();
            assert_eq!(app.editor.text(), draft.trim());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(rx.try_recv().is_err());
            assert!(app.status.contains("already running"));
            assert_eq!(app.editor.text(), draft.trim());
            // A streaming model handles Escape first. Once it settles, Escape cancels the shell.
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
            app.run = None;
            app.pending = false;
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert!(
                matches!(rx.try_recv(), Ok(Action::CancelShell { scope, id }) if id == request.id && scope == request.scope())
            );
        }
    }

    #[test]
    fn shell_bare_bangs_and_active_followup_keep_prompt_semantics() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut app = attached();
        app.editor.set_text("!!").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, .. }) if text == "!!"));
        app.pending = false;
        app.run = Some(running(&app));
        app.editor.set_text("!!echo literal").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::QueueInput { text, kind: QueuedInputKind::FollowUp, .. }) if text == "!!echo literal")
        );
        app.run = None;
        app.pending = false;
        app.editor.set_text(" !echo unsent").unwrap();
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.editor.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn shell_live_output_is_replaced_by_the_journal_and_respects_chat_scope() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut app = attached();
        app.editor.set_text("!!echo hello").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Action::RunShell(request) = rx.try_recv().unwrap() else {
            panic!("expected shell");
        };
        let mut record = app.running_shell().unwrap().clone();
        record.output = "hello".into();
        record.status = UserShellStatus::Completed { exit_code: 0 };
        app.update(Update::Shell(Box::new(record.clone())));
        assert!(app.running_shell().is_none());
        let branch = app.branch.clone().unwrap();
        let node = ConversationNode {
            step_ms: None,
            id: NodeId(request.id.0),
            parent: None,
            session_id: request.session_id,
            branch_id: branch.id,
            created_at: 1,
            payload: NodePayload::UserShell(UserShellResult {
                command: request.command.clone(),
                output: record.output.clone(),
                exit_code: Some(0),
                cancelled: false,
                exclude_from_context: true,
                truncated: false,
            }),
        };
        app.update(Update::History {
            branch,
            nodes: vec![node],
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        assert!(app.shells.is_empty());
        app.update(Update::Shell(Box::new(record.clone())));
        assert!(app.shells.is_empty());
        record.request.branch_id = BranchId::new();
        app.update(Update::Shell(Box::new(record)));
        assert!(app.shells.is_empty());
    }

    #[test]
    fn tool_facts_follow_the_history_window_and_merge_later_changes() {
        let mut app = attached();
        let branch = app.branch.clone().unwrap();
        let summary = |call_id: &str, state| ToolSummary {
            call_id: call_id.into(),
            tool_id: ToolInvocationId::new(),
            run_id: None,
            name: "bash".into(),
            state,
            is_error: None,
            uncertain: false,
            exit_code: None,
            wall_ms: None,
            lines: None,
            diff: None,
            created: None,
            has_patch: false,
            job: None,
        };
        let history = |summaries| Update::History {
            branch: branch.clone(),
            nodes: Vec::new(),
            older: false,
            summaries,
            names: Default::default(),
        };
        app.update(history(vec![
            summary("a", ToolState::Settled),
            summary("b", ToolState::Started),
        ]));
        app.update(Update::ToolSummaries(vec![summary(
            "b",
            ToolState::Settled,
        )]));
        let mut states = app
            .tool_summaries
            .values()
            .map(|summary| (summary.call_id.as_str(), summary.state))
            .collect::<Vec<_>>();
        states.sort_unstable_by_key(|(call_id, _)| *call_id);
        assert_eq!(
            states,
            [("a", ToolState::Settled), ("b", ToolState::Settled)]
        );
        app.update(history(vec![summary("c", ToolState::Prepared)]));
        assert_eq!(
            app.tool_summaries.keys().collect::<Vec<_>>(),
            [&"c".to_owned()]
        );
    }

    /// A saved chat may start a new turn after an unknown tool result.
    /// An ephemeral chat uses its separate effect log.
    #[test]
    fn enter_after_an_unknown_result_sends_one_new_turn_without_resuming_a_held_goal() {
        let existing = attached();
        let mut run = running(&existing);
        let session = existing.session.unwrap();
        let branch = existing.branch.unwrap();
        let mut message = Message::text(Role::Assistant, "");
        message.content = vec![ContentBlock::ToolCall {
            call_id: "u1".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/app.rs",
                "edits": [{"oldText": "old", "newText": "new"}]
            }),
            item: None,
        }];
        let node = ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: session.id,
            branch_id: branch.id,
            parent: None,
            payload: NodePayload::Message(message),
            created_at: 1,
        };
        let summary = ToolSummary {
            call_id: "u1".into(),
            tool_id: ToolInvocationId::new(),
            run_id: Some(run.id),
            name: "edit".into(),
            state: ToolState::OutcomeUnknown,
            is_error: None,
            uncertain: true,
            exit_code: None,
            wall_ms: None,
            lines: None,
            diff: None,
            created: None,
            has_patch: false,
            job: None,
        };
        let mut app = App::default();
        for (state, held, ephemeral) in [
            (RunState::Blocked, None, true),
            (RunState::Blocked, Some(GoalStatusKind::Blocked), false),
            (RunState::Paused, Some(GoalStatusKind::Paused), false),
            (RunState::Interrupted, Some(GoalStatusKind::Blocked), false),
            (RunState::Blocked, None, false),
            (RunState::Paused, None, false),
            (RunState::Interrupted, None, false),
            (RunState::Blocked, None, true),
        ] {
            run.state = state;
            app.update(Update::Attached {
                ephemeral,
                session: Box::new(session.clone()),
                branch: branch.clone(),
                nodes: vec![node.clone()],
                run: Some(run.clone()),
                summaries: vec![summary.clone()],
                names: Default::default(),
            });
            let goal = held.map(|status| GoalCard {
                id: Some(GoalId::new()),
                status,
                objective: "Held while chatting".into(),
                blocked_on: Some("output limit · /goal resume".into()),
            });
            app.update(Update::GoalCard {
                session_id: session.id,
                goal: goal.clone(),
            });
            if held.is_some() {
                app.update(Update::InputQueue {
                    branch_id: branch.id,
                    items: vec![QueuedInputPreview {
                        images: Vec::new(),
                        observer_reply: false,
                        reply_during_tool: None,
                        waiting_for_workspace: false,
                        id: Some(NodeId::new()),
                        kind: QueuedInputKind::Steering,
                        goal_id: None,
                        preview: "Include progress indicators".into(),
                    }],
                });
            }
            let queue = app.input_queue.clone();
            let shown = drawn_screen(&mut app, 200, 24);
            assert!(shown.contains("Outcome unknown."), "{shown}");
            assert_eq!(
                shown.contains("quip run reconcile-effect"),
                ephemeral,
                "{shown}"
            );
            let (tx, mut rx) = mpsc::channel(2);
            app.editor.set_text("new task").unwrap();
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            if ephemeral {
                assert!(rx.try_recv().is_err());
                assert!(app.status.contains("/new"), "{}", app.status);
                assert!(!app.status.contains("/run-resume"));
                assert!(shown.contains("/new"), "{shown}");
                assert_eq!(app.editor.text(), "new task");
            } else {
                assert!(
                    !shown.contains("/reconcile") && !shown.contains("/run-resume"),
                    "{shown}"
                );
                assert!(matches!(rx.try_recv(), Ok(Action::Submit {
                    supersede: Some(lease), text, ..
                }) if lease == run.lease() && text == "new task"));
                assert!(rx.try_recv().is_err());
                assert!(app.editor.is_empty());
                assert_eq!(app.goal, goal);
                assert_eq!(app.input_queue, queue);
            }
        }
    }

    #[test]
    fn tool_result_images_are_sized_through_the_worker_one_batch_at_a_time() {
        let mut app = attached();
        // Full boxes, which Ctrl+O expands to the image line; with `reads`
        // on, a read keeps its collapsed header.
        app.apply_appearance(quip_types::Appearance::full());
        let (tx, mut rx) = mpsc::channel(16);
        let branch = app.branch.clone().unwrap();
        let source = BlobRef {
            sha256: "a".repeat(64),
            byte_length: 2_048,
            media_type: "image/png".into(),
        };
        let mut call = Message::text(Role::Assistant, "");
        call.content = vec![ContentBlock::ToolCall {
            call_id: "call".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "chart.png"}),
            item: None,
        }];
        let mut result = Message::text(Role::Tool, "");
        result.content = vec![ContentBlock::Image {
            source: source.clone(),
        }];
        result.tool_call_id = Some("call".into());
        let nodes = [call, result]
            .into_iter()
            .map(|message| ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                session_id: branch.session_id,
                branch_id: branch.id,
                parent: None,
                payload: NodePayload::Message(message),
                created_at: 1,
            })
            .collect();
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        app.read_image_dimensions(&tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::ImageDimensions(sources)) if sources == [source.clone()])
        );
        app.read_image_dimensions(&tx);
        assert!(rx.try_recv().is_err());
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            &tx,
        );
        assert!(drawn_screen(&mut app, 80, 20).contains(" [Image: [image/png]] "));
        app.update(Update::ImageDimensions(vec![(
            source.sha256.clone(),
            Some(quip_types::image::ImageDimensions {
                width: 800,
                height: 600,
            }),
        )]));
        app.read_image_dimensions(&tx);
        assert!(rx.try_recv().is_err());
        assert!(drawn_screen(&mut app, 80, 20).contains(" [Image: [image/png] 800x600] "));
    }

    #[test]
    fn first_attach_preserves_a_draft_edited_while_connecting() {
        let existing = attached();
        let mut app = App::default();
        app.finish_external_edit(Ok("edited draft\n".into()));
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(existing.session.unwrap()),
            branch: existing.branch.unwrap(),
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
        assert_eq!(app.editor.text(), "edited draft");
    }

    #[test]
    fn standalone_resume_exposes_active_chats_in_other_projects() {
        let existing = attached();
        let mut other = running(&existing);
        let session = existing.session.unwrap();
        let mut app = App {
            launch_cwd: "/different project".into(),
            ..App::default()
        };

        other.state = RunState::Waiting;
        app.update(Update::Picker(vec![PickerRow {
            ephemeral: false,
            shell: None,
            session: session.clone(),
            run: Some(other.clone()),
            goal: None,
            first_prompt: None,
            message_count: 1,
            coordination: Default::default(),
        }]));
        assert!(app.picker_all);
        assert_eq!(app.filtered_rows()[0].session.id, session.id);

        let (tx, _) = mpsc::channel(2);
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert!(app.filtered_rows().is_empty());

        other.state = RunState::Paused;
        app.update(Update::Picker(vec![PickerRow {
            ephemeral: false,
            shell: None,
            session,
            run: Some(other),
            goal: None,
            first_prompt: None,
            message_count: 1,
            coordination: Default::default(),
        }]));
        assert!(app.picker_all);
        assert_eq!(app.filtered_rows().len(), 1);
    }

    #[test]
    fn standalone_resume_exposes_and_searches_a_detached_goal_without_a_run() {
        let session = attached().session.unwrap();
        let mut app = App {
            launch_cwd: "/different project".into(),
            ..App::default()
        };
        app.update(Update::Picker(vec![PickerRow {
            ephemeral: false,
            shell: None,
            session: session.clone(),
            run: None,
            goal: Some(GoalCard {
                id: None,
                objective: "Fix the λ parser".into(),
                status: GoalStatusKind::Waiting,
                blocked_on: None,
            }),
            first_prompt: None,
            message_count: 0,
            coordination: Default::default(),
        }]));
        assert!(app.picker_all);
        app.editor.set_text("λ parser").unwrap();
        assert_eq!(app.filtered_rows()[0].session.id, session.id);
    }

    #[test]
    fn manual_compaction_cancels_its_request_and_preserves_new_draft_text() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("/compact  Keep λ  ").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Action::Compact(request) = rx.try_recv().unwrap() else {
            panic!("expected a compaction request");
        };
        assert_eq!(request.instructions.as_deref(), Some("Keep λ"));
        assert!(app.editor.is_empty());
        app.editor.set_text("next draft").unwrap();

        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::CancelSummary(id)) if id == request.id));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());

        app.update(Update::Compaction {
            id: request.id,
            state: network::SummaryUpdate::Cancelled,
        });
        assert_eq!(app.editor.text(), "next draft");
        assert!(!app.pending);
        assert!(app.compaction.is_none());
    }

    #[test]
    fn slow_paste_preserves_input_order_and_can_be_cancelled_before_submit() {
        let mut app = attached();
        let (actions, mut received) = mpsc::channel(4);
        app.attachments.reading = true;
        app.event(Event::Paste("later text".into()), &actions);
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &actions,
        );
        assert!(app.editor.is_empty());
        assert!(received.try_recv().is_err());
        let target = app.session.as_ref().unwrap().id;
        app.attachments.reading = false;
        assert!(app.finish_paste(target, attachments::Pasted::Text("first ".into())));
        while let Some(event) = app.attachments.next_event() {
            app.event(event, &actions);
        }
        assert!(
            matches!(received.try_recv(), Ok(Action::Submit { text, .. }) if text == "first later text")
        );

        app.attachments.reading = true;
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &actions,
        );
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &actions,
        );
        assert!(!app.attachments.reading && app.attachments.next_event().is_none());
        assert!(received.try_recv().is_err());

        app.attachments.reading = true;
        app.editor.set_text("unfinished paste").unwrap();
        let interrupt = Event::Key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.event(interrupt.clone(), &actions).0);
        assert!(!app.attachments.reading && app.editor.is_empty());
        assert!(app.input.close_deadline.is_some());
        assert!(app.event(interrupt, &actions).0);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_paste_over_an_editor_selection_replaces_it_and_pads_from_its_edges() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.editor.set_text("see this file now").unwrap();
        // Selecting `this file` leaves spaces on both sides, so the label needs none.
        app.editor.select(4, 13);
        let file = quip_runtime::prompt::Attachment::text("a.txt".into(), "contents".into());
        assert!(app.finish_paste(id, attachments::Pasted::Files("a.txt".into(), vec![file])));
        assert_eq!(app.editor.text(), "see a.txt now");
        // Text replaces a selection too.
        app.editor.select(4, 9);
        assert!(app.finish_paste(id, attachments::Pasted::Text("b.txt".into())));
        assert_eq!(app.editor.text(), "see b.txt now");
    }

    #[test]
    fn attached_path_at_the_start_of_the_draft_can_match_a_command_name() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(2);
        let file = quip_runtime::prompt::Attachment::text("/new".into(), "contents".into());
        assert!(app.finish_paste(
            id,
            attachments::Pasted::Files("/new".into(), vec![file.clone()])
        ));
        assert!(app.save_draft());
        assert_eq!(app.drafts[&id], "/new");
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        let Action::Submit {
            text, attachments, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected the attached file to be submitted");
        };
        assert_eq!(text, "/new");
        assert!(attachments == vec![file]);

        app.update(Update::Accepted);
        // History remembers text, never the file bytes or permission to run /new.
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "/new");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit { text, attachments, from_queue: Some(QueuedText::Literal), .. })
                if text == "/new" && attachments.is_empty()
        ));
        app.update(Update::Accepted);
        app.editor.set_text("/new").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::New { prompt: None, .. })
        ));
    }

    #[test]
    fn pending_send_stays_visible_and_later_input_remains_an_unsent_draft() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(3);
        app.editor.set_text("first message\nline two").unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
        app.update(Update::Status("Busy".into()));
        app.editor.set_text("second message").unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        let screen = drawn_screen(&mut app, 96, 24);
        assert!(
            screen.contains("Sending · awaiting confirmation · first message…"),
            "{screen}"
        );
        assert!(screen.contains("Draft not sent."));
        assert!(!screen.contains("Queued for"));
        assert_eq!(app.editor.text(), "second message");
        assert!(rx.try_recv().is_err());
        app.update(Update::Accepted);
        assert!(!drawn_screen(&mut app, 96, 24).contains("awaiting confirmation"));
        assert_eq!(app.editor.text(), "second message");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_unconfirmed_prompt_preview_never_crosses_chats_or_shows_private_input() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.pending = true;
        for text in ["/secret sample", "secret`sample`", "/agents tell X sample"] {
            app.prompt_in_transit = Some((id, text.into()));
            let screen = drawn_screen(&mut app, 80, 24);
            assert!(screen.contains("awaiting confirmation"));
            assert!(!screen.contains("sample"));
        }
        app.prompt_in_transit = Some((SessionId::new(), "other message".into()));
        assert!(!drawn_screen(&mut app, 80, 24).contains("other message"));
        app.ephemeral = true;
        app.prompt_in_transit = Some((id, "private message".into()));
        assert!(!drawn_screen(&mut app, 80, 24).contains("private message"));
    }

    #[test]
    fn submitting_preserves_exact_multiline_input_and_current_revision() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("  λ task\nline two\n").unwrap();
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        let Action::Submit {
            session,
            branch,
            text,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(text, "  λ task\nline two\n");
        assert_eq!(session.metadata_revision, 3);
        assert_eq!(branch.context_revision, 8);
        assert!(app.editor.is_empty());
        assert!(app.pending);
        app.editor.set_text("another draft").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "another draft");
        app.update(Update::Error {
            message: "conflict".into(),
            draft: Some(text.clone()),
        });
        assert_eq!(app.editor.text(), "another draft");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), text);
    }

    #[test]
    fn detach_never_pauses_but_abort_targets_the_observed_epoch() {
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        let (tx, mut rx) = mpsc::channel(4);
        assert!(app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx));
        assert!(rx.try_recv().is_err());
        assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx));
        let Action::Pause(lease) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(lease, run.lease());
        app.editor.set_text("still needed").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editor.text(), "still needed");
    }

    #[test]
    fn a_loaded_template_uses_the_chat_queue_and_reload_refreshes_completion() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let inventory = ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            templates: vec![PromptTemplateInfo {
                name: "review".into(),
                description: "Review changes".into(),
                argument_hint: Some("<branch>".into()),
                path: "/project/.quip/prompts/review.md".into(),
                scope: None,
            }],
            diagnostics: vec!["fixture warning".into()],
            ..Default::default()
        };
        app.update(Update::Resources {
            session_id: id,
            inventory,
        });
        app.run = Some(running(&app));
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("/review feature").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), Action::QueueInput {kind: QueuedInputKind::FollowUp, text, ..} if text == "/review feature")
        );
        app.update(Update::Accepted);
        app.run = None;
        app.editor.set_text("/reload").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Reload(s) if s == id));
        app.update(Update::Reloaded {
            session_id: id,
            result: Ok(ResourceReload {
                inventory: Default::default(),
                mcp: McpReload::Restarted,
                settings: Default::default(),
            }),
        });
        assert!(app.poll_reload(&tx));
        assert!(matches!(rx.try_recv().unwrap(), Action::ReadChatModels(s) if s == id));
        assert!(matches!(rx.try_recv().unwrap(), Action::McpReloaded(s) if s == id));
        app.editor.set_text("/review now").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.status.contains("Unknown command"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn skill_commands_go_to_the_daemon_without_a_listed_skill() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        // The listing has no skills, and the reference agent still expands or
        // sends the command, while a turn runs too.
        app.editor.set_text("/skill:fixture go").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), Action::Submit { text, .. } if text == "/skill:fixture go")
        );
        app.update(Update::Accepted);
        app.run = Some(running(&app));
        app.editor.set_text("/skill:").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), Action::QueueInput {kind: QueuedInputKind::FollowUp, text, ..} if text == "/skill:")
        );
        // The reference agent's error line for a skill that could not be read
        // stays in the transcript after the command is accepted.
        let message = "Skill \"fixture\" could not be loaded: skill body exceeds its byte limit";
        app.update(Update::SkillLoadFailed(message.into()));
        app.update(Update::Accepted);
        assert!(app.status.is_empty());
        let rows: Vec<String> = app
            .inline_document(100, 40)
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect();
        assert!(rows.contains(&format!(" {message}")), "{rows:#?}");
    }

    #[tokio::test]
    async fn up_recalls_name_resume_and_settings_before_the_prompt() {
        let mut app = attached();
        app.paths = Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
        app.settings_source = Some(settings::test_source());
        let (tx, mut rx) = mpsc::channel(4);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        let prompt = "Read note.txt then reply.";
        app.editor.set_text(prompt).unwrap();
        app.key(enter, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, .. }) if text == prompt));
        app.update(Update::Accepted);

        // A rename is a separate confirmation between transient status lines.
        app.transcript
            .add_notice("Thinking blocks: hidden".into(), true);
        app.editor.set_text("/name Notes").unwrap();
        app.key(enter, &tx);
        let Ok(Action::Rename {
            mut session, name, ..
        }) = rx.try_recv()
        else {
            panic!("expected rename");
        };
        session.name = name;
        session.metadata_revision += 1;
        app.update(Update::Renamed(session));
        app.update(Update::Accepted);
        app.transcript
            .add_notice("Thinking blocks: visible".into(), true);
        let rows: Vec<_> = app
            .inline_document(100, 40)
            .iter()
            .map(|row| row.to_string().trim().to_owned())
            .filter(|row| row.starts_with("Thinking blocks:") || row.starts_with("Chat renamed"))
            .collect();
        assert_eq!(
            rows,
            [
                "Thinking blocks: hidden",
                "Chat renamed to Notes",
                "Thinking blocks: visible",
            ]
        );

        app.editor.set_text("/resume ").unwrap();
        app.key(enter, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
        app.update(Update::Picker(Vec::new()));
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
        app.insert("notes");
        app.key(escape, &tx);
        assert!(app.editor.is_empty());
        app.editor.set_text("/settings").unwrap();
        app.key(enter, &tx);
        assert!(app.settings.is_some());
        app.key(escape, &tx);
        assert!(app.settings.is_none() && app.editor.is_empty());
        for expected in ["/settings", "/resume ", "/name Notes", prompt] {
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), expected);
            assert!(app.settings.is_none() && app.editor.queued.is_none());
        }
        for expected in ["/name Notes", "/resume ", "/settings"] {
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), expected);
        }
        assert!(rx.try_recv().is_err());
        app.key(enter, &tx);
        assert!(app.settings.is_some() && app.editor.is_empty());
    }

    #[test]
    fn command_history_keeps_extension_calls_corrections_and_direct_resume() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        app.command("/mcp reconnect notes", &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::McpCommand { .. })));
        app.command("/import", &tx);
        app.command("/import saved.jsonl", &tx);
        assert!(app.import_prompt.is_some());
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        let id = SessionId::new();
        let direct = format!("/resume {id}");
        app.editor.set_text(&direct).unwrap();
        app.command(&direct, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Attach(target)) if target == id));
        for expected in [
            direct.as_str(),
            "/import saved.jsonl",
            "/import",
            "/mcp reconnect notes",
        ] {
            app.editor.history_previous();
            assert_eq!(app.editor.text(), expected);
        }
    }

    #[test]
    fn command_history_preserves_the_line_even_on_early_return() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        app.editor.set_text("  /name  ").unwrap();
        app.key(enter, &tx);
        assert!(app.editor.is_empty());
        app.editor.set_text("/not-a-command").unwrap();
        app.key(enter, &tx);
        assert_eq!(app.editor.text(), "/not-a-command");
        app.editor.clear();
        for expected in ["/not-a-command", "  /name  "] {
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), expected);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn tree_and_fork_restore_message_text_without_running_commands() {
        for mutation in [
            network::TreeMutation::Navigate(NodeId::new()),
            network::TreeMutation::Fork(NodeId::new()),
        ] {
            for message in ["/new", " !example", "/skill:fixture hello"] {
                let mut app = attached();
                let (tx, mut rx) = mpsc::channel(1);
                app.update(Update::TreeApplied {
                    session_id: app.session.as_ref().unwrap().id,
                    mutation,
                    draft: Some(message.into()),
                });
                assert_eq!(app.editor.text(), message);
                assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
                assert!(matches!(
                    rx.try_recv(),
                    Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. })
                        if text == message
                ));
                app.update(Update::Accepted);
                app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
                assert_eq!(app.editor.text(), message);
                assert_eq!(app.editor.queued, Some(QueuedText::Literal));
            }
        }
    }

    #[test]
    fn tree_draft_does_not_reclassify_an_existing_command() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        app.editor.set_text("/new").unwrap();
        app.update(Update::TreeApplied {
            session_id: app.session.as_ref().unwrap().id,
            mutation: network::TreeMutation::Navigate(NodeId::new()),
            draft: Some("previous message".into()),
        });
        assert_eq!(app.editor.text(), "/new");
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::New { .. })));
    }

    #[test]
    fn running_a_command_preserves_an_identical_literal_message_in_history() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        app.editor
            .record_prompt("/hotkeys", Some(QueuedText::Literal));
        app.editor.set_text("/hotkeys").unwrap();
        app.key(enter, &tx);
        assert!(app.editor.is_empty());
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "/hotkeys");
        assert!(app.editor.queued.is_none());
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        app.key(enter, &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. }) if text == "/hotkeys"
        ));
    }

    #[test]
    fn slash_tab_inserts_and_enter_runs_the_selected_command() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(2);
        for ch in "/res".chars() {
            app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        let rows = app.completion_rows(100, role("accent"), role("muted"));
        assert_eq!(rows[0].to_string(), "→ resume      Resume another session");
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "/resume ");
        assert!(!app.input.menu.open());
        assert!(rx.try_recv().is_err());
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Picker));

        app.update(Update::Picker(Vec::new()));
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        for ch in "/res".chars() {
            app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::Picker));
    }

    #[test]
    fn ctrl_z_suspends_without_dropping_the_draft_or_queuing_an_agent_action() {
        let mut app = attached();
        app.editor.set_text("pending draft").unwrap();
        app.input.close_deadline = Some(Instant::now() + Duration::from_secs(1));
        app.attachments.reading = true;
        let (tx, mut rx) = mpsc::channel(1);
        let mut ctrl_z = key(KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(app.event(Event::Key(ctrl_z), &tx), (false, true));
        assert!(std::mem::take(&mut app.input.suspend));
        assert_eq!(app.editor.text(), "pending draft");
        assert!(app.input.close_deadline.is_none());
        assert!(rx.try_recv().is_err());

        ctrl_z.kind = KeyEventKind::Release;
        app.event(Event::Key(ctrl_z), &tx);
        assert!(!app.input.suspend);
    }

    /// Attached terminals have already subscribed before the first key.
    pub(super) fn prime_patch_subscription(app: &mut App) {
        let (tx, mut rx) = mpsc::channel(1);
        app.sync_patches(&tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::ToolPatches {tool_ids,..}) if tool_ids.is_empty())
        );
    }

    #[test]
    fn exit_connect_command_follows_the_saved_chat_in_both_layouts() {
        let prefix = "quip connect -p 2200 -i 'keys/some key' user@workstation";
        for fullscreen in [false, true] {
            let mut app = attached();
            app.fullscreen = fullscreen;
            app.transcript
                .append(&message(&app, Role::User, "Saved chat"));
            let id = app.session.as_ref().unwrap().id;
            assert!(app.exit_connect_command(Some(prefix)).is_none());
            assert_eq!(
                app.exit_document(100, 32).last().unwrap().to_string(),
                format!("quip resume {id}")
            );

            let mut paths = RuntimePaths::new("/state", "/config").unwrap();
            paths.remote = true;
            app.paths = Some(paths);
            assert!(
                app.exit_document(40, 24)
                    .iter()
                    .all(|row| !row.to_string().contains("quip resume"))
            );
            assert_eq!(
                app.exit_connect_command(Some(prefix)),
                Some(format!("{prefix} {id}"))
            );
            let next = attached();
            let next_id = next.session.as_ref().unwrap().id;
            app.update(Update::Attached {
                ephemeral: false,
                session: Box::new(next.session.unwrap()),
                branch: next.branch.unwrap(),
                nodes: Vec::new(),
                run: None,
                summaries: Vec::new(),
                names: Default::default(),
            });
            assert_eq!(
                app.exit_connect_command(Some(prefix)),
                Some(format!("{prefix} {next_id}"))
            );
            assert_eq!(
                app.exit_connect_command(None),
                Some(format!("quip connect HOST {next_id}"))
            );
            app.ephemeral = true;
            assert!(app.exit_connect_command(Some(prefix)).is_none());
            app.ephemeral = false;
            app.session = None;
            assert!(app.exit_connect_command(Some(prefix)).is_none());
        }
    }

    #[test]
    fn double_clear_waits_for_the_exact_pause_receipt_before_exiting() {
        let mut app = attached();
        prime_patch_subscription(&mut app);
        app.update(Update::GoalCard {
            session_id: app.session.as_ref().unwrap().id,
            goal: None,
        });
        app.run = Some(running(&app));
        app.editor.set_text("discard draft").unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        let ctrl_c = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let hint = "Press ctrl+c again to pause and close · /close leaves saved work running";
        app.status = "Current task status".into();
        assert!(!app.key(ctrl_c, &tx));
        assert!(app.editor.is_empty());
        assert!(
            app.inline_document(100, 32)
                .iter()
                .any(|line| line.to_string() == hint)
        );
        assert_eq!(app.status, "Current task status");
        assert!(rx.try_recv().is_err());
        assert!(!app.key(ctrl_c, &tx));
        let mut paused = app.run.clone().unwrap();
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(target)) if target == paused.lease()));
        assert!(app.pending);
        let mut repeat = ctrl_c;
        repeat.kind = KeyEventKind::Repeat;
        assert!(!app.key(repeat, &tx));
        assert!(!app.worker_update(Update::Status("Reconnecting…".into()), &tx));
        paused.pause_requested = true;
        assert!(!app.worker_update(Update::Run(Some(paused)), &tx));
        assert!(app.worker_update(Update::Accepted, &tx));
        assert!(app.exit_warning().is_none());
        assert!(
            app.exit_document(100, 32)
                .iter()
                .all(|line| line.to_string() != hint)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn typing_or_pasting_dismisses_the_close_hint() {
        for event in [
            Event::Key(key(KeyCode::Char('λ'), KeyModifiers::NONE)),
            Event::Paste("λ".into()),
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            let ctrl_c = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert!(!app.key(ctrl_c, &tx));
            assert!(app.input.close_deadline.is_some());
            assert_eq!(app.event(event, &tx), (false, true));
            assert!(app.input.close_deadline.is_none());
            assert_eq!(app.editor.text(), "λ");
            assert!(!app.key(ctrl_c, &tx));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn pending_anonymous_statistics_keep_the_editor_and_interrupt_available() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.ephemeral = true;
        app.anonymous.id = Some(id);
        let run = running(&app);
        app.run = Some(run.clone());
        let (tx, mut rx) = mpsc::channel(2);
        app.editor.set_text("/session").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::SessionStats(owner)) if owner == id));
        app.update(Update::Totals {
            session_id: id,
            usage: None,
            counting: true,
        });
        assert!(!app.pending);
        app.key(key(KeyCode::Char('a'), KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "a");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
    }

    #[test]
    fn session_statistics_render_per_chat_and_keep_cache_reads_inside_input() {
        for ephemeral in [false, true] {
            let mut app = attached();
            app.ephemeral = ephemeral;
            app.paths = Some(RuntimePaths::new("/sessions", "/config").unwrap());
            let session = app.session.as_mut().unwrap();
            session.name = "test\x1b]52;c;secret\x07 chat".into();
            session.cwd = "/project/new\nline".into();
            let id = session.id;
            let mut models = model_state(&app);
            models.preferences.context_tokens = Some(2_097_152);
            models.display.context_tokens = 1_048_576;
            models.context_reason = "measured on 2026-12-09\x1b]52;c;secret\x07".into();
            chat_model_update(&mut app, &models, None);
            let (tx, mut rx) = mpsc::channel(1);
            app.editor.set_text("/session").unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(
                matches!(rx.try_recv(), Ok(Action::SessionStats(session_id)) if session_id == id)
            );
            assert_eq!(app.status, COUNTING_CHAT);
            assert!(!app.pending, "an explicit count must not block Enter");
            // The report must never clear another command's pending state.
            app.pending = true;
            let snapshot = SessionStats {
                total_messages: 401,
                user_messages: 100,
                assistant_messages: 200,
                tool_calls: 101,
                tool_results: 101,
                usage: TokenUsage {
                    input: 1242,
                    cache_read: 42,
                    cache_write: 10,
                    output: 64,
                    generation: None,
                },
                cost_usd: 1.234,
                by_model: Vec::new(),
            };
            app.update(Update::SessionStats {
                session_id: SessionId::new(),
                stats: snapshot.clone(),
            });
            assert!(app.pending);
            app.update(Update::SessionStats {
                session_id: id,
                stats: snapshot,
            });
            assert_ne!(app.status, COUNTING_CHAT);
            assert!(app.pending);
            app.pending = false;
            let rows = app.transcript.rows(100);
            let screen = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            let file = if ephemeral {
                "In-memory"
            } else {
                "/sessions/journal.sqlite3"
            };
            assert!(screen.contains(&format!("File: {file}")));
            assert!(!screen.contains("tok/s"));
            for field in [
                "Name: test chat",
                "Directory: /project/new line",
                "Total: 401",
                "Tools: 101 calls, 101 results",
                "Input: 1,242",
                "Cached: 42 (3.4%)",
                "Uncached: 1,200 (10 written to cache)",
                "Output: 64",
                "Total: 1,306",
                "Total: $1.234",
                "Chat ceiling: 1,048,576 tokens (requested 2,097,152; clamped to the effective ceiling)",
                "Effective ceiling: 1,048,576 tokens (measured on 2026-12-09)",
            ] {
                assert!(screen.contains(field), "missing {field}: {screen}");
            }
            assert!(!screen.contains("secret"));
            for title in [
                "Session Info",
                "Messages",
                "Tokens",
                "Cache Warming",
                "Cost",
                "Context",
            ] {
                assert!(rows.iter().flat_map(|row| &row.spans).any(|span| {
                    span.content == title
                        && span
                            .style
                            .add_modifier
                            .contains(ratatui::style::Modifier::BOLD)
                }));
            }
            assert!(app.transcript.rows(20).iter().all(|row| row.width() <= 20));
        }
    }

    #[test]
    fn statistics_shows_recorded_tokens_and_weighted_speed_by_configuration() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(1);
        app.editor.set_text("/statistics").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::SessionStats(session_id)) if session_id == id));
        assert!(!app.pending);

        let group = |backend: &str, output, decode_us, first| {
            let mut speed = DecodeSpeed::default();
            speed.record(&TokenUsage {
                output,
                generation: Some(Box::new(GenerationSample {
                    first_output_ms: Some(first),
                    decode_us: Some(decode_us),
                    ..Default::default()
                })),
                ..Default::default()
            });
            ModelUsage {
                model: Some("model\nA\x1b]52;c;secret\x07".into()),
                backend: Some(backend.into()),
                hardware: if backend == "llama.cpp" {
                    quip_types::GenerationHardware::rtx_4090(2)
                } else {
                    None
                },
                effort: Some("high".into()),
                context_tokens: Some(262_144),
                requests: 1,
                usage: TokenUsage {
                    input: 75,
                    cache_read: 25,
                    output,
                    ..Default::default()
                },
                speed,
                ..Default::default()
            }
        };
        let stats = SessionStats {
            usage: TokenUsage {
                input: 150,
                cache_read: 50,
                output: 222,
                ..Default::default()
            },
            by_model: vec![
                group("llama.cpp", 101, 1_000_000, 200),
                group("oMLX", 121, 3_000_000, 400),
            ],
            ..Default::default()
        };
        app.update(Update::SessionStats {
            session_id: id,
            stats,
        });
        let report = app
            .transcript
            .rows(120)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for field in [
            "Total: 372",
            "min 40.0 · avg 55.0 · max 100.0 · 2 measured",
            "300 ms avg · 2 measured",
            "model A · llama.cpp · 2× RTX 4090 · high · 262,144 context",
            "75 in · 101 out · 176 total",
            "min 100.0 · avg 100.0 · max 100.0 · 1 measured",
            "model A · oMLX · high · 262,144 context",
            "75 in · 121 out · 196 total",
            "min 40.0 · avg 40.0 · max 40.0 · 1 measured",
        ] {
            assert!(report.contains(field), "missing {field} in {report}");
        }
        assert!(!report.contains("secret"));
        assert!(app.transcript.rows(20).iter().all(|row| row.width() <= 20));
    }

    #[test]
    fn hotkeys_are_local_and_copy_shortcut_preserves_the_composer() {
        // Regular mode lists only the upstream tables, plus Alt+O (D21), its one
        // per-item key; its keys are the ones that work.
        let mut app = attached();
        let (tx, _rx) = mpsc::channel(4);
        app.fullscreen = false;
        app.editor.set_text("/hotkeys").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let table = app
            .transcript
            .rows(140)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(table.contains("Keyboard Shortcuts") && table.contains("Slash commands"));
        assert!(table.contains("/observer <question>"));
        assert!(!table.contains("Fullscreen") && !table.contains("Search transcript"));
        // The upstream wording for Ctrl+X, which copies a fullscreen selection
        // while copy on select is off.
        assert!(table.contains("Copy selection or last assistant message"));
        let alt_o = app.keymap.display(crate::keymap::Action::AppItemsInspect);
        assert!(table.contains(alt_o) && table.contains("Inspect items"));

        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.fullscreen = true;
        app.editor.set_text("/hotkeys").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        for width in [140, 40] {
            let lines = app.transcript.rows(width);
            let table = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(table.contains("Keyboard Shortcuts") && table.contains("Navigation"));
            assert!(table.contains("Ctrl+X") && table.contains("Ctrl+G"));
            if width == 140 {
                assert!(table.contains("Inspect items"));
                assert!(table.contains("Fullscreen") && table.contains("Search transcript"));
                assert!(table.contains("Ctrl+Home") && table.contains("Jump to previous"));
                // A click on the startup listing toggles it, as Ctrl+O does.
                assert!(table.contains("listing, expand or collapse it as Ctrl+O does"));
                // A click opens a link before anything else.
                assert!(table.contains("Open the link under it, or show more of one item"));
                assert!(table.contains("copy it on release, unless copy on select is off"));
            }
            assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
        }
        app.editor.set_text("λ unfinished").unwrap();
        app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), Action::CopyLastAssistant(id) if id == app.session.as_ref().unwrap().id)
        );
        app.key(key(KeyCode::Char('x'), KeyModifiers::CONTROL), &tx);
        assert!(rx.try_recv().is_err());
        app.update(Update::Clipboard {
            message: "Copied last agent message to clipboard".into(),
            copied: true,
        });
        assert!(!app.pending);
        assert_eq!(app.editor.text(), "λ unfinished");
    }

    #[test]
    fn rename_only_emits_metadata_command_and_picker_preserves_draft() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("/rename λ renamed").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        let Action::Rename { session, name, .. } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(name, "λ renamed");
        assert_eq!(session.metadata_revision, 3);
        app.update(Update::Accepted);
        app.editor.set_text("unfinished\nλ draft").unwrap();
        app.send(&tx, Action::Picker);
        assert!(matches!(rx.try_recv().unwrap(), Action::Picker));
        app.update(Update::Picker(Vec::new()));
        app.insert("search");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "unfinished\nλ draft");
    }

    #[test]
    fn rename_dialog_retains_the_field_on_error_and_never_submits_a_turn() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(1);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        app.command("/rename", &tx);
        assert!(app.rename_dialog.as_ref().unwrap().is_empty());
        app.event(Event::Paste("new λ".into()), &tx);
        app.key(enter, &tx);
        let Action::Rename {
            mut session,
            name,
            ephemeral: false,
        } = rx.try_recv().unwrap()
        else {
            panic!("rename must issue a metadata command")
        };
        assert_eq!(name, "new λ");
        app.event(Event::Paste("extra".into()), &tx);
        app.key(enter, &tx);
        let interrupt = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.key(interrupt, &tx));
        assert!(app.key(interrupt, &tx));
        app.input = input::Input::default();
        assert!(rx.try_recv().is_err());
        app.update(Update::Error {
            message: "revision conflict".into(),
            draft: None,
        });
        assert_eq!(app.rename_dialog.as_ref().unwrap().text(), name);
        session.metadata_revision += 1;
        app.update(Update::Session(session.clone()));
        app.key(enter, &tx);
        assert!(
            matches!(rx.try_recv().unwrap(), Action::Rename { session: retried, .. }
            if retried.metadata_revision == session.metadata_revision)
        );
        session.name = name;
        app.update(Update::Renamed(session));
        app.update(Update::Accepted);
        assert!(app.rename_dialog.is_none() && app.editor.is_empty());
        app.command("/rename", &tx);
        app.key(enter, &tx);
        assert!(app.rename_dialog.is_none());
        app.command("/rename", &tx);
        app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx);
        assert!(app.rename_dialog.is_none());
        assert!(app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn path_arguments_follow_upstream_quoting() {
        assert_eq!(path_argument(""), None);
        assert_eq!(path_argument("out.html extra"), Some("out.html".into()));
        assert_eq!(
            path_argument("\"with space.jsonl\" ignored"),
            Some("with space.jsonl".into())
        );
        assert_eq!(path_argument("'single.html'"), Some("single.html".into()));
        assert_eq!(path_argument("\"unclosed.html"), None);
        assert_eq!(path_argument("\"\""), None);
    }

    #[test]
    fn export_command_chooses_upstream_paths_and_formats() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/export", &tx);
        let Action::Export {
            session_id,
            path,
            format,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected an export")
        };
        assert_eq!(session_id, id);
        assert_eq!(path, PathBuf::from(format!("quip-session-{id}.html")));
        assert_eq!(format, SessionExportFormat::Html);
        assert!(app.pending);
        assert_eq!(app.status, "Exporting session...");
        app.update(Update::Transferred(
            "Session exported to: /tmp/x.html".into(),
        ));
        assert!(!app.pending);
        assert!(app.status.is_empty());

        app.command("/export \"my chat.jsonl\"", &tx);
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::Export { path, format: SessionExportFormat::Jsonl, .. }
                if path == Path::new("my chat.jsonl")
        ));
        app.update(Update::TransferFailed(
            "Failed to export session: disk full".into(),
        ));
        assert!(!app.pending);
        assert!(app.status.is_empty());
        let shown = drawn_screen(&mut app, 80, 20);
        assert!(
            shown.contains(" Error: Failed to export session: disk full"),
            "{shown}"
        );
        app.command("/export notes.JSONL", &tx);
        assert!(matches!(
            rx.try_recv().unwrap(),
            Action::Export {
                format: SessionExportFormat::Html,
                ..
            }
        ));
        app.update(Update::Transferred("done".into()));

        // Refusals are error lines, and the command leaves the editor.
        app.ephemeral = true;
        app.editor.set_text("/export").unwrap();
        app.command("/export", &tx);
        assert!(rx.try_recv().is_err());
        assert!(app.editor.is_empty());
        let shown = drawn_screen(&mut app, 80, 20);
        assert!(
            shown.contains(" Error: Failed to export session: ephemeral chats are not saved"),
            "{shown}"
        );
        let mut detached = App::default();
        detached.command("/export", &tx);
        assert!(rx.try_recv().is_err());
        let shown = drawn_screen(&mut detached, 80, 20);
        assert!(
            shown.contains(" Error: Open a chat before exporting it."),
            "{shown}"
        );
    }

    pub(super) fn drawn_screen(app: &mut App, width: u16, height: u16) -> String {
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

    /// The style of the first cell of `text` on the drawn screen.
    fn cell_style(app: &mut App, width: u16, height: u16, text: &str) -> Style {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rows = screen(&terminal);
        let (y, x) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                let byte = row.find(text)?;
                Some((y, row[..byte].chars().count()))
            })
            .unwrap_or_else(|| panic!("{text:?} is not on screen:\n{}", rows.join("\n")));
        terminal.backend().buffer()[(x as u16, y as u16)].style()
    }

    #[test]
    fn color_replies_repaint_the_transcript_with_the_solved_system_theme() {
        use crate::palette::fixtures;
        let mut app = attached();
        let nodes = vec![message(&app, Role::User, "Prompt about opal")];
        let branch = app.branch.clone().unwrap();
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        let mut probe = fixtures::probe(app.theme.reports().clone());
        app.capabilities.true_color = true;
        app.theme.set_truecolor(true);
        app.apply_theme();
        let fallback = cell_style(&mut app, 60, 20, "Prompt about opal");
        assert_eq!(fallback.bg, Some(ratatui::style::Color::Reset));

        // No reply: the fallback stays.
        probe
            .tick(
                Instant::now(),
                || unreachable!(),
                |event| panic!("unexpected input {event:?}"),
            )
            .unwrap();
        assert!(!app.take_palette(&mut probe));
        assert_eq!(cell_style(&mut app, 60, 20, "Prompt about opal"), fallback);

        fixtures::send_reports(&mut probe, &fixtures::dark(), |event| {
            panic!("a color reply leaked as {event:?}")
        });
        assert!(app.take_palette(&mut probe));
        assert_eq!(app.theme.reports(), &fixtures::dark());
        let solved = role("userMessageBg").bg.unwrap();
        assert!(matches!(solved, ratatui::style::Color::Rgb(..)));
        assert_eq!(
            cell_style(&mut app, 60, 20, "Prompt about opal").bg,
            Some(solved)
        );
    }

    /// A registry whose config theme directory holds `fixture`, the upstream light theme with its own
    /// user message background, dim text and editor border.
    fn fixture_themes() -> (tempfile::TempDir, crate::theme::ResolvedTheme) {
        let root = tempfile::tempdir().unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(crate::theme::BUILTINS[1].1).unwrap();
        document["name"] = "fixture".into();
        document["colors"]["userMessageBg"] = "#102030".into();
        document["colors"]["dim"] = "#405060".into();
        document["colors"]["thinkingOff"] = "#708090".into();
        let text = document.to_string();
        std::fs::create_dir_all(root.path().join("themes")).unwrap();
        std::fs::write(root.path().join("themes/fixture.json"), &text).unwrap();
        let theme = crate::theme::file::parse("fixture", text.as_bytes()).unwrap();
        (root, theme)
    }

    fn themed_chat(config: &Path, setting: Option<&str>) -> (App, Terminal<TestBackend>) {
        use crate::theme::registry::{self, Sources};
        let mut app = attached();
        app.fullscreen = true;
        let nodes = vec![message(&app, Role::User, "Prompt about opal")];
        let branch = app.branch.clone().unwrap();
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            names: Default::default(),
            summaries: Default::default(),
        });
        let themes = registry::build(&Sources {
            config,
            agent_dir: None,
            home: None,
            cwd: config,
            settings: &[],
            cli: &[],
            no_themes: false,
        });
        app.theme = ThemeController::new(themes, setting.map(str::to_owned), None, None);
        app.capabilities.true_color = true;
        app.theme.set_truecolor(true);
        app.apply_theme();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        (app, terminal)
    }

    #[test]
    fn a_saved_theme_colors_the_first_frame_and_leaves_the_logo_alone() {
        use crate::theme::tokens;
        use ratatui::style::Color;
        let (root, fixture) = fixture_themes();
        let cells = |terminal: &Terminal<TestBackend>| -> Vec<(String, Option<Color>)> {
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| (cell.symbol().to_owned(), cell.style().fg))
                .collect()
        };
        // The logo's cells under the system theme, before any terminal reply.
        let (_, terminal) = themed_chat(root.path(), None);
        let logo_colors = crate::palette::logo().map(|style| style.fg);
        let system = cells(&terminal);
        let logo: Vec<usize> = (0..system.len())
            .filter(|&index| logo_colors.contains(&system[index].1) && system[index].0 != " ")
            .collect();
        assert!(logo.len() > 10, "{logo:?}");
        for (setting, theme) in [
            ("dark", crate::theme::builtin("dark").unwrap()),
            ("light", crate::theme::builtin("light").unwrap()),
            ("fixture", fixture),
        ] {
            let (mut app, terminal) = themed_chat(root.path(), Some(setting));
            assert_eq!(app.theme.active(), setting);
            let color = |token| theme.color(tokens::find(token).unwrap()).terminal(true);
            let rows = screen(&terminal);
            let at = |text: &str| {
                let (y, row) = rows
                    .iter()
                    .enumerate()
                    .find(|(_, row)| row.contains(text))
                    .unwrap_or_else(|| panic!("{text:?} is not on screen:\n{}", rows.join("\n")));
                let x = row[..row.find(text).unwrap()].chars().count();
                terminal.backend().buffer()[(x as u16, y as u16)].style()
            };
            assert_eq!(
                at("Prompt about opal").bg,
                Some(color("userMessageBg")),
                "{setting}"
            );
            let version = format!("v{}", env!("CARGO_PKG_VERSION"));
            assert_eq!(at(&version).fg, Some(color("dim")), "{setting}");
            let border = rows
                .iter()
                .rposition(|row| row.starts_with("──") && row.contains('╯'))
                .unwrap();
            assert_eq!(
                terminal.backend().buffer()[(0, border as u16)].style().fg,
                crate::palette::logo()[0].fg,
                "{setting}"
            );
            let themed = cells(&terminal);
            for &index in &logo {
                assert_eq!(themed[index], system[index], "{setting}: logo cell {index}");
            }
            // The cached transcript rows follow a later theme change too.
            app.theme = ThemeController::new(Registry::default(), None, None, None);
            app.apply_theme();
            assert_eq!(
                cell_style(&mut app, 100, 30, "Prompt about opal").bg,
                Some(Color::Reset)
            );
        }
    }

    #[test]
    fn a_saved_theme_that_cannot_load_falls_back_with_the_upstream_error() {
        let mut app = attached();
        app.theme = ThemeController::new(
            Registry::default(),
            Some("absent\u{1b}]0;title\u{7}".into()),
            None,
            None,
        );
        app.apply_theme();
        assert_eq!(app.theme.active(), "system");
        let shown = drawn_screen(&mut app, 100, 20);
        assert!(!shown.contains('\u{1b}'));
        assert!(
            shown.contains(" Error: Failed to load theme \"absent\": Theme not found: absent"),
            "{shown}"
        );
        assert!(shown.contains(" Fell back to the system theme."), "{shown}");
        // Without a saved theme there is nothing to report.
        let mut app = attached();
        app.apply_theme();
        assert!(!drawn_screen(&mut app, 100, 20).contains("Error:"));
    }

    #[test]
    fn a_theme_error_raised_over_the_picker_shows_in_the_chat_it_opens() {
        // `quip resume` starts on the picker, which hides the transcript, and opening a chat
        // clears the transcript's notices. Upstream runs its picker first and shows the error after.
        let existing = attached();
        let nodes = vec![message(&existing, Role::User, "Prompt about opal")];
        let mut app = App {
            screen: Screen::Picker,
            ..App::default()
        };
        app.theme = ThemeController::new(Registry::default(), Some("absent".into()), None, None);
        app.apply_theme();
        assert_eq!(app.theme.active(), "system");
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(existing.session.clone().unwrap()),
            branch: existing.branch.clone().unwrap(),
            nodes,
            run: None,
            names: Default::default(),
            summaries: Default::default(),
        });
        let shown = drawn_screen(&mut app, 100, 30);
        let error = shown
            .find(" Error: Failed to load theme \"absent\": Theme not found: absent")
            .unwrap_or_else(|| panic!("{shown}"));
        assert!(shown.contains(" Fell back to the system theme."), "{shown}");
        // As in upstream, the error comes before the chat's history.
        assert!(error < shown.find("Prompt about opal").unwrap(), "{shown}");
        assert!(app.held_errors.is_empty());
    }

    #[test]
    fn diagnostic_rows_draw_with_the_upstream_tokens() {
        use crate::palette::{ActiveStyles, fixtures, with_styles};
        use ratatui::style::Color;
        // Rows Quip once drew in fixed colors use the token of each row's upstream counterpart, with
        // the ANSI fallback and with colors solved from the terminal's reports.
        let mut app = attached();
        let branch = app.branch.clone().unwrap();
        let node = |payload| ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            parent: None,
            session_id: branch.session_id,
            branch_id: branch.id,
            created_at: 1,
            payload,
        };
        let mut first = message(&app, Role::User, "Prompt about opal");
        first.parent = Some(NodeId::new());
        let nodes = vec![
            first,
            node(NodePayload::InterruptedAssistant {
                run_id: RunId::new(),
                content: vec![
                    ContentBlock::text("partial answer"),
                    ContentBlock::ToolCall {
                        call_id: "incomplete".into(),
                        name: "write".into(),
                        arguments: serde_json::json!({"path": "not-executed"}),
                        item: None,
                    },
                ],
                model: None,
                usage: None,
                reason: "stream ended".into(),
                partial_response: serde_json::json!({"raw": "fragment"}),
                failure: None,
            }),
            node(NodePayload::CustomMessage {
                kind: "note".into(),
                content: vec![ContentBlock::text("## Custom heading\n\ncustom body")],
                display: true,
            }),
            node(NodePayload::ImportedOpaque {
                source_format: "other-x".into(),
                original: serde_json::json!({}),
            }),
        ];
        app.update(Update::History {
            branch: branch.clone(),
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        let check = |app: &mut App| {
            let bold = |name| role(name).add_modifier(Modifier::BOLD);
            for (text, token) in [
                ("[Earlier saved history", role("dim")),
                ("Interrupted assistant output", bold("error")),
                ("stream ended", role("error")),
                ("Unexecuted tool fragment: write", bold("warning")),
                ("not-executed", role("warning")),
                ("Incomplete provider details", role("dim")),
                ("[note]", bold("customMessageLabel")),
                ("Custom heading", bold("mdHeading")),
                ("custom body", role("customMessageText")),
                ("Imported entry", bold("dim")),
                ("Unsupported other-x payload", role("dim")),
            ] {
                let cell = cell_style(app, 100, 60, text);
                assert_eq!(cell.fg, Some(token.fg.unwrap_or(Color::Reset)), "{text}");
                assert_eq!(cell.add_modifier, token.add_modifier, "{text}: {cell:?}");
            }
        };
        app.update_theme();
        assert_eq!(role("dim").add_modifier, Modifier::DIM);
        check(&mut app);
        with_styles(ActiveStyles::system(&fixtures::dark(), true), || {
            app.update_theme();
            assert_eq!(role("dim").fg, Some(Color::Rgb(127, 127, 127)));
            check(&mut app);
        });
        // The upstream themes share colors between some tokens; a theme with one color per token tells
        // custom labels from the accent and dim text from muted text.
        with_styles(fixtures::distinct(), || {
            app.update_theme();
            assert_ne!(role("customMessageLabel"), role("accent"));
            check(&mut app);
        });
    }

    #[test]
    fn export_paths_expand_like_upstream() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let home = std::env::home_dir().unwrap();
        for (argument, expected, format) in [
            (
                "~/chats/out.html",
                home.join("chats/out.html"),
                SessionExportFormat::Html,
            ),
            (
                "\"file:///tmp/a%20b.jsonl\"",
                PathBuf::from("/tmp/a b.jsonl"),
                SessionExportFormat::Jsonl,
            ),
            ("~", home.clone(), SessionExportFormat::Html),
        ] {
            app.command(&format!("/export {argument}"), &tx);
            match rx.try_recv().unwrap() {
                Action::Export {
                    path,
                    format: chosen,
                    ..
                } => {
                    assert_eq!(path, expected, "{argument}");
                    assert_eq!(chosen, format, "{argument}");
                }
                _ => panic!("expected an export for {argument}"),
            }
            app.update(Update::Transferred("done".into()));
        }
    }

    #[test]
    fn import_command_requires_a_path_and_confirms_like_upstream() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("/import").unwrap();
        app.command("/import", &tx);
        assert!(rx.try_recv().is_err());
        assert!(app.status.is_empty());
        assert!(app.editor.is_empty());
        let shown = drawn_screen(&mut app, 80, 24);
        assert!(
            shown.contains(" Error: Usage: /import <path.jsonl>"),
            "{shown}"
        );

        // The command asks before replacing the open chat; No, Escape, and Ctrl+C cancel.
        for cancel in [
            vec![
                key(KeyCode::Down, KeyModifiers::NONE),
                key(KeyCode::Enter, KeyModifiers::NONE),
            ],
            vec![key(KeyCode::Esc, KeyModifiers::NONE)],
            vec![key(KeyCode::Char('c'), KeyModifiers::CONTROL)],
        ] {
            app.command("/import 'saved chat.jsonl'", &tx);
            assert!(rx.try_recv().is_err());
            assert!(!app.pending);
            let shown = drawn_screen(&mut app, 80, 24);
            assert!(shown.contains(" Import session"), "{shown}");
            assert!(shown.contains(" Replace current session with saved chat.jsonl?"));
            assert!(shown.contains(" \u{2192} Yes"));
            assert!(shown.contains("   No"));
            assert!(shown.contains("enter select  escape/ctrl+c cancel"));
            for key in cancel {
                assert!(!app.key(key, &tx));
            }
            assert!(app.import_prompt.is_none());
            assert!(rx.try_recv().is_err());
            assert!(!app.pending);
            let shown = drawn_screen(&mut app, 80, 24);
            assert!(shown.contains("Import cancelled"), "{shown}");
            assert!(!shown.contains("Replace current session"));
        }

        app.command("/import ~/saved.jsonl", &tx);
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::Char('k'), KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        match rx.try_recv().unwrap() {
            Action::Import { path, display } => {
                assert_eq!(path, std::env::home_dir().unwrap().join("saved.jsonl"));
                assert_eq!(display, "~/saved.jsonl");
            }
            _ => panic!("expected an import"),
        }
        assert!(app.pending);
        assert_eq!(app.status, "Importing session...");
        app.update(Update::Transferred(
            "Session imported from: ~/saved.jsonl".into(),
        ));
        assert!(!app.pending);
        let shown = drawn_screen(&mut app, 80, 20);
        assert!(shown.contains("Session imported from: ~/saved.jsonl"));
        assert!(!shown.contains("unavailable in this build"));
    }

    #[test]
    fn import_questions_ignore_pastes_and_an_import_holds_typing_until_it_attaches() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/import saved.jsonl", &tx);
        assert!(app.import_prompt.is_some());
        app.event(Event::Paste("PASTED-WHILE-PROMPT".into()), &tx);
        app.event(Event::Paste("/tmp/dropped image.png".into()), &tx);
        assert!(app.import_prompt.is_some());
        assert!(app.attachments.paste.is_none());
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.editor.is_empty(), "{}", app.editor.text());

        app.command("/import saved.jsonl", &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Import { .. })));
        assert!(app.switching);
        app.key(key(KeyCode::Char('z'), KeyModifiers::NONE), &tx);
        app.event(Event::Paste("late".into()), &tx);
        assert!(app.editor.is_empty(), "{}", app.editor.text());

        // A missing directory asks first; the editor is usable again meanwhile.
        app.update(Update::ImportDirectoryMissing {
            recorded: "/gone".into(),
            fallback: "/here".into(),
        });
        assert!(!app.switching);
        app.event(Event::Paste("ignored".into()), &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::CommitImport)));
        assert!(app.switching);
        app.update(Update::TransferFailed(
            "Failed to import session: broken".into(),
        ));
        assert!(!app.switching);
        assert!(!app.pending);
        app.key(key(KeyCode::Char('z'), KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "z");
    }

    #[test]
    fn questions_and_dialogs_take_keys_before_transcript_search() {
        // Env-robustness 4.5: an open question or dialog owns Escape, so
        // search cannot open over it and take Escape away.
        for dialog in ["/import saved.jsonl", "/rename", "/delete"] {
            let mut app = attached();
            app.fullscreen = true;
            let (tx, mut rx) = mpsc::channel(4);
            app.command(dialog, &tx);
            let open = |app: &App| {
                app.import_prompt.is_some()
                    || app.rename_dialog.is_some()
                    || app.delete_dialog.is_some()
            };
            assert!(open(&app), "{dialog}");
            app.key(key(KeyCode::Char('f'), SEARCH), &tx);
            assert!(app.search.is_none(), "{dialog}");
            assert!(open(&app), "{dialog}");
            app.event(Event::Paste("pasted".into()), &tx);
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert!(!open(&app), "{dialog}");
            assert!(rx.try_recv().is_err(), "{dialog}");
            assert!(app.editor.is_empty(), "{dialog}");
            // With the dialog gone, the same key opens search again.
            app.key(key(KeyCode::Char('f'), SEARCH), &tx);
            assert!(app.search.is_some(), "{dialog}");
        }
    }

    #[test]
    fn import_questions_wrap_long_paths_like_text_components() {
        let mut app = attached();
        let (tx, _rx) = mpsc::channel(4);
        let path = "/archive/projects/session-transfer-importer/staging/export-2026-12-09.jsonl";
        app.command(&format!("/import {path}"), &tx);
        let shown = drawn_screen(&mut app, 40, 30);
        let rows: Vec<&str> = shown.lines().map(str::trim_end).collect();
        let start = rows
            .iter()
            .position(|row| *row == " Import session")
            .unwrap();
        assert_eq!(rows[start + 1], " Replace current session with", "{shown}");
        // The path continues on following rows at the padding column, whole.
        let wrapped: String = rows[start + 2..]
            .iter()
            .take_while(|row| !row.is_empty())
            .map(|row| row.strip_prefix(' ').unwrap())
            .collect();
        assert_eq!(wrapped, format!("{path}?"));
        assert!(shown.contains(" escape/ctrl+c cancel"), "{shown}");
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);

        app.update(Update::ImportDirectoryMissing {
            recorded: "/gone/project".into(),
            fallback: "/Users/someone/workspace/a-long-directory-name".into(),
        });
        let shown = drawn_screen(&mut app, 40, 30);
        assert!(shown.contains(" \u{2192} Fork into"), "{shown}");
        assert!(
            shown.contains(" /Users/someone/workspace/a-long-direct"),
            "{shown}"
        );
        assert!(
            shown.contains(" ory-name (new session ID, original"),
            "{shown}"
        );
        assert!(shown.contains(" kept)"), "{shown}");
    }

    #[test]
    fn missing_import_directory_offers_upstream_fork_or_cancel() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let missing = || Update::ImportDirectoryMissing {
            recorded: "/gone/project".into(),
            fallback: "/here".into(),
        };
        app.pending = true;
        app.update(missing());
        assert!(!app.pending);
        let shown = drawn_screen(&mut app, 90, 24);
        assert!(
            shown.contains(" Session cwd does not exist: /gone/project"),
            "{shown}"
        );
        assert!(shown.contains(" \u{2192} Fork into /here (new session ID, original kept)"));
        assert!(shown.contains("   Cancel"));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv().unwrap(), Action::CommitImport));
        assert!(app.pending);
        assert_eq!(app.status, "Importing session...");
        app.update(Update::Transferred(
            "Session imported from: old.jsonl".into(),
        ));

        for cancel in [
            vec![
                key(KeyCode::Char('j'), KeyModifiers::NONE),
                key(KeyCode::Down, KeyModifiers::NONE),
                key(KeyCode::Enter, KeyModifiers::NONE),
            ],
            vec![key(KeyCode::Esc, KeyModifiers::NONE)],
        ] {
            app.update(missing());
            for key in cancel {
                app.key(key, &tx);
            }
            assert!(matches!(rx.try_recv().unwrap(), Action::CancelImport));
            assert!(rx.try_recv().is_err());
            assert!(!app.pending);
            assert!(drawn_screen(&mut app, 90, 24).contains("Import cancelled"));
        }
    }

    #[test]
    fn the_footer_session_report_new_and_branch_follow_where_the_chat_runs() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "--quiet", "-b", "moved-branch"])
            .current_dir(&elsewhere)
            .status()
            .unwrap();
        assert!(git.success());
        let elsewhere = elsewhere.canonicalize().unwrap();
        let mut app = attached();
        let shown = drawn_screen(&mut app, 120, 24);
        assert!(shown.contains("/project with spaces"), "{shown}");
        // "Continue in" another directory: the stored directory stays the
        // chat's identity, and everything that shows where it runs follows
        // the override.
        let mut session = app.session.clone().unwrap();
        session.binding = Some(SessionBinding {
            environment_revision: 1,
            environment_bound_at: 5,
            environment_source: EnvironmentSource::Created,
            cwd_override: Some(elsewhere.to_str().unwrap().into()),
        });
        session.metadata_revision += 1;
        app.update(Update::Session(session.clone()));
        let shown = drawn_screen(&mut app, 120, 24);
        let footer = shown
            .lines()
            .find(|row| row.contains("elsewhere"))
            .unwrap_or_else(|| panic!("{shown}"));
        assert!(footer.contains("(moved-branch)"), "{shown}");
        assert!(!shown.contains("/project with spaces"), "{shown}");

        app.update(Update::SessionStats {
            session_id: session.id,
            stats: SessionStats::default(),
        });
        let shown = drawn_screen(&mut app, 200, 40);
        assert!(
            shown.contains(&format!("Directory: {}", elsewhere.display())),
            "{shown}"
        );

        let (tx, mut rx) = mpsc::channel(1);
        app.command("/new", &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::New { cwd, .. }) if cwd == elsewhere),
            "/new starts where the chat runs"
        );
    }

    #[test]
    fn renders_untrusted_labels_and_small_terminals_without_control_sequences() {
        let mut app = attached();
        app.session.as_mut().unwrap().name = "evil\x1b]52;c;secret\x07 title".into();
        app.status = "oops\x1b[2J cleaned".into();
        for (width, height) in [(4, 3), (40, 12), (100, 35)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let contents = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(!contents.contains('\x1b'));
            assert!(!contents.contains('\x07'));
            assert!(!contents.contains("secret"));
        }
    }

    fn message(app: &App, role: Role, text: &str) -> ConversationNode {
        let branch = app.branch.as_ref().unwrap();
        ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            parent: None,
            session_id: branch.session_id,
            branch_id: branch.id,
            created_at: 1,
            payload: NodePayload::Message(Message::text(role, text)),
        }
    }

    /// A fullscreen chat of `turns` prompts and three-line replies, drawn once.
    pub(super) fn fullscreen_chat(
        turns: usize,
        width: u16,
        height: u16,
    ) -> (App, Terminal<TestBackend>) {
        let mut app = attached();
        app.fullscreen = true;
        let nodes = chat_nodes(&app, turns);
        let branch = app.branch.clone().unwrap();
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        (app, terminal)
    }

    fn chat_nodes(app: &App, turns: usize) -> Vec<ConversationNode> {
        (0..turns)
            .flat_map(|turn| {
                [
                    message(app, Role::User, &format!("Prompt {turn:02} about opal")),
                    message(
                        app,
                        Role::Assistant,
                        &format!("Reply {turn:02} line one\n\nReply {turn:02} line two"),
                    ),
                ]
            })
            .collect()
    }

    pub(super) fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    pub(super) fn redraw(app: &mut App, terminal: &mut Terminal<TestBackend>) {
        terminal.draw(|frame| app.draw(frame)).unwrap();
    }

    fn type_text(app: &mut App, text: &str, actions: &mpsc::Sender<Action>) {
        for ch in text.chars() {
            app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), actions);
        }
    }

    pub(super) fn wheel(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    const SEARCH: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::SHIFT);

    #[test]
    fn transcript_search_opens_only_in_fullscreen_and_leaves_the_draft_alone() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("draft text").unwrap();
        app.editor.home();
        let toggle = key(KeyCode::Char('f'), SEARCH);
        assert!(!app.key(toggle, &tx));
        assert!(app.search.is_none());
        assert_eq!((app.editor.text(), app.editor.cursor()), ("draft text", 0));
        // Regular mode keeps Ctrl+F as cursor right.
        app.key(key(KeyCode::Char('f'), KeyModifiers::CONTROL), &tx);
        assert_eq!(app.editor.cursor(), 1);

        app.fullscreen = true;
        app.key(toggle, &tx);
        assert!(app.search.is_some());
        type_text(&mut app, "opal", &tx);
        app.event(Event::Paste("\r\nx\ty".into()), &tx);
        for _ in 0..2 {
            assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
        }
        assert!(!app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx));
        for code in [KeyCode::Enter, KeyCode::Up, KeyCode::Home] {
            app.key(key(code, KeyModifiers::NONE), &tx);
        }
        assert!(rx.try_recv().is_err());
        assert_eq!((app.editor.text(), app.editor.cursor()), ("draft text", 1));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains("│ opalx    y"));

        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(app.search.is_none());
        app.key(toggle, &tx);
        assert!(app.search.is_some());
        app.key(toggle, &tx);
        assert!(app.search.is_none());
        assert_eq!((app.editor.text(), app.editor.cursor()), ("draft text", 1));
    }

    #[test]
    fn transcript_search_draws_its_panel_over_highlighted_matches() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "opal", &tx);
        redraw(&mut app, &mut terminal);
        let rows = screen(&terminal);
        // The 32-column panel sits one cell from the top and right edges.
        // Selecting a match stops following, so the scrollbar shows.
        assert_eq!(
            &rows[0],
            &format!(" Prompt 10 about opal{}│", " ".repeat(38))
        );
        assert!(rows[1].ends_with("┌──────────────────────────────┐│"));
        assert!(rows[2].ends_with("│ opal                   11/12 ││"));
        assert!(rows[3].ends_with("└──── ↑ Shift+Enter · ↓ Enter ─┘│"));
        assert_eq!(rows[1].chars().position(|ch| ch == '┌'), Some(27));
        // The visible top match is selected; later ones are underlined.
        let buffer = terminal.backend().buffer();
        let current = Modifier::BOLD | Modifier::REVERSED;
        assert!((17..21).all(|x| buffer[(x, 0)].modifier.contains(current)));
        assert!(rows[8].starts_with(" Prompt 11 about opal "));
        assert!((17..21).all(|x| {
            let modifier = buffer[(x, 8)].modifier;
            modifier.contains(Modifier::UNDERLINED) && !modifier.contains(Modifier::REVERSED)
        }));
        assert!(buffer[(16, 8)].modifier.is_empty());
        // Navigating to the next match keeps it on screen.
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].ends_with("12/12 ││"));
        assert_eq!(app.scroll.top(), 90);
        let buffer = terminal.backend().buffer();
        assert!((17..21).all(|x| buffer[(x, 8)].modifier.contains(current)));
    }

    #[test]
    fn transcript_search_highlights_leave_the_scrollbar_alone() {
        let (mut app, mut terminal) = fullscreen_chat(3, 60, 20);
        app.transcript
            .append(&message(&app, Role::User, &"opal".repeat(40)));
        app.transcript
            .append(&message(&app, Role::Assistant, "Reply\n\nReply"));
        redraw(&mut app, &mut terminal);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "opal", &tx);
        // The wheel still scrolls the transcript while search is open.
        app.event(wheel(MouseEventKind::ScrollUp, 5, 8), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.end() - app.scroll.top(), 3);
        let rows = screen(&terminal);
        let buffer = terminal.backend().buffer();
        let row = rows
            .iter()
            .position(|row| row.starts_with(" alopal"))
            .unwrap() as u16;
        assert!((57..59).all(|x| buffer[(x, row)].modifier.contains(Modifier::UNDERLINED)));
        for y in 4..14 {
            let cell = &buffer[(59, y)];
            assert!(["█", "│"].contains(&cell.symbol()), "{rows:#?}");
            assert!(
                !cell
                    .modifier
                    .intersects(Modifier::UNDERLINED | Modifier::REVERSED)
            );
        }
    }

    #[test]
    fn transcript_search_labels_navigate_on_click() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "opal", &tx);
        redraw(&mut app, &mut terminal);
        let rows = screen(&terminal);
        let previous = rows[3].chars().position(|ch| ch == '↑').unwrap() as u16;
        let next = rows[3].chars().position(|ch| ch == '↓').unwrap() as u16;
        let left = MouseEventKind::Down(crossterm::event::MouseButton::Left);
        assert_eq!(
            app.event(wheel(MouseEventKind::Moved, previous, 3), &tx),
            (false, true)
        );
        assert!(app.hand_pointer());
        assert_eq!(app.event(wheel(left, previous, 3), &tx), (false, true));
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 10/12 │"));
        assert!(
            terminal.backend().buffer()[(previous, 3)]
                .modifier
                .contains(Modifier::UNDERLINED)
        );
        // Navigation applies once per frame.
        app.event(wheel(left, next, 3), &tx);
        app.event(wheel(left, next, 3), &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 11/12 │"));
        app.event(wheel(left, next, 3), &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 12/12 │"));
        // Leaving a label clears its hover; other clicks fall through to the
        // transcript selection.
        assert_eq!(
            app.event(wheel(MouseEventKind::Moved, 2, 10), &tx),
            (false, true)
        );
        assert!(!app.hand_pointer());
        assert_eq!(app.event(wheel(left, 2, 10), &tx), (false, true));
        assert!(app.search.is_some());
    }

    #[test]
    fn suspending_closes_transcript_search() {
        let (mut app, _terminal) = fullscreen_chat(1, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        assert!(app.search.is_some());
        app.event(
            Event::Key(key(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            &tx,
        );
        assert!(app.input.suspend);
        assert!(app.search.is_none());
    }

    #[test]
    fn fullscreen_pages_and_ends_scroll_the_transcript_but_not_the_draft() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        // 104 rows in a 14-row viewport: the last page starts at row 90.
        assert_eq!((app.scroll.top(), app.scroll.end()), (90, 90));
        app.editor.set_text("hello world").unwrap();
        // Pages overlap by four rows.
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        assert_eq!(app.scroll.top(), 80);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 80);
        app.key(key(KeyCode::Home, KeyModifiers::NONE), &tx);
        assert_eq!((app.editor.cursor(), app.scroll.top()), (0, 80));
        app.key(key(KeyCode::End, KeyModifiers::NONE), &tx);
        assert_eq!((app.editor.cursor(), app.scroll.top()), (11, 80));
        app.key(key(KeyCode::PageDown, KeyModifiers::NONE), &tx);
        assert_eq!((app.scroll.top(), app.scroll.following()), (90, true));
        app.key(key(KeyCode::Home, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!((app.scroll.top(), app.scroll.following()), (0, false));
        // The top stays the top through later frames.
        redraw(&mut app, &mut terminal);
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 0);
        app.key(key(KeyCode::End, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!((app.scroll.top(), app.scroll.following()), (90, true));
        assert_eq!(
            (app.editor.text(), app.editor.cursor()),
            ("hello world", 11)
        );
        // Search keeps the same viewport keys.
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        assert_eq!(app.scroll.top(), 80);
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        // Ctrl+PageUp pages the draft. In regular mode plain PageUp does too.
        app.editor.set_text("1\n2\n3\n4\n5\n6\n7").unwrap();
        redraw(&mut app, &mut terminal);
        let top = app.scroll.top();
        app.key(key(KeyCode::PageUp, KeyModifiers::CONTROL), &tx);
        assert_eq!(app.scroll.top(), top);
        assert!(app.editor.cursor() < app.editor.text().len());
        app.fullscreen = false;
        let cursor = app.editor.cursor();
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        assert_eq!(app.scroll.top(), top);
        assert!(app.editor.cursor() < cursor);
        let cursor = app.editor.cursor();
        app.key(key(KeyCode::Down, KeyModifiers::CONTROL), &tx);
        assert_eq!((app.scroll.top(), app.editor.cursor()), (top, cursor));
    }

    #[test]
    fn slash_help_below_the_logo_uses_the_full_terminal_width() {
        let (mut app, mut terminal) = fullscreen_chat(2, 80, 24);
        let (tx, _rx) = mpsc::channel(4);
        // A long command widens the first column for every item in the list.
        let template = quip_types::PromptTemplateInfo {
            name: "summarize-the-current-chat".into(),
            description: String::new(),
            argument_hint: None,
            path: "fixture.md".into(),
            scope: None,
        };
        app.input.menu.set_templates(&[template]);
        app.key(key(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        let rows = screen(&terminal);
        assert!(
            rows.iter()
                .any(|row| row.contains("Select provider/model, install ID or remove ID")),
            "{rows:#?}"
        );
    }

    #[test]
    fn the_open_completion_menu_keeps_fullscreen_page_keys() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
        assert!(app.input.menu.open());
        redraw(&mut app, &mut terminal);
        let selected = |app: &App| {
            app.completion_rows(60, role("accent"), role("muted"))
                .iter()
                .map(ToString::to_string)
                .find(|row| row.starts_with('→'))
                .unwrap()
        };
        let first = selected(&app);
        let top = app.scroll.top();
        // Like the upstream `Editor.capturesViewportInput`, the menu pages instead
        // of the transcript.
        app.key(key(KeyCode::PageDown, KeyModifiers::NONE), &tx);
        assert_ne!(selected(&app), first);
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        assert_eq!(selected(&app), first);
        redraw(&mut app, &mut terminal);
        assert_eq!((app.scroll.top(), app.scroll.following()), (top, true));
        // With the menu closed, PageUp scrolls the transcript again.
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(!app.input.menu.open());
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        assert!(app.scroll.top() < top);
    }

    #[test]
    fn scrolled_fullscreen_offers_a_jump_to_latest_button() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        assert!(app.view.jump_button.is_none());
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        // Centered on the last transcript row, left of the scrollbar.
        let label = " ↓ Jump to latest message · Ctrl+End ";
        let rows = screen(&terminal);
        let row: Vec<char> = rows[13].chars().collect();
        assert_eq!(row[11..48].iter().collect::<String>(), label);
        assert_eq!(&rows[13][..11], " Reply 10 l");
        assert_eq!(row[59], '│');
        assert_eq!(app.view.jump_button, Some((13, 11..48)));
        let left = MouseEventKind::Down(crossterm::event::MouseButton::Left);
        // Beside the button, a press starts a selection instead.
        assert_eq!(app.event(wheel(left, 10, 13), &tx), (false, true));
        assert_eq!(app.scroll.top(), 80);
        assert_eq!(app.event(wheel(left, 11, 13), &tx), (false, true));
        assert!(app.scroll.following());
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 90);
        assert!(app.view.jump_button.is_none());
        assert!(!screen(&terminal)[13].contains("Jump to latest"));
        // A narrow terminal clips the label before the scrollbar.
        let mut narrow = Terminal::new(TestBackend::new(30, 20)).unwrap();
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut narrow);
        let (row, columns) = app.view.jump_button.clone().unwrap();
        assert_eq!(columns, 0..29);
        assert!(screen(&narrow)[usize::from(row)].starts_with(" ↓ Jump to latest message · C"));
    }

    #[test]
    fn fullscreen_prompt_jumps_move_the_nearest_prompt_to_the_top() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        // Each turn marks the user message's padding row and the reply.
        assert_eq!(&app.view.prompts[18..], &[81, 84, 89, 92, 97, 100]);
        let control = KeyModifiers::CONTROL;
        let mut jump = |code, modifiers, top| {
            app.key(key(code, modifiers), &tx);
            redraw(&mut app, &mut terminal);
            assert_eq!(app.scroll.top(), top);
            (app.scroll.following(), screen(&terminal)[1].clone())
        };
        let (_, second) = jump(KeyCode::Up, control, 89);
        assert!(second.starts_with(" Prompt 10 about opal "));
        jump(KeyCode::Up, control | KeyModifiers::SHIFT, 84);
        jump(KeyCode::Up, control, 81);
        jump(KeyCode::Down, control | KeyModifiers::SHIFT, 84);
        assert!(!jump(KeyCode::Down, control, 89).0);
        // A prompt below the last page lands on the last page and follows.
        assert!(jump(KeyCode::Down, control, 90).0);
        jump(KeyCode::Down, control, 90);
        jump(KeyCode::Home, control, 0);
        jump(KeyCode::Up, control, 0);
        jump(KeyCode::Down, control, 9);
    }

    #[test]
    fn a_turn_waiting_for_settings_names_what_cannot_be_read() {
        let (mut app, mut terminal) = fullscreen_chat(2, 100, 20);
        let run = running(&app);
        app.run = Some(run.clone());
        app.preview = Some(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "held".into(),
            revision: 1,
            phase: TurnPhase::WaitingForSettings,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: Some("invalid TOML at line 3".into()),
            summarized_bytes: None,
            prefill: None,
            wait: None,
        });
        redraw(&mut app, &mut terminal);
        assert!(
            screen(&terminal).iter().any(|row| row.contains(
                "Waiting for settings.toml (invalid TOML at line 3). quip doctor shows the problem."
            )),
            "{:#?}",
            screen(&terminal)
        );
        // A file read in part: the turn works, and says what waits.
        let preview = app.preview.as_mut().unwrap();
        preview.phase = TurnPhase::Generating;
        preview.settings_keys = Some("agents.permission is unknown".into());
        redraw(&mut app, &mut terminal);
        assert!(
            screen(&terminal).iter().any(|row| row.contains(
                "Working. settings.toml (agents.permission is unknown): wider permissions wait until it is fixed."
            )),
            "{:#?}",
            screen(&terminal)
        );
    }

    #[test]
    fn prompt_jumps_stop_at_a_streaming_reply_without_tool_calls() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        let marks = app.view.prompts.len();
        let run = running(&app);
        app.run = Some(run.clone());
        let mut preview = TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "live".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: (1..=20)
                .map(|line| format!("Streaming line {line:02}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        };
        app.preview = Some(preview.clone());
        redraw(&mut app, &mut terminal);
        assert_eq!(app.view.prompts.len(), marks + 1);
        let streaming = *app.view.prompts.last().unwrap();
        app.key(key(KeyCode::Up, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), streaming);
        assert!(screen(&terminal)[1].starts_with(" Streaming line 01 "));
        // A streaming tool call removes the mark.
        preview.tools.push(PreviewToolCall {
            index: 0,
            call_id: "call-1".into(),
            name: "read".into(),
            arguments: "{\"path\":\"a.txt\"}".into(),
            arguments_offset: 0,
        });
        app.preview = Some(preview);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.view.prompts.len(), marks);
    }

    #[test]
    fn scrolled_transcript_stays_put_while_rows_arrive() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        let before = screen(&terminal);
        assert_eq!(app.scroll.top(), 80);
        app.transcript
            .append(&message(&app, Role::User, "A later prompt"));
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 80);
        assert_eq!(&screen(&terminal)[..14], &before[..14]);
        assert!(!app.scroll.following());
        // Rows that arrive between a page key and its frame do not shorten
        // the page.
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        app.transcript
            .append(&message(&app, Role::Assistant, "Another reply"));
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 70);
        // With search open the selection is retained without moving the view.
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "opal", &tx);
        redraw(&mut app, &mut terminal);
        let top = app.scroll.top();
        app.transcript
            .append(&message(&app, Role::User, "Another opal"));
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), top);
        // Following output keeps following.
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::End, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        let end = app.scroll.end();
        app.transcript
            .append(&message(&app, Role::Assistant, "Newest reply"));
        redraw(&mut app, &mut terminal);
        assert!(app.scroll.following());
        assert!(app.scroll.end() > end);
        assert_eq!(app.scroll.top(), app.scroll.end());
        assert!(app.view.jump_button.is_none());
    }

    #[test]
    fn live_history_updates_leave_a_scrolled_view_alone() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        app.key(key(KeyCode::PageUp, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 80);
        // The daemon resends the live branch after each committed node.
        let branch = app.branch.clone().unwrap();
        let mut nodes = chat_nodes(&app, 12);
        nodes.push(message(&app, Role::Assistant, "Committed reply"));
        app.update(Update::History {
            branch: branch.clone(),
            nodes: nodes.clone(),
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        redraw(&mut app, &mut terminal);
        assert_eq!((app.scroll.top(), app.scroll.following()), (80, false));
        // An older page starts at its end, and so does the return to the tail.
        app.update(Update::History {
            branch: branch.clone(),
            nodes: nodes[..4].to_vec(),
            older: true,
            summaries: Vec::new(),
            names: Default::default(),
        });
        assert!(app.scroll.following());
        app.scroll.scroll_by(-1);
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
        assert!(app.scroll.following());
    }

    #[test]
    fn searching_while_following_holds_the_view_like_upstream() {
        let (mut app, mut terminal) = fullscreen_chat(12, 60, 20);
        let (tx, _rx) = mpsc::channel(4);
        let previous = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        // Wrapping to a match that reveals onto the last page stops
        // following, as the upstream `scrollTo(row, { disableFollow: true })` does.
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "opal", &tx);
        app.key(key(KeyCode::Home, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 1/12 │"));
        app.key(key(KeyCode::Char('g'), previous), &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 12/12 │"));
        assert_eq!((app.scroll.top(), app.scroll.following()), (90, false));
        assert!(app.view.jump_button.is_some());
        // Closing search leaves the view alone; Ctrl+End follows again.
        app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        assert!(!app.scroll.following());
        app.key(key(KeyCode::End, KeyModifiers::CONTROL), &tx);
        redraw(&mut app, &mut terminal);
        assert!(app.scroll.following());
        assert!(app.view.jump_button.is_none());
        // A match already on the last page is selected without scrolling,
        // yet the view stops following and offers the jump button.
        app.key(key(KeyCode::Char('f'), SEARCH), &tx);
        type_text(&mut app, "Prompt 11", &tx);
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal)[2].contains(" 1/1 │"));
        assert_eq!((app.scroll.top(), app.scroll.following()), (90, false));
        assert!(app.view.jump_button.is_some());
        // The scrollbar thumb moves as rows arrive; the text stays put.
        let text = |terminal: &Terminal<TestBackend>| {
            screen(terminal)[4..14]
                .iter()
                .map(|row| row.chars().take(59).collect::<String>())
                .collect::<Vec<_>>()
        };
        let before = text(&terminal);
        app.transcript
            .append(&message(&app, Role::Assistant, "Streaming more output"));
        redraw(&mut app, &mut terminal);
        assert_eq!(app.scroll.top(), 90);
        assert!(app.scroll.end() > 90);
        assert_eq!(text(&terminal), before);
        // Scrolling down to the new end follows output again.
        app.key(key(KeyCode::PageDown, KeyModifiers::NONE), &tx);
        redraw(&mut app, &mut terminal);
        assert!(app.scroll.following());
        assert!(app.view.jump_button.is_none());
    }

    #[test]
    fn a_provider_notice_enters_the_transcript_once_per_run_attempt() {
        let mut app = attached();
        let run = running(&app);
        app.run = Some(run.clone());
        for revision in [1, 2] {
            app.update(Update::Preview(TurnPreview {
                steerable: true,
                settled_tools: None,
                cache_apart: None,
                lease: run.lease(),
                stream_id: "stream".into(),
                revision,
                phase: TurnPhase::Generating,
                text: String::new(),
                thinking: String::new(),
                tools: Vec::new(),
                usage: TokenUsage::default(),
                truncated: false,
                notices: vec!["Quip is using your Codex login through the Codex pipe.".into()],
                text_offset: 0,
                thinking_offset: 0,
                settings_keys: None,
                summarized_bytes: None,
                prefill: None,
                wait: None,
            }));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        redraw(&mut app, &mut terminal);
        let text = screen(&terminal).join("\n");
        assert_eq!(text.matches("Quip is using").count(), 1, "{text}");
    }

    /// A run that ended before its preview arrived still shows the
    /// preview's provider notice, which the daemon now counts as shown,
    /// but not the stale stream; another run's preview shows neither.
    #[test]
    fn a_provider_notice_shows_even_when_its_run_ended_first() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Completed;
        app.run = Some(run.clone());
        let preview = |lease| TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease,
            stream_id: "stream".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: "stale".into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: vec!["Quip is using your Codex login through the Codex pipe.".into()],
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        };
        app.update(Update::Preview(preview(RunLease {
            run_id: RunId::new(),
            epoch: 1,
        })));
        app.update(Update::Preview(preview(run.lease())));
        assert!(app.preview.is_none());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        redraw(&mut app, &mut terminal);
        let text = screen(&terminal).join("\n");
        assert_eq!(text.matches("Quip is using").count(), 1, "{text}");
        assert!(!text.contains("stale"), "{text}");
    }

    /// The notices of a run that ended between two polls, which the
    /// network loop fetches from the run's last preview, go in the
    /// transcript once, though the run is gone.
    #[test]
    fn an_ended_runs_notices_show_once_without_the_run() {
        let mut app = attached();
        let run = running(&app);
        app.update(Update::Run(Some(run.clone())));
        app.update(Update::Run(None));
        let notice = "Claude gateway 127.0.0.1 refuses Quip's direct requests; using the claude CLI session instead.";
        for _ in 0..2 {
            app.update(Update::EndedRunNotices {
                lease: run.lease(),
                notices: vec![notice.into()],
            });
        }
        assert!(app.preview.is_none());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        redraw(&mut app, &mut terminal);
        let text = screen(&terminal).join("\n");
        assert_eq!(
            text.matches("refuses Quip's direct requests").count(),
            1,
            "{text}"
        );
    }

    #[test]
    fn completed_run_rejects_stale_transient_preview() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Completed;
        app.run = Some(run.clone());
        app.update(Update::Preview(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "old".into(),
            revision: 2,
            phase: TurnPhase::Generating,
            text: "stale".into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        }));
        assert!(app.preview.is_none());
    }

    #[test]
    fn a_click_on_a_settled_box_toggles_it_in_fullscreen() {
        let (mut app, mut terminal) = fullscreen_chat(1, 60, 30);
        // Full boxes, which a successful read is only with `reads` off.
        app.apply_appearance(quip_types::Appearance::full());
        let (tx, _rx) = mpsc::channel(4);
        let mut request = message(&app, Role::Assistant, "");
        let NodePayload::Message(call) = &mut request.payload else {
            unreachable!()
        };
        call.content = vec![ContentBlock::ToolCall {
            call_id: "call_read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.txt"}),
            item: None,
        }];
        let mut result = message(
            &app,
            Role::Tool,
            &(1..=12).map(|n| format!("line {n}\n")).collect::<String>(),
        );
        let NodePayload::Message(output) = &mut result.payload else {
            unreachable!()
        };
        output.tool_call_id = Some("call_read".into());
        app.transcript.append(&request);
        app.transcript.append(&result);
        redraw(&mut app, &mut terminal);
        let title = screen(&terminal)
            .iter()
            .position(|row| row.starts_with(" read a.txt"))
            .unwrap() as u16;
        let left = crossterm::event::MouseButton::Left;
        // A click goes through the mouse selection, which redraws on every
        // press and release, so what a click toggled is read from the rows.
        let click = |app: &mut App, column, row, drag: bool| {
            app.event(wheel(MouseEventKind::Down(left), column, row), &tx);
            if drag {
                app.event(wheel(MouseEventKind::Drag(left), column + 1, row), &tx);
            }
            app.event(wheel(MouseEventKind::Up(left), column, row), &tx);
        };
        let expanded = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            redraw(app, terminal);
            screen(terminal).iter().any(|row| row.contains("line 12"))
        };
        assert!(!expanded(&mut app, &mut terminal));
        // A release elsewhere, a padding column and a drag are not clicks. The
        // drag comes last because it forgets the press count, so the click
        // after it is a single click, not the upstream double-click word selection.
        app.event(wheel(MouseEventKind::Down(left), 5, title), &tx);
        app.event(wheel(MouseEventKind::Up(left), 6, title), &tx);
        assert!(!expanded(&mut app, &mut terminal));
        click(&mut app, 0, title, false);
        assert!(!expanded(&mut app, &mut terminal));
        click(&mut app, 5, title, true);
        assert!(!expanded(&mut app, &mut terminal));
        click(&mut app, 5, title, false);
        assert!(expanded(&mut app, &mut terminal));
        // A click's one-cell selection is dropped, so nothing is copied.
        assert_eq!(app.selection.bounds(), None);
        // Ctrl+O resets it.
        app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
        app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
        assert!(!expanded(&mut app, &mut terminal));
        // Regular mode has no mouse capture, so no click.
        app.fullscreen = false;
        click(&mut app, 5, title, false);
        assert!(
            !app.transcript
                .rows(60)
                .iter()
                .any(|row| row.to_string().contains("line 12"))
        );
    }

    #[test]
    fn a_preview_draws_nothing_its_committed_message_already_shows() {
        let (mut app, mut terminal) = fullscreen_chat(1, 60, 20);
        // Visible thinking and full boxes, which count each copy.
        app.apply_appearance(quip_types::Appearance::full());
        let run = running(&app);
        app.run = Some(run.clone());
        let mut node = message(&app, Role::Assistant, "");
        let NodePayload::Message(request) = &mut node.payload else {
            unreachable!()
        };
        request.content = vec![
            ContentBlock::Thinking {
                text: "Plan the build.".into(),
                seal: None,
            },
            ContentBlock::ToolCall {
                call_id: "call_build".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "make build"}),
                item: None,
            },
        ];
        app.transcript.append(&node);
        let call = |call_id: &str, command: &str| PreviewToolCall {
            index: 0,
            call_id: call_id.into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": command }).to_string(),
            arguments_offset: 0,
        };
        let mut preview = TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "live".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: "Streaming reply".into(),
            thinking: "Plan the build.".into(),
            tools: vec![call("backend-1", "make build")],
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        };
        let count = |app: &mut App, terminal: &mut Terminal<TestBackend>, text: &str| {
            redraw(app, terminal);
            screen(terminal)
                .iter()
                .filter(|row| row.contains(text))
                .count()
        };
        // While the model streams, the preview is the only copy of its text
        // and its calls.
        app.preview = Some(preview.clone());
        assert_eq!(count(&mut app, &mut terminal, "Streaming reply"), 1);
        assert_eq!(count(&mut app, &mut terminal, "$ make build"), 2);
        // If dispatch waits for settings, the preview still names backend-1
        // while the journal names call_build. Show the pending box once.
        preview.phase = TurnPhase::WaitingForSettings;
        app.preview = Some(preview.clone());
        assert_eq!(count(&mut app, &mut terminal, "$ make build"), 1);
        // Once the generation ends, the committed message holds them: while
        // the call runs, and after it settles while the executor waits for
        // the model, counts tokens or compacts before the next generation
        // clears the preview.
        for phase in [
            TurnPhase::ExecutingTool,
            TurnPhase::WaitingForModel,
            TurnPhase::CountingTokens,
            TurnPhase::Compacting,
            TurnPhase::Completed,
            TurnPhase::Paused,
            TurnPhase::Blocked,
        ] {
            preview.phase = phase;
            preview.tools = vec![
                call("call_build", "make build"),
                call("call_next", "make next"),
            ];
            app.preview = Some(preview.clone());
            assert_eq!(count(&mut app, &mut terminal, "Streaming reply"), 0);
            assert_eq!(count(&mut app, &mut terminal, "Thinking"), 0);
            assert_eq!(count(&mut app, &mut terminal, "$ make build"), 1);
            assert_eq!(count(&mut app, &mut terminal, "$ make next"), 0);
            // Only an executing call missing from the window needs a
            // fallback. Other phases can still carry its old arguments.
            preview.tools = vec![call("call_paged", "make paged")];
            app.preview = Some(preview.clone());
            assert_eq!(
                count(&mut app, &mut terminal, "$ make paged"),
                usize::from(phase == TurnPhase::ExecutingTool),
                "{phase:?}"
            );
        }
        // After the call settles, the executor loops back with the committed
        // message's text, thinking and settled call still in the preview
        // until the next generation clears it. None of it is drawn again.
        let mut result = message(&app, Role::Tool, "built");
        let NodePayload::Message(output) = &mut result.payload else {
            unreachable!()
        };
        output.tool_call_id = Some("call_build".into());
        app.transcript.append(&result);
        for phase in [
            TurnPhase::WaitingForModel,
            TurnPhase::CountingTokens,
            TurnPhase::Compacting,
        ] {
            preview.phase = phase;
            preview.tools = vec![call("call_build", "make build")];
            app.preview = Some(preview.clone());
            assert_eq!(count(&mut app, &mut terminal, "Streaming reply"), 0);
            assert_eq!(count(&mut app, &mut terminal, "Thinking"), 0);
            assert_eq!(count(&mut app, &mut terminal, "$ make build"), 1);
            assert_eq!(count(&mut app, &mut terminal, "built"), 1);
        }
        // The next generation starts from an empty preview and streams anew.
        preview.phase = TurnPhase::Generating;
        preview.text = "Next reply".into();
        preview.thinking.clear();
        preview.tools.clear();
        app.preview = Some(preview);
        assert_eq!(count(&mut app, &mut terminal, "Next reply"), 1);
        assert_eq!(count(&mut app, &mut terminal, "$ make build"), 1);
    }

    #[test]
    fn keybindings_load_and_a_broken_file_keeps_the_current_keymap() {
        let raw = |app: &App, action: crate::keymap::Action| -> Vec<String> {
            app.keymap
                .keys(action)
                .iter()
                .map(|key| key.raw().to_owned())
                .collect()
        };
        let config = tempfile::tempdir().unwrap();
        let file = config.path().join("keybindings.json");
        std::fs::write(&file, r#"{"app.exit": "ctrl+q", "app.clear": 5}"#).unwrap();
        let mut app = App::default();
        let platform = Platform::default();
        app.apply_keybindings(presentation::keybindings(config.path(), None, platform));
        assert_eq!(raw(&app, crate::keymap::Action::AppExit), ["ctrl+q"]);
        assert_eq!(raw(&app, crate::keymap::Action::AppClear), ["ctrl+c"]);
        assert_eq!(app.keybinding_file.as_deref(), Some(file.as_path()));
        assert_eq!(
            app.keybinding_issues,
            [r#""app.clear": expected a key or a list of keys; using the default"#]
        );

        std::fs::write(&file, r#"{"app.exit": "ctrl+w",}"#).unwrap();
        app.apply_keybindings(presentation::keybindings(config.path(), None, platform));
        assert_eq!(raw(&app, crate::keymap::Action::AppExit), ["ctrl+q"]);
        assert_eq!(
            app.keybinding_issues,
            ["trailing comma at line 1 column 23"]
        );

        std::fs::remove_file(&file).unwrap();
        app.apply_keybindings(presentation::keybindings(config.path(), None, platform));
        assert_eq!(raw(&app, crate::keymap::Action::AppExit), ["ctrl+d"]);
        assert_eq!(app.keybinding_file, None);
        assert!(app.keybinding_issues.is_empty());
    }
}
