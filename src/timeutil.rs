//! Calendar arithmetic, timestamp parsing and formatting.
//!
//! Timestamps are stored as milliseconds since the Unix epoch (UTC). "Wall" milliseconds are the
//! same encoding applied to a local wall-clock time (i.e. without any time-zone offset applied).

use std::fmt::Write;

pub const MS_PER_SEC: i64 = 1_000;
pub const MS_PER_MIN: i64 = 60 * MS_PER_SEC;
pub const MS_PER_HOUR: i64 = 60 * MS_PER_MIN;
pub const MS_PER_DAY: i64 = 24 * MS_PER_HOUR;

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`], returning (year, month 1-12, day 1-31).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        _ => 28,
    }
}

/// A parsed ISO-8601-ish date/time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTimeParts {
    /// Wall-clock milliseconds (the written time, with no offset applied).
    pub wall_ms: i64,
    /// Explicit UTC offset in milliseconds, if the string carried one (`Z`, `+02:00`, ...).
    pub offset_ms: Option<i64>,
    /// False for date-only strings such as `2024-01-31`.
    pub has_time: bool,
}

impl DateTimeParts {
    /// The instant this represents, treating offset-less values as UTC.
    pub fn utc_ms(&self) -> i64 {
        self.wall_ms - self.offset_ms.unwrap_or(0)
    }
}

fn digits(b: &[u8]) -> Option<u32> {
    if b.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u32;
    }
    Some(v)
}

/// Parses `YYYY-MM-DD`, optionally followed by `[T ]HH:MM[:SS[.fff]]` and an offset
/// (`Z`, `+HH:MM`, `+HHMM`, `+HH`). Hand-written because it sits on the CSV ingest hot path.
pub fn parse_datetime(s: &str) -> Option<DateTimeParts> {
    let b = s.trim().as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = digits(&b[0..4])? as i64;
    let m = digits(&b[5..7])?;
    let d = digits(&b[8..10])?;
    if !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let mut wall_ms = days_from_civil(y, m, d) * MS_PER_DAY;
    if b.len() == 10 {
        return Some(DateTimeParts { wall_ms, offset_ms: None, has_time: false });
    }
    if b[10] != b'T' && b[10] != b' ' {
        return None;
    }
    let mut i = 11;
    if b.len() < i + 5 || b[i + 2] != b':' {
        return None;
    }
    let hh = digits(&b[i..i + 2])?;
    let mi = digits(&b[i + 3..i + 5])?;
    i += 5;
    let mut ss = 0;
    let mut ms = 0;
    if i < b.len() && b[i] == b':' {
        ss = digits(b.get(i + 1..i + 3)?)?;
        i += 3;
        if i < b.len() && (b[i] == b'.' || b[i] == b',') {
            i += 1;
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == start {
                return None;
            }
            // Keep millisecond precision, padding short fractions ("5" -> 500ms).
            let frac = &b[start..i.min(start + 3)];
            ms = digits(frac)? * 10u32.pow(3 - frac.len() as u32);
        }
    }
    if hh > 23 || mi > 59 || ss > 60 {
        return None;
    }
    wall_ms += hh as i64 * MS_PER_HOUR + mi as i64 * MS_PER_MIN + ss as i64 * MS_PER_SEC + ms as i64;

    let mut offset_ms = None;
    if i < b.len() {
        match b[i] {
            b'Z' | b'z' => {
                offset_ms = Some(0);
                i += 1;
            }
            b'+' | b'-' => {
                let sign = if b[i] == b'-' { -1 } else { 1 };
                i += 1;
                let oh = digits(b.get(i..i + 2)?)?;
                i += 2;
                let mut om = 0;
                if i < b.len() && b[i] == b':' {
                    i += 1;
                }
                if i + 2 <= b.len() {
                    om = digits(&b[i..i + 2])?;
                    i += 2;
                }
                offset_ms = Some(sign * (oh as i64 * MS_PER_HOUR + om as i64 * MS_PER_MIN));
            }
            _ => return None,
        }
    }
    if i != b.len() {
        return None;
    }
    Some(DateTimeParts { wall_ms, offset_ms, has_time: true })
}

/// Formats milliseconds as `YYYY-MM-DDTHH:MM:SS.mmm` (Cube's timestamp output format).
pub fn format_ms(ms: i64) -> String {
    let mut s = String::with_capacity(23);
    write_ms(&mut s, ms);
    s
}

pub fn write_ms(out: &mut String, ms: i64) {
    let days = ms.div_euclid(MS_PER_DAY);
    let rem = ms.rem_euclid(MS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let _ = write!(
        out,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
        y,
        m,
        d,
        rem / MS_PER_HOUR,
        rem % MS_PER_HOUR / MS_PER_MIN,
        rem % MS_PER_MIN / MS_PER_SEC,
        rem % MS_PER_SEC
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for z in [-800_000, -1, 0, 1, 59, 60, 10_957, 19_000, 2_932_896] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }

    #[test]
    fn parses_common_formats() {
        let d = parse_datetime("2024-02-29").unwrap();
        assert!(!d.has_time);
        assert_eq!(format_ms(d.wall_ms), "2024-02-29T00:00:00.000");

        let d = parse_datetime("2024-02-29 13:45:10.5").unwrap();
        assert_eq!(format_ms(d.wall_ms), "2024-02-29T13:45:10.500");

        let d = parse_datetime("2024-02-29T13:45:10.123456Z").unwrap();
        assert_eq!(d.offset_ms, Some(0));
        assert_eq!(format_ms(d.utc_ms()), "2024-02-29T13:45:10.123");

        let d = parse_datetime("2024-02-29T13:45+02:00").unwrap();
        assert_eq!(format_ms(d.utc_ms()), "2024-02-29T11:45:00.000");
    }

    #[test]
    fn rejects_garbage() {
        for s in ["", "2024-13-01", "2023-02-29", "2024/01/01", "2024-01-01X", "2024-01-01T25:00", "hello"] {
            assert!(parse_datetime(s).is_none(), "{s}");
        }
    }

    #[test]
    fn formats_negative_times() {
        assert_eq!(format_ms(-1), "1969-12-31T23:59:59.999");
    }
}
