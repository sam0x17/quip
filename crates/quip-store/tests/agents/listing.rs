use super::*;
use quip_store::record_bytes_read;

fn marker(child: &AgentRecord) -> (AgentId, Revision) {
    (child.id, child.revision)
}

#[test]
fn only_finished_direct_children_can_be_hidden_and_history_survives() {
    let mut f = Fixture::new();
    let root = f.root;
    let parent = f.spawn(root);
    let nested = f.spawn(parent.id);
    f.operation(
        AgentActor::Controller,
        &change(&nested, AgentState::Complete),
    )
    .unwrap();
    for state in [
        AgentState::Complete,
        AgentState::Failed,
        AgentState::Cancelled,
        AgentState::Paused,
        AgentState::Waiting,
        AgentState::Running,
    ] {
        let child = f.spawn(root);
        f.operation(AgentActor::Controller, &change(&child, state))
            .unwrap();
    }
    let history = f.store.list_agents(root, None, 10).unwrap();
    let (finished, visible): (Vec<_>, Vec<_>) = history
        .iter()
        .cloned()
        .partition(|agent| agent.state.is_terminal());
    assert_eq!(finished.len(), 3);
    let last = f.store.last_event_sequence().unwrap();
    assert_eq!(
        f.store.clearable_agents(root).unwrap(),
        finished.iter().map(marker).collect::<Vec<_>>()
    );
    assert_eq!(
        f.store.clearable_agents(parent.id).unwrap(),
        [marker(&f.store.get_agent(nested.id).unwrap())]
    );
    // Even supplied markers for current pending, running, paused and waiting
    // assignments cannot remove them from the parent's view.
    let all: Vec<_> = history.iter().map(marker).collect();
    assert_eq!(
        f.store.listed_agents(root, None, 10, &all).unwrap(),
        visible
    );
    f.reopen();
    assert_eq!(f.store.last_event_sequence().unwrap(), last);
    assert_eq!(f.store.list_agents(root, None, 10).unwrap(), history);
    assert_eq!(f.store.listed_agents(root, None, 10, &[]).unwrap(), history);
    assert_eq!(f.store.agent_list_page(root, None, 10).unwrap().len(), 7);
}

#[test]
fn a_new_assignment_stays_visible_after_it_finishes_again() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    f.operation(AgentActor::Controller, &change(&child, AgentState::Failed))
        .unwrap();
    let cleared = f.store.clearable_agents(root).unwrap();
    assert!(
        f.store
            .listed_agents(root, None, 1, &cleared)
            .unwrap()
            .is_empty()
    );
    f.operation(
        AgentActor::User,
        &send(root, child.id, MailKind::Redirect, None, "Try again."),
    )
    .unwrap();
    let reopened = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&reopened, AgentState::Complete),
    )
    .unwrap();
    let current = f.store.get_agent(child.id).unwrap();
    assert_eq!(
        f.store.listed_agents(root, None, 1, &cleared).unwrap(),
        [current]
    );
}

#[test]
fn hidden_records_use_neither_page_slots_nor_bytes() {
    let mut f = Fixture::new();
    let root = f.root;
    for _ in 0..5 {
        let child = f.spawn(root);
        f.operation(AgentActor::User, &change(&child, AgentState::Cancelled))
            .unwrap();
    }
    // Make each record a little over a third of a page in this fixture.
    rusqlite::Connection::open(&f.path)
        .unwrap()
        .execute(
            "UPDATE agents SET record=json_set(record, '$.objective', ?1)",
            ["x".repeat(MAX_PAGE_BYTES / 3)],
        )
        .unwrap();
    let before = record_bytes_read();
    let keys = f.store.clearable_agents(root).unwrap();
    assert_eq!(keys.len(), 5);
    assert!(record_bytes_read().wrapping_sub(before) < 4096);
    let cleared = [keys[2], (AgentId::new(), keys[1].1), keys[0]];
    let before = record_bytes_read();
    let page = f.store.listed_agents(root, None, 2, &cleared).unwrap();
    assert_eq!(
        page.iter().map(marker).collect::<Vec<_>>(),
        [keys[1], keys[3]]
    );
    assert!(record_bytes_read().wrapping_sub(before) < MAX_PAGE_BYTES as u64);
    assert_eq!(
        f.store.listed_agents(root, None, 5, &cleared).unwrap(),
        page
    );
    let next = f
        .store
        .listed_agents(root, Some(page[1].id), 2, &cleared)
        .unwrap();
    assert_eq!(next.iter().map(marker).collect::<Vec<_>>(), [keys[4]]);
}

#[test]
fn the_parent_and_bounds_are_checked_without_activating_the_schema() {
    let f = Fixture::new();
    let root = f.root;
    let missing = SessionId::new();
    let marks = vec![(missing, 1); Store::MAX_CLEARED_AGENTS];
    assert!(f.store.clearable_agents(root).unwrap().is_empty());
    assert!(
        f.store
            .listed_agents(root, None, 1, &marks)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        f.store.clearable_agents(missing),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        f.store.listed_agents(missing, None, 1, &marks),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        f.store
            .listed_agents(root, None, MAX_QUERY_ITEMS + 1, &marks),
        Err(StoreError::Invalid(_))
    ));
    let mut too_many = marks;
    too_many.push((missing, 2));
    assert!(matches!(
        f.store.listed_agents(root, None, 1, &too_many),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(version(&f), 1);
}
