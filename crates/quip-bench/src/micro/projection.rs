//! `projection`: loading and preparing a turn's context.

use super::{Case, Context, Throughput, current_thread, timed, timed_async};
use crate::{
    Error,
    synth::{self, DEFAULT_SEED, MemorySink, Profile},
};
use quip_agent::{
    bridge::{RequestOptions, prepare_request},
    context::{LocalEstimator, project_native},
    executor::{ImageSizes, Journal, context_costs, load_context},
};
use quip_models::{ProviderProfile, vision::ImageTokenProfile};
use quip_store::BlobStore;
use quip_types::{ContentBlock, ConversationNode, MAX_QUERY_ITEMS};
use std::{hint::black_box, rc::Rc, sync::Arc};

/// The profile of a daemon serving an endpoint Quip does not manage.
pub(super) fn profile() -> ProviderProfile {
    ProviderProfile {
        image_tokens: ImageTokenProfile::Qwen4Conservative,
        ..ProviderProfile::qwen_omlx(synth::session::MODEL)
    }
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let runtime = Rc::new(current_thread()?);
    let options = Arc::new(RequestOptions::default());
    let mut cases = Vec::new();
    let mut long_active = None;
    for (name, profile) in [
        ("medium", Profile::Medium),
        ("long-active", Profile::LongActive),
    ] {
        let fixture = context.fixture(profile)?;
        let state = context.state(&fixture, &format!("projection-{name}"))?;
        let (journal, _thread) = quip_runtime::bench::journal(&state.join("journal.sqlite3"))?;
        let branch = fixture.manifest.target.branch_id;
        let loaded = runtime
            .block_on(load_context(journal.as_ref(), branch, &options))
            .map_err(|error| Error::Fixture(format!("{name}: {error}")))?;
        let messages = loaded.projection.messages.len() as u64;
        let (load, load_options, load_runtime) =
            (journal.clone(), options.clone(), runtime.clone());
        cases.push(Case::new(
            format!("load_context/{name}"),
            Some(Throughput::Elements(messages)),
            move |iterations| {
                timed_async(&load_runtime, iterations, async || {
                    black_box(
                        load_context(load.as_ref(), branch, &load_options)
                            .await
                            .expect("load_context"),
                    );
                })
            },
        ));
        if profile == Profile::LongActive {
            long_active = Some((journal, branch, loaded.projection, state));
        }
    }
    let (journal, branch, projection, state) = long_active.expect("long-active was loaded");
    let blobs = BlobStore::open(state.join("blobs"))?;

    // Ten model requests of one turn each load the context again.
    let (repeat, repeat_options, repeat_runtime) =
        (journal.clone(), options.clone(), runtime.clone());
    cases.push(Case::new(
        "load_context_repeat/10_steps",
        Some(Throughput::Elements(10 * projection.messages.len() as u64)),
        move |iterations| {
            timed_async(&repeat_runtime, iterations, async || {
                for _ in 0..10 {
                    black_box(
                        load_context(repeat.as_ref(), branch, &repeat_options)
                            .await
                            .expect("load_context"),
                    );
                }
            })
        },
    ));

    // The same history projected from memory, without the journal.
    let mut memory = MemorySink::new();
    let target = synth::generate(
        context.scale().pick(Profile::Tail, Profile::LongActive),
        DEFAULT_SEED,
        &mut memory,
    )?
    .target;
    let nodes: Vec<ConversationNode> = memory
        .path(target.session_id)
        .into_iter()
        .cloned()
        .collect();
    drop(memory);
    cases.push(Case::new(
        "project_native/long-active",
        Some(Throughput::Elements(nodes.len() as u64)),
        move |iterations| {
            timed(iterations, || {
                black_box(project_native(&nodes).expect("project_native"));
            })
        },
    ));

    // Every image header read again, as at the start of a run.
    let images = projection
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, ContentBlock::Image { .. }))
        .count() as u64;
    let projection = Rc::new(projection);
    let blobs = Rc::new(blobs);
    let (costs_projection, costs_blobs) = (projection.clone(), blobs.clone());
    // A local chat's estimator, as the executor sizes a local route.
    let estimator = LocalEstimator::new(options.replay_thinking);
    cases.push(Case::new(
        "context_costs/images_12",
        Some(Throughput::Elements(images)),
        move |iterations| {
            timed(iterations, || {
                black_box(context_costs(
                    &costs_projection,
                    &costs_blobs,
                    ImageTokenProfile::Qwen4Conservative,
                    &estimator,
                    &mut ImageSizes::default(),
                ));
            })
        },
    ));

    let request = prepare_request(&projection, &blobs, &options)
        .map_err(|error| Error::Fixture(format!("long-active: {error}")))?;
    let profile = profile();
    let body = quip_models::bench::request_body(&request, &profile)
        .map_err(|error| Error::Fixture(format!("long-active: {error}")))?;
    cases.push(Case::new(
        "request_body/long-active",
        Some(Throughput::Bytes(body.len() as u64)),
        move |iterations| {
            timed(iterations, || {
                black_box(
                    quip_models::bench::request_body(&request, &profile).expect("request_body"),
                );
            })
        },
    ));

    // The whole original branch of `long`, newest first, page by page.
    let fixture = context.fixture(Profile::Long)?;
    let state = context.state(&fixture, "projection-walk")?;
    let (walk, _thread) = quip_runtime::bench::journal(&state.join("journal.sqlite3"))?;
    let branch = fixture.manifest.target.branch_id;
    let nodes = runtime.block_on(read_to_root(walk.as_ref(), branch));
    cases.push(Case::new(
        "read_branch_walk/long",
        Some(Throughput::Elements(nodes)),
        move |iterations| {
            timed_async(&runtime, iterations, async || {
                black_box(read_to_root(walk.as_ref(), branch).await);
            })
        },
    ));
    Ok(cases)
}

/// Reads a branch from its head to the root in pages, as `load_context`
/// does when no checkpoint stops it, and returns the nodes read.
async fn read_to_root(journal: &dyn Journal, branch: quip_types::BranchId) -> u64 {
    let mut before = None;
    let mut nodes = 0;
    loop {
        let page = journal
            .read_branch(branch, before, MAX_QUERY_ITEMS)
            .await
            .expect("read_branch");
        let Some(last) = page.last() else {
            return nodes;
        };
        before = Some(last.id);
        nodes += page.len() as u64;
    }
}
