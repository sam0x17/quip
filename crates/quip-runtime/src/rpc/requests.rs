//! The requests in flight: their IDs, lanes and cancellation.
//!
//! A request with an `id` may not share it with another in flight. At most
//! [`MAX_RPC_IN_FLIGHT`] requests outside the control lane run at once; more
//! fail with `busy` straight away, while stdin keeps being read so `cancel`
//! still arrives. Cancelling sets a flag the request's task watches. A
//! request that has produced its result is no longer cancelled, and `cancel`
//! reports it completed.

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
    /// `hello`, `ping` and `cancel`: run at once and are not counted
    /// against the in-flight limit. Cancelling one stops only its wait in
    /// this process.
    Control,
    /// Reads on a general daemon connection. Cancelling one drops its daemon
    /// request, which closes that connection.
    Read,
    /// Reads with large results, which also take one of
    /// [`RPC_LARGE_RESULT_PERMITS`](quip_types::rpc::RPC_LARGE_RESULT_PERMITS).
    Large,
}

/// What `cancel` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelState {
    /// The request stops and answers `cancelled`.
    Cancelled,
    /// The request finished and answered, or is answering.
    Completed,
    /// No request in flight or recently finished has this ID.
    NotFound,
}

impl CancelState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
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
    lane: Lane,
    cancel: watch::Sender<bool>,
    done: bool,
}

#[derive(Default)]
struct Table {
    live: HashMap<Key, Entry>,
    counted: usize,
    anonymous: u64,
    finished: VecDeque<String>,
    finished_ids: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct Requests {
    table: Mutex<Table>,
}

/// A request's place in flight, released when dropped.
pub(crate) struct Ticket {
    requests: Arc<Requests>,
    key: Key,
    counted: bool,
    cancelled: watch::Receiver<bool>,
}

impl Requests {
    /// Admits a request, or fails with `duplicate_id` or `busy`.
    pub fn admit(self: &Arc<Self>, id: Option<&str>, lane: Lane) -> Result<Ticket, RpcError> {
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
        let (cancel, cancelled) = watch::channel(false);
        table.live.insert(
            key.clone(),
            Entry {
                lane,
                cancel,
                done: false,
            },
        );
        Ok(Ticket {
            requests: self.clone(),
            key,
            counted,
            cancelled,
        })
    }

    /// Cancels the request in flight with this ID.
    pub fn cancel(&self, id: &str) -> CancelState {
        let table = self.table.lock().expect("request table lock");
        match table.live.get(&Key::Id(id.to_owned())) {
            Some(entry) if entry.done => CancelState::Completed,
            // Every lane served so far stops when cancelled.
            Some(entry) => match entry.lane {
                Lane::Control | Lane::Read | Lane::Large => {
                    entry.cancel.send_replace(true);
                    CancelState::Cancelled
                }
            },
            None if table.finished_ids.contains(id) => CancelState::Completed,
            None => CancelState::NotFound,
        }
    }

    /// Requests in flight outside the control lane.
    #[cfg(test)]
    fn counted(&self) -> usize {
        self.table.lock().unwrap().counted
    }
}

impl Ticket {
    /// Resolves when `cancel` names this request. Never resolves for a
    /// request that was not cancelled.
    pub async fn cancelled(&self) {
        let mut cancelled = self.cancelled.clone();
        if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Marks the request answered with its result, so a later `cancel`
    /// reports it completed. False when a `cancel` came first, in which case
    /// the request answers `cancelled` as that `cancel` reported.
    pub fn finish(&self) -> bool {
        let mut table = self.requests.table.lock().expect("request table lock");
        let entry = table
            .live
            .get_mut(&self.key)
            .expect("a ticket's entry lives until it is dropped");
        if *entry.cancel.borrow() {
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
