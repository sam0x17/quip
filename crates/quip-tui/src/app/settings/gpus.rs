//! GPU selection is a draft until the user leaves this page. In particular,
//! cancelling an offer to probe restores the choice that opened the page.

use super::{ListPage, Modal, Mode, change_choices, checkbox};
use crate::settings::{
    GpuAvailability, GpuCapacity, GpuDraft, GpuFuture, GpuInventoryView, GpuRow,
};
use tokio::sync::oneshot;

enum Inventory {
    Reading(oneshot::Receiver<Result<GpuInventoryView, String>>),
    Ready(GpuInventoryView),
    Failed(String),
}

pub(super) struct Panel {
    inventory: Inventory,
    choice: GpuDraft,
    estimate: Option<GpuCapacity>,
    edited: bool,
}

const TITLE: &str = "GPUs for the model";
const LAST: &str = "At least one GPU must stay checked.";

fn checked(row: &GpuRow, choice: &GpuDraft) -> bool {
    if matches!(row.availability, GpuAvailability::Ineligible(_)) {
        return false;
    }
    match choice {
        GpuDraft::All => matches!(row.availability, GpuAvailability::Eligible),
        GpuDraft::Listed(ids) => ids.contains(&row.uuid),
    }
}

fn selected(rows: &[GpuRow], choice: &GpuDraft) -> Vec<String> {
    rows.iter()
        .filter(|row| checked(row, choice) && matches!(row.availability, GpuAvailability::Eligible))
        .map(|row| row.label.clone())
        .collect()
}

fn names(labels: &[String]) -> String {
    match labels {
        [a, b] => format!("{a} and {b}"),
        _ => labels.join(", "),
    }
}

fn change(rows: &[GpuRow], choice: &GpuDraft, index: usize) -> Result<GpuDraft, String> {
    let row = &rows[index];
    match &row.availability {
        GpuAvailability::Ineligible(reason) => {
            return Err(format!("{} cannot run the model. {reason}.", row.label));
        }
        GpuAvailability::Missing if !checked(row, choice) => {
            return Err(format!("{} is no longer present.", row.label));
        }
        _ => {}
    }
    let mut present = 0;
    let mut ids = Vec::new();
    let mut all = true;
    for (i, item) in rows.iter().enumerate() {
        let on = checked(item, choice) != (i == index);
        if on {
            ids.push(item.uuid.clone());
        }
        match item.availability {
            GpuAvailability::Eligible if on => present += 1,
            GpuAvailability::Eligible => all = false,
            GpuAvailability::Missing if on => all = false,
            _ => {}
        }
    }
    if present == 0 {
        return Err(LAST.into());
    }
    if all {
        return Ok(GpuDraft::All);
    }
    ids.sort_unstable();
    Ok(GpuDraft::Listed(ids))
}

impl Panel {
    pub(super) fn new(choice: GpuDraft, read: GpuFuture) -> Self {
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let _ = sender.send(read.await);
        });
        Self {
            inventory: Inventory::Reading(receiver),
            choice,
            estimate: None,
            edited: false,
        }
    }

    pub(super) fn reading(&self) -> bool {
        matches!(self.inventory, Inventory::Reading(_))
    }

    fn refresh(&mut self, model: &str) {
        self.estimate = match &self.inventory {
            Inventory::Ready(view) => Some((view.capacity)(&self.choice, model)),
            _ => None,
        };
    }

    pub(super) fn len(&self) -> usize {
        match &self.inventory {
            Inventory::Ready(view) => view.rows.len() + 1,
            _ => 1,
        }
    }

    fn label(&self, choice: &GpuDraft) -> String {
        let view = match &self.inventory {
            Inventory::Reading(_) => return "GPUs: reading…".into(),
            Inventory::Failed(error) => return format!("GPUs: unreadable ({error})"),
            Inventory::Ready(view) => view,
        };
        let listed = view
            .rows
            .iter()
            .filter(|row| !matches!(row.availability, GpuAvailability::Missing))
            .count();
        let mut label = match view.active.as_deref() {
            _ if listed == 0 => "GPUs: none listed".into(),
            None => "GPUs: engine status unavailable".into(),
            Some([]) => "GPUs: engine stopped".into(),
            Some([one]) if listed == 1 => format!("GPUs: 1 in use ({one})"),
            Some(running) if running.len() == listed => format!("GPUs: all {listed} in use"),
            Some(running) => format!(
                "GPUs: {} of {listed} in use ({})",
                running.len(),
                running.join(", ")
            ),
        };
        let chosen = selected(&view.rows, choice);
        if let Some(error) = &view.error {
            label.push_str(&format!(" · switch failed ({error})"));
        } else if chosen.is_empty() {
            label.push_str(" · no usable GPU selected");
        } else if matches!(view.active.as_deref(), Some([])) {
            label.push_str(" · applies when the engine next starts");
        } else if view.pending.is_some()
            || view.active.as_ref().is_some_and(|active| {
                active.len() != chosen.len() || active.iter().any(|gpu| !chosen.contains(gpu))
            })
        {
            label.push_str(" · applies when the engine is next idle");
        }
        label
    }

    fn save_note(&self, rows: &[GpuRow]) -> String {
        match &self.choice {
            GpuDraft::All => {
                "Will save as all GPUs, so a GPU added later joins automatically.".into()
            }
            GpuDraft::Listed(_) => {
                let labels: Vec<_> = rows
                    .iter()
                    .filter(|row| checked(row, &self.choice))
                    .map(|row| row.label.clone())
                    .collect();
                format!(
                    "Will save {} only. A GPU added later is used only if you check it.",
                    names(&labels)
                )
            }
        }
    }

    pub(super) fn page(&self) -> ListPage {
        let mut page = ListPage {
            title: TITLE.into(),
            context: Vec::new(),
            options: Vec::new(),
            note: None,
        };
        match &self.inventory {
            Inventory::Reading(_) => page.context.push("Reading GPUs…".into()),
            Inventory::Failed(error) => page.context.push(format!(
                "Could not read GPUs ({error}). Reopen /settings to retry."
            )),
            Inventory::Ready(view) => {
                page.context.push("Quip splits one copy of the model across the checked GPUs by layers. A change applies when the engine is next idle.".into());
                page.context.push(match view.active.as_deref() {
                    None => "Engine status unavailable.".into(),
                    Some([]) => {
                        "The engine is stopped. The next start uses the checked GPUs.".into()
                    }
                    Some(active) => format!("In use now: {}.", names(active)),
                });
                if let Some(error) = &view.error {
                    page.context.push(format!("GPU switch failed. {error}"));
                }
                if let Some(pending) = &view.pending {
                    page.context.push(pending.clone());
                }
                if !view
                    .rows
                    .iter()
                    .any(|row| matches!(row.availability, GpuAvailability::Eligible))
                {
                    page.context.push("The driver lists no GPU that can run this model. Run quip doctor for details.".into());
                }
                page.options.extend(view.rows.iter().map(|row| {
                    let on = checked(row, &self.choice);
                    let text = match &row.availability {
                        GpuAvailability::Ineligible(reason) => {
                            format!("{} — cannot run the model ({reason})", row.description)
                        }
                        GpuAvailability::Missing if on => {
                            format!("{} — not present. Space removes it", row.label)
                        }
                        GpuAvailability::Missing => format!("{} — not present", row.label),
                        GpuAvailability::Eligible => row.description.clone(),
                    };
                    checkbox(&text, on)
                }));
                page.note = self.estimate.as_ref().map(|estimate| {
                    if self.edited {
                        format!("{} {}", self.save_note(&view.rows), estimate.note)
                    } else {
                        estimate.note.clone()
                    }
                });
            }
        }
        page.options.push("Back to settings".into());
        page
    }

    pub(super) fn confirmation(&self) -> ListPage {
        ListPage {
            title: TITLE.into(),
            context: self
                .estimate
                .as_ref()
                .and_then(|estimate| estimate.confirmation.clone())
                .into_iter()
                .collect(),
            options: change_choices(),
            note: None,
        }
    }
}

impl Modal {
    pub(super) fn gpu_panel(&self) -> &Panel {
        self.gpus.as_ref().expect("GPU page needs a managed engine")
    }

    pub(super) fn gpu_label(&self) -> String {
        self.gpu_panel()
            .label(self.draft.gpus.as_ref().expect("GPU draft"))
    }

    pub(super) fn poll_gpus(&mut self) -> bool {
        let Some(panel) = self.gpus.as_mut() else {
            return false;
        };
        let Inventory::Reading(receiver) = &mut panel.inventory else {
            return false;
        };
        panel.inventory = match receiver.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => {
                Inventory::Failed("inventory check interrupted".into())
            }
            Ok(Err(error)) => Inventory::Failed(error),
            Ok(Ok(view)) => Inventory::Ready(view),
        };
        if let Some(probe) = &mut self.hardware_probe {
            match &panel.inventory {
                Inventory::Ready(view) => probe.clone_from(&view.hardware_probe),
                Inventory::Failed(_) if probe == "checking GPUs…" => {
                    *probe = "GPU inventory unavailable".into()
                }
                _ => {}
            }
        }
        if matches!(self.mode, Mode::Gpus) {
            self.hit_rows.clear();
            panel.refresh(self.draft.model_alias.as_deref().unwrap_or_default());
        }
        true
    }

    pub(super) fn open_gpus(&mut self) {
        let panel = self.gpus.as_mut().expect("GPU page");
        panel.choice = self.draft.gpus.clone().expect("GPU draft");
        panel.edited = false;
        panel.refresh(self.draft.model_alias.as_deref().unwrap_or_default());
        self.show(Mode::Gpus);
    }

    pub(super) fn toggle_gpu(&mut self) -> bool {
        let panel = self.gpus.as_mut().expect("GPU page");
        let Inventory::Ready(view) = &panel.inventory else {
            return false;
        };
        if self.selected >= view.rows.len() {
            return false;
        }
        let result = change(&view.rows, &panel.choice, self.selected).and_then(|choice| {
            let mut draft = self.draft.clone();
            draft.gpus = Some(choice.clone());
            self.session.validate(&draft)?;
            Ok(choice)
        });
        match result {
            Ok(choice) => {
                panel.choice = choice;
                panel.edited = true;
                panel.refresh(self.draft.model_alias.as_deref().unwrap_or_default());
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    pub(super) fn leave_gpus(&mut self) {
        let panel = self.gpu_panel();
        if panel.edited {
            let choice = Some(panel.choice.clone());
            if choice != self.draft.gpus
                && choice != self.original.gpus
                && panel
                    .estimate
                    .as_ref()
                    .is_some_and(|estimate| estimate.confirmation.is_some())
            {
                self.show(Mode::GpuChange);
                return;
            }
            self.draft.gpus = choice;
        }
        self.show(Mode::Main);
    }

    pub(super) fn confirm_gpus(&mut self) {
        match self.selected {
            choice @ (0 | 1) => {
                self.draft.gpus = Some(self.gpu_panel().choice.clone());
                self.show(Mode::Main);
                self.start_save(choice == 1);
            }
            _ => self.open_gpus(),
        }
    }
}
