use super::*;

const MAX_OBJECTIVE_BYTES: usize = 64 * 1024;
const MAX_LABEL_BYTES: usize = 4 * 1024;

impl Goal {
    /// Register the first controller-owned item at revision 1. The caller
    /// publishes the initial goal, its first work item, and its ownership in
    /// one transaction.
    pub fn new(
        id: GoalId,
        owner: GoalOwner,
        objective: String,
        criteria: GoalCriteria,
        root_work: WorkRegistration,
    ) -> Result<Self, GoalError> {
        validate_text(&objective, MAX_OBJECTIVE_BYTES, "invalid objective")?;
        if matches!(owner, GoalOwner::Delegated { session, parent } if session == parent) {
            return Err(GoalError::Invalid("a delegated goal cannot own itself"));
        }
        criteria.validate()?;
        check_criteria_revision(1, criteria.revision)?;
        let root = validate_registration(root_work, WorkItemId(1), criteria.revision)?;
        Ok(Self {
            id,
            owner,
            objective,
            criteria,
            revision: 1,
            next_item: 2,
            work: BTreeMap::from([(root.id, root)]),
            attempt: None,
            halt: None,
        })
    }

    pub fn id(&self) -> GoalId {
        self.id
    }

    pub fn owner(&self) -> GoalOwner {
        self.owner
    }

    pub fn objective(&self) -> &str {
        &self.objective
    }

    pub fn criteria(&self) -> &GoalCriteria {
        &self.criteria
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn work(&self) -> &BTreeMap<WorkItemId, WorkItem> {
        &self.work
    }

    pub fn attempt(&self) -> Option<&AttemptStart> {
        self.attempt.as_ref()
    }

    pub fn completion(&self) -> Option<&CompletionRecord> {
        match &self.halt {
            Some(Halt::Complete { record }) => Some(record),
            _ => None,
        }
    }

    /// A clock advance can make persisted backoff eligible without writing a
    /// synthetic goal event. The claim still compares the current revision.
    pub fn status(&self, now: TimestampMs) -> GoalStatus {
        match &self.halt {
            Some(Halt::Paused { reason }) => GoalStatus::Paused { reason: *reason },
            Some(Halt::Complete { .. }) => GoalStatus::Complete,
            Some(Halt::Cancelled) => GoalStatus::Cancelled,
            None => self.active_status(now),
        }
    }

    pub fn next_runnable(&self, now: TimestampMs) -> Option<WorkItemId> {
        if self.halt.is_some() || self.attempt.is_some() || self.uncertain().is_some() {
            return None;
        }
        self.work
            .values()
            .find(|item| runnable(item, now))
            .map(|item| item.id)
    }

    /// The retry state that settling the attempt under `lease` with
    /// `directive` would leave its item in, when that counts as an attempt
    /// without progress, or `None` when it would not count. The runtime
    /// asks before it settles, so that an attempt a missing permission held
    /// back can block on that permission instead of being charged.
    pub fn unchanged_charge(
        &self,
        lease: RunLease,
        progress: &ProgressSnapshot,
        directive: &AttemptDirective,
        now: TimestampMs,
    ) -> Result<Option<WorkRetry>, GoalError> {
        let attempt = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.lease == lease)
            .ok_or(GoalError::StaleLease)?;
        check_criteria_revision(self.criteria.revision, progress.criteria_revision)?;
        let item = self.item(attempt.item)?;
        if progress.delta_from(&attempt.progress)?.has_progress()
            || progress.delta_from(&item.progress)?.has_progress()
        {
            return Ok(None);
        }
        let now = now.max(attempt.started_at);
        let (verdict, _) = self.verdict(attempt, directive.clone(), now)?;
        let mut charge =
            attempt.unchanged_retry(&item.retry, &verdict, model_failure(directive), now);
        if let Some(retry) = &mut charge {
            retry.retry_not_before = retry_deadline(directive, now);
        }
        Ok(charge)
    }

    /// The runtime persists this result together with any run or mailbox
    /// mutation that supplied its evidence. An error leaves this record intact.
    pub fn apply(
        &mut self,
        authority: Authority,
        expected_revision: Revision,
        command: GoalCommand,
        now: TimestampMs,
    ) -> Result<GoalTransition, GoalError> {
        if !self.authorized(authority, &command) {
            return Err(GoalError::Unauthorized);
        }
        if self.revision != expected_revision {
            return Err(GoalError::StaleRevision {
                expected: expected_revision,
                actual: self.revision,
            });
        }
        let revision = self.revision.checked_add(1).ok_or(GoalError::Limit)?;
        let event = match command {
            GoalCommand::Edit {
                objective,
                criteria,
            } => self.edit(objective, criteria)?,
            GoalCommand::Register(registration) => self.register(registration)?,
            GoalCommand::Rename { item, label } => self.rename(item, label)?,
            GoalCommand::TrackArtifacts { item, artifacts } => {
                self.track_artifacts(item, artifacts)?
            }
            GoalCommand::Observe {
                item,
                progress,
                availability,
            } => self.observe(item, progress, availability)?,
            GoalCommand::WakeDuringChildWait { item } => {
                let work = self.item(item)?;
                let WorkAvailability::Waiting {
                    reason: WaitReason::Child { session },
                } = work.availability
                else {
                    return Err(GoalError::NotRunnable);
                };
                let event = self.observe(item, work.progress.clone(), WorkAvailability::Ready)?;
                self.item_mut(item)?.interrupted_child = Some(session);
                event
            }
            GoalCommand::ReconcileEffect {
                item,
                invocation,
                receipt,
                availability,
            } => self.reconcile_effect(item, invocation, receipt, availability)?,
            GoalCommand::Claim { item, lease, mail } => self.claim(item, lease, mail, now)?,
            GoalCommand::Settle {
                lease,
                progress,
                directive,
            } => self.settle(lease, progress, directive, now)?,
            GoalCommand::Pause(reason) => {
                self.require_live_goal()?;
                self.stop(Halt::Paused { reason });
                GoalEvent::Paused { reason }
            }
            GoalCommand::Resume { retry_item } => self.resume(retry_item, now)?,
            GoalCommand::Cancel => {
                self.require_live_goal()?;
                self.stop(Halt::Cancelled);
                GoalEvent::Cancelled
            }
            GoalCommand::Reopen => self.reopen()?,
        };
        self.revision = revision;
        Ok(GoalTransition {
            revision,
            status: self.status(now),
            event,
        })
    }

    fn authorized(&self, authority: Authority, command: &GoalCommand) -> bool {
        let user = authority == Authority::User;
        let controller = authority == Authority::Controller;
        let owner = user
            || matches!(
                (self.owner, authority),
                (GoalOwner::Delegated { parent, .. }, Authority::Parent(sender)) if parent == sender
            );
        match command {
            GoalCommand::Edit { .. } | GoalCommand::Cancel => owner,
            GoalCommand::Reopen | GoalCommand::Resume { .. } => user,
            GoalCommand::Pause(PauseReason::UserRequested) => owner,
            GoalCommand::Pause(_) => controller,
            _ => controller,
        }
    }

    fn edit(&mut self, objective: String, criteria: GoalCriteria) -> Result<GoalEvent, GoalError> {
        // A completed record retains the exact criterion revision it passed.
        // Reopen before authorizing a new user-authored revision.
        self.require_live_goal()?;
        validate_text(&objective, MAX_OBJECTIVE_BYTES, "invalid objective")?;
        criteria.validate()?;
        let prior = self.criteria.revision;
        let next = prior.checked_add(1).ok_or(GoalError::Limit)?;
        check_criteria_revision(next, criteria.revision)?;
        for item in self.work.values_mut() {
            item.progress.criteria_revision = next;
            item.retry.reset(WorkReset::CriteriaEdited {
                from: prior,
                to: next,
            });
        }
        self.criteria = criteria.clone();
        self.objective = objective.clone();
        Ok(GoalEvent::Edited {
            objective,
            criteria,
        })
    }

    fn register(&mut self, registration: WorkRegistration) -> Result<GoalEvent, GoalError> {
        self.require_live_goal()?;
        if let Some(item) = self.work.values().find(|item| item.key == registration.key) {
            return Err(GoalError::AlreadyRegistered(item.id));
        }
        let item = validate_registration(
            registration,
            WorkItemId(self.next_item),
            self.criteria.revision,
        )?;
        self.next_item = self.next_item.checked_add(1).ok_or(GoalError::Limit)?;
        self.work.insert(item.id, item.clone());
        Ok(GoalEvent::WorkRegistered { item })
    }

    fn rename(&mut self, id: WorkItemId, label: String) -> Result<GoalEvent, GoalError> {
        self.require_live_goal()?;
        validate_text(&label, MAX_LABEL_BYTES, "invalid work-item label")?;
        self.item_mut(id)?.label.clone_from(&label);
        Ok(GoalEvent::WorkRenamed { item: id, label })
    }

    fn observe(
        &mut self,
        id: WorkItemId,
        progress: ProgressSnapshot,
        availability: WorkAvailability,
    ) -> Result<GoalEvent, GoalError> {
        self.require_live_goal()?;
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.item == id)
        {
            return Err(GoalError::ActiveAttempt);
        }
        validate_availability(&availability)?;
        check_criteria_revision(self.criteria.revision, progress.criteria_revision)?;
        let item = self.item_mut(id)?;
        if let WorkAvailability::Blocked {
            reason: reason @ BlockReason::UncertainEffect { .. },
        } = &item.availability
            && item.availability != availability
        {
            return Err(GoalError::RecoveryBlocked(reason.clone()));
        }
        let delta = progress.delta_from(&item.progress)?;
        if delta.has_progress() {
            item.retry.reset(WorkReset::Progress {
                delta: delta.clone(),
            });
        }
        item.progress.clone_from(&progress);
        item.interrupted_child = None;
        item.availability.clone_from(&availability);
        Ok(GoalEvent::WorkObserved {
            item: id,
            progress,
            availability,
            delta,
        })
    }

    fn reconcile_effect(
        &mut self,
        id: WorkItemId,
        invocation: ToolInvocationId,
        receipt: CommandId,
        availability: WorkAvailability,
    ) -> Result<GoalEvent, GoalError> {
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.item == id)
        {
            return Err(GoalError::ActiveAttempt);
        }
        validate_availability(&availability)?;
        let item = self.item_mut(id)?;
        match &item.availability {
            WorkAvailability::Blocked {
                reason:
                    BlockReason::UncertainEffect {
                        invocation: pending,
                    },
            } if *pending == invocation && item.availability != availability => {}
            _ => {
                return Err(GoalError::Invalid(
                    "reconciliation does not match the current effect blocker",
                ));
            }
        }
        // An effect can be reconciled after cancellation. This updates the
        // blocker without revoking a pause or cancellation.
        item.availability.clone_from(&availability);
        Ok(GoalEvent::EffectReconciled {
            item: id,
            invocation,
            receipt,
            availability,
        })
    }

    fn track_artifacts(
        &mut self,
        id: WorkItemId,
        artifacts: BTreeMap<ArtifactId, Option<Digest>>,
    ) -> Result<GoalEvent, GoalError> {
        self.require_live_goal()?;
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.item == id)
        {
            return Err(GoalError::ActiveAttempt);
        }
        let item = self.item_mut(id)?;
        if artifacts.is_empty()
            || artifacts
                .keys()
                .any(|key| item.progress.artifacts.contains_key(key))
        {
            return Err(GoalError::Invalid(
                "artifact tracking can only add new identities",
            ));
        }
        item.progress
            .artifacts
            .extend(artifacts.iter().map(|(&id, &digest)| (id, digest)));
        Ok(GoalEvent::ArtifactsTracked {
            item: id,
            artifacts,
        })
    }

    fn claim(
        &mut self,
        id: WorkItemId,
        lease: RunLease,
        mail: bool,
        now: TimestampMs,
    ) -> Result<GoalEvent, GoalError> {
        if self.attempt.is_some() {
            return Err(GoalError::ActiveAttempt);
        }
        let item = self.item(id)?;
        if self.halt.is_some()
            || self.uncertain().is_some()
            || !runnable(item, now)
            || lease.epoch == 0
        {
            return Err(GoalError::NotRunnable);
        }
        let attempt = AttemptStart {
            item: id,
            lease,
            criteria_revision: self.criteria.revision,
            started_at: now,
            fingerprint: item.progress.fingerprint(),
            progress: item.progress.clone(),
            mail,
        };
        self.attempt = Some(attempt.clone());
        Ok(GoalEvent::AttemptStarted { attempt })
    }

    fn settle(
        &mut self,
        lease: RunLease,
        progress: ProgressSnapshot,
        directive: AttemptDirective,
        now: TimestampMs,
    ) -> Result<GoalEvent, GoalError> {
        let attempt = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.lease == lease)
            .ok_or(GoalError::StaleLease)?;
        check_criteria_revision(self.criteria.revision, progress.criteria_revision)?;
        let delta = progress.delta_from(&attempt.progress)?;
        // A criterion edit can change the current baseline during an attempt.
        // Settlement must incorporate those accepted changes too.
        let current_delta = progress.delta_from(&self.item(attempt.item)?.progress)?;
        let now = now.max(attempt.started_at);
        // The verdict consumes the directive; the item keeps its failure.
        let failure = model_failure(&directive).map(str::to_owned);
        let retry_not_before = retry_deadline(&directive, now);
        let (verdict, availability) = self.verdict(attempt, directive, now)?;
        let start = self.attempt.take().expect("validated active attempt");
        let item = self
            .work
            .get_mut(&start.item)
            .expect("validated attempt item");
        item.interrupted_child = None;
        if current_delta.has_progress() {
            item.retry.reset(WorkReset::Progress {
                delta: current_delta,
            });
        } else if !delta.has_progress()
            && let Some(retry) =
                start.unchanged_retry(&item.retry, &verdict, failure.as_deref(), now)
        {
            item.retry = retry;
        }
        // Progress, pending work or a pause can waive the controller's
        // charge. Resuming still has to respect a provider's deadline.
        item.retry.retry_not_before = retry_not_before;
        if let Some(availability) = availability {
            item.availability = availability;
        }
        if let AttemptVerdict::Complete { record } = &verdict {
            self.halt = Some(Halt::Complete {
                record: record.clone(),
            });
        }
        item.progress.clone_from(&progress);
        Ok(GoalEvent::AttemptSettled {
            settlement: Box::new(AttemptSettlement {
                start,
                settled_at: now,
                fingerprint: progress.fingerprint(),
                progress,
                delta,
                retry: item.retry.clone(),
                verdict,
            }),
        })
    }

    fn verdict(
        &self,
        attempt: &AttemptStart,
        directive: AttemptDirective,
        now: TimestampMs,
    ) -> Result<(AttemptVerdict, Option<WorkAvailability>), GoalError> {
        if self.halt.is_some() {
            // A deliberately paused or cancelled turn may still settle an
            // uncertain effect. Preserve that blocker through later recovery.
            let availability = match directive {
                AttemptDirective::ObserveBlocked(reason)
                | AttemptDirective::ProposeBlocked {
                    assessment:
                        BlockAssessment {
                            confirmed_blocker: Some(reason @ BlockReason::UncertainEffect { .. }),
                            ..
                        },
                    ..
                } => Some(WorkAvailability::Blocked { reason }),
                _ => None,
            };
            if let Some(availability) = &availability {
                validate_availability(availability)?;
            }
            return Ok((AttemptVerdict::Halted, availability));
        }
        let result = match directive {
            // A transient model failure leaves the work as it was: no
            // persisted verdict of its own, so any Quip reads the record.
            AttemptDirective::Continue
            | AttemptDirective::TransientFailure { pending: None, .. } => {
                (AttemptVerdict::Continue, None)
            }
            AttemptDirective::Wait(reason)
            | AttemptDirective::TransientFailure {
                pending: Some(reason),
                ..
            } => (
                AttemptVerdict::Waiting {
                    reason: reason.clone(),
                },
                Some(WorkAvailability::Waiting { reason }),
            ),
            AttemptDirective::ObserveBlocked(reason) => (
                AttemptVerdict::Blocked {
                    reason: reason.clone(),
                },
                Some(WorkAvailability::Blocked { reason }),
            ),
            AttemptDirective::ProposeBlocked { reason, assessment } => {
                // Uncertainty confirmed by the journal is a global execution
                // barrier, regardless of the model's remaining-work report.
                if let Some(reason @ BlockReason::UncertainEffect { .. }) =
                    assessment.confirmed_blocker
                {
                    return Ok((
                        AttemptVerdict::Blocked {
                            reason: reason.clone(),
                        },
                        Some(WorkAvailability::Blocked { reason }),
                    ));
                }
                let rejection = if assessment.confirmed_blocker.as_ref() != Some(&reason) {
                    Some(BlockRejection::Unconfirmed)
                } else if assessment.actionable_updates {
                    Some(BlockRejection::ActionableUpdate)
                } else if self
                    .work
                    .values()
                    .any(|item| item.id != attempt.item && runnable(item, now))
                {
                    Some(BlockRejection::IndependentWork)
                } else {
                    None
                };
                match rejection {
                    Some(reason) => (AttemptVerdict::BlockProposalRejected { reason }, None),
                    None => (
                        AttemptVerdict::Blocked {
                            reason: reason.clone(),
                        },
                        Some(WorkAvailability::Blocked { reason }),
                    ),
                }
            }
            AttemptDirective::ProposeCompletion { proposal, context } => {
                let result = if attempt.criteria_revision != self.criteria.revision {
                    Err("goal criteria changed during this attempt".into())
                } else if self.uncertain().is_some() {
                    Err("goal has an unresolved external effect".into())
                } else {
                    validate_completion(&self.criteria, &proposal, &context)
                        .map_err(|error| error.to_string())
                };
                match result {
                    Ok(record) => (
                        AttemptVerdict::Complete { record },
                        Some(WorkAvailability::Finished),
                    ),
                    Err(detail) => (AttemptVerdict::CompletionRejected { detail }, None),
                }
            }
        };
        if let Some(availability) = &result.1 {
            validate_availability(availability)?;
        }
        Ok(result)
    }

    fn stop(&mut self, halt: Halt) {
        // The journal retires the timer with the halt. Nothing will wake
        // this item until the user resumes or reopens the goal.
        for item in self.work.values_mut() {
            if matches!(
                item.availability,
                WorkAvailability::Waiting {
                    reason: WaitReason::Timer
                }
            ) {
                item.availability = WorkAvailability::Ready;
            }
        }
        self.halt = Some(halt);
    }

    fn resume(
        &mut self,
        retry_item: Option<WorkItemId>,
        now: TimestampMs,
    ) -> Result<GoalEvent, GoalError> {
        self.require_live_goal()?;
        self.require_no_attempt()?;
        if let Some((_, reason)) = self.uncertain() {
            return Err(GoalError::RecoveryBlocked(reason.clone()));
        }
        let next = self.active_status(now);
        let retry_item = match (retry_item, &next) {
            (Some(item), _) => Some(item),
            (
                None,
                GoalStatus::Blocked {
                    block: GoalBlock::NoProgress { item },
                },
            ) => Some(*item),
            // The user may retry work that waits for a permission as it is.
            (
                None,
                GoalStatus::Blocked {
                    block:
                        GoalBlock::Work {
                            item,
                            reason: BlockReason::Permission { .. },
                        },
                },
            ) => Some(*item),
            _ => None,
        };
        if let Some(id) = retry_item {
            let item = self.item_mut(id)?;
            match &item.availability {
                WorkAvailability::Ready => item.retry.reset(WorkReset::UserRecovery),
                WorkAvailability::Blocked {
                    reason: BlockReason::Permission { .. },
                } => {
                    item.availability = WorkAvailability::Ready;
                    item.retry.reset(WorkReset::UserRecovery);
                }
                WorkAvailability::Blocked { reason } => {
                    return Err(GoalError::RecoveryBlocked(reason.clone()));
                }
                _ => return Err(GoalError::NotRunnable),
            }
        } else if let GoalStatus::Blocked {
            block: GoalBlock::Work { reason, .. },
        } = next
        {
            return Err(GoalError::RecoveryBlocked(reason));
        }
        self.halt = None;
        Ok(GoalEvent::Resumed { retry_item })
    }

    fn reopen(&mut self) -> Result<GoalEvent, GoalError> {
        self.require_no_attempt()?;
        if !matches!(self.halt, Some(Halt::Complete { .. } | Halt::Cancelled)) {
            return Err(GoalError::Invalid(
                "only a completed or cancelled goal can reopen",
            ));
        }
        if let Some((_, reason)) = self.uncertain() {
            return Err(GoalError::RecoveryBlocked(reason.clone()));
        }
        let reset_items = self
            .work
            .values_mut()
            .map(|item| {
                if item.availability == WorkAvailability::Finished {
                    item.availability = WorkAvailability::Ready;
                }
                item.retry.reset(WorkReset::UserRecovery);
                item.id
            })
            .collect();
        self.halt = None;
        Ok(GoalEvent::Reopened { reset_items })
    }

    fn active_status(&self, now: TimestampMs) -> GoalStatus {
        if let Some((item, reason)) = self.uncertain() {
            return GoalStatus::Blocked {
                block: GoalBlock::Work {
                    item,
                    reason: reason.clone(),
                },
            };
        }
        if self.attempt.is_some() || self.work.values().any(|item| runnable(item, now)) {
            return GoalStatus::Running;
        }
        let mut earliest_backoff = None;
        let mut waiting = None;
        let mut blocker = None;
        let mut exhausted = None;
        for item in self.work.values() {
            match &item.availability {
                WorkAvailability::Ready if item.retry.exhausted() => {
                    exhausted.get_or_insert(item.id);
                }
                WorkAvailability::Ready => {
                    if let Some(until) = item.retry.eligible_at().filter(|until| *until > now) {
                        let candidate = (until, item.id);
                        earliest_backoff = Some(
                            earliest_backoff.map_or(candidate, |old: (TimestampMs, WorkItemId)| {
                                old.min(candidate)
                            }),
                        );
                    }
                }
                WorkAvailability::Waiting { reason } => {
                    waiting.get_or_insert((item.id, reason));
                }
                WorkAvailability::Blocked { reason } => {
                    blocker.get_or_insert((item.id, reason));
                }
                WorkAvailability::Finished => {}
            }
        }
        if let Some((until, item)) = earliest_backoff {
            return GoalStatus::Waiting {
                item,
                reason: WaitReason::Backoff { until },
            };
        }
        if let Some((item, reason)) = waiting {
            return GoalStatus::Waiting {
                item,
                reason: reason.clone(),
            };
        }
        let block = if let Some((item, reason)) = blocker {
            GoalBlock::Work {
                item,
                reason: reason.clone(),
            }
        } else if let Some(item) = exhausted {
            GoalBlock::NoProgress { item }
        } else {
            GoalBlock::MissingCompletionEvidence
        };
        GoalStatus::Blocked { block }
    }

    fn uncertain(&self) -> Option<(WorkItemId, &BlockReason)> {
        self.work
            .values()
            .find_map(|item| match &item.availability {
                WorkAvailability::Blocked {
                    reason: reason @ BlockReason::UncertainEffect { .. },
                } => Some((item.id, reason)),
                _ => None,
            })
    }

    fn item(&self, id: WorkItemId) -> Result<&WorkItem, GoalError> {
        self.work.get(&id).ok_or(GoalError::UnknownWork(id))
    }

    fn item_mut(&mut self, id: WorkItemId) -> Result<&mut WorkItem, GoalError> {
        self.work.get_mut(&id).ok_or(GoalError::UnknownWork(id))
    }

    fn require_live_goal(&self) -> Result<(), GoalError> {
        if matches!(self.halt, Some(Halt::Complete { .. } | Halt::Cancelled)) {
            return Err(GoalError::Invalid(
                "goal has finished; reopen it explicitly",
            ));
        }
        Ok(())
    }

    fn require_no_attempt(&self) -> Result<(), GoalError> {
        if self.attempt.is_some() {
            return Err(GoalError::ActiveAttempt);
        }
        Ok(())
    }
}

impl AttemptStart {
    /// The retry state that settling this attempt without progress, with
    /// `verdict`, leaves its item's `retry` in, or `None` when such an
    /// attempt is not charged. `failure` is the model failure that ended
    /// the attempt, which the item keeps as its last failure. Settling
    /// charges here and `unchanged_charge` predicts the charge here, so the
    /// two always agree.
    fn unchanged_retry(
        &self,
        retry: &WorkRetry,
        verdict: &AttemptVerdict,
        failure: Option<&str>,
        now: TimestampMs,
    ) -> Option<WorkRetry> {
        matches!(
            verdict,
            AttemptVerdict::Continue
                | AttemptVerdict::BlockProposalRejected { .. }
                | AttemptVerdict::CompletionRejected { .. }
        )
        .then(|| {
            let mut retry = retry.clone();
            retry.unchanged_attempt(self.mail, failure, now);
            retry
        })
    }
}

/// The model failure that ended an attempt, when `directive` reports one.
fn model_failure(directive: &AttemptDirective) -> Option<&str> {
    match directive {
        AttemptDirective::TransientFailure { error, .. } => Some(error),
        _ => None,
    }
}

fn retry_deadline(directive: &AttemptDirective, now: TimestampMs) -> Option<TimestampMs> {
    match directive {
        AttemptDirective::TransientFailure {
            retry_not_before, ..
        } => retry_not_before.filter(|at| *at > now),
        _ => None,
    }
}

fn runnable(item: &WorkItem, now: TimestampMs) -> bool {
    item.availability == WorkAvailability::Ready
        && !item.retry.exhausted()
        && item.retry.eligible_at().is_none_or(|until| now >= until)
}

fn validate_registration(
    registration: WorkRegistration,
    id: WorkItemId,
    criteria_revision: Revision,
) -> Result<WorkItem, GoalError> {
    validate_text(
        &registration.label,
        MAX_LABEL_BYTES,
        "invalid work-item label",
    )?;
    validate_availability(&registration.availability)?;
    check_criteria_revision(criteria_revision, registration.progress.criteria_revision)?;
    registration.progress.validate()?;
    Ok(WorkItem {
        id,
        key: registration.key,
        label: registration.label,
        progress: registration.progress,
        availability: registration.availability,
        retry: WorkRetry::default(),
        interrupted_child: None,
    })
}

fn check_criteria_revision(expected: Revision, actual: Revision) -> Result<(), GoalError> {
    if actual != expected {
        return Err(GoalError::CriteriaRevision { expected });
    }
    Ok(())
}

fn validate_text(value: &str, limit: usize, error: &'static str) -> Result<(), GoalError> {
    if value.trim().is_empty() || value.len() > limit {
        return Err(GoalError::Invalid(error));
    }
    Ok(())
}

fn validate_availability(availability: &WorkAvailability) -> Result<(), GoalError> {
    match availability {
        WorkAvailability::Waiting {
            reason: WaitReason::Backoff { .. },
        } => Err(GoalError::Invalid(
            "backoff comes from the persisted retry policy",
        )),
        WorkAvailability::Blocked {
            reason:
                BlockReason::Dependency {
                    detail,
                    next_action,
                    ..
                },
        }
        | WorkAvailability::Blocked {
            reason:
                BlockReason::Permission {
                    permission: detail,
                    next_action,
                },
        } => {
            validate_text(detail, MAX_LABEL_BYTES, "invalid blocker detail")?;
            validate_text(
                next_action,
                MAX_LABEL_BYTES,
                "invalid blocker recovery action",
            )
        }
        _ => Ok(()),
    }
}
