//! Immediate plan switches are separate from edits to model copies. Back
//! and Escape discard the proposal without putting it in a later save.

use super::{ListPage, Modal, Mode, grouped};
use crate::settings::{MeasuredPlans, ReadPlans};
use std::sync::Arc;
use tokio::sync::oneshot;

pub(super) struct Panel {
    state: Read,
    confirm: Option<Choice>,
}

enum Read {
    Loading(oneshot::Receiver<Result<MeasuredPlans, String>>),
    Failed(String),
    Ready(MeasuredPlans),
}

#[derive(Clone, Copy)]
enum Choice {
    Automatic,
    Fixed(u8, u64),
}

impl Choice {
    fn label(self, automatic: u64) -> String {
        match self {
            Self::Automatic => format!("Automatic ({} tokens)", grouped(automatic)),
            Self::Fixed(count, window) => format!(
                "{count} concurrent requests at {} tokens each",
                grouped(window)
            ),
        }
    }

    fn rows(self) -> Option<(u8, u64)> {
        match self {
            Self::Automatic => None,
            Self::Fixed(count, window) => Some((count, window)),
        }
    }
}

fn alternatives(plans: &MeasuredPlans) -> impl Iterator<Item = Choice> {
    let automatic = plans.saved.map(|_| Choice::Automatic);
    let fixed = plans
        .fixed
        .filter(|rows| Some(*rows) != plans.saved)
        .map(|(count, window)| Choice::Fixed(count, window));
    automatic.into_iter().chain(fixed)
}

impl Panel {
    pub(super) fn reading(&self) -> bool {
        matches!(self.state, Read::Loading(_))
    }

    pub(super) fn go_back(&mut self) -> bool {
        self.confirm.take().is_some()
    }

    pub(super) fn page(&self) -> ListPage {
        let mut page = ListPage {
            title: "Measured capacity plans".into(),
            context: Vec::new(),
            options: vec!["Back".into()],
            note: None,
        };
        let plans = match &self.state {
            Read::Loading(_) => {
                page.context.push("Reading this Mac’s measurements…".into());
                return page;
            }
            Read::Failed(error) => {
                page.context.push(error.clone());
                return page;
            }
            Read::Ready(plans) => plans,
        };
        let saved = match plans.saved {
            None => Choice::Automatic.label(plans.automatic),
            Some((count, window)) => {
                let mut label = Choice::Fixed(count, window).label(plans.automatic);
                if plans.saved != plans.fixed {
                    label.push_str(" (no matching measurement)");
                }
                label
            }
        };
        page.context
            .push(format!("{} · Saved plan: {saved}", plans.model));
        if let Some(choice) = self.confirm {
            page.title = "Change the capacity plan for all chats?".into();
            page.context.push(format!(
                "New plan: {} on one model copy.",
                choice.label(plans.automatic)
            ));
            page.context.push(
                "Quip waits up to 10 minutes for current turns, then restarts the engine. New turns wait. A stopped engine stays stopped until its next start.".into(),
            );
            page.options.push("Apply measured plan".into());
        } else {
            page.options
                .extend(alternatives(plans).map(|plan| plan.label(plans.automatic)));
            if plans.fixed.is_none() {
                page.note = Some("No fixed plan has a matching measurement.".into());
            }
        }
        page
    }
}

impl Modal {
    fn plans_require_clean_draft(&mut self) -> bool {
        if self.draft == self.original && !self.theme_chosen {
            return false;
        }
        self.error =
            Some("Save or discard your changes before switching the capacity plan.".into());
        true
    }

    pub(super) fn open_plans(&mut self, read: Arc<ReadPlans>) {
        if self.plans_require_clean_draft() {
            return;
        }
        let (mut sender, receiver) = oneshot::channel();
        let writes = self.writes.clone();
        tokio::spawn(async move {
            if let Some(mut writes) = writes {
                tokio::select! {
                    _ = writes.wait_for(|busy| !*busy) => {}
                    () = sender.closed() => return,
                }
            }
            let _ = sender.send(read().await);
        });
        self.show(Mode::Plans(Panel {
            state: Read::Loading(receiver),
            confirm: None,
        }));
    }

    pub(super) fn poll_plans(&mut self) -> bool {
        let Mode::Plans(panel) = &mut self.mode else {
            return false;
        };
        let Read::Loading(receiver) = &mut panel.state else {
            return false;
        };
        let saved = self
            .original
            .fixed_rows
            .map(|rows| (rows.requests, rows.window_tokens));
        panel.state = match receiver.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(_) => {
                Read::Failed("Reading the measured plans stopped. Open this page again.".into())
            }
            Ok(Err(error)) => Read::Failed(error),
            Ok(Ok(plans))
                if plans.saved == saved
                    && self.original.model_alias.as_ref() == Some(&plans.model) =>
            {
                Read::Ready(plans)
            }
            Ok(Ok(_)) => Read::Failed("The model or plan changed. Reopen /settings.".into()),
        };
        self.hit_rows.clear();
        true
    }

    pub(super) fn select_plan(&mut self) {
        if self.selected == 0 {
            self.back();
            return;
        }
        if self.plans_require_clean_draft() {
            return;
        }
        let Mode::Plans(panel) = &mut self.mode else {
            return;
        };
        let Read::Ready(plans) = &panel.state else {
            return;
        };
        if let Some(choice) = panel.confirm {
            // Consume the exact review, including the host's one-shot
            // callback, before waiting for any queued preference writes.
            let Mode::Plans(Panel {
                state: Read::Ready(plans),
                ..
            }) = std::mem::replace(&mut self.mode, Mode::Main)
            else {
                unreachable!()
            };
            self.selected = self.main_selection.map_or(0, |row| self.main_index(row));
            self.hit_rows.clear();
            self.submit_operation(false, None, move |control| {
                (plans.switch)(choice.rows(), control)
            });
        } else {
            panel.confirm = alternatives(plans).nth(self.selected - 1);
            self.selected = 0;
            self.hit_rows.clear();
        }
    }
}
