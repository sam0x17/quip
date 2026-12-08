use indicatif::{HumanBytes, ProgressBar, ProgressDrawTarget, ProgressStyle};
use quip_models::download::{
    ArtifactManifest, DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress,
    Downloader,
};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, IsTerminal},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) async fn run(
    manifest: &ArtifactManifest,
    destination: &Path,
    label: &str,
) -> Result<(), DownloadError> {
    let token = DownloadCancellation::new();
    let operation = run_cancellable(manifest, destination, label, &token);
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => result,
        signal = tokio::signal::ctrl_c() => {
            token.cancel();
            // Let workers checkpoint the partial file before exiting.
            let _ = operation.await;
            signal.map_err(DownloadError::from).and(Err(DownloadError::Cancelled))
        }
    }
}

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
        HumanBytes(manifest.total_bytes()),
        destination.display(),
    );

    let mut display = ProgressDisplay::new(manifest.total_bytes());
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

pub(crate) struct ProgressDisplay {
    bar: Option<ProgressBar>,
    latest: Option<DownloadProgress>,
    last_line: Option<(Instant, usize)>,
}

impl ProgressDisplay {
    pub(crate) fn new(total_bytes: u64) -> Self {
        let target = ProgressDrawTarget::stderr_with_hz(8);
        let bar = (io::stderr().is_terminal() && !target.is_hidden()).then(|| {
            let style = ProgressStyle::with_template("{wide_bar:.cyan/blue} {percent:>3}% {msg}")
                .expect("constant model download progress style")
                .progress_chars("━╸─");
            ProgressBar::with_draw_target(Some(total_bytes), target).with_style(style)
        });
        Self {
            bar,
            latest: None,
            last_line: None,
        }
    }

    pub(crate) fn update(&mut self, progress: DownloadProgress) {
        self.latest = Some(progress);
        if let Some(bar) = &self.bar {
            bar.set_message(progress_status(progress));
            bar.set_position(progress.available_bytes);
        } else {
            let now = Instant::now();
            if self
                .last_line
                .is_none_or(|(last, _)| now.duration_since(last) >= LOG_INTERVAL)
            {
                eprintln!("{}", progress_line(progress));
                self.last_line = Some((now, progress.verified_files));
            }
        }
    }

    pub(crate) fn finish(self, success: bool) {
        if let Some(bar) = self.bar {
            bar.finish_and_clear();
        } else if success
            && let Some(progress) = self.latest
            && self
                .last_line
                .is_none_or(|(_, files)| files != progress.verified_files)
        {
            eprintln!("{}", progress_line(progress));
        }
    }
}

fn progress_line(progress: DownloadProgress) -> String {
    let available = progress.available_bytes.min(progress.total_bytes);
    let percent = if progress.total_bytes == 0 {
        u128::from(progress.verified_files == progress.total_files) * 100
    } else {
        u128::from(available) * 100 / u128::from(progress.total_bytes)
    };
    format!("Download {percent:>3}% {}", progress_status(progress))
}

fn progress_status(progress: DownloadProgress) -> String {
    let rate = progress.bytes_per_second;
    let rate = if rate.is_finite() && rate > 0.0 {
        format!("{}/s", HumanBytes(rate as u64))
    } else {
        "--/s".to_owned()
    };
    let eta = progress.eta.map_or_else(|| "--:--".to_owned(), format_eta);
    format!(
        "{}/{}  {rate}  ETA {eta}  files {}/{}",
        HumanBytes(progress.available_bytes.min(progress.total_bytes)),
        HumanBytes(progress.total_bytes),
        progress.verified_files,
        progress.total_files,
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn progress() -> DownloadProgress {
        DownloadProgress {
            total_bytes: u64::MAX,
            available_bytes: u64::MAX,
            verified_bytes: 0,
            transferred_bytes: 0,
            total_files: 1,
            verified_files: 0,
            bytes_per_second: f64::INFINITY,
            eta: None,
        }
    }

    #[test]
    fn progress_formats_large_byte_totals_and_unavailable_rate() {
        assert!(progress_line(progress()).starts_with("Download 100%"));
        assert!(progress_line(progress()).ends_with("--/s  ETA --:--  files 0/1"));
        assert_eq!(format_eta(Duration::from_secs(3661)), "1:01:01");
    }

    #[test]
    fn non_terminal_updates_keep_the_latest_sample_between_log_lines() {
        let mut display = ProgressDisplay {
            bar: None,
            latest: None,
            last_line: None,
        };
        display.update(progress());
        let last_line = display.last_line.unwrap();
        display.update(DownloadProgress {
            verified_files: 1,
            ..progress()
        });
        assert_eq!(display.last_line, Some(last_line));
        assert_eq!(display.latest.unwrap().verified_files, 1);
        display.finish(true);
    }

    #[test]
    fn opens_the_same_private_destination_without_discarding_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("model");
        prepare_destination(&destination).unwrap();
        assert_eq!(
            destination.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
        let existing = destination.join("existing-artifact");
        std::fs::write(&existing, b"cached data").unwrap();
        prepare_destination(&destination).unwrap();
        assert_eq!(std::fs::read(&existing).unwrap(), b"cached data");
    }
}
