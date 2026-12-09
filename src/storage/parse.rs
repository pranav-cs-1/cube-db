//! Value parsing used by ingestion and by query literal validation.

use crate::timeutil::parse_datetime;

/// Tokens interpreted as NULL in CSV input.
pub fn is_null_token(s: &str) -> bool {
    matches!(s, "" | "NULL" | "null" | "Null" | "\\N")
}

/// Integers without a leading `+` or leading zeros (so "007" stays a string, e.g. zip codes).
pub fn parse_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s).as_bytes();
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || (digits.len() > 1 && digits[0] == b'0') {
        return None;
    }
    s.parse().ok()
}

/// Lenient float parsing for CSV ingest. It accepts plain decimal notation, with no `inf`/`nan`
/// words and no leading zeros on the integer part.
pub fn parse_float(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'-' | b'+' | b'e' | b'E')) {
        return None;
    }
    let int_part = s.trim_start_matches(['-', '+']).as_bytes();
    if int_part.len() > 1 && int_part[0] == b'0' && int_part[1].is_ascii_digit() {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "TRUE" | "True" => Some(true),
        "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Looser boolean parsing used when a column is declared boolean in the model.
pub fn parse_bool_lenient(s: &str) -> Option<bool> {
    parse_bool(s).or_else(|| match s.to_ascii_lowercase().as_str() {
        "1" | "t" | "y" | "yes" => Some(true),
        "0" | "f" | "n" | "no" => Some(false),
        _ => None,
    })
}

/// A timestamp in UTC milliseconds. Values without an offset are taken to be UTC.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    parse_datetime(s).map(|p| p.utc_ms())
}

/// Like [`parse_timestamp`] but also accepts Unix epoch numbers (seconds or milliseconds),
/// used when a column is declared as `time` in the model.
pub fn parse_timestamp_lenient(s: &str) -> Option<i64> {
    parse_timestamp(s).or_else(|| {
        let n: i64 = s.parse().ok()?;
        // Heuristic. Values below 1e11 are seconds (that is up to year 5138).
        Some(if n.abs() < 100_000_000_000 { n * 1000 } else { n })
    })
}

/// Validates a number the way JSON writes one, as the Cube spec requires for filter values.
/// The accepted form is `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`.
pub fn is_json_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(c) if c.is_ascii_digit() => {
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return false,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == b.len()
}

/// Renders a float the way users expect to read it back ("3" rather than "3.0").
pub fn format_float(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_number_rules_match_cube_spec() {
        for ok in ["42", "-42", "0", "1.5", "-0.5", "1e3", "1.5E-10"] {
            assert!(is_json_number(ok), "{ok}");
        }
        for bad in [
            "+42", "042", " 42", "", ".5", "5.", "1,5", "0x1F", "0o17", "0b101", "1_000", "NaN", "Infinity",
            "-Infinity", "true",
        ] {
            assert!(!is_json_number(bad), "{bad}");
        }
    }

    #[test]
    fn ints_keep_leading_zero_strings() {
        assert_eq!(parse_int("123"), Some(123));
        assert_eq!(parse_int("-5"), Some(-5));
        assert_eq!(parse_int("0"), Some(0));
        assert_eq!(parse_int("007"), None);
        assert_eq!(parse_int("+5"), None);
        assert_eq!(parse_float("007.5"), None);
        assert_eq!(parse_float("0.5"), Some(0.5));
        assert_eq!(parse_float("inf"), None);
    }

    #[test]
    fn lenient_timestamps() {
        assert_eq!(parse_timestamp_lenient("1700000000"), Some(1_700_000_000_000));
        assert_eq!(parse_timestamp_lenient("1700000000000"), Some(1_700_000_000_000));
        assert_eq!(parse_timestamp_lenient("1970-01-01T00:00:01Z"), Some(1000));
    }
}
