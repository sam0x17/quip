//! Saving Ctrl+T's choice, as Pi saves `hideThinkingBlock`.

use crate::settings::Source;
use quip_runtime::RuntimePaths;
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};

/// How long quitting waits for a save still in progress.
const FINISH_TIMEOUT: Duration = Duration::from_secs(2);

/// Saves `appearance.hide_thinking` in the background, one save at a time and
/// the latest choice last. Like Pi's, a failed save is silent: the choice
/// still holds for this terminal. Without a settings file nothing is saved:
/// creating one would write every default, and from then on the daemon and
/// `quip doctor` would read them as configured.
#[derive(Default)]
pub(super) struct ThinkingSave {
    latest: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl ThinkingSave {
    pub(super) fn save(&mut self, source: Arc<dyn Source>, paths: RuntimePaths, hide: bool) {
        if let Some(latest) = &self.latest
            && !latest.is_closed()
        {
            latest.send_replace(hide);
            return;
        }
        let (latest, mut receiver) = watch::channel(hide);
        receiver.mark_changed();
        self.task = Some(tokio::spawn(async move {
            while receiver.changed().await.is_ok() {
                let hide = *receiver.borrow_and_update();
                let (source, paths) = (source.clone(), paths.clone());
                let Ok(Ok(snapshot)) =
                    tokio::task::spawn_blocking(move || source.open(&paths)).await
                else {
                    continue;
                };
                if !snapshot.session.exists() {
                    continue;
                }
                // Change only this field of the settings as saved now.
                let mut draft = snapshot.draft;
                if draft.appearance.hide_thinking != hide {
                    draft.appearance.hide_thinking = hide;
                    let _ = snapshot.session.save(Some(draft)).await;
                }
            }
        }));
        self.latest = Some(latest);
    }

    /// Lets a save in progress, and the latest choice, finish before quitting.
    pub(super) async fn finish(&mut self) {
        self.latest = None;
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(FINISH_TIMEOUT, task).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::App;
    use crate::settings::{Applied, Draft, SaveFuture, Session, Snapshot, Source};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use quip_runtime::RuntimePaths;
    use quip_types::Appearance;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    /// A settings file that holds one draft and records each save.
    struct Settings {
        saved: Mutex<Draft>,
        saves: Mutex<Vec<Draft>>,
        fail: bool,
        exists: bool,
    }

    struct Host(Arc<Settings>);

    impl Source for Host {
        fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
            Ok(Snapshot {
                draft: self.0.saved.lock().unwrap().clone(),
                models: Vec::new(),
                max_instances: None,
                instance_report: None,
                memory: None,
                hardware_probe: None,
                session: self.0.clone(),
            })
        }
    }

    impl Session for Settings {
        fn validate(&self, _draft: &Draft) -> Result<(), String> {
            Ok(())
        }

        fn exists(&self) -> bool {
            self.exists
        }

        fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
            Box::pin(async move {
                let draft = draft.expect("a draft");
                self.saves.lock().unwrap().push(draft.clone());
                if self.fail {
                    return Err("Settings changed elsewhere.".into());
                }
                *self.saved.lock().unwrap() = draft;
                Ok(Applied {
                    message: "Appearance saved.".into(),
                    profile: None,
                    retry: None,
                })
            })
        }
    }

    fn app(fail: bool) -> (App, Arc<Settings>) {
        with_file(fail, true)
    }

    fn with_file(fail: bool, exists: bool) -> (App, Arc<Settings>) {
        let settings = Arc::new(Settings {
            saved: Mutex::new(Draft {
                model_alias: Some("local-qwen4".into()),
                system_prompt: "Keep this prompt.".into(),
                appearance: Appearance {
                    hide_thinking: false,
                    expand_tool_output: true,
                    ..Appearance::default()
                },
                ..Draft::default()
            }),
            saves: Mutex::new(Vec::new()),
            fail,
            exists,
        });
        let mut app = App {
            paths: Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap()),
            settings_source: Some(Arc::new(Host(settings.clone()))),
            ..App::default()
        };
        app.apply_appearance(settings.saved.lock().unwrap().appearance);
        (app, settings)
    }

    fn toggle(app: &mut App) {
        let (actions, _receiver) = mpsc::channel(4);
        app.key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &actions,
        );
    }

    #[tokio::test]
    async fn ctrl_t_saves_only_whether_thinking_is_hidden_and_the_latest_choice_last() {
        let (mut app, settings) = app(false);
        for _ in 0..3 {
            toggle(&mut app);
        }
        assert!(!app.thinking);
        app.thinking_save.finish().await;
        let saves = settings.saves.lock().unwrap().clone();
        let expected = Draft {
            appearance: Appearance {
                hide_thinking: true,
                expand_tool_output: true,
                ..Appearance::default()
            },
            ..settings.saved.lock().unwrap().clone()
        };
        assert!(saves == [expected.clone()]);
        assert_eq!(expected.system_prompt, "Keep this prompt.");

        // A new terminal starts with the saved choice.
        let mut next = App::default();
        let snapshot = Host(settings.clone())
            .open(app.paths.as_ref().unwrap())
            .expect("the saved settings");
        next.apply_appearance(snapshot.draft.appearance);
        assert!(!next.thinking);

        // A choice that matches the file writes nothing.
        let (mut app, settings) = self::app(false);
        toggle(&mut app);
        toggle(&mut app);
        app.thinking_save.finish().await;
        assert!(settings.saves.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ctrl_t_creates_no_settings_file_and_the_choice_still_holds() {
        let (mut app, settings) = with_file(false, false);
        toggle(&mut app);
        assert!(!app.thinking);
        app.thinking_save.finish().await;
        assert!(settings.saves.lock().unwrap().is_empty());
        assert!(!app.thinking);
    }

    #[tokio::test]
    async fn a_failed_ctrl_t_save_is_silent_and_the_choice_still_holds() {
        let (mut app, settings) = app(true);
        let status = app.status.clone();
        toggle(&mut app);
        app.thinking_save.finish().await;
        assert_eq!(settings.saves.lock().unwrap().len(), 1);
        assert!(!settings.saved.lock().unwrap().appearance.hide_thinking);
        assert!(!app.thinking);
        assert_eq!(app.status, status);
        // Saves after a failure still run.
        toggle(&mut app);
        toggle(&mut app);
        app.thinking_save.finish().await;
        assert_eq!(settings.saves.lock().unwrap().len(), 2);
    }
}
