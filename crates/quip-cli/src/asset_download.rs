use indicatif::{HumanBytes, ProgressBar, ProgressDrawTarget, ProgressStyle};
use quip_models::download::{
    ArtifactManifest, DownloadCancellation, DownloadError, DownloadOptions, DownloadProgress,
    Downloader,
};
use std::{
    fs::{DirBuilder, File},
    io::{self, IsTerminal},
    os::unix::fs::DirBuilderExt,
    path::{Component, Path},
    time::{Duration, Instant},
};

pub(crate) async fn run(
    manifest: &ArtifactManifest,
    destination: &Path,
    label: &str,
) -> Result<(), DownloadError> {
    let downloader = Downloader::new(DownloadOptions::default())?;
    create_destination(destination)?;
    eprintln!(
        "Preparing {} ({})",
        label,
        HumanBytes(manifest.total_bytes())
    );

    let token = DownloadCancellation::new();
    let mut display = ProgressDisplay::new(manifest.total_bytes());
    let result = {
        let operation = downloader.download(manifest, destination, &token, |progress| {
            display.update(progress);
        });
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
    };
    display.finish(result.is_ok());
    result.map(|_| ())
}

fn create_destination(path: &Path) -> Result<(), DownloadError> {
    if path.as_os_str().is_empty() || path.components().any(|part| part == Component::ParentDir) {
        return Err(DownloadError::UnsafeDestination(
            "expected a nonempty directory path without parent traversal",
        ));
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            File::open(parent)?.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

const LOG_INTERVAL: Duration = Duration::from_secs(10);

struct ProgressDisplay {
    bar: Option<ProgressBar>,
    latest: Option<DownloadProgress>,
    last_line: Option<(Instant, usize)>,
}

impl ProgressDisplay {
    fn new(total_bytes: u64) -> Self {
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

    fn update(&mut self, progress: DownloadProgress) {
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

    fn finish(self, success: bool) {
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
        create_destination(&destination).unwrap();
        assert_eq!(
            destination.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
        let existing = destination.join("existing-artifact");
        std::fs::write(&existing, b"cached data").unwrap();
        create_destination(&destination).unwrap();
        assert_eq!(std::fs::read(&existing).unwrap(), b"cached data");
    }
}
