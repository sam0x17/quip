//! Keep the sender's original authority separate from a recipient's
//! permission to use a particular label in the current command's stdin.
use super::*;
#[cfg(any(test, feature = "native-secrets"))]
use exchange::native::family::Grant;

type Markers = [(std::ops::Range<usize>, Reference)];

#[derive(Default)]
pub(in super::super) struct Input {
    #[cfg(any(test, feature = "native-secrets"))]
    borrowed: HashMap<String, Arc<Grant>>,
    #[cfg(any(test, feature = "native-secrets"))]
    watches: pending::Watches,
}

impl Input {
    #[cfg(any(test, not(feature = "native-secrets")))]
    pub(in super::super) fn expand(
        g: &Generation,
        _store: &Store,
        stdin: &str,
    ) -> Option<(Self, ProtectedInput)> {
        let markers = Reference::occurrences(stdin).ok()?;
        #[cfg(test)]
        let access = Self::resolve(g, _store, &markers)?;
        #[cfg(not(test))]
        let access = Self::default();
        let mut state = g.service.coordination.reviews.lock()?;
        let terminal = access.authorized(g, &mut state, &markers)?;
        let input = terminal.vault.expand(stdin, &markers).ok()?;
        Some((access, input))
    }

    // Both the process observer and completion check the original grant
    // for each borrowed label. Never substitute a later approval.
    pub(in super::super) fn recheck(
        &self,
        g: &Generation,
        _store: &Store,
        stdin: &str,
    ) -> Option<SecretResult> {
        let markers = Reference::occurrences(stdin).ok()?;
        #[cfg(any(test, feature = "native-secrets"))]
        if !self.borrowed.values().all(|grant| grant.permits(g, _store)) {
            return None;
        }
        let mut state = g.service.coordination.reviews.lock()?;
        self.authorized(g, &mut state, &markers)?;
        Some(SecretResult::Executed)
    }

    // The complete set has to exist together under this lock, including
    // any creator-owned labels mixed with borrowed ones. No journal reads.
    fn authorized<'s>(
        &self,
        g: &Generation,
        state: &'s mut State,
        markers: &Markers,
    ) -> Option<&'s mut Terminal> {
        #[cfg(any(test, feature = "native-secrets"))]
        if !self.borrowed.values().all(|grant| grant.installed(state)) {
            return None;
        }
        let terminal = state.direct_terminal(g)?;
        let creator = Creator::from(g.service.work.as_ref());
        for (_, key) in markers {
            #[cfg(any(test, feature = "native-secrets"))]
            if self.borrowed.contains_key(key.label()) {
                continue;
            }
            if terminal.grants.get(key.label()) != Some(&creator) {
                return None;
            }
        }
        Some(terminal)
    }

    pub(in super::super) async fn execute(
        &self,
        g: &Generation,
        operation: &Cancellation,
        future: impl Future<Output = std::result::Result<usize, ToolError>>,
    ) -> std::result::Result<usize, ToolError> {
        tokio::pin!(future);
        #[cfg(any(test, feature = "native-secrets"))]
        if !self.borrowed.is_empty() {
            tokio::select! {
                biased;
                () = self.interrupted() => (),
                () = self.changed(&g.service.coordination) => (),
                result = &mut future => return result,
            }
            // Let the helper distinguish a refused start from a possible
            // effect after grant. Dropping it here would lose that evidence.
            operation.cancel();
            return match future.await {
                Ok(_) => Err(ToolError::Uncertain(
                    "Private command authorization ended during execution.".into(),
                )),
                Err(error) => Err(error),
            };
        }
        tokio::select! {
            result = &mut future => result,
            () = g.service.work.stop.cancelled() => {
                operation.cancel();
                future.await
            }
        }
    }
}

#[cfg(any(test, feature = "native-secrets"))]
impl Input {
    // Ordinary execution never resolves another party's grant by just
    // looking up a label. Use only the reply held by this invocation.
    pub(in crate::execution::agents::secrets) fn for_operation(
        g: &Generation,
        store: &Store,
        invocation: ToolInvocationId,
        operation: &quip_types::secret_use::Run,
        permit: Option<&exchange::native::family::use_once::Permit>,
    ) -> Option<(Self, ProtectedInput)> {
        let mut access = Self::default();
        if let Some(permit) = permit {
            for grant in permit.approved(g, store, invocation, operation)? {
                access.borrowed.insert(grant.label().to_owned(), grant);
            }
            access.subscribe(g);
        }
        let markers = Reference::occurrences(&operation.stdin).ok()?;
        let mut state = g.service.coordination.reviews.lock()?;
        let terminal = access.authorized(g, &mut state, &markers)?;
        let input = terminal.vault.expand(&operation.stdin, &markers).ok()?;
        Some((access, input))
    }

    #[cfg(test)]
    fn resolve(g: &Generation, store: &Store, markers: &Markers) -> Option<Self> {
        let c = &g.service.coordination;
        let creator = Creator::from(g.service.work.as_ref());
        let mut requested = HashMap::new();
        {
            let mut state = c.reviews.lock()?;
            let terminal = state.direct_terminal(g)?;
            for (_, key) in markers {
                if terminal.grants.get(key.label())? != &creator {
                    requested.insert(key.label(), key);
                }
            }
        }
        let mut access = Self::default();
        for (label, key) in requested {
            let grant = g.native_share(store, key)?;
            access.borrowed.insert(label.to_owned(), grant);
        }
        access.subscribe(g);
        Some(access)
    }

    fn subscribe(&mut self, g: &Generation) {
        let sessions: std::collections::HashSet<_> = self
            .borrowed
            .values()
            .flat_map(|grant| grant.sessions())
            .collect();
        let c = &g.service.coordination;
        // Subscribe before leaving this journal job, so a commit between
        // admission and the first poll cannot go unnoticed.
        self.watches = sessions
            .into_iter()
            .map(|id| c.journal.watch_commits(id))
            .collect();
    }

    pub(super) fn installed(&self, g: &Generation) -> bool {
        g.service
            .coordination
            .reviews
            .lock()
            .is_some_and(|mut state| {
                state.direct_terminal(g).is_some()
                    && self
                        .borrowed
                        .values()
                        .all(|grant| grant.installed(&mut state))
            })
    }

    async fn interrupted(&self) {
        let mut waits: Vec<_> = self
            .borrowed
            .values()
            .map(|grant| Box::pin(grant.interrupted()))
            .collect();
        std::future::poll_fn(|cx| {
            if waits
                .iter_mut()
                .any(|wait| wait.as_mut().poll(cx).is_ready())
            {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await
    }

    async fn changed(&self, c: &Arc<Coordination>) {
        let mut watches = self.watches.clone();
        loop {
            tokio::select! {
                open = pending::any_changed(&mut watches) => if !open { return; },
                // Saved settings can change without a journal commit.
                () = tokio::time::sleep(Duration::from_secs(1)) => (),
            }
            let grants: Vec<_> = self.borrowed.values().cloned().collect();
            let coordination = c.clone();
            let valid = c
                .journal
                .call(move |store| {
                    Ok(grants
                        .iter()
                        .all(|grant| grant.refresh(store, &coordination))
                        && coordination.reviews.lock().is_some_and(|mut state| {
                            grants.iter().all(|grant| grant.installed(&mut state))
                        }))
                })
                .await;
            if !matches!(valid, Ok(true)) {
                return;
            }
        }
    }
}
