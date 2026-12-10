//! Release updates for a crates.io install, as Codex does them: a cached,
//! daily check of the sparse index, and a question before the next
//! interactive chat when a newer release is out. Git installs keep the
//! source updater in `source_update`; nothing here runs for them.

mod cache;
mod index;
mod install;

use crate::cargo_install::{self, CargoInstall, Origin, PACKAGE};
use cache::Store;
use quip_runtime::{RuntimePaths, SettingsError, settings::SettingsStore};
use quip_tui::update_prompt::{self, Choice, Offer};
use semver::Version;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

/// Set by **Update now** on the process it re-executes, which then never asks.
const UPDATED_FROM: &str = "QUIP_UPDATED_FROM";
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

/// Classify the running executable from its Cargo root's tracker.
fn detect(executable: &Path, current: &Version) -> io::Result<Option<Install>> {
    // macOS reports the path as invoked and Linux the resolved file. Resolve
    // both: a launcher symlinked into the service's generation store has no
    // tracker beside it, so it is not a crates.io install.
    let launcher = executable.canonicalize()?;
    let Some(root) = launcher
        .ends_with("bin/quip")
        .then(|| launcher.parent().and_then(Path::parent))
        .flatten()
    else {
        return Ok(None);
    };
    let Some(tracked) = cargo_install::quip_owner(root)? else {
        return Ok(None);
    };
    // Another version in the tracker is a development build copied over the
    // launcher, or a launcher replaced while this process ran.
    if tracked.name != PACKAGE
        || Origin::of(&tracked.source) != Origin::CratesIo
        || Version::parse(&tracked.version).ok().as_ref() != Some(current)
    {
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
    /// `false` after **Update now** re-executed this process.
    prompt: bool,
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
    Some(Launch {
        store,
        install,
        prompt: environment(UPDATED_FROM).is_none(),
    })
}

/// Run before an interactive chat opens, after the Git updater's launch
/// hook. It cannot fail: an error or a panic here opens the chat.
pub(crate) async fn before_chat(paths: &RuntimePaths) {
    let paths = paths.clone();
    if let Ok(Some(code)) = tokio::spawn(async move { launch(&paths).await }).await {
        std::process::exit(code);
    }
}

/// `Some(code)` when Quip should exit instead of opening the chat. A
/// successful update re-executes and does not return.
async fn launch(paths: &RuntimePaths) -> Option<i32> {
    let current = running_version()?;
    let executable = std::env::current_exe().ok()?;
    let launch = gate(paths, &|name| std::env::var_os(name), &executable, &current)?;
    let cache = launch.store.load();
    if cache.due(quip_runtime::now_ms()) {
        spawn_refresh(launch.store.clone(), paths.state.clone(), index::CRATES_IO);
    }
    if !launch.prompt {
        return None;
    }
    let latest = cache.offer(&current)?;
    let offer = Offer {
        current: current.to_string(),
        latest: latest.to_string(),
        command: format!("cargo install --locked {PACKAGE}@{latest}"),
        page: format!("https://crates.io/crates/{PACKAGE}/{latest}"),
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
            install::interactive(paths, &launch.store, &launch.install, &current, &latest).await
        }
    }
}

/// The check runs on its own thread and runtime, which the process never
/// joins: quitting must not wait for a slow DNS lookup or the request.
fn spawn_refresh(
    store: Store,
    state: PathBuf,
    endpoint: index::Endpoint<'static>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("quip-release-check".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let _ = runtime.block_on(refresh(&store, &endpoint, index::probe_rustc(&state)));
            runtime.shutdown_background();
        })
        .ok()
}

/// Fetch the index entry once, unless another process is fetching or just
/// did. The attempt is recorded before the request, so a launch that exits
/// mid-request does not make the next one retry at once. Returns whether
/// this call made the request.
async fn refresh(
    store: &Store,
    endpoint: &index::Endpoint<'_>,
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
/// release without asking, whatever was skipped. `None` for any other
/// install, or a state directory no daemon has bound, so the caller keeps
/// its Git and queue behaviour.
pub(crate) async fn update_command(
    paths: &RuntimePaths,
) -> Option<Result<(), Box<dyn std::error::Error>>> {
    let current = running_version()?;
    let install = detect(&std::env::current_exe().ok()?, &current).ok()??;
    let store = Store::open(&paths.state)?;
    Some(install::command(paths, &store, &install, &current).await)
}

#[cfg(test)]
mod tests;
