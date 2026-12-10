//! Proleptic Gregorian calendar arithmetic for file names.

/// A wall-clock time with no zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl LocalDateTime {
    /// The wall-clock time `utc_ms` milliseconds after the Unix epoch, shifted
    /// by `offset_seconds` east of UTC.
    pub fn from_unix_ms(utc_ms: i64, offset_seconds: i32) -> Self {
        let seconds = utc_ms.div_euclid(1000) + i64::from(offset_seconds);
        let days = seconds.div_euclid(86_400);
        let of_day = seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Self {
            year,
            month,
            day,
            hour: (of_day / 3600) as u8,
            minute: (of_day % 3600 / 60) as u8,
            second: (of_day % 60) as u8,
        }
    }

    /// Whether every field is in range for its calendar month.
    pub fn is_valid(&self) -> bool {
        (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.hour < 24
            && self.minute < 60
            && self.second < 60
    }
}

/// `utc_ms` as an RFC 3339 UTC timestamp with milliseconds, such as
/// `2026-12-09T14:00:00.001Z`, the form both tools write.
pub fn format_rfc3339_ms(utc_ms: i64) -> String {
    let time = LocalDateTime::from_unix_ms(utc_ms, 0);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        time.year,
        time.month,
        time.day,
        time.hour,
        time.minute,
        time.second,
        utc_ms.rem_euclid(1000)
    )
}

/// Milliseconds after the Unix epoch for an RFC 3339 timestamp such as
/// `2026-12-09T14:00:00.123Z` or `2026-12-09T09:00:00-05:00`. Fractions past
/// milliseconds are dropped. Anything else is `None`.
pub fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes.len() > 64 {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let time = LocalDateTime {
        year: i32::try_from(digits(0..4)?).ok()?,
        month: u8::try_from(digits(5..7)?).ok()?,
        day: u8::try_from(digits(8..10)?).ok()?,
        hour: u8::try_from(digits(11..13)?).ok()?,
        minute: u8::try_from(digits(14..16)?).ok()?,
        second: u8::try_from(digits(17..19)?).ok()?,
    };
    if !time.is_valid() {
        return None;
    }
    let mut at = 19;
    let mut millis = 0_i64;
    if bytes[at] == b'.' {
        let start = at + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == start {
            return None;
        }
        let fraction = &text[start..end.min(start + 3)];
        millis = fraction.parse::<i64>().ok()? * 10_i64.pow(3 - fraction.len() as u32);
        at = end;
    }
    let offset_seconds = match bytes.get(at)? {
        b'Z' | b'z' if at + 1 == bytes.len() => 0,
        sign @ (b'+' | b'-') if at + 6 == bytes.len() && bytes[at + 3] == b':' => {
            let hours = digits(at + 1..at + 3)?;
            let minutes = digits(at + 4..at + 6)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let seconds = hours * 3600 + minutes * 60;
            if *sign == b'-' { -seconds } else { seconds }
        }
        _ => return None,
    };
    let days = days_from_civil(time.year, time.month, time.day);
    let seconds = days * 86_400
        + i64::from(time.hour) * 3600
        + i64::from(time.minute) * 60
        + i64::from(time.second)
        - offset_seconds;
    seconds.checked_mul(1000)?.checked_add(millis)
}

/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as i32, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatted_timestamps_parse_back() {
        assert_eq!(
            format_rfc3339_ms(1_796_824_800_001),
            "2026-12-09T14:00:00.001Z"
        );
        assert_eq!(format_rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        for ms in [0, 1, 999, 1_709_164_800_123, 1_796_824_800_001, -1] {
            assert_eq!(parse_rfc3339_ms(&format_rfc3339_ms(ms)), Some(ms));
        }
    }

    #[test]
    fn epoch_offsets_cross_day_boundaries() {
        let at = |ms, offset| LocalDateTime::from_unix_ms(ms, offset);
        assert_eq!(
            at(0, 0),
            LocalDateTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0
            }
        );
        // 2026-12-09T14:00:00Z
        let ms = 1_796_824_800_000;
        assert_eq!(
            at(ms, 0),
            LocalDateTime {
                year: 2026,
                month: 12,
                day: 9,
                hour: 14,
                minute: 0,
                second: 0
            }
        );
        assert_eq!(
            at(ms, -15 * 3600),
            LocalDateTime {
                year: 2026,
                month: 12,
                day: 8,
                hour: 23,
                minute: 0,
                second: 0
            }
        );
        assert_eq!(
            at(1_709_164_800_000, 0),
            LocalDateTime {
                year: 2024,
                month: 2,
                day: 29,
                hour: 0,
                minute: 0,
                second: 0
            }
        );
        assert_eq!(at(-1000, 0).year, 1969);
        assert!(
            !LocalDateTime {
                year: 2025,
                month: 2,
                day: 29,
                hour: 0,
                minute: 0,
                second: 0
            }
            .is_valid()
        );
    }

    #[test]
    fn rfc3339_timestamps_parse_to_unix_milliseconds() {
        assert_eq!(
            parse_rfc3339_ms("2026-12-09T14:00:00Z"),
            Some(1_796_824_800_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-09T14:00:00.123Z"),
            Some(1_796_824_800_123)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-09T14:00:00.1234567Z"),
            Some(1_796_824_800_123)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-09T09:00:00.5-05:00"),
            Some(1_796_824_800_500)
        );
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("1969-12-31T23:59:59Z"), Some(-1000));
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
        for bad in [
            "",
            "2026-12-09",
            "2026-12-09T14:00:00",
            "2026-02-30T14:00:00Z",
            "2026-12-09T24:00:00Z",
            "2026-12-09T14:00:00.Z",
            "2026-12-09T14:00:00+5:00",
            "2026-12-09T14:00:00Zjunk",
            "２０２６-12-09T14:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }
}
