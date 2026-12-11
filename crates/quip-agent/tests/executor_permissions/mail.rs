//! Agent mail and a permission change in one run: the mail that continued a
//! run at its final response stays the run's to answer when the request
//! that reads it queues again for a widening.
use super::super::coordinated_execution::{LATE, LateMail, stagings};
use super::super::mail_execution::position;
use super::*;
use tokio::sync::OwnedSemaphorePermit;

/// Delegates to `inner`, and takes the only admission slot at the first
/// final boundary, so the request after it queues until the test lets it go.
struct SlotAtFinal {
    inner: Arc<dyn Journal>,
    admission: Arc<Semaphore>,
    slot: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    taken: AtomicBool,
}

impl Journal for SlotAtFinal {
    fn advance_input(
        &self,
        lease: RunLease,
        boundary: InputBoundary,
    ) -> JournalFuture<'_, quip_store::InputAdvance> {
        if boundary == InputBoundary::Final && !self.taken.swap(true, Ordering::SeqCst) {
            let permit = self.admission.clone().try_acquire_owned().unwrap();
            *self.slot.lock().unwrap() = Some(permit);
        }
        self.inner.advance_input(lease, boundary)
    }
    fn execute_with_disposition(
        &self,
        request: CommandRequest,
    ) -> JournalFuture<'_, CommandExecution> {
        self.inner.execute_with_disposition(request)
    }
    fn get_session(&self, id: SessionId) -> JournalFuture<'_, Session> {
        self.inner.get_session(id)
    }
    fn get_branch(&self, id: BranchId) -> JournalFuture<'_, Branch> {
        self.inner.get_branch(id)
    }
    fn get_run(&self, id: RunId) -> JournalFuture<'_, Run> {
        self.inner.get_run(id)
    }
    fn get_tool(&self, id: ToolInvocationId) -> JournalFuture<'_, ToolInvocation> {
        self.inner.get_tool(id)
    }
    fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ConversationNode>> {
        self.inner.read_branch(id, before, limit)
    }
    fn list_run_tools(
        &self,
        id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> JournalFuture<'_, Vec<ToolInvocation>> {
        self.inner.list_run_tools(id, after, limit)
    }
    fn pending_agent_context(
        &self,
        id: SessionId,
        limit: u32,
    ) -> JournalFuture<'_, (MailboxCursor, Vec<AgentInboxItem>)> {
        self.inner.pending_agent_context(id, limit)
    }
    fn mail_envelope(
        &self,
        id: SessionId,
        items: Vec<AgentInboxItem>,
    ) -> JournalFuture<'_, Option<MailEnvelope>> {
        self.inner.mail_envelope(id, items)
    }
    fn controller_notes(&self, id: SessionId) -> JournalFuture<'_, Option<String>> {
        self.inner.controller_notes(id)
    }
}

/// A child's mail arrives while the root's final response streams, so the
/// run goes on to read it. The request that reads it waits for the slot,
/// and the browser is allowed meanwhile: the request queues again to
/// discover the browser without the slot, then stages the mail and sends
/// it with the browser's tools, and the run completes.
#[tokio::test]
async fn a_mail_continued_run_with_a_browser_widening_while_queued_completes() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::with_storage(model.endpoint.clone(), true, true);
    let root = fixture.run.session_id;
    let ceiling = Ceiling::install(&mut fixture, NO_BROWSER);
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let browser = with_browser(&mut fixture, &gate);
    LateMail::install(&mut fixture, [(MailKind::Update, LATE.to_owned())]);
    let slot = Arc::new(Mutex::new(None));
    fixture.executor.journal = Arc::new(SlotAtFinal {
        inner: fixture.executor.journal.clone(),
        admission: fixture.executor.admission.clone(),
        slot: slot.clone(),
        taken: AtomicBool::new(false),
    });
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let script = async {
        let (stream, first) = model.next().await;
        assert!(!tool_names(&first).contains(&goto), "{first}");
        assert_eq!(position(&first, LATE), None);
        // The first request's admission.
        gate.acquired.notified().await;
        say(stream, "The report is ready.").await;
        // The request that continues the run waits for the slot taken at
        // its final boundary.
        gate.acquired.notified().await;
        assert!(slot.lock().unwrap().is_some());
        assert!(browser.discoveries.lock().unwrap().is_empty());
        ceiling.set(AgentPermissions::FULL);
        drop(slot.lock().unwrap().take());
        let (stream, second) = model.next().await;
        say(stream, "Noted the move; the report stands.").await;
        second
    };
    let (outcome, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(tool_names(&second).contains(&goto), "{second}");
    let late = position(&second, LATE).unwrap();
    let final_response = position(&second, "The report is ready.").unwrap();
    assert!(final_response < late);
    assert!(
        browser
            .discoveries
            .lock()
            .unwrap()
            .iter()
            .all(|state| *state == (1, 0)),
        "discovery waits until the turn released its slot and engine lease"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        3,
        "the continued request queued again"
    );
    // The mail was staged once, by the request that continued the run.
    assert_eq!(stagings(&fixture), [Some(MailStaging::FinalBoundary)]);
    assert_eq!(fixture.saved_run().state, RunState::Completed);
    let store = fixture.journal.store.lock().unwrap();
    let cursor = store.mailbox_cursor(root).unwrap();
    assert_eq!((cursor.accepted, cursor.consumed), (1, 1));
}
