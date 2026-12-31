//! Release updates for a crates.io install, as Codex does them: a cached,
//! daily check of the sparse index, and a question before the next
//! interactive chat when a newer release is out. Git installs keep the
//! source updater in `source_update`; nothing here runs for them.

mod cache;
mod index;
mod install;

use crate::cargo_install::{self, CargoInstall, PACKAGE};
use cache::Store;
use quip_runtime::{RuntimePaths, SettingsError, settings::SettingsStore};
use quip_tui::update_prompt::{self, Choice, Offer};
use semver::Version;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

const OPT_OUT: &str = "QUIP_NO_UPDATE_CHECK";

/// A crates.io install of the running version whose launcher this user can
/// replace.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Install {
    root: PathBuf,
    launcher: PathBuf,
    cargo: CargoInstall,
}

fn running_version() -> Option<Version> {
    Version::parse(env!("CARGO_PKG_VERSION")).ok()
}

pub(crate) fn is_release(executable: &Path) -> bool {
    running_version().is_some_and(|version| matches!(detect(executable, &version), Ok(Some(_))))
}

/// Classify the running executable from its Cargo root's tracker.
fn detect(executable: &Path, current: &Version) -> io::Result<Option<Install>> {
    // macOS reports the path as invoked and Linux the resolved file. Resolve
    // both: a launcher symlinked into the service's generation store has no
    // tracker beside it, so it is not a crates.io install.
    let launcher = executable.canonicalize()?;
    let Some(root) = cargo_install::root_of(&launcher) else {
        return Ok(None);
    };
    let Some(tracked) = cargo_install::quip_owner(root)? else {
        return Ok(None);
    };
    // Another version in the tracker is a development build copied over the
    // launcher, or a launcher replaced while this process ran.
    if !tracked.is_crates_io_release(current) {
        return Ok(None);
    }
    // A root that needs sudo would only produce a failing update.
    if rustix::fs::access(root.join("bin"), rustix::fs::Access::WRITE_OK).is_err() {
        return Ok(None);
    }
    Ok(Some(Install {
        root: root.to_owned(),
        cargo: tracked.install,
        launcher,
    }))
}

/// A variable that is set, non-empty, and not `0` or `false`.
fn enabled_by(value: Option<OsString>) -> bool {
    value.is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// The `auto_update` setting. A missing settings file means the default, on;
/// one that cannot be read turns checks off.
fn setting_enabled(paths: &RuntimePaths) -> bool {
    match SettingsStore::open(&paths.config).and_then(|store| store.load()) {
        Ok(snapshot) => snapshot.settings.auto_update,
        Err(SettingsError::Missing) => true,
        Err(_) => false,
    }
}

/// What an interactive launch may do.
#[derive(Debug)]
struct Launch {
    store: Store,
    install: Install,
}

/// Each input is read only when the cheaper ones before it allow a check.
fn gate(
    paths: &RuntimePaths,
    environment: &dyn Fn(&str) -> Option<OsString>,
    executable: &Path,
    current: &Version,
) -> Option<Launch> {
    if enabled_by(environment(OPT_OUT)) || enabled_by(environment("CI")) {
        return None;
    }
    let store = Store::open(&paths.state)?;
    let install = detect(executable, current).ok()??;
    if !setting_enabled(paths) {
        return None;
    }
    Some(Launch { store, install })
}

/// Run before an interactive chat opens, after the Git updater's launch
/// hook. `updated` is set when **Update now** re-executed this process,
/// which then checks but does not ask. `Some(code)` when the process must
/// exit with `code` instead of opening the chat. It cannot fail: an error or
/// a panic here opens the chat.
pub(crate) async fn before_chat(paths: &RuntimePaths, updated: bool) -> Option<i32> {
    let paths = paths.clone();
    tokio::spawn(async move { launch(&paths, updated).await })
        .await
        .ok()
        .flatten()
}

/// `Some(code)` when Quip should exit instead of opening the chat. A
/// successful update re-executes and does not return.
async fn launch(paths: &RuntimePaths, updated: bool) -> Option<i32> {
    let current = running_version()?;
    let executable = std::env::current_exe().ok()?;
    let launch = gate(paths, &|name| std::env::var_os(name), &executable, &current)?;
    let cache = launch.store.load();
    if cache.due(quip_runtime::now_ms()) {
        spawn_refresh(
            launch.store.clone(),
            index::CRATES_IO,
            index::probe_rustc(paths.state.clone()),
        );
    }
    if updated {
        return None;
    }
    let latest = cache.offer(&current)?;
    let offer = Offer {
        current: current.to_string(),
        latest: latest.to_string(),
        command: format!("cargo install --locked {PACKAGE}@{latest}"),
        // Every crates.io release is mirrored by a GitHub release with the
        // changelog section as its notes (docs/releasing.md), so link there.
        page: format!("https://github.com/sam0x17/quip/releases/tag/v{latest}"),
    };
    match update_prompt::ask(&offer).await.ok()? {
        Choice::NotNow => None,
        Choice::Skip => {
            let _ = launch
                .store
                .update(|cache| cache.skipped = Some(latest.to_string()));
            None
        }
        Choice::Quit => Some(130),
        Choice::UpdateNow => {
            let request = install::Request {
                paths,
                store: &launch.store,
                install: &launch.install,
                current: &current,
                endpoint: index::CRATES_IO,
            };
            install::interactive(&request, &latest).await
        }
    }
}

/// Run `task` on its own thread and current-thread runtime, which the
/// process never joins. `reqwest` resolves names with `getaddrinfo` on a
/// blocking thread that no timeout cancels, and dropping a runtime waits
/// for its blocking threads, so a request on the chat's runtime could hold
/// up quitting on a network with slow DNS.
fn detached<T: Send + 'static>(
    name: &str,
    task: impl Future<Output = T> + Send + 'static,
) -> io::Result<std::thread::JoinHandle<Option<T>>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let output = runtime.block_on(task);
            runtime.shutdown_background();
            Some(output)
        })
}

/// The daily check, on a detached thread: quitting must not wait for a
/// slow DNS lookup or the request.
fn spawn_refresh(
    store: Store,
    endpoint: index::Endpoint,
    rustc: impl Future<Output = Option<String>> + Send + 'static,
) -> Option<std::thread::JoinHandle<Option<io::Result<bool>>>> {
    detached("quip-release-check", async move {
        refresh(&store, &endpoint, rustc).await
    })
    .ok()
}

/// One index request on a detached thread, awaited from the caller's
/// runtime, so a slow DNS lookup cannot hold up its exit either.
async fn fetch_detached(
    endpoint: index::Endpoint,
    etag: Option<String>,
) -> Result<index::Answer, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    detached("quip-release-confirm", async move {
        let _ = sender.send(index::fetch(&endpoint, etag.as_deref()).await);
    })
    .map_err(|_| "could not start the index request".to_owned())?;
    receiver
        .await
        .unwrap_or_else(|_| Err("the index request failed".into()))
}

/// Fetch the index entry once, unless another process is fetching or just
/// did. The attempt is recorded before the request, so a launch that exits
/// mid-request does not make the next one retry at once. Returns whether
/// this call made the request.
async fn refresh(
    store: &Store,
    endpoint: &index::Endpoint,
    rustc: impl Future<Output = Option<String>>,
) -> io::Result<bool> {
    let Some(_refreshing) = store.try_refresh_lock()? else {
        return Ok(false);
    };
    let now = quip_runtime::now_ms();
    let mut claimed = false;
    let cache = store.update(|cache| {
        if cache.due(now) {
            cache.attempted_at_ms = Some(now);
            claimed = true;
        }
    })?;
    if !claimed {
        return Ok(false);
    }
    let (answer, rustc) = tokio::join!(index::fetch(endpoint, cache.etag.as_deref()), rustc);
    store.update(|cache| {
        cache.record(answer, quip_runtime::now_ms());
        cache.rustc = rustc;
    })?;
    Ok(true)
}

/// `quip update` on a crates.io install: check now and install the newest
/// release without asking, whatever was skipped. Progress goes to stderr
/// and the result to stdout as JSON. `None` for any other install, or a
/// state directory no daemon has bound, so the caller keeps its Git and
/// queue behaviour. Returns whether the user service switched
/// to the installed release and the command's JSON result.
pub(crate) async fn update_command(
    paths: &RuntimePaths,
    progress: &crate::update_cli::progress::Progress,
) -> Option<Result<(bool, String), Box<dyn std::error::Error>>> {
    let current = running_version()?;
    let install = detect(&std::env::current_exe().ok()?, &current).ok()??;
    let store = Store::open(&paths.state)?;
    let request = install::Request {
        paths,
        store: &store,
        install: &install,
        current: &current,
        endpoint: index::CRATES_IO,
    };
    Some(
        install::command(&request, progress)
            .await
            .and_then(|done| Ok((done.switched(), done.json()?))),
    )
}

#[cfg(test)]
mod tests;
