use super::*;

impl App {
    #[cfg(test)]
    pub(super) fn window_title(&self) -> String {
        self.title_frame().0
    }

    /// Keep title animation on absolute deadlines even when the terminal
    /// needs no repaint. A delayed refresh jumps directly to the current frame.
    pub(super) fn title_frame(&self) -> (String, Option<Instant>) {
        // A session name may come from an imported conversation. Never
        // let it end the OSC, contain another escape, or span lines.
        let name = if self.anonymous.active() {
            "Quip · anonymous"
        } else {
            self.session.as_ref().map_or("", |s| s.name.as_str())
        };
        let name = safe_text(name);
        let name: String = name
            .trim()
            .chars()
            .filter(|c| !c.is_control() || c.is_whitespace())
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .take(160)
            .collect();
        let name = if name.is_empty() { "Quip" } else { &name };
        if let Some(transfer) = self.attachments.transfer() {
            return (format!("{transfer} · {name}"), None);
        }
        if self.is_working()
            || !self.active_agents().is_empty()
            || self.running_shell().is_some()
            || self.compaction.is_some()
            || self.branch_summary_working()
            || self.probe_animating()
            || self.downloading_in_terminal()
        {
            const FRAME_MS: u128 = 100;
            let elapsed = self.clock.since(self.started);
            let frame = render::spinner_at(elapsed, FRAME_MS);
            let next = (elapsed.as_millis() / FRAME_MS + 1) * FRAME_MS;
            (
                format!("{frame} {name}"),
                Some(self.started + Duration::from_millis(next as u64)),
            )
        } else {
            (name.to_owned(), None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, running};
    use super::*;

    #[test]
    fn animates_work_and_tracks_the_chat_name_without_control_sequences() {
        let mut app = attached();
        app.session.as_mut().unwrap().name = "Run\x1b]52;c;bad\x07\n🦀".into();
        assert_eq!(app.window_title(), "Run 🦀");
        let mut run = running(&app);
        app.update(Update::Run(Some(run.clone())));
        app.clock = render::Clock::Fixed {
            since_start: Duration::from_millis(180),
            now_ms: 1_000,
        };
        let title = app.window_title();
        assert!(title.ends_with(" Run 🦀"));
        assert!(title.starts_with('⠙'));
        app.session.as_mut().unwrap().name = "Renamed".into();
        assert!(app.window_title().ends_with(" Renamed"));
        run.state = RunState::Paused;
        app.update(Update::Run(Some(run)));
        assert_eq!(app.window_title(), "Renamed");
        app.session.as_mut().unwrap().name.clear();
        assert_eq!(app.window_title(), "Quip");
    }

    #[test]
    fn title_uses_all_ten_frames_at_fixed_deadlines_and_stops_when_idle() {
        let mut app = attached();
        assert!(app.title_frame().1.is_none());
        app.session.as_mut().unwrap().name = "Test".into();
        app.update(Update::Run(Some(running(&app))));
        for (index, expected) in "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⠋".chars().enumerate() {
            for offset in [0, 33, 80, 99] {
                let start = index as u64 * 100;
                app.clock = render::Clock::Fixed {
                    since_start: Duration::from_millis(start + offset),
                    now_ms: 1_000,
                };
                assert_eq!(
                    app.title_frame(),
                    (
                        format!("{expected} Test"),
                        Some(app.started + Duration::from_millis(start + 100))
                    )
                );
            }
        }
        app.update(Update::Run(None));
        assert_eq!(app.title_frame(), ("Test".to_owned(), None));
    }
}
