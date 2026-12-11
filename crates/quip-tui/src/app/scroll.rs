//! The fullscreen transcript viewport, after the upstream 1.8.0 `ScrollView` with
//! `follow: "end"`.
//!
//! The first visible row is the primary state, so rows that arrive between a
//! key and the next frame never shift a scrolled view or shorten a page.
//! Following is a separate flag: a search reveal on the last page holds the
//! view still and stops following until the view next moves, as the upstream
//! `scrollTo(row, { disableFollow: true })` does.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Scroll {
    top: usize,
    rows: usize,
    height: usize,
    following: bool,
    /// The upstream `followSuppressedAtEnd`: on the last page without following.
    suppressed: bool,
}

impl Default for Scroll {
    fn default() -> Self {
        Self {
            top: 0,
            rows: 0,
            height: 0,
            following: true,
            suppressed: false,
        }
    }
}

impl Scroll {
    /// The first visible document row, as of the last layout or move.
    pub fn top(&self) -> usize {
        self.top
    }

    /// Whether the view stays on the last page as output arrives.
    pub fn following(&self) -> bool {
        self.following
    }

    /// The viewport height of the last frame.
    pub fn height(&self) -> usize {
        self.height
    }

    /// The top row of the last page.
    pub fn end(&self) -> usize {
        self.rows.saturating_sub(self.height)
    }

    /// The upstream `updateLayout`: settle the top row for a frame that shows
    /// `height` of `rows` document rows.
    pub fn layout(&mut self, rows: usize, height: usize) {
        self.rows = rows;
        self.height = height;
        let end = self.end();
        self.top = if self.following {
            end
        } else {
            self.top.min(end)
        };
        if self.top < end {
            self.suppressed = false;
        }
        if self.top == end && !self.suppressed {
            self.following = true;
        }
    }

    /// The upstream `scrollTo`. Landing on the last page follows output unless
    /// `disable_follow` is set.
    pub fn scroll_to(&mut self, top: usize, disable_follow: bool) {
        let end = self.end();
        self.top = top.min(end);
        self.suppressed = disable_follow && self.top == end;
        self.following = !self.suppressed && self.top == end;
    }

    /// The upstream `scrollBy`: negative deltas move up. Reaching the last page
    /// resumes following.
    pub fn scroll_by(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let end = self.end();
        let start = if self.following { end } else { self.top };
        self.top = start.saturating_add_signed(delta).min(end);
        self.following = self.top == end;
        self.suppressed = false;
    }

    /// The upstream `scrollToStart`.
    pub fn scroll_to_start(&mut self) {
        self.top = 0;
        self.following = self.rows <= self.height;
        self.suppressed = false;
    }

    /// Show the first row and stop following, whatever the rows become
    /// before the next layout, which follows again only if they all fit.
    pub fn hold_start(&mut self) {
        self.top = 0;
        self.following = false;
        self.suppressed = false;
    }

    /// The upstream `scrollToEnd`: follow output again.
    pub fn scroll_to_end(&mut self) {
        self.top = self.end();
        self.following = true;
        self.suppressed = false;
    }

    /// `rows` rows in a `height`-row viewport, following the end.
    #[cfg(test)]
    pub fn laid_out(rows: usize, height: usize) -> Self {
        let mut scroll = Self::default();
        scroll.layout(rows, height);
        scroll
    }
}

#[cfg(test)]
mod tests {
    use super::Scroll;

    fn laid_out(rows: usize, height: usize) -> Scroll {
        Scroll::laid_out(rows, height)
    }

    #[test]
    fn the_top_row_survives_layout_at_the_start_middle_and_end() {
        // 100 rows in a 20-row viewport: the last page starts at row 80.
        let mut scroll = laid_out(100, 20);
        assert_eq!(
            (scroll.top(), scroll.end(), scroll.following()),
            (80, 80, true)
        );
        scroll.scroll_to(30, false);
        scroll.layout(100, 20);
        assert_eq!((scroll.top(), scroll.following()), (30, false));
        // The first row stays the first row rather than snapping to the end.
        scroll.scroll_to(0, false);
        scroll.layout(100, 20);
        assert_eq!((scroll.top(), scroll.following()), (0, false));
        scroll.scroll_by(-5);
        assert_eq!(scroll.top(), 0);
        // Reaching the last page resumes following.
        scroll.scroll_to(500, false);
        assert_eq!((scroll.top(), scroll.following()), (80, true));
        scroll.layout(130, 20);
        assert_eq!((scroll.top(), scroll.following()), (110, true));
        // A transcript shorter than the viewport always shows from row 0.
        let mut short = laid_out(10, 20);
        assert_eq!((short.top(), short.following()), (0, true));
        short.scroll_to_start();
        short.layout(10, 20);
        assert_eq!((short.top(), short.following()), (0, true));
    }

    #[test]
    fn a_scrolled_view_holds_its_top_row_while_rows_arrive() {
        let mut scroll = laid_out(100, 20);
        scroll.scroll_by(-16);
        assert_eq!((scroll.top(), scroll.following()), (64, false));
        // Rows arrive before the key's frame: the page is still 16 rows.
        scroll.scroll_by(-16);
        scroll.layout(140, 20);
        assert_eq!(scroll.top(), 48);
        scroll.layout(150, 18);
        assert_eq!(scroll.top(), 48);
        // Shrinking content clamps the top, and the last page follows.
        scroll.layout(60, 20);
        assert_eq!((scroll.top(), scroll.following()), (40, true));
        // Moving down onto the last page follows; moving off it does not.
        let mut scroll = laid_out(100, 20);
        scroll.scroll_by(-3);
        scroll.scroll_by(3);
        assert!(scroll.following());
        scroll.scroll_by(1);
        assert_eq!((scroll.top(), scroll.following()), (80, true));
    }

    #[test]
    fn a_reveal_on_the_last_page_stops_following_until_the_view_moves() {
        let mut scroll = laid_out(100, 20);
        scroll.scroll_to(80, true);
        assert_eq!((scroll.top(), scroll.following()), (80, false));
        scroll.layout(100, 20);
        assert!(!scroll.following());
        // New output leaves the view where it is.
        scroll.layout(110, 20);
        assert_eq!((scroll.top(), scroll.following()), (80, false));
        // Scrolling down to the new end follows again.
        scroll.scroll_by(4);
        assert_eq!((scroll.top(), scroll.following()), (84, false));
        scroll.scroll_by(6);
        assert_eq!((scroll.top(), scroll.following()), (90, true));
        // Scrolling while suppressed starts from the held row.
        scroll.scroll_to(90, true);
        scroll.scroll_by(-10);
        assert_eq!((scroll.top(), scroll.following()), (80, false));
        // Jumping to the end or a plain scroll_to the end follows.
        scroll.scroll_to(90, true);
        scroll.scroll_to_end();
        scroll.layout(120, 20);
        assert_eq!((scroll.top(), scroll.following()), (100, true));
        scroll.scroll_to(100, true);
        scroll.scroll_to(100, false);
        assert!(scroll.following());
        // Even a transcript that fits stops following after a reveal.
        let mut short = laid_out(5, 20);
        short.scroll_to(0, true);
        short.layout(5, 20);
        assert_eq!((short.top(), short.following()), (0, false));
        short.scroll_to_start();
        assert!(short.following());
    }
}
