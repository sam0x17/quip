use super::{Update, Worker, connect, exchange};
use crate::TuiError;
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    pin::Pin,
    time::Duration,
};

const SESSION_LIMIT: usize = 4096;

pub(crate) struct PickerRow {
    pub ephemeral: bool,
    pub session: Session,
    pub run: Option<Run>,
    pub shell: Option<SessionShellActivity>,
    pub goal: Option<GoalCard>,
    pub first_prompt: Option<String>,
    pub message_count: u64,
    pub coordination: PickerCoordination,
}

#[derive(Default)]
pub(crate) struct PickerCoordination {
    pub agent: Option<AgentCard>,
    pub background: SessionBackground,
    /// Held mail, open questions, deferred wakes and mail-started turns.
    pub mail: Option<MailBadges>,
    pub child_count: usize,
    pub active_descendants: usize,
    pub held_descendants: usize,
    pub closed_descendants: usize,
    pub project: Option<String>,
    pub depth: usize,
    descendant_rank: Option<u8>,
    descendant_updated_at: TimestampMs,
}

impl PickerCoordination {
    /// Collapse a branch only when every known assignment below it ended.
    /// A finished child may still have a working or paused child of its own.
    pub(crate) fn history_only(&self) -> bool {
        self.closed_descendants != 0 && self.active_descendants == 0 && self.held_descendants == 0
    }

    pub(crate) fn agent_counts(&self) -> String {
        let mut parts = Vec::new();
        let active = self.active_descendants;
        if active > 0 {
            let noun = if active == 1 { "agent" } else { "agents" };
            parts.push(format!("{active} active {noun}"));
        }
        let held = self.held_descendants;
        if held > 0 {
            let noun = if held == 1 { "agent" } else { "agents" };
            parts.push(format!("{held} {noun} on hold"));
        }
        if self.closed_descendants > 0 {
            parts.push(format!("Agent history ({})", self.closed_descendants));
        }
        parts.join(" · ")
    }

    pub(crate) fn state_label(&self) -> Option<&'static str> {
        Some(match self.agent.as_ref()?.state {
            AgentState::Pending => "queued",
            AgentState::Running => "running",
            AgentState::Waiting => "waiting",
            AgentState::Paused => "paused",
            AgentState::Complete => "complete",
            AgentState::Failed => "failed",
            AgentState::Cancelled => "cancelled",
        })
    }
}

impl PickerRow {
    fn new(session: Session) -> Self {
        Self {
            ephemeral: false,
            session,
            run: None,
            shell: None,
            goal: None,
            first_prompt: None,
            message_count: 0,
            coordination: PickerCoordination::default(),
        }
    }

    fn show_card(&mut self, card: SessionCard) {
        self.run = card.active_run;
        self.goal = card.goal;
        self.shell = card.shell;
        self.first_prompt = card.first_prompt;
        self.message_count = card.message_count;
        self.coordination.agent = card.agent;
        self.coordination.background = card.background;
        self.coordination.mail = card.mail;
    }

    pub(crate) fn matches_card(&self, card: &SessionCard) -> bool {
        self.run == card.active_run
            && self.goal == card.goal
            && self.shell == card.shell
            && self.first_prompt == card.first_prompt
            && self.message_count == card.message_count
            && self.coordination.agent == card.agent
            && self.coordination.background == card.background
            && self.coordination.mail == card.mail
    }

    pub(crate) fn rank(&self) -> u8 {
        self.session_rank()
            .min(self.coordination.descendant_rank.unwrap_or(4))
    }

    /// A reply from a closed assignment does not resume its work.
    pub(crate) fn assignment_closed(&self) -> bool {
        self.coordination
            .agent
            .as_ref()
            .is_some_and(|agent| agent.state.is_terminal())
    }

    fn session_rank(&self) -> u8 {
        if self.assignment_closed() {
            return 4;
        }
        if self.shell == Some(SessionShellActivity::Running)
            || self.coordination.background.running_job
        {
            return 0;
        }
        let run_rank = match self.run.as_ref().map(|run| run.state) {
            Some(RunState::Running) => 0,
            Some(RunState::Waiting) => 1,
            Some(RunState::Blocked | RunState::Interrupted) => 2,
            Some(RunState::Paused) => 3,
            _ => 4,
        };
        let goal_rank = match self.goal.as_ref().map(|goal| goal.status) {
            Some(GoalStatusKind::Running) => 0,
            Some(GoalStatusKind::Waiting) => 1,
            Some(GoalStatusKind::Blocked) => 2,
            Some(GoalStatusKind::Paused) => 3,
            _ => 4,
        };
        let agent_rank = match self.coordination.agent.as_ref().map(|agent| agent.state) {
            Some(AgentState::Running) => 0,
            Some(AgentState::Waiting | AgentState::Pending) => 1,
            Some(AgentState::Paused) => 3,
            _ => 4,
        };
        let timer_rank = if self.coordination.background.standalone_timer {
            1
        } else {
            4
        };
        run_rank.min(goal_rank).min(agent_rank).min(timer_rank)
    }

    pub(crate) fn last_activity(&self) -> TimestampMs {
        self.coordination
            .agent
            .as_ref()
            .map_or(self.session.updated_at, |agent| {
                self.session.updated_at.max(agent.updated_at)
            })
            .max(self.coordination.descendant_updated_at)
    }
}

enum WatchPage {
    Cards(Vec<SessionCardEntry>, Vec<SessionId>),
    Recent(Vec<Session>),
}

type Reading = Pin<Box<dyn Future<Output = Result<(Client, WatchPage), TuiError>> + Send + Sync>>;

/// Follow unfinished work in this snapshot. Refresh one page of cards
/// per second and periodically check just the newest session metadata
/// for chats that started work elsewhere. Never walk idle histories.
/// Closing the picker drops the socket and any request in flight.
#[derive(Default)]
pub(crate) struct PickerWatch {
    ids: VecDeque<SessionId>,
    observed: HashMap<SessionId, TimestampMs>,
    pages: u8,
    client: Option<Client>,
    reading: Option<Reading>,
    retry: bool,
}

impl PickerWatch {
    pub(crate) fn new(rows: &[PickerRow]) -> Self {
        let saved = rows.iter().filter(|row| !row.ephemeral);
        Self {
            ids: saved
                .clone()
                .filter(|row| row.session_rank() < 4)
                .map(|row| row.session.id)
                .collect(),
            observed: saved
                .map(|row| (row.session.id, row.session.updated_at))
                .collect(),
            ..Self::default()
        }
    }

    /// Watch the changed rows already in the picker. A newly created
    /// session joins the next listing, like changes outside the newest page.
    fn observe(&mut self, recent: Vec<Session>) {
        for session in recent {
            if let Some(seen) = self.observed.get_mut(&session.id)
                && session.updated_at > *seen
            {
                *seen = session.updated_at;
                if !self.ids.contains(&session.id) {
                    self.ids.push_back(session.id);
                }
            }
        }
    }

    /// A key or frame may interrupt this poll even after sending the request.
    pub(crate) async fn next(&mut self, paths: &RuntimePaths) -> Vec<SessionCardEntry> {
        if self.observed.is_empty() {
            return std::future::pending().await;
        }
        if self.reading.is_none() {
            let discover = self.ids.is_empty() || self.pages >= 5;
            let action = if discover {
                ClientAction::ListSessionPage {
                    before: None,
                    limit: 100,
                }
            } else {
                ClientAction::ListSessionCards {
                    ids: self.ids.iter().take(MAX_SESSION_CARDS).copied().collect(),
                }
            };
            let client = self.client.take();
            let paths = paths.clone();
            let delay = if self.retry || self.ids.is_empty() {
                5
            } else {
                1
            };
            self.reading = Some(Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                let mut client = match client {
                    Some(client) => client,
                    None => connect(&paths).await?,
                };
                let page = match exchange(&mut client, action).await? {
                    ServerResult::SessionCards { cards, more } if !discover => {
                        WatchPage::Cards(cards, more)
                    }
                    ServerResult::Sessions(recent) if discover => WatchPage::Recent(recent),
                    _ => return Err(TuiError::Message("Unexpected picker response.".into())),
                };
                Ok((client, page))
            }));
        }
        let result = self.reading.as_mut().expect("pending picker read").await;
        self.reading = None;
        let Ok((client, page)) = result else {
            self.retry = true;
            self.pages = 0;
            return Vec::new();
        };
        self.retry = false;
        self.client = Some(client);
        let (cards, more) = match page {
            WatchPage::Recent(recent) => {
                self.pages = 0;
                self.observe(recent);
                return Vec::new();
            }
            WatchPage::Cards(cards, more) => (cards, more),
        };
        self.track_cards(cards, more)
    }

    fn track_cards(
        &mut self,
        cards: Vec<SessionCardEntry>,
        more: Vec<SessionId>,
    ) -> Vec<SessionCardEntry> {
        self.pages += 1;
        let mut page: HashSet<_> = self
            .ids
            .drain(..self.ids.len().min(MAX_SESSION_CARDS))
            .collect();
        self.ids
            .extend(more.into_iter().filter(|id| page.remove(id)));
        let mut fresh = Vec::new();
        for entry in cards {
            if !page.remove(&entry.session_id) {
                continue;
            }
            let card = &entry.card;
            // A closed agent's answer to mail does not reopen its assignment.
            let unfinished = match &card.agent {
                Some(agent) => !agent.state.is_terminal(),
                None => {
                    card.active_run
                        .as_ref()
                        .is_some_and(|run| !run.state.is_terminal())
                        || card
                            .goal
                            .as_ref()
                            .is_some_and(|goal| !goal.status.is_terminal())
                        || card.shell == Some(SessionShellActivity::Running)
                        || !card.background.is_empty()
                }
            };
            if unfinished {
                self.ids.push_back(entry.session_id);
            }
            fresh.push(entry);
        }
        fresh
    }
}

impl PickerRow {
    /// Recompute ancestor counts and ranks only when a displayed card changes.
    pub(crate) fn refresh_cards(
        rows: &mut Vec<Self>,
        mut updates: HashMap<SessionId, SessionCard>,
    ) {
        let mut by_id = rows
            .drain(..)
            .map(|mut row| {
                if let Some(card) = updates.remove(&row.session.id) {
                    row.show_card(card);
                }
                let PickerCoordination {
                    agent,
                    background,
                    mail,
                    ..
                } = row.coordination;
                row.coordination = PickerCoordination {
                    agent,
                    background,
                    mail,
                    ..Default::default()
                };
                (row.session.id, row)
            })
            .collect();
        summarize_agents(&mut by_id);
        rows.extend(by_id.into_values());
    }
}

pub(super) async fn list_ephemeral(
    client: &mut quip_runtime::Client,
) -> Result<Vec<Session>, TuiError> {
    match exchange(client, ClientAction::ListEphemeral).await? {
        ServerResult::Sessions(mut sessions) => {
            sessions.retain(|session| !session.archived);
            Ok(sessions)
        }
        _ => Err(TuiError::Message(
            "unexpected ephemeral sessions response".into(),
        )),
    }
}

impl Worker {
    pub(super) async fn picker(&mut self) -> Result<(), TuiError> {
        let result = Box::pin(self.read_picker()).await;
        // The initial SSH picker and a picker opened after losing an
        // accepted draft have no attached chat to poll on reconnect.
        if self.paths.is_remote() || self.link.retry_picker {
            self.link.retry_picker = result.as_ref().is_err_and(|error| {
                self.is_outage(error) || (!self.paths.is_remote() && !refused(error))
            });
            if result.is_ok() {
                self.answered().await;
            }
        }
        result
    }

    async fn read_picker(&mut self) -> Result<(), TuiError> {
        let mut client = connect(&self.paths).await?;
        let mut rows = HashMap::<SessionId, PickerRow>::new();
        // Persistent chats newest first, the order their cards are read in.
        let mut listed = Vec::new();
        let mut before = None;
        loop {
            let ServerResult::Sessions(sessions) = exchange(
                &mut client,
                ClientAction::ListSessionPage { before, limit: 100 },
            )
            .await?
            else {
                return Err(TuiError::Message("unexpected sessions response".into()));
            };
            if sessions.is_empty() {
                break;
            }
            before = sessions.last().map(|session| SessionCursor {
                updated_at: session.updated_at,
                id: session.id,
            });
            for session in sessions.into_iter().filter(|session| !session.archived) {
                rows.entry(session.id).or_insert_with(|| {
                    listed.push(session.id);
                    PickerRow::new(session)
                });
                if rows.len() == SESSION_LIMIT {
                    break;
                }
            }
            if rows.len() == SESSION_LIMIT {
                self.emit(Update::Status(
                    "Picker shows the 4096 most recent chats; use /resume ID for an older chat."
                        .into(),
                ))
                .await;
                break;
            }
        }
        if !self.paths.is_remote() {
            for session in list_ephemeral(&mut client).await? {
                let mut row = PickerRow::new(session);
                row.ephemeral = true;
                rows.insert(row.session.id, row);
            }
        }
        let carded = read_cards(&mut client, &mut rows, listed).await?;
        let mut expired = Vec::new();
        let mut cards = true;
        for row in rows.values_mut() {
            if carded.contains(&row.session.id) {
                continue;
            }
            if cards || row.ephemeral {
                match exchange(
                    &mut client,
                    ClientAction::GetSessionCard {
                        session_id: row.session.id,
                    },
                )
                .await
                {
                    Ok(ServerResult::SessionCard(card)) => {
                        row.show_card(card);
                        continue;
                    }
                    Err(TuiError::Runtime(RuntimeError::Remote(error)))
                        if row.ephemeral && error.code == ErrorCode::NotFound =>
                    {
                        expired.push(row.session.id);
                        continue;
                    }
                    // Only a refusal leaves the connection to the reads of
                    // runs that follow; a reply that never came closed it.
                    Err(error) if row.ephemeral || !refused(&error) => return Err(error),
                    _ => cards = false,
                }
            }
            let ServerResult::ActiveRun(run) = exchange(
                &mut client,
                ClientAction::GetActiveRun {
                    session_id: row.session.id,
                },
            )
            .await?
            else {
                return Err(TuiError::Message("unexpected active-run response".into()));
            };
            row.run = run;
        }
        for id in expired {
            rows.remove(&id);
        }
        summarize_agents(&mut rows);
        let mut rows: Vec<_> = rows
            .into_values()
            .filter(|row| {
                !cards
                    || row.message_count > 0
                    || row.run.is_some()
                    || row.shell.is_some()
                    || !row.coordination.background.is_empty()
                    || row.goal.is_some()
                    || row.coordination.agent.is_some()
                    || row.coordination.child_count > 0
                    || !row.session.name.is_empty()
            })
            .collect();
        rows.sort_by_key(|row| (row.rank(), Reverse(row.last_activity()), row.session.id));
        self.emit(Update::Picker(rows)).await;
        Ok(())
    }
}

/// Reads the cards of the persistent chats in `listed`, in that order, up to
/// [`MAX_SESSION_CARDS`] in one request, and returns the chats it read. A
/// chat the daemon no longer holds keeps no card. Once the daemon refuses a
/// request, or its reply is not a card list or reads nothing, the chats not
/// yet read are left to `GetSessionCard`, one request each, as an older
/// picker read them all. A request that gets no reply in time, loses its
/// connection or finds the daemon stopping fails the picker, as a failed
/// read of the chat list does, since its connection is gone or the daemon
/// takes no more requests.
async fn read_cards(
    client: &mut quip_runtime::Client,
    rows: &mut HashMap<SessionId, PickerRow>,
    mut listed: Vec<SessionId>,
) -> Result<HashSet<SessionId>, TuiError> {
    listed.retain(|id| rows.get(id).is_some_and(|row| !row.ephemeral));
    let mut carded = HashSet::new();
    while !listed.is_empty() {
        let ids: Vec<_> = listed
            .drain(..listed.len().min(MAX_SESSION_CARDS))
            .collect();
        let (cards, more) =
            match exchange(client, ClientAction::ListSessionCards { ids: ids.clone() }).await {
                Ok(ServerResult::SessionCards { cards, more }) => (cards, more),
                Ok(_) => break,
                Err(error) if refused(&error) => break,
                Err(error) => return Err(error),
            };
        let later: HashSet<_> = more.into_iter().collect();
        let (deferred, read): (Vec<_>, Vec<_>) = ids.into_iter().partition(|id| later.contains(id));
        // A reply holds at least its first card, so one that leaves every
        // chat for later would never end.
        if read.is_empty() {
            break;
        }
        for entry in cards {
            if let Some(row) = rows.get_mut(&entry.session_id) {
                row.show_card(entry.card);
            }
        }
        carded.extend(read);
        listed.splice(0..0, deferred);
    }
    Ok(carded)
}

/// Whether the daemon answered `error` and still takes requests on the
/// connection: a refusal, but not that of a daemon draining to stop.
fn refused(error: &TuiError) -> bool {
    matches!(error, TuiError::Runtime(RuntimeError::Remote(error)) if !is_shutdown_refusal(error))
}

fn summarize_agents(rows: &mut HashMap<SessionId, PickerRow>) {
    let children: Vec<_> = rows
        .values()
        .filter_map(|row| {
            row.coordination.agent.as_ref()?;
            let root = rows.get(&row.session.root_id);
            Some((
                row.session.id,
                row.session.parent_id?,
                row.session.root_id,
                row.session_rank(),
                row.last_activity(),
                root.map(|root| root.session.cwd.clone()),
            ))
        })
        .collect();
    for (id, mut parent, root, rank, activity, project) in children {
        let mut depth = 0;
        for distance in 0..rows.len() {
            let Some(row) = rows.get_mut(&parent) else {
                break;
            };
            if row.session.root_id != root {
                break;
            }
            depth += 1;
            if distance == 0 {
                row.coordination.child_count += 1;
            }
            // Every entry here is an agent. Only a terminal assignment
            // has no work rank, even while answering a follow-up.
            match rank {
                0 | 1 => row.coordination.active_descendants += 1,
                2 | 3 => row.coordination.held_descendants += 1,
                _ => row.coordination.closed_descendants += 1,
            }
            row.coordination.descendant_updated_at =
                row.coordination.descendant_updated_at.max(activity);
            let prior = row.coordination.descendant_rank.unwrap_or(4);
            row.coordination.descendant_rank = Some(prior.min(rank));
            let Some(next) = row.session.parent_id else {
                break;
            };
            parent = next;
        }
        if let Some(row) = rows.get_mut(&id) {
            row.coordination.project = project;
            row.coordination.depth = depth;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: SessionId, root: SessionId, parent: Option<SessionId>, project: &str) -> PickerRow {
        PickerRow::new(Session {
            id,
            root_id: root,
            parent_id: parent,
            copied_from: None,
            cwd: project.into(),
            name: String::new(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        })
    }

    #[test]
    fn picker_detects_new_activity_in_known_idle_chats_from_recent_metadata() {
        let root = SessionId::new();
        let private = SessionId::new();
        let mut ephemeral = row(private, private, None, "/project");
        ephemeral.ephemeral = true;
        ephemeral.shell = Some(SessionShellActivity::Running);
        let mut watch = PickerWatch::new(&[row(root, root, None, "/project"), ephemeral]);
        assert!(watch.ids.is_empty());
        let mut changed = row(root, root, None, "/project").session;
        watch.observe(vec![changed.clone()]);
        assert!(watch.ids.is_empty());
        changed.updated_at += 1;
        watch.observe(vec![changed.clone(), changed.clone()]);
        assert_eq!(watch.ids, [root]);
        watch.ids.clear();
        watch.observe(vec![changed]);
        assert!(watch.ids.is_empty());
    }

    #[tokio::test]
    async fn picker_follows_open_assignments_and_running_chats_until_their_last_reply() {
        use crate::network::tests::{fixture, read_request, reply};
        use tokio::io::BufReader;
        let (_directory, paths, listener) = fixture();
        let root = SessionId::new();
        let child = SessionId::new();
        let agent = |state| AgentCard {
            objective: "Check".into(),
            state,
            model: "fixture".into(),
            updated_at: 2,
        };
        let mut working = row(child, root, Some(root), "/child");
        working.coordination.agent = Some(agent(AgentState::Waiting));
        let mut done = row(SessionId::new(), root, Some(root), "/done");
        done.coordination.agent = Some(agent(AgentState::Complete));
        let ordinary = SessionId::new();
        let mut chat = row(ordinary, ordinary, None, "/elsewhere");
        chat.shell = Some(SessionShellActivity::Running);
        let mut watch = PickerWatch::new(&[working, done, chat, row(root, root, None, "/project")]);
        assert_eq!(watch.ids, [child, ordinary]);
        let receive = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let request = read_request(&mut stream).await;
            assert!(
                matches!(&request.action, ClientAction::ListSessionCards { ids } if ids == &[child, ordinary])
            );
            (stream, request)
        };
        let (mut stream, request) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                res = receive => res,
                _ = watch.next(&paths) => panic!("returned before the reply"),
            }
        })
        .await
        .unwrap();
        // Simulate a key between request and reply. The next poll must
        // finish that read without duplicating the request.
        let entry = SessionCardEntry {
            session_id: child,
            card: SessionCard {
                active_run: None,
                shell: None,
                background: SessionBackground::default(),
                message_count: 1,
                first_prompt: None,
                goal: None,
                mail: None,
                agent: Some(agent(AgentState::Complete)),
            },
        };
        let stopped = SessionCardEntry {
            session_id: ordinary,
            card: SessionCard {
                shell: Some(SessionShellActivity::Finished),
                agent: None,
                ..entry.card.clone()
            },
        };
        reply(
            &mut stream,
            &request,
            ServerResult::SessionCards {
                cards: vec![entry.clone(), stopped.clone()],
                more: vec![],
            },
        )
        .await;
        let result = tokio::time::timeout(Duration::from_secs(2), watch.next(&paths))
            .await
            .unwrap();
        assert_eq!(result, vec![entry, stopped]);
        assert!(watch.ids.is_empty() && watch.client.is_some() && watch.reading.is_none());
    }

    #[test]
    fn picker_watches_job_and_timer_cards_until_each_one_stops() {
        let job = SessionId::new();
        let timer = SessionId::new();
        let card = |session_id, active| SessionCardEntry {
            session_id,
            card: SessionCard {
                active_run: None,
                shell: None,
                background: SessionBackground {
                    running_job: active && session_id == job,
                    standalone_timer: active && session_id == timer,
                },
                message_count: 1,
                first_prompt: None,
                goal: None,
                mail: None,
                agent: None,
            },
        };
        let chats = [job, timer].map(|id| {
            let mut chat = row(id, id, None, "/work");
            chat.show_card(card(id, true).card);
            chat
        });
        let mut watch = PickerWatch::new(&chats);
        assert_eq!(watch.ids, [job, timer]);
        let first = watch.track_cards(vec![card(job, true), card(timer, true)], vec![]);
        assert_eq!(first.len(), 2);
        assert_eq!(watch.ids, [job, timer]);
        let second = watch.track_cards(vec![card(job, false), card(timer, true)], vec![]);
        assert_eq!(second.len(), 2);
        assert_eq!(watch.ids, [timer]);
        let last = watch.track_cards(vec![card(timer, false)], vec![]);
        assert_eq!(last.len(), 1);
        assert!(watch.ids.is_empty());
    }

    #[test]
    fn a_finished_child_stays_in_history_without_promoting_the_chat() {
        let root = SessionId::new();
        let child = SessionId::new();
        let mut entry = row(child, root, Some(root), "/child");
        entry.coordination.agent = Some(AgentCard {
            objective: "Cold read".into(),
            state: AgentState::Complete,
            model: "fixture".into(),
            updated_at: 2,
        });
        entry.run = Some(Run {
            id: RunId::new(),
            session_id: child,
            branch_id: entry.session.active_branch,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry: Default::default(),
        });
        let mut rows = HashMap::from([(root, row(root, root, None, "/project")), (child, entry)]);
        summarize_agents(&mut rows);
        assert_eq!(rows[&root].coordination.child_count, 1);
        assert_eq!(rows[&root].coordination.active_descendants, 0);
        assert!(rows[&root].coordination.history_only());
        assert_eq!(rows[&root].coordination.agent_counts(), "Agent history (1)");
        assert_eq!(rows[&root].rank(), 4);
        assert_eq!(rows[&child].coordination.state_label(), Some("complete"));
        assert_eq!(rows[&child].rank(), 4);
    }

    #[test]
    fn a_paused_grandchild_keeps_its_finished_parent_visible() {
        let root = SessionId::new();
        let child = SessionId::new();
        let grandchild = SessionId::new();
        let mut rows = HashMap::from([(root, row(root, root, None, "/project"))]);
        for (id, parent, state) in [
            (child, root, AgentState::Failed),
            (grandchild, child, AgentState::Paused),
        ] {
            let mut entry = row(id, root, Some(parent), "/project");
            entry.coordination.agent = Some(AgentCard {
                objective: "Review".into(),
                state,
                model: "fixture".into(),
                updated_at: 2,
            });
            rows.insert(id, entry);
        }
        summarize_agents(&mut rows);
        assert!(!rows[&root].coordination.history_only());
        assert!(!rows[&child].coordination.history_only());
        assert_eq!(
            rows[&root].coordination.agent_counts(),
            "1 agent on hold · Agent history (1)"
        );
    }

    #[test]
    fn a_detached_grandchild_promotes_its_parent_and_root() {
        let root = SessionId::new();
        let child = SessionId::new();
        let grandchild = SessionId::new();
        let old_chat = SessionId::new();
        let objective = "Inspect the failing test".to_owned();
        let card = |state, updated_at| AgentCard {
            objective: objective.clone(),
            state,
            model: "fixture".into(),
            updated_at,
        };
        let mut rows = HashMap::from([
            (root, row(root, root, None, "/project")),
            (child, row(child, root, Some(root), "/child")),
            (
                grandchild,
                row(grandchild, root, Some(child), "/grandchild"),
            ),
            (old_chat, row(old_chat, old_chat, None, "/older")),
        ]);
        rows.get_mut(&child).unwrap().coordination.agent = Some(card(AgentState::Complete, 2));
        rows.get_mut(&grandchild).unwrap().coordination.agent = Some(card(AgentState::Waiting, 3));
        summarize_agents(&mut rows);

        let card = &rows[&root];
        assert_eq!(card.rank(), 1);
        assert_eq!(card.last_activity(), 3);
        assert_eq!(card.coordination.child_count, 1);
        assert_eq!(card.coordination.active_descendants, 1);
        assert!(!card.coordination.history_only());
        assert_eq!(
            card.coordination.agent_counts(),
            "1 active agent · Agent history (1)"
        );
        assert!(!rows[&child].coordination.history_only());
        assert_eq!(rows[&child].rank(), 1);
        assert_eq!(rows[&grandchild].coordination.depth, 2);
        assert_eq!(
            rows[&grandchild].coordination.project.as_deref(),
            Some("/project")
        );
        assert_eq!(rows[&old_chat].rank(), 4);
    }
}
