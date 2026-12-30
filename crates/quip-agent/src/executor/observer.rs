//! One peer at a safe parent boundary. It has no executor, tool journal,
//! shell, worktree or agent identity of its own.
pub(crate) mod feed;
mod mcp;
mod migration;
mod notes;
mod request;

use super::*;
use crate::redact::ActiveRevision;
use crate::secrets::KnownSecrets;
use crate::untrusted::{MessageOrigin, Provenance};
use sha2::{Digest, Sha256};

pub(super) const MEMORY_REFINED: &str =
    "Observer for memory: Condensed MEMORY.md after the latest edit.";

#[derive(Default)]
pub(super) struct State {
    seen: Option<NodeId>,
    checked: bool,
    enabled: bool,
    idle_question: bool,
    since_review: usize,
    nudges: usize,
    reopened: bool,
    defer_review: bool,
    last_note: Option<String>,
    memory: Option<notes::Snapshot>,
    pub(super) finishing: bool,
    pub(super) reviewed_memory: bool,
}

impl State {
    // A queue batch delivered at the final boundary starts new work. A
    // message delivered mid-generation still has an outstanding parent.
    pub(super) fn answered(&mut self) {
        self.checked = false;
        self.since_review = 0;
    }

    pub(super) fn addressed(projection: &NativeProjection) -> bool {
        projection.provenance.last() == Some(&Provenance::new(MessageOrigin::User))
            && projection.messages.last().is_some_and(|m| {
                matches!(m.content.as_slice(),
                [ContentBlock::Text {text, ..}] if text.trim_start().starts_with("/observer "))
            })
    }

    pub(super) fn settled(&mut self) {
        self.checked = true;
        self.defer_review = false;
        self.since_review += 1;
    }

    pub(super) fn due(&mut self, projection: &NativeProjection, fresh: bool) -> bool {
        let id = projection
            .sources
            .iter()
            .rev()
            .find(|row| row.message_count > 0)
            .map(|row| row.node_id);
        if self.checked && self.seen == id {
            return false;
        }
        // Only this run's activity determines whether the parent is owed
        // a response. A previous turn can end on a registered wait or be
        // paused before its very first answer. Neither is work to restart.
        self.idle_question = fresh && !self.checked && projection.unread_mail.is_none();
        self.checked = true;
        self.seen = id;
        true
    }

    pub(super) fn review_final(&self) -> bool {
        self.enabled && !self.reopened
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Outcome {
    Continue,
    Resume,
    Answered,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Question,
    Progress,
    Final,
    Memory,
}

struct Review<'a> {
    lease: RunLease,
    session: SessionId,
    settings: ObserverSettings,
    purpose: Purpose,
    feed: &'a feed::Feed,
    memory: Option<&'a str>,
    stop: &'a Cancellation,
    privacy: ActiveRevision,
    changed: usize,
}

impl Executor {
    pub(super) async fn parent_observer(&self, session: SessionId) -> ObserverSettings {
        if self.private || self.delegated || self.memory_migration() {
            return ObserverSettings::default();
        }
        self.journal
            .observer_settings(session)
            .await
            .unwrap_or_default()
    }

    async fn notes_access(&self, session: SessionId, edit: bool) -> bool {
        let Ok(filter) = self.current_tool_filter(session).await else {
            return false;
        };
        let Ok(permissions) = self.current_permissions() else {
            return false;
        };
        self.memory_access(permissions) == memory::Access::Available
            && self.tool_enabled("read", permissions, &filter)
            && (!edit || self.tool_enabled("edit", permissions, &filter))
    }

    async fn observer_snapshot(&self, session: SessionId) -> Option<String> {
        if !self.notes_access(session, false).await {
            return None;
        }
        let mut text = self.coordinated.as_ref()?.observer_memory().await?;
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.redact_string(&mut text);
        }
        Some(KnownSecrets::default().redact_generated(&text).into_owned())
    }

    /// A question sent during a tool call has a separate atomic queue
    /// receipt. Never append a note between the call and its result.
    pub(super) async fn observer_question(
        &self,
        lease: RunLease,
        loaded: &LoadedContext,
        stop: &Cancellation,
    ) -> Option<String> {
        let privacy = ActiveRevision::read(self.secrets.as_deref())?;
        if self.delegated || self.private || self.memory_migration() || privacy.entries != 0 {
            return None;
        }
        let session = loaded.branch.session_id;
        let settings = self.parent_observer(session).await;
        let feed = feed::collect(&loaded.projection, self.secrets.as_deref())?;
        feed.question.as_ref()?;
        let memory = if settings.enabled {
            self.observer_snapshot(session).await
        } else {
            None
        };
        let review = Review {
            lease,
            session,
            settings,
            purpose: Purpose::Question,
            feed: &feed,
            memory: memory.as_deref(),
            stop,
            privacy,
            changed: 0,
        };
        let response = if settings.enabled {
            tokio::time::timeout(
                std::time::Duration::from_secs(45),
                self.observer_request(&review),
            )
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        if self.parent_observer(session).await != settings
            || stop.is_cancelled()
            || ActiveRevision::read(self.secrets.as_deref()) != Some(privacy)
        {
            return None;
        }
        let mut note = question_reply(settings.enabled, response.as_deref());
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.redact_string(&mut note);
        }
        Some(note)
    }

    pub(super) async fn observe_boundary(
        &self,
        lease: RunLease,
        loaded: &LoadedContext,
        state: &mut State,
        finishing: bool,
        stop: &Cancellation,
    ) -> Result<Outcome, ExecutorError> {
        let projection = &loaded.projection;
        let session = loaded.branch.session_id;
        let settings = self.parent_observer(session).await;
        state.enabled = settings.enabled;
        if State::addressed(projection) {
            let answer = self.observer_question(lease, loaded, stop).await;
            if stop.is_cancelled() {
                return Ok(Outcome::Resume);
            }
            let note = answer.unwrap_or_else(|| question_reply(settings.enabled, None));
            self.observer_note(lease, &loaded.branch, note, state.idle_question)
                .await?;
            return Ok(if state.idle_question {
                Outcome::Answered
            } else {
                Outcome::Resume
            });
        }
        if !settings.enabled {
            state.memory = None;
            return Ok(Outcome::Continue);
        }
        if state.defer_review && !finishing {
            return Ok(Outcome::Continue);
        }
        state.defer_review = false;
        let privacy = ActiveRevision::read(self.secrets.as_deref());
        let Some(privacy) = privacy.filter(|epoch| epoch.entries == 0) else {
            return Ok(Outcome::Continue);
        };
        let memory = self.observer_snapshot(session).await;
        let snapshot = memory.as_deref().map(notes::Snapshot::new);
        let changed = snapshot
            .as_ref()
            .zip(state.memory.as_ref())
            .and_then(|(new, old)| new.change(old));
        // Keep the last reviewed fingerprint until a decision arrives. A
        // steering message may cancel a review without changing the file.
        if changed.is_none() && state.memory.is_none() {
            state.memory = snapshot;
        }
        let purpose = if changed.is_some() && self.notes_access(session, true).await {
            Purpose::Memory
        } else if finishing {
            Purpose::Final
        } else if state.since_review >= 3 {
            Purpose::Progress
        } else {
            return Ok(Outcome::Continue);
        };
        let Some(feed) = feed::collect(projection, self.secrets.as_deref()) else {
            return Ok(Outcome::Continue);
        };
        if purpose == Purpose::Progress {
            state.since_review = 0;
        }
        let review = Review {
            lease,
            session,
            settings,
            purpose,
            feed: &feed,
            memory: memory.as_deref(),
            stop,
            privacy,
            changed: changed.unwrap_or_default(),
        };
        let mut changes = self.journal.tool_input_changes(session);
        // Subscribe before testing the durable queue. On any new input
        // recheck steering before the parent can dispatch another request.
        let skip = if finishing {
            Outcome::Continue
        } else {
            Outcome::Resume
        };
        let pending = || {
            self.journal
                .observer_input_pending(session, loaded.branch.id, finishing)
        };
        if pending().await.unwrap_or(true) {
            state.defer_review = true;
            return Ok(skip);
        }
        // The watch signals any chat commit, including a rename. Keep the
        // same inference stream until the queue or mailbox needs attention.
        let response = {
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(45),
                self.observer_request(&review),
            );
            tokio::pin!(response);
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(skip),
                    open = async {
                        match &mut changes {
                            Some(watch) => watch.changed().await.is_ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        if !open || pending().await.unwrap_or(true)
                            || !self.journal.pending_agent_context(session, 1).await
                                .is_ok_and(|(cursor, _)| cursor.accepted == cursor.consumed)
                        {
                            state.defer_review = true;
                            return Ok(skip);
                        }
                    },
                    result = &mut response => break result.ok().flatten(),
                }
            }
        };
        if self.parent_observer(session).await != settings
            || stop.is_cancelled()
            || ActiveRevision::read(self.secrets.as_deref()) != Some(privacy)
        {
            return Ok(Outcome::Continue);
        }
        let Some(response) = response else {
            return Ok(Outcome::Continue);
        };
        let text = response.trim();
        if purpose == Purpose::Memory {
            state.memory = memory.as_deref().map(notes::Snapshot::new);
        }
        let (note, intervene) = if purpose == Purpose::Memory && text.starts_with("EDIT ") {
            let Some(original) = memory else {
                return Ok(Outcome::Continue);
            };
            let Some(revised) = notes::apply(&original, text, self.secrets.as_deref()) else {
                return Ok(Outcome::Continue);
            };
            let digest = notes::Snapshot::new(&revised);
            let Some(tools) = self.coordinated.as_ref() else {
                return Ok(Outcome::Continue);
            };
            if !self.notes_access(session, true).await
                || stop.is_cancelled()
                || !tools.refine_memory(original, revised).await
            {
                return Ok(Outcome::Continue);
            }
            state.memory = Some(digest);
            (MEMORY_REFINED.into(), false)
        } else if let Some(note) = parse(purpose, text) {
            note
        } else {
            return Ok(Outcome::Continue);
        };
        if (note != MEMORY_REFINED && state.last_note.as_ref() == Some(&note))
            || (intervene && state.nudges >= 2)
        {
            return Ok(Outcome::Continue);
        }
        let mut note = note;
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.redact_string(&mut note);
        }
        self.observer_note(lease, &loaded.branch, note.clone(), finishing && !intervene)
            .await?;
        state.last_note = Some(note);
        if intervene {
            state.nudges += 1;
            state.reopened |= finishing;
        }
        Ok(if !finishing || intervene {
            Outcome::Resume
        } else {
            Outcome::Continue
        })
    }

    pub(super) async fn observer_note(
        &self,
        lease: RunLease,
        branch: &Branch,
        note: String,
        complete: bool,
    ) -> Result<(), ExecutorError> {
        self.append(
            lease,
            branch,
            NodePayload::CustomMessage {
                kind: if complete {
                    OBSERVER_FINAL_KIND
                } else {
                    OBSERVER_KIND
                }
                .into(),
                display: true,
                content: vec![ContentBlock::text(note)],
            },
        )
        .await?;
        Ok(())
    }
}

fn question_reply(enabled: bool, response: Option<&str>) -> String {
    if let Some((note, _)) = parse(Purpose::Question, response.unwrap_or_default().trim()) {
        return note;
    }
    if enabled {
        "Observer: I couldn’t complete this review. Check the model and the context share in /observer.".into()
    } else {
        "Observer: Turn me on in /observer to ask a question.".into()
    }
}

fn parse(purpose: Purpose, text: &str) -> Option<(String, bool)> {
    let (kind, body) = text.split_once(' ')?;
    let body = body.trim();
    if body.len() > 1600
        || body.chars().any(char::is_control)
        || compaction::validate_review_summary(body).is_err()
        || KnownSecrets::default().redact_generated(body) != body
    {
        return None;
    }
    let prefix = match (purpose, kind) {
        (Purpose::Question, "REPLY") => "Observer",
        (Purpose::Question, _) => return None,
        (_, "ADVISE") => "Observer",
        (Purpose::Progress | Purpose::Final, "INTERVENE") => "Observer intervention",
        (_, "COMPACTION") => "Observer for compaction",
        (_, "MEMORY") => "Observer for memory",
        _ => return None,
    };
    Some((format!("{prefix}: {body}"), kind == "INTERVENE"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_messages_never_turn_questions_or_proposals_into_actions() {
        assert_eq!(
            parse(Purpose::Question, "REPLY Yes."),
            Some(("Observer: Yes.".into(), false))
        );
        assert_eq!(
            parse(Purpose::Final, "INTERVENE Revisit task one."),
            Some(("Observer intervention: Revisit task one.".into(), true))
        );
        for text in [
            "QUIET",
            "REPLY",
            "EDIT {}",
            "INTERVENE do this",
            "REPLY \u{1b}[1m",
        ] {
            assert!(parse(Purpose::Question, text).is_none());
        }
        assert!(parse(Purpose::Memory, "INTERVENE wait").is_none());
        assert!(parse(Purpose::Progress, "REPLY private").is_none());
        assert!(parse(Purpose::Progress, &format!("ADVISE {}", "a".repeat(1601))).is_none());
    }
}
