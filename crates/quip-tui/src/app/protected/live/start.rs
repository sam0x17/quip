//! A protected launch may offer review. Only a new local key after the
//! offer has been drawn can connect it. Native commands need a new
//! approval each turn, even if a previous turn left values in memory.
use super::*;
use quip_types::{Branch, Revision};

const COMMAND_OFFER: &str =
    "F10 enable secret review. Approve each turn. Disconnect forgets secrets.";
#[cfg(test)]
const OFFER: &str = "F10 enable secret review for the next prompt only. Each use needs approval.";

// The working directory or environment can change while the branch
// stays put. Carry the displayed revisions all the way to BindSession.
#[derive(PartialEq, Eq)]
pub(super) struct Offer {
    pub(super) branch: Branch,
    metadata_revision: Revision,
    environment_revision: Revision,
}

pub(in crate::app::protected) struct Start {
    offer: Offer,
    destination: Destination,
    keys: Hints,
    #[cfg(test)]
    sender: Option<TurnSender>,
}

impl App {
    fn opt_in_key_free(&self) -> bool {
        self.keymap
            .first_match(KeyAction::ALL, &KeyCode::F(10).into())
            .is_none()
    }

    // Advertise one usable submit binding. As in command_key, plain F7
    // closes the connection and no form of A may open its own approval.
    // Plain s and / start partial markers, so the reader cannot be idle.
    pub(super) fn review_submit_key(&self) -> Result<&crate::keymap::KeyId, &'static str> {
        use crate::keymap::key::{BaseKey, Mods};

        if !self.opt_in_key_free() {
            return Err("Unbind F10 in keybindings to enable secret review.");
        }
        let platform = self.keymap.platform();
        self.keymap
            .keys(KeyAction::TuiInputSubmit)
            .iter()
            .find(|key| {
                key.presses(&platform).next().is_some_and(|press| {
                    !matches!(
                        press,
                        (Mods::NONE, BaseKey::F(7) | BaseKey::Char('s' | '/'))
                            | (_, BaseKey::Char('a'))
                    )
                })
            })
            .ok_or("Bind tui.input.submit to a usable key such as Enter for secret review.")
    }

    pub(super) fn review_offer(&self) -> Option<Offer> {
        let session = self.session.as_ref()?;
        Some(Offer {
            branch: self.branch.clone()?,
            metadata_revision: session.metadata_revision,
            environment_revision: session.environment_revision(),
        })
    }

    pub(super) fn can_start_review(&self, destination: &Destination) -> bool {
        self.run.as_ref().is_none_or(|run| run.state.is_terminal())
            && self.review_available(destination)
    }

    pub(super) fn review_available(&self, destination: &Destination) -> bool {
        let Some((_, branch)) = destination.root else {
            return false;
        };
        self.protected.reader
            && self.protected.focused
            && self.fullscreen
            && destination.available()
            && matches!(destination.profile, Some((_, _, false)))
            && match destination.permissions {
                Some(permissions) => permissions == AgentPermissions::FULL,
                // Only the isolated fixture has no settings reader.
                #[cfg(test)]
                None if self.settings_source.is_none() => true,
                None => false,
            }
            && self.fresh.id.is_none()
            && self.agent.is_none()
            && self.compaction.is_none()
            && !self.pending
            && self.goal_loaded
            && self.displayed_goal_id().is_none()
            && self.editor.queued.is_none()
            && self
                .input_queue
                .as_ref()
                .is_some_and(|(id, rows)| *id == branch && rows.is_empty())
    }

    pub(in crate::app::protected) fn review_start_stale(&self, destination: &Destination) -> bool {
        self.protected.start.as_ref().is_some_and(|start| {
            #[cfg(test)]
            if start.sender.as_ref().is_some_and(TurnSender::is_closed) {
                return true;
            }
            self.review_offer().as_ref() != Some(&start.offer)
                || *destination != start.destination
                || !self.keymap.hints.same_generation(&start.keys)
                || !self.can_start_review(destination)
        })
    }

    pub(in crate::app) fn has_review_start(&self) -> bool {
        self.protected.start.is_some()
    }

    // Move, never borrow, the capability. A rejected submit cannot lend
    // an opt-in to a later prompt, even if it has the same text.
    #[cfg(test)]
    pub(in crate::app) fn take_review_start(&mut self) -> Option<TurnSender> {
        self.protected.start.as_ref()?;
        let destination = Destination::at(self, self.recipient().1);
        let valid = matches!(self.protected.notice, Notice::Ready)
            && !self.review_start_stale(&destination)
            && !self.protected.reserved();
        self.protected.start.take()?.sender.filter(|_| valid)
    }
}

impl ReviewBinding {
    fn shown(&self, offer: &Offer) -> bool {
        !self.cancelled.is_cancelled()
            && self.branch == offer.branch
            && self.metadata == offer.metadata_revision
            && self.environment == offer.environment_revision
    }
}

impl Flow {
    pub(super) fn offer_text(&self) -> Option<&'static str> {
        Some(match self.startup.as_ref()?.target {
            #[cfg(test)]
            Endpoint::Workflow(_) => OFFER,
            Endpoint::Commands => COMMAND_OFFER,
        })
    }

    pub(super) fn can_offer(&self, app: &App, target: &Target) -> bool {
        let Some(start) = &self.startup else {
            return false;
        };
        target.destination.root == Some((start.root, start.branch))
            && self.primary.is_none()
            && match self.bound.as_ref() {
                Some(peer) => app.review_offer().is_some_and(|shown| peer.shown(&shown)),
                // A layout-only test can render an offer with no socket.
                // Opting in always consumes a real bound peer below.
                #[cfg(test)]
                None if !app.protected.native && app.settings_source.is_none() => true,
                None => false,
            }
            && app.can_start_review(&target.destination)
            && (!app.protected.native || app.attachments.is_empty())
            && self.flight.is_none()
            && !app.protected.holding()
            && !app.input.menu.open()
            && match start.target {
                Endpoint::Commands => app.review_submit_key().is_ok(),
                #[cfg(test)]
                Endpoint::Workflow(_) => app.opt_in_key_free(),
            }
    }

    pub(in crate::app::protected) fn offer(&mut self, app: &mut App, target: &Target) -> bool {
        let Some(start) = &self.startup else {
            return false;
        };
        if target
            .destination
            .root
            .is_some_and(|binding| binding != (start.root, start.branch))
        {
            self.retire(app);
            return true;
        }
        // The worker sends the original socket's identity before its
        // Attached update. A reconnect cannot replace a missing witness.
        if let Some(primary) = &mut self.primary {
            match primary.try_recv() {
                Ok(peer) => {
                    self.primary = None;
                    self.bound = Some(Box::new(peer));
                }
                Err(oneshot::error::TryRecvError::Empty) => return false,
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.retire(app);
                    return true;
                }
            }
        }
        if self.bound.as_ref().is_some_and(|peer| {
            peer.cancelled.is_cancelled()
                || peer.branch.session_id != start.root
                || peer.branch.id != start.branch
        }) {
            self.retire(app);
            return true;
        }
        let offer = self.offer_text().filter(|_| self.can_offer(app, target));
        let displayed = match app.protected.notice {
            Notice::OptIn(message) => Some(message),
            _ => None,
        };
        if offer == displayed {
            return false;
        }
        self.forget_view();
        app.protected.painted = false;
        app.protected.notice = match offer {
            Some(message) => Notice::OptIn(message),
            None if app.protected.native => Notice::Waiting,
            None => Notice::Off,
        };
        true
    }
}

impl Source {
    pub(in crate::app) fn clear_visible_choice(&mut self) {
        self.live.visible = None;
    }

    pub(super) fn opt_in(&mut self, app: &mut App, event: &Event) -> bool {
        // Consume the displayed choice even if a different key arrived
        // first. Buffered sequences cannot acquire a fresh choice.
        let shown = self.live.visible.take();
        let Event::Key(key) = event else {
            return false;
        };
        if key.code != KeyCode::F(10)
            || !key.modifiers.is_empty()
            || app.keymap.first_match(KeyAction::ALL, key).is_some()
        {
            return false;
        }
        if key.kind == KeyEventKind::Press
            && let Some(shown) = shown
            && self.current_view(app, shown.size).as_ref() == Some(&shown)
            && self.size().ok().flatten() == Some(shown.size)
            && self.input.idle().unwrap_or(false)
            && let Some(offer) = shown.offer
            && let Some(paths) = app.paths.clone()
            && let Some(start) = self.live.startup.take()
        {
            let Some(peer) = self.live.bound.take().filter(|peer| peer.shown(&offer)) else {
                self.unavailable(app);
                return true;
            };
            self.live.lost = Some(peer.cancelled.clone());
            app.protected.painted = false;
            app.protected.start = Some(Box::new(Start {
                offer,
                destination: self.target.destination.clone(),
                keys: self.target.keys.clone(),
                #[cfg(test)]
                sender: None,
            }));
            app.protected.notice = Notice::Connecting;
            self.live.flight = Some(Box::pin(async move {
                match start.target {
                    Endpoint::Commands => Ok(Transition::Commands(Box::new(
                        CommandClient::attach(paths, peer).await?,
                    ))),
                    #[cfg(test)]
                    Endpoint::Workflow(stream) => Ok(Transition::Attached(
                        ReviewClient::attach(paths, *peer, stream).await?,
                    )),
                }
            }));
        }
        true
    }

    #[cfg(test)]
    pub(super) fn attached(&mut self, app: &mut App, mut client: ReviewClient) {
        if matches!(app.protected.notice, Notice::Connecting)
            && !app.review_start_stale(&self.target.destination)
            && let Some(start) = &mut app.protected.start
            && let Some(sender) = client.arm_start()
        {
            start.sender = Some(sender);
            self.live.listen(app, client);
        } else {
            self.unavailable(app);
        }
    }

    pub(super) fn cancel_start(&mut self, app: &mut App, key: &KeyEvent) -> bool {
        if app.protected.start.is_none()
            || app.protected.holding()
            || key.kind != KeyEventKind::Press
            || !key.modifiers.is_empty()
            || key.code != KeyCode::F(7)
        {
            return false;
        }
        self.live.retire(app);
        if !app.protected.native {
            app.protected.notice = Notice::Off;
        }
        app.status = "Secret review cancelled.".into();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::input::{TurnStart, pair};

    fn armed() -> (App, Source, oneshot::Receiver<TurnStart>) {
        let mut app = crate::app::tests::attached();
        let branch = app.branch.clone().unwrap();
        app.paths =
            Some(quip_runtime::RuntimePaths::new("/fixture/state", "/fixture/config").unwrap());
        // The initial background capacity check has already been sent.
        app.probe.asked = true;
        app.goal_loaded = true;
        app.input_queue = Some((branch.id, vec![]));
        app.fullscreen = true;
        let (_master, tty) = pair().unwrap();
        let mut source = Source::new(&tty, &mut app).unwrap();
        source.fixture_focus(&mut app);
        let (sender, receive) = oneshot::channel();
        app.protected.start = Some(Box::new(Start {
            offer: app.review_offer().unwrap(),
            destination: source.target.destination.clone(),
            keys: source.target.keys.clone(),
            sender: Some(sender),
        }));
        app.protected.notice = Notice::Ready;
        source.live.capture = Capture::Attached;
        source.live.flight = Some(Box::pin(std::future::pending()));
        (app, source, receive)
    }

    fn change_session(app: &mut App, change: &str) {
        use quip_types::{EnvironmentSource, SessionBinding};
        let session = app.session.as_mut().unwrap();
        match change {
            "directory" => {
                session.metadata_revision += 1;
                session.binding = Some(SessionBinding {
                    environment_revision: session.environment_revision(),
                    environment_bound_at: 2,
                    environment_source: EnvironmentSource::Created,
                    cwd_override: Some("/fixture/moved".into()),
                });
            }
            "environment" => {
                session.binding = Some(SessionBinding {
                    environment_revision: session.environment_revision() + 1,
                    environment_bound_at: 2,
                    environment_source: EnvironmentSource::Refreshed,
                    cwd_override: None,
                });
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn f7_keeps_reconnect_guidance_and_blocks_plain_submit() {
        let key = Event::Key(KeyCode::F(7).into());
        for connecting in [true, false] {
            let (mut app, mut source, receiver) = armed();
            app.protected.native = true;
            if connecting {
                app.protected.notice = Notice::Connecting;
                assert!(source.select_request(&mut app, &key));
            } else {
                app.protected.start = None;
                app.protected.notice = Notice::Commands;
                assert!(source.command_key(&mut app, &key));
            }
            assert!(receiver.await.is_err());
            assert!(!source.can_capture() && source.live.flight.is_none());
            assert!(matches!(app.protected.notice, Notice::Unavailable));
            let (actions, mut sent) = mpsc::channel(1);
            app.editor.set_text("Check status").unwrap();
            assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
            assert!(sent.try_recv().is_err());
            assert!(app.review_banner().unwrap().contains("Reopen the chat"));
        }
    }

    #[tokio::test]
    async fn review_shows_the_first_usable_submit_key_and_explains_blocked_offers() {
        use crate::keymap::Keymap;
        for (submit, expected) in [
            ("enter", Ok("Enter")),
            ("alt+enter", Ok("Alt+Enter")),
            ("f7 ctrl+a f4", Ok("F4")),
            ("shift+f7", Ok("Shift+F7")),
            ("", Err("Bind tui.input.submit")),
            ("f7", Err("Bind tui.input.submit")),
            ("a shift+a ctrl+a", Err("Bind tui.input.submit")),
            ("s /", Err("Bind tui.input.submit")),
            ("ctrl+s", Ok("Ctrl+S")),
            ("enter f10", Err("Unbind F10")),
        ] {
            let (mut app, mut source, _receiver) = armed();
            app.set_keymap(Keymap::test_bindings(&[(
                KeyAction::TuiInputSubmit,
                submit,
            )]));
            app.protected.start = None;
            source.live = Flow::default();
            let branch = app.branch.as_ref().unwrap();
            source.launch(LaunchReview {
                root: branch.session_id,
                branch: branch.id,
                target: Endpoint::Commands,
            });
            // Use the layout fixture for the offer. A real opt-in also
            // needs a verified primary, tested separately below.
            assert_eq!(
                source.live.can_offer(&app, &source.target),
                expected.is_ok(),
                "{submit}"
            );
            app.protected.native = true;
            match expected {
                Ok(key) => {
                    app.protected.notice = Notice::Commands;
                    assert_eq!(
                        app.review_banner().unwrap(),
                        format!("{key} to review command access.   F7 forget secrets")
                    );
                }
                Err(reason) => {
                    app.protected.notice = Notice::Waiting;
                    assert!(app.review_banner().unwrap().starts_with(reason), "{submit}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_focused_chat_without_a_verified_primary_cannot_offer_commands() {
        let (mut app, mut source, _receiver) = armed();
        let branch = app.branch.clone().unwrap();
        app.protected.native = true;
        app.protected.start = None;
        app.protected.notice = Notice::Waiting;
        source.live = Flow::default();
        source.launch(LaunchReview {
            root: branch.session_id,
            branch: branch.id,
            target: Endpoint::Commands,
        });
        assert!(app.can_start_review(&source.target.destination));
        assert!(!source.live.can_offer(&app, &source.target));
        let (sender, primary) = oneshot::channel();
        source.expect_binding(primary);
        drop(sender);
        assert!(source.live.offer(&mut app, &source.target));
        assert!(matches!(app.protected.notice, Notice::Unavailable));
        assert!(!source.can_capture());
        assert!(source.live.startup.is_none());
    }

    #[tokio::test]
    async fn a_rejected_native_launch_cannot_send_or_queue_an_ordinary_prompt() {
        let (mut app, mut source, _receiver) = armed();
        app.protected.native = true;
        source.unavailable(&mut app);
        let (actions, mut sent) = mpsc::channel(4);
        app.editor.set_text("Check status").unwrap();
        for kind in [
            quip_types::QueuedInputKind::Steering,
            quip_types::QueuedInputKind::FollowUp,
        ] {
            assert!(!app.submit(&actions, kind));
            assert!(sent.try_recv().is_err());
            assert_eq!(app.editor.text(), "Check status");
        }
    }

    #[tokio::test]
    async fn a_new_directory_or_environment_requires_a_freshly_displayed_offer() {
        for change in ["directory", "environment"] {
            let (mut app, mut source, _receiver) = armed();
            let branch = app.branch.clone().unwrap();
            app.protected.start = None;
            app.protected.notice = Notice::Off;
            source.live = Flow::default();
            source.launch(LaunchReview {
                root: branch.session_id,
                branch: branch.id,
                target: Endpoint::Workflow(tokio::io::duplex(1).0),
            });
            assert!(source.live.offer(&mut app, &source.target));
            app.protected.painted = true;
            let shown = source.current_view(&app, (100, 20)).unwrap();
            change_session(&mut app, change);
            assert_eq!(app.branch.as_ref(), Some(&branch));
            assert!(source.current_view(&app, shown.size).as_ref() != Some(&shown));
        }
    }

    #[tokio::test]
    async fn a_new_directory_or_environment_cancels_an_armed_start() {
        for change in ["directory", "environment"] {
            let (mut app, mut source, receiver) = armed();
            change_session(&mut app, change);
            assert!(source.bind(&mut app, false));
            assert!(!app.has_review_start());
            assert!(!source.can_capture() && source.live.flight.is_none());
            assert!(receiver.await.is_err());
        }
    }

    #[tokio::test]
    async fn returning_to_ready_cannot_rearm_the_next_prompt() {
        let (mut app, _source, receiver) = armed();
        assert!(app.has_review_start());
        assert!(app.review_banner().unwrap().contains("next prompt only"));
        let start = app.take_review_start().unwrap();
        assert!(!app.has_review_start());
        assert!(app.take_review_start().is_none());
        app.protected.notice = Notice::Ready;
        assert!(!app.review_banner().unwrap().contains("next prompt only"));
        assert!(app.take_review_start().is_none());
        drop(start);
        assert!(receiver.await.is_err());
    }

    #[tokio::test]
    async fn enter_moves_the_start_to_one_submit() {
        let (mut app, _source, receiver) = armed();
        let (actions, mut sent) = mpsc::channel(4);
        app.editor.set_text("Read the latest status").unwrap();
        app.event(Event::Key(KeyCode::Enter.into()), &actions);
        let Action::Submit {
            review: Some(start),
            text,
            from_queue: None,
            supersede: None,
            ..
        } = sent.try_recv().unwrap()
        else {
            panic!("expected the bound start on a fresh submit");
        };
        assert_eq!(text, "Read the latest status");
        assert!(!app.has_review_start() && sent.try_recv().is_err());
        drop(start);
        assert!(receiver.await.is_err());
    }

    #[tokio::test]
    async fn an_intervening_turn_or_focus_change_retires_the_unused_start() {
        for change in ["focus", "head", "other client", "pending", "cancel"] {
            let (mut app, mut source, receiver) = armed();
            match change {
                "focus" => app.terminal_unfocused = true,
                "head" => app.branch.as_mut().unwrap().context_revision += 1,
                "other client" => app.run = Some(crate::app::tests::running(&app)),
                "pending" => app.pending = true,
                "cancel" => {
                    assert!(source.select_request(&mut app, &Event::Key(KeyCode::F(7).into())))
                }
                _ => unreachable!(),
            }
            source.bind(&mut app, false);
            assert!(
                !source.can_capture() && source.live.flight.is_none(),
                "{change}"
            );
            assert!(app.take_review_start().is_none());
            assert!(receiver.await.is_err());
        }
    }

    #[tokio::test]
    async fn rejection_before_delivery_does_not_authorize_a_later_prompt() {
        let (mut app, _source, receiver) = armed();
        app.pending = true;
        assert!(app.take_review_start().is_none());
        app.pending = false;
        assert!(app.take_review_start().is_none());
        assert!(receiver.await.is_err());
    }

    #[tokio::test]
    async fn an_unready_or_stale_start_never_falls_through_to_plain_submit() {
        for change in ["connecting", "profile", "remap", "directory", "environment"] {
            let (mut app, _source, receiver) = armed();
            let (actions, mut sent) = mpsc::channel(4);
            app.editor.set_text("Check status").unwrap();
            match change {
                "directory" | "environment" => change_session(&mut app, change),
                "connecting" => app.protected.notice = Notice::Connecting,
                "profile" => app.paths.as_mut().unwrap().config = "/fixture/other".into(),
                "remap" => app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
                    KeyAction::AppCopyRemoteDraft,
                    "f10",
                )])),
                _ => unreachable!(),
            }
            app.event(Event::Key(KeyCode::Enter.into()), &actions);
            assert!(
                !app.has_review_start() && sent.try_recv().is_err(),
                "{change}"
            );
            assert_eq!(app.editor.text(), "Check status");
            assert!(receiver.await.is_err());
        }
    }
}
