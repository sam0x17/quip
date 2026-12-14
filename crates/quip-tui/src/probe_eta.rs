//! Whole-probe timing shared by the CLI and the terminal chat.

use quip_types::CapacityProgress;

/// Stop showing estimates after this long without a poll or a prompt advance.
pub const PROBE_QUIET_SECONDS: u64 = 15;

/// The two estimates already include the running step. Only the time since
/// receipt of this status counts against them, even for a late follower.
pub fn probe_eta_text(progress: &CapacityProgress, age_seconds: u64) -> Option<String> {
    let eta = progress.probe_eta?.remaining(age_seconds)?;
    if age_seconds >= PROBE_QUIET_SECONDS
        || progress.prefill.is_some_and(|input| {
            input.processed >= input.total
                || input.last_update_seconds.saturating_add(age_seconds) >= PROBE_QUIET_SECONDS
        })
    {
        return None;
    }
    let ordinary = approximate(eta.seconds);
    let retries = approximate(eta.with_retries_seconds);
    Some(if ordinary == retries {
        ordinary
    } else {
        format!("{ordinary} · {retries} with retries")
    })
}

fn approximate(seconds: u64) -> String {
    let rounded = seconds.saturating_add(2) / 5 * 5;
    if rounded < 60 {
        format!("~{}s", rounded.max(5))
    } else {
        format!("~{}m", seconds.saturating_add(30) / 60)
    }
}
