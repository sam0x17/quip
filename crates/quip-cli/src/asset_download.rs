use crate::model_cli::{model_name, platform_source};
use indicatif::{DecimalBytes, ProgressBar, ProgressDrawTarget, ProgressStyle};
use quip_models::{
    catalog::{CatalogEntry, PinnedArtifact},
    download::{
        ArtifactManifest, DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress,
        Downloader, SwarmPhase, SwarmProgress,
    },
    mirror::{
        self, Fallback, FetchError, FetchOptions, FetchSummary, FetchUpdate, NoticeDecision,
        SwarmNotice,
    },
};
use quip_runtime::settings::Settings;
use std::{
    fs::{self, DirBuilder, File},
    io::{self, IsTerminal},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

#[cfg(test)]
pub(crate) mod tests;

/// Download a manifest from its own URLs only. Lightpanda and other assets
/// that are not models use this; models use [`run_model_fetch`].
pub(crate) async fn run_cancellable(
    manifest: &ArtifactManifest,
    destination: &Path,
    label: &str,
    token: &DownloadCancellation,
) -> Result<(), DownloadError> {
    let downloader = Downloader::new(DownloadOptions::default())?;
    eprintln!(
        "Preparing {} ({}) in {}",
        label,
        DecimalBytes(manifest.total_bytes()),
        destination.display(),
    );

    let mut display = ProgressDisplay::new("Download", manifest.total_bytes());
    let result = downloader
        .download(manifest, destination, token, |progress| {
            display.update(progress);
        })
        .await;
    display.finish(result.is_ok());
    if token.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    result.map(|_| ())
}

/// A pinned model download, which may continue from the Pirate Face swarm.
pub(crate) struct ModelFetch<'a> {
    pub manifest: &'a ArtifactManifest,
    /// The catalog pin of the model on this platform; Pirate Face is asked
    /// for its repository first.
    pub source: &'a PinnedArtifact,
    pub destination: &'a Path,
    /// The model's name in messages.
    pub label: &'a str,
    /// `pirate_face_fallback` from the stored settings.
    pub fallback: bool,
}

impl<'a> ModelFetch<'a> {
    /// The fetch of `model` into `destination` that `settings` allow: from
    /// the model's pin on this platform, continuing from Pirate Face only
    /// when `pirate_face_fallback` is on. `quip model download`, `quip setup`
    /// and `/settings` staging all build their fetch here, from the settings
    /// they loaded when the download starts.
    pub(crate) fn for_settings(
        settings: &Settings,
        model: &'a CatalogEntry,
        manifest: &'a ArtifactManifest,
        destination: &'a Path,
    ) -> Self {
        Self {
            manifest,
            source: platform_source(model),
            destination,
            label: model_name(model),
            fallback: settings.pirate_face_fallback,
        }
    }
}

/// How long the CLI waits after the privacy notice on a terminal, so the user
/// can press Ctrl-C before Quip joins the swarm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Countdown {
    pub seconds: u64,
    pub tick: Duration,
}

pub(crate) const COUNTDOWN: Countdown = Countdown {
    seconds: 5,
    tick: Duration::from_secs(1),
};

/// The countdown after the privacy notice when stderr is a terminal, and
/// none without one, where nobody may be there to press Ctrl-C.
pub(crate) fn countdown_for(terminal: bool) -> Option<Countdown> {
    terminal.then_some(COUNTDOWN)
}

/// The countdown line shown after the notice, `left` seconds before the
/// swarm phase starts.
pub(crate) fn countdown_line(left: u64) -> String {
    format!("Starting in {left} s. Press Ctrl-C to cancel.")
}

/// Download a model with [`mirror::fetch_model`]: from Hugging Face, and from
/// the Pirate Face swarm when Hugging Face fails in a way that allows it and
/// the setting is on. Notices print on their own lines above the progress
/// bar. On a terminal the privacy notice is followed by a five-second
/// countdown that Ctrl-C (which cancels `token`) ends before any swarm
/// contact; without a terminal the notice is printed and the download goes
/// on at once.
pub(crate) async fn run_model_fetch(
    fetch: ModelFetch<'_>,
    token: &DownloadCancellation,
) -> Result<FetchSummary, FetchError> {
    let display = ProgressDisplay::new("Download", fetch.manifest.total_bytes());
    let countdown = countdown_for(io::stderr().is_terminal());
    fetch_through(&Route::Public, fetch, display, countdown, token).await
}

/// Where a model fetch finds Pirate Face and the swarm.
pub(crate) enum Route {
    /// `https://pirateface.co` and the public swarm.
    Public,
    #[cfg(test)]
    Loopback(quip_models::mirror::testing::LoopbackMirror),
}

/// [`run_model_fetch`] through `route`, showing `display`, with the
/// countdown a terminal gets, if any.
pub(crate) async fn fetch_through(
    route: &Route,
    fetch: ModelFetch<'_>,
    mut display: ProgressDisplay,
    countdown: Option<Countdown>,
    token: &DownloadCancellation,
) -> Result<FetchSummary, FetchError> {
    display.println(&format!(
        "Preparing {} ({}) in {}",
        fetch.label,
        DecimalBytes(fetch.manifest.total_bytes()),
        fetch.destination.display(),
    ));
    let display = Arc::new(Mutex::new(display));
    let gate = Arc::clone(&display);
    let fallback = if fetch.fallback {
        Fallback::On(move |notice: &SwarmNotice| {
            announce(Arc::clone(&gate), notice.to_string(), countdown)
        })
    } else {
        Fallback::Off
    };
    let options = FetchOptions::new(fetch.label, fallback);
    let updates = Arc::clone(&display);
    let on_update = move |update: FetchUpdate| {
        let mut display = updates.lock().unwrap_or_else(PoisonError::into_inner);
        match update {
            FetchUpdate::Progress(progress) => display.update(progress),
            FetchUpdate::Notice(notice) => display.println(&notice.to_string()),
        }
    };
    let result = fetch_on(route, &fetch, options, token, on_update).await;
    display
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .close(result.is_ok());
    if token.is_cancelled() {
        return Err(FetchError::Cancelled);
    }
    result
}

/// [`mirror::fetch_model`] for `fetch` through `route`, with `options`
/// built from `fetch` by the caller.
pub(crate) async fn fetch_on<G>(
    route: &Route,
    fetch: &ModelFetch<'_>,
    options: FetchOptions<G>,
    token: &DownloadCancellation,
    on_update: impl FnMut(FetchUpdate),
) -> Result<FetchSummary, FetchError>
where
    G: AsyncFnMut(&SwarmNotice) -> NoticeDecision,
{
    match route {
        Route::Public => {
            mirror::fetch_model(
                fetch.manifest,
                fetch.source,
                fetch.destination,
                options,
                token,
                on_update,
            )
            .await
        }
        #[cfg(test)]
        Route::Loopback(loopback) => {
            quip_models::mirror::testing::fetch_model_on(
                loopback,
                fetch.manifest,
                fetch.source,
                fetch.destination,
                options,
                token,
                on_update,
            )
            .await
        }
    }
}

/// The CLI's notice gate: print the notice, then count down on a terminal.
/// The fetch stops waiting for the gate as soon as its token is cancelled,
/// so Ctrl-C during the countdown ends the run before the swarm session
/// exists.
async fn announce(
    display: Arc<Mutex<ProgressDisplay>>,
    notice: String,
    countdown: Option<Countdown>,
) -> NoticeDecision {
    display
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .println(&notice);
    if let Some(countdown) = countdown {
        for left in (1..=countdown.seconds).rev() {
            display
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .status(&countdown_line(left));
            tokio::time::sleep(countdown.tick).await;
        }
    }
    NoticeDecision::Proceed
}

pub(crate) fn prepare_destination(path: &Path) -> Result<PathBuf, DownloadError> {
    if path.as_os_str().is_empty() || path.components().any(|part| part == Component::ParentDir) {
        return Err(DownloadError::UnsafeDestination(
            "expected a nonempty directory path without parent traversal",
        ));
    }
    let path: PathBuf = path.components().collect();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(DownloadError::UnsafeDestination(
            "download destination must be a private directory owned by the current user",
        ));
    }
    let path = fs::canonicalize(path)?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(path)
}

const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Where lines other than the bar go.
#[derive(Clone)]
pub(crate) enum Lines {
    Stderr,
    #[cfg(test)]
    Captured(Arc<Mutex<Vec<String>>>),
}

impl Lines {
    fn write(&self, line: &str) {
        match self {
            Self::Stderr => eprintln!("{line}"),
            #[cfg(test)]
            Self::Captured(lines) => lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.to_owned()),
        }
    }
}

pub(crate) struct ProgressDisplay {
    label: &'static str,
    bar: Option<ProgressBar>,
    lines: Lines,
    latest: Option<DownloadProgress>,
    last_line: Option<(Instant, usize)>,
    /// Log the next sample without a terminal whatever the interval says.
    log_next: bool,
}

/// Which source and swarm phase a sample comes from. Without a terminal a
/// sample from a new one is logged at once.
fn stage(progress: &DownloadProgress) -> u8 {
    match progress.swarm.map(|swarm| swarm.phase) {
        None => 0,
        Some(SwarmPhase::Checking) => 1,
        Some(SwarmPhase::LookingForPeers { .. }) => 2,
        Some(SwarmPhase::Downloading) => 3,
    }
}

impl ProgressDisplay {
    pub(crate) fn new(label: &'static str, total_bytes: u64) -> Self {
        let target = ProgressDrawTarget::stderr_with_hz(8);
        let bar = (io::stderr().is_terminal() && !target.is_hidden()).then(|| {
            let style = ProgressStyle::with_template("{wide_bar:.cyan/blue} {percent:>3}% {msg}")
                .expect("constant model download progress style")
                .progress_chars("━╸─");
            ProgressBar::with_draw_target(Some(total_bytes), target).with_style(style)
        });
        Self {
            label,
            bar,
            lines: Lines::Stderr,
            latest: None,
            last_line: None,
            log_next: false,
        }
    }

    /// A display without a bar that writes its lines to `lines`.
    #[cfg(test)]
    pub(crate) fn captured(label: &'static str, lines: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            label,
            bar: None,
            lines: Lines::Captured(lines),
            latest: None,
            last_line: None,
            log_next: false,
        }
    }

    pub(crate) fn update(&mut self, progress: DownloadProgress) {
        let previous = self.latest.replace(progress);
        if let Some(bar) = &self.bar {
            bar.set_message(progress_status(progress));
            bar.set_position(progress.available_bytes);
        } else {
            let now = Instant::now();
            let new_stage = previous.is_some_and(|previous| stage(&previous) != stage(&progress));
            if std::mem::take(&mut self.log_next)
                || new_stage
                || self
                    .last_line
                    .is_none_or(|(last, _)| now.duration_since(last) >= LOG_INTERVAL)
            {
                self.lines.write(&progress_line(self.label, progress));
                self.last_line = Some((now, progress.verified_files));
            }
        }
    }

    /// Print `text` on its own lines, above the bar on a terminal. Without a
    /// terminal the next progress sample is logged at once, so the log shows
    /// what followed the message.
    pub(crate) fn println(&mut self, text: &str) {
        for line in text.lines() {
            match &self.bar {
                Some(bar) => bar.println(line),
                None => self.lines.write(line),
            }
        }
        self.log_next = true;
    }

    /// Show `text` in place of the progress text until the next sample: the
    /// bar's message on a terminal, otherwise a line.
    pub(crate) fn status(&self, text: &str) {
        match &self.bar {
            Some(bar) => bar.set_message(text.to_owned()),
            None => self.lines.write(text),
        }
    }

    pub(crate) fn finish(mut self, success: bool) {
        self.close(success);
    }

    fn close(&mut self, success: bool) {
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        } else if success
            && let Some(progress) = self.latest
            && self
                .last_line
                .is_none_or(|(_, files)| files != progress.verified_files)
        {
            self.lines.write(&progress_line(self.label, progress));
            self.last_line = Some((Instant::now(), progress.verified_files));
        }
    }
}

pub(crate) fn progress_line(label: &str, progress: DownloadProgress) -> String {
    let (percent, detail) = progress_summary(progress);
    format!("{label} {percent:>3}% {detail}")
}

pub(crate) fn progress_summary(progress: DownloadProgress) -> (u8, String) {
    let available = progress.available_bytes.min(progress.total_bytes);
    let percent = if progress.total_bytes == 0 {
        u128::from(progress.verified_files == progress.total_files) * 100
    } else {
        u128::from(available) * 100 / u128::from(progress.total_bytes)
    };
    (percent as u8, progress_status(progress))
}

/// The progress text after the percentage. A swarm sample leads with what
/// the swarm is doing and how many peers and seeders are connected.
fn progress_status(progress: DownloadProgress) -> String {
    let rate = progress.bytes_per_second;
    let rate = if rate.is_finite() && rate > 0.0 {
        format!("{}/s", DecimalBytes(rate as u64))
    } else {
        "--/s".to_owned()
    };
    let eta = progress.eta.map_or_else(|| "--:--".to_owned(), format_eta);
    let files = format!("files {}/{}", progress.verified_files, progress.total_files);
    let transfer = format!(
        "{}/{}  {rate}  ETA {eta}  {files}",
        DecimalBytes(progress.available_bytes.min(progress.total_bytes)),
        DecimalBytes(progress.total_bytes),
    );
    let Some(swarm) = progress.swarm else {
        return transfer;
    };
    match swarm.phase {
        SwarmPhase::Checking => format!("Pirate Face: checking existing data  {files}"),
        SwarmPhase::LookingForPeers { remaining } => format!(
            "Pirate Face: looking for peers ({} left) · {} · listed seeders {}  {files}",
            format_eta(remaining),
            peer_counts(&swarm),
            swarm.listed_seeders,
        ),
        SwarmPhase::Downloading => format!("Pirate Face: {} · {transfer}", peer_counts(&swarm)),
    }
}

fn peer_counts(swarm: &SwarmProgress) -> String {
    let peers = match swarm.peers_live {
        1 => "1 peer".to_owned(),
        count => format!("{count} peers"),
    };
    let seeders = match swarm.seeders_live {
        1 => "1 seeder".to_owned(),
        count => format!("{count} seeders"),
    };
    format!("{peers}, {seeders}")
}

fn format_eta(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3600;
    let minutes = seconds / 60 % 60;
    let seconds = seconds % 60;
    if hours == 0 {
        format!("{minutes:02}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}
