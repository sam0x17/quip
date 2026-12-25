//! `/login` (EP §6.5). "Select provider to configure:" lists Claude and
//! Codex with their auth tags and status suffixes, and Enter opens the
//! provider's panel for a provider configured outside Quip, with what Quip
//! resolved for the chat and Recheck, which asks the daemon to resolve the
//! provider again and run the explicit cross-checks. Quip never signs in or
//! stores a credential, so the panel shows labels only.
//! The upstream MIT notice is in this crate's `src` directory.

use super::{App, Screen, input::dialog_key};
use crate::keymap::{Action::*, Keymap, order};
use crate::{
    editor::Editor,
    network::Action,
    palette::role,
    transcript::{safe_text, span_rows, text_rows},
};
use crossterm::event::KeyEvent;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{
    ChatModelState, CheckLevel, ExternalProviderId, PlanUsage, ProviderAuth, ProviderCheckReport,
    ProviderState, ProviderStatus, ProviderTransport, SessionId, fuzzy::fuzzy_filter,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::collections::HashMap;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

/// The selector shows eight rows at a time.
const MAX_VISIBLE: usize = 8;
const TITLE: &str = "Select provider to configure:";

/// A dialog's rows and where its cursor is.
type Rows = (Vec<Line<'static>>, Option<(u16, u16)>);

/// `/login`'s dialog, the chat's checks and what waits for the daemon.
#[derive(Default)]
pub(super) struct Login {
    pub(super) dialog: Option<Dialog>,
    /// `/login` waits for the chat's providers; the argument it was given.
    requested: Option<String>,
    /// The last Recheck of each provider in this chat, or the one running.
    checks: HashMap<ExternalProviderId, Check>,
    /// A finished check may change what the chat resolves: reread it.
    refresh: Option<SessionId>,
}

pub(super) struct Dialog {
    /// The `/login` argument. The selector reopens with it when a
    /// provider's dialog opened from the selector closes.
    initial: String,
    view: View,
}

enum View {
    Selector {
        search: Box<Editor>,
        selected: usize,
    },
    Panel {
        provider: ExternalProviderId,
        /// Opened from the selector, so Escape goes back to it; a panel
        /// `/login <provider>` opened closes instead.
        back: bool,
    },
}

#[derive(Default)]
struct Check {
    running: bool,
    report: Option<ProviderCheckReport>,
    error: Option<String>,
}

impl Dialog {
    pub(super) fn input_editor(&self) -> Option<&Editor> {
        match &self.view {
            View::Selector { search, .. } => Some(search),
            View::Panel { .. } => None,
        }
    }

    fn selector(initial: &str) -> Self {
        let mut search = Box::new(Editor::new());
        let _ = search.set_text(initial);
        Self {
            initial: initial.to_owned(),
            view: View::Selector {
                search,
                selected: 0,
            },
        }
    }
}

/// The providers in the selector's order: by name.
fn providers(state: &ChatModelState) -> Vec<&ProviderStatus> {
    let mut providers: Vec<_> = state.providers.iter().collect();
    providers.sort_by_key(|status| status.provider_id.label());
    providers
}

/// The auth type a row is tagged with. A provider with nothing to describe
/// takes the kind Quip can use, an API key or token.
fn auth(status: &ProviderStatus) -> ProviderAuth {
    status.auth().unwrap_or(ProviderAuth::ApiKey)
}

/// The auth type's search key, which the search matches.
fn auth_key(auth: ProviderAuth) -> &'static str {
    match auth {
        ProviderAuth::ApiKey => "api_key",
        ProviderAuth::Account | ProviderAuth::Subscription => "oauth",
    }
}

/// Rows show their auth type only when the list holds more than one.
fn show_tags(providers: &[&ProviderStatus]) -> bool {
    providers
        .iter()
        .any(|status| auth(status) != auth(providers[0]))
}

/// The rows a query leaves, in the fuzzy filter's order.
fn filtered<'a>(providers: &[&'a ProviderStatus], query: &str) -> Vec<&'a ProviderStatus> {
    if query.is_empty() {
        return providers.to_vec();
    }
    fuzzy_filter(providers.to_vec(), query, |status| {
        format!(
            "{} {} {} ",
            status.provider_id.label(),
            status.provider_id.key(),
            auth_key(auth(status))
        )
    })
}

/// The status suffix: ` ✓ env: VAR` for credentials from shell variables,
/// ` ✓ configured` for any other usable configuration, ` • not configured`,
/// ` • off in settings`, and a short problem for one Quip can't use.
fn suffix(status: &ProviderStatus) -> Vec<Span<'static>> {
    let muted = role("muted");
    // A CLI query still running is a short state, not a problem.
    if status.is_checking() {
        return vec![Span::styled(checking_label(&status.code), muted)];
    }
    match status.state {
        ProviderState::Ready => {
            let mut variables: Vec<&str> = Vec::new();
            let shell = !status.credentials.is_empty()
                && status
                    .credentials
                    .iter()
                    .all(|slot| slot.layer == "environment" && environment_variable(&slot.source));
            if shell {
                for slot in &status.credentials {
                    if !variables.contains(&slot.source.as_str()) {
                        variables.push(&slot.source);
                    }
                }
            }
            let text = if variables.is_empty() {
                " ✓ configured".to_owned()
            } else {
                format!(" ✓ env: {}", variables.join(", "))
            };
            vec![Span::styled(safe_text(&text), role("success"))]
        }
        ProviderState::Disabled if status.off_in_settings() => {
            vec![Span::styled(" • off in settings", muted)]
        }
        ProviderState::Disabled => vec![Span::styled(" • not configured", muted)],
        ProviderState::Unavailable => {
            let reason = problem(&status.code).unwrap_or_else(|| {
                if status.guidance.is_empty() {
                    status.code.as_str()
                } else {
                    first_sentence(&status.guidance)
                }
            });
            vec![
                Span::styled(" • ", muted),
                Span::styled(safe_text(reason), role("error")),
            ]
        }
        ProviderState::Unknown => vec![
            Span::styled(" • ", muted),
            Span::styled("status unknown to this Quip", role("warning")),
        ],
    }
}

/// The suffix of a provider whose status waits on a CLI query.
pub(super) fn checking_label(code: &str) -> &'static str {
    if code.ends_with(".checking_login") {
        " • checking login…"
    } else {
        " • checking the CLI…"
    }
}

/// Whether a source names variables: `^[A-Z][A-Z0-9_]*$`.
fn environment_variable(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_uppercase())
        && characters.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// What is wrong, in the short form of a row error ("stored key did not
/// resolve"), for each reason code of an unusable provider (EP §4.5,
/// §6.5); the panel gives the full guidance. `None` for a code this
/// version doesn't know.
fn problem(code: &str) -> Option<&'static str> {
    Some(match code {
        "claude.subscription" => "Claude subscription needs the Claude-session transport",
        "claude.setup_token" => "subscription token needs the Claude-session transport",
        "claude.oauth_shaped_token" => "subscription token Quip won't send",
        "claude.keychain_key" => "API key is in Claude Code's credential store",
        "claude.cloud_provider" | "codex.cloud_provider" => "cloud provider not supported yet",
        "claude.no_usable_credential" => "no credential Quip can use",
        "claude.none" => "Claude Code has no credentials",
        "claude.helper_relative" => "apiKeyHelper is a relative path",
        "claude.ant_missing" => "ant CLI not found",
        "claude.federation_incomplete" => "workload identity federation is incomplete",
        "claude.profile_unreadable" => "Anthropic profile can't be used",
        "claude.profile_unconfirmed" => "can't tell which login Claude Code uses",
        "claude.command_no_home" | "claude.no_home" | "home.unset" => "HOME isn't set",
        "claude.base_url_invalid" => "ANTHROPIC_BASE_URL isn't an http(s) URL",
        "claude.no_models" => "availableModels allows no model",
        "claude.client" | "codex.client" => "client could not be prepared",
        "codex.chatgpt" => "ChatGPT login can't be used by Quip",
        "codex.chatgpt_backend" => "provider points at the ChatGPT backend",
        "codex.chatgpt_token" => "ChatGPT login token Quip won't send",
        "codex.needs_codex_login" => "Codex login can't be used by Quip",
        "codex.api_key_login" => "API key is in Codex's credential store",
        "codex.token_login" => "access-token login can't be used by Quip",
        "codex.not_logged_in" => "Codex isn't signed in",
        "codex.missing_env_key" => "provider's key variable isn't set",
        "codex.wire_api" => "provider's wire_api isn't supported",
        "codex.home_missing" => "CODEX_HOME doesn't exist",
        "codex.config_error" => "Codex configuration can't be used",
        "codex.legacy_profile" => "legacy profile setting",
        "codex.provider_not_found" => "provider isn't defined",
        "codex.provider_invalid" => "provider configuration is invalid",
        "codex.base_url_invalid" => "provider's base URL isn't an http(s) URL",
        "codex.no_models" => "no model Quip can drive",
        "codex.pipe_version" => "Codex version the pipe won't use",
        "codex.pipe_calibration_failed" => "Codex version failed Quip's calibration",
        "codex.pipe_calibration_unfinished" => "Codex version not calibrated yet",
        _ => return None,
    })
}

/// The guidance's first sentence, without its period, for a code
/// [`problem`] doesn't know: guidance states what is wrong first.
fn first_sentence(guidance: &str) -> &str {
    let end = guidance.find(". ").unwrap_or(guidance.len());
    guidance[..end].trim_end_matches('.')
}

/// One row with one column of padding, cut with "..." when it doesn't
/// fit.
fn truncated(spans: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let available = usize::from(width).saturating_sub(2).max(1);
    let total: usize = spans.iter().map(|span| span.content.width()).sum();
    let mut out = vec![Span::raw(" ")];
    if total <= available {
        out.extend(spans);
        return Line::from(out);
    }
    let mut remaining = available.saturating_sub(3);
    let mut last = Style::default();
    for span in spans {
        if remaining == 0 {
            break;
        }
        last = span.style;
        let text = super::render::truncate(&span.content, remaining, "");
        remaining -= text.width();
        out.push(Span::styled(text, span.style));
    }
    out.push(Span::styled("...", last));
    Line::from(out)
}

/// A key hint: the keys dim, the description muted.
fn key_hint(keys: &str, description: &'static str) -> [Span<'static>; 2] {
    [
        Span::styled(keys.to_owned(), role("dim")),
        Span::styled(format!(" {description}"), role("muted")),
    ]
}

/// What a chat started here shows, as `quip provider list` says it.
fn status_phrase(status: &ProviderStatus) -> String {
    let key = status.provider_id.key();
    let code = if status.code.is_empty() {
        key
    } else {
        status.code.as_str()
    };
    if status.is_checking() {
        return format!("checking ({code})");
    }
    match status.state {
        ProviderState::Ready => {
            if let Some(transport) = &status.transport {
                let usage = transport
                    .plan_usage
                    .as_ref()
                    .and_then(PlanUsage::label)
                    .map(|label| format!(", {label}"))
                    .unwrap_or_default();
                return format!("ready: {} via {}{usage}", transport.login, status.endpoint);
            }
            let credential = if status.credentials.is_empty() {
                "no credential".to_owned()
            } else {
                status.credential_label()
            };
            format!("ready: {credential} via {}", status.endpoint)
        }
        ProviderState::Disabled if status.off_in_settings() => {
            format!("off in settings ([providers.{key}] enabled)")
        }
        ProviderState::Disabled => format!("not configured ({code})"),
        ProviderState::Unavailable => format!("unavailable ({code})"),
        ProviderState::Unknown => "status unknown to this version of Quip".into(),
    }
}

/// A login through a transport, with the plan usage it draws on once the
/// provider reported it: `ChatGPT login (plus), plan 12%/40%` (CP §11.3).
/// The footer keeps its fixed fields, so `/login` and `/model` carry it.
pub(super) fn transport_login(transport: &ProviderTransport) -> String {
    match transport.plan_usage.as_ref().and_then(PlanUsage::label) {
        Some(usage) => format!("{}, {usage}", transport.login),
        None => transport.login.clone(),
    }
}

/// What Enter runs for a provider that is off, which Quip doesn't check
/// until asked: off hides a provider everywhere (EP §4.1.5).
fn off_notice(provider: ExternalProviderId) -> &'static str {
    match provider {
        ExternalProviderId::Claude => {
            "Claude is off, so Quip has checked nothing. Enter checks it anyway: it runs \
             `claude auth status` and any apiKeyHelper or ant command, and sends one free \
             request to the endpoint."
        }
        ExternalProviderId::Codex => {
            "Codex is off, so Quip has checked nothing. Enter checks it anyway: it runs \
             `codex login status` and any auth command, and sends one free request to the \
             endpoint."
        }
    }
}

/// Where the provider's configuration lives.
fn outside(provider: ExternalProviderId) -> &'static str {
    match provider {
        ExternalProviderId::Claude => {
            "Authentication is configured outside Quip, in Claude Code's settings and environment."
        }
        ExternalProviderId::Codex => {
            "Authentication is configured outside Quip, in Codex's config.toml and environment."
        }
    }
}

/// `quip provider show`'s `name  value` row.
fn field(name: &str, value: &str, width: u16) -> Vec<Line<'static>> {
    text_rows(&format!("{name:<10}  {value}"), width, role("text"))
}

fn check_level(level: CheckLevel) -> (&'static str, Style) {
    match level {
        CheckLevel::Ok => ("[ok]", role("success")),
        CheckLevel::Notice => ("[notice]", role("warning")),
        CheckLevel::Failed => ("[failed]", role("error")),
        CheckLevel::Unknown => ("[unknown]", role("muted")),
    }
}

impl Login {
    /// The rows of the open dialog and where its cursor is.
    fn rows(&self, state: &ChatModelState, width: u16, keys: &Keymap) -> Option<Rows> {
        let dialog = self.dialog.as_ref()?;
        Some(match &dialog.view {
            View::Selector { search, selected } => {
                let (rows, cursor) = selector_rows(state, search, *selected, width);
                (rows, Some(cursor))
            }
            View::Panel { provider, .. } => (
                panel_rows(state, *provider, self.checks.get(provider), width, keys),
                None,
            ),
        })
    }
}

/// The selector: a rule, the title, the search input, up to eight rows
/// with the scroll position, and a rule.
fn selector_rows(
    state: &ChatModelState,
    search: &Editor,
    selected: usize,
    width: u16,
) -> (Vec<Line<'static>>, (u16, u16)) {
    let border = role("border");
    let accent = role("accent");
    let muted = role("muted");
    let rule = Line::styled("─".repeat(usize::from(width)), border);
    let view = search.display(width.saturating_sub(3).max(1), 1);
    let mut rows = vec![
        rule.clone(),
        Line::raw(""),
        truncated(
            vec![Span::styled(TITLE, accent.add_modifier(Modifier::BOLD))],
            width,
        ),
        Line::raw(""),
        Line::raw(format!(
            "> {}",
            view.lines.first().map(String::as_str).unwrap_or_default()
        )),
        Line::raw(""),
    ];
    let cursor = (view.cursor.0.saturating_add(2), 4);
    let all = providers(state);
    let tags = show_tags(&all);
    let items = filtered(&all, search.text());
    let start = selected
        .saturating_sub(MAX_VISIBLE / 2)
        .min(items.len().saturating_sub(MAX_VISIBLE));
    let end = (start + MAX_VISIBLE).min(items.len());
    for (index, status) in items.iter().enumerate().take(end).skip(start) {
        let name = status.provider_id.label();
        let mut spans = if index == selected {
            vec![Span::styled("→ ", accent), Span::styled(name, accent)]
        } else {
            vec![Span::raw("  "), Span::styled(name, role("text"))]
        };
        if tags {
            spans.push(Span::styled(format!(" [{}]", auth(status).label()), muted));
        }
        spans.extend(suffix(status));
        rows.push(truncated(spans, width));
    }
    if start > 0 || end < items.len() {
        rows.push(truncated(
            vec![Span::styled(
                format!("  ({}/{})", selected + 1, items.len()),
                muted,
            )],
            width,
        ));
    }
    if items.is_empty() {
        let message = if all.is_empty() {
            "No providers available"
        } else {
            "No matching providers"
        };
        rows.push(truncated(
            vec![Span::styled(format!("  {message}"), muted)],
            width,
        ));
    }
    rows.extend([Line::raw(""), rule]);
    (rows, cursor)
}

/// The panel for a provider configured outside Quip, with the provider's
/// status, the last Recheck's provenance and lines, and its guidance.
fn panel_rows(
    state: &ChatModelState,
    provider: ExternalProviderId,
    check: Option<&Check>,
    width: u16,
    keys: &Keymap,
) -> Vec<Line<'static>> {
    let rule = Line::styled("─".repeat(usize::from(width)), role("border"));
    let mut rows = vec![rule.clone()];
    rows.extend(text_rows(
        &format!("{} setup", provider.label()),
        width,
        role("accent").add_modifier(Modifier::BOLD),
    ));
    rows.push(Line::raw(""));
    rows.extend(text_rows(outside(provider), width, role("text")));
    rows.push(Line::raw(""));
    let status = state
        .providers
        .iter()
        .find(|status| status.provider_id == provider);
    match status {
        Some(status) => rows.extend(field("status", &status_phrase(status), width)),
        None => rows.extend(field("status", "not reported by this daemon", width)),
    }
    let report = check.and_then(|check| check.report.as_ref());
    if let Some(report) = report {
        for line in &report.provenance {
            rows.extend(field(&line.name, &line.value, width));
        }
        rows.push(Line::raw(""));
        for line in &report.checks {
            let (label, style) = check_level(line.level);
            rows.extend(span_rows(
                &[
                    Span::styled(label, style),
                    Span::styled(format!(" {}  {}", line.name, line.detail), role("text")),
                ],
                width,
            ));
        }
    }
    if let Some(check) = check {
        if check.running {
            if report.is_none() {
                rows.push(Line::raw(""));
            }
            rows.extend(text_rows("Checking...", width, role("dim")));
        } else if let Some(error) = &check.error {
            rows.push(Line::raw(""));
            rows.extend(text_rows(
                &format!("Recheck failed: {error}"),
                width,
                role("error"),
            ));
        }
    }
    if let Some(status) = status
        && status.state != ProviderState::Ready
        && !status.guidance.is_empty()
    {
        rows.push(Line::raw(""));
        rows.extend(text_rows(&status.guidance, width, role("warning")));
    }
    let off = status.is_some_and(ProviderStatus::off_in_settings);
    if off && check.is_none() {
        rows.push(Line::raw(""));
        rows.extend(text_rows(off_notice(provider), width, role("muted")));
    }
    rows.push(Line::raw(""));
    let mut hint = vec![Span::raw("(")];
    hint.extend(key_hint(
        keys.text(TuiSelectConfirm),
        if off { "to check anyway" } else { "to recheck" },
    ));
    hint.push(Span::raw(", "));
    hint.extend(key_hint(keys.text(TuiSelectCancel), "to close"));
    hint.push(Span::raw(")"));
    rows.extend(span_rows(&hint, width));
    rows.push(rule);
    rows
}

impl App {
    /// `/login [provider]`: the selector, or a provider's panel when the
    /// argument names exactly one, by key or name.
    pub(super) fn open_login(&mut self, argument: &str, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat to configure its providers.".into();
            return;
        };
        if self.models.state().is_none() {
            if self.login.requested.is_none()
                && self.send(actions, Action::ReadChatModels(session_id))
            {
                self.login.requested = Some(argument.to_owned());
                self.status = "Loading chat providers...".into();
            }
            return;
        }
        self.show_login(argument, actions);
    }

    fn show_login(&mut self, argument: &str, actions: &mpsc::Sender<Action>) {
        // Like the model panel, a selector the daemon answered late must not
        // open under a dialog the user opened meanwhile.
        if self.delete_dialog.is_some()
            || self.import_prompt.is_some()
            || self.rename_dialog.is_some()
            || self.models.shown()
            || self.settings.is_some()
            || self.screen != Screen::Chat
        {
            return;
        }
        let Some(state) = self.models.state() else {
            return;
        };
        self.input.menu.close();
        self.status.clear();
        let wanted = argument.trim().to_lowercase();
        let named: Vec<_> = state
            .providers
            .iter()
            .filter(|status| {
                !wanted.is_empty()
                    && (status.provider_id.key() == wanted
                        || status.provider_id.label().to_lowercase() == wanted)
            })
            .map(|status| status.provider_id)
            .collect();
        let mut dialog = Dialog::selector(argument);
        if let [provider] = named[..] {
            // A panel opened by name has no selector to go back to.
            dialog.view = View::Panel {
                provider,
                back: false,
            };
            self.login.dialog = Some(dialog);
            self.first_check(provider, actions);
        } else {
            self.login.dialog = Some(dialog);
        }
    }

    /// The panel runs the checks the first time it opens in a chat; later
    /// it shows the last result until Recheck. A provider that is off in
    /// settings is checked only when the user presses Enter: the check runs
    /// its credential command and sends a request.
    fn first_check(&mut self, provider: ExternalProviderId, actions: &mpsc::Sender<Action>) {
        let off = self.models.state().is_some_and(|state| {
            state
                .providers
                .iter()
                .any(|status| status.provider_id == provider && status.off_in_settings())
        });
        if !off && !self.login.checks.contains_key(&provider) {
            self.recheck(provider, actions);
        }
    }

    fn recheck(&mut self, provider: ExternalProviderId, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        if self
            .login
            .checks
            .get(&provider)
            .is_some_and(|check| check.running)
        {
            return;
        }
        if self.send(
            actions,
            Action::CheckProvider {
                session_id,
                provider,
            },
        ) {
            let check = self.login.checks.entry(provider).or_default();
            check.running = true;
            check.error = None;
        }
    }

    pub(super) fn login_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        enum Next {
            Stay,
            Close,
            Back,
            Recheck(ExternalProviderId),
            Open(ExternalProviderId),
        }
        let action = self.keymap.first_match(order::SELECT, &key);
        let cancel = action == Some(TuiSelectCancel);
        let Some(dialog) = self.login.dialog.as_mut() else {
            return;
        };
        let next = match &mut dialog.view {
            View::Panel { back: true, .. } if cancel => Next::Back,
            View::Panel { .. } if cancel => Next::Close,
            View::Panel { provider, .. } if action == Some(TuiSelectConfirm) => {
                Next::Recheck(*provider)
            }
            View::Panel { .. } => Next::Stay,
            View::Selector { .. } if cancel => Next::Close,
            View::Selector { search, selected } => {
                let Some(state) = self.models.state() else {
                    return;
                };
                let all = providers(state);
                let count = filtered(&all, search.text()).len();
                match action {
                    Some(TuiSelectUp) => {
                        if count > 0 {
                            *selected = selected.saturating_sub(1);
                        }
                        Next::Stay
                    }
                    Some(TuiSelectDown) => {
                        if count > 0 {
                            *selected = (*selected + 1).min(count - 1);
                        }
                        Next::Stay
                    }
                    Some(TuiSelectPageUp | TuiSelectPageDown) => {
                        if count > 0 {
                            *selected = if action == Some(TuiSelectPageUp) {
                                selected.saturating_sub(MAX_VISIBLE)
                            } else {
                                (*selected + MAX_VISIBLE).min(count - 1)
                            };
                        }
                        Next::Stay
                    }
                    Some(TuiSelectConfirm) => filtered(&all, search.text())
                        .get(*selected)
                        .map_or(Next::Stay, |status| Next::Open(status.provider_id)),
                    _ => {
                        let previous = search.text().to_owned();
                        dialog_key(search, key, &self.keymap, true);
                        if search.text() != previous {
                            Self::search_changed(search, selected, &all);
                        }
                        Next::Stay
                    }
                }
            }
        };
        match next {
            Next::Stay => {}
            Next::Close => self.login.dialog = None,
            Next::Back => {
                // The panel goes back to the selector it came from, which
                // starts again from the `/login` argument.
                if let Some(dialog) = &mut self.login.dialog {
                    let initial = dialog.initial.clone();
                    *dialog = Dialog::selector(&initial);
                }
            }
            Next::Recheck(provider) => self.recheck(provider, actions),
            Next::Open(provider) => {
                if let Some(dialog) = &mut self.login.dialog {
                    dialog.view = View::Panel {
                        provider,
                        back: true,
                    };
                }
                self.first_check(provider, actions);
            }
        }
    }

    /// The selection moves to the best match whenever the query changes.
    fn search_changed(search: &Editor, selected: &mut usize, all: &[&ProviderStatus]) {
        let count = filtered(all, search.text()).len();
        *selected = if search.text().is_empty() {
            (*selected).min(count.saturating_sub(1))
        } else {
            0
        };
    }

    pub(super) fn paste_login_search(&mut self, text: &str) {
        let Some(state) = self.models.state() else {
            return;
        };
        if let Some(Dialog {
            view: View::Selector { search, selected },
            ..
        }) = self.login.dialog.as_mut()
            && !text.contains(['\r', '\n'])
            && search.insert(text).is_ok()
        {
            Self::search_changed(search, selected, &providers(state));
        }
    }

    pub(super) fn login_rows(&self, width: u16) -> Option<Rows> {
        let state = self.models.state()?;
        self.login.rows(state, width, &self.keymap)
    }

    /// A Recheck finished for `session_id`.
    pub(super) fn provider_checked(
        &mut self,
        session_id: SessionId,
        provider: ExternalProviderId,
        result: Result<Box<ProviderCheckReport>, String>,
    ) {
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            return;
        }
        let check = self.login.checks.entry(provider).or_default();
        check.running = false;
        match result {
            Ok(report) => {
                check.report = Some(*report);
                check.error = None;
            }
            Err(error) => check.error = Some(safe_text(&error)),
        }
        self.login.refresh = Some(session_id);
    }

    /// The chat's providers arrived without a state: `/login` can't open.
    pub(super) fn login_unavailable(&mut self, error: &str) {
        if self.models.state().is_none() && self.login.requested.take().is_some() {
            self.status = safe_text(error);
        }
    }

    /// After each update: open a `/login` that waited for the chat's
    /// providers, and reread them after a Recheck.
    pub(super) fn apply_login(&mut self, actions: &mpsc::Sender<Action>) {
        if let Some(session_id) = self.login.refresh.take()
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.id == session_id)
        {
            self.send(actions, Action::ReadChatModels(session_id));
        }
        if self.models.state().is_some()
            && let Some(argument) = self.login.requested.take()
            && self.can_open_delayed_dialog()
        {
            self.show_login(&argument, actions);
        }
    }
}

#[cfg(test)]
mod tests;
