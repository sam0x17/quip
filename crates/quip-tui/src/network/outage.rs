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
    Backoff, DaemonTransition, VerificationWait, daemon_transition, is_connection_dropped,
    is_daemon_absent, is_draining, queued_update,
};

/// How often an outage reads the service's records again.
const REREAD: Duration = Duration::from_secs(1);
/// How often a connected chat reads the update queue for its footer.
const SERVICE_POLL: Duration = Duration::from_secs(2);

/// The local service's state. The footer also knows which jobs are still
/// running in this chat, which can change between service polls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServiceNotice {
    Connection(String),
    Building,
    Queued(Option<String>),
    Installing(Option<String>),
    RollbackStartFailed,
    AwaitingActivation,
}

/// The daemon has stopped answering. The app draws it in the progress row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionView {
    /// What the user service is doing, from its records.
    pub transition: DaemonTransition,
    /// When the outage began, in Unix milliseconds.
    pub since_ms: u64,
    /// The daemon still answers but refuses new work while it drains to stop.
    pub draining: bool,
    /// Sampled by the worker so drawing progress never reads the lock.
    pub verification: VerificationWait,
}

impl ConnectionView {
    /// The state as the progress row names it. A daemon that drains to stop
    /// is restarting, whatever else the records say.
    pub(crate) fn label(&self) -> String {
        if self.verification.active() {
            return "Verifying local models".into();
        }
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

impl ConnectionView {
    /// What a request the user made says when it failed for want of a
    /// daemon: the service's state, or, for a daemon nobody is starting,
    /// `error` and what to do. Never the bare connection error.
    pub(crate) fn away(&self, error: &str) -> String {
        match self.transition {
            DaemonTransition::AwaitingActivation => format!("{}.", self.label()),
            DaemonTransition::Stopped | DaemonTransition::NoService
                if !self.draining && !error.is_empty() =>
            {
                format!("{error}; {}.", self.transition.advice())
            }
            _ => format!("{}… Try again when the daemon is back.", self.label()),
        }
    }
}

/// [`ConnectionView::away`] for a request on a connection of its own, as
/// extension commands and resource reads use, with the service's state read
/// now. `None` when `error` is not a missing or draining daemon.
pub(super) fn away_from(paths: &RuntimePaths, error: &RuntimeError) -> Option<String> {
    if paths.is_remote()
        && (is_connection_dropped(error) || is_daemon_absent(error) || is_draining(error))
    {
        return Some("The SSH connection is unavailable. Quip is reconnecting.".into());
    }
    let draining = is_draining(error);
    if !(draining || is_daemon_absent(error)) {
        return None;
    }
    let view = ConnectionView {
        transition: daemon_transition(paths),
        since_ms: 0,
        draining,
        verification: VerificationWait::default(),
    };
    Some(view.away(&error.to_string()))
}

/// [`away_from`] for the worker's error type.
pub(super) fn away_from_tui(paths: &RuntimePaths, error: &TuiError) -> Option<String> {
    match error {
        TuiError::Runtime(error) => away_from(paths, error),
        _ => None,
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
    pub(super) retry_picker: bool,
    /// A remote command sent on the attached chat whose reply was lost.
    pub(super) lost_receipt: Option<(SessionId, CommandId)>,
    outage: Option<Outage>,
    /// The last request lost its connection, and no answer came since.
    dropped: bool,
    /// When the next connection may be tried during an outage.
    next_attempt: Option<Instant>,
    backoff: Backoff,
    /// The footer's update notice, and when the queue was read.
    notice: Option<ServiceNotice>,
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
    /// A disconnected screen can distinguish an automatic restart from
    /// a service that needs the user or the approving operator.
    pub(super) fn connection(&self) -> Option<&ConnectionView> {
        self.outage.as_ref().map(|outage| &outage.view)
    }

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
            TuiError::Runtime(error) if is_connection_dropped(error) => {
                self.paths.is_remote() || self.link.outage.is_some()
            }
            TuiError::Runtime(RuntimeError::Io(error)) if self.paths.is_remote() => {
                error.kind() == std::io::ErrorKind::TimedOut
            }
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

    /// Notes a failed request as [`connection_failed`](Self::connection_failed)
    /// does. When the connection failed, returns what a request the user made
    /// shows in place of the connection error: the service's state during an
    /// outage, or the error itself after a first drop. A background read shows
    /// nothing then, since the progress row says what the service is doing.
    /// `None` for any other error, which the caller shows as it is.
    pub(super) async fn away(&mut self, error: &TuiError) -> Option<String> {
        if !self.connection_failed(error).await {
            return None;
        }
        if self.paths.is_remote() {
            return Some("The SSH connection is unavailable. Quip is reconnecting.".into());
        }
        Some(match &self.link.outage {
            Some(outage) => outage.view.away(&outage.error),
            None => error.to_string(),
        })
    }

    /// What a request the user made shows when it failed: [`away`](Self::away)
    /// when the connection failed, or else the error.
    pub(super) async fn said(&mut self, error: &TuiError) -> String {
        match self.away(error).await {
            Some(away) => away,
            None => error.to_string(),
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
                    verification: VerificationWait::default(),
                },
                read: now,
                error: String::new(),
                announced: false,
            }
        });
        if let Some(transition) = transition {
            outage.read = now;
            changed |= outage.view.transition != transition;
            if outage.view.transition == DaemonTransition::AwaitingActivation
                && transition != outage.view.transition
            {
                // The activation command can arrive long after publication.
                // Give it the usual startup wait.
                outage.view.since_ms = quip_runtime::now_ms();
            }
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
        let verification = &mut outage.view.verification;
        let previous = *verification;
        if !matches!(error, TuiError::Runtime(error) if is_daemon_absent(error)) {
            *verification = VerificationWait::default();
        } else if reread {
            verification.observe(&self.paths, &outage.view.transition, waited);
        }
        changed |= previous != *verification;
        let expired = waited >= verification.patience(&outage.view.transition);
        // The progress row carries the operator instruction throughout
        // publication. Keep a socket error out of the status line.
        let awaiting = outage.view.transition == DaemonTransition::AwaitingActivation;
        let clear = (awaiting || (verification.active() && !expired))
            && std::mem::take(&mut outage.announced);
        let announce = !self.paths.is_remote()
            && !awaiting
            && !outage.announced
            && !outage.error.is_empty()
            && expired;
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
            self.checkout = None;
            self.emit(Update::Connection(Some(view))).await;
        }
        if let Some(status) = status {
            self.emit(Update::Status(status)).await;
        } else if clear {
            self.emit(Update::Status(String::new())).await;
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
        if self.paths.is_remote() {
            return;
        }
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
            DaemonTransition::AwaitingActivation => Some(ServiceNotice::AwaitingActivation),
            DaemonTransition::Updating { .. }
                if quip_runtime::daemon_state::rollback_start_failed(&self.paths) =>
            {
                Some(ServiceNotice::RollbackStartFailed)
            }
            DaemonTransition::Updating { revision } => Some(ServiceNotice::Installing(revision)),
            _ => queued_update(&self.paths)
                .map(|queued| ServiceNotice::Queued(queued.revision))
                .or_else(|| {
                    quip_runtime::daemon_state::building_update(&self.paths)
                        .then_some(ServiceNotice::Building)
                }),
        };
        if notice != self.link.notice {
            self.link.notice.clone_from(&notice);
            self.emit(Update::ServiceNotice(notice)).await;
        }
    }
}
