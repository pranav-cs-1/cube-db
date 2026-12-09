//! Relative date ranges ("today", "last 7 days", "this quarter", "from 3 days ago to now").
//!
//! Semantics follow Cube. `last N <unit>` covers the N complete units before the current one
//! (the current period is excluded). `this <unit>` is the current period. `from ... to ...`
//! ranges are anchored at the current instant. Weeks start on Monday.

use chrono::{Datelike, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

fn unit(word: &str) -> Option<Unit> {
    Some(match word.trim_end_matches('s') {
        "second" | "sec" => Unit::Second,
        "minute" | "min" => Unit::Minute,
        "hour" => Unit::Hour,
        "day" => Unit::Day,
        "week" => Unit::Week,
        "month" => Unit::Month,
        "quarter" => Unit::Quarter,
        "year" => Unit::Year,
        _ => return None,
    })
}

fn number(word: &str) -> Option<i64> {
    word.parse().ok().or(match word {
        "a" | "an" | "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "ten" => Some(10),
        "twelve" => Some(12),
        _ => None,
    })
}

fn start_of(u: Unit, t: NaiveDateTime) -> NaiveDateTime {
    let d = t.date();
    let midnight = |d: NaiveDate| d.and_time(NaiveTime::MIN);
    match u {
        Unit::Second => t.with_nanosecond(0).unwrap(),
        Unit::Minute => t.with_nanosecond(0).unwrap().with_second(0).unwrap(),
        Unit::Hour => t.with_nanosecond(0).unwrap().with_second(0).unwrap().with_minute(0).unwrap(),
        Unit::Day => midnight(d),
        Unit::Week => midnight(d - Duration::days(d.weekday().num_days_from_monday() as i64)),
        Unit::Month => midnight(d.with_day(1).unwrap()),
        Unit::Quarter => midnight(NaiveDate::from_ymd_opt(d.year(), (d.month0() / 3) * 3 + 1, 1).unwrap()),
        Unit::Year => midnight(NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap()),
    }
}

fn add(u: Unit, t: NaiveDateTime, n: i64) -> Option<NaiveDateTime> {
    let months = |m: i64| {
        if m >= 0 {
            t.checked_add_months(Months::new(m as u32))
        } else {
            t.checked_sub_months(Months::new((-m) as u32))
        }
    };
    match u {
        Unit::Second => t.checked_add_signed(Duration::seconds(n)),
        Unit::Minute => t.checked_add_signed(Duration::minutes(n)),
        Unit::Hour => t.checked_add_signed(Duration::hours(n)),
        Unit::Day => t.checked_add_signed(Duration::days(n)),
        Unit::Week => t.checked_add_signed(Duration::weeks(n)),
        Unit::Month => months(n),
        Unit::Quarter => months(3 * n),
        Unit::Year => months(12 * n),
    }
}

/// Parses a relative range against the wall-clock time `now` and returns an inclusive
/// (start, end) pair with millisecond precision.
pub fn parse(s: &str, now: NaiveDateTime) -> Option<(NaiveDateTime, NaiveDateTime)> {
    let lower = s.trim().to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let ms = Duration::milliseconds(1);
    let period = |u: Unit, offset: i64, count: i64| -> Option<(NaiveDateTime, NaiveDateTime)> {
        let base = start_of(u, now);
        let start = add(u, base, offset)?;
        Some((start, add(u, start, count)? - ms))
    };
    match words.as_slice() {
        ["today"] => period(Unit::Day, 0, 1),
        ["yesterday"] => period(Unit::Day, -1, 1),
        ["tomorrow"] => period(Unit::Day, 1, 1),
        ["this", u] => period(unit(u)?, 0, 1),
        ["last", u] => period(unit(u)?, -1, 1),
        ["next", u] => period(unit(u)?, 1, 1),
        ["last", n, u] => {
            let n = number(n)?;
            period(unit(u)?, -n, n)
        }
        ["next", n, u] => period(unit(u)?, 1, number(n)?),
        ["from", n, u, "ago", "to", "now"] => Some((add(unit(u)?, now, -number(n)?)?, now)),
        ["from", "now", "to", n, u, "from", "now"] => Some((now, add(unit(u)?, now, number(n)?)?)),
        [n, u, "ago"] => {
            let t = add(unit(u)?, now, -number(n)?)?;
            Some((t, t))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> NaiveDateTime {
        // A Wednesday.
        NaiveDate::from_ymd_opt(2024, 5, 15).unwrap().and_hms_opt(13, 30, 0).unwrap()
    }

    fn fmt(r: (NaiveDateTime, NaiveDateTime)) -> (String, String) {
        (r.0.format("%Y-%m-%d %H:%M:%S%.3f").to_string(), r.1.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
    }

    #[test]
    fn named_periods() {
        assert_eq!(fmt(parse("today", now()).unwrap()), ("2024-05-15 00:00:00.000".into(), "2024-05-15 23:59:59.999".into()));
        assert_eq!(fmt(parse("yesterday", now()).unwrap()).0, "2024-05-14 00:00:00.000");
        assert_eq!(fmt(parse("this week", now()).unwrap()).0, "2024-05-13 00:00:00.000");
        assert_eq!(fmt(parse("last month", now()).unwrap()), ("2024-04-01 00:00:00.000".into(), "2024-04-30 23:59:59.999".into()));
        assert_eq!(fmt(parse("this quarter", now()).unwrap()).0, "2024-04-01 00:00:00.000");
        assert_eq!(fmt(parse("last year", now()).unwrap()).1, "2023-12-31 23:59:59.999");
    }

    #[test]
    fn counted_periods() {
        assert_eq!(fmt(parse("last 7 days", now()).unwrap()), ("2024-05-08 00:00:00.000".into(), "2024-05-14 23:59:59.999".into()));
        assert_eq!(fmt(parse("last 6 months", now()).unwrap()), ("2023-11-01 00:00:00.000".into(), "2024-04-30 23:59:59.999".into()));
        assert_eq!(fmt(parse("next 2 weeks", now()).unwrap()), ("2024-05-20 00:00:00.000".into(), "2024-06-02 23:59:59.999".into()));
        assert_eq!(fmt(parse("from 3 days ago to now", now()).unwrap()).0, "2024-05-12 13:30:00.000");
        assert_eq!(fmt(parse("from now to 2 weeks from now", now()).unwrap()).1, "2024-05-29 13:30:00.000");
        assert!(parse("sometime soon", now()).is_none());
    }
}
