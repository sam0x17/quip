use super::*;
use crate::capacity::{elastic::Layout, plan::MINIMUM_CONTEXT};

#[tokio::test]
async fn overlap_preflight_prices_the_verified_split_while_production_owns_the_lease() {
    let root = tempfile::tempdir().unwrap();
    let (plan, _) = two_gpu_plan(root.path(), two_rtx_4090s());
    let directory = private(plan.state_dir.join("managed-llama"));
    let _production = llama::engine_lease(&directory).unwrap();
    let (target, inventory) = plan.probe_target().await.unwrap();
    let cards = inventory.reading.unwrap();
    assert!(plan.overlap_binding(&target, &cards).is_err());
    linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
    let binding = plan.overlap_binding(&target, &cards).unwrap();
    let trial = binding.target("first");
    assert_eq!(trial.run_id, "first");
    assert_eq!(trial.backend_window, MINIMUM_CONTEXT);
    assert_eq!(trial.physical_tokens(), Some(65_536));
    assert_eq!(
        trial.shape,
        LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap()
    );
    let set = cards.facts();
    let layout =
        llama::GpuLayout::for_worker(plan.catalog, plan.tier.files, &set, trial.shape).unwrap();
    let reviewed = llama::reviewed_primary_digest(
        plan.catalog.id,
        plan.tier.files,
        &layout,
        trial.shape,
        (32_768, 4_096),
        &set.used,
        cards.selection.shared_driver().unwrap(),
    )
    .unwrap();
    assert_eq!(trial.primary_digest, reviewed);
    assert_eq!(plan.overlap_binding(&target, &cards).unwrap(), binding);

    // The cap can change without moving a single layer. This is still a
    // different allocation, even if the primary digest remains the same.
    let capped = plan.with_gpu_choice(GpuChoiceReader::new(None, GpuChoice::AllCapped(94)));
    assert!(capped.overlap_binding(&target, &cards).is_err());
    let (target, inventory) = capped.probe_target().await.unwrap();
    let changed = capped
        .overlap_binding(&target, &inventory.reading.unwrap())
        .unwrap();
    let next = changed.target("next");
    assert_eq!(trial.primary_digest, next.primary_digest);
    assert_ne!(trial.allocation_digest, next.allocation_digest);
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), 1);
}

#[tokio::test]
async fn overlap_rejects_a_stale_profile_unqualified_devices_and_unsafe_pins() {
    let root = tempfile::tempdir().unwrap();
    let (mut plan, store) = two_gpu_plan(root.path(), two_rtx_4090s());
    let mut saved = store.load().unwrap().settings;
    assert!(plan.matches_overlap_settings(&saved));
    let ExecutionSettings::ManagedLlamaCpp(model) = &mut saved.execution else {
        unreachable!();
    };
    model.output_tokens = Some(512);
    assert!(!plan.matches_overlap_settings(&saved));
    linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
    let (target, inventory) = plan.probe_target().await.unwrap();
    let mut cards = inventory.reading.as_deref().unwrap().clone();
    let mut stale = target.clone();
    stale.profile.host.push('0');
    assert!(plan.overlap_binding(&stale, &cards).is_err());
    cards.selection.used.swap(0, 1);
    assert!(plan.overlap_binding(&target, &cards).is_err());
    cards.selection.used.swap(0, 1);
    cards.selection.used[0].unqualified = true;
    assert!(plan.overlap_binding(&target, &cards).is_err());
    cards.selection.used[0].unqualified = false;
    plan.managed.output_tokens = Some(512);
    assert!(plan.overlap_binding(&target, &cards).is_err());
    plan.managed.output_tokens = None;
    plan.settings.capacity.allow_partial_offload = true;
    let (partial, _) = plan.probe_target().await.unwrap();
    assert!(plan.overlap_binding(&partial, &cards).is_err());
}
