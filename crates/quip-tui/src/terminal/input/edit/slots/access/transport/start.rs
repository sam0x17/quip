//! One explicit opt-in can start one turn on the original review stream.
//! This channel is owned by the socket, never by the reconnecting worker.
use super::*;
use crate::terminal::input::{TurnSender, TurnStart};
use quip_types::{Command, CommandResult, Role, RunLease, RunState};

#[cfg(test)]
mod tests;

pub(super) enum Turn {
    // Scripted peers can exercise an already running review in isolation.
    #[cfg(test)]
    Fixture,
    Ready(BranchId),
    Armed(BranchId, oneshot::Receiver<TurnStart>),
    Started(Actor),
}

impl Turn {
    pub(super) fn accepts(&self, from: Actor, recipient: Actor) -> bool {
        match self {
            Self::Ready(_) | Self::Armed(..) => false,
            Self::Started(root) => *root == from || *root == recipient,
            #[cfg(test)]
            Self::Fixture => true,
        }
    }

    pub(super) async fn receive(&mut self) -> Result<TurnStart, Rejected> {
        match self {
            Self::Armed(_, receive) => receive.await.map_err(|_| Rejected),
            _ => std::future::pending().await,
        }
    }
}

impl Terminal {
    pub(in super::super) fn arm_start(&mut self, branch: BranchId) -> Option<TurnSender> {
        if !matches!(self.turn, Turn::Ready(bound) if bound == branch)
            || self.owner.pending.is_some()
            || self.observed.is_some()
            || self.socket.is_remote()
            || self.socket.needs_reconnect()
            || self.owner.sweep(&mut self.slots).is_err()
        {
            return None;
        }
        let (send, receive) = oneshot::channel();
        self.turn = Turn::Armed(branch, receive);
        Some(send)
    }

    // Called only between complete exchanges. A failure always drops this
    // terminal. Never reconnect or retry if a start may have been accepted.
    pub(super) async fn forward_start(&mut self, turn: TurnStart) -> Result<(), Rejected> {
        let TurnStart { request, reply } = turn;
        let Turn::Armed(branch, _) = self.turn else {
            return Err(Rejected);
        };
        let Command::BeginTurn {
            id,
            session_id,
            branch_id,
            ref message,
            from_queue: None,
            supersede: None,
            ..
        } = request.command
        else {
            return Err(Rejected);
        };
        if session_id != self.owner.root
            || branch_id != branch
            || message.role != Role::User
            || self.owner.pending.is_some()
            || self.observed.is_some()
            || reply.is_closed()
        {
            return Err(Rejected);
        }
        self.owner.sweep(&mut self.slots)?;
        let command = request.id;
        let expected = Actor {
            root: session_id,
            session: session_id,
            parent: None,
            assignment: 0,
            branch,
            lease: RunLease {
                run_id: id,
                epoch: 1,
            },
        };
        let end = now() + CLAIM_TIME;
        let end = self
            .slots
            .next_expiry()
            .map_or(end, |expiry| expiry.min(end));
        tokio::time::timeout_at(end.into(), self.checkpoint())
            .await
            .map_err(|_| Rejected)??;
        if now() >= end || reply.is_closed() {
            return Err(Rejected);
        }
        let result = tokio::time::timeout_at(
            end.into(),
            self.socket.request(ClientAction::StartTurn(request)),
        )
        .await
        .map_err(|_| Rejected)?;
        tokio::time::timeout_at(end.into(), self.checkpoint())
            .await
            .map_err(|_| Rejected)??;
        if now() >= end || self.owner.cancelled.is_cancelled() {
            return Err(Rejected);
        }
        match &result {
            Ok(ServerResult::Command(receipt))
                if receipt.command_id == command
                    && matches!(&receipt.result,
                    CommandResult::Run(run)
                    if run.session_id == session_id && run.branch_id == branch
                        && run.lease() == expected.lease && run.state == RunState::Running
                        && !run.pause_requested) => {}
            Err(quip_runtime::RuntimeError::Remote(_)) => {
                let _ = reply.send(result);
                return Err(Rejected);
            }
            _ => return Err(Rejected),
        }
        reply.send(result).map_err(|_| Rejected)?;
        self.turn = Turn::Started(expected);
        Ok(())
    }
}
