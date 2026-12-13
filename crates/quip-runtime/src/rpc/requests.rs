//! The requests in flight: their IDs, lanes and cancellation, and the order
//! of the commands that change the chat.
//!
//! A request with an `id` may not share it with another in flight. At most
//! [`MAX_RPC_IN_FLIGHT`] requests outside the control lane run at once; more
//! fail with `busy` straight away, while stdin keeps being read so `cancel`
//! still arrives. Cancelling sets a flag the request's task watches. A
//! request that has produced its result is no longer cancelled, and `cancel`
//! reports it completed.
//!
//! Commands that change the chat run one at a time, in the order they were
//! read, so the process never races itself into a revision conflict. Until
//! one sends its durable command to the daemon it can be cancelled; from
//! then on `cancel` answers `too_late` and the command completes, so a
//! cancelled change is never left half known. A read waits for the changes
//! read before it, so it reads the chat they bound and what they changed,
//! but holds up neither other reads nor the changes read after it.
//!
//! A background job, as `compact` and `bash` are, takes its place in that
//! order only for its start step and gives it up once the daemon runs the
//! job, so later changes need not wait for the job to end. Once started,
//! `cancel` asks the job itself to stop, and the job answers. So does an
//! `abort` once it has asked the turn to pause: `cancel` then stops only its
//! wait, and it answers that the pause stays requested.
//!
//! `prompt`, `steer`, `follow_up` and `resume_run` are admitted as turn
//! input. An `abort` stops the turn input read before it: what has not sent
//! its durable command is cancelled, and what the daemon refused because the
//! chat changed, which sends a new command once it has read the chat again,
//! fails `cancelled` before sending it. Turn input read after the `abort`
//! is left alone.

use quip_types::rpc::{MAX_RPC_IN_FLIGHT, RpcError, RpcErrorCode};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

/// IDs of finished requests `cancel` can still name as completed.
const REMEMBERED: usize = 1024;

/// How a request runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// `hello`, `ping`, `cancel` and `abort`: run at once and are not
    /// counted against the in-flight limit. Cancelling one stops only its
    /// wait in this process.
    Control,
    /// Reads on a general daemon connection, once the changes read before
    /// them are answered. Cancelling one drops its daemon request, which
    /// closes that connection.
    Read,
    /// Reads with large results, which also take one of
    /// [`RPC_LARGE_RESULT_PERMITS`](quip_types::rpc::RPC_LARGE_RESULT_PERMITS).
    Large,
    /// Commands that change the chat or bind another, prompts and queued
    /// messages, one at a time in the order they were read. Cancelling one
    /// stops it only before it sends its durable command.
    Mutation,
    /// Exports, which wait for the changes read before them, then run beside
    /// later ones as large results. Cancelling one stops its transfer.
    Job,
    /// Jobs the daemon runs, as `compact` and `bash` are: they start in the
    /// order of the changes, then give up their place and wait outside it.
    /// Cancelling one before it starts stops it; after it sent its start,
    /// the job stops itself and answers.
    Background,
}

/// What `cancel` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelState {
    /// The request stops and answers `cancelled`.
    Cancelled,
    /// The request sent its durable command and completes.
    TooLate,
    /// The request finished and answered, or is answering.
    Completed,
    /// No request in flight or recently finished has this ID.
    NotFound,
}

impl CancelState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::TooLate => "too_late",
            Self::Completed => "completed",
            Self::NotFound => "not_found",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Id(String),
    /// A request without an `id`, which nothing can cancel.
    Anonymous(u64),
}

struct Entry {
    /// When the request was read: requests are numbered from 1 in order.
    seq: u64,
    lane: Lane,
    cancel: watch::Sender<bool>,
    done: bool,
    /// A change sent its durable command to the daemon.
    submitted: bool,
    /// Turn input, which `abort` cancels until it is submitted.
    turn: bool,
}

#[derive(Default)]
struct Table {
    live: HashMap<Key, Entry>,
    counted: usize,
    anonymous: u64,
    /// The number of the last request read.
    read: u64,
    finished: VecDeque<String>,
    finished_ids: HashSet<String>,
}

pub(crate) struct Requests {
    table: Mutex<Table>,
    /// Turn input numbered below this was aborted. It only grows.
    aborted_before: watch::Sender<u64>,
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            table: Mutex::default(),
            aborted_before: watch::channel(0).0,
        }
    }
}

/// A request's place in flight, released when dropped.
pub(crate) struct Ticket {
    requests: Arc<Requests>,
    key: Key,
    seq: u64,
    lane: Lane,
    counted: bool,
    cancelled: watch::Receiver<bool>,
}

impl Requests {
    /// Admits a request, or fails with `duplicate_id` or `busy`.
    pub fn admit(self: &Arc<Self>, id: Option<&str>, lane: Lane) -> Result<Ticket, RpcError> {
        self.enter(id, lane, false)
    }

    /// Admits turn input, a `prompt`, `steer`, `follow_up` or `resume_run`,
    /// which [`Requests::abort_turns`] cancels until it is submitted.
    pub fn admit_turn(self: &Arc<Self>, id: Option<&str>, lane: Lane) -> Result<Ticket, RpcError> {
        self.enter(id, lane, true)
    }

    fn enter(
        self: &Arc<Self>,
        id: Option<&str>,
        lane: Lane,
        turn: bool,
    ) -> Result<Ticket, RpcError> {
        let mut table = self.table.lock().expect("request table lock");
        let key = match id {
            Some(id) => {
                let key = Key::Id(id.to_owned());
                if table.live.contains_key(&key) {
                    return Err(RpcError::new(
                        RpcErrorCode::DuplicateId,
                        format!("Another request in flight has the id {id:?}"),
                    ));
                }
                key
            }
            None => {
                table.anonymous += 1;
                Key::Anonymous(table.anonymous)
            }
        };
        let counted = lane != Lane::Control;
        if counted && table.counted >= MAX_RPC_IN_FLIGHT {
            return Err(RpcError::new(
                RpcErrorCode::Busy,
                format!(
                    "{MAX_RPC_IN_FLIGHT} requests are in flight; send this one again after one is answered"
                ),
            ));
        }
        if counted {
            table.counted += 1;
        }
        table.read += 1;
        let seq = table.read;
        let (cancel, cancelled) = watch::channel(false);
        table.live.insert(
            key.clone(),
            Entry {
                seq,
                lane,
                cancel,
                done: false,
                submitted: false,
                turn,
            },
        );
        Ok(Ticket {
            requests: self.clone(),
            key,
            seq,
            lane,
            counted,
            cancelled,
        })
    }

    /// Cancels the request in flight with this ID.
    pub fn cancel(&self, id: &str) -> CancelState {
        let table = self.table.lock().expect("request table lock");
        match table.live.get(&Key::Id(id.to_owned())) {
            Some(entry) if entry.done => CancelState::Completed,
            Some(entry) if entry.lane == Lane::Mutation && entry.submitted => CancelState::TooLate,
            Some(entry) => {
                entry.cancel.send_replace(true);
                CancelState::Cancelled
            }
            None if table.finished_ids.contains(id) => CancelState::Completed,
            None => CancelState::NotFound,
        }
    }

    /// The number the next request read takes: an `abort` from a signal
    /// stops the turn input numbered below it.
    pub fn next_seq(&self) -> u64 {
        self.table.lock().expect("request table lock").read + 1
    }

    /// Stops the turn input numbered below `before`, as `abort` does, and
    /// returns how many requests it cancelled: each that has not sent its
    /// durable command answers `cancelled`, and one that has is left to
    /// finish but cannot send another, as after the daemon refused it.
    pub fn abort_turns(&self, before: u64) -> usize {
        let table = self.table.lock().expect("request table lock");
        self.aborted_before.send_if_modified(|aborted| {
            let later = before > *aborted;
            if later {
                *aborted = before;
            }
            later
        });
        let mut cancelled = 0;
        for entry in table.live.values() {
            if entry.turn
                && entry.seq < before
                && !entry.submitted
                && !entry.done
                && !*entry.cancel.borrow()
            {
                entry.cancel.send_replace(true);
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Requests in flight outside the control lane.
    #[cfg(test)]
    fn counted(&self) -> usize {
        self.table.lock().unwrap().counted
    }
}

impl Ticket {
    /// When the request was read; see [`Requests::abort_turns`].
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Resolves when an `abort` read after this turn input stops it. Never
    /// resolves otherwise.
    pub async fn aborted(&self) {
        let mut aborted = self.requests.aborted_before.subscribe();
        if aborted.wait_for(|before| *before > self.seq).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Resolves when `cancel` names this request. Never resolves for a
    /// request that was not cancelled.
    pub async fn cancelled(&self) {
        let mut cancelled = self.cancelled.clone();
        if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Resolves when the request is to stop where it is: when `cancel`
    /// names it, unless it answers its own cancel: a background job that
    /// sent its start, which watches [`Ticket::cancelled`] and stops the job
    /// itself, or a control command that took effect.
    pub async fn stopped(&self) {
        self.cancelled().await;
        if self.answers_own_cancel() && self.entry(|entry| entry.submitted) {
            std::future::pending::<()>().await;
        }
    }

    /// Whether, once submitted, the request answers a `cancel` itself.
    fn answers_own_cancel(&self) -> bool {
        matches!(self.lane, Lane::Background | Lane::Control)
    }

    /// Marks the request as no longer turn input, as a `prompt` that runs an
    /// extension command is not: `abort` leaves it running.
    pub fn not_turn_input(&self) {
        let mut table = self.requests.table.lock().expect("request table lock");
        if let Some(entry) = table.live.get_mut(&self.key) {
            entry.turn = false;
        }
    }

    fn entry<T>(&self, read: impl FnOnce(&Entry) -> T) -> T {
        let table = self.requests.table.lock().expect("request table lock");
        read(
            table
                .live
                .get(&self.key)
                .expect("a ticket's entry lives until it is dropped"),
        )
    }

    /// Marks a change as sending its durable command: from now on `cancel`
    /// answers `too_late` and the request completes. A background job marks
    /// its start the same way, after which `cancel` asks the job to stop,
    /// and so does a control command that takes effect, after which `cancel`
    /// stops only its wait. Fails with `cancelled` when a `cancel` or an
    /// `abort` came first, so the command is never sent: for turn input, an
    /// `abort` read after it at any time before.
    pub fn submit(&self) -> Result<(), RpcError> {
        let mut table = self.requests.table.lock().expect("request table lock");
        let entry = table
            .live
            .get_mut(&self.key)
            .expect("a ticket's entry lives until it is dropped");
        let aborted = entry.turn && entry.seq < *self.requests.aborted_before.borrow();
        if *entry.cancel.borrow() || aborted {
            return Err(cancelled());
        }
        entry.submitted = true;
        Ok(())
    }

    /// Marks a change whose command the daemon refused, applying nothing,
    /// as not sent: `cancel` stops it again until it sends the next.
    pub fn reopen(&self) {
        let mut table = self.requests.table.lock().expect("request table lock");
        if let Some(entry) = table.live.get_mut(&self.key) {
            entry.submitted = false;
        }
    }

    /// Marks the request answered with its result, so a later `cancel`
    /// reports it completed. False when a `cancel` came first, in which case
    /// the request answers `cancelled` as that `cancel` reported. A
    /// background job that started, or a control command that took effect,
    /// gave its own answer to the `cancel`, so its result stands.
    pub fn finish(&self) -> bool {
        let answers = self.answers_own_cancel();
        let mut table = self.requests.table.lock().expect("request table lock");
        let entry = table
            .live
            .get_mut(&self.key)
            .expect("a ticket's entry lives until it is dropped");
        let answered = answers && entry.submitted;
        if *entry.cancel.borrow() && !answered {
            return false;
        }
        entry.done = true;
        true
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut table = self.requests.table.lock().expect("request table lock");
        table.live.remove(&self.key);
        if self.counted {
            table.counted -= 1;
        }
        if let Key::Id(id) = &self.key
            && table.finished_ids.insert(id.clone())
        {
            table.finished.push_back(id.clone());
            if table.finished.len() > REMEMBERED
                && let Some(oldest) = table.finished.pop_front()
            {
                table.finished_ids.remove(&oldest);
            }
        }
    }
}

/// The answer a cancelled request gives.
pub(crate) fn cancelled() -> RpcError {
    RpcError::new(RpcErrorCode::Cancelled, "Request cancelled")
}

/// The order of the mutation lane: each command takes its place when it is
/// read and runs once every command read before it has finished or been
/// cancelled. A read takes no place and waits for the places taken before
/// it.
pub(crate) struct Order {
    state: Mutex<(u64, VecDeque<u64>)>,
    /// Bumped whenever a place is given up.
    moved: watch::Sender<u64>,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            moved: watch::channel(0).0,
        }
    }
}

/// A command's place in the [`Order`], given up when dropped.
pub(crate) struct Place {
    order: Arc<Order>,
    id: u64,
}

/// The place a command holds in the [`Order`], if any. A command that holds
/// one can give it up early with [`Slot::leave`], as a background job does
/// once it has started.
pub(crate) struct Slot(Option<Place>);

impl Slot {
    /// No place, for the commands that change nothing.
    pub fn empty() -> Self {
        Self(None)
    }

    /// The next place in `order`.
    pub fn take(order: &Arc<Order>) -> Self {
        Self(Some(order.enter()))
    }

    /// Resolves once every place taken before this one is given up, at once
    /// when it holds none.
    pub async fn ready(&self) {
        if let Some(place) = &self.0 {
            place.ready().await;
        }
    }

    /// Gives up the place, so the commands read after it run.
    pub fn leave(&mut self) {
        self.0 = None;
    }
}

impl Order {
    /// Takes the next place.
    pub fn enter(self: &Arc<Self>) -> Place {
        let mut state = self.state.lock().expect("order lock");
        state.0 += 1;
        let id = state.0;
        state.1.push_back(id);
        Place {
            order: self.clone(),
            id,
        }
    }

    /// What a read waits for: the places taken so far.
    pub fn behind(self: &Arc<Self>) -> Behind {
        Behind {
            order: self.clone(),
            last: self.state.lock().expect("order lock").0,
        }
    }

    /// The earliest place still taken. Places are kept in the order they
    /// were taken.
    fn first(&self) -> Option<u64> {
        self.state.lock().expect("order lock").1.front().copied()
    }
}

/// A read's wait for the places taken before it was read. It holds no place
/// itself, so reads never wait for one another, and a change read after a
/// read never waits for it.
pub(crate) struct Behind {
    order: Arc<Order>,
    /// The last place taken before the read.
    last: u64,
}

impl Behind {
    /// Resolves once every place taken before the read is given up.
    pub async fn ready(&self) {
        let mut moved = self.order.moved.subscribe();
        while self.order.first().is_some_and(|first| first <= self.last) {
            // The sender lives as long as the order this wait holds.
            let _ = moved.changed().await;
        }
    }
}

impl Place {
    /// Resolves once every place taken before this one is given up.
    pub async fn ready(&self) {
        let mut moved = self.order.moved.subscribe();
        while self.order.first() != Some(self.id) {
            // The sender lives as long as the order this place holds.
            let _ = moved.changed().await;
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut state = self.order.state.lock().expect("order lock");
        state.1.retain(|id| *id != self.id);
        drop(state);
        self.order.moved.send_modify(|moved| *moved += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ids_in_flight_cannot_be_reused_until_answered() {
        let requests = Arc::new(Requests::default());
        let first = requests.admit(Some("r1"), Lane::Read).unwrap();
        let duplicate = requests.admit(Some("r1"), Lane::Control).err().unwrap();
        assert_eq!(duplicate.code, RpcErrorCode::DuplicateId);
        // The original is unaffected and can still be cancelled.
        assert_eq!(requests.cancel("r1"), CancelState::Cancelled);
        drop(first);
        drop(requests.admit(Some("r1"), Lane::Read).unwrap());
        // Requests without an id never collide.
        let _a = requests.admit(None, Lane::Read).unwrap();
        let _b = requests.admit(None, Lane::Read).unwrap();
    }

    #[test]
    fn the_thirty_third_counted_request_is_busy_but_control_requests_still_run() {
        let requests = Arc::new(Requests::default());
        let tickets: Vec<_> = (0..MAX_RPC_IN_FLIGHT)
            .map(|n| {
                let lane = if n % 2 == 0 { Lane::Read } else { Lane::Large };
                requests.admit(Some(&n.to_string()), lane).unwrap()
            })
            .collect();
        assert_eq!(requests.counted(), MAX_RPC_IN_FLIGHT);
        let busy = requests.admit(Some("one more"), Lane::Read).err().unwrap();
        assert_eq!(busy.code, RpcErrorCode::Busy);
        assert!(busy.code.retryable());
        let cancel = requests.admit(Some("cancel"), Lane::Control).unwrap();
        assert_eq!(requests.counted(), MAX_RPC_IN_FLIGHT);
        drop(cancel);
        drop(tickets);
        assert_eq!(requests.counted(), 0);
        requests.admit(Some("one more"), Lane::Read).unwrap();
    }

    #[test]
    fn cancel_reports_in_flight_finished_and_unknown_requests() {
        let requests = Arc::new(Requests::default());
        assert_eq!(requests.cancel("nothing"), CancelState::NotFound);
        let ticket = requests.admit(Some("slow"), Lane::Large).unwrap();
        assert!(ticket.finish());
        // Answering: the result stands.
        assert_eq!(requests.cancel("slow"), CancelState::Completed);
        drop(ticket);
        assert_eq!(requests.cancel("slow"), CancelState::Completed);
        // Only the most recent finished IDs are remembered.
        for n in 0..REMEMBERED {
            drop(
                requests
                    .admit(Some(&format!("later {n}")), Lane::Read)
                    .unwrap(),
            );
        }
        assert_eq!(requests.cancel("slow"), CancelState::NotFound);
        assert_eq!(requests.cancel("later 1"), CancelState::Completed);
    }

    #[test]
    fn a_change_can_be_cancelled_until_it_sends_its_command() {
        let requests = Arc::new(Requests::default());
        let preparing = requests.admit(Some("rename"), Lane::Mutation).unwrap();
        assert_eq!(requests.cancel("rename"), CancelState::Cancelled);
        assert_eq!(
            preparing.submit().unwrap_err().code,
            RpcErrorCode::Cancelled,
            "a cancelled change never sends its command"
        );
        assert!(!preparing.finish());
        drop(preparing);

        let sent = requests.admit(Some("model"), Lane::Mutation).unwrap();
        sent.submit().unwrap();
        // A second submission, as a retry after a conflict, still stands.
        sent.submit().unwrap();
        assert_eq!(requests.cancel("model"), CancelState::TooLate);
        assert_eq!(requests.cancel("model"), CancelState::TooLate);
        assert!(sent.finish(), "the change completes with its result");
        assert_eq!(requests.cancel("model"), CancelState::Completed);
        drop(sent);

        // An export stops whenever it is cancelled.
        let export = requests.admit(Some("export"), Lane::Job).unwrap();
        export.submit().unwrap();
        assert_eq!(requests.cancel("export"), CancelState::Cancelled);
        assert_eq!(CancelState::TooLate.name(), "too_late");
    }

    #[tokio::test]
    async fn a_started_job_answers_its_own_cancel() {
        let requests = Arc::new(Requests::default());
        // Before it starts, a job stops where it is.
        let waiting = requests.admit(Some("compact"), Lane::Background).unwrap();
        assert_eq!(requests.cancel("compact"), CancelState::Cancelled);
        tokio::time::timeout(Duration::from_secs(1), waiting.stopped())
            .await
            .expect("a job that has not started stops at once");
        assert_eq!(waiting.submit().unwrap_err().code, RpcErrorCode::Cancelled);
        assert!(!waiting.finish());
        drop(waiting);

        let started = requests.admit(Some("bash"), Lane::Background).unwrap();
        started.submit().unwrap();
        assert_eq!(
            requests.cancel("bash"),
            CancelState::Cancelled,
            "a started job is asked to stop, never refused"
        );
        tokio::time::timeout(Duration::from_secs(1), started.cancelled())
            .await
            .expect("the job sees the cancel");
        let stopped = tokio::time::timeout(Duration::from_millis(30), started.stopped());
        assert!(stopped.await.is_err(), "the job is not dropped");
        assert!(started.finish(), "the job's own answer stands");
        assert_eq!(requests.cancel("bash"), CancelState::Completed);
    }

    #[tokio::test]
    async fn abort_cancels_only_turn_input_that_has_not_sent_its_command() {
        let requests = Arc::new(Requests::default());
        let preparing = requests.admit_turn(Some("prompt"), Lane::Mutation).unwrap();
        let sent = requests.admit_turn(Some("steer"), Lane::Mutation).unwrap();
        sent.submit().unwrap();
        let command = requests
            .admit_turn(Some("command"), Lane::Mutation)
            .unwrap();
        command.not_turn_input();
        let rename = requests.admit(Some("rename"), Lane::Mutation).unwrap();
        let cancelled = requests.admit_turn(None, Lane::Mutation).unwrap();
        cancelled.submit().unwrap();
        let answered = requests
            .admit_turn(Some("answered"), Lane::Mutation)
            .unwrap();
        assert!(answered.finish());

        assert_eq!(requests.abort_turns(requests.next_seq()), 1);
        tokio::time::timeout(Duration::from_secs(1), preparing.stopped())
            .await
            .expect("the prompt being prepared stops");
        assert_eq!(
            preparing.submit().unwrap_err().code,
            RpcErrorCode::Cancelled
        );
        assert!(!preparing.finish(), "it answers cancelled");
        // What sent its command finishes, and the rest is no turn input.
        for ticket in [&sent, &command, &rename, &answered] {
            let stopped = tokio::time::timeout(Duration::from_millis(30), ticket.stopped());
            assert!(stopped.await.is_err());
        }
        assert!(sent.finish() && command.finish() && rename.finish());
        assert_eq!(
            requests.abort_turns(requests.next_seq()),
            0,
            "each is cancelled once"
        );
    }

    #[tokio::test]
    async fn abort_stops_only_turn_input_read_before_it_and_any_retry_of_it() {
        let requests = Arc::new(Requests::default());
        let refused = requests
            .admit_turn(Some("refused"), Lane::Mutation)
            .unwrap();
        refused.submit().unwrap();
        let resent = requests.admit_turn(Some("resent"), Lane::Mutation).unwrap();
        resent.submit().unwrap();
        let abort = requests.admit(Some("abort"), Lane::Control).unwrap();
        let after = requests.admit_turn(Some("after"), Lane::Mutation).unwrap();
        assert!(abort.seq() > refused.seq() && after.seq() > abort.seq());
        assert_eq!(requests.next_seq(), after.seq() + 1);

        // A change the daemon refused counts as not sent: `cancel` stops it.
        refused.reopen();
        assert_eq!(requests.cancel("refused"), CancelState::Cancelled);
        assert_eq!(refused.submit().unwrap_err().code, RpcErrorCode::Cancelled);
        // An abort cancels nothing being sent, but none of it is sent again.
        assert_eq!(requests.abort_turns(abort.seq()), 0);
        tokio::time::timeout(Duration::from_secs(1), resent.aborted())
            .await
            .expect("a turn being sent sees the abort");
        resent.reopen();
        assert_eq!(resent.submit().unwrap_err().code, RpcErrorCode::Cancelled);
        drop((refused, resent));

        // Turn input read after the abort runs.
        let quiet = tokio::time::timeout(Duration::from_millis(30), after.aborted());
        assert!(quiet.await.is_err());
        after.submit().unwrap();
        after.reopen();
        after.submit().unwrap();
        // So does a change that is not turn input.
        let rename = requests.admit(Some("rename"), Lane::Mutation).unwrap();
        assert_eq!(requests.abort_turns(requests.next_seq()), 0);
        rename.submit().unwrap();
        // The newest abort counts, and an older one changes nothing.
        assert_eq!(requests.abort_turns(abort.seq()), 0);
        after.reopen();
        assert_eq!(after.submit().unwrap_err().code, RpcErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn a_control_command_that_took_effect_answers_its_own_cancel() {
        let requests = Arc::new(Requests::default());
        let waiting = requests.admit(Some("ping"), Lane::Control).unwrap();
        assert_eq!(requests.cancel("ping"), CancelState::Cancelled);
        tokio::time::timeout(Duration::from_secs(1), waiting.stopped())
            .await
            .expect("a control command that asked nothing stops at once");
        assert!(!waiting.finish());
        drop(waiting);

        let abort = requests.admit(Some("abort"), Lane::Control).unwrap();
        abort.submit().unwrap();
        assert_eq!(requests.cancel("abort"), CancelState::Cancelled);
        tokio::time::timeout(Duration::from_secs(1), abort.cancelled())
            .await
            .expect("the command sees the cancel");
        let stopped = tokio::time::timeout(Duration::from_millis(30), abort.stopped());
        assert!(stopped.await.is_err(), "the command is not dropped");
        assert!(abort.finish(), "its own answer stands");
        assert_eq!(requests.cancel("abort"), CancelState::Completed);
    }

    #[tokio::test]
    async fn a_slot_given_up_early_lets_the_next_change_run() {
        let order = Arc::new(Order::default());
        let mut job = Slot::take(&order);
        let next = order.enter();
        job.ready().await;
        assert!(!ready(&next).await);
        job.leave();
        assert!(ready(&next).await);
        // An empty slot waits for nothing.
        tokio::time::timeout(Duration::from_millis(30), Slot::empty().ready())
            .await
            .unwrap();
    }

    async fn ready(place: &Place) -> bool {
        tokio::time::timeout(Duration::from_millis(30), place.ready())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn changes_run_one_at_a_time_in_the_order_they_were_read() {
        let order = Arc::new(Order::default());
        let first = order.enter();
        let second = order.enter();
        let third = order.enter();
        assert!(ready(&first).await);
        assert!(!ready(&second).await && !ready(&third).await);
        // A place given up while it waits passes nothing on early.
        drop(second);
        assert!(!ready(&third).await, "the first still runs");
        let waiting = tokio::spawn(async move {
            third.ready().await;
            third
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        drop(first);
        let third = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the next place runs once the first is given up")
            .unwrap();
        let fourth = order.enter();
        assert!(!ready(&fourth).await);
        drop(third);
        assert!(ready(&fourth).await);
    }

    async fn passed(behind: &Behind) -> bool {
        tokio::time::timeout(Duration::from_millis(30), behind.ready())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn reads_wait_for_the_changes_read_before_them_and_for_nothing_else() {
        let order = Arc::new(Order::default());
        assert!(passed(&order.behind()).await, "nothing was read before");
        let first = order.enter();
        let second = order.enter();
        let read = order.behind();
        let other_read = order.behind();
        // A change read after the reads runs without waiting for them.
        let later = order.enter();
        assert!(!passed(&read).await && !passed(&other_read).await);
        drop(second);
        assert!(!passed(&read).await, "the first change still runs");
        let waiting = tokio::spawn(async move { read.ready().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        drop(first);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a read runs once the changes before it are given up")
            .unwrap();
        // Both reads pass with the later change still running.
        assert!(passed(&other_read).await);
        assert!(ready(&later).await);
        assert!(!passed(&order.behind()).await, "a read now waits for it");
        drop(later);
        assert!(passed(&order.behind()).await);
    }

    #[tokio::test]
    async fn a_cancelled_request_wakes_and_cannot_finish_with_its_result() {
        let requests = Arc::new(Requests::default());
        let ticket = requests.admit(Some("read"), Lane::Read).unwrap();
        let quiet = tokio::time::timeout(Duration::from_millis(20), ticket.cancelled());
        assert!(quiet.await.is_err(), "nothing cancelled it yet");
        assert_eq!(requests.cancel("read"), CancelState::Cancelled);
        tokio::time::timeout(Duration::from_secs(1), ticket.cancelled())
            .await
            .expect("cancel wakes the request");
        assert!(!ticket.finish());
        // A second cancel of the same request still reports it cancelled.
        assert_eq!(requests.cancel("read"), CancelState::Cancelled);
    }
}
