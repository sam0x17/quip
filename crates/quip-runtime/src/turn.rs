//! Turn preparation that clients without a terminal share: choosing the chat
//! a turn runs in, checking its stored directory and giving it the
//! process's model and tool flags, freezing a prompt template's expansion
//! against the branch revision it was read at, uploading large text and
//! images, and reading stored text blobs back.
//!
//! Print mode builds its turns here. The session RPC chooses its chat and
//! expands its prompt templates and skills here too, with
//! [`expand_template`] over its own connections.

use crate::chat_setup::{self, ChatOrigin, Diagnostic, PreparedSetup};
use crate::prompt::UserPrompt;
use crate::{Client, EnvironmentStore, Result, RuntimeError, RuntimePaths, SessionCreation};
use quip_types::*;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const PAGE_SIZE: u32 = 128;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The chat a turn runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionSelection {
    /// A new chat in `cwd`; an ephemeral one is not saved.
    New { cwd: PathBuf, ephemeral: bool },
    /// The chat with this ID.
    Existing(SessionId),
    /// The most recently updated root chat in `cwd` that is not deleted.
    Continue { cwd: PathBuf },
}

/// Sends one request and gives up after 30 seconds. A turn the daemon
/// accepted before the timeout stays with the daemon.
pub async fn request(client: &mut Client, action: ClientAction) -> Result<ServerResult> {
    tokio::time::timeout(REQUEST_TIMEOUT, client.request(action))
        .await
        .map_err(|_| {
            RuntimeError::State(
                "daemon request timed out; any accepted turn remains owned by the daemon".into(),
            )
        })?
}

/// The chat [`select_session`] chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedSession {
    pub session: Session,
    pub ephemeral: bool,
}

/// Creates the selected chat or finds it, binding the connection to a chat
/// named by ID, then gives it the model and thinking level the flags chose,
/// as one revision, and their tool selection. A new chat gets the tool
/// selection in the command that creates it; an existing one keeps its saved
/// selection without tool flags, and a warning says so when it restricts the
/// chat.
///
/// What applying the flags reports, such as a saved tool selection the
/// flags replaced or the chat keeps, goes to `warnings` as it happens, for
/// the client to show before the turn. A warning for a change already made
/// stays there when a later step fails or the caller stops waiting, so the
/// client shows it with the error.
///
/// `first` marks the chat the process opened first, which alone gets the
/// flags' name: a new chat in the command that creates it, an existing one
/// by the rename [`chat_setup::apply`] makes. Print mode opens one chat, its
/// first; a client that later switches to another chat passes `false`, so
/// the chat it switches to keeps its own name.
///
/// The flags write to the chat only after it is found. A chat that cannot be
/// found is left as it was, and so is one a check refuses between the two
/// steps.
///
/// That check is the one for a persistent chat's stored working directory, made
/// here so that every client that selects a chat makes it before the flags
/// change the chat's model or name. A chat whose stored directory is gone,
/// with no directory override that exists, is refused with
/// [`RuntimeError::MissingStoredDirectory`] for each client to word. One
/// whose stored directory exists again has the override an earlier
/// "Continue in" left cleared, with those of the agent chats that share it,
/// because a chat runs in its stored directory whenever that exists. There is
/// no stored directory for an in-memory chat, so an ephemeral chat is
/// not checked.
pub async fn select_session(
    client: &mut Client,
    paths: &RuntimePaths,
    selection: SessionSelection,
    setup: &PreparedSetup,
    first: bool,
    warnings: &mut Vec<Diagnostic>,
) -> Result<SelectedSession> {
    let selection = PreparedSelection::new(paths, selection, setup, first)?;
    select_prepared(client, paths, &selection, setup, first, warnings).await
}

/// A selection that can be sent again on a new connection. A new saved
/// chat keeps the command that creates it, with the flags' tool selection
/// and the name a first chat takes, so a daemon that took the command
/// answers from its receipt rather than creating a second chat. A new
/// ephemeral chat lives only in the daemon that opened it, and is opened
/// afresh each time, with the same choices.
#[derive(Clone, Debug)]
pub struct PreparedSelection {
    selection: SessionSelection,
    /// What a new chat is created with.
    creation: SessionCreation,
    create: Option<ClientAction>,
    attempted: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PreparedSelection {
    /// Builds the command that creates a new saved chat, capturing this
    /// process's environment for it once. `setup` and `first` are the ones
    /// later given to [`select_prepared`]: a new chat is created with the
    /// flags' tool selection, and with their name when it is the process's
    /// first chat.
    pub fn new(
        paths: &RuntimePaths,
        selection: SessionSelection,
        setup: &PreparedSetup,
        first: bool,
    ) -> Result<Self> {
        let creation = SessionCreation {
            tools: setup.tools.clone(),
            name: setup.name.clone().filter(|_| first).unwrap_or_default(),
            id: setup.initial_id.filter(|_| first),
        };
        let create = match &selection {
            SessionSelection::New {
                cwd,
                ephemeral: false,
            } => Some(EnvironmentStore::create_session_with(
                &paths.state,
                cwd,
                false,
                creation.clone(),
            )?),
            _ => None,
        };
        Ok(Self {
            selection,
            creation,
            create,
            attempted: Default::default(),
        })
    }
}

/// Resolve the stored working directory before applying flags or project
/// trust to a saved chat. A stale override is cleared on the same client.
pub(crate) async fn check_directory(client: &mut Client, mut session: Session) -> Result<Session> {
    match directory(&session) {
        Directory::Stored {
            stale_override: false,
        }
        | Directory::Override(_) => {}
        Directory::Stored {
            stale_override: true,
        } => session = clear_override(client, session).await?,
        Directory::Missing => {
            return Err(RuntimeError::MissingStoredDirectory {
                session_id: session.id,
                cwd: session.cwd,
            });
        }
    }
    Ok(session)
}

/// [`select_session`] for a selection prepared beforehand, which a client
/// sends again after the daemon went away before it answered. A warning
/// already given for an earlier attempt can be given again.
pub async fn select_prepared(
    client: &mut Client,
    paths: &RuntimePaths,
    selection: &PreparedSelection,
    setup: &PreparedSetup,
    first: bool,
    warnings: &mut Vec<Diagnostic>,
) -> Result<SelectedSession> {
    let origin = match selection.selection {
        SessionSelection::New { .. } => ChatOrigin::Created,
        SessionSelection::Existing(_) | SessionSelection::Continue { .. } => ChatOrigin::Existing,
    };
    let (mut session, ephemeral) = find_session(client, paths, selection).await?;
    if !ephemeral {
        session = check_directory(client, session).await?;
    }
    // A chat this call created has the name already.
    let rename = first && origin == ChatOrigin::Existing;
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        chat_setup::apply(client, session.id, setup, rename, origin, warnings),
    )
    .await
    .map_err(|_| {
        RuntimeError::State("daemon request timed out while applying the chat flags".into())
    })??;
    Ok(SelectedSession { session, ephemeral })
}

/// Finds or creates the selected chat. A new chat is created with the
/// flags' tool selection, and with their name when it is the process's
/// first chat.
async fn find_session(
    client: &mut Client,
    paths: &RuntimePaths,
    prepared: &PreparedSelection,
) -> Result<(Session, bool)> {
    match &prepared.selection {
        SessionSelection::New { cwd, ephemeral } => {
            let ephemeral = *ephemeral;
            let action = match &prepared.create {
                Some(action) => action.clone(),
                None => EnvironmentStore::create_session_with(
                    &paths.state,
                    cwd,
                    ephemeral,
                    prepared.creation.clone(),
                )?,
            };
            let first = !prepared
                .attempted
                .swap(true, std::sync::atomic::Ordering::Relaxed);
            let result = request(client, action).await;
            if first
                && let Some(action) = &prepared.create
                && let Err(RuntimeError::Remote(error)) = &result
            {
                EnvironmentStore::discard_refused_creation(&paths.state, action, error);
            }
            let response = result?;
            let ServerResult::Command(receipt) = response else {
                return Err(state("daemon returned the wrong session receipt"));
            };
            let CommandResult::Session(session) = receipt.result else {
                return Err(state("daemon returned the wrong session result"));
            };
            Ok((session, ephemeral))
        }
        SessionSelection::Existing(session_id) => bind_session(client, *session_id).await,
        SessionSelection::Continue { cwd } => newest_chat(client, cwd)
            .await?
            .map(|session| (session, false))
            .ok_or_else(|| state("no previous chat exists for this working directory")),
    }
}

/// The most recently updated root chat in `cwd` that is not deleted, or
/// `None` when the directory has none.
pub async fn newest_chat(client: &mut Client, cwd: &Path) -> Result<Option<Session>> {
    let cwd = std::fs::canonicalize(cwd)?;
    let mut before = None;
    loop {
        let ServerResult::Sessions(sessions) = request(
            client,
            ClientAction::ListSessionPage {
                before,
                limit: PAGE_SIZE,
            },
        )
        .await?
        else {
            return Err(state("daemon returned the wrong session list"));
        };
        for session in &sessions {
            if !session.archived
                && session.parent_id.is_none()
                && std::fs::canonicalize(&session.cwd).is_ok_and(|candidate| candidate == cwd)
            {
                return Ok(Some(session.clone()));
            }
        }
        let Some(last) = sessions.last() else {
            return Ok(None);
        };
        let next = SessionCursor {
            updated_at: last.updated_at,
            id: last.id,
        };
        if before.as_ref() == Some(&next) {
            return Err(state("daemon session pagination did not advance"));
        }
        before = Some(next);
    }
}

/// Binds the connection to a chat. Returns the chat and whether it is
/// ephemeral.
pub async fn bind_session(client: &mut Client, session_id: SessionId) -> Result<(Session, bool)> {
    match request(client, ClientAction::BindSession { session_id }).await? {
        ServerResult::BoundSession { session, ephemeral } if session.id == session_id => {
            Ok((session, ephemeral))
        }
        _ => Err(state("daemon returned the wrong session binding")),
    }
}

/// Where a persistent chat runs. A chat runs in its stored directory, which is
/// refused once it no longer exists. A chat that the
/// terminal client continued in another directory runs in that override
/// while the stored directory is missing.
#[derive(Debug, PartialEq, Eq)]
pub enum Directory<'a> {
    /// The stored directory exists. `stale_override` says an override is
    /// left from a time when it did not.
    Stored { stale_override: bool },
    /// The stored directory is missing and this override exists.
    Override(&'a str),
    /// Neither the stored directory nor an override exists.
    Missing,
}

/// Where `session` runs, by an `existsSync` test of its stored directory.
pub fn directory(session: &Session) -> Directory<'_> {
    let cwd_override = session
        .binding
        .as_ref()
        .and_then(|binding| binding.cwd_override.as_deref());
    if Path::new(&session.cwd).exists() {
        return Directory::Stored {
            stale_override: cwd_override.is_some(),
        };
    }
    match cwd_override.filter(|cwd_override| Path::new(cwd_override).exists()) {
        Some(cwd_override) => Directory::Override(cwd_override),
        None => Directory::Missing,
    }
}

/// Clears the directory override of `session` and of the agent chats that
/// share it, and returns the chat as the daemon left it. When another client
/// changed the chat first, the chat is read again and the override cleared
/// once more if it is still set.
async fn clear_override(client: &mut Client, session: Session) -> Result<Session> {
    let mut expected_revision = session.metadata_revision;
    let mut retried = false;
    loop {
        let command = CommandRequest::new(Command::SetSessionCwdOverride {
            session_id: session.id,
            expected_revision,
            cwd: None,
            descendants: true,
        });
        let action = ClientAction::SessionEnvironment(Box::new(command));
        match tokio::time::timeout(REQUEST_TIMEOUT, client.request(action)).await {
            Ok(Ok(ServerResult::Command(receipt))) => {
                return match receipt.result {
                    CommandResult::EnvironmentBound { session, .. } => Ok(session),
                    _ => Err(state("daemon returned the wrong directory override result")),
                };
            }
            Ok(Ok(_)) => {
                return Err(state(
                    "daemon returned the wrong directory override receipt",
                ));
            }
            Ok(Err(RuntimeError::Remote(error)))
                if error.code == ErrorCode::Conflict && !retried =>
            {
                retried = true;
                let ServerResult::Session(current) = request(
                    client,
                    ClientAction::GetSession {
                        session_id: session.id,
                    },
                )
                .await?
                else {
                    return Err(state("daemon returned the wrong session response"));
                };
                match directory(&current) {
                    Directory::Stored {
                        stale_override: false,
                    } => return Ok(current),
                    Directory::Stored {
                        stale_override: true,
                    } => expected_revision = current.metadata_revision,
                    // The stored directory went away meanwhile.
                    Directory::Override(_) | Directory::Missing => {
                        return Err(RuntimeError::Remote(error));
                    }
                }
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(state(
                    "daemon request timed out while clearing the directory override",
                ));
            }
        }
    }
}

/// The name of the prompt template a slash command could expand: the word
/// after a leading `/`, up to whitespace other than U+0085 or a U+FEFF.
/// `None` when that word is empty or holds a `/` or a control character.
///
/// Built-in command names pass too: a client with its own commands, as the
/// terminal client has, filters them out.
pub fn template_candidate(input: &str) -> Option<&str> {
    let name = input
        .strip_prefix('/')?
        .split(|ch: char| (ch.is_whitespace() && ch != '\u{0085}') || ch == '\u{feff}')
        .next()?;
    (!name.is_empty() && !name.contains('/') && !name.chars().any(char::is_control)).then_some(name)
}

/// What [`expand_template`] asks of a client's connection to the daemon.
pub trait TemplateRequests {
    /// How a request fails.
    type Error;

    /// Sends one request and returns the daemon's answer.
    fn ask(
        &mut self,
        action: ClientAction,
    ) -> impl Future<Output = std::result::Result<ServerResult, Self::Error>> + Send;

    /// The daemon's message when it refused a request as invalid.
    fn invalid(error: &Self::Error) -> Option<&str>;
}

impl TemplateRequests for Client {
    type Error = RuntimeError;

    fn ask(&mut self, action: ClientAction) -> impl Future<Output = Result<ServerResult>> + Send {
        request(self, action)
    }

    fn invalid(error: &RuntimeError) -> Option<&str> {
        match error {
            RuntimeError::Remote(error) if error.code == ErrorCode::InvalidRequest => {
                Some(&error.message)
            }
            _ => None,
        }
    }
}

/// Why [`expand_template`] has no expansion.
#[derive(Debug, PartialEq, Eq)]
pub enum ExpansionError<E> {
    /// A request failed.
    Request(E),
    /// The daemon answered with something other than an expansion.
    WrongResponse,
    /// The expansion is longer than [`MAX_STORED_TEXT_BYTES`].
    TooLarge,
    /// The expansion has nothing but whitespace.
    Empty,
}

/// The daemon's expansion of `prompt`'s slash command in the chat
/// `session_id`, when `template` accepts the command, or `None` when it
/// does not or names no template or skill. The turn carries the expansion,
/// so a later change to the template cannot alter it.
///
/// `template` is [`template_candidate`] or a client's narrower check, such as
/// one that leaves the client's built-in commands alone.
///
/// A `/skill:` command whose skill the daemon found but could not read gives
/// `report` the daemon's message. The command is then expanded as a template
/// only, and sent as typed when no template has its name, also by a daemon
/// from before the `templates_only` field, which answers the same error.
pub async fn expand_template<C: TemplateRequests>(
    client: &mut C,
    session_id: SessionId,
    prompt: &UserPrompt,
    template: fn(&str) -> Option<&str>,
    report: impl FnOnce(&str),
) -> std::result::Result<Option<String>, ExpansionError<C::Error>> {
    let Some(input) = prompt
        .template_input()
        .filter(|input| template(input).is_some())
    else {
        return Ok(None);
    };
    let ask = |templates_only| ClientAction::ExpandPromptTemplate {
        session_id,
        input: input.to_owned(),
        templates_only,
    };
    let unreadable = |name: &str, error: &C::Error| {
        C::invalid(error).is_some_and(|message| skill_block::is_skill_load_error(name, message))
    };
    let response = client.ask(ask(false)).await;
    let response = match (skill_block::split_skill_command(input), response) {
        (Some((name, _)), Err(error)) if unreadable(name, &error) => {
            report(C::invalid(&error).unwrap_or_default());
            match client.ask(ask(true)).await {
                Err(error) if unreadable(name, &error) => ServerResult::ExpandedPrompt(None),
                response => response.map_err(ExpansionError::Request)?,
            }
        }
        (_, response) => response.map_err(ExpansionError::Request)?,
    };
    let ServerResult::ExpandedPrompt(expansion) = response else {
        return Err(ExpansionError::WrongResponse);
    };
    if let Some(expanded) = &expansion {
        if expanded.len() > MAX_STORED_TEXT_BYTES {
            return Err(ExpansionError::TooLarge);
        }
        if expanded.trim().is_empty() {
            return Err(ExpansionError::Empty);
        }
    }
    Ok(expansion)
}

/// Builds the `BeginTurn` for `prompt` on the chat's active branch,
/// expecting the branch revision read first. The prompt's slash command is
/// expanded as [`expand_template`] describes, giving `report` a skill the
/// daemon could not read. Large text and attached images are uploaded
/// before this returns.
pub async fn prepare_turn(
    client: &mut Client,
    session: &Session,
    run_id: RunId,
    prompt: UserPrompt,
    template: fn(&str) -> Option<&str>,
    report: impl FnOnce(&str),
) -> Result<CommandRequest> {
    prompt.validate_ordinary_input()?;
    let ServerResult::Branch(branch) = request(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await?
    else {
        return Err(state("daemon returned the wrong branch response"));
    };
    if branch.session_id != session.id || branch.id != session.active_branch {
        return Err(state("daemon returned a branch outside the selected chat"));
    }
    let expansion = expand_template(client, session.id, &prompt, template, report)
        .await
        .map_err(|error| match error {
            ExpansionError::Request(error) => error,
            ExpansionError::WrongResponse => {
                state("daemon returned the wrong prompt expansion response")
            }
            ExpansionError::TooLarge => state("expanded prompt exceeds 4 MiB"),
            ExpansionError::Empty => state("expanded prompt is empty"),
        })?;
    let (message, uploads) = prompt.prepare_with_text(expansion.as_deref())?;
    for upload in uploads {
        let receipt = request(client, upload.action()).await?;
        upload.check(&receipt)?;
    }
    Ok(CommandRequest::new(Command::BeginTurn {
        id: run_id,
        session_id: session.id,
        branch_id: branch.id,
        expected_revision: branch.context_revision,
        user_node_id: NodeId::new(),
        message,
        from_queue: None,
        supersede: None,
    }))
}

/// Reads a stored blob from the daemon in order, one chunk at a time, and
/// checks each chunk against the blob's reference.
#[derive(Clone, Debug)]
pub struct BlobChunks {
    source: BlobRef,
    offset: u64,
}

impl BlobChunks {
    pub fn new(source: BlobRef) -> Self {
        Self { source, offset: 0 }
    }

    /// The next chunk, or `None` after the last.
    pub async fn next(&mut self, client: &mut Client) -> Result<Option<Vec<u8>>> {
        if self.offset >= self.source.byte_length {
            return Ok(None);
        }
        let ServerResult::BlobChunk {
            reference,
            offset,
            bytes,
        } = request(
            client,
            ClientAction::ReadBlob {
                reference: self.source.clone(),
                offset: self.offset,
                length: MAX_BLOB_CHUNK_BYTES,
            },
        )
        .await?
        else {
            return Err(state("daemon returned the wrong blob response"));
        };
        if reference != self.source
            || offset != self.offset
            || bytes.is_empty()
            || bytes.len() > MAX_BLOB_CHUNK_BYTES as usize
            || bytes.len() as u64 > self.source.byte_length - self.offset
        {
            return Err(state("daemon returned an invalid assistant-output chunk"));
        }
        self.offset += bytes.len() as u64;
        Ok(Some(bytes))
    }
}

/// Reads a whole `TextBlob` body as text.
pub async fn read_text_blob(client: &mut Client, source: &BlobRef) -> Result<String> {
    let mut chunks = BlobChunks::new(source.clone());
    let mut text = Vec::new();
    while let Some(bytes) = chunks.next(client).await? {
        text.extend_from_slice(&bytes);
    }
    String::from_utf8(text).map_err(|_| state("daemon returned a text blob that is not UTF-8"))
}

fn state(message: &str) -> RuntimeError {
    RuntimeError::State(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A connection that answers from a script, refusing with a code and a
    /// message, and keeps what it was asked.
    #[derive(Default)]
    struct Scripted {
        answers: VecDeque<std::result::Result<ServerResult, (ErrorCode, String)>>,
        asked: Vec<ClientAction>,
    }

    impl TemplateRequests for Scripted {
        type Error = (ErrorCode, String);

        fn ask(
            &mut self,
            action: ClientAction,
        ) -> impl Future<Output = std::result::Result<ServerResult, Self::Error>> + Send {
            self.asked.push(action);
            let answer = self.answers.pop_front().expect("an answer is scripted");
            async move { answer }
        }

        fn invalid(error: &Self::Error) -> Option<&str> {
            (error.0 == ErrorCode::InvalidRequest).then_some(error.1.as_str())
        }
    }

    impl Scripted {
        /// Whether each request asked for templates only.
        fn templates_only(&self) -> Vec<bool> {
            self.asked
                .iter()
                .map(|action| match action {
                    ClientAction::ExpandPromptTemplate { templates_only, .. } => *templates_only,
                    other => panic!("not an expansion: {other:?}"),
                })
                .collect()
        }
    }

    type Expanded = std::result::Result<Option<String>, ExpansionError<(ErrorCode, String)>>;

    /// Expands `text` with these answers, returning the expansion, what was
    /// reported, and which requests asked for templates only.
    async fn expand(
        text: &str,
        answers: impl IntoIterator<Item = std::result::Result<ServerResult, (ErrorCode, String)>>,
    ) -> (Expanded, Option<String>, Vec<bool>) {
        let mut client = Scripted {
            answers: answers.into_iter().collect(),
            ..Scripted::default()
        };
        let prompt = UserPrompt::new(text.into(), Vec::new());
        let mut reported = None;
        let expanded = expand_template(
            &mut client,
            SessionId::new(),
            &prompt,
            template_candidate,
            |message| reported = Some(message.to_owned()),
        )
        .await;
        (expanded, reported, client.templates_only())
    }

    fn expanded(text: &str) -> std::result::Result<ServerResult, (ErrorCode, String)> {
        Ok(ServerResult::ExpandedPrompt(Some(text.into())))
    }

    #[tokio::test]
    async fn a_slash_command_is_expanded_once_and_checked() {
        let (expansion, reported, asked) = expand("plain words", []).await;
        assert_eq!((expansion, reported, asked), (Ok(None), None, vec![]));
        let (expansion, _, asked) = expand("/review main", [expanded("Review main")]).await;
        assert_eq!(
            (expansion, asked),
            (Ok(Some("Review main".into())), vec![false])
        );
        let none = Ok(ServerResult::ExpandedPrompt(None));
        assert_eq!(expand("/typed", [none]).await.0, Ok(None));
        let huge = "x".repeat(MAX_STORED_TEXT_BYTES + 1);
        assert_eq!(
            expand("/huge", [expanded(&huge)]).await.0,
            Err(ExpansionError::TooLarge)
        );
        assert_eq!(
            expand("/blank", [expanded(" \n")]).await.0,
            Err(ExpansionError::Empty)
        );
        assert_eq!(
            expand("/odd", [Ok(ServerResult::Nodes(Vec::new()))])
                .await
                .0,
            Err(ExpansionError::WrongResponse)
        );
        let refused = (ErrorCode::InvalidRequest, "no such thing".to_owned());
        assert_eq!(
            expand("/skill:edit", [Err(refused.clone())]).await.0,
            Err(ExpansionError::Request(refused))
        );
    }

    #[tokio::test]
    async fn an_unreadable_skill_is_reported_and_expanded_as_a_template_only() {
        let unreadable = (
            ErrorCode::InvalidRequest,
            skill_block::skill_load_error("edit", "skill body exceeds its byte limit"),
        );
        let (expansion, reported, asked) = expand(
            "/skill:edit main",
            [Err(unreadable.clone()), expanded("Edit main")],
        )
        .await;
        assert_eq!(expansion, Ok(Some("Edit main".into())));
        assert_eq!(reported.as_deref(), Some(unreadable.1.as_str()));
        assert_eq!(asked, [false, true]);
        // A daemon from before templates_only answers the same error: the
        // command is sent as typed.
        let (expansion, reported, asked) = expand(
            "/skill:edit",
            [Err(unreadable.clone()), Err(unreadable.clone())],
        )
        .await;
        assert_eq!((expansion, asked), (Ok(None), vec![false, true]));
        assert!(reported.is_some());
        // Another skill's error, or a template's, is a failure.
        let (expansion, reported, _) = expand("/skill:other", [Err(unreadable.clone())]).await;
        assert_eq!(expansion, Err(ExpansionError::Request(unreadable.clone())));
        assert_eq!(reported, None);
        assert_eq!(
            expand("/edit", [Err(unreadable.clone())]).await.0,
            Err(ExpansionError::Request(unreadable))
        );
    }

    #[test]
    fn template_candidates_are_the_first_word_after_a_slash() {
        assert_eq!(template_candidate("/review"), Some("review"));
        assert_eq!(template_candidate("/review main"), Some("review"));
        assert_eq!(template_candidate("/review\tmain"), Some("review"));
        assert_eq!(template_candidate("/review\nmain"), Some("review"));
        assert_eq!(
            template_candidate("/review-λ\u{feff}fixture"),
            Some("review-λ")
        );
        assert_eq!(template_candidate("/Review-λ"), Some("Review-λ"));
        // U+0085 is whitespace to Rust but not to the template split, so it
        // stays in the name, and a control character refuses the name.
        assert_eq!(template_candidate("/review\u{0085}main"), None);
    }

    #[test]
    fn template_candidates_keep_built_in_command_names() {
        assert_eq!(template_candidate("/pause fixture"), Some("pause"));
        assert_eq!(template_candidate("/model"), Some("model"));
        assert_eq!(template_candidate("/reload"), Some("reload"));
    }

    #[test]
    fn inputs_that_name_no_template_have_no_candidate() {
        for input in [
            "",
            "review",
            " /review",
            "/",
            "/ review",
            "//review",
            "/a/b",
            "/\u{feff}x",
        ] {
            assert_eq!(template_candidate(input), None, "{input:?}");
        }
        assert_eq!(template_candidate("/re\u{7}view"), None);
    }
}
