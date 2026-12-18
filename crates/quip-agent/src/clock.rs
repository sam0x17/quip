//! Date model input on the machine doing the work. Keep the offset explicit
//! for remote terminals and for the repeated hour at the end of summer time.
use quip_types::{MailClock, MailTime, TimestampMs};
use time::{OffsetDateTime, UtcOffset};

fn render(at: OffsetDateTime, twelve: bool) -> String {
    let (hour, period) = match (twelve, at.hour()) {
        (false, h) => (h, ""),
        (true, 0) => (12, " AM"),
        (true, h @ 1..=11) => (h, " AM"),
        (true, 12) => (12, " PM"),
        (true, h) => (h - 12, " PM"),
    };
    let offset = at.offset();
    format!(
        "{:04}-{:02}-{:02} {hour:02}:{:02}:{:02}{period} {}{:02}:{:02}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.minute(),
        at.second(),
        if offset.is_negative() { '-' } else { '+' },
        offset.whole_hours().unsigned_abs(),
        offset.minutes_past_hour().unsigned_abs(),
    )
}

fn local_offset(at: OffsetDateTime) -> UtcOffset {
    // Ask for this instant's offset, including for old commits and delayed mail.
    UtcOffset::local_offset_at(at).unwrap_or(UtcOffset::UTC)
}

fn mail_instant(at: TimestampMs) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp((at / 1000) as i64).ok()
}

pub(crate) fn date_mail(accepted: &mut [MailTime]) {
    if accepted.is_empty() {
        return;
    }
    let twelve_hour = twelve_hour();
    for message in accepted {
        message.clock = mail_instant(message.at).map(|at| MailClock {
            offset_seconds: local_offset(at).whole_seconds(),
            twelve_hour,
        });
    }
}

pub(crate) fn mail_time(message: &MailTime) -> Option<String> {
    let clock = message.clock?;
    let offset = UtcOffset::from_whole_seconds(clock.offset_seconds).ok()?;
    let at = mail_instant(message.at)?.checked_to_offset(offset)?;
    Some(render(at, clock.twelve_hour))
}

fn local(at: OffsetDateTime) -> String {
    let offset = local_offset(at);
    render(at.checked_to_offset(offset).unwrap_or(at), twelve_hour())
}

pub(crate) fn from_epoch(seconds: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(seconds).ok().map(local)
}

pub(crate) fn now() -> String {
    local(OffsetDateTime::now_utc())
}

pub(crate) fn request_time() -> String {
    format!("\n\n[Quip current time {}]", now())
}

#[cfg(target_os = "macos")]
fn twelve_hour() -> bool {
    use objc2_foundation::{NSDateFormatter, NSLocale, NSString, NSUserDefaults};

    objc2::rc::autoreleasepool(|_| {
        // An explicit clock preference can differ from Foundation's
        // localized hour pattern. Fall back to that pattern when unset.
        let defaults = NSUserDefaults::standardUserDefaults();
        if defaults.boolForKey(&NSString::from_str("AppleICUForce24HourTime")) {
            return false;
        }
        if defaults.boolForKey(&NSString::from_str("AppleICUForce12HourTime")) {
            return true;
        }

        NSDateFormatter::dateFormatFromTemplate_options_locale(
            &NSString::from_str("j"),
            0,
            Some(&NSLocale::currentLocale()),
        )
        .is_some_and(|pattern| {
            pattern
                .to_string()
                .split('\'')
                .step_by(2)
                .any(|part| part.contains(['h', 'K']))
        })
    })
}

#[cfg(not(target_os = "macos"))]
fn twelve_hour() -> bool {
    use std::{env, process::Command, sync::OnceLock};

    // Consult the daemon's time locale once. Never run a program from a
    // project's PATH or pass a chat environment to an implicit lookup.
    static TWELVE: OnceLock<bool> = OnceLock::new();
    *TWELVE.get_or_init(|| {
        let locale = ["LC_ALL", "LC_TIME", "LANG"]
            .into_iter()
            .filter_map(env::var_os)
            .find(|v| !v.is_empty())
            .unwrap_or_else(|| "C".into());
        Command::new("/usr/bin/locale")
            .current_dir("/")
            .env_clear()
            .env("LC_TIME", locale)
            .arg("t_fmt")
            .output()
            .is_ok_and(|out| {
                out.status.success() && twelve_hour_format(&String::from_utf8_lossy(&out.stdout))
            })
    })
}

#[cfg(any(test, not(target_os = "macos")))]
fn twelve_hour_format(pattern: &str) -> bool {
    // The existence of AM and PM labels alone says nothing about the
    // preferred clock. Inspect the hour directive of the time format.
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.find(|c| !matches!(c, 'O' | 'E' | '-' | '_' | '0' | '^' | '#')) {
                Some('r' | 'I' | 'l') => return true,
                Some('H' | 'k' | 'R' | 'T') => return false,
                _ => {}
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_hour_directives_select_the_clock() {
        for pattern in ["%r", "%I:%M:%S %p", "%p %l.%M", "%OI:%OM", "%-I:%M %P"] {
            assert!(twelve_hour_format(pattern));
        }
        for pattern in ["%H:%M:%S", "%T", "%R", "%k:%M", "%%I", ""] {
            assert!(!twelve_hour_format(pattern));
        }
    }

    #[test]
    fn local_date_and_period_change_at_midnight_and_noon() {
        let midnight = OffsetDateTime::from_unix_timestamp(1_704_085_200)
            .unwrap()
            .to_offset(UtcOffset::from_hms(-5, 0, 0).unwrap());
        let before = midnight - time::Duration::SECOND;
        assert_eq!(render(before, true), "2023-12-31 11:59:59 PM -05:00");
        assert_eq!(render(before, false), "2023-12-31 23:59:59 -05:00");
        assert_eq!(render(midnight, true), "2024-01-01 12:00:00 AM -05:00");
        assert_eq!(render(midnight, false), "2024-01-01 00:00:00 -05:00");
        let noon = midnight + time::Duration::hours(12);
        assert_eq!(render(noon, true), "2024-01-01 12:00:00 PM -05:00");
        assert_eq!(
            render(noon + time::Duration::HOUR, true),
            "2024-01-01 01:00:00 PM -05:00"
        );
    }

    #[test]
    fn a_mail_clock_preserves_the_received_date_and_hour_cycle_on_replay() {
        let old = serde_json::json!({
            "mail": quip_types::MailId::new(),
            "at": 1_704_085_199_999_u64
        });
        let mut item: MailTime = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(mail_time(&item), None);
        assert_eq!(serde_json::to_value(item).unwrap(), old);

        for (offset_seconds, twelve_hour, expected) in [
            (-18_000, true, "2023-12-31 11:59:59 PM -05:00"),
            (-18_000, false, "2023-12-31 23:59:59 -05:00"),
            (19_800, true, "2024-01-01 10:29:59 AM +05:30"),
        ] {
            item.clock = Some(MailClock {
                offset_seconds,
                twelve_hour,
            });
            let saved = serde_json::to_vec(&item).unwrap();
            let replay = serde_json::from_slice(&saved).unwrap();
            assert_eq!(mail_time(&replay).as_deref(), Some(expected));
        }
        item.clock.as_mut().unwrap().offset_seconds = i32::MAX;
        assert_eq!(mail_time(&item), None);
        item.at = u64::MAX;
        date_mail(std::slice::from_mut(&mut item));
        assert_eq!(item.clock, None);
    }

    #[test]
    fn fractional_offsets_and_repeated_hours_are_unambiguous() {
        let at = OffsetDateTime::from_unix_timestamp(1_730_611_800).unwrap();
        let with_offset = |at: OffsetDateTime, h, m| {
            render(at.to_offset(UtcOffset::from_hms(h, m, 0).unwrap()), true)
        };
        assert_eq!(with_offset(at, -4, 0), "2024-11-03 01:30:00 AM -04:00");
        assert_eq!(
            with_offset(at + time::Duration::HOUR, -5, 0),
            "2024-11-03 01:30:00 AM -05:00"
        );
        assert_eq!(with_offset(at, 5, 30), "2024-11-03 11:00:00 AM +05:30");
        assert_eq!(with_offset(at, 0, -30), "2024-11-03 05:00:00 AM -00:30");
        assert_eq!(from_epoch(i64::MAX), None);
    }
}
