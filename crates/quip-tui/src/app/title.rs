use super::*;

impl App {
    pub(super) fn window_title(&self) -> String {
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
            return format!("{transfer} · {name}");
        }
        if self.is_working()
            || !self.active_agents().is_empty()
            || self.running_shell().is_some()
            || self.compaction.is_some()
            || self.branch_summary_working()
            || self.probe_animating()
            || self.downloading_in_terminal()
        {
            format!("{} {name}", self.spinner())
        } else {
            name.to_owned()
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
        let title = app.window_title();
        assert!(title.ends_with(" Run 🦀"));
        assert!(title.starts_with(app.spinner()));
        app.session.as_mut().unwrap().name = "Renamed".into();
        assert!(app.window_title().ends_with(" Renamed"));
        run.state = RunState::Paused;
        app.update(Update::Run(Some(run)));
        assert_eq!(app.window_title(), "Renamed");
        app.session.as_mut().unwrap().name.clear();
        assert_eq!(app.window_title(), "Quip");
    }
}
