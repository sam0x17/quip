//! Project trust in the worker: the attach that waits at the question, the
//! one-second reads while it waits, choices for resources that changed,
//! `/trust`, `/reload`'s question and the launch flags, once for each chat.

use super::*;
use crate::network::trust::{CHANGED, CHILD, Choice, Read, State, UNAVAILABLE};

type Stream = BufReader<tokio::net::UnixStream>;

/// The chat's folder, `/`, with one new server waiting for a decision.
fn waiting(session_id: SessionId, digest: &str) -> ProjectTrustView {
    let ServerResult::ProjectTrust(view) = quiet_trust(session_id) else {
        unreachable!()
    };
    ProjectTrustView {
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: digest.into(),
        resources: vec![ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh --stdio".into(),
            state: ResourceTrustState::New,
            admitted: false,
        }],
        ..*view
    }
}

/// The folder after a decision: nothing waits.
fn decided(session_id: SessionId, trusted: bool) -> ProjectTrustView {
    let mut view = waiting(session_id, "sha256:one");
    view.prompt = None;
    view.effective_trusted = trusted;
    view.folder = FolderDecision {
        trusted,
        source: DecisionSource::Record { path: "/".into() },
    };
    view.saved = Some(SavedTrustDecision {
        path: "/".into(),
        trusted,
        inherited: false,
    });
    view.resources[0].state = if trusted {
        ResourceTrustState::Approved
    } else {
        ResourceTrustState::Disabled
    };
    view.resources[0].admitted = trusted;
    view
}

fn trust(view: ProjectTrustView) -> ServerResult {
    ServerResult::ProjectTrust(Box::new(view))
}

fn choice(session_id: SessionId, choice: ProjectTrustChoice, digest: &str) -> Action {
    Action::TrustChoice(Box::new(Choice {
        session_id,
        choice,
        root: "/".into(),
        digest: digest.into(),
    }))
}

async fn expect_read(stream: &mut Stream, id: SessionId) -> ClientRequest {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::GetProjectTrust { session_id } if session_id == id),
        "expected a trust read, got {:?}",
        request.action
    );
    request
}

async fn expect_save(
    stream: &mut Stream,
    id: SessionId,
    choice: ProjectTrustChoice,
    digest: &str,
) -> ClientRequest {
    let request = read_request(stream).await;
    let ClientAction::SetProjectTrust(update) = &request.action else {
        panic!("expected a trust choice, got {:?}", request.action);
    };
    assert_eq!(
        **update,
        ProjectTrustUpdate {
            session_id: id,
            choice,
            root: "/".into(),
            expected_manifest_digest: digest.into(),
        }
    );
    request
}

async fn bind(stream: &mut Stream, session: &Session) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::BindSession { session_id } if session_id == session.id)
    );
    reply(
        stream,
        &request,
        ServerResult::BoundSession {
            session: session.clone(),
            ephemeral: false,
        },
    )
    .await;
}

/// The updates sent so far.
fn drain(rx: &mut mpsc::Receiver<Update>) -> Vec<Update> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn question(update: &Update) -> Option<(&str, Option<&str>)> {
    match update {
        Update::TrustQuestion { view, status } => {
            Some((view.manifest_digest.as_str(), status.as_deref()))
        }
        _ => None,
    }
}

fn questions(updates: &[Update]) -> Vec<(&str, Option<&str>)> {
    updates.iter().filter_map(question).collect()
}

fn statuses(updates: &[Update]) -> Vec<&str> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Status(status) => Some(status.as_str()),
            _ => None,
        })
        .collect()
}

/// The reads each update gave, with whether the folder was trusted.
fn reads(updates: &[Update]) -> Vec<(Read, bool)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Trust { view, read } => Some((*read, view.effective_trusted)),
            _ => None,
        })
        .collect()
}

fn shown(updates: &[Update]) -> usize {
    updates
        .iter()
        .filter(|update| matches!(update, Update::Attached { .. }))
        .count()
}

fn answered(updates: &[Update], id: SessionId) -> bool {
    updates
        .iter()
        .any(|update| matches!(update, Update::TrustAnswered(session_id) if *session_id == id))
}

/// A worker whose updates the test reads. The listener stays open, so the
/// connections of the inventory and the extension listing connect and are
/// never answered.
fn trust_worker(paths: RuntimePaths) -> (Worker, mpsc::Receiver<Update>) {
    let mut worker = worker(paths);
    let (updates, rx) = mpsc::channel(256);
    worker.updates = updates;
    (worker, rx)
}

#[tokio::test]
async fn lost_review_capture_rebinds_for_project_trust_without_reissuing_review() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let (mut worker, mut rx) = trust_worker(paths);
        let (send, binding) = oneshot::channel();
        worker.review = Some(send);
        let server = async {
            let mut primary = BufReader::new(listener.accept().await.unwrap().0);
            bind(&mut primary, &session).await;
            let inspect = read_request(&mut primary).await;
            assert!(matches!(
                inspect.action,
                ClientAction::Lifecycle(LifecycleCommand::Inspect)
            ));
            drop(primary);

            let mut replacement = BufReader::new(listener.accept().await.unwrap().0);
            bind(&mut replacement, &session).await;
            let read = expect_read(&mut replacement, id).await;
            reply(&mut replacement, &read, trust(waiting(id, "sha256:one"))).await;
        };
        let open = async {
            worker.attach(id).await.unwrap();
            assert!(binding.await.is_err());
            assert!(worker.client.is_none() && worker.review_lifetime.is_none());
            assert_eq!(worker.pending_attach, Some(id));
            worker.refresh().await.unwrap();
            assert!(worker.trust.holds_attach());
            assert!(worker.review.is_none() && worker.review_lifetime.is_none());
            let updates = drain(&mut rx);
            assert_eq!(questions(&updates), [("sha256:one", None)]);
            assert_eq!(shown(&updates), 0);
        };
        tokio::join!(open, server);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_attach_waits_at_the_question_and_a_choice_shows_the_chat_with_its_launch_prompt_and_tree_change()
 {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let save = expect_save(&mut stream, id, ProjectTrustChoice::Trust, "sha256:one").await;
            reply(&mut stream, &save, trust(decided(id, true))).await;
            answer_shown(&mut stream, id, &branch).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.deferred_prompt = Some((id, UserPrompt::from("launch prompt")));
        worker.deferred_tree = Some((id, TreeMutation::Clone, Some("tree draft".into())));
        worker.attach(id).await.unwrap();
        // Nothing of the chat is shown, and the attach is not retried.
        assert!(worker.trust.holds_attach());
        assert_eq!(worker.pending_attach, Some(id));
        assert!(worker.attached.is_none());
        assert!(worker.deferred_prompt.is_some());
        assert!(worker.deferred_tree.is_some());
        let updates = drain(&mut rx);
        assert_eq!(questions(&updates), [("sha256:one", None)]);
        assert_eq!(shown(&updates), 0);

        worker
            .handle(choice(id, ProjectTrustChoice::Trust, "sha256:one"))
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        assert!(!worker.trust.holds_attach());
        assert_eq!(worker.pending_attach, None);
        assert_eq!(worker.attached.as_ref().map(|session| session.id), Some(id));
        // The launch prompt goes to the chat once it is shown.
        assert!(worker.deferred_prompt.is_none());
        assert!(worker.pending.is_some());
        let updates = drain(&mut rx);
        assert!(updates.iter().any(|update| matches!(
            update,
            Update::TreeApplied { session_id, mutation: TreeMutation::Clone, draft: Some(draft) }
                if *session_id == id && draft == "tree draft"
        )));
        assert!(answered(&updates, id));
        assert_eq!(shown(&updates), 1);
        assert_eq!(reads(&updates), [(Read::Attached, true)]);
        assert!(
            statuses(&updates)
                .iter()
                .all(|status| !status.contains("Trust"))
        );
    })
    .await
    .expect("the attach must finish within the timeout");
}

#[tokio::test]
async fn the_question_reads_the_folder_every_second_and_closes_when_decided_elsewhere() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            // Other resources: drawn again. The same: nothing to draw.
            for view in [waiting(id, "sha256:two"), waiting(id, "sha256:two")] {
                let read = expect_read(&mut stream, id).await;
                reply(&mut stream, &read, trust(view)).await;
            }
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(decided(id, false))).await;
            answer_shown(&mut stream, id, &branch).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attach(id).await.unwrap();
        assert_eq!(questions(&drain(&mut rx)), [("sha256:one", None)]);
        for second in 0..2 {
            // Three ticks of 250 ms read nothing; the fourth reads.
            for _ in 0..4 {
                worker.refresh().await.unwrap();
            }
            let updates = drain(&mut rx);
            let expected: &[(&str, Option<&str>)] = if second == 0 {
                &[("sha256:two", None)]
            } else {
                &[]
            };
            assert_eq!(questions(&updates), expected);
        }
        for _ in 0..4 {
            worker.refresh().await.unwrap();
        }
        let _listener = server.await.unwrap();
        let updates = drain(&mut rx);
        assert!(answered(&updates, id));
        assert_eq!(shown(&updates), 1);
        assert_eq!(reads(&updates), [(Read::Attached, false)]);
        assert_eq!(
            statuses(&updates).last(),
            Some(&"Trust decision saved elsewhere: untrusted.")
        );
        assert!(!worker.trust.holds_attach());
    })
    .await
    .expect("the question must close within the timeout");
}

#[tokio::test]
async fn a_question_whose_resources_are_gone_closes_without_a_decision() {
    // The folder's resources are removed while the question waits: nothing
    // was decided. A trusted folder's changed resources approved again
    // elsewhere keep the saved decision as it was, and were decided.
    let changed = |id| {
        let mut view = decided(id, true);
        view.prompt = Some(TrustPromptReason::Changed);
        view.manifest_digest = "sha256:two".into();
        view.resources[0].state = ResourceTrustState::Changed { parts: Vec::new() };
        view.resources[0].admitted = false;
        view
    };
    let gone = |asked: &ProjectTrustView| {
        let mut view = asked.clone();
        view.prompt = None;
        view.effective_trusted = true;
        view.manifest_digest = "sha256:empty".into();
        view.resources.clear();
        view
    };
    let cases: [(ProjectTrustView, ProjectTrustView, Option<&str>); 3] = {
        let (a, b, c) = (SessionId::new(), SessionId::new(), SessionId::new());
        [
            (
                waiting(a, "sha256:one"),
                gone(&waiting(a, "sha256:one")),
                None,
            ),
            (changed(b), gone(&changed(b)), None),
            (
                changed(c),
                decided(c, true),
                Some("Trust decision saved elsewhere: trusted."),
            ),
        ]
    };
    for (asked, now, status) in cases {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_directory, paths, listener) = fixture();
            let (mut session, mut branch) = session();
            session.id = asked.session_id;
            session.root_id = asked.session_id;
            branch.session_id = asked.session_id;
            let id = session.id;
            let shown_view = now.clone();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                bind(&mut stream, &session).await;
                let read = expect_read(&mut stream, id).await;
                reply(&mut stream, &read, trust(asked)).await;
                let read = expect_read(&mut stream, id).await;
                reply(&mut stream, &read, trust(now)).await;
                answer_shown(&mut stream, id, &branch).await;
                listener
            });
            let (mut worker, mut rx) = trust_worker(paths);
            worker.attach(id).await.unwrap();
            assert_eq!(questions(&drain(&mut rx)).len(), 1);
            for _ in 0..4 {
                worker.refresh().await.unwrap();
            }
            let _listener = server.await.unwrap();
            let updates = drain(&mut rx);
            assert!(answered(&updates, id));
            assert_eq!(shown(&updates), 1);
            assert_eq!(
                reads(&updates),
                [(Read::Attached, shown_view.effective_trusted)]
            );
            let elsewhere: Vec<_> = statuses(&updates)
                .into_iter()
                .filter(|status| status.starts_with("Trust decision saved elsewhere"))
                .collect();
            assert_eq!(elsewhere, status.into_iter().collect::<Vec<_>>());
        })
        .await
        .expect("the question must close within the timeout");
    }
}

#[tokio::test]
async fn a_choice_for_resources_that_changed_draws_the_question_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let save = expect_save(
                &mut stream,
                id,
                ProjectTrustChoice::TrustSession,
                "sha256:one",
            )
            .await;
            reply_result(
                &mut stream,
                &save,
                Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    "project resources changed",
                )),
            )
            .await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:two"))).await;
            // A refusal of another kind: the question says why.
            let save = expect_save(
                &mut stream,
                id,
                ProjectTrustChoice::TrustParent,
                "sha256:two",
            )
            .await;
            reply_result(
                &mut stream,
                &save,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "the folder has no parent",
                )),
            )
            .await;
            let save = expect_save(
                &mut stream,
                id,
                ProjectTrustChoice::TrustSession,
                "sha256:two",
            )
            .await;
            reply(&mut stream, &save, trust(decided(id, true))).await;
            answer_shown(&mut stream, id, &branch).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attach(id).await.unwrap();
        drain(&mut rx);
        worker
            .handle(choice(id, ProjectTrustChoice::TrustSession, "sha256:one"))
            .await
            .unwrap();
        assert!(worker.trust.holds_attach());
        let updates = drain(&mut rx);
        assert_eq!(questions(&updates), [("sha256:two", Some(CHANGED))]);
        assert_eq!(shown(&updates), 0);
        worker
            .handle(choice(id, ProjectTrustChoice::TrustParent, "sha256:two"))
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert_eq!(questions(&updates).len(), 1);
        assert!(
            questions(&updates)[0]
                .1
                .is_some_and(|status| status.contains("the folder has no parent"))
        );
        worker
            .handle(choice(id, ProjectTrustChoice::TrustSession, "sha256:two"))
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        assert_eq!(shown(&drain(&mut rx)), 1);
    })
    .await
    .expect("the question must close within the timeout");
}

#[tokio::test]
async fn a_choice_after_a_reconnect_reads_the_folder_before_it_saves() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            // The worker's connection closes; a daemon that restarted
            // meanwhile reads other resources.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:two"))).await;
            // Closed again, the same resources: the choice is saved.
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:two"))).await;
            let save =
                expect_save(&mut stream, id, ProjectTrustChoice::Untrust, "sha256:two").await;
            reply(&mut stream, &save, trust(decided(id, false))).await;
            answer_shown(&mut stream, id, &branch).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attach(id).await.unwrap();
        drain(&mut rx);
        worker.client = None;
        worker
            .handle(choice(id, ProjectTrustChoice::Untrust, "sha256:one"))
            .await
            .unwrap();
        assert_eq!(questions(&drain(&mut rx)), [("sha256:two", Some(CHANGED))]);
        worker.client = None;
        worker
            .handle(choice(id, ProjectTrustChoice::Untrust, "sha256:two"))
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        let updates = drain(&mut rx);
        assert_eq!(shown(&updates), 1);
        assert_eq!(reads(&updates), [(Read::Attached, false)]);
    })
    .await
    .expect("the choice must be saved within the timeout");
}

#[tokio::test]
async fn escape_shows_the_chat_and_the_same_resources_are_not_asked_about_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            // Nothing is saved.
            answer_shown(&mut stream, id, &branch).await;
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            answer_shown(&mut stream, id, &branch).await;
            // Other resources are asked about.
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:two"))).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attach(id).await.unwrap();
        drain(&mut rx);
        worker
            .handle(Action::TrustCancel {
                session_id: id,
                digest: "sha256:one".into(),
            })
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert!(answered(&updates, id));
        assert_eq!(shown(&updates), 1);
        // The warning comes from the view the question showed.
        assert_eq!(reads(&updates), [(Read::Attached, false)]);
        worker.attach(id).await.unwrap();
        let updates = drain(&mut rx);
        assert!(questions(&updates).is_empty());
        assert_eq!(shown(&updates), 1);
        worker.attach(id).await.unwrap();
        let _listener = server.await.unwrap();
        assert_eq!(questions(&drain(&mut rx)), [("sha256:two", None)]);
        assert!(worker.trust.holds_attach());
    })
    .await
    .expect("the attaches must finish within the timeout");
}

/// The chat's own decision from `--approve` or `--no-approve`.
fn granted(session_id: SessionId, approve: bool) -> ProjectTrustView {
    let mut view = decided(session_id, approve);
    view.saved = None;
    view.session_grant = Some(approve);
    view
}

/// Binds a chat that the flags decide, and shows it.
async fn open_flagged(stream: &mut Stream, session: &Session, branch: &Branch, approve: bool) {
    let id = session.id;
    let grant = if approve {
        ProjectTrustChoice::TrustSession
    } else {
        ProjectTrustChoice::UntrustSession
    };
    bind(stream, session).await;
    let read = expect_read(stream, id).await;
    reply(stream, &read, trust(waiting(id, "sha256:one"))).await;
    let save = expect_save(stream, id, grant, "sha256:one").await;
    reply(stream, &save, trust(granted(id, approve))).await;
    let read = expect_read(stream, id).await;
    reply(stream, &read, trust(granted(id, approve))).await;
    answer_shown(stream, id, branch).await;
}

/// Binds a chat shown before: only the attach's own read follows, and a
/// trust choice there would fail the attach's next request.
async fn open_again(
    stream: &mut Stream,
    session: &Session,
    branch: &Branch,
    view: ProjectTrustView,
) {
    bind(stream, session).await;
    let read = expect_read(stream, session.id).await;
    let asks = view.prompt.is_some();
    reply(stream, &read, trust(view)).await;
    if !asks {
        answer_shown(stream, session.id, branch).await;
    }
}

#[tokio::test]
async fn the_approve_flags_apply_once_to_each_chat_the_client_opens() {
    for approve in [true, false] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_directory, paths, listener) = fixture();
            let (first, first_branch) = session();
            let (second, second_branch) = session();
            let (a, b) = (first.id, second.id);
            // `/trust` in the first chat saves the other decision.
            let other = if approve {
                ProjectTrustChoice::Untrust
            } else {
                ProjectTrustChoice::Trust
            };
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                open_flagged(&mut stream, &first, &first_branch, approve).await;
                open_flagged(&mut stream, &second, &second_branch, approve).await;
                // Back to the first chat, as from an agent's chat.
                open_again(&mut stream, &first, &first_branch, granted(a, approve)).await;
                let save = expect_save(&mut stream, a, other, "sha256:one").await;
                reply(&mut stream, &save, trust(decided(a, !approve))).await;
                // `/tree` shows it again: the saved decision stays.
                open_again(&mut stream, &first, &first_branch, decided(a, !approve)).await;
                if approve {
                    // The second chat's resources changed since its grant:
                    // asked about, not approved by the flag.
                    let mut changed = waiting(b, "sha256:two");
                    changed.prompt = Some(TrustPromptReason::Changed);
                    changed.session_grant = Some(true);
                    changed.effective_trusted = true;
                    changed.resources[0].state = ResourceTrustState::Changed { parts: Vec::new() };
                    open_again(&mut stream, &second, &second_branch, changed).await;
                }
                listener
            });
            let (mut worker, mut rx) = trust_worker(paths);
            worker.trust = State::new(Some(approve));
            worker.attach(a).await.unwrap();
            worker.attach(b).await.unwrap();
            worker.attach(a).await.unwrap();
            worker.handle(choice(a, other, "sha256:one")).await.unwrap();
            worker.attach(a).await.unwrap();
            if approve {
                worker.attach(b).await.unwrap();
            }
            let _listener = server.await.unwrap();
            let updates = drain(&mut rx);
            assert_eq!(shown(&updates), 4);
            assert_eq!(
                reads(&updates),
                [
                    (Read::Attached, approve),
                    (Read::Attached, approve),
                    (Read::Attached, approve),
                    (Read::Saved, !approve),
                    (Read::Attached, !approve),
                ]
            );
            let asked: &[(&str, Option<&str>)] = if approve {
                &[("sha256:two", None)]
            } else {
                &[]
            };
            assert_eq!(questions(&updates), asked);
        })
        .await
        .expect("the chats must open within the timeout");
    }
}

/// A client started with `--approve`, and with `--model` when `models`,
/// whose launch opens the chat `id` with `initial_prompt`.
fn model_and_approve(
    paths: RuntimePaths,
    id: SessionId,
    initial_prompt: Option<UserPrompt>,
    models: bool,
) -> (
    mpsc::Sender<Action>,
    mpsc::Receiver<Update>,
    tokio::task::JoinHandle<()>,
) {
    let setup = if models {
        launch_model_setup()
    } else {
        PreparedSetup::default()
    };
    let (actions, receiver) = mpsc::channel(8);
    let (updates, rx) = mpsc::channel(256);
    let client = tokio::spawn(work(
        paths,
        Launch {
            mode: LaunchMode::Resume {
                session: Some(id),
                initial_prompt,
            },
            setup: PreparedSetup {
                approve: Some(true),
                ..setup
            },
            warnings: Vec::new(),
        },
        receiver,
        updates,
    ));
    (actions, rx, client)
}

/// The launch takes `--approve` out of the chat flags, so it reaches the
/// chat through the trust state alone: the chat flags apply first, then
/// exactly one trust choice, then the attach's own trust read.
#[tokio::test]
async fn the_approve_flag_with_a_model_flag_saves_one_choice_after_the_chat_flags() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            // The chat flags: the tool selection, then the model.
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = read_request(&mut stream).await;
            assert!(
                matches!(read.action, ClientAction::GetChatModels { .. }),
                "expected the chat models read, got {:?}",
                read.action
            );
            reply(
                &mut stream,
                &read,
                ServerResult::ChatModels(launch_chat_models(id, 3)),
            )
            .await;
            let write = read_request(&mut stream).await;
            assert!(
                matches!(write.action, ClientAction::SetChatModels(_)),
                "expected the model change, got {:?}",
                write.action
            );
            reply(
                &mut stream,
                &write,
                ServerResult::ChatModels(launch_chat_models(id, 4)),
            )
            .await;
            // Then the trust flag: its read and its one choice.
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let save = expect_save(
                &mut stream,
                id,
                ProjectTrustChoice::TrustSession,
                "sha256:one",
            )
            .await;
            reply(&mut stream, &save, trust(granted(id, true))).await;
            // Then the attach's own read, and the chat is shown: a second
            // choice or read here fails the attach's next request.
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(granted(id, true))).await;
            answer_shown(&mut stream, id, &branch).await;
        });
        let (actions, mut rx, client) = model_and_approve(paths, id, None, true);
        loop {
            match rx.recv().await.expect("the client stopped") {
                Update::Attached { session, .. } => {
                    assert_eq!(session.id, id);
                    break;
                }
                Update::Error { message, .. } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        server.await.unwrap();
        drop(actions);
        client.await.unwrap();
    })
    .await
    .expect("the chat must open within the timeout");
}

/// A refused `--approve` still shows the chat, and the command line's prompt
/// goes back to the editor with the refusal instead of starting a turn.
#[tokio::test]
async fn a_refused_approve_flag_returns_the_launch_prompt_to_the_editor() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            answer_saved_tools(&mut stream, id, ToolFlags::default()).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let save = expect_save(
                &mut stream,
                id,
                ProjectTrustChoice::TrustSession,
                "sha256:one",
            )
            .await;
            reply_result(
                &mut stream,
                &save,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "fixture refusal",
                )),
            )
            .await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, quiet_trust(id)).await;
            answer_shown(&mut stream, id, &branch).await;
            // Nothing starts a turn while the client runs; the other
            // requests are refused until it closes the connection.
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                assert!(
                    !matches!(request.action, ClientAction::StartTurn(_)),
                    "the launch prompt started a turn"
                );
                reply_result(
                    &mut stream,
                    &request,
                    Err(ProtocolError::new(ErrorCode::NotFound, "not served")),
                )
                .await;
            }
        });
        let prompt = UserPrompt::from("run the tests");
        let (actions, mut rx, client) = model_and_approve(paths, id, Some(prompt.clone()), false);
        let mut attached = false;
        let (message, draft) = loop {
            match rx.recv().await.expect("the client stopped") {
                Update::Attached { .. } => attached = true,
                Update::Error { message, draft } => break (message, draft),
                _ => {}
            }
        };
        assert!(attached, "the chat is shown before the refusal");
        assert!(message.contains("fixture refusal"), "{message}");
        assert_eq!(draft, Some(prompt.text));
        drop(actions);
        while rx.recv().await.is_some() {}
        client.await.unwrap();
        server.await.unwrap();
    })
    .await
    .expect("a refused trust flag must keep its prompt");
}

#[tokio::test]
async fn a_daemon_without_project_trust_shows_the_chat_without_warnings() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            bind(&mut stream, &session).await;
            let read = expect_read(&mut stream, id).await;
            reply_result(
                &mut stream,
                &read,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unknown variant `get_project_trust`",
                )),
            )
            .await;
            answer_shown(&mut stream, id, &branch).await;
            // `/trust` then says so.
            let read = expect_read(&mut stream, id).await;
            reply_result(
                &mut stream,
                &read,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unknown variant `get_project_trust`",
                )),
            )
            .await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attach(id).await.unwrap();
        let updates = drain(&mut rx);
        assert_eq!(shown(&updates), 1);
        assert!(reads(&updates).is_empty());
        worker.handle(Action::OpenTrust(id)).await.unwrap();
        let _listener = server.await.unwrap();
        assert_eq!(statuses(&drain(&mut rx)), [UNAVAILABLE]);
    })
    .await
    .expect("the chat must open within the timeout");
}

/// `/trust` and a choice made while the daemon updates name the update, as
/// the other requests the user makes do, instead of the connection error.
#[tokio::test]
async fn trust_requests_during_an_update_name_the_update() {
    let (_directory, paths, listener) = fixture();
    drop(listener);
    let (session, branch) = session();
    let id = session.id;
    let (updates, _) = during_an_update(
        paths,
        session,
        branch,
        vec![
            Action::OpenTrust(id),
            choice(id, ProjectTrustChoice::Trust, "sha256:one"),
        ],
    )
    .await;
    let away = "Updating Quip to 1e0240e8… Try again when the daemon is back.";
    assert_eq!(statuses(&updates), [away, away]);
    assert!(
        !updates
            .iter()
            .any(|update| matches!(update, Update::Error { .. })),
        "no error line"
    );
}

#[tokio::test]
async fn trust_reads_saves_and_shows_a_changed_folder_again() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            // A child agent's chat has no dialog.
            let read = expect_read(&mut stream, id).await;
            let mut child = decided(id, true);
            child.child_of = Some(SessionId::new());
            reply(&mut stream, &read, trust(child)).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(decided(id, true))).await;
            let save =
                expect_save(&mut stream, id, ProjectTrustChoice::Untrust, "sha256:one").await;
            reply(&mut stream, &save, trust(decided(id, false))).await;
            let save = expect_save(&mut stream, id, ProjectTrustChoice::Trust, "sha256:one").await;
            reply_result(
                &mut stream,
                &save,
                Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    "project resources changed",
                )),
            )
            .await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:two"))).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.handle(Action::OpenTrust(id)).await.unwrap();
        assert_eq!(statuses(&drain(&mut rx)), [CHILD]);
        worker.handle(Action::OpenTrust(id)).await.unwrap();
        let updates = drain(&mut rx);
        assert!(matches!(
            updates.as_slice(),
            [Update::TrustDialog { view, status: None }] if view.effective_trusted
        ));
        worker
            .handle(choice(id, ProjectTrustChoice::Untrust, "sha256:one"))
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert!(matches!(
            updates.first(),
            Some(Update::TrustSaved { session_id, trusted: false }) if *session_id == id
        ));
        assert_eq!(reads(&updates), [(Read::Saved, false)]);
        worker
            .handle(choice(id, ProjectTrustChoice::Trust, "sha256:one"))
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        let updates = drain(&mut rx);
        assert!(matches!(
            updates.as_slice(),
            [Update::TrustDialog { view, status: Some(status) }]
                if view.manifest_digest == "sha256:two" && status == CHANGED
        ));
    })
    .await
    .expect("the dialog must answer within the timeout");
}

#[tokio::test]
async fn reload_asks_in_the_chat_and_a_run_only_reads() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let attached = session.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let save = expect_save(&mut stream, id, ProjectTrustChoice::Trust, "sha256:one").await;
            reply(&mut stream, &save, trust(decided(id, true))).await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attached = Some(attached);
        worker
            .handle(Action::ReadTrust {
                session_id: id,
                read: Read::RunEnded,
            })
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert!(questions(&updates).is_empty());
        assert_eq!(reads(&updates), [(Read::RunEnded, false)]);
        worker
            .handle(Action::ReadTrust {
                session_id: id,
                read: Read::Reloaded,
            })
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert_eq!(questions(&updates), [("sha256:one", None)]);
        assert_eq!(reads(&updates), [(Read::Reloaded, false)]);
        // The chat stays shown; nothing waits for the answer.
        assert!(!worker.trust.holds_attach());
        // A read while the question is open waits for it.
        worker
            .handle(Action::ReadTrust {
                session_id: id,
                read: Read::RunEnded,
            })
            .await
            .unwrap();
        assert!(drain(&mut rx).is_empty());
        worker
            .handle(choice(id, ProjectTrustChoice::Trust, "sha256:one"))
            .await
            .unwrap();
        let _listener = server.await.unwrap();
        let updates = drain(&mut rx);
        assert!(answered(&updates, id));
        assert_eq!(reads(&updates), [(Read::Saved, true)]);
        assert_eq!(shown(&updates), 0);
    })
    .await
    .expect("the reads must answer within the timeout");
}

/// After `/settings` saved a new `default_project_trust`, the chat's trust
/// is read again for the listing alone, with no question even while
/// resources wait for review, and the chat's inventory and extension
/// commands are read again, as after a decision.
#[tokio::test]
async fn a_saved_trust_fallback_reads_the_trust_the_inventory_and_the_commands() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, _) = session();
        let id = session.id;
        let attached = session.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let mut actions = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut BufReader::new(socket)).await;
                actions.push(match request.action {
                    ClientAction::GetSessionResources { session_id } if session_id == id => {
                        "inventory"
                    }
                    ClientAction::ListExtensionCommands {
                        session_id,
                        reload: false,
                    } if session_id == id => "commands",
                    other => panic!("unexpected request {other:?}"),
                });
            }
            actions.sort_unstable();
            (stream, actions)
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attached = Some(attached);
        worker
            .handle(Action::ReadTrust {
                session_id: id,
                read: Read::Fallback,
            })
            .await
            .unwrap();
        let updates = drain(&mut rx);
        assert!(questions(&updates).is_empty());
        assert!(statuses(&updates).is_empty());
        assert_eq!(reads(&updates), [(Read::Fallback, false)]);
        assert!(!worker.trust.holds_attach());
        let (_stream, actions) = server.await.unwrap();
        assert_eq!(actions, ["commands", "inventory"]);
    })
    .await
    .expect("the reads must answer within the timeout");
}

/// A saved fallback's read that fails says nothing, whether the daemon
/// refuses it or is away while it updates.
#[tokio::test]
async fn a_saved_trust_fallback_whose_read_fails_says_nothing() {
    let (session, branch) = session();
    let id = session.id;
    let saved = || Action::ReadTrust {
        session_id: id,
        read: Read::Fallback,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply_result(
                &mut stream,
                &read,
                Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unknown variant `get_project_trust`",
                )),
            )
            .await;
            listener
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attached = Some(session.clone());
        worker.handle(saved()).await.unwrap();
        let _listener = server.await.unwrap();
        assert!(drain(&mut rx).is_empty());
    })
    .await
    .expect("the read must answer within the timeout");
    let (_directory, paths, listener) = fixture();
    drop(listener);
    let (updates, _) = during_an_update(paths, session, branch, vec![saved()]).await;
    assert!(statuses(&updates).is_empty());
    assert!(reads(&updates).is_empty());
}

#[tokio::test]
async fn a_question_closes_when_another_client_deletes_its_chat() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let id = session.id;
        let mut archived = session.clone();
        archived.archived = true;
        let attached = session.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let read = expect_read(&mut stream, id).await;
            reply(&mut stream, &read, trust(waiting(id, "sha256:one"))).await;
            let request = read_request(&mut stream).await;
            assert!(matches!(request.action, ClientAction::GetSession { .. }));
            reply(&mut stream, &request, ServerResult::Session(archived)).await;
            serve_empty_picker(&listener).await;
        });
        let (mut worker, mut rx) = trust_worker(paths);
        worker.attached = Some(attached);
        worker.branch = Some(branch);
        worker
            .handle(Action::ReadTrust {
                session_id: id,
                read: Read::Reloaded,
            })
            .await
            .unwrap();
        assert_eq!(questions(&drain(&mut rx)), [("sha256:one", None)]);
        worker.refresh().await.unwrap();
        server.await.unwrap();
        let updates = drain(&mut rx);
        assert!(answered(&updates, id));
        assert!(matches!(updates.last(), Some(Update::Picker(_))));
    })
    .await
    .expect("the question must close within the timeout");
}
