//! Session-scoped textual resources. Filesystem discovery runs outside the
//! journal worker and does not inherit the daemon's process environment.
use crate::{
    EnvironmentStore, RuntimePaths, SettingsError, SettingsStore,
    ephemeral::EphemeralChat,
    execution::{protocol, store_error},
    journal::JournalHandle,
    preparation,
};
use quip_tools::{native::Cancellation, resources::ProjectResources};
use quip_types::{compat, *};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub(crate) struct SessionResources {
    paths: RuntimePaths,
    /// Kept so `prompt_paths` reads reuse the last parse. A store that could
    /// not be opened at startup is opened again on each query.
    settings: Option<SettingsStore>,
    admission: Arc<Semaphore>,
}

impl SessionResources {
    pub fn new(paths: &RuntimePaths) -> Self {
        Self {
            paths: paths.clone(),
            settings: SettingsStore::open(&paths.config).ok(),
            admission: Arc::new(Semaphore::new(4)),
        }
    }

    pub async fn query(
        &self,
        journal: &JournalHandle,
        chat: Option<&Arc<EphemeralChat>>,
        id: SessionId,
        input: Option<String>,
    ) -> Result<ServerResult, ProtocolError> {
        let session = journal
            .call(move |store| store.get_session(id))
            .await
            .map_err(store_error)?;
        let paths = self.paths.clone();
        let settings = self.settings.clone();
        let environment = chat.map(|chat| chat.environment.clone());
        preparation::readonly(self.admission.clone(), &Cancellation::new(), move |_| {
            let environment = match (environment, session.environment) {
                (Some(environment), _) => environment,
                (None, Some(id)) => EnvironmentStore::open(&paths.state)
                    .and_then(|store| store.load(id))
                    .map_err(|e| e.to_string())?,
                (None, None) => Vec::new(),
            };
            let cwd = Path::new(session.effective_cwd());
            let roots = ResourceRoots::new(&environment);
            let store = settings.map_or_else(|| SettingsStore::open(&paths.config), Ok);
            let extra = match store.and_then(|store| store.load_cached()) {
                Ok(snapshot) => snapshot
                    .settings
                    .prompt_paths
                    .iter()
                    .map(|path| roots.expand(path))
                    .collect::<Vec<_>>(),
                Err(SettingsError::Missing) => Vec::new(),
                Err(error) => return Err(error.to_string()),
            };
            let resources =
                ProjectResources::load(cwd, &paths.config, roots.agent.as_deref(), &extra)
                    .map_err(|e| e.to_string())?;
            match input {
                Some(input) => resources
                    .expand(&input)
                    .map(ServerResult::ExpandedPrompt)
                    .map_err(|e| e.to_string()),
                None => Ok(ServerResult::SessionResources(resources.manifest())),
            }
        })
        .await
        .map_err(|reason| protocol(ErrorCode::InvalidRequest, reason))?
        .ok_or_else(|| protocol(ErrorCode::Busy, "resource lookup cancelled"))
    }
}

pub(crate) struct ResourceRoots {
    agent: Option<PathBuf>,
    home: Option<PathBuf>,
}

impl ResourceRoots {
    pub fn new(environment: &[(OsString, OsString)]) -> Self {
        let get = |name: &str| {
            environment
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_os_str())
                .filter(|v| !v.is_empty())
        };
        let home = get("HOME").map(PathBuf::from);
        let mut roots = Self { agent: None, home };
        roots.agent = get(compat::AGENT_DIR_VAR)
            .map(|path| roots.expand(Path::new(path)))
            .or_else(|| {
                roots
                    .home
                    .as_ref()
                    .map(|home| home.join(compat::HOME_AGENT_DIR))
            });
        roots
    }

    fn expand(&self, path: &Path) -> PathBuf {
        if let Some(home) = &self.home
            && let Ok(tail) = path.strip_prefix(OsStr::new("~"))
        {
            home.join(tail)
        } else {
            path.to_owned()
        }
    }

    /// The system prompt files and project instructions for one execution.
    pub fn prompt_resources(&self, cwd: &Path, config: &Path) -> Result<ProjectResources, String> {
        ProjectResources::load_instructions(cwd, config, self.agent.as_deref())
            .map_err(|e| e.to_string())
    }
}

// A `SYSTEM.md` or `APPEND_SYSTEM.md` may be as long as the custom prompt in settings.
const _: () = assert!(
    quip_tools::resources::MAX_SYSTEM_FILE_BYTES == crate::settings::MAX_SYSTEM_PROMPT_BYTES
);
