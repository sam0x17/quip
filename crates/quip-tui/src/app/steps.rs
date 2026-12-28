//! The run loop's steps for an update from the network worker and for a
//! draw tick. `app::run` and the headless client in `bench` both take them,
//! so the benchmarks see the state the client draws and measure the frames
//! it draws, and a change to either step reaches both.

use super::{
    App,
    frame_trace::{Cause, Frames},
};
use crate::{
    TuiError,
    network::{Action, Update},
};
use tokio::sync::mpsc;

impl App {
    /// What the client does with an update from its network worker once the
    /// layout is set.
    /// Returns true when a requested pause has cleared the way to exit.
    pub(super) fn worker_update(&mut self, update: Update, actions: &mpsc::Sender<Action>) -> bool {
        let entered = self.opening_enter(&update);
        self.observe_close(&update);
        self.update(update);
        self.resume_reduction(actions);
        if entered.is_some_and(|text| self.editor.text() == text && self.editor.queued.is_none()) {
            self.submit_early(actions);
        }
        self.follow_pause(actions);
        if self.finish_close(actions) {
            return true;
        }
        self.follow_goal_commands(actions);
        self.apply_requested_chat_model(actions);
        self.trust_after_update(actions);
        self.send_probe_requests(actions);
        self.send_install_requests(actions);
        self.send_mcp_reconnects(actions);
        self.apply_login(actions);
        self.poll_prefetch();
        self.sync_patches(actions);
        self.read_image_dimensions(actions);
        self.fetch_images(actions);
        self.send_next_copy(actions);
        false
    }

    /// A draw tick after its terminal events and palette reports: the checks
    /// of what changes without an event, then, when a frame is due (`dirty`)
    /// or work under way animates, the frame that `draw` puts on the terminal
    /// and the patches it shows. No frame is due afterwards.
    pub(super) fn draw_tick(
        &mut self,
        actions: &mpsc::Sender<Action>,
        frames: &mut Frames,
        mut dirty: bool,
        draw: impl FnOnce(&mut Self, &mut Frames, bool) -> Result<(), TuiError>,
    ) -> Result<(), TuiError> {
        frames.receive(Cause::Settings, dirty);
        dirty |= self.poll_settings(actions);
        frames.receive(Cause::Settings, dirty);
        dirty |= self.retry_goal_commands(actions);
        dirty |= self.apply_requested_chat_model(actions);
        dirty |= self.poll_model_catalog();
        dirty |= self.poll_terminal_download();
        // `/model install ID` may have opened a screen on the catalog read.
        dirty |= self.send_install_requests(actions);
        if self.probe.retry_reads {
            self.send_probe_reads(actions);
        }
        // A reload finishes when the daemon's and the background read's
        // halves have both arrived.
        frames.receive(Cause::Update, dirty);
        dirty |= self.poll_reload(actions);
        frames.receive(Cause::Flash, dirty);
        dirty |= self.poll_flash();
        // Patches that arrived, or their deadline, release a waiting change.
        frames.receive(Cause::Update, dirty);
        dirty |= self.poll_prefetch();
        let animating = self.work_animates();
        if dirty || animating {
            if animating {
                self.advance_logos(super::logo_timing(self.clock.since(self.started)).0);
            }
            // Bind the acknowledgment to the pending notice before building
            // the frame. A debug composition or a failed synchronized write
            // cannot start the countdown.
            let notice = self.terminal_notice();
            self.view.notice_start = None;
            self.view.removal_start = None;
            self.view.restart_start = None;
            self.view.reduction_start = None;
            self.view.gent_start = None;
            self.gent.drawn = None;
            let result = draw(self, frames, dirty);
            let visible = result.is_ok() && !self.terminal_unfocused;
            let uncovered = visible && self.gent_uncovered();
            self.gent
                .frame(uncovered, uncovered && self.view.gent_start.is_some());
            self.removal_visible(visible && self.view.removal_start.is_some());
            self.restart
                .visible(visible && self.view.restart_start.is_some());
            self.reduction_visible(visible && self.view.reduction_start.is_some());
            if let Some(notice) = notice {
                notice.set(visible && self.view.notice_start.is_some());
            }
            result?;
            // What is on screen decides which patches come first, and which images to read.
            self.sync_patches(actions);
            self.fetch_images(actions);
        }
        Ok(())
    }
}
