//! Show history immediately, then read whole-chat token totals on an
//! independent connection, or alongside metadata polls on an anonymous
//! chat's only connection. Each read belongs to the current attachment.
//! The worker adds subsequent replies from the newest window. A cursor
//! on the regular metadata poll catches changes outside that window.

use super::{Update, Worker, exchange, exchange_within, open_chat_reader};
use crate::TuiError;
use quip_runtime::{RuntimeError, RuntimePaths};
use quip_types::{
    Branch, BranchId, ClientAction, ConversationNode, ImportedMetadata, NodeId, NodePayload, Role,
    ServerResult, Session, SessionId, SessionStats, TokenUsage, UsageCursor,
};
use serde_json::Value;
use std::{
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

/// A large cold chat can take several seconds. This connection carries
/// no input, interrupts or other interactive requests.
const STATS_TIMEOUT: Duration = Duration::from_secs(30);
/// Minimum delay between further idle retries after a second failure.
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// One explicit report at a time. Dropping this future on detach also
/// closes its private reader. Repeated commands share a pending answer.
#[derive(Default)]
pub(super) struct Report(Option<Pin<Box<dyn Future<Output = Update> + Send + Sync>>>);

impl Report {
    pub(super) fn begin(
        &mut self,
        paths: &RuntimePaths,
        session_id: SessionId,
        binding: super::SideBinding,
    ) {
        self.0.get_or_insert_with(|| {
            let paths = paths.clone();
            Box::pin(async move {
                let response = async {
                    let mut client = open_chat_reader(&paths, session_id, binding).await?;
                    statistics(&mut client, session_id, false).await
                }
                .await;
                match response {
                    Ok(stats) => Update::SessionStats { session_id, stats },
                    Err(_) => Update::SessionStatsFailed(session_id),
                }
            })
        });
    }

    pub(super) async fn reading(&mut self) -> Update {
        let Some(read) = self.0.as_mut() else {
            return std::future::pending().await;
        };
        let update = read.await;
        self.0 = None;
        update
    }
}

async fn statistics(
    client: &mut quip_runtime::Client,
    session_id: SessionId,
    aggregate_only: bool,
) -> Result<quip_types::SessionStats, TuiError> {
    match exchange_within(
        client,
        ClientAction::GetSessionStats {
            session_id,
            aggregate_only,
        },
        STATS_TIMEOUT,
    )
    .await?
    {
        ServerResult::SessionStats(stats) => Ok(stats),
        _ => Err(TuiError::Message(
            "unexpected session statistics response".into(),
        )),
    }
}

type Count = Result<Option<Snapshot>, TuiError>;
type Reading = Pin<Box<dyn Future<Output = Count> + Send + Sync>>;

#[derive(Default)]
enum Retry {
    #[default]
    Available,
    WhenIdle,
    Used,
    After(Instant),
}

pub(super) struct Snapshot {
    original: Option<NodeId>,
    head: Option<NodeId>,
    usage: TokenUsage,
    cursor: Option<UsageCursor>,
}

#[derive(Default)]
pub(super) struct Totals {
    scope: Option<(SessionId, BranchId)>,
    /// Last node shown, including replies received during the count.
    head: Option<NodeId>,
    counted: Option<TokenUsage>,
    // Set only after the reader verifies a whole-chat snapshot.
    cursor: Option<UsageCursor>,
    // The foreground socket may now reach a daemon newer than the reader's.
    probe_activity: bool,
    // Remote clients share this connection's metadata poll even while
    // the first statistics read is in progress.
    unsupported: bool,
    sent: Option<(SessionId, Option<TokenUsage>, bool)>,
    pending: Option<Reading>,
    // The anonymous owner shares one daemon count between these readers.
    anonymous_pending: bool,
    anonymous_report: bool,
    retry: Retry,
}

impl Totals {
    pub(super) fn reconnected(&mut self) {
        self.probe_activity = true;
        self.unsupported = false;
    }

    #[cfg(test)]
    pub(super) fn uncounted(session: SessionId, branch: BranchId) -> Self {
        Self {
            scope: Some((session, branch)),
            sent: Some((session, None, false)),
            ..Self::default()
        }
    }

    /// The worker polls this alongside actions and refreshes. An interrupted
    /// poll keeps its request and socket for the next iteration.
    pub(super) async fn reading(&mut self) -> Count {
        match &mut self.pending {
            Some(read) => read.await,
            None => std::future::pending().await,
        }
    }
}

struct Activity {
    session: Session,
    cursor: UsageCursor,
    recount: bool,
    checkout: Option<String>,
}

fn activity(
    response: Result<ServerResult, TuiError>,
    id: SessionId,
) -> Result<Option<Activity>, TuiError> {
    match response {
        Ok(ServerResult::SessionActivity {
            session,
            cursor,
            recount,
            checkout,
        }) if session.id == id => Ok(Some(Activity {
            session,
            cursor,
            recount,
            checkout,
        })),
        // A daemon without the additive request can still count the chat.
        Err(TuiError::Runtime(RuntimeError::Remote(error)))
            if error.code == quip_types::ErrorCode::InvalidRequest =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
        Ok(_) => Err(TuiError::Message("unexpected session activity".into())),
    }
}

/// Bound the count with the active head and a cursor across all branches.
/// A competing append on an inactive branch can leave both the active head
/// and the session timestamp unchanged. Retry once on either kind of race.
async fn snapshot(
    paths: RuntimePaths,
    session_id: SessionId,
    binding: super::SideBinding,
    branch_id: BranchId,
    mut head: Option<NodeId>,
) -> Count {
    let mut client = open_chat_reader(&paths, session_id, binding).await?;
    let request = |after| ClientAction::GetSessionActivity {
        session_id,
        branch_id,
        after,
        checkout: false,
    };
    let mut cursor = match activity(exchange(&mut client, request(None)).await, session_id)? {
        Some(Activity {
            session, cursor, ..
        }) if session.active_branch == branch_id && !session.archived => Some(cursor),
        Some(_) => return Ok(None),
        None => None,
    };
    let original = head;
    for _ in 0..2 {
        let stats = statistics(&mut client, session_id, true).await?;
        let ServerResult::Branch(branch) =
            exchange(&mut client, ClientAction::GetBranch { branch_id }).await?
        else {
            return Err(TuiError::Message("unexpected statistics branch".into()));
        };
        if branch.id != branch_id || branch.session_id != session_id {
            return Err(TuiError::Message("unexpected statistics branch".into()));
        }
        let mut stable = head == branch.head;
        if let Some(before) = cursor {
            let Some(Activity {
                session,
                cursor: after,
                recount,
                ..
            }) = activity(
                exchange(&mut client, request(Some(before))).await,
                session_id,
            )?
            else {
                return Ok(None);
            };
            if session.active_branch != branch_id || session.archived {
                return Ok(None);
            }
            stable &= !recount;
            cursor = Some(after);
        }
        if stable {
            return Ok(Some(Snapshot {
                original,
                head,
                usage: stats.usage,
                cursor,
            }));
        }
        head = branch.head;
    }
    Ok(None)
}

impl Worker {
    /// Reset on every attach and branch switch. Until the exact result
    /// arrives the client counts just the nodes it has read.
    pub(super) async fn update_totals(&mut self, branch: &Branch, nodes: &[ConversationNode]) {
        let scope = (branch.session_id, branch.id);
        let head = nodes.last().map(|node| node.id);
        if self.totals.scope != Some(scope) {
            self.totals.scope = Some(scope);
            self.totals.counted = None;
            self.begin_totals(scope, head);
        } else if self.totals.pending.is_none()
            && let Some(previous) = self.totals.counted.take()
        {
            // Never add replies to a count invalidated by another branch.
            // A pending replacement extends itself from the newest window.
            if let Some((_, usage)) = extend(self.totals.head, previous, nodes) {
                self.totals.counted = Some(usage);
            } else {
                // The newest page no longer reaches the last counted node.
                self.begin_totals(scope, head);
            }
        }
        self.totals.head = head;
        self.send_totals(scope.0).await;
    }

    fn begin_totals(&mut self, (session, branch): (SessionId, BranchId), head: Option<NodeId>) {
        self.totals.retry = Retry::Available;
        self.totals.cursor = None;
        self.totals.probe_activity = false;
        if self.anonymous == Some(session) {
            self.totals.anonymous_pending = true;
            return;
        }
        let read = snapshot(
            self.paths.clone(),
            session,
            self.side_binding(session),
            branch,
            head,
        );
        self.totals.pending = Some(Box::pin(read));
    }

    pub(super) async fn anonymous_report(&mut self, id: SessionId) {
        self.totals.anonymous_report = true;
        self.send_totals(id).await;
    }

    /// Reuse the foreground metadata poll. No reader stays connected
    /// between counts. On a dropped poll leave the last checked cursor
    /// intact so the next successful refresh covers the gap.
    async fn saved_session(&mut self, id: SessionId) -> Result<Session, TuiError> {
        let remote = self.paths.is_remote();
        let check_count = self.totals.pending.is_none()
            && self.totals.counted.is_some()
            && (self.totals.cursor.is_some() || self.totals.probe_activity);
        let mut label = None;
        let session = if let Some((owner, branch_id)) = self.totals.scope
            && owner == id
            && (check_count || (remote && !self.totals.unsupported))
        {
            let after = self.totals.cursor;
            let request = ClientAction::GetSessionActivity {
                session_id: id,
                branch_id,
                after,
                checkout: remote,
            };
            let observed = activity(self.ask(request).await, id)?;
            if check_count {
                self.totals.probe_activity = false;
            }
            match observed {
                Some(Activity {
                    session,
                    cursor,
                    recount,
                    checkout,
                }) => {
                    label = checkout;
                    if check_count && session.active_branch == branch_id && !session.archived {
                        if recount || after.is_none() {
                            // A fresh cursor cannot cover changes made while
                            // attached to a daemon without activity support.
                            self.begin_totals((id, branch_id), self.totals.head);
                        } else {
                            self.totals.cursor = Some(cursor);
                        }
                    }
                    session
                }
                None => {
                    // A reconnect may have reached an older daemon.
                    self.totals.unsupported = true;
                    self.totals.cursor = None;
                    self.session(id).await?
                }
            }
        } else {
            self.session(id).await?
        };
        if session.archived
            || self
                .totals
                .scope
                .is_some_and(|scope| scope != (id, session.active_branch))
        {
            // Retire the pending reader even if the next branch read fails.
            self.totals = Totals::default();
        }
        if remote && !session.archived {
            // A directory change clears the old label with the Session
            // update. Publish the new one only once that directory is shown.
            if self
                .attached
                .as_ref()
                .is_none_or(|old| old.effective_cwd() != session.effective_cwd())
            {
                self.checkout = None;
            } else {
                let cwd = session.effective_cwd();
                let shown = self
                    .checkout
                    .as_ref()
                    .map(|(path, name)| (path.as_str(), name.as_str()));
                if shown != label.as_deref().map(|name| (cwd, name)) {
                    self.checkout = label.clone().map(|name| (cwd.to_owned(), name));
                    self.emit(Update::Checkout {
                        session_id: id,
                        cwd: cwd.to_owned(),
                        label,
                    })
                    .await;
                }
            }
        }
        Ok(session)
    }

    /// Anonymous chats cannot open a reader or recover a lost socket.
    /// Replace the ordinary metadata read while counting. No poll waits
    /// for the full scan, even if a previous page is still in the journal.
    pub(super) async fn refresh_session(&mut self, id: SessionId) -> Result<Session, TuiError> {
        if self.anonymous != Some(id) {
            return self.saved_session(id).await;
        }
        if !(self.totals.anonymous_pending || self.totals.anonymous_report) {
            return self.session(id).await;
        }
        let (session, result) = match self
            .ask(ClientAction::PollAnonymousStats { session_id: id })
            .await
        {
            Ok(ServerResult::Session(session)) if session.id == id => return Ok(session),
            Ok(ServerResult::AnonymousSession { session, stats }) if session.id == id => (
                session,
                (*stats).ok().filter(|(branch, _)| branch.session_id == id),
            ),
            response => {
                self.finish_anonymous_count(id, None).await;
                return match response {
                    // Older daemon. Keep window totals and the same socket.
                    // A synchronous fallback could lose the entire chat.
                    Err(TuiError::Runtime(RuntimeError::Remote(error)))
                        if error.code == quip_types::ErrorCode::InvalidRequest =>
                    {
                        self.session(id).await
                    }
                    Err(error) => Err(error),
                    _ => Err(TuiError::Message(
                        "unexpected anonymous session response".into(),
                    )),
                };
            }
        };
        if self
            .totals
            .scope
            .is_some_and(|scope| scope != (id, session.active_branch))
            || result
                .as_ref()
                .is_some_and(|(branch, _)| branch.id != session.active_branch)
        {
            // A branch switch overtook the snapshot. Poll the replacement
            // on the next tick without publishing the previous branch.
            return Ok(session);
        }
        self.finish_anonymous_count(id, result).await;
        Ok(session)
    }

    async fn finish_anonymous_count(
        &mut self,
        id: SessionId,
        result: Option<(Branch, SessionStats)>,
    ) {
        let report = std::mem::take(&mut self.totals.anonymous_report);
        self.totals.anonymous_pending = false;
        if let Some((branch, stats)) = &result
            && self.totals.scope == Some((id, branch.id))
        {
            // While browsing older messages we no longer have a window
            // to extend, but refresh still tracks the newest branch. A
            // snapshot at that head (or ahead of it) is authoritative.
            let shown = self
                .branch
                .as_ref()
                .filter(|shown| shown.id == branch.id && shown.session_id == id);
            let current = shown.is_some_and(|shown| {
                shown.head == branch.head || shown.context_revision < branch.context_revision
            });
            if self.viewing_older && shown.is_some() && !current {
                self.totals.counted = None;
                self.finish_totals(Ok(None)).await;
            } else {
                self.finish_totals(Ok(Some(Snapshot {
                    original: if current {
                        self.totals.head
                    } else {
                        branch.head
                    },
                    head: branch.head,
                    usage: stats.usage.clone(),
                    cursor: None,
                })))
                .await;
            }
        }
        self.send_totals(id).await;
        if report {
            let update = match result {
                Some((_, stats)) => Update::SessionStats {
                    session_id: id,
                    stats,
                },
                None => Update::SessionStatsFailed(id),
            };
            self.emit(update).await;
        }
    }

    /// Retry after a successful refresh with no active run. Repeated
    /// transient failures on the reader must not trigger a scan every tick.
    pub(super) async fn retry_idle_totals(&mut self, session: SessionId, branch: BranchId) {
        self.retry_idle_totals_at(session, branch, Instant::now())
            .await;
    }

    pub(super) async fn retry_idle_totals_at(
        &mut self,
        session: SessionId,
        branch: BranchId,
        now: Instant,
    ) {
        let due = matches!(self.totals.retry, Retry::WhenIdle)
            || matches!(self.totals.retry, Retry::After(at) if now >= at);
        if due
            && self.totals.scope == Some((session, branch))
            && !self.run.as_ref().is_some_and(|run| {
                matches!(
                    run.state,
                    quip_types::RunState::Running | quip_types::RunState::Waiting
                )
            })
        {
            self.begin_totals((session, branch), self.totals.head);
            self.totals.retry = Retry::Used;
            self.send_totals(session).await;
        }
    }

    async fn missed_totals(&mut self, session: SessionId, transient: bool) {
        if transient && matches!(self.totals.retry, Retry::Available) {
            self.totals.retry = Retry::WhenIdle;
        } else if transient && self.anonymous != Some(session) {
            self.totals.retry = Retry::After(Instant::now() + RETRY_DELAY);
        }
        if self.anonymous != Some(session) {
            // An active run can postpone the idle retry indefinitely.
            // Let the footer follow visible replies until a count succeeds.
            self.totals.counted = None;
            self.send_totals(session).await;
        }
    }

    pub(super) async fn finish_totals(&mut self, result: Count) {
        self.totals.pending = None;
        let Some((session, branch)) = self.totals.scope else {
            return;
        };
        let result = match result {
            Ok(Some(snapshot)) => snapshot,
            Err(TuiError::Runtime(RuntimeError::Remote(error)))
                if !quip_types::is_shutdown_refusal(&error)
                    && error.code != quip_types::ErrorCode::Busy =>
            {
                self.missed_totals(session, false).await;
                return;
            }
            _ => {
                self.missed_totals(session, true).await;
                return;
            }
        };
        if self.totals.head == result.head {
            self.totals.counted = Some(result.usage);
        } else if let Some(nodes) = self.window.nodes(branch)
            && let Some((tail, usage)) = extend(result.head, result.usage.clone(), nodes)
            && tail == self.totals.head
        {
            self.totals.counted = Some(usage);
        } else if self.totals.head == result.original {
            // Only the reader advanced. Skip replies it has already counted
            // when the next window catches up.
            self.totals.head = result.head;
            self.totals.counted = Some(result.usage);
        } else {
            // A newer page evicted the snapshot or both readers advanced.
            // Never pair a total for a different head with the current page.
            self.missed_totals(session, true).await;
            return;
        }
        self.totals.cursor = result.cursor;
        self.totals.retry = Retry::Available;
        self.send_totals(session).await;
    }

    async fn send_totals(&mut self, session_id: SessionId) {
        let usage = self
            .totals
            .counted
            .clone()
            .filter(|_| self.totals.scope.is_some_and(|(id, _)| id == session_id));
        let counting = self.anonymous == Some(session_id)
            && (self.totals.anonymous_pending
                || self.totals.anonymous_report
                || matches!(self.totals.retry, Retry::WhenIdle));
        let sent = Some((session_id, usage.clone(), counting));
        if self.totals.sent != sent {
            self.totals.sent = sent;
            self.emit(Update::Totals {
                session_id,
                usage,
                counting,
            })
            .await;
        }
    }
}

/// `usage`, the totals up to `tail`, plus what the nodes of `nodes` after
/// `tail` add, or `None` when `nodes` does not reach back to `tail`.
fn extend(
    tail: Option<NodeId>,
    mut usage: TokenUsage,
    nodes: &[ConversationNode],
) -> Option<(Option<NodeId>, TokenUsage)> {
    let start = match tail {
        Some(tail) => nodes.iter().position(|node| node.id == tail)? + 1,
        // An empty branch: the window must begin at its first node.
        None if nodes.first().is_none_or(|node| node.parent.is_none()) => 0,
        None => return None,
    };
    for node in &nodes[start..] {
        if let Some(more) = counted(node) {
            add(&mut usage, &more);
        }
    }
    Some((nodes.last().map(|node| node.id).or(tail), usage))
}

/// What `node` adds to the chat's token totals, as the daemon's session
/// statistics count it: the usage of an assistant reply, of an interrupted
/// one unless it only records an uncertain tool call, of a tool result, and
/// a usage entry an import kept. Input counts the whole prompt
/// ([`TokenUsage::prompt`]): a local model's usage holds the cached part
/// inside its input, and a Claude or Codex reply's and an imported entry's
/// beside it.
pub(crate) fn counted(node: &ConversationNode) -> Option<TokenUsage> {
    let (usage, cache_apart) = match &node.payload {
        NodePayload::Message(message) if matches!(message.role, Role::Assistant | Role::Tool) => (
            message.usage.as_ref()?,
            TokenUsage::cache_apart_for(message.model.as_deref()),
        ),
        NodePayload::InterruptedAssistant {
            usage,
            model,
            partial_response,
            ..
        } if partial_response.get("kind").and_then(Value::as_str) != Some("tool_uncertainty") => (
            usage.as_ref()?,
            TokenUsage::cache_apart_for(model.as_deref()),
        ),
        NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage)) => (usage, true),
        _ => return None,
    };
    Some(TokenUsage {
        input: usage.prompt(cache_apart),
        ..usage.clone()
    })
}

/// Adds `more` to `totals`, saturating as the statistics do.
pub(crate) fn add(totals: &mut TokenUsage, more: &TokenUsage) {
    totals.input = totals.input.saturating_add(more.input);
    totals.output = totals.output.saturating_add(more.output);
    totals.cache_read = totals.cache_read.saturating_add(more.cache_read);
    totals.cache_write = totals.cache_write.saturating_add(more.cache_write);
}
