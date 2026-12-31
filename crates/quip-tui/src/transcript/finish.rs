//! Completion labels use the journal's finish timestamp, never the client's
//! attachment time. Live previews have no completion timestamp.
use super::{Entry, EntryKind, HashSet, Item, NodeId, Transcript, session::local_minute};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

#[derive(Default)]
pub(super) struct Finish {
    pub(super) at: u64,
    pub(super) next: Option<u64>,
    when: Option<String>,
}

impl Finish {
    fn update(&mut self, now: u64) -> bool {
        let previous = self.when.take();
        self.next = None;
        if self.at == 0 {
            return previous.is_some();
        }
        if let Some(age) = now.checked_sub(self.at) {
            if age > WEEK {
                self.when = local_minute(self.at).map(|date| format!("on {}", &date[..10]));
            } else if age < MINUTE {
                self.when = Some("just now".into());
                self.next = self.at.checked_add(MINUTE);
            } else {
                let (unit, name) = if age >= DAY {
                    (DAY, "day")
                } else if age >= HOUR {
                    (HOUR, "hour")
                } else {
                    (MINUTE, "minute")
                };
                let n = age / unit;
                let plural = if n == 1 { "" } else { "s" };
                self.when = Some(format!("{n} {name}{plural} ago"));
                self.next = self.at.checked_add(((n + 1) * unit).min(WEEK + 1));
            }
        } else {
            // Clock skew across a remote connection. Don't claim a future finish.
            self.next = Some(self.at);
        }
        previous != self.when
    }
}

impl Entry {
    pub(super) fn completion_time(&self, duration: String) -> String {
        if let Some(when) = &self.finish.when {
            format!("{duration}, finished {when}")
        } else {
            duration
        }
    }

    pub(super) fn thinking_label(&self, duration: String) -> String {
        if self.finish.when.is_some() {
            format!("Thinking... ({})", self.completion_time(duration))
        } else {
            format!("Thinking ({duration})...")
        }
    }
}

#[derive(Default)]
pub(super) struct Clock {
    last: u64,
    scrollback: usize,
    visible: bool,
    /// Earliest change anywhere in history, checked at the next draw.
    pub(super) next: Option<u64>,
    /// Earliest change that should request a draw on its own.
    redraw: Option<u64>,
}

impl Transcript {
    /// Overlays can replace the chat entirely. Only request an idle
    /// redraw when the last frame actually included the transcript.
    pub(crate) fn begin_frame(&mut self) {
        self.finish_clock.visible = false;
    }

    pub(crate) fn finish_labels_due(&self, now: u64) -> bool {
        self.finish_clock.visible && self.age_due(now, self.finish_clock.redraw)
    }

    fn age_due(&self, now: u64, deadline: Option<u64>) -> bool {
        now < self.finish_clock.last || deadline.is_some_and(|next| next <= now)
    }

    /// The final fullscreen viewport, in transcript rows. An entire piece
    /// counts if any part of it shows, including a wrapped label or box.
    /// Keep the global deadline if inspection or live calls may
    /// have shifted rows since assembly.
    pub(crate) fn finish_viewport(&mut self, shown: std::ops::Range<usize>) {
        if shown.is_empty() {
            self.finish_clock.visible = false;
            return;
        }
        if self.finish_clock.next.is_none()
            || self.saved.node().is_some()
            || self.cached_live.is_some()
        {
            return;
        }
        let Some(timed) = &self.cache.timed else {
            return;
        };
        if let Some((previous, deadline)) = &self.cache.viewport
            && *previous == shown
        {
            self.finish_clock.redraw = *deadline;
            return;
        }
        let first = timed.partition_point(|(rows, _)| rows.end <= shown.start);
        self.finish_clock.redraw = timed[first..]
            .iter()
            .take_while(|(rows, _)| rows.start < shown.end)
            .map(|(_, at)| *at)
            .min();
        self.cache.viewport = Some((shown, self.finish_clock.redraw));
    }

    /// Check the bounded history only on a layout change or an age transition.
    /// A regular terminal would have to reprint its scrollback to update old
    /// rows. Leave their last label in place, just as for live timers.
    pub(crate) fn refresh_finish_labels(&mut self, now: u64, scrollback: usize, width: u16) {
        self.finish_clock.visible = true;
        if self.cached_width == Some(width)
            && self.finish_clock.scrollback == scrollback
            && !self.age_due(now, self.finish_clock.next)
        {
            self.finish_clock.redraw = self.finish_clock.next;
            return;
        }
        let backwards = now < self.finish_clock.last;
        let mut changed = HashSet::new();
        let mut next = None;
        let mut frozen: HashSet<NodeId> = HashSet::new();
        let mut frozen_calls = HashSet::new();
        if scrollback > 0 {
            let index = self.entry_index();
            for region in &self.cached_regions {
                if region.rows.start < scrollback {
                    match &region.item {
                        Item::Thinking { node, .. } | Item::Card(node) => {
                            frozen.insert(*node);
                        }
                        Item::Tool(call) => {
                            frozen_calls.insert(call.clone());
                        }
                        Item::Row { node, section } => {
                            if let Some(&i) = index.get(node)
                                && let Some(row) = self.entries[i].sections.get(*section)
                                && let super::Kind::Tool(tool) = &row.kind
                                && let Some(call) = &tool.id
                            {
                                frozen_calls.insert(call.clone());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for entry in &mut self.entries {
            let tool = if let EntryKind::Tool { id: Some(call), .. } = &entry.kind {
                Some(call)
            } else {
                None
            };
            // A legacy program wall time alone is not a timed Quip
            // step. Keep its original label across history reloads.
            if entry.finish.at == 0 || entry.step_time.is_none() {
                continue;
            }
            if entry.finish.when.is_some()
                && (frozen.contains(&entry.id)
                    || tool.is_some_and(|call| frozen_calls.contains(call.as_str())))
            {
                continue;
            }
            let finish = &mut entry.finish;
            if (backwards || finish.when.is_none() || finish.next.is_some_and(|at| at <= now))
                && finish.update(now)
            {
                changed.insert(entry.id);
            }
            if let Some(at) = finish.next {
                next = Some(at.min(next.unwrap_or(at)));
            }
        }
        self.finish_clock = Clock {
            last: now,
            scrollback,
            visible: true,
            next,
            redraw: next,
        };
        if !changed.is_empty() {
            self.forget_entries(&changed);
            self.cached_width = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_finish_labels_use_whole_units_and_then_the_local_date() {
        let at = 1_798_304_400_000;
        let mut finish = Finish {
            at,
            ..Default::default()
        };
        assert!(!finish.update(at - 1000));
        assert_eq!(finish.when, None);
        assert_eq!(finish.next, Some(at));
        for (age, expected) in [
            (0, "just now"),
            (MINUTE - 1, "just now"),
            (MINUTE, "1 minute ago"),
            (HOUR - 1, "59 minutes ago"),
            (HOUR, "1 hour ago"),
            (3 * HOUR, "3 hours ago"),
            (DAY, "1 day ago"),
            (WEEK, "7 days ago"),
        ] {
            finish.update(at + age);
            assert_eq!(finish.when.as_deref(), Some(expected));
            assert!(finish.next.unwrap() > at + age);
        }
        assert!(finish.update(at + WEEK + 1));
        let local = local_minute(at).unwrap();
        assert_eq!(finish.when, Some(format!("on {}", &local[..10])));
        assert_eq!(finish.next, None);
        let mut unknown = Finish::default();
        assert!(!unknown.update(at));
        assert_eq!(unknown.when, None);
    }
}
