//! The worker's view of a daemon that stopped answering, as during an
//! update or `quip restart`, and of the user service's update queue.
//!
//! A request that finds no daemon, or a daemon that refuses work while it
//! drains to stop, starts an outage instead of an error: the chat keeps its
//! draft and any command still waiting for its receipt, the progress row
//! says what the service is doing, and the worker connects again with a
//! growing delay. The first answer ends the outage. Commands carry their
//! command IDs, so a submit still pending goes to the next daemon as the
//! same command, which a daemon that already took it answers from its
//! receipt.

use super::*;
use quip_runtime::daemon_state::{
    Backoff, DaemonTransition, daemon_transition, is_connection_dropped, is_daemon_absent,
    is_draining, queued_update,
};

/// How often an outage reads the service's records again.
const REREAD: Duration = Duration::from_secs(1);
/// How often a connected chat reads the update queue for its footer.
const SERVICE_POLL: Duration = Duration::from_secs(2);

/// The daemon has stopped answering. The app draws it in the progress row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionView {
    /// What the user service is doing, from its records.
    pub transition: DaemonTransition,
    /// When the outage began, in Unix milliseconds.
    pub since_ms: u64,
    /// The daemon still answers but refuses new work while it drains to stop.
    pub draining: bool,
}

impl ConnectionView {
    /// The state as the progress row names it. A daemon that drains to stop
    /// is restarting, whatever else the records say.
    pub(crate) fn label(&self) -> String {
        match &self.transition {
            DaemonTransition::Starting
            | DaemonTransition::Stopped
            | DaemonTransition::NoService
                if self.draining =>
            {
                DaemonTransition::Restarting.label()
            }
            transition => transition.label(),
        }
    }
}

/// How the worker treats a failed request.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The daemon is gone or going: show the connection's state.
    Outage,
    /// The connection dropped once; the next attempt tells whether the
    /// daemon has gone.
    Quiet,
    /// An error to show as it is.
    Show,
}

#[derive(Default)]
pub(super) struct Link {
    outage: Option<Outage>,
    /// The last request lost its connection, and no answer came since.
    dropped: bool,
    /// When the next connection may be tried during an outage.
    next_attempt: Option<Instant>,
    backoff: Backoff,
    /// The footer's update notice, and when the queue was read.
    notice: Option<String>,
    polled: Option<Instant>,
}

struct Outage {
    view: ConnectionView,
    read: Instant,
    /// The last connection error, which names the socket.
    error: String,
    /// The status line has said that the wait ran out.
    announced: bool,
}

impl Link {
    /// Whether the worker should wait before it connects again. The error
    /// returned stands for the last failed attempt.
    pub(super) fn hold(&self) -> Option<TuiError> {
        let outage = self.outage.as_ref()?;
        if outage.view.draining || self.next_attempt.is_none_or(|at| Instant::now() >= at) {
            return None;
        }
        Some(TuiError::Runtime(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            outage.error.clone(),
        ))))
    }
}

impl Worker {
    /// Whether `error` says the daemon is gone or going: none listens, it
    /// drains to stop, or it dropped the connection during an outage.
    pub(super) fn is_outage(&self, error: &TuiError) -> bool {
        match error {
            TuiError::Runtime(error) if is_daemon_absent(error) || is_draining(error) => true,
            TuiError::Runtime(error) if is_connection_dropped(error) => self.link.outage.is_some(),
            _ => false,
        }
    }

    /// Treats `error` as an outage or a dropped connection when it is one,
    /// reporting the connection's state, and returns whether it did. Any
    /// other error is the caller's to show. A first drop is quiet: the next
    /// attempt tells a daemon that has gone from one that only closed this
    /// connection, as a daemon older than this client does.
    pub(super) async fn connection_failed(&mut self, error: &TuiError) -> bool {
        let failure = if self.is_outage(error) {
            Failure::Outage
        } else if matches!(error, TuiError::Runtime(error) if is_connection_dropped(error))
            && !self.link.dropped
        {
            self.link.dropped = true;
            Failure::Quiet
        } else {
            Failure::Show
        };
        match failure {
            Failure::Outage => {
                self.outage(error).await;
                true
            }
            Failure::Quiet => true,
            Failure::Show => false,
        }
    }

    async fn outage(&mut self, error: &TuiError) {
        let now = Instant::now();
        let draining = matches!(error, TuiError::Runtime(error) if is_draining(error));
        // Only an attempt the hold let through pushes the next one back;
        // the error a hold returns stands for the last attempt.
        if !draining && self.link.next_attempt.is_none_or(|at| now >= at) {
            self.link.next_attempt = Some(now + self.link.backoff.next_delay());
        }
        let reread = self
            .link
            .outage
            .as_ref()
            .is_none_or(|outage| now >= outage.read + REREAD);
        let transition = reread.then(|| daemon_transition(&self.paths));
        let mut changed = false;
        let outage = self.link.outage.get_or_insert_with(|| {
            changed = true;
            Outage {
                view: ConnectionView {
                    transition: transition.clone().unwrap_or(DaemonTransition::NoService),
                    since_ms: quip_runtime::now_ms(),
                    draining,
                },
                read: now,
                error: String::new(),
                announced: false,
            }
        });
        if let Some(transition) = transition {
            outage.read = now;
            changed |= outage.view.transition != transition;
            outage.view.transition = transition;
        }
        changed |= outage.view.draining != draining;
        outage.view.draining = draining;
        let Some(outage) = self.link.outage.as_mut() else {
            return;
        };
        if !draining {
            outage.error = error.to_string();
        }
        let waited =
            Duration::from_millis(quip_runtime::now_ms().saturating_sub(outage.view.since_ms));
        let announce = !outage.announced
            && !outage.error.is_empty()
            && waited >= outage.view.transition.patience();
        if announce {
            outage.announced = true;
        }
        let view = outage.view.clone();
        let status = announce.then(|| {
            format!(
                "{}; {}. Quip keeps trying to reconnect.",
                outage.error,
                outage.view.transition.advice()
            )
        });
        if changed {
            self.emit(Update::Connection(Some(view))).await;
        }
        if let Some(status) = status {
            self.emit(Update::Status(status)).await;
        }
    }

    /// The daemon answered: an outage is over.
    pub(super) async fn answered(&mut self) {
        self.link.dropped = false;
        self.link.next_attempt = None;
        self.link.backoff = Backoff::default();
        if let Some(outage) = self.link.outage.take() {
            self.emit(Update::Connection(None)).await;
            if outage.announced {
                self.emit(Update::Status(String::new())).await;
            }
        }
    }

    /// Reads the user service's update queue for the footer, at most once
    /// every two seconds: an update that is installing, or one that waits
    /// for the daemon to be free.
    pub(super) async fn poll_service(&mut self) {
        let now = Instant::now();
        if self
            .link
            .polled
            .is_some_and(|polled| now < polled + SERVICE_POLL)
        {
            return;
        }
        self.link.polled = Some(now);
        let notice = match daemon_transition(&self.paths) {
            DaemonTransition::Updating { revision } => Some(match revision {
                Some(revision) => format!("installing update {revision}"),
                None => "installing an update".into(),
            }),
            _ => queued_update(&self.paths).map(|queued| match queued.revision {
                Some(revision) => format!("update {revision} queued"),
                None => "update queued".into(),
            }),
        };
        if notice != self.link.notice {
            self.link.notice.clone_from(&notice);
            self.emit(Update::ServiceNotice(notice)).await;
        }
    }
}
