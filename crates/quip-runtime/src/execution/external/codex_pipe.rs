//! The Codex pipe's runtime side (CP §3, §13, milestone C3): which
//! transport a chat's Codex resolution takes, the pipe to each
//! `CODEX_HOME`'s daemon, the login read through it, its permits and its
//! one-time notice.
//!
//! The transport rule itself is `quip_external_config::codex::transport`.
//! Here the daemon's presence is probed from files only, at most once every
//! [`PRESENCE_TTL`] per home (CP §3.3), and a provider that needs the Codex
//! login is refined through the pipe with `account/read {refreshToken:
//! false}` (CP §3.1). Listing never connects: until the login is read, the
//! models are listed as a ChatGPT login lists them, and the chat's first
//! request for one of them reads it, at most [`LOGIN_WAIT`] long, before it
//! resolves again; that request's route carries the one-time notice. The
//! answer is the pipe's, kept per connection; while no connection is open
//! the last one read for the home stands, so an idle pipe isn't reopened
//! just to read it. A failed read stands for [`LOGIN_RETRY`].
//!
//! Every setting comes from Quip's user settings, the only layer that holds
//! `[providers]` (EP §4.2.3).

use super::notices::{NoticeKey, NoticeStore};
use super::*;
use crate::settings::{CodexPipeSettings, CodexProviderSettings};
use quip_external_config::codex::{
    credentials::CodexCredentials,
    login::LoginState,
    transport::{
        AccountAnswer, Daemon, LoginKind, PipeBlock, PipeKind, PipePolicy, TransportChoice, choose,
    },
};
use quip_external_config::guidance;
use quip_models::wire::codex_pipe::{
    AccountKind, AccountSummary, CodexPipe, DaemonPresence, PipeError, PipeOptions,
};
use std::path::Path;

/// Quip's state for the pipe: `$QUIP_STATE/codex-pipe`.
pub(crate) const PIPE_STATE_DIR: &str = "codex-pipe";

/// How long a presence probe stands (CP §3.3).
const PRESENCE_TTL: Duration = Duration::from_secs(10);

/// How long a failed login read stands before the next one.
const LOGIN_RETRY: Duration = Duration::from_secs(10);

/// The longest a chat's request waits for the login read.
pub(crate) const LOGIN_WAIT: Duration = Duration::from_secs(5);

/// The first-use notice's version (CP §3.4): a new one shows again.
pub(crate) const NOTICE_VERSION: u32 = 1;

/// The notice store's scope for the pipe's notice.
const NOTICE_SCOPE: &str = "codex-pipe";

/// The most homes whose pipes and probes are kept; past it they start
/// over.
const MAX_HOMES: usize = 16;

/// The status line's transport name.
pub(crate) const PIPE_LABEL: &str = "Codex pipe";

/// What a pipe is built with: its options from `[providers.codex.pipe]`.
/// The `PATH` calibration looks for `codex` on is each route's
/// (`CodexPipeSettings::codex_path`), not the pipe's, so chats whose
/// `PATH`s differ share their home's pipe, its session threads and its
/// thread cap.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PipeKey {
    session_threads: bool,
    max_live_threads: usize,
    idle_ttl: Duration,
}

impl PipeKey {
    fn new(settings: &CodexPipeSettings) -> Self {
        Self {
            session_threads: settings.session_threads,
            max_live_threads: settings.max_live_threads as usize,
            idle_ttl: settings.idle_ttl(),
        }
    }

    fn options(&self) -> PipeOptions {
        PipeOptions {
            session_threads: self.session_threads,
            max_live_threads: self.max_live_threads,
            idle_ttl: self.idle_ttl,
            ..PipeOptions::default()
        }
    }
}

/// The login as the pipe last read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Login {
    Read(Option<AccountSummary>),
    /// The read failed: the reason code and guidance, labels only.
    Failed {
        code: &'static str,
        text: String,
    },
    /// Not read yet: the chat's next request for a Codex model reads it.
    Pending,
}

/// The daemon's pipes, one per `CODEX_HOME`, and what Quip learnt through
/// them.
#[derive(Default)]
pub(crate) struct Pipes {
    /// `$QUIP_STATE/codex-pipe`; without it no pipe is built.
    state: Option<PathBuf>,
    client_version: String,
    notices: Option<NoticeStore>,
    pipes: Mutex<HashMap<PathBuf, (PipeKey, Arc<CodexPipe>)>>,
    presence: Mutex<HashMap<PathBuf, (Instant, DaemonPresence)>>,
    /// The last login read per home, which stands while its pipe has no
    /// open connection.
    logins: Mutex<HashMap<PathBuf, Option<AccountSummary>>>,
    failures: Mutex<HashMap<PathBuf, (Instant, &'static str, String)>>,
    /// First-use notices routes carry that no client has fetched yet, by
    /// text, with the home and kind each stands for. A notice counts as
    /// shown only once a client is handed a preview that holds it; until
    /// then every route for its home and kind carries it again.
    offered: Mutex<HashMap<String, Vec<(PathBuf, PipeKind)>>>,
    permits: Mutex<Permits>,
    #[cfg(test)]
    pub(crate) fake: Mutex<Fake>,
}

/// What tests make the daemon look like, without one.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Fake {
    pub(crate) presence: Option<DaemonPresence>,
    pub(crate) login: Option<Login>,
}

impl Pipes {
    pub(crate) fn new(state: &Path, client_version: &str) -> Self {
        Self {
            state: Some(state.join(PIPE_STATE_DIR)),
            client_version: client_version.to_owned(),
            notices: Some(NoticeStore::new(state)),
            ..Self::default()
        }
    }

    /// `$QUIP_STATE/codex-pipe`, when this daemon has a state directory.
    pub(crate) fn state(&self) -> Option<&Path> {
        self.state.as_deref()
    }

    /// Whether `home`'s daemon socket is there, by files alone (CP §3.3),
    /// probed at most once every [`PRESENCE_TTL`].
    pub(crate) fn presence(&self, home: &Path) -> DaemonPresence {
        #[cfg(test)]
        if let Some(presence) = lock(&self.fake).presence.clone() {
            return presence;
        }
        let mut probes = lock(&self.presence);
        probes.retain(|_, (at, _)| at.elapsed() < PRESENCE_TTL);
        if let Some((_, presence)) = probes.get(home) {
            return presence.clone();
        }
        if probes.len() >= MAX_HOMES {
            probes.clear();
        }
        let presence = DaemonPresence::of(home);
        probes.insert(home.to_owned(), (Instant::now(), presence.clone()));
        presence
    }

    /// The pipe to `home`'s daemon under `settings`, built on first use and
    /// again when its options change; `None` without Quip state.
    pub(crate) fn pipe(&self, home: &Path, settings: &CodexPipeSettings) -> Option<Arc<CodexPipe>> {
        let state = self.state.as_ref()?;
        let key = PipeKey::new(settings);
        let mut pipes = lock(&self.pipes);
        if let Some((built, pipe)) = pipes.get(home)
            && *built == key
        {
            return Some(Arc::clone(pipe));
        }
        if pipes.len() >= MAX_HOMES && !pipes.contains_key(home) {
            pipes.clear();
        }
        let pipe =
            Arc::new(CodexPipe::new(home, state, &self.client_version).with_options(key.options()));
        pipes.insert(home.to_owned(), (key, Arc::clone(&pipe)));
        Some(pipe)
    }

    /// The login read through `pipe`, a read that failed lately, or
    /// nothing yet.
    pub(crate) fn login(&self, pipe: &CodexPipe) -> Login {
        #[cfg(test)]
        if let Some(login) = lock(&self.fake).login.clone() {
            return login;
        }
        let home = pipe.codex_home();
        if let Some(answer) = pipe.cached_account() {
            lock(&self.logins).insert(home.to_owned(), answer.clone());
            return Login::Read(answer);
        }
        if pipe.connected_info().is_some() {
            // Open, but the login changed or a step was unauthorized.
            lock(&self.logins).remove(home);
        } else if let Some(answer) = lock(&self.logins).get(home) {
            return Login::Read(answer.clone());
        }
        let mut failures = lock(&self.failures);
        failures.retain(|_, (at, _, _)| at.elapsed() < LOGIN_RETRY);
        match failures.get(home) {
            Some((_, code, text)) => Login::Failed {
                code,
                text: text.clone(),
            },
            None => Login::Pending,
        }
    }

    /// Reads the login through `pipe`, waiting at most [`LOGIN_WAIT`]. A
    /// failure stands for [`LOGIN_RETRY`].
    pub(crate) async fn read_login(&self, pipe: &CodexPipe, home_label: &str) {
        let home = pipe.codex_home().to_owned();
        let failure = match tokio::time::timeout(LOGIN_WAIT, pipe.account()).await {
            Ok(Ok(answer)) => {
                lock(&self.failures).remove(&home);
                let mut logins = lock(&self.logins);
                if logins.len() >= MAX_HOMES && !logins.contains_key(&home) {
                    logins.clear();
                }
                logins.insert(home, answer);
                return;
            }
            Ok(Err(error)) => login_failure(&error, home_label),
            Err(_) => (
                guidance::CODEX_NEEDS_CODEX_LOGIN.code,
                format!(
                    "Quip couldn't read the login through the Codex daemon for {home_label} \
                     within {} s.",
                    LOGIN_WAIT.as_secs()
                ),
            ),
        };
        lock(&self.failures).insert(home, (Instant::now(), failure.0, failure.1));
    }

    /// The pipe's sampling permit (CP §13): `max_concurrent`, or 2 for a
    /// ChatGPT login and 4 otherwise when it is 0. It is separate from the
    /// direct path's and from local admission.
    pub(crate) fn permit(&self, settings: &CodexPipeSettings, kind: PipeKind) -> Arc<Semaphore> {
        let size = match settings.max_concurrent {
            0 => kind.default_permits(),
            size => size,
        };
        permit(&self.permits, size)
    }

    /// Whether a route for `home` and `kind` carries the first-use notice:
    /// no client has had it yet. Without Quip state it always does, which
    /// only a test daemon sees.
    pub(crate) fn notice_due(&self, home: &Path, kind: PipeKind) -> bool {
        self.notices
            .as_ref()
            .is_none_or(|store| !store.shown(&notice_key(home, kind)))
    }

    /// Notes that a route carries `text`, the first-use notice for `home`
    /// and `kind`, so that a client fetching it records it as shown.
    pub(crate) fn offer(&self, text: &str, home: &Path, kind: PipeKind) {
        if self.notices.is_none() {
            return;
        }
        let mut offered = lock(&self.offered);
        if offered.len() >= MAX_HOMES && !offered.contains_key(text) {
            offered.clear();
        }
        let keys = offered.entry(text.to_owned()).or_default();
        if !keys.iter().any(|(at, of)| at == home && *of == kind) {
            keys.push((home.to_owned(), kind));
        }
    }

    /// Records as shown each first-use notice in `notices`, which a client
    /// was just handed (CP §3.4).
    pub(crate) fn delivered(&self, notices: &[String]) {
        let Some(store) = &self.notices else {
            return;
        };
        let keys: Vec<(PathBuf, PipeKind)> = {
            let mut offered = lock(&self.offered);
            if offered.is_empty() {
                return;
            }
            notices
                .iter()
                .filter_map(|notice| offered.remove(notice))
                .flatten()
                .collect()
        };
        for (home, kind) in keys {
            store.record(&notice_key(&home, kind));
        }
    }
}

/// The notice store's key for the first-use notice of `home` and `kind`.
fn notice_key(home: &Path, kind: PipeKind) -> NoticeKey<'_> {
    NoticeKey {
        scope: NOTICE_SCOPE,
        home,
        kind: kind.key(),
        version: NOTICE_VERSION,
    }
}

/// What a failed login read means for the chat, as a code and labels.
fn login_failure(error: &PipeError, home_label: &str) -> (&'static str, String) {
    match error {
        PipeError::DaemonNotRunning => (
            guidance::CODEX_PIPE_DAEMON_NOT_RUNNING.code,
            guidance::CODEX_PIPE_DAEMON_NOT_RUNNING.render(&[("CODEX_HOME", home_label)]),
        ),
        PipeError::SocketUntrusted(reason) => (
            guidance::CODEX_PIPE_SOCKET_UNTRUSTED.code,
            guidance::CODEX_PIPE_SOCKET_UNTRUSTED
                .render(&[("CODEX_HOME", home_label), ("reason", &reason.to_string())]),
        ),
        error => (
            error
                .code()
                .unwrap_or(guidance::CODEX_NEEDS_CODEX_LOGIN.code),
            format!(
                "Quip couldn't read the login through the Codex daemon for {home_label}: {error}."
            ),
        ),
    }
}

/// Whether a code from a failed login read only means nothing is
/// configured, which `enabled = "auto"` hides.
pub(crate) fn hidden_failure(code: &str) -> bool {
    code == guidance::CODEX_PIPE_DAEMON_NOT_RUNNING.code
        || code == guidance::CODEX_NEEDS_CODEX_LOGIN.code
}

/// The account type as the transport rule sees it.
pub(crate) fn account_answer(summary: Option<&AccountSummary>) -> AccountAnswer {
    match summary.map(|summary| summary.kind) {
        None => AccountAnswer::None,
        Some(AccountKind::Chatgpt) => AccountAnswer::Chatgpt,
        Some(AccountKind::ApiKey) => AccountAnswer::ApiKey,
        Some(AccountKind::AmazonBedrock | AccountKind::Gcp) => AccountAnswer::CloudProvider,
        Some(AccountKind::Unknown) => AccountAnswer::Unknown,
    }
}

/// The login state EP's refinement takes for an answer; `None` keeps the
/// verdict.
fn login_state(answer: AccountAnswer) -> Option<LoginState> {
    match answer {
        AccountAnswer::Chatgpt => Some(LoginState::ChatGpt),
        AccountAnswer::ApiKey => Some(LoginState::ApiKey),
        AccountAnswer::CloudProvider => Some(LoginState::CloudProvider),
        AccountAnswer::None => Some(LoginState::NotLoggedIn),
        AccountAnswer::Unknown => None,
    }
}

/// The resolver's verdict with the transport rule's choice for it.
pub(crate) struct Selection {
    pub(crate) resolved: CodexCredentials,
    pub(crate) choice: TransportChoice,
    /// The probe the choice used, if it needed one.
    pub(crate) presence: Option<DaemonPresence>,
    /// The plan of the login the pipe read, such as `plus`.
    pub(crate) plan: Option<String>,
}

impl Selection {
    /// The transport rule over `resolved` under `settings` (CP §3.1),
    /// probing the daemon only when the rule asks.
    pub(crate) fn new(
        resolved: CodexCredentials,
        settings: &CodexProviderSettings,
        presence: impl FnOnce() -> DaemonPresence,
    ) -> Self {
        let kind = LoginKind::from_code(resolved.verdict.code());
        Self::of_kind(resolved, kind, settings, presence)
    }

    /// The transport rule for `kind`, which a caller that keeps the
    /// verdict apart from `resolved`, as a report does with a ready one,
    /// knows better than its code.
    pub(crate) fn of_kind(
        resolved: CodexCredentials,
        kind: LoginKind,
        settings: &CodexProviderSettings,
        presence: impl FnOnce() -> DaemonPresence,
    ) -> Self {
        let mut probed = None;
        let choice = choose(kind, &policy(settings), || {
            daemon(probed.insert(presence()))
        });
        Self {
            resolved,
            choice,
            presence: probed,
            plan: None,
        }
    }

    /// The selection once the pipe read the login: EP's refinement with
    /// the answer, then the rule again.
    pub(crate) fn refined(
        self,
        login: Option<&AccountSummary>,
        home_label: &str,
        settings: &CodexProviderSettings,
        presence: impl FnOnce() -> DaemonPresence,
    ) -> Self {
        let answer = account_answer(login);
        let kind = LoginKind::refined(answer);
        let resolved = match login_state(answer) {
            Some(state) => self.resolved.refine(state, home_label),
            None => self.resolved,
        };
        let mut probed = self.presence;
        let choice = choose(kind, &policy(settings), || {
            daemon(probed.get_or_insert_with(presence))
        });
        Self {
            resolved,
            choice,
            presence: probed,
            plan: login.and_then(|login| login.plan_type.clone()),
        }
    }

    /// The reason the pipe is blocked, with its code, as labels.
    pub(crate) fn blocked(&self, block: PipeBlock, home_label: &str) -> (&'static str, String) {
        let reason = match &self.presence {
            Some(DaemonPresence::Untrusted(reason)) => reason.as_str(),
            _ => "it fails a check",
        };
        let guidance = block.guidance();
        (
            guidance.code,
            guidance.render(&[("CODEX_HOME", home_label), ("reason", reason)]),
        )
    }
}

fn policy(settings: &CodexProviderSettings) -> PipePolicy {
    PipePolicy {
        transport: settings.transport,
        enabled: settings.pipe.enabled,
        profile: settings.profile.is_some(),
    }
}

fn daemon(presence: &DaemonPresence) -> Daemon {
    match presence {
        DaemonPresence::Running => Daemon::Running,
        DaemonPresence::NotRunning => Daemon::NotRunning,
        DaemonPresence::Untrusted(_) => Daemon::Untrusted,
    }
}

/// How the transport's login reads in `/model`, `/login` and `quip
/// provider show`: "ChatGPT login (plus)".
pub(crate) fn login_label(kind: PipeKind, plan: Option<&str>) -> String {
    match plan.filter(|plan| !plan.is_empty() && *plan != "unknown") {
        Some(plan) => format!("{} ({plan})", kind.label()),
        None => kind.label().to_owned(),
    }
}

/// The first-use notice (CP §3.4, §17, §14.4): what the transport does,
/// whose usage it draws on, OpenAI's public text and links, its effects on
/// the user's Codex, and how to turn it off. It never blocks the request.
pub(crate) fn first_use_notice(kind: PipeKind, home_label: &str, version: &str) -> String {
    let usage = match kind {
        PipeKind::Chatgpt => "Its requests count against your ChatGPT plan's usage limits.",
        PipeKind::ApiKeyLogin => {
            "Its requests are billed to the owner of the API key in Codex's credential store; \
             exporting that key as CODEX_API_KEY lets Quip call the API directly instead."
        }
        PipeKind::TokenLogin => "Its requests count against the account Codex's token belongs to.",
        PipeKind::Forced => "Its requests go to the provider your Codex is set up for.",
    };
    format!(
        "Quip is using your Codex login through the Codex pipe ({home_label}). Quip's own \
         prompt and tools drive each request; your Codex app-server daemon supplies only its \
         login and the model call, and runs nothing. {usage} OpenAI's app-server page says \
         local or open-source apps built on app-server authentication \"can continue using \
         it\", recommends Sign in with ChatGPT for them, and says it \"has never been \
         permitted for commercial or hosted services\": \
         https://learn.chatgpt.com/docs/app-server, \
         https://developers.openai.com/siwc/token-sharing-open-source/, \
         https://openai.com/policies/terms-of-use/ and \
         https://openai.com/policies/usage-policies/. While Quip uses it, your other Codex \
         clients may see its threads start and close, your own Codex requests may carry \
         \"(quip; {version})\" in their user agent, Quip may become the daemon's originator, \
         your global AGENTS.md reaches the model, and an [otel] exporter in your Codex \
         config sees Quip's requests. To turn it off, set [providers.codex.pipe] enabled = \
         false (for example with `quip settings edit`); it applies at the chat's next model \
         request."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pipe_is_built_per_home_with_the_settings_and_rebuilt_when_they_change() {
        let state = tempfile::tempdir().unwrap();
        let pipes = Pipes::new(state.path(), "1.0.0");
        let home = state.path().join("codex");
        let mut settings = CodexPipeSettings::default();
        let pipe = pipes.pipe(&home, &settings).unwrap();
        assert_eq!(pipe.options().max_live_threads, 4);
        assert_eq!(pipe.options().idle_ttl, Duration::from_secs(600));
        assert!(pipe.options().session_threads);
        assert!(Arc::ptr_eq(&pipe, &pipes.pipe(&home, &settings).unwrap()));
        settings.max_live_threads = 2;
        settings.idle_ttl = "90s".into();
        settings.session_threads = false;
        let rebuilt = pipes.pipe(&home, &settings).unwrap();
        assert!(!Arc::ptr_eq(&pipe, &rebuilt));
        let options = rebuilt.options();
        assert_eq!(options.max_live_threads, 2);
        assert_eq!(options.idle_ttl, Duration::from_secs(90));
        assert!(!options.session_threads);
        // The calibration search path is each route's, never the pipe's.
        assert_eq!(options.codex_path, None);
        // Nothing connected, so nothing was read.
        assert_eq!(pipes.login(&rebuilt), Login::Pending);
        // A daemon without state builds none.
        assert!(Pipes::default().pipe(&home, &settings).is_none());
    }

    #[test]
    fn permits_default_by_login_kind_and_follow_max_concurrent() {
        let pipes = Pipes::default();
        let mut settings = CodexPipeSettings::default();
        let chatgpt = pipes.permit(&settings, PipeKind::Chatgpt);
        assert_eq!(chatgpt.available_permits(), 2);
        assert!(Arc::ptr_eq(
            &chatgpt,
            &pipes.permit(&settings, PipeKind::Chatgpt)
        ));
        for kind in [
            PipeKind::ApiKeyLogin,
            PipeKind::TokenLogin,
            PipeKind::Forced,
        ] {
            assert_eq!(pipes.permit(&settings, kind).available_permits(), 4);
        }
        settings.max_concurrent = 3;
        assert_eq!(
            pipes
                .permit(&settings, PipeKind::Chatgpt)
                .available_permits(),
            3
        );
    }

    #[tokio::test]
    async fn a_failed_login_read_stands_and_names_the_daemon_without_connecting() {
        let state = tempfile::tempdir().unwrap();
        let home = state.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let pipes = Pipes::new(state.path(), "1.0.0");
        let pipe = pipes.pipe(&home, &CodexPipeSettings::default()).unwrap();
        // No socket under the temporary home: the read fails before any
        // connect.
        pipes.read_login(&pipe, "/tmp/home").await;
        match pipes.login(&pipe) {
            Login::Failed { code, text } => {
                assert_eq!(code, "codex.pipe_daemon_not_running");
                assert!(text.contains("/tmp/home"), "{text}");
                assert!(hidden_failure(code));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_notice_names_the_plan_the_effects_the_links_and_the_switch() {
        let notice = first_use_notice(PipeKind::Chatgpt, "~/.codex", "1.2.3");
        for part in [
            "~/.codex",
            "ChatGPT plan",
            "https://learn.chatgpt.com/docs/app-server",
            "https://developers.openai.com/siwc/token-sharing-open-source/",
            "\"(quip; 1.2.3)\"",
            "originator",
            "AGENTS.md",
            "[otel]",
            "[providers.codex.pipe] enabled = false",
            "quip settings edit",
        ] {
            assert!(notice.contains(part), "{part}: {notice}");
        }
        assert!(notice.len() < 8 * 1024);
        assert!(
            first_use_notice(PipeKind::ApiKeyLogin, "~/.codex", "1")
                .contains("billed to the owner")
        );
        assert_eq!(
            login_label(PipeKind::Chatgpt, Some("plus")),
            "ChatGPT login (plus)"
        );
        assert_eq!(
            login_label(PipeKind::Chatgpt, Some("unknown")),
            "ChatGPT login"
        );
    }
}
