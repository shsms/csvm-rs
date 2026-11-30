//! Minimal timestamp parsing — no dependency. Parses common ISO-8601 /
//! `yyyy-mm-dd[[ T]HH:MM[:SS[.fff]][Z|±HH:MM]]` strings to epoch seconds (UTC)
//! and formats epoch seconds back to `yyyy-mm-dd HH:MM:SS`. Used so `graph
//! scatter`/`line`/`heatmap` can plot a string timestamp column on a true time
//! axis instead of by row order, and by the `epoch()` expression function.

/// Days from the civil date to 1970-01-01 (Howard Hinnant's algorithm; proleptic
/// Gregorian, no leap seconds). `m` is 1..=12.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The number of days in month `m` of year `y`; 0 for a month outside 1..=12.
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    }
}

/// `s` as a number when it is ASCII digits only and its length is in `width`.
fn digits(s: &str, width: std::ops::RangeInclusive<usize>) -> Option<i64> {
    if !width.contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Inverse of [`days_from_civil`]: civil `(y, m, d)` from days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parse a timestamp to epoch seconds (UTC), or `None` if `s` isn't a
/// recognizable date/time; then `epoch()` aborts, and a scatter, line or
/// heatmap chart whose x column has such a cell and no numbers plots that
/// column by row order. Accepts `yyyy-mm-dd`, optionally followed by `T`/space
/// and `HH:MM[:SS[.fff]]`, and after the time optionally `Z` or
/// `±HH:MM`/`±HHMM`/`±HH`. A date or time with no zone is UTC.
///
/// Each field is digits with no sign: the year 4 to 6 of them, so a
/// dash-separated category (`a-b-c`) isn't mistaken for a date; the month, day,
/// hour and minute 1 or 2; the seconds 1 or 2, optionally followed by `.` and
/// one or more digits. A zone's hours are 1 or 2 digits (exactly 2 in
/// `±HHMM`) and its minutes 2.
///
/// The day must exist in its month, the hour must be at most 23, the minute at
/// most 59, the seconds below 61, and a zone must be within ±14:00.
pub fn parse_epoch(s: &str) -> Option<f64> {
    let s = s.trim();
    let (date, rest) = match s.find(['T', ' ']) {
        Some(i) => (&s[..i], Some(s[i + 1..].trim())),
        None => (s, None),
    };

    let mut dp = date.split('-');
    let y = digits(dp.next()?, 4..=6)?;
    let mo = digits(dp.next()?, 1..=2)?;
    let d = digits(dp.next()?, 1..=2)?;
    if dp.next().is_some() || !(1..=days_in_month(y, mo)).contains(&d) {
        return None;
    }

    let (mut hh, mut mi, mut ss, mut tz) = (0i64, 0i64, 0f64, 0i64);
    if let Some(rest) = rest {
        let (time, tzs): (&str, Option<&str>) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
            (t, None)
        } else if let Some(i) = rest.find(['+', '-']) {
            (&rest[..i], Some(&rest[i..]))
        } else {
            (rest, None)
        };

        let mut tp = time.split(':');
        hh = digits(tp.next()?, 1..=2)?;
        mi = digits(tp.next()?, 1..=2)?;
        if let Some(sec) = tp.next() {
            let (whole, frac) = sec.split_once('.').unwrap_or((sec, "0"));
            digits(whole, 1..=2)?;
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            ss = sec.parse().ok()?;
        }
        if tp.next().is_some() || !(0..=23).contains(&hh) || !(0..=59).contains(&mi) {
            return None;
        }
        if !(0.0..61.0).contains(&ss) {
            return None;
        }

        if let Some(tzs) = tzs {
            let sign = if tzs.starts_with('-') { -1 } else { 1 };
            let body = &tzs[1..];
            let (th, tm) = if let Some((a, b)) = body.split_once(':') {
                (digits(a, 1..=2)?, digits(b, 2..=2)?)
            } else if body.len() == 4 {
                (
                    digits(body.get(..2)?, 2..=2)?,
                    digits(body.get(2..)?, 2..=2)?,
                )
            } else {
                (digits(body, 1..=2)?, 0)
            };
            if tm > 59 || th * 60 + tm > 14 * 60 {
                return None;
            }
            tz = sign * (th * 3600 + tm * 60);
        }
    }

    let days = days_from_civil(y, mo, d);
    Some(days as f64 * 86400.0 + hh as f64 * 3600.0 + mi as f64 * 60.0 + ss - tz as f64)
}

/// Format epoch seconds (UTC) as `yyyy-mm-dd HH:MM:SS`, for chart axis labels.
pub fn format_epoch(secs: f64) -> String {
    let total = secs.floor() as i64;
    let (days, rem) = (total.div_euclid(86400), total.rem_euclid(86400));
    let (y, m, d) = civil_from_days(days);
    let (hh, mi, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mi:02}:{ss:02}")
}

/// Format just the time-of-day (UTC) as `HH:MM:SS` — for axis labels when every
/// tick falls on the same calendar day, so the date isn't repeated.
pub fn format_time(secs: f64) -> String {
    let rem = (secs.floor() as i64).rem_euclid(86400);
    format!("{:02}:{:02}:{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Whether two epochs fall on the same UTC calendar day.
pub fn same_day(a: f64, b: f64) -> bool {
    (a.floor() as i64).div_euclid(86400) == (b.floor() as i64).div_euclid(86400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_epochs() {
        assert_eq!(parse_epoch("1970-01-01"), Some(0.0));
        assert_eq!(parse_epoch("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_epoch("2024-01-01"), Some(1_704_067_200.0));
        // Space separator + explicit UTC offset (the user's format).
        assert_eq!(
            parse_epoch("2024-01-01 00:00:00+00:00"),
            Some(1_704_067_200.0)
        );
        // A +05:30 zone is 5.5h earlier in UTC.
        assert_eq!(
            parse_epoch("2024-01-01T05:30:00+05:30"),
            Some(1_704_067_200.0)
        );
        // Fractional seconds, one-digit seconds, and a leap second.
        assert_eq!(parse_epoch("2024-01-01T00:00:00.5Z"), Some(1_704_067_200.5));
        assert_eq!(parse_epoch("2024-01-01T00:00:5"), Some(1_704_067_205.0));
        assert_eq!(parse_epoch("2024-01-01T00:00:60"), Some(1_704_067_260.0));
    }

    #[test]
    fn rejects_non_timestamps() {
        assert_eq!(parse_epoch("hello"), None);
        assert_eq!(parse_epoch("42"), None); // a plain number isn't a date
        assert_eq!(parse_epoch("1-2-3"), None); // short year ⇒ a category, not a date
        assert_eq!(parse_epoch("2024-13-01"), None); // bad month
        assert_eq!(parse_epoch("2024-01-01T25:00"), None); // bad hour
        assert_eq!(parse_epoch(""), None);
        // A day past the month's end, leap years included.
        assert_eq!(parse_epoch("2026-02-29"), None);
        assert_eq!(parse_epoch("2026-04-31"), None);
        assert_eq!(parse_epoch("1900-02-29"), None);
        assert!(parse_epoch("2024-02-29").is_some());
        assert!(parse_epoch("2000-02-29").is_some());
        // A signed or over-wide field.
        for s in [
            "+2024-01-01",
            "2024-+1-01",
            "2024-01-001",
            "2024-001-01",
            "2024-01-01T+5:00",
            "2024-01-01T00:000",
            "2024-01-01T00:00:005",
            "2024-01-01T00:00:5e1",
            "2024-01-01T00:00:.5",
            "2024-01-01T00:00:5.",
            "2024-01-01T00:00:0.5e1",
            "2024-01-01T24:00",
            "2024-01-01T00:60",
            "2024-01-01T00:00:61",
            "2024-01-01T",
        ] {
            assert_eq!(parse_epoch(s), None, "{s}");
        }
        // A zone past ±14:00, or not hours and minutes.
        for (zone, ok) in [
            ("+14:01", false),
            ("-15", false),
            ("+99:99", false),
            ("+05:-30", false),
            ("+-5", false),
            ("+00:60", false),
            ("+0060", false),
            ("+05:3", false),
            ("+14", true),
            ("-14:00", true),
            ("-0800", true),
        ] {
            let parsed = parse_epoch(&format!("2026-01-01 00:00{zone}"));
            assert_eq!(parsed.is_some(), ok, "{zone}");
        }
    }

    #[test]
    fn rejects_non_ascii_and_huge_fields() {
        for s in [
            "2026-01-01 00:00+1é3",
            "2026-01-01 00:00+1€",
            "9000000000000000000-01-01",
            "2026-01-01 00:00+9999999999999999:00",
            "2026-01-01 00:00+00:999999999999999999",
            "2026-01-01 00:00+2562047788015215:59",
            "2026-01-01 00:00+-9223372036854775808",
        ] {
            assert_eq!(parse_epoch(s), None, "{s}");
        }
        assert!(parse_epoch("999999-12-31T23:59:59-13:59").is_some());
    }

    #[test]
    fn format_round_trips() {
        for ts in [
            "1970-01-01 00:00:00",
            "2024-01-01 00:00:00",
            "2026-06-15 11:56:40",
        ] {
            let e = parse_epoch(ts).unwrap();
            assert_eq!(format_epoch(e), ts, "round-trip {ts}");
        }
    }

    #[test]
    fn time_of_day_and_same_day() {
        let a = parse_epoch("2024-01-01T08:30:15Z").unwrap();
        let b = parse_epoch("2024-01-01T20:00:00Z").unwrap();
        let c = parse_epoch("2024-01-02T00:00:00Z").unwrap();
        assert_eq!(format_time(a), "08:30:15");
        assert!(same_day(a, b));
        assert!(!same_day(a, c));
    }
}
