//! Repetition in a single response's accumulated reasoning.

use std::collections::HashSet;

pub(super) struct Repetition {
    window: usize,
    next: usize,
    consecutive: usize,
}

// Require the pattern to persist through a second full window. Recheck
// every quarter window so a burst of fresh phrases breaks the streak.
const STRIDES: usize = 4;

impl Repetition {
    pub(super) fn new(window_bytes: usize) -> Self {
        let window = window_bytes.clamp(4096, 32768);
        Self {
            window,
            next: window,
            consecutive: 0,
        }
    }

    /// Pass the full, append-only reasoning after each event. Check at fixed
    /// offsets even if an event crosses multiple checks or splits a pattern.
    pub(super) fn detected(&mut self, thinking: &str) -> bool {
        let bytes = thinking.as_bytes();
        while self.consecutive <= STRIDES && self.next <= bytes.len() {
            if repetitive(&bytes[self.next - self.window..self.next]) {
                self.consecutive += 1;
            } else {
                self.consecutive = 0;
            }
            self.next += self.window.div_ceil(STRIDES);
        }
        self.consecutive > STRIDES
    }
}

// Byte windows work across whitespace, punctuation and UTF-8 boundaries.
// Stop building the set as soon as enough distinct phrases prove progress.
fn little_variety(bytes: &[u8], limit: usize) -> bool {
    let mut seen = HashSet::with_capacity(limit + 1);
    for phrase in bytes.windows(16) {
        if seen.insert(phrase) && seen.len() > limit {
            return false;
        }
    }
    true
}

fn repetitive(bytes: &[u8]) -> bool {
    // At 8 KiB allow at most 682 distinct 16-byte phrases. Even a
    // second copy of a varied passage still has about half fresh phrases.
    if little_variety(bytes, bytes.len() / 12) {
        return true;
    }

    // A loop can number its attempts. Require a much stronger signal if
    // numbers change, and keep digits in identifiers and numeric data.
    if !bytes.iter().any(u8::is_ascii_digit) {
        return false;
    }
    let mut text = Vec::with_capacity(bytes.len());
    let mut digits = 0;
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            text.push(bytes[at]);
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        if (start > 0 && word(&bytes[start - 1])) || bytes.get(at).is_some_and(word) {
            text.extend_from_slice(&bytes[start..at]);
        } else {
            digits += at - start;
            if digits > bytes.len() / 6 {
                return false;
            }
            text.push(b'0');
        }
    }
    digits > 0 && little_variety(&text, text.len() / 40)
}

#[cfg(test)]
mod tests {
    use super::Repetition;
    use std::fmt::Write;

    fn code() -> String {
        let mut text = String::new();
        for i in 0..512 {
            writeln!(text, "let row_{i} = rows[{i}].take(field_{i});").unwrap();
        }
        text
    }

    #[test]
    fn tiny_periods_need_sustained_repetition_across_two_windows() {
        for size in [4096_usize, 8192, 8201, 32768] {
            let threshold = size + 4 * size.div_ceil(4);
            for period in ["!", " .", "abc"] {
                let text = period.repeat(threshold);
                let mut detector = Repetition::new(size);
                assert!(!detector.detected(&text[..threshold - 1]));
                assert!(detector.detected(&text[..threshold]));
            }
        }
    }

    #[test]
    fn a_single_event_and_incremental_text_find_the_same_utf8_loop() {
        let prefix = code();
        let repeating = "考え直そう。もう一度確認しよう。".repeat(500);
        let full = format!("{prefix}{repeating}{prefix}");
        let mut incremental = Repetition::new(8192);
        assert!(!incremental.detected(&prefix));
        let hit = full
            .char_indices()
            .skip_while(|(end, _)| *end < prefix.len())
            .map(|(end, _)| end)
            .find(|&end| incremental.detected(&full[..end]))
            .unwrap();
        assert!(hit > prefix.len() && hit <= prefix.len() + repeating.len());
        let (previous, _) = full[..hit].char_indices().next_back().unwrap();
        assert!(!Repetition::new(8192).detected(&full[..previous]));
        assert!(Repetition::new(8192).detected(&full[..hit]));
        assert!(Repetition::new(8192).detected(&full));
        assert!(incremental.detected(&full));
    }

    #[test]
    fn repeated_attempts_can_have_different_counters() {
        let mut reasoning = String::new();
        for n in 1..600 {
            writeln!(reasoning, "Attempt {n}: I need to check this again.").unwrap();
        }
        assert!(Repetition::new(8192).detected(&reasoning));
    }

    #[test]
    fn repeated_blocks_can_include_small_changes() {
        let mut reasoning = String::new();
        for word in ["read", "parse", "check", "verify"]
            .into_iter()
            .cycle()
            .take(200)
        {
            writeln!(
                reasoning,
                "Before proceeding I should {word} the entire record. \
                But before that I should look at the previous answer again."
            )
            .unwrap();
        }
        assert!(Repetition::new(8192).detected(&reasoning));
    }

    #[test]
    fn similar_code_and_numeric_tables_can_keep_making_progress() {
        let mut table = String::new();
        for n in 1000..2000 {
            writeln!(table, "{n} | {} | {} | {}", n * 3, n * 5, n * 7).unwrap();
        }
        assert!(!Repetition::new(4096).detected(&code()));
        assert!(!Repetition::new(4096).detected(&table));
    }

    #[test]
    fn fresh_work_between_repetitive_passages_resets_the_streak() {
        let passage = "abc ".repeat(3072);
        let text = format!("{passage}{}{passage}", code());
        assert!(!Repetition::new(8192).detected(&text));
    }

    #[test]
    fn a_short_refrain_and_a_second_copy_of_a_passage_do_not_trigger() {
        let mut text = String::new();
        for (index, subject) in [
            "tracking", "history", "memory", "offsets", "display", "counts",
        ]
        .into_iter()
        .cycle()
        .take(80)
        .enumerate()
        {
            writeln!(
                text,
                "The next step is to revisit {subject}. The record named result_{index} \
                shows the current value."
            )
            .unwrap();
        }
        text.push_str(&"Hmm. ".repeat(100));
        let full = text.repeat(2);
        assert!(!Repetition::new(8192).detected(&full));
    }
}
