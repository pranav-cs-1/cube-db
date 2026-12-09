//! Time granularities, time-zone conversion and date-range resolution.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, NaiveDateTime, Offset, TimeZone, Utc};
use chrono_tz::Tz;

use super::relative;
use crate::error::{Error, Result};
use crate::timeutil::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Granularity {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Granularity {
    pub const ALL: [Granularity; 8] = [
        Granularity::Second,
        Granularity::Minute,
        Granularity::Hour,
        Granularity::Day,
        Granularity::Week,
        Granularity::Month,
        Granularity::Quarter,
        Granularity::Year,
    ];

    pub fn parse(s: &str) -> Option<Granularity> {
        Self::ALL.into_iter().find(|g| g.as_str() == s)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Granularity::Second => "second",
            Granularity::Minute => "minute",
            Granularity::Hour => "hour",
            Granularity::Day => "day",
            Granularity::Week => "week",
            Granularity::Month => "month",
            Granularity::Quarter => "quarter",
            Granularity::Year => "year",
        }
    }

    pub fn help() -> String {
        let names: Vec<_> = Self::ALL.iter().map(|g| g.as_str()).collect();
        format!("Supported granularities: {}.", names.join(", "))
    }

    /// Bucket number of a wall-clock time. Buckets are consecutive integers, which lets the
    /// aggregation engine use them as dense array indexes. Weeks start on Monday (ISO).
    #[inline]
    pub fn ordinal(self, wall_ms: i64) -> i64 {
        match self {
            Granularity::Second => wall_ms.div_euclid(MS_PER_SEC),
            Granularity::Minute => wall_ms.div_euclid(MS_PER_MIN),
            Granularity::Hour => wall_ms.div_euclid(MS_PER_HOUR),
            Granularity::Day => wall_ms.div_euclid(MS_PER_DAY),
            // 1970-01-01 was a Thursday, so shift buckets to begin on Mondays.
            Granularity::Week => (wall_ms.div_euclid(MS_PER_DAY) + 3).div_euclid(7),
            Granularity::Month | Granularity::Quarter | Granularity::Year => {
                let (y, m, _) = civil_from_days(wall_ms.div_euclid(MS_PER_DAY));
                match self {
                    Granularity::Month => y * 12 + (m as i64 - 1),
                    Granularity::Quarter => y * 4 + (m as i64 - 1) / 3,
                    _ => y,
                }
            }
        }
    }

    /// Wall-clock start of bucket `ord`.
    pub fn start_ms(self, ord: i64) -> i64 {
        match self {
            Granularity::Second => ord * MS_PER_SEC,
            Granularity::Minute => ord * MS_PER_MIN,
            Granularity::Hour => ord * MS_PER_HOUR,
            Granularity::Day => ord * MS_PER_DAY,
            Granularity::Week => (ord * 7 - 3) * MS_PER_DAY,
            Granularity::Month => days_from_civil(ord.div_euclid(12), (ord.rem_euclid(12) + 1) as u32, 1) * MS_PER_DAY,
            Granularity::Quarter => {
                days_from_civil(ord.div_euclid(4), (ord.rem_euclid(4) * 3 + 1) as u32, 1) * MS_PER_DAY
            }
            Granularity::Year => days_from_civil(ord, 1, 1) * MS_PER_DAY,
        }
    }

    pub fn truncate(self, wall_ms: i64) -> i64 {
        self.start_ms(self.ordinal(wall_ms))
    }
}

/// The query time zone.
#[derive(Debug, Clone)]
pub struct TzInfo {
    pub name: String,
    /// `None` means UTC (the fast path, with no offset arithmetic at all).
    tz: Option<Tz>,
}

impl TzInfo {
    pub fn utc() -> Self {
        TzInfo { name: "UTC".into(), tz: None }
    }

    pub fn parse(name: Option<&str>) -> Result<Self> {
        match name {
            None | Some("UTC") | Some("Etc/UTC") | Some("utc") => Ok(Self::utc()),
            Some(n) => {
                let tz = Tz::from_str(n)
                    .map_err(|_| Error::query(format!("Unknown timezone '{n}'. Use a TZ database name such as America/Los_Angeles.")))?;
                Ok(TzInfo { name: n.to_string(), tz: Some(tz) })
            }
        }
    }

    pub fn is_utc(&self) -> bool {
        self.tz.is_none()
    }

    fn offset_ms(tz: &Tz, utc_ms: i64) -> i64 {
        let dt = DateTime::from_timestamp_millis(utc_ms).unwrap_or_default().naive_utc();
        tz.offset_from_utc_datetime(&dt).fix().local_minus_utc() as i64 * MS_PER_SEC
    }

    /// UTC instant -> wall clock (scalar path, see [`TzConv`] for bulk conversion).
    pub fn to_wall(&self, utc_ms: i64) -> i64 {
        match &self.tz {
            None => utc_ms,
            Some(tz) => utc_ms + Self::offset_ms(tz, utc_ms),
        }
    }

    /// Wall clock -> UTC instant. Ambiguous times take the earlier instant, and times inside a DST
    /// gap are shifted forward by the gap.
    pub fn to_utc(&self, wall_ms: i64) -> i64 {
        let Some(tz) = &self.tz else { return wall_ms };
        let naive = DateTime::from_timestamp_millis(wall_ms).unwrap_or_default().naive_utc();
        match tz.from_local_datetime(&naive).earliest() {
            Some(dt) => dt.timestamp_millis(),
            None => {
                let later = naive + chrono::Duration::hours(1);
                tz.from_local_datetime(&later).earliest().map_or(wall_ms, |dt| dt.timestamp_millis())
            }
        }
    }

    pub fn now_wall(&self, now: DateTime<Utc>) -> NaiveDateTime {
        DateTime::from_timestamp_millis(self.to_wall(now.timestamp_millis())).unwrap_or_default().naive_utc()
    }

    /// A bulk converter valid for UTC instants in `[lo, hi]` (cached per zone and range).
    pub fn converter(&self, lo: i64, hi: i64) -> Arc<TzConv> {
        let Some(tz) = self.tz else { return Arc::new(TzConv::utc()) };
        type Cache = Mutex<HashMap<(Tz, i64, i64), Arc<TzConv>>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        if let Some(c) = cache.lock().unwrap().get(&(tz, lo, hi)) {
            return c.clone();
        }
        let conv = Arc::new(TzConv::build(tz, lo, hi));
        let mut guard = cache.lock().unwrap();
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert((tz, lo, hi), conv.clone());
        conv
    }
}

/// Fast UTC -> wall-clock conversion for a bounded time range.
///
/// Offset transitions are located once (day-step scan plus binary search), then an hourly lookup
/// table answers almost every row with one array read. Hours that contain a transition fall back
/// to a binary search over the transition list.
#[derive(Debug)]
pub struct TzConv {
    /// (first UTC ms the offset applies to, offset ms), sorted.
    transitions: Vec<(i64, i64)>,
    table_start: i64,
    /// Offset in seconds per hour since `table_start`. `i32::MIN` marks hours with a transition.
    hourly: Vec<i32>,
    utc: bool,
}

impl TzConv {
    fn utc() -> Self {
        TzConv { transitions: vec![], table_start: 0, hourly: vec![], utc: true }
    }

    fn build(tz: Tz, lo: i64, hi: i64) -> Self {
        let off = |t: i64| TzInfo::offset_ms(&tz, t);
        let start = lo.saturating_sub(MS_PER_DAY);
        let end = hi.saturating_add(MS_PER_DAY);
        let mut cur = off(start);
        let mut transitions = vec![(i64::MIN, cur)];
        let mut t = start;
        while t < end {
            let next = (t + MS_PER_DAY).min(end);
            let o = off(next);
            if o != cur {
                let (mut a, mut b) = (t, next);
                while b - a > 1 {
                    let mid = a + (b - a) / 2;
                    if off(mid) == cur {
                        a = mid;
                    } else {
                        b = mid;
                    }
                }
                transitions.push((b, o));
                cur = o;
            }
            t = next;
        }
        const MAX_HOURS: i64 = 4_000_000; // ~456 years
        let hours = ((end - start) / MS_PER_HOUR + 1).min(MAX_HOURS) as usize;
        let mut hourly = Vec::with_capacity(hours);
        let mut ti = 0;
        for h in 0..hours as i64 {
            let hs = start + h * MS_PER_HOUR;
            while ti + 1 < transitions.len() && transitions[ti + 1].0 <= hs {
                ti += 1;
            }
            let inside = transitions.get(ti + 1).is_some_and(|&(ts, _)| ts < hs + MS_PER_HOUR);
            hourly.push(if inside { i32::MIN } else { (transitions[ti].1 / MS_PER_SEC) as i32 });
        }
        TzConv { transitions, table_start: start, hourly, utc: false }
    }

    #[inline]
    pub fn to_wall(&self, utc_ms: i64) -> i64 {
        if self.utc {
            return utc_ms;
        }
        let h = (utc_ms - self.table_start).div_euclid(MS_PER_HOUR);
        if h >= 0 && (h as usize) < self.hourly.len() {
            let o = self.hourly[h as usize];
            if o != i32::MIN {
                return utc_ms + o as i64 * MS_PER_SEC;
            }
        }
        let i = self.transitions.partition_point(|&(ts, _)| ts <= utc_ms);
        utc_ms + self.transitions[i.saturating_sub(1)].1
    }
}

/// An inclusive UTC range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcRange {
    pub start: i64,
    pub end: i64,
}

/// Resolves one date string to the UTC range it denotes. A date covers its whole day, a
/// timestamp is a single instant and a relative expression ("last 7 days") covers its period.
/// The bool reports whether the value was relative (so the result depends on the clock).
pub fn resolve_date(s: &str, tz: &TzInfo, now: DateTime<Utc>) -> Result<(UtcRange, bool)> {
    if let Some(p) = parse_datetime(s) {
        let range = match (p.offset_ms, p.has_time) {
            (Some(_), _) => UtcRange { start: p.utc_ms(), end: p.utc_ms() },
            (None, true) => {
                let t = tz.to_utc(p.wall_ms);
                UtcRange { start: t, end: t }
            }
            (None, false) => UtcRange { start: tz.to_utc(p.wall_ms), end: tz.to_utc(p.wall_ms + MS_PER_DAY) - 1 },
        };
        return Ok((range, false));
    }
    let (start, end) = relative::parse(s, tz.now_wall(now)).ok_or_else(|| {
        Error::query(format!(
            "Cannot parse date '{s}'. Use YYYY-MM-DD, YYYY-MM-DDTHH:mm:ss.SSS or a relative range such as 'last 7 days', 'this month', 'from 3 days ago to now'."
        ))
    })?;
    let wall = |n: NaiveDateTime| n.and_utc().timestamp_millis();
    Ok((UtcRange { start: tz.to_utc(wall(start)), end: tz.to_utc(wall(end) + 1) - 1 }, true))
}

/// Resolves a Cube `dateRange` value, which is a string or an array of one or two strings.
pub fn resolve_date_range(v: &serde_json::Value, tz: &TzInfo, now: DateTime<Utc>) -> Result<(UtcRange, bool)> {
    let strings: Vec<&str> = match v {
        serde_json::Value::String(s) => vec![s.as_str()],
        serde_json::Value::Array(items) => items
            .iter()
            .map(|i| i.as_str().ok_or_else(|| Error::query(format!("dateRange values must be strings, got {i}"))))
            .collect::<Result<_>>()?,
        other => return Err(Error::query(format!("dateRange must be a string or an array of strings, got {other}"))),
    };
    match strings.as_slice() {
        [single] => resolve_date(single, tz, now),
        [a, b] => {
            let (ra, rel_a) = resolve_date(a, tz, now)?;
            let (rb, rel_b) = resolve_date(b, tz, now)?;
            Ok((UtcRange { start: ra.start, end: rb.end }, rel_a || rel_b))
        }
        _ => Err(Error::query("dateRange must contain one or two dates")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall(s: &str) -> i64 {
        parse_datetime(s).unwrap().wall_ms
    }

    #[test]
    fn granularity_buckets() {
        let t = wall("2024-05-15T13:45:12.345");
        let cases = [
            (Granularity::Second, "2024-05-15T13:45:12.000"),
            (Granularity::Minute, "2024-05-15T13:45:00.000"),
            (Granularity::Hour, "2024-05-15T13:00:00.000"),
            (Granularity::Day, "2024-05-15T00:00:00.000"),
            (Granularity::Week, "2024-05-13T00:00:00.000"),
            (Granularity::Month, "2024-05-01T00:00:00.000"),
            (Granularity::Quarter, "2024-04-01T00:00:00.000"),
            (Granularity::Year, "2024-01-01T00:00:00.000"),
        ];
        for (g, expected) in cases {
            assert_eq!(format_ms(g.truncate(t)), expected, "{g:?}");
        }
        // Weeks of pre-epoch dates also start on Monday.
        assert_eq!(format_ms(Granularity::Week.truncate(wall("1969-12-31"))), "1969-12-29T00:00:00.000");
    }

    #[test]
    fn tz_conversion_handles_dst() {
        let tz = TzInfo::parse(Some("America/New_York")).unwrap();
        let utc = |s: &str| parse_datetime(s).unwrap().utc_ms();
        let lo = utc("2024-01-01T00:00:00Z");
        let hi = utc("2024-12-31T00:00:00Z");
        let conv = tz.converter(lo, hi);
        for s in ["2024-03-10T06:59:59Z", "2024-03-10T07:00:00Z", "2024-07-01T12:00:00Z", "2024-11-03T05:30:00Z", "2024-11-03T06:00:00Z"] {
            assert_eq!(conv.to_wall(utc(s)), tz.to_wall(utc(s)), "{s}");
        }
        assert_eq!(format_ms(conv.to_wall(utc("2024-07-01T12:00:00Z"))), "2024-07-01T08:00:00.000");
        assert_eq!(tz.to_utc(wall("2024-07-01T08:00:00")), utc("2024-07-01T12:00:00Z"));
    }

    #[test]
    fn date_ranges() {
        let tz = TzInfo::utc();
        let now = Utc::now();
        let (r, rel) = resolve_date_range(&serde_json::json!(["2024-01-01", "2024-01-31"]), &tz, now).unwrap();
        assert!(!rel);
        assert_eq!(format_ms(r.start), "2024-01-01T00:00:00.000");
        assert_eq!(format_ms(r.end), "2024-01-31T23:59:59.999");
        let (_, rel) = resolve_date_range(&serde_json::json!("last 7 days"), &tz, now).unwrap();
        assert!(rel);
        assert!(resolve_date_range(&serde_json::json!("someday"), &tz, now).is_err());
    }
}
