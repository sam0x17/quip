//! Extra evidence for the two local review sockets. The execution
//! registry remains authoritative for binding, expiry and revocation.
use super::*;
use crate::service::InstalledClient;
use secret_use::{Exchange, Reply};
use std::{
    collections::HashMap,
    sync::{Mutex, Weak},
};

// The installed terminal checks its exact input and display handles and
// each interactive confirmation. Independently require the operating system
// to put this process in its controlling terminal's foreground group.
#[cfg(target_os = "linux")]
fn foreground(pid: u32) -> Option<()> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    linux_foreground(&stat).then_some(())
}

#[cfg(target_os = "linux")]
fn linux_foreground(stat: &[u8]) -> bool {
    // The command name can contain spaces, closing parentheses and non-UTF8.
    let Some(end) = stat.iter().rposition(|&c| c == b')') else {
        return false;
    };
    let Ok(fields) = std::str::from_utf8(&stat[end + 1..]) else {
        return false;
    };
    let mut fields = fields.split_ascii_whitespace();
    // Fields 3 through 8 are state, ppid, pgrp, session, tty_nr and tpgid.
    if !matches!(fields.next(), Some("R" | "S" | "D")) {
        return false;
    }
    let group = fields.nth(1).and_then(|s| s.parse::<i32>().ok());
    let tty = fields.nth(1).and_then(|s| s.parse::<i32>().ok());
    let foreground = fields.next().and_then(|s| s.parse::<i32>().ok());
    group.is_some_and(|g| g > 0) && tty.is_some_and(|t| t != 0) && group == foreground
}

#[cfg(target_os = "macos")]
fn foreground(pid: u32) -> Option<()> {
    let raw = i32::try_from(pid).ok()?;
    let info = libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(raw, 0).ok()?;
    (info.pbi_pid == pid
        && matches!(info.pbi_status, 2 | 3) // SRUN or SSLEEP
        && info.pbi_pgid != 0
        && info.e_tdev != u32::MAX
        && info.e_tpgid == info.pbi_pgid)
        .then_some(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn foreground(_: u32) -> Option<()> {
    None
}

// SubmitNative is consumed separately by native_start and only after a
// matching stage. No other exchange can opt a turn in.
fn native_request(action: &Exchange) -> bool {
    matches!(
        action,
        Exchange::Register { .. }
            | Exchange::Attach { .. }
            | Exchange::InspectUse { .. }
            | Exchange::ApproveUse { .. }
            | Exchange::DeclineUse { .. }
            | Exchange::InspectAsk { .. }
            | Exchange::DeclineAsk { .. }
            | Exchange::AnswerAsk { .. }
            | Exchange::CommitAsk { .. }
            | Exchange::StageNative { .. }
            | Exchange::Detach { .. }
    )
}

fn native_reply(reply: &Reply) -> bool {
    matches!(
        reply,
        Reply::Registered { .. }
            | Reply::Attached { .. }
            | Reply::UsePending { .. }
            | Reply::Asked { .. }
            | Reply::ReceiveAnswer { .. }
            | Reply::ReceiveNative { .. }
            | Reply::Recorded
    )
}

#[derive(PartialEq, Eq)]
struct Witness {
    daemon: DaemonIdentity,
    generation: u64,
    #[cfg(not(test))]
    installed: Box<InstalledClient>,
    // Only a standalone test daemon may omit service evidence.
    #[cfg(test)]
    installed: Option<Box<InstalledClient>>,
}

impl Witness {
    fn matches(&self, status: &LifecycleStatus) -> bool {
        #[cfg(test)]
        let service = self.installed.is_some();
        #[cfg(not(test))]
        let service = true;
        self.daemon == status.identity
            && self.generation == status.generation
            && service == status.identity.service_id.is_some()
    }
}

// One table per daemon. A registration cannot keep either socket alive.
// Self-socket tests have no table and cannot pass an installed-client check.
#[derive(Default)]
pub(in crate::server) struct Pairings(Mutex<HashMap<CommandId, Weak<Witness>>>);

impl Pairings {
    fn register(&self, id: CommandId, original: &Arc<Witness>) -> Option<()> {
        let mut pending = self.0.lock().ok()?;
        pending.retain(|_, proof| proof.strong_count() != 0);
        if id.0.is_nil() {
            return None;
        }
        let std::collections::hash_map::Entry::Vacant(slot) = pending.entry(id) else {
            return None;
        };
        slot.insert(Arc::downgrade(original));
        Some(())
    }

    fn redeem(&self, id: CommandId, fresh: &Witness) -> Option<Weak<Witness>> {
        let source = self.0.lock().ok()?.remove(&id)?;
        (source.upgrade()?.as_ref() == fresh).then_some(source)
    }
}

enum Role {
    Primary,
    Attached(Weak<Witness>),
    #[cfg(test)]
    SelfSocket,
}

#[derive(Default)]
enum State {
    #[default]
    Fresh,
    Bound(Arc<Witness>, Role),
    Spent {
        dedicated: bool,
    },
}

pub(in crate::server) struct Check<'a> {
    peer: &'a Peer,
    admission: &'a Admission,
    lifecycle: &'a mpsc::Sender<LifecycleControl>,
    paths: Option<Box<RuntimePaths>>,
    daemon: Option<CommandId>,
    pairs: Option<&'a Pairings>,
    #[cfg(test)]
    manager: Option<&'a std::sync::OnceLock<Arc<dyn crate::service::CommandRunner>>>,
    state: State,
}

impl<'a> Check<'a> {
    pub(in crate::server) fn new(
        peer: &'a Peer,
        admission: &'a Admission,
        lifecycle: &'a mpsc::Sender<LifecycleControl>,
        paths: &RuntimePaths,
        daemon: Option<CommandId>,
        #[cfg(test)] audit: Option<&'a Audit>,
        #[cfg(not(test))] pairs: Option<&'a Pairings>,
    ) -> Self {
        Self {
            peer,
            admission,
            lifecycle,
            paths: peer.process.as_ref().map(|_| Box::new(paths.clone())),
            daemon,
            #[cfg(not(test))]
            pairs,
            #[cfg(test)]
            pairs: audit.map(|a| &a.pairings),
            #[cfg(test)]
            manager: audit.and_then(|a| a.manager.as_ref()),
            state: State::Fresh,
        }
    }

    pub(in crate::server) fn reset(&mut self) {
        if matches!(self.state, State::Bound(..)) {
            self.state = State::Spent {
                dedicated: self.dedicated(),
            };
        }
    }

    pub(in crate::server) fn bound(&self) -> bool {
        matches!(self.state, State::Bound(..))
    }

    pub(in crate::server) fn dedicated(&self) -> bool {
        match &self.state {
            State::Fresh => false,
            State::Bound(_, role) => !matches!(role, Role::Primary),
            State::Spent { dedicated } => *dedicated,
        }
    }

    fn current(&self, socket: &UnixStream) -> Option<&ProcessIdentity> {
        self.admission.is_open().then_some(())?;
        if let State::Bound(_, Role::Attached(source)) = &self.state {
            source.upgrade()?;
        }
        let peer = self.peer.current(socket)?;
        #[cfg(not(test))]
        foreground(peer.pid)?;
        // The installed fixture supplies a service manager and real
        // controlling terminals. Other fixtures use process-only peers.
        #[cfg(test)]
        if self.manager.is_some() {
            foreground(peer.pid)?;
        }
        Some(peer)
    }

    pub(in crate::server) fn attached(&self, socket: &UnixStream) -> Option<()> {
        self.current(socket)?;
        (self.bound() && self.dedicated()).then_some(())
    }

    // A lifecycle read on a paired socket must still describe the original
    // service. A refused or aborted shutdown advances its generation.
    pub(in crate::server) fn accepts_status(
        &self,
        socket: &UnixStream,
        result: &std::result::Result<ServerResult, ProtocolError>,
    ) -> bool {
        let (State::Bound(original, _), Ok(ServerResult::Lifecycle(status))) =
            (&self.state, result)
        else {
            return false;
        };
        self.current(socket).is_some() && status.admission_open && original.matches(status)
    }

    // This is the server's own lifecycle channel. No client reply, PID,
    // service label or launch environment supplies evidence here.
    async fn inspect(&self, socket: &UnixStream) -> Option<LifecycleStatus> {
        self.current(socket)?;
        let (reply, response) = oneshot::channel();
        let (sent, written) = oneshot::channel();
        self.lifecycle
            .try_send(LifecycleControl {
                command: LifecycleCommand::Inspect,
                reply,
                written,
            })
            .ok()?;
        let ServerResult::Lifecycle(status) = response.await.ok()?.ok()? else {
            return None;
        };
        let _ = sent.send(());
        self.current(socket)?;
        (status.admission_open
            && !status.identity.instance_id.0.is_nil()
            && status.identity.instance_id == self.daemon?
            && status.identity.pid == std::process::id())
        .then_some(status)
    }

    // A staged test install supplies only the service manager response.
    // Peer credentials, both executable mappings, lifecycle and state files
    // still come from the real sockets, processes and temporary profile.
    async fn verified_client(
        &self,
        paths: &RuntimePaths,
        peer: &ProcessIdentity,
        local: &LifecycleStatus,
    ) -> Option<InstalledClient> {
        #[cfg(test)]
        if let Some(manager) = self.manager {
            return InstalledClient::verify_with(paths, peer, local, manager.get()?.clone())
                .await
                .ok();
        }
        InstalledClient::verify(paths, peer, local).await.ok()
    }

    // No fallback from a service to standalone tests on a failed check.
    // Inspect again after blocking work, including the first verification.
    async fn establish(&self, socket: &UnixStream) -> Option<Arc<Witness>> {
        let local = self.inspect(socket).await?;
        let peer = self.current(socket)?;
        let paths = self.paths.as_deref()?;
        if paths.is_remote() {
            return None;
        }
        #[cfg(not(test))]
        let installed = {
            self.pairs?;
            local.identity.service_id.as_ref()?;
            Box::new(self.verified_client(paths, peer, &local).await?)
        };
        #[cfg(test)]
        if self.pairs.is_none() && peer.pid != std::process::id() {
            return None;
        }
        #[cfg(test)]
        let installed = if local.identity.service_id.is_some() {
            Some(Box::new(self.verified_client(paths, peer, &local).await?))
        } else {
            if self.manager.is_some() {
                return None;
            }
            None
        };
        let original = Arc::new(Witness {
            daemon: local.identity,
            generation: local.generation,
            installed,
        });
        original
            .matches(&self.inspect(socket).await?)
            .then_some(original)
    }

    async fn refresh(&self, socket: &UnixStream, full: bool) -> Option<()> {
        let State::Bound(original, _) = &self.state else {
            return None;
        };
        let local = self.inspect(socket).await?;
        original.matches(&local).then_some(())?;
        #[cfg(not(test))]
        let installed = &original.installed;
        // The process-only fixture never contacts a real service manager.
        #[cfg(test)]
        let Some(installed) = &original.installed else {
            return Some(());
        };
        let peer = self.current(socket)?;
        let paths = self.paths.as_deref()?;
        if full {
            let fresh = self.verified_client(paths, peer, &local).await?;
            (fresh == **installed).then_some(())?;
        } else {
            installed.recheck(paths, peer, &local).await.ok()?;
        }
        original.matches(&self.inspect(socket).await?).then_some(())
    }

    pub(in crate::server) async fn prepare(
        &mut self,
        socket: &UnixStream,
        action: &Exchange,
    ) -> Option<()> {
        if !cfg!(test) && !native_request(action) {
            return None;
        }
        match action {
            Exchange::Register { .. } | Exchange::Attach { .. } => {
                if !matches!(self.state, State::Fresh) {
                    return None;
                }
                self.state = State::Spent {
                    dedicated: matches!(action, Exchange::Attach { .. }),
                };
                let original = self.establish(socket).await?;
                let role = if let Exchange::Attach { registration, .. } = action {
                    match self.pairs {
                        Some(pairs) => Role::Attached(pairs.redeem(*registration, &original)?),
                        #[cfg(test)]
                        None => Role::SelfSocket,
                        #[cfg(not(test))]
                        None => return None,
                    }
                } else {
                    Role::Primary
                };
                self.state = State::Bound(original, role);
                self.current(socket)?;
                Some(())
            }
            Exchange::SubmitNative { .. } => None, // Only via a staged turn.
            Exchange::InspectUse { .. }
            | Exchange::InspectAsk { .. }
            | Exchange::Poll { .. }
            | Exchange::Check { .. }
            | Exchange::Detach { .. } => self.attached(socket),
            Exchange::DeclineUse { .. }
            | Exchange::DeclineAsk { .. }
            | Exchange::Decline { .. }
            | Exchange::Finish { .. } => {
                self.attached(socket)?;
                self.refresh(socket, false).await
            }
            Exchange::ApproveUse { .. }
            | Exchange::Claim { .. }
            | Exchange::Publish { .. }
            | Exchange::Protect { .. }
            | Exchange::AnswerAsk { .. }
            | Exchange::CommitAsk { .. }
            | Exchange::StageNative { .. } => self.transfer(socket).await,
        }
    }

    pub(in crate::server) async fn transfer(&self, socket: &UnixStream) -> Option<()> {
        self.attached(socket)?;
        self.refresh(socket, true).await
    }

    pub(in crate::server) async fn confirm(&self, socket: &UnixStream) -> Option<()> {
        self.attached(socket)?;
        self.refresh(socket, false).await
    }

    pub(in crate::server) async fn reply(&self, socket: &UnixStream, reply: &Reply) -> Option<()> {
        if !cfg!(test) && !native_reply(reply) {
            return None;
        }
        self.current(socket)?;
        match reply {
            Reply::Registered {
                daemon,
                registration,
            } => {
                let State::Bound(original, Role::Primary) = &self.state else {
                    return None;
                };
                (*daemon == self.daemon?).then_some(())?;
                self.refresh(socket, false).await?;
                if let Some(pairs) = self.pairs {
                    pairs.register(*registration, original)?;
                } else if !cfg!(test) {
                    return None;
                }
                Some(())
            }
            // Repeated polling and liveness checks carry no private bytes.
            Reply::Pending { .. } | Reply::Active { .. } => self.attached(socket),
            Reply::ReceiveNative { batch } if !batch.valid() => None,
            Reply::ReceiveAnswer { ask, length }
                if !ask.valid()
                    || !(1..=quip_secrets::active::MAX_BYTES).contains(&(*length as usize)) =>
            {
                None
            }
            Reply::Attached { daemon, attachment }
                if Some(*daemon) != self.daemon || attachment.0.is_nil() =>
            {
                None
            }
            _ => self.confirm(socket).await,
        }
    }
}

// The sole reader remains the frame reader. An observed half-close
// cancels pending probes without pulling a body into a reusable buffer.
pub(in crate::server) fn allowed(
    socket: &UnixStream,
    check: impl Future<Output = Option<()>>,
) -> impl Future<Output = bool> {
    let check = Box::pin(check);
    async move {
        let closed = async {
            if socket
                .ready(tokio::io::Interest::READABLE)
                .await
                .is_ok_and(|r| !r.is_read_closed())
            {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = closed => false,
            outcome = tokio::time::timeout(Duration::from_secs(3), check) => {
                matches!(outcome, Ok(Some(())))
            },
        }
    }
}

#[cfg(test)]
mod tests;
