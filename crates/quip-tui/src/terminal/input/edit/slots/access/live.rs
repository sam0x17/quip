//! A live review owns the socket throughout. A UI tick may stop waiting
//! for an operation, but cannot detach it and start another exchange.
use super::{transport::Terminal, *};
use crate::{
    editor::Editor,
    terminal::input::{Candidate, Field, ReviewWaitError},
};
use quip_runtime::RuntimePaths;
use quip_types::{BranchId, secret_use::NonUse};
use tokio::{io::DuplexStream, sync::oneshot};

mod family;
pub(crate) use family::Reservation;

pub(crate) struct ReviewClient {
    terminal: Terminal,
    branch: BranchId,
    shared: Option<family::Published>,
    // Only the isolated test peer is supported by this route.
    service: Option<DuplexStream>,
}

impl ReviewClient {
    pub(crate) async fn attach(
        paths: RuntimePaths,
        binding: crate::network::ReviewBinding,
        stream: DuplexStream,
    ) -> Result<Self, Rejected> {
        let branch = binding.branch.id;
        let terminal = Terminal::attach(&paths, binding).await?;
        Ok(Self::connected(terminal, branch, stream))
    }

    pub(super) fn connected(terminal: Terminal, branch: BranchId, stream: DuplexStream) -> Self {
        Self {
            terminal,
            branch,
            shared: None,
            service: Some(stream),
        }
    }

    pub(crate) fn arm_start(&mut self) -> Option<crate::terminal::input::TurnSender> {
        if self.shared.is_some() || self.service.is_none() {
            return None;
        }
        self.terminal.arm_start(self.branch)
    }

    pub(crate) async fn listen(self) -> Result<(Self, Request), Rejected> {
        let (client, request) = self.wait(std::future::pending()).await?;
        Ok((client, request.ok_or(Rejected)?))
    }

    /// An arriving proposal alone never consumes a slot. Maintain the
    /// original poll deadline through every redraw and partial edit.
    pub(crate) async fn choose(
        mut self,
        request: Request,
        choice: oneshot::Receiver<bool>,
    ) -> Result<(Self, Option<Request>), ReviewWaitError> {
        let (terminal, selected) = self.terminal.until_change(&request, choice).await?;
        self.terminal = terminal;
        let (Some(selected), Ok(observed)) = (selected, self.terminal.current(&request)) else {
            self.retire_shared(&request);
            return Ok((self, None));
        };
        let end = observed.expires;
        let (terminal, current) = self.terminal.poll_before(Some(end)).await?;
        self.terminal = terminal;
        if current.as_ref() != Some(&request) || self.terminal.current(&request).is_err() {
            self.retire_shared(&request);
            return Ok((self, None));
        }
        if selected.map_err(|_| Rejected)? {
            Ok((self, Some(request)))
        } else {
            Ok((self.decline_current(&request).await?, None))
        }
    }

    pub(crate) fn prepare(
        &mut self,
        request: &Request,
        field: &mut Field,
        editor: &mut Editor,
        candidate: &Candidate,
    ) -> Result<review::Review, Rejected> {
        if request.purpose != Purpose::Entry
            || self.shared.is_some()
            || request.from.session != self.terminal.owner.root
            || request.from.branch != self.branch
            || !request.valid(self.terminal.owner.root)
            || self.terminal.owner.pending.is_some()
            || self.service.is_none()
        {
            return Err(Rejected);
        }
        self.terminal.current(request)?;
        let slots = &mut self.terminal.slots;
        let key = field.transfer(editor, candidate, slots)?;
        // Preserve fenced input as entered. This adapter can only use
        // a single-line token. No service setup or challenge on rejection.
        let result = if slots.matches(&key)
            && slots.entries[key.index]
                .as_ref()
                .is_some_and(|s| github::token(s.value.as_bytes()))
        {
            self.terminal.propose(&key, request)
        } else {
            Err(Rejected)
        };
        if result.is_err() {
            self.terminal.slots.revoke(&key);
        }
        result
    }

    pub(crate) async fn until_change<T>(
        mut self,
        request: &Request,
        interaction: impl Future<Output = T>,
    ) -> Result<(Self, Option<T>), ReviewWaitError> {
        let (terminal, value) = self.terminal.until_change(request, interaction).await?;
        self.terminal = terminal;
        if value.is_none() {
            self.retire_shared(request);
        }
        Ok((self, value))
    }

    pub(crate) async fn decline(mut self, request: &Request) -> Result<Self, Rejected> {
        // A pause can reach the worker before the review connection.
        // A correlated withdrawal needs no second decline.
        let (terminal, current) = self.terminal.poll().await?;
        self.terminal = terminal;
        if current.as_ref() != Some(request) {
            self.retire_shared(request);
            return Ok(self);
        }
        self.decline_current(request).await
    }

    async fn decline_current(mut self, request: &Request) -> Result<Self, Rejected> {
        self.terminal = self
            .terminal
            .decline(request.snapshot, NonUse::Declined)
            .await?;
        self.retire_shared(request);
        Ok(self)
    }

    pub(crate) async fn execute(self, consent: review::Consent) -> Result<Self, Rejected> {
        self.execute_with_status(consent)
            .await
            .map(|(client, _)| client)
    }

    pub(crate) async fn execute_with_status(
        mut self,
        consent: review::Consent,
    ) -> Result<(Self, Outcome), Rejected> {
        if self.is_offer()? {
            self.terminal = self.terminal.offer(consent).await?;
            return Ok((self, Outcome::Offered));
        }
        let destination = github::Destination::Fixture {
            stream: self.service.take().ok_or(Rejected)?,
            trust: true,
            wrong_name: false,
        };
        let (terminal, status) = self.terminal.execute(consent, destination).await?;
        self.terminal = terminal;
        self.shared = None;
        Ok((self, status))
    }
}
