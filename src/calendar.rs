//! The clock as a number since the Unix epoch, calendar dates (proleptic
//! Gregorian, after Howard Hinnant's `civil_from_days` and `days_from_civil`),
//! and the RFC3339 timestamps built on them. llmux needs no more than this, so it
//! carries no time crate.

use std::time::{Duration, SystemTime};

/// Milliseconds since the epoch, 0 for a time before it.
pub(crate) fn epoch_ms(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Whole seconds since the epoch, 0 for a time before it.
pub(crate) fn epoch_secs(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn now_ms() -> u64 {
    epoch_ms(SystemTime::now())
}

pub(crate) fn now_secs() -> u64 {
    epoch_secs(SystemTime::now())
}

/// Seconds → (days, hours, minutes, seconds).
pub(crate) const fn split_secs(secs: u64) -> (u64, u64, u64, u64) {
    let mins = secs / 60;
    let hours = mins / 60;
    (hours / 24, hours % 24, mins % 60, secs % 60)
}

/// Days since the epoch → (year, month, day).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (year + i64::from(month <= 2), month, day)
}

/// (year, month, day) → days since the epoch.
pub(crate) const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let mp = (if month > 2 { month - 3 } else { month + 9 }) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// RFC3339 → `SystemTime`, with `Z` or a `±HH:MM` offset and optional fractional
/// seconds: the providers' reset times and the stamps of llmux's own log.
/// `None` on anything malformed or pre-epoch.
pub(crate) fn parse_rfc3339(s: &str) -> Option<SystemTime> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u64 = s.get(11..13)?.parse().ok()?;
    let minute: u64 = s.get(14..16)?.parse().ok()?;
    let second: u64 = s.get(17..19)?.parse().ok()?;
    if b[4] != b'-'
        || b[7] != b'-'
        || !(b[10] == b'T' || b[10] == b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Leap second: clamp :60 to :59 rather than reject.
    let second = second.min(59);

    // Optional fractional seconds.
    let mut idx = 19;
    let mut nanos: u32 = 0;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == frac_start {
            return None;
        }
        let digits = &s[frac_start..idx];
        let kept = digits.get(..digits.len().min(9))?;
        let parsed: u32 = kept.parse().ok()?;
        let scale = 10u32.pow(9 - kept.len() as u32);
        nanos = parsed.checked_mul(scale)?;
    }

    // Offset: Z / z / ±HH:MM.
    let offset_secs: i64 = match b.get(idx) {
        Some(b'Z') | Some(b'z') if idx + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) if idx + 6 == b.len() && b[idx + 3] == b':' => {
            let oh: i64 = s.get(idx + 1..idx + 3)?.parse().ok()?;
            let om: i64 = s.get(idx + 4..idx + 6)?.parse().ok()?;
            if oh > 23 || om > 59 {
                return None;
            }
            let total = oh * 3600 + om * 60;
            if *sign == b'-' {
                -total
            } else {
                total
            }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    let epoch = days * 86_400 + (hour * 3600 + minute * 60 + second) as i64 - offset_secs;
    if epoch < 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(epoch as u64, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_counts_from_the_epoch_and_stops_there() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_781_269_509_942);
        assert_eq!(epoch_ms(at), 1_781_269_509_942);
        assert_eq!(epoch_secs(at), 1_781_269_509, "never rounded up");
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!((epoch_ms(before), epoch_secs(before)), (0, 0));
        assert!(now_ms() / 1000 >= now_secs() - 1);
    }

    #[test]
    fn known_dates_both_ways() {
        for (days, date) in [
            (0, (1970, 1, 1)),
            (-1, (1969, 12, 31)),
            (19_723, (2024, 1, 1)),
            // 2024 is a leap year: Feb 29 exists.
            (19_782, (2024, 2, 29)),
            (20_620, (2026, 6, 16)),
        ] {
            assert_eq!(civil_from_days(days), date);
            assert_eq!(days_from_civil(date.0, date.1, date.2), days);
        }
    }

    #[test]
    fn seconds_split_at_each_unit() {
        for (secs, parts) in [
            (0, (0, 0, 0, 0)),
            (59, (0, 0, 0, 59)),
            (3_599, (0, 0, 59, 59)),
            (86_399, (0, 23, 59, 59)),
            (86_400 + 3_600 + 60 + 1, (1, 1, 1, 1)),
        ] {
            assert_eq!(split_secs(secs), parts);
        }
    }

    #[test]
    fn every_day_of_four_centuries_survives_the_round_trip() {
        for days in -146_097..=146_097 {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "{y}-{m}-{d}");
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn rfc3339_zulu() {
        // 2026-06-12T00:00:00Z == 1781222400 (independently computed).
        assert_eq!(
            parse_rfc3339("2026-06-12T00:00:00Z"),
            Some(at(1_781_222_400))
        );
    }

    #[test]
    fn rfc3339_epoch_origin() {
        assert_eq!(
            parse_rfc3339("1970-01-01T00:00:00Z"),
            Some(SystemTime::UNIX_EPOCH)
        );
    }

    #[test]
    fn rfc3339_fractional_seconds() {
        assert_eq!(
            parse_rfc3339("1970-01-01T00:00:01.5Z"),
            Some(SystemTime::UNIX_EPOCH + Duration::new(1, 500_000_000))
        );
        assert_eq!(
            parse_rfc3339("1970-01-01T00:00:00.000000001Z"),
            Some(SystemTime::UNIX_EPOCH + Duration::new(0, 1))
        );
    }

    #[test]
    fn rfc3339_positive_offset() {
        // 09:00 KST == 00:00 UTC.
        assert_eq!(
            parse_rfc3339("2026-06-12T09:00:00+09:00"),
            Some(at(1_781_222_400))
        );
    }

    #[test]
    fn rfc3339_negative_offset() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00-01:30"), Some(at(5_400)));
    }

    #[test]
    fn rfc3339_garbage_rejected() {
        for bad in [
            "",
            "tomorrow",
            "2026-13-01T00:00:00Z",
            "2026-06-12T25:00:00Z",
            "2026-06-12T00:00:00",      // no offset
            "2026-06-12T00:00:00+9:00", // malformed offset
            "1969-12-31T23:59:59Z",     // pre-epoch
            "2026-06-12T00:00:00.Z",    // empty fraction
        ] {
            assert!(parse_rfc3339(bad).is_none(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn rfc3339_leap_second_clamped() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:60Z"), Some(at(59)));
    }
}
