use super::*;
use crate::execution::tests::Fixture;
use std::{ffi::OsString, time::Duration};
use tokio::time::timeout;

/// A chat whose directory is `name` under the fixture, with a goal that
/// blocked on that directory going missing.
async fn blocked_goal(fixture: &mut Fixture, name: &str) -> (std::path::PathBuf, GoalView) {
    let directory = fixture.directory.path().join(name);
    std::fs::create_dir(&directory).unwrap();
    let environment = fixture
        .supervisor
        .environments
        .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
        .unwrap();
    let CommandResult::Session(session) = fixture
        .command(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: directory.to_str().unwrap().into(),
            name: "binding recheck".into(),
            environment: Some(environment),
            tools: None,
        })
        .await
    else {
        panic!("expected a chat");
    };
    std::fs::remove_dir(&directory).unwrap();
    let creation = CommandId::new();
    fixture
        .supervisor
        .control_goal(GoalRequest {
            id: creation,
            session_id: session.id,
            command: GoalUserCommand::Create {
                spec: GoalSpec {
                    objective: "Check the directory.".into(),
                    criteria: vec!["Name every file.".into()],
                },
            },
        })
        .await
        .unwrap();
    fixture.supervisor.schedule_goals().await.unwrap();
    let view = goal(fixture, session.id).await;
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Blocked);
    assert!(view.reason.as_ref().unwrap().contains("DependencyId(2)"));
    assert_eq!(view.record.id, GoalId(creation.0));
    (directory, view)
}

async fn goal(fixture: &Fixture, session: SessionId) -> GoalView {
    let blobs = fixture.supervisor.blobs.clone();
    fixture
        .journal
        .call(move |store| super::goals::get_goal(store, &blobs, session, None))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_goal_blocked_on_its_directory_runs_again_once_a_later_check_finds_it() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let (directory, blocked) = blocked_goal(&mut fixture, "mounted").await;
        let session = blocked.record.session_id;
        // The block arms a check in 30 seconds, which the goal scheduler
        // wakes for.
        let due = fixture.supervisor.binding_recheck_at.unwrap();
        let now = crate::now_ms();
        assert!(due > now && due <= now + BINDING_RECHECK_MS, "{due} {now}");
        assert_eq!(fixture.supervisor.goal_deadline(), Some(due));

        // While the directory is still missing, the check writes nothing and
        // looks again later.
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(goal(&fixture, session).await.record, blocked.record);
        let again = fixture.supervisor.binding_recheck_at.unwrap();
        assert!(again > crate::now_ms());

        // Once it is back, as on a remounted volume, the goal is ready again
        // without the user, and no check stays armed.
        std::fs::create_dir(&directory).unwrap();
        fixture.supervisor.recheck_binding_blocks().await;
        let ready = goal(&fixture, session).await;
        assert_eq!(ready.record.checkpoint.status, GoalStatusKind::Running);
        assert!(ready.record.checkpoint.attempt.is_none());
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
    })
    .await
    .unwrap();
}
