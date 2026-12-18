//! Render live status locally. Never send terminal controls or a backlog
//! of spinner frames to an observer that arrives partway through a build.
use super::timing::{self, BuildKind};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use quip_runtime::RuntimePaths;
use std::{
    fmt,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Checking,
    Building(Duration),
    Installing,
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Activity {
    pub phase: Phase,
    pub start: Instant,
}

impl Activity {
    // Include elapsed time so observers need neither a shared wall clock
    // nor access to the owner's timing file.
    pub fn encode(self) -> [u8; 17] {
        let mut data = [0; 17];
        data[0] = match self.phase {
            Phase::Checking => 1,
            Phase::Building(total) => {
                data[9..].copy_from_slice(&(total.as_millis().max(1) as u64).to_be_bytes());
                2
            }
            Phase::Installing => 3,
            Phase::Waiting => 4,
        };
        data[1..9].copy_from_slice(&(self.start.elapsed().as_millis() as u64).to_be_bytes());
        data
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() != 17 {
            return None;
        }
        let elapsed = Duration::from_millis(u64::from_be_bytes(data[1..9].try_into().ok()?));
        let estimate = u64::from_be_bytes(data[9..].try_into().ok()?);
        let phase = match (data[0], estimate) {
            (1, 0) => Phase::Checking,
            (2, 1..=86_400_000) => Phase::Building(Duration::from_millis(estimate)),
            (3, 0) => Phase::Installing,
            (4, 0) => Phase::Waiting,
            _ => return None,
        };
        Some(Self {
            phase,
            start: Instant::now().checked_sub(elapsed)?,
        })
    }
}

fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn status(phase: Phase, elapsed: Duration) -> String {
    let spent = clock(elapsed.as_secs());
    let total = match phase {
        Phase::Checking => return format!("Checking for updates · {spent}"),
        Phase::Installing => return format!("Installing Quip · {spent}"),
        Phase::Waiting => return format!("Waiting for active turns and background jobs · {spent}"),
        Phase::Building(total) => total,
    };
    if elapsed >= total {
        return format!("Building Quip · {spent} elapsed · beyond estimate");
    }
    let left = total - elapsed;
    let eta = clock(left.as_secs() + u64::from(left.subsec_nanos() != 0));
    let filled = (elapsed.as_nanos() * 16 / total.as_nanos()) as usize;
    let bar = format!("{}{}", "━".repeat(filled), "─".repeat(16 - filled));
    format!("Building Quip  [{bar}]  {spent} elapsed · ETA ~{eta}")
}

#[derive(Default)]
pub(super) struct Display {
    bar: Option<ProgressBar>,
    activity: Option<Activity>,
    partial: bool,
}

impl Display {
    pub fn set(&mut self, activity: Option<Activity>) {
        self.activity = activity;
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
        let Some(activity) = activity else { return };
        let target = ProgressDrawTarget::stderr_with_hz(10);
        if self.partial || !io::stderr().is_terminal() || target.is_hidden() {
            return;
        }
        let style = ProgressStyle::with_template("{spinner:.cyan} {status}")
            .expect("update style")
            .with_key(
                "status",
                move |_: &ProgressState, out: &mut dyn fmt::Write| {
                    let _ = out.write_str(&status(activity.phase, activity.start.elapsed()));
                },
            );
        let bar = ProgressBar::with_draw_target(None, target).with_style(style);
        bar.tick();
        bar.enable_steady_tick(Duration::from_millis(100));
        self.bar = Some(bar);
    }

    /// Cargo can split one line across several reads. Never draw over a
    /// partial line, including a split UTF-8 sequence.
    pub fn write(&mut self, mut out: impl Write, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let was_partial = self.partial;
        self.partial = !bytes.ends_with(b"\n");
        if self.partial && !was_partial {
            self.set(self.activity);
        }
        if let Some(bar) = &self.bar {
            return bar.suspend(|| out.write_all(bytes));
        }
        out.write_all(bytes)?;
        if was_partial && !self.partial {
            self.set(self.activity);
        }
        Ok(())
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.set(None);
    }
}

/// Dropping the caller's future also clears its phase from every display.
#[must_use]
pub(crate) struct Active<'a>(&'a super::progress::Progress);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.show(None);
    }
}

impl super::progress::Progress {
    pub(crate) fn start(&self, phase: Phase) -> Active<'_> {
        self.show(Some(Activity {
            phase,
            start: Instant::now(),
        }));
        Active(self)
    }

    pub(crate) async fn during<T>(&self, phase: Phase, task: impl Future<Output = T>) -> T {
        let _active = self.start(phase);
        task.await
    }

    /// Only the caller knows when the candidate has passed verification.
    /// Measure the build separately from that check and the service wait.
    pub(crate) async fn build<T, E>(
        &self,
        paths: &RuntimePaths,
        kind: BuildKind,
        task: impl Future<Output = Result<T, E>>,
    ) -> Result<(T, Duration), E> {
        let total = timing::estimate(paths, kind);
        let start = Instant::now();
        let output = self.during(Phase::Building(total), task).await?;
        Ok((output, start.elapsed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_estimate_counts_down_and_then_yields_to_elapsed_time() {
        let build = Phase::Building(Duration::from_secs(600));
        let first = status(build, Duration::from_millis(80));
        assert!(first.contains("ETA ~10:00"));
        assert!(first.contains(&"─".repeat(16)));
        let half = status(build, Duration::from_secs(300));
        assert!(half.contains("ETA ~5:00"));
        assert!(half.contains(&"━".repeat(8)));
        for seconds in [600, 1001] {
            let text = status(build, Duration::from_secs(seconds));
            assert!(text.contains("beyond estimate"));
            assert!(!text.contains("ETA"));
            assert!(!text.contains('%'));
        }
    }

    #[test]
    fn split_cargo_lines_are_written_verbatim_before_redrawing() {
        let mut display = Display::default();
        let mut output = Vec::new();
        let bytes = "a file · done\n".as_bytes();
        display.write(&mut output, &bytes[..8]).unwrap();
        assert!(display.partial);
        display.write(&mut output, &[]).unwrap();
        assert!(display.partial);
        display.write(&mut output, &bytes[8..]).unwrap();
        assert!(!display.partial);
        assert_eq!(output, bytes);
    }

    #[test]
    fn the_owner_sends_timing_not_terminal_output() {
        for phase in [
            Phase::Checking,
            Phase::Waiting,
            Phase::Installing,
            Phase::Building(Duration::from_secs(580)),
        ] {
            let sent = Activity {
                phase,
                start: Instant::now() - Duration::from_secs(72),
            };
            let received = Activity::decode(&sent.encode()).unwrap();
            assert_eq!(received.phase, sent.phase);
            assert!(received.start.elapsed() >= Duration::from_secs(72));
        }
        assert!(Activity::decode(&[0; 17]).is_none());
        assert!(Activity::decode(&[2; 17]).is_none());
        assert!(Activity::decode(&[1; 10]).is_none());
    }
}
