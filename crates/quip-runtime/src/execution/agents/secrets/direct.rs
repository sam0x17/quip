//! Generate and use private data in a foreground command. Only public
//! arguments reach the journal. The command receives values via stdin.
use super::*;
use input::Input;
use quip_secrets::active::{MAX_BYTES, ProtectedBytes, ProtectedInput};
use quip_types::secret_use::Reference;
use std::num::NonZeroU64;

pub(super) mod input;

/// A public label survives across turns in its creating chat, while the
/// terminal still owns that branch. Child assignments are distinct.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Creator {
    session: SessionId,
    branch: BranchId,
    assignment: EventSequence,
}

impl Creator {
    #[cfg(any(test, feature = "native-secrets"))]
    pub(super) fn session(self) -> SessionId {
        self.session
    }

    pub(super) fn root(owner: Owner) -> Self {
        Self {
            session: owner.root,
            branch: owner.branch,
            assignment: 0,
        }
    }
}

impl From<&Work> for Creator {
    fn from(work: &Work) -> Self {
        Self {
            session: work.participant.session,
            branch: work.branch,
            assignment: work.assignment,
        }
    }
}

impl Terminal {
    pub(super) fn retire_child(&mut self, work: &Work) {
        let creator = Creator::from(work);
        let keys: Vec<_> = self
            .grants
            .iter()
            .filter(|(_, who)| **who == creator)
            .filter_map(|(label, _)| Reference::try_from(label.clone()).ok())
            .collect();
        for key in keys {
            // The parent may already be preparing the next response,
            // especially when both actors share a single inference slot.
            // Removing the matcher would invalidate that response. Revoke
            // all access now, then wipe the matcher at the root turn boundary.
            #[cfg(any(test, feature = "native-secrets"))]
            if work.parent.as_ref().is_some_and(|root| root.native) && self.vault.retire(&key) {
                self.grants.remove(key.label());
                self.native.revoke_share(&key);
                continue;
            }
            self.clear_native(creator, &key);
        }
    }

    pub(super) fn clear_native(&mut self, creator: Creator, reference: &Reference) -> bool {
        if self.grants.get(reference.label()) != Some(&creator) || !self.vault.clear(reference) {
            return false;
        }
        self.grants.remove(reference.label());
        #[cfg(any(test, feature = "native-secrets"))]
        self.native.revoke_share(reference);
        true
    }
}

struct Check {
    generation: Generation,
    proof: FreshCall,
    #[cfg(any(test, feature = "native-secrets"))]
    permit: Option<exchange::native::family::use_once::Permit>,
    stop: Cancellation,
}

struct Admission {
    facts: SecretFacts,
    input: Input,
}

enum Start {
    Cleared,
    Command(Arc<Admission>, Option<ProtectedInput>),
}

impl Check {
    // Use the same journal owner at admission, between binding and grant,
    // and when publishing the result. Never hold the registry over an await.
    fn current(&self, store: &Store, bound: bool) -> Option<SecretFacts> {
        let g = &self.generation;
        let work = &g.service.work;
        let (branch, node) = self.proof.origin();
        if self.stop.is_cancelled()
            || !g.owner.current(store)
            || g.service.owner()? != g.owner
            || g.service.coordination.review_policy().as_ref()? != &*g.policy
            || !work.eligible(store, &g.policy)
            || store.get_branch(branch).ok()?.head != Some(node)
        {
            return None;
        }
        let invocation = self.proof.invocation(None);
        let facts = if bound {
            store.secret_process_facts(invocation, &g.policy.tools)
        } else {
            store.secret_facts(invocation, &g.policy.tools)
        }
        .ok()?;
        facts.matches_scope(&g.scope).then_some(facts)
    }

    fn creator(&self) -> Creator {
        self.generation.service.work.as_ref().into()
    }

    fn admit(&self, store: &Store) -> Option<Start> {
        let facts = self.current(store, false)?;
        let g = &self.generation;
        let (input, expanded) = match self.proof.invocation(None).call {
            Call::Run(run) => {
                #[cfg(any(test, feature = "native-secrets"))]
                let (input, expanded) = Input::for_operation(
                    g,
                    store,
                    self.proof.invocation(None).invocation,
                    run,
                    self.permit.as_ref(),
                )?;
                #[cfg(not(any(test, feature = "native-secrets")))]
                let (input, expanded) = Input::expand(g, store, &run.stdin)?;
                (input, Some(expanded))
            }
            Call::Clear(clear) => {
                let mut state = g.service.coordination.reviews.lock()?;
                return state
                    .direct_terminal(g)?
                    .clear_native(self.creator(), &clear.reference)
                    .then_some(Start::Cleared);
            }
            Call::Capture(_) => {
                let mut state = g.service.coordination.reviews.lock()?;
                if !state.direct_terminal(g)?.vault.has_room() {
                    return None;
                }
                (Input::default(), None)
            }
            _ => return None,
        };
        Some(Start::Command(
            Arc::new(Admission { facts, input }),
            expanded,
        ))
    }

    fn recheck(
        &self,
        store: &Store,
        admission: &Admission,
        output: Option<ProtectedBytes>,
    ) -> Option<SecretResult> {
        if self.current(store, true)? != admission.facts {
            return None;
        }
        let g = &self.generation;
        match self.proof.invocation(None).call {
            Call::Run(run) => admission.input.recheck(g, store, &run.stdin),
            Call::Capture(_) => {
                let mut state = g.service.coordination.reviews.lock()?;
                let terminal = state.direct_terminal(g)?;
                let creator = self.creator();
                let Some(value) = output else {
                    return terminal.vault.has_room().then_some(SecretResult::Executed);
                };
                let id = CommandId::new();
                let reference = Reference::new(id, NonZeroU64::MIN);
                if !terminal.native.remember(&reference) {
                    return None;
                }
                terminal.vault.insert(reference.clone(), value).ok()?;
                terminal
                    .grants
                    .insert(reference.label().to_owned(), creator);
                Some(SecretResult::Captured(id))
            }
            _ => None,
        }
    }
}

struct Binding {
    check: Arc<Check>,
    admission: Arc<Admission>,
}

fn refused() -> ToolError {
    ToolError::Refused("Private command no longer authorized.".into())
}

impl ProcessObserver for Binding {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            self.check
                .proof
                .context()
                .process_observer
                .spawned(process)
                .await?;
            self.before_private_grant().await
        })
    }

    fn before_private_grant(&self) -> ObserverFuture<'_> {
        Box::pin(async move {
            let check = self.check.clone();
            let admission = self.admission.clone();
            let journal = check.generation.service.coordination.journal.clone();
            if matches!(
                journal
                    .call(move |store| Ok(check.recheck(store, &admission, None).is_some()))
                    .await,
                Ok(true)
            ) {
                // Recheck volatile grants after the journal reply, just
                // before allowing the helper to receive its input grant.
                #[cfg(any(test, feature = "native-secrets"))]
                if !self.admission.input.installed(&self.check.generation) {
                    return Err(refused());
                }
                Ok(())
            } else {
                Err(refused())
            }
        })
    }
}

fn captured(mut bytes: ProtectedBytes, count: usize) -> Option<ProtectedBytes> {
    let value = bytes.get(..count)?;
    let value = value
        .strip_suffix(b"\r\n")
        .or_else(|| value.strip_suffix(b"\n"))
        .unwrap_or(value);
    if value.is_empty() || value.contains(&0) || std::str::from_utf8(value).is_err() {
        return None;
    }
    let len = value.len();
    bytes.truncate(len);
    Some(bytes)
}

impl Generation {
    pub(super) async fn direct(self, proof: FreshCall, stop: Cancellation) -> SecretResult {
        let journal = self.service.coordination.journal.clone();
        #[cfg(any(test, feature = "native-secrets"))]
        let permit = {
            let invocation = proof.invocation(None);
            if matches!(invocation.call, Call::Run(_)) {
                let proposal = pending::Proposal {
                    node: proof.origin().1,
                    invocation: invocation.invocation,
                    call_id: invocation.call_id.to_owned(),
                    call: invocation.call.clone(),
                };
                match self.review_use(proposal, stop.clone()).await {
                    Ok(permit) => permit,
                    Err(reason) => return reason,
                }
            } else {
                None
            }
        };
        let check = Arc::new(Check {
            #[cfg(any(test, feature = "native-secrets"))]
            permit,
            generation: self,
            proof,
            stop: stop.clone(),
        });
        let admission = check.clone();
        let (admission, input) = match journal.call(move |store| Ok(admission.admit(store))).await {
            Ok(Some(Start::Cleared)) => return SecretResult::Cleared,
            Ok(Some(Start::Command(admission, input))) => (admission, input),
            _ => return SecretResult::Withdrawn,
        };
        let command = match check.proof.invocation(None).call {
            Call::Capture(arg) => &arg.command,
            Call::Run(arg) => &arg.command,
            _ => return SecretResult::Withdrawn,
        };
        let mut context = check.proof.context().clone();
        context.jobs = None;
        context.process_observer = Arc::new(Binding {
            check: check.clone(),
            admission: admission.clone(),
        });
        let mut output = ProtectedBytes::new(vec![0; MAX_BYTES + 1]);
        let operation = stop.child_token();
        let result = {
            let future = private_command(
                command,
                &context,
                operation.clone(),
                input.as_ref().map(ProtectedInput::as_bytes),
                &mut output,
            );
            admission
                .input
                .execute(&check.generation, &operation, future)
                .await
        };
        drop(input);
        let uncertain = SecretResult::Claimed(Status::Uncertain);
        let count = match result {
            Ok(count) => count,
            Err(ToolError::Cancelled | ToolError::Refused(_)) => return SecretResult::Withdrawn,
            Err(_) => return uncertain,
        };
        if matches!(check.proof.invocation(None).call, Call::Capture(_)) {
            let Some(value) = captured(output, count) else {
                return uncertain;
            };
            output = value;
        }
        journal
            .call(move |store| Ok(check.recheck(store, &admission, Some(output))))
            .await
            .ok()
            .flatten()
            .unwrap_or(uncertain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_capture_keeps_spaces_and_strips_only_one_line_ending() {
        for (raw, want) in [
            (" one \n", " one "),
            ("a\nb\r\n", "a\nb"),
            ("a\n\n", "a\n"),
            ("a\r", "a\r"),
        ] {
            let mut bytes = ProtectedBytes::new(raw.as_bytes().to_vec());
            bytes.push(0);
            assert_eq!(
                captured(bytes, raw.len()).unwrap().as_slice(),
                want.as_bytes()
            );
        }
        for raw in [b"".as_slice(), b"\r\n", b"\n", b"a\0b", &[255]] {
            assert!(captured(ProtectedBytes::new(raw.to_vec()), raw.len()).is_none());
        }
    }
}
