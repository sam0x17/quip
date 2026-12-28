//! Keep the footer in sync with the local chat's checkout.

use quip_runtime::checkout::Sample;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Two matching reads leave time for the frame throttle inside half a second.
pub(super) const WATCH_INTERVAL: Duration = Duration::from_millis(200);

/// Follow the effective directory of the attached chat. The initial read is
/// part of attach. Subsequent reads run off the UI thread, even when idle.
#[derive(Default)]
pub(super) struct Watch {
    cwd: PathBuf,
    last: Sample,
    reading: Option<tokio::task::JoinHandle<Sample>>,
}

impl Watch {
    pub(super) fn reset(&mut self, cwd: &Path) -> Option<String> {
        // Dropping the old handle also discards any result still on its way,
        // even if the chat later moves back to the very same directory.
        *self = Self {
            cwd: cwd.to_owned(),
            last: Sample::initial(cwd),
            reading: None,
        };
        self.last.label().map(str::to_owned)
    }

    /// Take one sample. The run loop can select a key or an update at either
    /// await, so keep the one outstanding read here until it completes.
    pub(super) async fn refresh(
        &mut self,
        tick: &mut tokio::time::Interval,
        shown: &mut Option<String>,
    ) -> bool {
        if self.reading.is_none() {
            tick.tick().await;
            let cwd = self.cwd.clone();
            let last = self.last.clone();
            self.reading = Some(tokio::task::spawn_blocking(move || last.sample(&cwd)));
        }
        let result = self.reading.as_mut().expect("a branch read").await;
        self.reading = None;
        let Ok(next) = result else {
            return false;
        };
        // A transient missing or truncated HEAD during checkout must not
        // flash a blank or detached label. Unchanged labels need no frame.
        let changed = next.confirmed_by(&self.last) && shown.as_deref() != next.label();
        self.last = next;
        if changed {
            *shown = self.last.label().map(str::to_owned);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::Session;
    use std::fs;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A repository at `dir` whose `.git/HEAD` holds `head`.
    fn repository(dir: &Path, head: &str) {
        write(&dir.join(".git/HEAD"), head);
    }

    // Each new interval supplies one immediate tick, without sleeping or
    // measuring wall time. Drive the same read and redraw decision as run.
    async fn tick(app: &mut super::super::App) -> bool {
        let mut timer = tokio::time::interval(WATCH_INTERVAL);
        app.git_watch.refresh(&mut timer, &mut app.git_branch).await
    }

    #[tokio::test]
    async fn an_idle_checkout_change_needs_one_frame_and_no_input() {
        use super::super::schedule::THROTTLE;
        assert!(WATCH_INTERVAL * 2 + THROTTLE <= Duration::from_millis(500));
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/main\n");
        let mut app = super::super::tests::attached();
        let mut session = app.session.clone().unwrap();
        session.cwd = root.path().to_string_lossy().into_owned();
        app.update_session_metadata(session);
        assert!(!tick(&mut app).await);

        // An incomplete write followed by the same branch does not flicker.
        repository(root.path(), "");
        assert!(!tick(&mut app).await);
        repository(root.path(), "ref: refs/heads/main\n");
        assert!(!tick(&mut app).await);
        assert_eq!(app.git_branch.as_deref(), Some("main"));

        // Atomic replacement with a different branch of the same length.
        let dir = root.path().join(".git");
        write(&dir.join("HEAD.lock"), "ref: refs/heads/next\n");
        fs::rename(dir.join("HEAD.lock"), dir.join("HEAD")).unwrap();
        assert!(!tick(&mut app).await);
        assert_eq!(app.git_branch.as_deref(), Some("main"));
        assert!(tick(&mut app).await);
        let screen = super::super::tests::drawn_screen(&mut app, 200, 24);
        assert!(screen.contains(" (next) • A chat"), "{screen}");
        assert!(!tick(&mut app).await);
    }

    #[tokio::test]
    async fn a_new_commit_on_the_same_branch_updates_the_footer_once() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/main\n");
        let branch = root.path().join(".git/refs/heads/main");
        write(&branch, &"a".repeat(40));
        let mut app = super::super::tests::attached();
        let mut session = app.session.clone().unwrap();
        session.cwd = root.path().to_string_lossy().into_owned();
        app.update_session_metadata(session);
        assert_eq!(app.git_branch.as_deref(), Some("main • aaaaaaaa"));

        // A truncated ref during an update must not erase the commit.
        write(&branch, "1234");
        assert!(!tick(&mut app).await);
        write(&branch, &"b".repeat(40));
        assert!(!tick(&mut app).await);
        assert_eq!(app.git_branch.as_deref(), Some("main • aaaaaaaa"));
        assert!(tick(&mut app).await);
        let screen = super::super::tests::drawn_screen(&mut app, 200, 24);
        assert!(screen.contains(" (main • bbbbbbbb) • A chat"), "{screen}");
        assert!(!tick(&mut app).await);
    }

    #[tokio::test]
    async fn a_directory_override_discards_an_in_flight_read_and_follows_worktree_changes() {
        use futures_util::FutureExt;
        use quip_types::{EnvironmentSource, SessionBinding};
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let side = root.path().join("side");
        repository(&first, "ref: refs/heads/first\n");
        let mut app = super::super::tests::attached();
        let mut session = app.session.clone().unwrap();
        session.cwd = first.to_string_lossy().into_owned();
        app.update_session_metadata(session.clone());

        let (send, recv) = tokio::sync::oneshot::channel();
        app.git_watch.reading = Some(tokio::spawn(async move { recv.await.unwrap() }));
        assert!(tick(&mut app).now_or_never().is_none());
        assert!(app.git_watch.reading.is_some());
        session.binding = Some(SessionBinding {
            environment_revision: 2,
            environment_bound_at: 1,
            environment_source: EnvironmentSource::Refreshed,
            cwd_override: Some(side.to_string_lossy().into_owned()),
        });
        app.update_session_metadata(session);
        assert!(app.git_watch.reading.is_none());
        assert!(send.send(Sample::default().sample(&first)).is_ok());
        assert!(!tick(&mut app).await);
        assert_eq!(app.git_branch, None);

        write(&root.path().join("admin/HEAD"), "ref: refs/heads/side\n");
        write(&side.join(".git"), "gitdir: ../admin\n");
        assert!(!tick(&mut app).await);
        assert!(tick(&mut app).await);
        assert_eq!(app.git_branch.as_deref(), Some("side"));
        write(&root.path().join("other/HEAD"), "0123456789abcdef\n");
        write(&side.join(".git"), "gitdir: ../other\n");
        assert!(!tick(&mut app).await);
        assert!(tick(&mut app).await);
        assert_eq!(app.git_branch.as_deref(), Some("detached"));
        fs::remove_file(side.join(".git")).unwrap();
        assert!(!tick(&mut app).await);
        assert!(tick(&mut app).await);
        assert_eq!(app.git_branch, None);
    }

    #[test]
    fn the_footer_shows_a_detached_head_after_the_directory() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "0123456789abcdef0123456789abcdef01234567\n");
        let mut app = super::super::tests::attached();
        let session = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        app.update(super::super::Update::Attached {
            ephemeral: false,
            session: Box::new(Session {
                cwd: root.path().to_string_lossy().into_owned(),
                ..session
            }),
            branch,
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
        let screen = super::super::tests::drawn_screen(&mut app, 200, 24);
        let footer = screen
            .lines()
            .find(|line| line.contains(" (detached • 01234567)"))
            .unwrap_or_else(|| panic!("{screen}"));
        let name = root.path().file_name().unwrap().to_string_lossy();
        assert!(
            footer
                .trim_end()
                .ends_with(&format!("{name} (detached • 01234567) • A chat")),
            "{footer}"
        );
    }
}
