//! GPU limits stay in the settings draft until the user saves it.

use super::{Effect, ListPage, Modal, Mode, checkbox};
use crate::settings::{
    GpuAvailability, GpuCapacity, GpuDraft, GpuFuture, GpuInventoryView, GpuRow,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use std::collections::BTreeMap;
use tokio::sync::oneshot;
use unicode_width::UnicodeWidthStr;

enum Inventory {
    Reading(oneshot::Receiver<Result<GpuInventoryView, String>>),
    Ready(GpuInventoryView),
    Failed(String),
}

pub(super) struct Panel {
    inventory: Inventory,
    choice: GpuDraft,
    estimate: Option<GpuCapacity>,
    pricing: Option<oneshot::Receiver<GpuCapacity>>,
    edited: bool,
    sliders: Vec<Slider>,
    dragging: Option<Slider>,
}

const STEP: u8 = 5;
const STEPS: usize = (100 / STEP) as usize;

#[derive(Clone, Copy)]
struct Slider {
    index: usize,
    y: usize,
    left: usize,
}

impl Slider {
    fn percent(self, column: u16) -> u8 {
        usize::from(column).saturating_sub(self.left).min(STEPS) as u8 * STEP
    }
}

fn slider(percent: u8) -> String {
    let point = usize::from((percent + STEP / 2) / STEP);
    format!("{}●{}", "━".repeat(point), "─".repeat(STEPS - point))
}

const TITLE: &str = "GPU memory limits";
const LAST: &str = "At least one GPU must stay checked.";

fn percent(row: &GpuRow, choice: &GpuDraft) -> u8 {
    match choice {
        GpuDraft::All if matches!(row.availability, GpuAvailability::Eligible) => 100,
        GpuDraft::Listed(ids) if ids.contains(&row.uuid) => 100,
        GpuDraft::Budgets(limits) => limits.get(&row.uuid).copied().unwrap_or(0),
        _ => 0,
    }
}

fn checked(row: &GpuRow, choice: &GpuDraft) -> bool {
    percent(row, choice) > 0
}

fn control(row: &GpuRow, value: u8, reserve: u8) -> String {
    let effective = value.min(100u8.saturating_sub(reserve));
    let memory = row.memory_total_mib.map_or_else(
        || "VRAM unknown".to_owned(),
        |mib| {
            let total = mib as f64 / 1024.0;
            let cap = total * f64::from(effective) / 100.0;
            format!("{cap:.1} of {total:.1} GiB")
        },
    );
    let limit = if effective < value {
        format!("capped at {effective}% · ")
    } else {
        String::new()
    };
    format!(
        "{}  {}  {value:>3}%  {limit}{memory}\n     {}",
        row.label,
        slider(value),
        row.description
    )
}

fn names(labels: &[String]) -> String {
    match labels {
        [a, b] => format!("{a} and {b}"),
        _ => labels.join(", "),
    }
}

fn change(
    rows: &[GpuRow],
    choice: &GpuDraft,
    index: usize,
    value: u8,
    include_new: bool,
) -> Result<GpuDraft, String> {
    let row = &rows[index];
    let removing = value == 0 && checked(row, choice);
    match &row.availability {
        GpuAvailability::Ineligible(reason) if !removing => {
            return Err(format!("{} cannot run the model. {reason}.", row.label));
        }
        GpuAvailability::Missing if !removing => {
            return Err(format!("{} is no longer present.", row.label));
        }
        _ => {}
    }
    let mut present = false;
    let mut limits = BTreeMap::new();
    let mut all = true;
    for (i, item) in rows.iter().enumerate() {
        let limit = if i == index {
            value
        } else {
            percent(item, choice)
        };
        if limit > 0 {
            limits.insert(item.uuid.clone(), limit);
        }
        match item.availability {
            GpuAvailability::Eligible => {
                present |= limit != 0;
                all &= limit == 100;
            }
            // Keep an explicit selection through a temporary driver restriction.
            // Even a 100% limit must remain visible until the user removes it.
            GpuAvailability::Ineligible(_) if !include_new => all = false,
            GpuAvailability::Missing if limit != 0 => all = false,
            _ => {}
        }
    }
    if !present {
        return Err(LAST.into());
    }
    if all {
        return Ok(GpuDraft::All);
    }
    if limits.values().all(|&limit| limit == 100) {
        return Ok(GpuDraft::Listed(limits.into_keys().collect()));
    }
    Ok(GpuDraft::Budgets(limits))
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
            pricing: None,
            edited: false,
            sliders: Vec::new(),
            dragging: None,
        }
    }

    pub(super) fn reading(&self) -> bool {
        self.pricing.is_some() || matches!(self.inventory, Inventory::Reading(_))
    }

    fn reprice(&mut self, request: crate::settings::GpuEstimate) {
        let (mut tx, rx) = oneshot::channel();
        // Replacing the receiver cancels stale estimates, including a drag
        // that is still waiting for the slider to settle.
        self.pricing = Some(rx);
        self.estimate = Some(GpuCapacity {
            note: "Estimating fit on the remote host…".into(),
        });
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = tx.closed() => {},
                answer = request => { let _ = tx.send(answer); }
            }
        });
    }

    fn refresh(&mut self, model: &str) {
        self.pricing = None;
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

    fn label(&self, choice: &GpuDraft, changed: bool) -> String {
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
        let usable = view.rows.iter().any(|row| {
            matches!(row.availability, GpuAvailability::Eligible) && checked(row, choice)
        });
        if let Some(error) = &view.error {
            label.push_str(&format!(" · switch failed ({error})"));
        } else if !usable {
            label.push_str(" · no usable GPU selected");
        } else if matches!(view.active.as_deref(), Some([])) {
            label.push_str(" · applies when the engine next starts");
        } else if view.pending.is_some() || changed {
            label.push_str(" · applies when the engine is next idle");
        }
        label
    }

    fn save_note(&self, rows: &[GpuRow]) -> String {
        match &self.choice {
            GpuDraft::All => {
                "Will save as all GPUs, so a GPU added later joins automatically.".into()
            }
            GpuDraft::Listed(_) | GpuDraft::Budgets(_) => {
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

    pub(super) fn page(&self, allocation: bool, reserve: u8) -> ListPage {
        let mut page = ListPage {
            title: TITLE.into(),
            context: Vec::new(),
            options: Vec::new(),
            note: None,
        };
        match &self.inventory {
            Inventory::Reading(_) => page.context.push("Reading GPUs…".into()),
            Inventory::Failed(error) => {
                let command = if allocation { "/model" } else { "/settings" };
                page.context.push(format!(
                    "Could not read GPUs ({error}). Reopen {command} to retry."
                ));
            }
            Inventory::Ready(view) => {
                page.context.push(
                    "Set each card’s VRAM limit. 0% disables it. Changes apply when idle.".into(),
                );
                page.context
                    .push("←/→ adjust by 5% · −/+ by 1% · click or drag a slider".into());
                page.context.push(match view.active.as_deref() {
                    None => "Engine status unavailable.".into(),
                    Some([]) => "The engine is stopped. Limits apply on its next start.".into(),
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
                    let value = percent(row, &self.choice);
                    let on = value > 0;
                    let text = match &row.availability {
                        GpuAvailability::Ineligible(reason) if on => format!(
                            "{} · {value}% · {} — cannot run the model ({reason}). Space removes it",
                            row.label, row.description
                        ),
                        GpuAvailability::Ineligible(reason) => {
                            format!(
                                "{} · {} — cannot run the model ({reason})",
                                row.label, row.description
                            )
                        }
                        GpuAvailability::Missing if on => {
                            format!("{} · {value}% — not present. Space removes it", row.label)
                        }
                        GpuAvailability::Missing => format!("{} — not present", row.label),
                        GpuAvailability::Eligible => control(row, value, reserve),
                    };
                    checkbox(&text, on)
                }));
                page.note = self.estimate.as_ref().map(|estimate| {
                    if self.edited && !allocation {
                        format!("{} {}", self.save_note(&view.rows), estimate.note)
                    } else {
                        estimate.note.clone()
                    }
                });
            }
        }
        let last = match (allocation, self.edited) {
            (false, _) => "Back to settings",
            (true, false) => "Back to model",
            (true, true) => "Save GPU allocation",
        };
        page.options.push(last.into());
        page
    }

    // Derive hit targets from the actual visible cells. On a narrow terminal
    // the slider may wrap, so only a complete track accepts clicks.
    pub(super) fn locate_sliders(&mut self, rows: &[Line<'_>], hits: &[(usize, usize)]) {
        self.sliders.clear();
        let Inventory::Ready(view) = &self.inventory else {
            return;
        };
        for &(y, index) in hits {
            let Some(row) = view.rows.get(index) else {
                continue;
            };
            if !matches!(row.availability, GpuAvailability::Eligible) {
                continue;
            }
            let text = rows[y].to_string();
            let track = slider(percent(row, &self.choice));
            if let Some((prefix, _)) = text.split_once(&track) {
                self.sliders.push(Slider {
                    index,
                    y,
                    left: prefix.width(),
                });
            }
        }
    }
}

impl Modal {
    pub(in crate::app) fn open_allocation(&mut self) -> bool {
        if self.gpus.is_none() {
            return false;
        }
        self.allocation = true;
        self.open_gpus();
        true
    }

    pub(super) fn apply_allocation(&mut self) -> Effect {
        let panel = self.gpu_panel();
        if !panel.edited || self.original.gpus.as_ref() == Some(&panel.choice) {
            return Effect::Close;
        }
        self.draft.gpus = Some(panel.choice.clone());
        self.save();
        Effect::Stay
    }

    pub(super) fn gpu_panel(&self) -> &Panel {
        self.gpus.as_ref().expect("GPU page needs a managed engine")
    }

    pub(super) fn gpu_label(&self) -> String {
        self.gpu_panel().label(
            self.draft.gpus.as_ref().expect("GPU draft"),
            self.draft.gpus != self.original.gpus,
        )
    }

    pub(super) fn poll_gpus(&mut self) -> bool {
        let Some(panel) = self.gpus.as_mut() else {
            return false;
        };
        if let Some(pricing) = &mut panel.pricing {
            panel.estimate = Some(match pricing.try_recv() {
                Ok(estimate) => estimate,
                Err(oneshot::error::TryRecvError::Empty) => return false,
                Err(oneshot::error::TryRecvError::Closed) => GpuCapacity {
                    note: "Remote estimate unavailable.".into(),
                },
            });
            panel.pricing = None;
            return true;
        }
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
        panel.sliders.clear();
        panel.dragging = None;
        panel.refresh(self.draft.model_alias.as_deref().unwrap_or_default());
        self.show(Mode::Gpus);
    }

    pub(super) fn click_gpu(&mut self, column: u16, row: u16) -> bool {
        self.release_gpu();
        if self.result.is_some() || !matches!(self.mode, Mode::Gpus) {
            return false;
        }
        let Ok(relative) = usize::try_from(i64::from(row) - self.body_origin) else {
            return false;
        };
        let panel = self.gpus.as_mut().expect("GPU page");
        let Some(&slider) = panel
            .sliders
            .iter()
            .find(|s| s.y == relative && (s.left..=s.left + STEPS).contains(&usize::from(column)))
        else {
            return false;
        };
        panel.dragging = Some(slider);
        self.drag_gpu(column)
    }

    pub(in crate::app) fn release_gpu(&mut self) {
        if let Some(panel) = &mut self.gpus {
            panel.dragging = None;
        }
    }

    pub(in crate::app) fn drag_gpu(&mut self, column: u16) -> bool {
        if self.result.is_some() || !matches!(self.mode, Mode::Gpus) {
            return false;
        }
        let Some(slider) = self.gpu_panel().dragging else {
            return false;
        };
        self.error = None;
        self.selected = slider.index;
        self.update_gpu(|_| slider.percent(column))
    }

    pub(super) fn adjust_gpu(&mut self, key: KeyEvent) -> bool {
        if !KeyModifiers::SHIFT.contains(key.modifiers) {
            return false;
        }
        let step = match key.code {
            KeyCode::Left => -(STEP as i8),
            KeyCode::Right => STEP as i8,
            KeyCode::Char('-') => -1,
            KeyCode::Char('+') => 1,
            _ => return false,
        };
        self.update_gpu(|value| value.saturating_add_signed(step).min(100))
    }

    pub(super) fn toggle_gpu(&mut self) -> bool {
        self.update_gpu(|value| if value == 0 { 100 } else { 0 })
    }

    fn update_gpu(&mut self, adjust: impl FnOnce(u8) -> u8) -> bool {
        let panel = self.gpus.as_mut().expect("GPU page");
        let Inventory::Ready(view) = &panel.inventory else {
            return false;
        };
        let Some(row) = view.rows.get(self.selected) else {
            return false;
        };
        let current = percent(row, &panel.choice);
        let value = adjust(current);
        if value == current && matches!(row.availability, GpuAvailability::Eligible) {
            return true;
        }
        let result = change(
            &view.rows,
            &panel.choice,
            self.selected,
            value,
            matches!(self.original.gpus, Some(GpuDraft::All)),
        )
        .and_then(|choice| {
            let mut draft = self.draft.clone();
            draft.gpus = Some(choice.clone());
            self.session.validate(&draft)?;
            Ok(choice)
        });
        match result {
            Ok(choice) => {
                panel.choice = choice;
                panel.edited = true;
                if let Some(job) = self.session.estimate_gpus(&panel.choice) {
                    panel.reprice(job);
                } else {
                    panel.refresh(self.draft.model_alias.as_deref().unwrap_or_default());
                }
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    pub(super) fn leave_gpus(&mut self) {
        let panel = self.gpu_panel();
        if panel.edited {
            self.draft.gpus = Some(panel.choice.clone());
        }
        self.show(Mode::Main);
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[tokio::test]
    async fn a_new_slider_position_cancels_the_old_remote_estimate() {
        let mut panel = Panel::new(GpuDraft::All, Box::pin(async { Err("offline".into()) }));
        let (mut old, stale) = oneshot::channel::<GpuCapacity>();
        panel.reprice(Box::pin(async move { stale.await.unwrap() }));
        panel.reprice(Box::pin(async {
            GpuCapacity {
                note: "1 × 128K".into(),
            }
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            old.closed().await;
            assert_eq!(
                panel.pricing.take().unwrap().await.unwrap().note,
                "1 × 128K"
            );
        })
        .await
        .unwrap();
    }
}
