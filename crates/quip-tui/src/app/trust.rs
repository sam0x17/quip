//! Project trust in the terminal, as the reference agent 1.8.0 shows it:
//! the question an attach or `/reload` asks when a chat folder's MCP servers
//! or extensions wait for a decision (`core/project-trust.js` through the
//! extension selector), the `/trust` dialog (`trust-selector.js`), and the
//! warning line after a chat is shown (`renderProjectTrustWarningIfNeeded`).
//! Quip decides per resource, so the question lists the resources under
//! review in the selector's description, and `/trust` adds them under a
//! `Pending review` line. A decision applies at the daemon's next check, so
//! no text asks for a restart. The listing counts the resources that do not
//! start in a row of their own, and Ctrl+O names each of them under
//! `[Resource diagnostics]`.
//!
//! Before any chat is shown the question is the whole screen, as the
//! reference agent's startup dialog is; in a chat it takes the editor's
//! place. Either way it takes every key until it is answered.

use super::{
    App, Screen,
    dialog::{Selector, SelectorKey, selector_hints},
    listing::TrustListing,
};
use crate::{
    network::{
        Action, Update,
        trust::{Choice, Read},
    },
    palette::role,
    transcript::{safe_text, span_rows, text_rows},
};
use crossterm::event::KeyEvent;
use quip_types::{
    ProjectResourceInfo, ProjectResourceKind, ProjectTrustChoice, ProjectTrustView,
    ResourceTrustState, RunState, SessionId,
};
use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

/// The question's sentence. The reference agent names its packages and
/// settings here; Quip loads prompts and context files without trust and
/// gates only the executables.
pub(super) const SENTENCE: &str =
    "This allows Quip to start project MCP servers and execute project extensions.";
/// The warning after a chat is shown in a folder whose valid resources do
/// not start because it is not trusted.
pub(super) const UNTRUSTED: &str = "This project is not trusted. Project MCP servers and extensions are ignored. Use /trust to save a trust decision.";
/// The warning when some resources of a trusted folder are new or changed.
pub(super) const CHANGED: &str = "Project resources changed since they were trusted. New or changed MCP servers and extensions are ignored. Use /trust to review them.";
/// The most resources a dialog lists.
const LISTED: usize = 8;

/// The terminal's project trust state.
#[derive(Default)]
pub(super) struct Trust {
    dialog: Option<Dialog>,
    /// The attached chat's latest view, for the listing.
    pub(super) view: Option<ProjectTrustView>,
    /// The manifest digest the attached chat's warning lines last looked at.
    warned: Option<String>,
    /// A read the worker owes the attached chat: after a run ended, or
    /// after `/reload`.
    due: Option<(SessionId, Read)>,
    /// The chat owed a read after `/settings` saved a new fallback. It is
    /// kept apart from `due`, since only this read also reads the chat's
    /// inventory and extension commands again.
    fallback_due: Option<SessionId>,
    /// The chat and the ids of the resources its view started when
    /// `/settings` last saved a new fallback, until that save's read
    /// arrives, which warns when any of them stopped.
    started: Option<(SessionId, Vec<String>)>,
    /// The chat shown after the last update, and whether its run was
    /// active then.
    seen: Option<(SessionId, bool)>,
}

enum Dialog {
    Question(Question),
    Manage(Manage),
}

/// One choice of a dialog.
struct TrustOption {
    label: String,
    choice: ProjectTrustChoice,
    /// The folder the choice saves a decision for, which `/trust` marks with
    /// `✓` when the saved decision names it; `None` for a choice for this
    /// chat only.
    saved_path: Option<String>,
}

impl TrustOption {
    fn trusted(&self) -> bool {
        self.choice.approves_resources()
    }
}

/// The reference agent's `getProjectTrustOptions`: the parent folder's
/// option is left out at `/`, and the options for this chat only are the
/// question's.
fn options(view: &ProjectTrustView, session_only: bool) -> Vec<TrustOption> {
    let option = |label: &str, choice, saved_path: Option<&String>| TrustOption {
        label: label.into(),
        choice,
        saved_path: saved_path.cloned(),
    };
    let mut options = vec![option("Trust", ProjectTrustChoice::Trust, Some(&view.root))];
    if let Some(parent) = &view.parent {
        options.push(TrustOption {
            label: format!("Trust parent folder ({parent})"),
            choice: ProjectTrustChoice::TrustParent,
            saved_path: Some(parent.clone()),
        });
    }
    if session_only {
        options.push(option(
            "Trust (this session only)",
            ProjectTrustChoice::TrustSession,
            None,
        ));
    }
    options.push(option(
        "Do not trust",
        ProjectTrustChoice::Untrust,
        Some(&view.root),
    ));
    if session_only {
        options.push(option(
            "Do not trust (this session only)",
            ProjectTrustChoice::UntrustSession,
            None,
        ));
    }
    options
}

/// What a resource starts, as a dialog line names it.
fn kind(kind: ProjectResourceKind) -> &'static str {
    match kind {
        ProjectResourceKind::McpStdio | ProjectResourceKind::McpHttp => "MCP server",
        ProjectResourceKind::Extension => "extension",
        ProjectResourceKind::Hook => "hook",
    }
}

/// A valid resource that does not start for this chat.
fn pending(resource: &ProjectResourceInfo) -> bool {
    !resource.admitted && !matches!(resource.state, ResourceTrustState::Invalid { .. })
}

/// A resource waiting for review: new or changed since the decision, and
/// not started.
fn under_review(resource: &ProjectResourceInfo) -> bool {
    !resource.admitted
        && matches!(
            resource.state,
            ResourceTrustState::New | ResourceTrustState::Changed { .. }
        )
}

/// The dialogs' lines for `resources`, at most [`LISTED`], then how many
/// more there are: `new      MCP server notes: ./server.sh --stdio`.
fn resource_lines<'a>(
    resources: impl Iterator<Item = &'a ProjectResourceInfo>,
    omitted: u32,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut more = usize::try_from(omitted).unwrap_or(usize::MAX);
    for resource in resources {
        if lines.len() == LISTED {
            more = more.saturating_add(1);
            continue;
        }
        let (state, detail) = match &resource.state {
            ResourceTrustState::New => ("new", resource.summary.as_str()),
            ResourceTrustState::Changed { .. } => ("changed", resource.summary.as_str()),
            ResourceTrustState::Invalid { reason } => ("invalid", reason.as_str()),
            ResourceTrustState::Approved => ("approved", resource.summary.as_str()),
            ResourceTrustState::Disabled => ("disabled", resource.summary.as_str()),
        };
        lines.push(format!(
            "{state:<8} {} {}: {detail}",
            kind(resource.kind),
            resource.name
        ));
    }
    if more > 0 {
        lines.push(format!(
            "… and {more} more. Run quip trust status for the full list."
        ));
    }
    lines
}

/// The question: the reference agent's startup trust dialog.
struct Question {
    view: ProjectTrustView,
    options: Vec<TrustOption>,
    selector: Selector,
    /// The answer went to the worker, which closes the question or draws it
    /// again; keys wait until then.
    sent: bool,
}

impl Question {
    fn new(view: ProjectTrustView, selected: usize) -> Self {
        let options = options(&view, true);
        let title = format!("Trust project folder?\n{}\n\n{SENTENCE}", view.root);
        let description = resource_lines(
            view.resources.iter().filter(|resource| {
                under_review(resource)
                    || matches!(resource.state, ResourceTrustState::Invalid { .. })
            }),
            view.omitted_resources,
        )
        .join("\n");
        let selector = Selector::new(
            title,
            options.iter().map(|option| option.label.clone()).collect(),
        )
        .with_description(description)
        .with_selected(selected);
        Self {
            view,
            options,
            selector,
            sent: false,
        }
    }
}

/// `/trust`: the reference agent's trust selector.
struct Manage {
    view: ProjectTrustView,
    options: Vec<TrustOption>,
    /// Keys and the selection; the dialog draws itself.
    selector: Selector,
}

impl Manage {
    fn new(view: ProjectTrustView) -> Self {
        let options = options(&view, false);
        // The selection starts on the saved decision's option.
        let selected = options
            .iter()
            .position(|option| saved_option(&view, option))
            .unwrap_or(0);
        let selector = Selector::new(
            "Project trust",
            options.iter().map(|option| option.label.clone()).collect(),
        )
        .with_selected(selected);
        Self {
            view,
            options,
            selector,
        }
    }

    fn rows(&self, width: u16, keys: &crate::keymap::Keymap) -> Vec<Line<'static>> {
        let view = &self.view;
        let width = width.max(1);
        let rule = Line::styled("─".repeat(usize::from(width)), role("border"));
        let (accent, muted) = (role("accent"), role("muted"));
        let mut lines = vec![rule.clone(), Line::raw("")];
        lines.extend(text_rows(
            "Project trust",
            width,
            accent.add_modifier(Modifier::BOLD),
        ));
        lines.extend(text_rows(&view.root, width, muted));
        lines.push(Line::raw(""));
        lines.extend(text_rows(
            &format!("Saved decision: {}", saved_decision(view)),
            width,
            muted,
        ));
        lines.extend(text_rows(
            &format!(
                "Current session: {}",
                if view.effective_trusted {
                    "trusted"
                } else {
                    "untrusted"
                }
            ),
            width,
            muted,
        ));
        let review = view
            .resources
            .iter()
            .filter(|resource| under_review(resource))
            .count();
        if review > 0 {
            lines.extend(text_rows(
                &format!(
                    "Pending review: {review} new or changed resource{}",
                    if review == 1 { "" } else { "s" }
                ),
                width,
                muted,
            ));
            lines.extend(text_rows(
                &resource_lines(
                    view.resources
                        .iter()
                        .filter(|resource| under_review(resource)),
                    0,
                )
                .join("\n"),
                width,
                role("text"),
            ));
        }
        lines.push(Line::raw(""));
        let selected = self.selector.selected_index();
        for (index, option) in self.options.iter().enumerate() {
            let chosen = index == selected;
            let spans = [
                Span::styled(if chosen { "→ " } else { "  " }, accent),
                Span::styled(
                    if saved_option(view, option) {
                        "✓ "
                    } else {
                        "  "
                    },
                    accent,
                ),
                Span::styled(
                    option.label.as_str(),
                    if chosen { accent } else { role("text") },
                ),
            ];
            lines.extend(span_rows(&spans, width));
        }
        lines.push(Line::raw(""));
        let hints = selector_hints(keys, "save");
        lines.extend(span_rows(&hints, width));
        lines.extend([Line::raw(""), rule]);
        lines
    }
}

/// The reference agent's `formatDecision`.
fn saved_decision(view: &ProjectTrustView) -> String {
    let Some(saved) = &view.saved else {
        return "none".into();
    };
    let label = if saved.trusted {
        "trusted"
    } else {
        "untrusted"
    };
    if saved.inherited || saved.path != view.root {
        format!("{label} (inherited from {})", saved.path)
    } else {
        format!("{label} ({})", saved.path)
    }
}

/// The reference agent's `isSavedOption`.
fn saved_option(view: &ProjectTrustView, option: &TrustOption) -> bool {
    view.saved.as_ref().is_some_and(|saved| {
        option.saved_path.as_ref() == Some(&saved.path) && saved.trusted == option.trusted()
    })
}

/// The warning for a chat whose folder holds valid resources that do not
/// start: not trusted, or trusted with new or changed resources.
fn warning(view: &ProjectTrustView) -> Option<&'static str> {
    if !view.resources.iter().any(pending) {
        return None;
    }
    Some(if view.effective_trusted {
        CHANGED
    } else {
        UNTRUSTED
    })
}

impl App {
    /// Whether a trust dialog is on screen, which takes every key. The
    /// picker draws over a dialog in a chat, and a dialog it hides takes no
    /// keys.
    pub(super) fn trust_open(&self) -> bool {
        self.trust.dialog.is_some() && (self.screen != Screen::Picker || self.trust_startup())
    }

    /// Whether the question is the whole screen: no chat is shown yet.
    pub(super) fn trust_startup(&self) -> bool {
        self.session.is_none() && matches!(self.trust.dialog, Some(Dialog::Question(_)))
    }

    /// The whole screen while no chat is shown: the question, then the
    /// status when a choice was refused.
    pub(super) fn trust_startup_rows(&self, width: u16) -> Vec<Line<'static>> {
        let mut rows = self.trust_rows(width).unwrap_or_default();
        if super::render::visible_status(&self.status) {
            rows.extend(text_rows(&self.status, width, role("muted")));
        }
        rows
    }

    /// The open dialog's rows, which take the editor's place.
    pub(super) fn trust_rows(&self, width: u16) -> Option<Vec<Line<'static>>> {
        Some(match self.trust.dialog.as_ref()? {
            Dialog::Question(question) => question.selector.render_with(width, &self.keymap),
            Dialog::Manage(manage) => manage.rows(width, &self.keymap),
        })
    }

    /// Every key goes to the open dialog: Up/`k` and Down/`j`, Enter or
    /// Ctrl+J to choose, Escape or Ctrl+C to cancel. Ctrl+C never exits
    /// here. In a chat, the question passes Ctrl+O on to the tool output,
    /// as the reference agent's selector does.
    pub(super) fn trust_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let shown = self.session.is_some();
        match self.trust.dialog.as_mut() {
            Some(Dialog::Question(question)) => {
                if question.sent {
                    return false;
                }
                let action = match question.selector.key_with(key, &self.keymap) {
                    SelectorKey::Confirm => {
                        let option = &question.options[question.selector.selected_index()];
                        Action::TrustChoice(Box::new(Choice {
                            session_id: question.view.session_id,
                            choice: option.choice,
                            root: question.view.root.clone(),
                            digest: question.view.manifest_digest.clone(),
                        }))
                    }
                    SelectorKey::Cancel => Action::TrustCancel {
                        session_id: question.view.session_id,
                        digest: question.view.manifest_digest.clone(),
                    },
                    SelectorKey::ToggleTools if shown => {
                        self.toggle_tool_output();
                        return false;
                    }
                    SelectorKey::ToggleTools | SelectorKey::Moved | SelectorKey::Ignored => {
                        return false;
                    }
                };
                if actions.try_send(action).is_ok() {
                    question.sent = true;
                    self.status.clear();
                } else {
                    self.status = "Client queue is busy; try again shortly.".into();
                }
            }
            Some(Dialog::Manage(manage)) => match manage.selector.key_with(key, &self.keymap) {
                SelectorKey::Confirm => {
                    let option = &manage.options[manage.selector.selected_index()];
                    let action = Action::TrustChoice(Box::new(Choice {
                        session_id: manage.view.session_id,
                        choice: option.choice,
                        root: manage.view.root.clone(),
                        digest: manage.view.manifest_digest.clone(),
                    }));
                    if actions.try_send(action).is_ok() {
                        self.trust.dialog = None;
                        self.status.clear();
                    } else {
                        self.status = "Client queue is busy; try again shortly.".into();
                    }
                }
                SelectorKey::Cancel => self.trust.dialog = None,
                SelectorKey::ToggleTools | SelectorKey::Moved | SelectorKey::Ignored => {}
            },
            None => {}
        }
        false
    }

    /// `/trust`. A child agent's chat follows its root chat's decision.
    pub(super) fn open_trust(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let Some(session) = &self.session else {
            self.status = "Open a chat before using /trust.".into();
            return false;
        };
        if session.root_id != session.id {
            self.status = crate::network::trust::CHILD.into();
            return true;
        }
        let session_id = session.id;
        if !self.send(actions, Action::OpenTrust(session_id)) {
            return false;
        }
        self.status.clear();
        true
    }

    // The read requested on active → idle can finish while the next
    // approval is open. Only a complete repeat of the already processed
    // view has no effect in trust_view. In particular a digest match alone
    // says nothing about a new permission or a pending warning.
    #[cfg(any(test, feature = "native-secrets"))]
    pub(super) fn unchanged_run_trust(&self, update: &Update) -> bool {
        matches!(update, Update::Trust { view, read: Read::RunEnded }
            if self.trust.dialog.is_none()
                && self.session.as_ref().is_some_and(|s| !s.archived && s.id == view.session_id)
                && crate::network::trust::checked_for_send(view)
                && self.trust.warned.as_ref() == Some(&view.manifest_digest)
                && self.trust.view.as_ref() == Some(view.as_ref()))
    }

    /// The worker's project trust updates.
    pub(super) fn trust_update(&mut self, update: Update) {
        match update {
            Update::TrustQuestion { view, status } => self.ask_trust(*view, status),
            Update::TrustAnswered(session_id) => {
                if matches!(&self.trust.dialog, Some(Dialog::Question(question))
                    if question.view.session_id == session_id)
                {
                    self.trust.dialog = None;
                }
            }
            Update::TrustDialog { view, status } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == view.session_id)
                    && !matches!(self.trust.dialog, Some(Dialog::Question(_)))
                {
                    self.trust.dialog = Some(Dialog::Manage(Manage::new(*view)));
                    self.status = status.unwrap_or_default();
                }
            }
            Update::TrustSaved {
                session_id,
                trusted,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.status = format!(
                        "Saved trust decision: {}.",
                        if trusted { "trusted" } else { "untrusted" }
                    );
                }
            }
            Update::Trust { view, read } => self.trust_view(*view, read),
            _ => {}
        }
    }

    /// Opens the question, or draws it again for the folder and resources
    /// read now, keeping the selected row.
    fn ask_trust(&mut self, view: ProjectTrustView, status: Option<String>) {
        let selected = match &self.trust.dialog {
            Some(Dialog::Question(question)) if question.view.session_id == view.session_id => {
                question.selector.selected_index()
            }
            _ => 0,
        };
        // As for the other questions: the picker closes, a chat shown keeps
        // its draft, and the menu and other dialogs make way.
        // An accepted submission still needs its saved binding before
        // the editor releases its draft or a deferred stop.
        if !self.fresh.submitting || !self.fresh.saving(view.session_id) {
            self.pending = false;
            self.switching = false;
        }
        self.input.menu.close();
        self.focus = None;
        self.search = None;
        if self.screen == Screen::Picker {
            if let Some(session) = &self.session {
                self.restore_chat_draft(session.id);
            }
            self.screen = Screen::Chat;
        }
        self.status = status.map(|status| safe_text(&status)).unwrap_or_default();
        self.trust.dialog = Some(Dialog::Question(Question::new(view, selected)));
    }

    /// The chat's trust as read now. After it is shown, a warning line says
    /// why its folder's valid resources do not start. After a run ended, a
    /// line says when resources changed during it, once for each set of
    /// resources. After a new fallback was saved, the line follows when
    /// resources that had started stop, as an attach shows it.
    fn trust_view(&mut self, view: ProjectTrustView, read: Read) {
        if self
            .session
            .as_ref()
            .is_none_or(|session| session.id != view.session_id)
        {
            return;
        }
        let digest = view.manifest_digest.clone();
        let line = match read {
            Read::Attached => warning(&view),
            Read::RunEnded if self.trust.warned.as_ref() != Some(&digest) => {
                warning(&view).filter(|line| *line == CHANGED)
            }
            Read::Fallback => {
                let started = self
                    .trust
                    .started
                    .take_if(|(session_id, _)| *session_id == view.session_id)
                    .map(|(_, started)| started)
                    .unwrap_or_default();
                let stopped = view
                    .resources
                    .iter()
                    .any(|resource| pending(resource) && started.contains(&resource.id));
                warning(&view).filter(|_| stopped)
            }
            Read::RunEnded | Read::Reloaded | Read::Saved => None,
        };
        if read != Read::Saved {
            self.trust.warned = Some(digest);
        }
        if let Some(line) = line {
            self.transcript.add_trust_warning(line.into());
            self.scroll.scroll_to_end();
        }
        self.trust.view = Some(view);
    }

    /// Follows the chat shown and its run after each update, then asks for
    /// the reads the chat is owed. Another chat shown starts with nothing
    /// read and no `/trust` of the chat before, and a run of the chat shown
    /// that ended may have changed the folder, which is read again.
    pub(super) fn trust_after_update(&mut self, actions: &mpsc::Sender<Action>) {
        let active = self
            .run
            .as_ref()
            .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting));
        let now = self.session.as_ref().map(|session| (session.id, active));
        match (self.trust.seen, now) {
            (Some((before, was_active)), Some((id, _))) if before == id => {
                if was_active && !active {
                    self.trust.due = Some((id, Read::RunEnded));
                }
            }
            (_, now) => {
                self.trust.view = None;
                self.trust.warned = None;
                self.trust.started = None;
                let shown = now.map(|(id, _)| id);
                if matches!(&self.trust.dialog, Some(Dialog::Manage(manage))
                    if Some(manage.view.session_id) != shown)
                {
                    self.trust.dialog = None;
                }
            }
        }
        self.trust.seen = now;
        self.send_trust_reads(actions);
    }

    /// After a reload the folder may hold resources waiting for review.
    pub(super) fn trust_reloaded(&mut self, session_id: SessionId) {
        self.trust.due = Some((session_id, Read::Reloaded));
    }

    /// After the Default project trust row of `/settings` saved a new
    /// fallback, which the daemon reads at its next trust check: the
    /// attached chat's trust is read again, quietly, and with it the
    /// listing and the slash menu, since the fallback can start or stop the
    /// folder's MCP servers and extensions. The resources the chat started
    /// until now are noted, so that the read warns when the new fallback
    /// stopped any of them.
    pub(super) fn trust_policy_saved(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        let started = self
            .trust
            .view
            .iter()
            .filter(|view| view.session_id == session_id)
            .flat_map(|view| &view.resources)
            .filter(|resource| resource.admitted)
            .map(|resource| resource.id.clone())
            .collect();
        self.trust.started = Some((session_id, started));
        self.trust.fallback_due = Some(session_id);
        self.send_trust_reads(actions);
    }

    /// Asks the worker for the reads the attached chat is owed, the
    /// fallback's first. A full queue keeps them for the next update, and
    /// a read owed to a chat no longer shown is dropped.
    pub(super) fn send_trust_reads(&mut self, actions: &mpsc::Sender<Action>) {
        let shown = self.session.as_ref().map(|session| session.id);
        // Whether a read is still owed once it was sent or dropped.
        let owed = |(session_id, read): (SessionId, Read)| {
            Some(session_id) == shown
                && actions
                    .try_send(Action::ReadTrust { session_id, read })
                    .is_err()
        };
        self.trust.fallback_due = self
            .trust
            .fallback_due
            .filter(|&session_id| owed((session_id, Read::Fallback)));
        if self.trust.fallback_due.is_none() {
            self.trust.due = self.trust.due.filter(|&due| owed(due));
        }
    }

    /// The listing's project trust: its lines, and the counts its
    /// collapsed row shows.
    pub(super) fn trust_listing(&self) -> TrustListing {
        let Some(view) = &self.trust.view else {
            return TrustListing::default();
        };
        let ignored = ["MCP server", "extension", "hook"]
            .into_iter()
            .map(|noun| {
                let count = view
                    .resources
                    .iter()
                    .filter(|resource| pending(resource) && kind(resource.kind) == noun)
                    .count();
                (noun, count)
            })
            .filter(|(_, count)| *count > 0)
            .collect();
        let invalid = view
            .resources
            .iter()
            .filter(|resource| {
                !resource.admitted && matches!(resource.state, ResourceTrustState::Invalid { .. })
            })
            .count();
        TrustListing {
            lines: self.trust_lines(),
            ignored,
            problems: invalid + view.diagnostics.len() + usize::from(view.store_problem.is_some()),
            omitted: usize::try_from(view.omitted_resources).unwrap_or(usize::MAX),
        }
    }

    /// The listing's lines for the chat's project resources that do not
    /// start, then how many resources the trust view left out, the folder's
    /// own problems, and why saved decisions cannot be read. The count of
    /// those left out shows only beside another line, as on the collapsed
    /// row, since the terminal cannot tell whether they start.
    pub(super) fn trust_lines(&self) -> Vec<String> {
        let Some(view) = &self.trust.view else {
            return Vec::new();
        };
        let mut lines: Vec<String> = view
            .resources
            .iter()
            .filter(|resource| !resource.admitted)
            .map(|resource| match &resource.state {
                ResourceTrustState::Invalid { reason } => {
                    format!("{} {}: {reason}", resource.source, resource.name)
                }
                _ => format!(
                    "{} {}: ignored until trusted (/trust)",
                    resource.source, resource.name
                ),
            })
            .collect();
        let problems = view.diagnostics.iter().chain(&view.store_problem);
        if view.omitted_resources > 0 && (!lines.is_empty() || problems.clone().next().is_some()) {
            let more = view.omitted_resources;
            let noun = if more == 1 { "resource" } else { "resources" };
            lines.push(format!(
                "{more} more project {noun} not listed; quip trust status lists them all"
            ));
        }
        lines.extend(problems.cloned());
        lines
    }
}
