//! Read-only, last-known settings for status. Neither a driver query nor
//! a settings read runs here, even when the engine is stopped.

use super::{DetectedGpus, GpuChoice, GpuChoiceReader, LaunchedGpus, ManagedLlamaPlan};
use crate::capacity::{
    HostFact,
    host::choice::{gpu_status_id, lowercase_uuid},
};
use quip_types::GpuBudget;
use std::collections::BTreeSet;

impl ManagedLlamaPlan {
    pub(in crate::engine) fn gpu_budgets(&self, live: Option<&LaunchedGpus>) -> Vec<GpuBudget> {
        self.gpu_choice.budgets(live)
    }
}

impl GpuChoiceReader {
    fn budgets(&self, live: Option<&LaunchedGpus>) -> Vec<GpuBudget> {
        // The reader may be doing I/O. Never hold up an interrupt on
        // behalf of a monitor. Another sample will follow.
        let Ok(last) = self.last.try_lock() else {
            return Vec::new();
        };
        let choice = last.0.clone();
        drop(last);
        let cached = self
            .inventory
            .try_lock()
            .ok()
            .and_then(|cache| cache.clone());
        let inventory = cached
            .as_deref()
            .or_else(|| live?.snapshot.as_ref()?.reading.as_deref());
        rows(&choice, inventory, live)
    }
}

fn rows(
    choice: &GpuChoice,
    inventory: Option<&DetectedGpus>,
    live: Option<&LaunchedGpus>,
) -> Vec<GpuBudget> {
    // Use raw inventory. A selected device may already have been capped.
    let devices = inventory.map_or(&[][..], |read| read.devices.as_slice());
    let mut ids: BTreeSet<_> = devices
        .iter()
        .map(|card| lowercase_uuid(&card.uuid))
        .collect();
    ids.extend(choice.chosen().into_iter().flatten().map(lowercase_uuid));
    if let Some(live) = live {
        ids.extend(live.used.iter().map(|id| lowercase_uuid(id)));
    }
    ids.into_iter()
        .map(|id| {
            let mut matching = devices.iter().filter(|d| d.uuid.eq_ignore_ascii_case(&id));
            let total = matching
                .next()
                .filter(|_| matching.next().is_none())
                .and_then(|device| device.memory_total_mib)
                .filter(|&size| size > 0);
            let mut details = inventory
                .and_then(|read| read.details.as_deref())
                .unwrap_or_default()
                .iter()
                .filter(|d| d.uuid.eq_ignore_ascii_case(&id));
            let index = details
                .next()
                .filter(|_| details.next().is_none())
                .and_then(|d| d.index);
            let percent = choice.percent(&id);
            let budget_mib = match percent {
                0 => Some(0),
                100 => total,
                _ => total.and_then(|mib| choice.limit_mib(&id, Some(mib))),
            };
            let launched_percent = live
                .filter(|launch| {
                    launch
                        .used
                        .iter()
                        .any(|uuid| uuid.eq_ignore_ascii_case(&id))
                })
                .map(|launch| launch.choice.percent(&id));
            GpuBudget {
                device_id: gpu_status_id(&id),
                label: HostFact::gpu_label(index, &id),
                cached_total_mib: total,
                percent,
                budget_mib,
                launched_percent,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::host::{
        LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, THIRD, device, indexed},
    };
    use std::sync::Arc;

    fn cards() -> DetectedGpus {
        let devices = [SECOND, FIRST]
            .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_565, "595.91.07"))
            .to_vec();
        let details = vec![indexed(FIRST, 1), indexed(SECOND, 0)];
        DetectedGpus {
            selection: LLAMA_GPU.select_all(
                &devices,
                Some(&details),
                Default::default(),
                &GpuChoice::All,
            ),
            devices,
            details: Some(details),
            choice: GpuChoice::All,
        }
    }

    #[test]
    fn placement_checks_effective_limits_even_if_the_selection_format_changes() {
        let used = [FIRST.to_owned(), SECOND.to_owned()];
        let same = GpuChoice::listed(&used);
        let allows = |choice, original| {
            GpuChoiceReader::new(None, choice).permits_placement(&used, &original)
        };
        assert!(allows(same.clone(), GpuChoice::All));
        assert!(allows(
            same.with_reserve(20),
            GpuChoice::All.with_reserve(20)
        ));
        assert!(allows(GpuChoice::All, same.with_reserve(20)));
        assert!(!allows(
            same.with_reserve(25),
            GpuChoice::All.with_reserve(20)
        ));
        assert!(!allows(GpuChoice::listed([FIRST]), GpuChoice::All));
    }

    #[test]
    fn budgets_use_physical_totals_and_keep_a_pending_change_separate() {
        let mut cards = cards();
        let live = LaunchedGpus::selected(&cards);
        cards.selection.used[0].device.memory_total_mib = Some(12_000);
        let reader = GpuChoiceReader::new(
            None,
            GpuChoice::budgets([(FIRST.into(), 75), (THIRD.into(), 25)].into()),
        );
        *reader.inventory.lock().unwrap() = Some(Arc::new(cards));
        let budgets = reader.budgets(Some(&live));
        assert_eq!(budgets.len(), 3);
        assert_eq!(
            budgets[0].device_id,
            gpu_status_id(&FIRST.to_ascii_uppercase())
        );
        assert!(budgets[0].label.starts_with("GPU 1 "));
        assert_eq!(budgets[0].cached_total_mib, Some(24_565));
        assert_eq!(budgets[0].percent, 75);
        assert_eq!(budgets[0].budget_mib, Some(18_423));
        assert_eq!(budgets[0].launched_percent, Some(100));
        assert_eq!(budgets[1].percent, 0);
        assert_eq!(budgets[1].budget_mib, Some(0));
        assert_eq!(budgets[1].launched_percent, Some(100));
        assert_eq!(budgets[2].percent, 25);
        assert_eq!(budgets[2].budget_mib, None);
        assert_eq!(budgets[2].launched_percent, None);
        assert!(!serde_json::to_string(&budgets).unwrap().contains(FIRST));
        let stopped = reader.budgets(None);
        assert!(stopped.iter().all(|b| b.launched_percent.is_none()));
        let _busy = reader.last.lock().unwrap();
        assert!(reader.budgets(None).is_empty());
    }

    #[test]
    fn no_hardware_read_is_needed_for_an_unknown_or_missing_card() {
        let reader = GpuChoiceReader::new(None, GpuChoice::All);
        assert!(reader.budgets(None).is_empty());
        let mut cards = cards();
        cards.devices[0].memory_total_mib = None;
        let budgets = rows(&GpuChoice::All, Some(&cards), None);
        assert_eq!(budgets[0].budget_mib, Some(24_565));
        assert_eq!(budgets[1].budget_mib, None);
        let listed = rows(&GpuChoice::listed([FIRST]), None, None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].percent, 100);
        assert_eq!(listed[0].budget_mib, None);
    }
}
