//! `quip trust`: the project trust decisions saved in
//! `<state>/trust/projects.json`, which this command reads and writes under
//! the store's lock, with or without a daemon. A decision it saves is
//! recorded as made with `quip trust`, and a daemon reads it at its next
//! check, so it applies to running chats without a restart.
//!
//! `status` and `allow` scan a folder with a chat's captured environment, so
//! a bare command resolves as the chat's turns resolve it: the chat named by
//! `--session`, or the most recent chat in the folder, which the daemon
//! finds as `quip continue` does. With `--shell-env`, without a daemon or
//! without such a chat, they scan with this shell's environment and say how
//! each bare command resolved.

use crate::exit::{CliExit, ExitCode};
use clap::{Args, Subcommand};
use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths, SettingsError, SettingsStore,
    TOOL_PROCESS_TRUST_REFUSAL, TOOL_PROCESS_VARIABLE,
    trust::{
        self, ChatPresence, Decider, Evaluation, Eviction, FolderChoice, FolderOutcome,
        IdentityCache, ProjectLaunch, ProjectScan, Record, ScanError, ScanInput, TrustError,
        TrustStore,
    },
    turn,
};
use quip_tools::native::mcp::McpEndpoint;
use quip_types::{
    ClientAction, DefaultProjectTrust, ErrorCode, ProjectResourceKind, ResourceTrustState,
    ServerResult, Session, SessionId,
};
use serde_json::{Value, json};
use std::{
    error::Error,
    ffi::OsString,
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// How long `list` waits for the daemon to say which chats are deleted.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Subcommand)]
pub(crate) enum TrustAction {
    /// List saved folder decisions and the chats' own decisions.
    List,
    /// Show a folder's project MCP servers and extensions and the decision
    /// that governs them.
    Status(FolderArgs),
    /// Trust a folder's current project MCP servers and extensions.
    Allow {
        #[command(flatten)]
        folder: FolderArgs,
        /// Trust the parent folder too; the folder's decision then follows
        /// it.
        #[arg(long)]
        parent: bool,
        /// The manifest digest you reviewed in quip trust status; the
        /// decision is refused when the resources changed since.
        #[arg(long, value_name = "SHA256")]
        digest: Option<String>,
        /// The root you reviewed in quip trust status; the decision is
        /// refused unless the folder still resolves to it.
        #[arg(long, value_name = "ROOT")]
        root: Option<String>,
        /// Save without asking. Without a terminal, --digest or --yes is
        /// required.
        #[arg(long)]
        yes: bool,
    },
    /// Save that a folder's project MCP servers and extensions are not
    /// trusted.
    Deny {
        /// The folder; the current directory when omitted.
        dir: Option<PathBuf>,
        /// Save the parent folder as not trusted instead.
        #[arg(long)]
        parent: bool,
    },
    /// Remove a folder's saved decision, or a chat's own decision.
    Revoke {
        /// The folder; the current directory when omitted.
        dir: Option<PathBuf>,
        /// Remove the nearest decision saved for a folder above it instead.
        #[arg(long)]
        parent: bool,
        /// Remove this chat's own decision (this session only, --approve or
        /// --no-approve) instead.
        #[arg(long, value_name = "ID", conflicts_with_all = ["dir", "parent"])]
        session: Option<SessionId>,
    },
}

#[derive(Args)]
pub(crate) struct FolderArgs {
    /// The folder; the current directory when omitted.
    dir: Option<PathBuf>,
    /// Scan with this chat's environment, in its folder when none is given.
    #[arg(long, value_name = "ID", conflicts_with = "shell_env")]
    session: Option<SessionId>,
    /// Scan with this shell's environment instead of a chat's.
    #[arg(long)]
    shell_env: bool,
}

pub(crate) async fn run(paths: RuntimePaths, action: TrustAction) -> Result<()> {
    let output = match action {
        TrustAction::List => list(&paths).await?,
        TrustAction::Status(folder) => status(&paths, &folder).await?,
        TrustAction::Allow {
            folder,
            parent,
            digest,
            root,
            yes,
        } => allow(&paths, &folder, parent, Reviewed { digest, root }, yes).await?,
        TrustAction::Deny { dir, parent } => {
            refuse_tool_process()?;
            let root = folder_root(&folder_path(dir)?)?;
            let outcome = save(&paths, move |store, eviction| {
                save_choice(
                    store,
                    FolderChoice::Deny {
                        root: &root,
                        parent,
                    },
                    eviction,
                )
            })
            .await?;
            outcome_json(&outcome)
        }
        TrustAction::Revoke {
            dir,
            parent,
            session,
        } => {
            refuse_tool_process()?;
            match session {
                Some(session_id) => {
                    let (grant, revision) = store_write(&paths, move |store| {
                        trust::revoke_grant(store, session_id, &unknown)
                    })
                    .await?;
                    json!({
                        "removed": grant_json(session_id, &grant, None),
                        "revision": revision,
                    })
                }
                None => {
                    let root = revoke_root(&paths, &folder_path(dir)?, parent).await?;
                    // A revocation only removes, so it never has to evict
                    // and reads no settings.
                    let outcome = store_write(&paths, move |store| {
                        save_choice(
                            store,
                            FolderChoice::Revoke {
                                root: &root,
                                parent,
                            },
                            Eviction::KeepGrants,
                        )
                    })
                    .await?;
                    outcome_json(&outcome)
                }
            }
        }
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// A tool's process carries the chat's tool environment, not the user's:
/// the decisions are the user's to make. Under full access this is no
/// boundary, since such a process can write the store itself.
fn refuse_tool_process() -> Result<()> {
    if std::env::var_os(TOOL_PROCESS_VARIABLE).is_some() {
        return Err(CliExit::new(ExitCode::Blocked, TOOL_PROCESS_TRUST_REFUSAL).into());
    }
    Ok(())
}

async fn list(paths: &RuntimePaths) -> Result<Value> {
    let store = TrustStore::new(&paths.state);
    let snapshot = tokio::task::spawn_blocking(move || store.snapshot()).await?;
    if let Some(problem) = &snapshot.problem {
        return Err(CliExit::new(ExitCode::Blocked, invalid_store(problem)).into());
    }
    let file = &snapshot.file;
    let archived = archived_chats(paths, file.sessions.keys().copied().collect()).await;
    let records: Vec<Value> = file
        .records
        .iter()
        .map(|(path, record)| {
            let mut value = record_json(path, record);
            value["applies"] = json!(file.applies(path, record));
            value
        })
        .collect();
    let grants: Vec<Value> = file
        .sessions
        .iter()
        .map(|(id, grant)| grant_json(*id, grant, Some(archived(id))))
        .collect();
    Ok(json!({
        "store": TrustStore::new(&paths.state).path(),
        "records": records,
        "grants": grants,
    }))
}

/// The text for a store that cannot be used.
pub(crate) fn invalid_store(problem: &str) -> String {
    format!("trust store is invalid; move it aside: {problem}")
}

/// Whether each chat is deleted, as the running daemon says: `None` for a
/// chat it does not know, or for every chat when no daemon answers.
async fn archived_chats(
    paths: &RuntimePaths,
    chats: Vec<SessionId>,
) -> impl Fn(&SessionId) -> Option<bool> + use<> {
    let mut found = std::collections::BTreeMap::new();
    if !chats.is_empty() {
        let lookup = async {
            let mut client = Client::connect(paths).await.ok()?;
            for id in chats {
                if let Ok(ServerResult::Session(session)) = client
                    .request(ClientAction::GetSession { session_id: id })
                    .await
                {
                    found.insert(id, session.archived);
                }
            }
            Some(())
        };
        let _ = tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await;
    }
    move |id| found.get(id).copied()
}

async fn status(paths: &RuntimePaths, folder: &FolderArgs) -> Result<Value> {
    let evaluated = evaluate(paths, folder).await?;
    evaluated.report();
    evaluated.view()
}

/// What a script reviewed in `quip trust status` and gives `allow`.
struct Reviewed {
    /// The manifest digest, which names the resources but not the folder.
    digest: Option<String>,
    /// The root, which names the folder.
    root: Option<String>,
}

async fn allow(
    paths: &RuntimePaths,
    folder: &FolderArgs,
    parent: bool,
    Reviewed { digest, root }: Reviewed,
    yes: bool,
) -> Result<Value> {
    refuse_tool_process()?;
    let evaluated = evaluate(paths, folder).await?;
    evaluated.report();
    let current = evaluated.scan.manifest_digest.clone();
    // The folder the user reviewed, which the prompt names with its parent.
    let reviewed = evaluated.evaluation.root.clone();
    // Two folders with the same resources have the same digest, so a link
    // given as the folder and pointed at another one since `status` would
    // pass the digest check; the root it printed names the folder itself.
    if let Some(root) = &root
        && Path::new(root) != Path::new(&reviewed)
    {
        return Err(CliExit::new(
            ExitCode::Error,
            format!(
                "the folder resolves to {}, not {}; nothing was saved",
                crate::terminal_safe(&reviewed),
                crate::terminal_safe(root)
            ),
        )
        .into());
    }
    let scan = match digest {
        Some(digest) if digest != current => {
            return Err(trust_error(TrustError::Conflict));
        }
        Some(_) => evaluated.scan,
        None if yes => evaluated.scan,
        None if std::io::stdin().is_terminal() => {
            if !confirm(&evaluated.evaluation, parent).await? {
                return Err(CliExit::new(ExitCode::Error, "nothing was saved").into());
            }
            // The decision binds to what the user reviewed: the folder is
            // scanned again by the path the prompt named, and a change to
            // its resources since, or to the folder that path names, is a
            // conflict.
            evaluated.rescan().await?
        }
        None => {
            return Err(CliExit::new(
                ExitCode::ChoiceNeeded,
                "without a terminal, quip trust allow needs --digest SHA256 from quip trust status, or --yes",
            )
            .into());
        }
    };
    let outcome = save(paths, move |store, eviction| {
        save_choice(
            store,
            FolderChoice::Allow {
                scan: &scan,
                parent,
                expected_root: &reviewed,
                expected_manifest_digest: &current,
            },
            eviction,
        )
    })
    .await?;
    let mut value = outcome_json(&outcome);
    value["manifest_digest"] = json!(outcome_digest(&outcome));
    Ok(value)
}

/// The manifest digest the folder's saved record approved.
fn outcome_digest(outcome: &FolderOutcome) -> Option<&str> {
    outcome
        .saved
        .last()
        .and_then(|(_, record)| record.approved.as_ref())
        .map(|approved| approved.manifest_digest.as_str())
}

/// Lists the folder's resources on stderr and asks whether to trust them.
async fn confirm(evaluation: &Evaluation, parent: bool) -> Result<bool> {
    let mut prompt = String::new();
    if evaluation.entries.is_empty() {
        prompt.push_str("No project MCP servers or extensions are defined.\n");
    } else {
        prompt.push_str("Project resources:\n");
        for entry in &evaluation.entries {
            prompt.push_str(&format!("  {}\n", resource_line(&entry.info)));
        }
    }
    if parent && let Some(folder) = &evaluation.parent {
        prompt.push_str(&format!(
            "The parent folder {} will be trusted as well.\n",
            crate::terminal_safe(folder)
        ));
    }
    prompt.push_str(&format!(
        "Trust these project resources for {}? [y/N] ",
        crate::terminal_safe(&evaluation.root)
    ));
    let answer = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let mut stderr = std::io::stderr().lock();
        stderr.write_all(prompt.as_bytes())?;
        stderr.flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        Ok(answer)
    })
    .await??;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// One resource as the trust dialog lists it: its state, kind, name and
/// definition, or an invalid one's reason.
fn resource_line(info: &quip_types::ProjectResourceInfo) -> String {
    let state = match &info.state {
        ResourceTrustState::Approved => "approved",
        ResourceTrustState::New => "new",
        ResourceTrustState::Changed { .. } => "changed",
        ResourceTrustState::Invalid { .. } => "invalid",
        ResourceTrustState::Disabled => "disabled",
    };
    let kind = match info.kind {
        ProjectResourceKind::McpStdio | ProjectResourceKind::McpHttp => "MCP server",
        ProjectResourceKind::Extension => "extension",
        ProjectResourceKind::Hook => "hook",
    };
    let detail = match &info.state {
        ResourceTrustState::Invalid { reason } => reason,
        _ => &info.summary,
    };
    crate::terminal_safe(&format!("{state:<8} {kind} {}: {detail}", info.name))
}

/// A folder scanned and evaluated, and the environment it was scanned with.
struct Evaluated {
    scan: ProjectScan,
    evaluation: Evaluation,
    /// The chat whose environment the scan used; `None` for this shell's.
    chat: Option<SessionId>,
    input: Input,
}

/// What a scan reads besides the folder's files.
#[derive(Clone)]
struct Input {
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    config: PathBuf,
    state: PathBuf,
    chat: Option<SessionId>,
}

impl Evaluated {
    /// Says on stderr which environment resolved the folder's commands.
    fn report(&self) {
        match self.chat {
            Some(chat) => eprintln!("Evaluated with the environment of chat {chat}."),
            None => {
                for entry in &self.scan.entries {
                    let Some(resolved) = entry.resolved() else {
                        continue;
                    };
                    let (Some(command), ProjectLaunch::Mcp(McpEndpoint::Stdio { executable, .. })) =
                        (&resolved.bare_command, &resolved.launch)
                    else {
                        continue;
                    };
                    eprintln!(
                        "{}: {} is {}, resolved with this shell's PATH; a chat with a different PATH will show it as changed",
                        crate::terminal_safe(&entry.id),
                        crate::terminal_safe(command),
                        crate::terminal_safe(&executable.display().to_string()),
                    );
                }
            }
        }
    }

    /// The evaluation as the protocol's view shows it, with the chat whose
    /// environment it used, or `null`.
    fn view(&self) -> Result<Value> {
        let mut view = serde_json::to_value(self.evaluation.view(self.chat.unwrap_or_default()))?;
        view["session_id"] = json!(self.chat);
        Ok(view)
    }

    /// The folder scanned again with the same environment, by the
    /// canonical path the first scan found rather than the path given,
    /// which a symbolic link may since have pointed at another folder.
    async fn rescan(&self) -> Result<ProjectScan> {
        let input = Input {
            cwd: PathBuf::from(&self.evaluation.root),
            ..self.input.clone()
        };
        let cwd = input.cwd.clone();
        let (scan, _) = tokio::task::spawn_blocking(move || scan_and_evaluate(&input))
            .await?
            .map_err(|error| scan_error(&cwd, error))?;
        Ok(scan)
    }
}

/// Scans the folder `args` names with a chat's or this shell's environment
/// and evaluates it against the saved decisions, the chat's own decision
/// and `default_project_trust`.
async fn evaluate(paths: &RuntimePaths, args: &FolderArgs) -> Result<Evaluated> {
    let (cwd, chat) = match args.session {
        Some(id) => {
            let mut client = crate::exit::connect(paths).await?;
            let chat = get_session(&mut client, id).await?;
            let cwd = match &args.dir {
                Some(dir) => absolute(dir)?,
                None => PathBuf::from(chat.effective_cwd()),
            };
            (cwd, Some(chat))
        }
        None => {
            let cwd = folder_path(args.dir.clone())?;
            // The folder must exist before the daemon is asked about it.
            folder_root(&cwd)?;
            let chat = if args.shell_env {
                None
            } else {
                latest_chat(paths, &cwd).await?
            };
            (cwd, chat)
        }
    };
    let environment = match &chat {
        Some(chat) => match chat_environment(paths, chat) {
            Ok(environment) => Some(environment),
            // A chat the user named must be usable; the folder's latest chat
            // only offers a better environment than this shell's.
            Err(error) if args.session.is_some() => return Err(error),
            Err(error) => {
                eprintln!(
                    "Warning: the environment of chat {} cannot be read ({}); evaluating with this shell's environment.",
                    chat.id,
                    crate::terminal_safe(&error.to_string())
                );
                None
            }
        },
        None => None,
    };
    let input = Input {
        environment: environment
            .clone()
            .unwrap_or_else(|| std::env::vars_os().collect()),
        cwd,
        config: paths.config.clone(),
        state: paths.state.clone(),
        chat: environment.and(chat.map(|chat| chat.id)),
    };
    let (scan, evaluation) = {
        let input = input.clone();
        tokio::task::spawn_blocking(move || scan_and_evaluate(&input)).await?
    }
    .map_err(|error| scan_error(&input.cwd, error))?;
    Ok(Evaluated {
        scan,
        evaluation,
        chat: input.chat,
        input,
    })
}

/// It blocks: a scan may hash executables.
fn scan_and_evaluate(input: &Input) -> std::result::Result<(ProjectScan, Evaluation), ScanError> {
    let scan = trust::scan_directory(
        &ScanInput {
            cwd: &input.cwd,
            environment: &input.environment,
            config_dir: &input.config,
        },
        &IdentityCache::new(),
    )?;
    let snapshot = TrustStore::new(&input.state).snapshot();
    let grant = input.chat.and_then(|chat| snapshot.grant(chat).cloned());
    let evaluation = trust::evaluate(&scan, grant.as_ref(), &snapshot, policy(&input.config));
    Ok((scan, evaluation))
}

/// What a write may evict to stay within the store's limits: untrusted chat
/// decisions only while the settings file sets `default_project_trust` to
/// `ask` or `never`, or there is none. Under `always` a chat that lost one
/// would start the resources it refused, and a settings file that cannot be
/// read keeps them too, since a daemon may still apply the `always` it last
/// read.
fn eviction(config: &Path) -> Eviction {
    match SettingsStore::open(config).and_then(|store| store.load()) {
        Ok(snapshot) => Eviction::under(snapshot.settings.default_project_trust),
        Err(SettingsError::Missing) => Eviction::under(DefaultProjectTrust::Ask),
        Err(_) => Eviction::KeepGrants,
    }
}

/// `default_project_trust` as the settings file saves it; `ask` without a
/// readable file, as for a daemon that never read one.
fn policy(config: &Path) -> DefaultProjectTrust {
    SettingsStore::open(config)
        .and_then(|store| store.load())
        .map_or(DefaultProjectTrust::Ask, |snapshot| {
            snapshot.settings.default_project_trust
        })
}

/// The chat's captured environment as its tools see it. A chat without a
/// snapshot has none, as in the daemon.
fn chat_environment(paths: &RuntimePaths, chat: &Session) -> Result<Vec<(OsString, OsString)>> {
    let environment = match chat.environment {
        Some(id) => EnvironmentStore::open(&paths.state)?.load(id)?,
        None => Vec::new(),
    };
    Ok(trust::tool_environment(environment, chat.id, paths))
}

/// The most recent chat in `cwd`, found by the running daemon; `None`
/// without a daemon.
async fn latest_chat(paths: &RuntimePaths, cwd: &Path) -> Result<Option<Session>> {
    let mut client = match Client::connect(paths).await {
        Ok(client) => client,
        Err(error) if crate::exit::is_no_daemon(&error) => return Ok(None),
        Err(error) => return Err(crate::exit::connect_error(paths, error)),
    };
    Ok(turn::newest_chat(&mut client, cwd).await?)
}

async fn get_session(client: &mut Client, session_id: SessionId) -> Result<Session> {
    match turn::request(client, ClientAction::GetSession { session_id }).await {
        Ok(ServerResult::Session(session)) => Ok(session),
        Ok(_) => Err("daemon returned the wrong session response".into()),
        Err(RuntimeError::Remote(error)) if error.code == ErrorCode::NotFound => {
            Err(CliExit::new(ExitCode::NotFound, format!("unknown chat {session_id}")).into())
        }
        Err(error) => Err(error.into()),
    }
}

/// `dir`, or this process's working directory, as an absolute path.
fn folder_path(dir: Option<PathBuf>) -> Result<PathBuf> {
    match dir {
        Some(dir) => absolute(&dir),
        None => crate::process_cwd(),
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        crate::process_cwd()?.join(path)
    })
}

/// The canonical folder decisions for `cwd` are saved under.
fn folder_root(cwd: &Path) -> Result<String> {
    let root = trust::discovery_root(cwd).map_err(|error| scan_error(cwd, error))?;
    Ok(root
        .into_os_string()
        .into_string()
        .expect("a discovery root is UTF-8"))
}

/// The folder whose decision `revoke` removes, or with `parent` whose
/// nearest decision above it: the canonical folder `dir` names. A folder
/// that cannot be opened, such as one moved or deleted since its decision
/// was saved, is looked up by the path through its nearest folder that can
/// be, and then by `dir` itself with `.` and `..` resolved by name, so the
/// path `quip trust list` printed removes its record. The first of these
/// with a decision to remove is used, or the first when none has one.
async fn revoke_root(paths: &RuntimePaths, dir: &Path, parent: bool) -> Result<String> {
    let candidates = match trust::discovery_root(dir) {
        Ok(root) => {
            return Ok(root
                .into_os_string()
                .into_string()
                .expect("a discovery root is UTF-8"));
        }
        Err(ScanError::Unreadable(_)) => {
            let dir = lexical(dir);
            let mut candidates: Vec<String> = through_nearest_folder(&dir)
                .into_iter()
                .chain(dir.to_str().map(str::to_owned))
                .collect();
            candidates.dedup();
            candidates
        }
        Err(error) => return Err(scan_error(dir, error)),
    };
    let Some(first) = candidates.first().cloned() else {
        return Err(scan_error(dir, ScanError::NotUtf8));
    };
    let store = TrustStore::new(&paths.state);
    let snapshot = tokio::task::spawn_blocking(move || store.snapshot()).await?;
    let file = &snapshot.file;
    Ok(candidates
        .into_iter()
        .find(|candidate| {
            if parent {
                file.nearest_explicit_ancestor(candidate).is_some()
            } else {
                file.records.contains_key(candidate)
            }
        })
        .unwrap_or(first))
}

/// `path`, which is absolute, with `.` and `..` resolved by name.
fn lexical(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// `path` through the canonical form of its nearest folder that can be
/// opened, with the rest as written.
fn through_nearest_folder(path: &Path) -> Option<String> {
    path.ancestors().skip(1).find_map(|folder| {
        let canonical = trust::discovery_root(folder).ok()?;
        let rest = path.strip_prefix(folder).ok()?;
        canonical.join(rest).into_os_string().into_string().ok()
    })
}

fn scan_error(cwd: &Path, error: ScanError) -> Box<dyn Error> {
    let shown = crate::terminal_safe(&cwd.display().to_string());
    match error {
        ScanError::Unreadable(kind) => CliExit::new(
            if kind == std::io::ErrorKind::NotFound {
                ExitCode::NotFound
            } else {
                ExitCode::Error
            },
            format!("cannot open the folder {shown}: {kind}"),
        )
        .into(),
        ScanError::NotUtf8 => {
            CliExit::new(ExitCode::Error, format!("{shown} is not a UTF-8 path")).into()
        }
        ScanError::Relative => CliExit::new(ExitCode::Error, error.to_string()).into(),
    }
}

/// The CLI writes without the journal, so every grant counts as a live
/// chat's: none is removed as stale here.
fn unknown(_: SessionId) -> ChatPresence {
    ChatPresence::Unknown
}

fn save_choice(
    store: &TrustStore,
    choice: FolderChoice<'_>,
    eviction: Eviction,
) -> std::result::Result<FolderOutcome, TrustError> {
    trust::save_folder_choice(store, choice, Decider::Cli, &unknown, eviction)
}

/// Runs a store write on a blocking thread, under the store's lock.
async fn store_write<T, W>(paths: &RuntimePaths, write: W) -> Result<T>
where
    T: Send + 'static,
    W: FnOnce(&TrustStore) -> std::result::Result<T, TrustError> + Send + 'static,
{
    let store = TrustStore::new(&paths.state);
    tokio::task::spawn_blocking(move || write(&store))
        .await?
        .map_err(trust_error)
}

/// Runs a store write that may have to evict, as [`store_write`] does, with
/// what it may evict under the settings file's `default_project_trust`,
/// read on the blocking thread just before the write takes the lock.
async fn save<T, W>(paths: &RuntimePaths, write: W) -> Result<T>
where
    T: Send + 'static,
    W: FnOnce(&TrustStore, Eviction) -> std::result::Result<T, TrustError> + Send + 'static,
{
    let config = paths.config.clone();
    store_write(paths, move |store| write(store, eviction(&config))).await
}

fn trust_error(error: TrustError) -> Box<dyn Error> {
    let code = match &error {
        TrustError::NoDecision(_) => ExitCode::NotFound,
        TrustError::TooMany
        | TrustError::StoreInvalid(_)
        | TrustError::StoreFull
        | TrustError::Unsavable(_) => ExitCode::Blocked,
        TrustError::Conflict
        | TrustError::Child
        | TrustError::NoParent(_)
        | TrustError::OtherChat
        | TrustError::Io(_) => ExitCode::Error,
    };
    CliExit::new(code, error.to_string()).into()
}

fn outcome_json(outcome: &FolderOutcome) -> Value {
    let mut value = json!({
        "revision": outcome.revision,
        "derived_records_stopped": outcome.derived_stopped,
    });
    if !outcome.saved.is_empty() {
        value["saved"] = outcome
            .saved
            .iter()
            .map(|(path, record)| record_json(path, record))
            .collect();
    }
    if let Some((path, record)) = &outcome.removed {
        value["removed"] = record_json(path, record);
    }
    value
}

fn record_json(path: &str, record: &Record) -> Value {
    json!({
        "path": path,
        "trusted": record.trusted,
        "decided_by": record.decided_by,
        "approved_resources": record.approved.as_ref().map_or(0, |approved| approved.entries.len()),
        "decided_at_ms": record.decided_at_ms,
    })
}

fn grant_json(
    session_id: SessionId,
    grant: &trust::Grant,
    archived: Option<Option<bool>>,
) -> Value {
    let mut value = json!({
        "session_id": session_id,
        "root": grant.root,
        "trusted": grant.trusted,
        "approved_resources": grant.approved.as_ref().map_or(0, |approved| approved.entries.len()),
        "decided_at_ms": grant.decided_at_ms,
    });
    if let Some(archived) = archived {
        value["archived"] = json!(archived);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ChangedPart, ProjectResourceInfo};

    #[test]
    fn a_missing_folder_is_named_with_dots_resolved_by_name() {
        assert_eq!(lexical(Path::new("/a/./b/../c/")), Path::new("/a/c"));
        assert_eq!(lexical(Path::new("/a/../../b")), Path::new("/b"));
        let folder = tempfile::tempdir().unwrap();
        let canonical = trust::discovery_root(folder.path()).unwrap();
        assert_eq!(
            through_nearest_folder(&folder.path().join("gone/deeper")),
            Some(canonical.join("gone/deeper").to_str().unwrap().to_owned())
        );
    }

    #[tokio::test]
    async fn saves_keep_untrusted_chat_decisions_under_always_or_unreadable_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        // What a write that may have to evict is given.
        let mode = || save(&paths, |_, eviction| Ok(eviction));
        // No settings file means the defaults, `ask`.
        assert_eq!(mode().await.unwrap(), Eviction::UntrustedGrants);
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut saved = store.initialize(quip_runtime::Settings::default()).unwrap();
        for (policy, expected) in [
            (DefaultProjectTrust::Always, Eviction::KeepGrants),
            (DefaultProjectTrust::Never, Eviction::UntrustedGrants),
            (DefaultProjectTrust::Ask, Eviction::UntrustedGrants),
        ] {
            let mut settings = saved.settings.clone();
            settings.default_project_trust = policy;
            saved = store.update(&saved.stamp, settings).unwrap();
            assert_eq!(mode().await.unwrap(), expected, "{policy:?}");
        }
        // A daemon may still apply the `always` it last read.
        std::fs::write(paths.config.join("settings.toml"), "[unclosed").unwrap();
        assert!(store.load().is_err());
        assert_eq!(mode().await.unwrap(), Eviction::KeepGrants);
    }

    #[test]
    fn resource_lines_name_the_state_kind_and_definition_or_reason() {
        let info = |kind, name: &str, state| ProjectResourceInfo {
            id: format!("mcp/{name}"),
            kind,
            name: name.into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh --stdio".into(),
            state,
            admitted: false,
        };
        assert_eq!(
            resource_line(&info(
                ProjectResourceKind::McpStdio,
                "notes",
                ResourceTrustState::New
            )),
            "new      MCP server notes: ./server.sh --stdio"
        );
        assert_eq!(
            resource_line(&info(
                ProjectResourceKind::Extension,
                "lint",
                ResourceTrustState::Changed {
                    parts: vec![ChangedPart::Executable]
                }
            )),
            "changed  extension lint: ./server.sh --stdio"
        );
        assert_eq!(
            resource_line(&info(
                ProjectResourceKind::McpHttp,
                "docs\u{1b}",
                ResourceTrustState::Invalid {
                    reason: "define authenticated servers in ~/.quip/settings.toml".into()
                }
            )),
            "invalid  MCP server docs\\u{1b}: define authenticated servers in ~/.quip/settings.toml"
        );
    }
}
