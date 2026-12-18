//! `store`: the journal queries behind chat cards, statistics and the tree
//! view, and the commit of one node.

use super::{Case, Context, Throughput, timed};
use crate::{Error, synth::Profile};
use quip_runtime::now_ms;
use quip_store::{BlobStore, MailView, Store};
use quip_types::{
    Command, CommandRequest, CommandResult, ContentBlock, Message, NodeId, NodePayload, Role,
    SessionShellActivity,
};
use std::hint::black_box;

/// Entries in one page of the tree view.
const TREE_PAGE: u32 = 100;

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let mut cases = Vec::new();
    for (name, profile) in [("small", Profile::Small), ("long", Profile::Long)] {
        let fixture = context.fixture(profile)?;
        let session = fixture.manifest.target.session_id;
        let store = Store::open(
            context
                .state(&fixture, &format!("store-card-{name}"))?
                .join("journal.sqlite3"),
        )?;
        cases.push(Case::new(
            format!("session_card/{name}"),
            Some(Throughput::Elements(1)),
            move |iterations| {
                timed(iterations, || {
                    black_box(store.session_card(session).expect("session_card"));
                })
            },
        ));
    }

    // Match the saved picker's goal and mail probes on an idle chat. The
    // standalone session_card cases above deliberately skip both.
    let fixture = context.fixture(Profile::Small)?;
    let session = fixture.manifest.target.session_id;
    let picker = Store::open(
        context
            .state(&fixture, "store-picker")?
            .join("journal.sqlite3"),
    )?;
    let now = now_ms();
    let (card, goal) = picker.picker_card(session, MailView::STOPPED, now)?;
    assert!(card.active_run.is_none() && card.agent.is_none() && card.mail.is_none());
    assert!(
        goal.is_none()
            && card.background.is_empty()
            && card.shell != Some(SessionShellActivity::Running)
    );
    cases.push(Case::new(
        "picker_card/small",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                let _ = black_box(
                    picker
                        .picker_card(session, MailView::STOPPED, now)
                        .expect("picker_card"),
                );
            })
        },
    ));

    let fixture = context.fixture(Profile::Long)?;
    let target = fixture.manifest.target.clone();
    let state = context.state(&fixture, "store-long")?;
    drop(fixture);
    let blobs = BlobStore::open(state.join("blobs"))?;
    let store = Store::open(state.join("journal.sqlite3"))?;
    let session = target.session_id;
    let stats = Store::open(state.join("journal.sqlite3"))?;
    cases.push(Case::new(
        "session_stats/long",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                black_box(stats.session_stats(session, &blobs).expect("session_stats"));
            })
        },
    ));

    // The deepest page of the tree view: the cursor of the last page there
    // is, found by paging from the newest entry.
    let mut after = None;
    while let Some(next) = store.read_session_tree(session, after, TREE_PAGE)?.next {
        after = Some(next);
    }
    let entries = store
        .read_session_tree(session, after, TREE_PAGE)?
        .entries
        .len() as u64;
    cases.push(Case::new(
        "read_session_tree/long_deep_page",
        Some(Throughput::Elements(entries)),
        move |iterations| {
            timed(iterations, || {
                black_box(
                    store
                        .read_session_tree(session, after, TREE_PAGE)
                        .expect("read_session_tree"),
                );
            })
        },
    ));

    // One user message committed at the head of the target branch, as each
    // turn commits its prompt.
    let mut store = Store::open(state.join("journal.sqlite3"))?;
    let branch = store.get_branch(target.branch_id)?;
    let mut revision = branch.context_revision;
    cases.push(Case::new(
        "append_node",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                let outcome = store
                    .execute(
                        &CommandRequest::new(Command::AppendNode {
                            session_id: session,
                            branch_id: target.branch_id,
                            expected_revision: revision,
                            id: NodeId::new(),
                            payload: NodePayload::Message(Message {
                                role: Role::User,
                                content: vec![ContentBlock::text(
                                    "Check the renderer against the new parser output.",
                                )],
                                tool_call_id: None,
                                model: None,
                                usage: None,
                            }),
                            lease: None,
                            consume_mail: None,
                        }),
                        now_ms(),
                    )
                    .expect("AppendNode");
                let CommandResult::Node { branch, .. } = outcome.result else {
                    panic!("AppendNode answered {:?}", outcome.result);
                };
                revision = branch.context_revision;
            })
        },
    ));
    Ok(cases)
}
