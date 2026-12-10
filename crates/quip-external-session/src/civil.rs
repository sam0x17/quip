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
}
