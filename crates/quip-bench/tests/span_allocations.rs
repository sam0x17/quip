//! The executor's span hooks (`quip_agent::perf`) allocate nothing while no
//! sink is installed (performance design 4.11 and 8): an untraced daemon
//! pays a load and a branch per hook. This binary counts every allocation
//! and installs no sink; it holds this one test, so the count is the
//! hooks' own.

use quip_agent::perf::{self, Handoff, Kind};
use std::alloc::System;

#[global_allocator]
static ALLOCATOR: cap::Cap<System> = cap::Cap::new(System, usize::MAX);

/// Every hook the executor calls, as it calls them.
async fn hooks() {
    let outcome = perf::run(Kind::Run, || async {
        let mut generate = perf::span(Kind::Generate);
        assert!(!generate.is_recorded());
        let stream = generate.send(|| async { 3 }).await;
        generate.opened();
        let event = generate.poll(|| async { stream }).await;
        generate.event(event);
        generate.preview(|| ());
        generate.items(stream);
        generate.bytes(stream);
        generate.finish();
        perf::time(Kind::ContextCosts, || ());
        perf::timed(Kind::Commit, || async { Ok::<_, ()>(()) }).await?;
        perf::span(Kind::RetryWait).end(false);
        drop(perf::span(Kind::Admission));
        Handoff::current()
            .scope(|| perf::timed(Kind::ToolSettle, || async { Err::<(), _>(()) }))
            .await
    })
    .await;
    assert_eq!(outcome, Err(()));
}

#[test]
fn span_hooks_allocate_nothing_without_a_sink() {
    assert!(!perf::installed());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    // Another thread of the test harness may allocate meanwhile, which
    // only adds; the hooks allocate on every pass if they allocate at all.
    let counts: Vec<usize> = (0..3)
        .map(|_| {
            runtime.block_on(async {
                let before = ALLOCATOR.total_allocated();
                for _ in 0..1_000 {
                    hooks().await;
                }
                ALLOCATOR.total_allocated() - before
            })
        })
        .collect();
    assert!(counts.contains(&0), "bytes allocated per pass: {counts:?}");
}
