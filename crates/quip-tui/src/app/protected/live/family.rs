//! A draft label is public. Keeping its corresponding slot and choosing a
//! direct child are two independent, explicit foreground actions.
use super::*;
use quip_types::{AgentState, RunId, secret_use::Actor};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Pair {
    parent: Actor,
    child: SessionId,
    run: RunId,
    assignment: u64,
    downward: bool,
}

impl Pair {
    fn matches(self, actors: Selection) -> bool {
        let (parent, child) = if self.downward {
            (actors.owner, actors.recipient)
        } else {
            (actors.recipient, actors.owner)
        };
        actors.valid(self.parent.root)
            && parent == self.parent
            && child.session == self.child
            && child.parent == Some(parent.session)
            && child.assignment == self.assignment
            && child.lease.run_id == self.run
    }

    fn describe(self) -> String {
        let direction = if self.downward {
            "Parent to child"
        } else {
            "Child to parent"
        };
        format!(
            "{direction}   Parent {}   Child {}   Assignment {}",
            self.parent.session, self.child, self.assignment
        )
    }
}

pub(in crate::app::protected) struct Family {
    label: String,
    selected: Option<Pair>,
    published: Option<Selection>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Action {
    Reserve,
    Choose(Vec<Pair>, Option<Pair>),
    Shared(Box<Selection>),
}

impl App {
    fn relatives(&self) -> Vec<Pair> {
        let Some(parent) = self.parent_actor() else {
            return vec![];
        };
        self.active_agents()
            .iter()
            .filter_map(|agent| {
                let run = agent.run_id?;
                let assignment = agent.assignment_event?;
                (agent.state == AgentState::Running
                    && agent.agent_id != parent.session
                    && run != parent.lease.run_id
                    && assignment != 0)
                    .then_some(Pair {
                        parent,
                        child: agent.agent_id,
                        run,
                        assignment,
                        downward: true,
                    })
            })
            .flat_map(|pair| {
                [
                    pair,
                    Pair {
                        downward: false,
                        ..pair
                    },
                ]
            })
            .collect()
    }

    pub(super) fn family_action(&self) -> Option<Action> {
        if let Some(family) = &self.protected.family {
            if let Some(actors) = family.published {
                return Some(Action::Shared(Box::new(actors)));
            }
            let rows = self.relatives();
            let selected = family.selected.filter(|p| rows.contains(p));
            return Some(Action::Choose(rows, selected));
        }
        (matches!(self.protected.notice, Notice::Ready)
            && self.protected.field.choices(&self.editor).len() == 1)
            .then_some(Action::Reserve)
    }

    pub(super) fn family_banner(&self) -> String {
        let Some(family) = &self.protected.family else {
            if let [value] = self.protected.field.choices(&self.editor).as_slice() {
                return format!("Secrets ready   {}   F8 reserve for sharing", value.label());
            }
            return if self.protected.removed {
                "Secrets ready   Shared secret removed"
            } else if self.protected.start.is_some() {
                "Secrets ready for your next prompt only   F7 cancel"
            } else {
                "Secrets ready"
            }
            .into();
        };
        let label = &family.label;
        if family.published.is_some() {
            return format!("Awaiting secret request   {label}   F7 forget");
        }
        let rows = self.relatives();
        let action = match family.selected.filter(|p| rows.contains(p)) {
            Some(pair) => format!("{}   F5 next   F6 publish", pair.describe()),
            None if rows.is_empty() => "Send the label and wait for a running agent".into(),
            None => "F5 choose agent".into(),
        };
        format!("Secret reserved   {label}   {action}   F7 forget")
    }

    pub(super) fn shared_request(&self) -> bool {
        self.protected
            .family
            .as_ref()
            .is_some_and(|f| f.published.is_some())
    }

    pub(in crate::app::protected) fn requester(&self, request: &Request) -> bool {
        let Some(parent) = self.parent_actor() else {
            return false;
        };
        if !request.valid(parent.root) {
            return false;
        }
        match request.purpose {
            Purpose::Entry => self.protected.family.is_none() && request.from == parent,
            Purpose::Selected(_) => false,
            Purpose::Offer(_) | Purpose::Redeem { .. } => {
                let actors = Selection {
                    owner: request.from,
                    recipient: request.recipient,
                };
                self.protected.family.as_ref().is_some_and(|family| {
                    family.published == Some(actors)
                        && family.selected.is_some_and(|pair| {
                            pair.matches(actors) && self.relatives().contains(&pair)
                        })
                        && match &request.purpose {
                            Purpose::Offer(r) | Purpose::Redeem { reference: r, .. } => {
                                r.label() == family.label
                            }
                            _ => false,
                        }
                })
            }
        }
    }

    pub(super) fn shared_banner(&self, request: &Request) -> Option<String> {
        let f = self.protected.family.as_ref()?;
        let action = if matches!(request.purpose, Purpose::Offer(_)) {
            "Review offer"
        } else {
            "Review use"
        };
        Some(format!(
            "{action}   {}   {}   F6 review   F7 decline",
            f.label,
            f.selected?.describe()
        ))
    }
}

impl Flow {
    pub(in crate::app::protected) fn reservation_end(&self) -> Option<Instant> {
        self.reservation.as_ref().map(Reservation::expiry)
    }

    pub(in crate::app::protected) fn expire_reserved(
        &mut self,
        app: &mut App,
        now: Instant,
    ) -> bool {
        if self.reservation_end().is_some_and(|t| t <= now) {
            self.forget_reservation(app);
            app.status = "Secret expired. Enter it again to share it.".into();
            return true;
        }
        false
    }

    fn forget_reservation(&mut self, app: &mut App) {
        self.reservation = None;
        self.forget_view();
        app.protected.family = None;
        app.protected.painted = false;
    }

    pub(super) fn sync_family(&mut self, app: &mut App, client: &ReviewClient) {
        if client.sharing().is_none()
            && self.reservation.is_none()
            && app.protected.family.take().is_some()
        {
            app.protected.removed = true;
        }
    }
}

impl Source {
    pub(super) fn family_key(&mut self, app: &mut App, key: &KeyEvent) -> bool {
        if !matches!(app.protected.notice, Notice::Ready) {
            // When the terminal is awaiting a reply there may be no
            // visible choice to decline. Forget the entire attachment.
            if app.protected.family.is_some()
                && (!app.shared_request() || matches!(app.protected.notice, Notice::Checking))
                && key.kind == KeyEventKind::Press
                && (matches!(key.code, KeyCode::Esc | KeyCode::F(7))
                    || app.keymap.matches(KeyAction::AppInterrupt, key))
            {
                self.live.disconnect(app);
                app.status = "Secret removed.".into();
                return true;
            }
            return false;
        }
        if app.protected.family.is_some()
            && key.kind == KeyEventKind::Press
            && (matches!(key.code, KeyCode::F(7) | KeyCode::Esc)
                || app.keymap.matches(KeyAction::AppInterrupt, key))
        {
            if app.shared_request() {
                self.live.disconnect(app);
            } else {
                self.live.forget_reservation(app);
            }
            app.status = "Secret removed.".into();
            return true;
        }
        if !matches!(key.code, KeyCode::F(5..=6) | KeyCode::F(8)) || app.family_action().is_none() {
            return false;
        }
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return true;
        }
        let Some(shown) = self.live.visible.take() else {
            return true;
        };
        if self.current_view(app, shown.size).as_ref() != Some(&shown)
            || self.size().ok().flatten() != Some(shown.size)
        {
            return true;
        }
        if app.protected.partial_marker || !self.input.idle().unwrap_or(false) {
            app.status = FINISH_MARKER.into();
            return true;
        }
        match (&shown.family, key.code) {
            (Some(Action::Reserve), KeyCode::F(8)) => {
                let [value] = shown.choices.values.as_slice() else {
                    return true;
                };
                match Reservation::take(&mut app.protected.field, &app.editor, value) {
                    Ok(slot) => {
                        self.live.reservation = Some(slot);
                        app.protected.removed = false;
                        app.protected.family = Some(Family {
                            label: value.label().into(),
                            selected: None,
                            published: None,
                        });
                    }
                    Err(_) => {
                        app.status =
                            "Cannot reserve this value. GitHub needs a single-line token.".into()
                    }
                }
            }
            (Some(Action::Choose(rows, selected)), KeyCode::F(5)) if !rows.is_empty() => {
                let index = selected
                    .and_then(|p| rows.iter().position(|row| *row == p))
                    .map_or(0, |i| (i + 1) % rows.len());
                if let Some(family) = &mut app.protected.family {
                    family.selected = Some(rows[index]);
                }
            }
            (Some(Action::Choose(_, Some(_))), KeyCode::F(6)) => {
                if let Some(wake) = self.live.wake.take() {
                    self.live.selected = Some(shown);
                    self.live.using = true;
                    app.protected.notice = Notice::Selecting;
                    let _ = wake.send(());
                }
            }
            _ => (),
        }
        app.protected.painted = false;
        true
    }

    fn pending_pair(&mut self, app: &App) -> Option<Pair> {
        let shown = self.live.selected.as_ref()?;
        let Some(Action::Choose(_, Some(pair))) = &shown.family else {
            return None;
        };
        (shown.family == app.family_action()
            && self.size().ok().flatten() == Some(shown.size)
            && self.generation == shown.generation
            && app.editor.revision == shown.revision
            && app.editor.cursor() == shown.cursor
            && shown.choices == app.review_choices()
            && self.pending.is_none()
            && self.capture_end.is_none()
            && app.protected.feedback.is_none()
            && self.input.idle().unwrap_or(false))
        .then_some(*pair)
    }

    pub(super) fn awake(&mut self, app: &mut App, client: ReviewClient) {
        let Some(pair) = self.pending_pair(app) else {
            self.live.listen(app, client);
            return;
        };
        self.live.flight = Some(Box::pin(async move {
            let (client, actors) = client
                .resolve(
                    pair.parent,
                    pair.child,
                    pair.assignment,
                    pair.run,
                    pair.downward,
                )
                .await?;
            Ok(Transition::Resolved(client, Box::new(actors)))
        }));
    }

    pub(super) fn resolved(&mut self, app: &mut App, client: ReviewClient, actors: Selection) {
        if !self
            .pending_pair(app)
            .is_some_and(|pair| pair.matches(actors))
        {
            self.live.listen(app, client);
            return;
        }
        let Some(held) = self.live.reservation.take() else {
            self.live.listen(app, client);
            return;
        };
        self.live.flight = Some(Box::pin(async move {
            let client = client.publish(held, actors).await?;
            Ok(Transition::Published(client, Box::new(actors)))
        }));
    }

    pub(super) fn published(&mut self, app: &mut App, client: ReviewClient, actors: Selection) {
        if client.sharing() != Some(actors)
            || !self
                .pending_pair(app)
                .is_some_and(|pair| pair.matches(actors))
        {
            self.live.disconnect(app);
            app.status = "Sharing cancelled because the selection changed.".into();
            return;
        }
        if let Some(f) = &mut app.protected.family {
            f.published = Some(actors);
        }
        self.live.listen(app, client);
    }
}
