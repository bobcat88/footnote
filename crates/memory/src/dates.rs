//! The clock and the date helpers every memory module shares: one source of "now", and one reading of `YYYY-MM-DD`.

use super::{Result, bail};

const DAY: i64 = 86_400;

/// Seconds since the epoch, now.
#[must_use]
pub fn now_secs() -> i64 {
    footnote_core::now_secs_i64()
}

/// The number of days in month `m` (1..=12) of year `y`, leap years included.
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` date; `None` when it is not one.
pub(crate) fn parse_days(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if !s.is_ascii() || b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// The last second (UTC) of a `YYYY-MM-DD` day.
pub(crate) fn end_of_day(observed_at: &str) -> Option<i64> {
    parse_days(observed_at).map(|d| d * DAY + DAY - 1)
}

/// The `YYYY-MM-DD` date of a day count since 1970-01-01.
pub(crate) fn format_days(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today's date, UTC.
pub(crate) fn current_utc_date() -> String {
    format_days(now_secs().div_euclid(DAY))
}

/// Check an `observed_at` value: a date written `YYYY-MM-DD`, with a month and day that `parse_days` accepts,
/// so every saved date can be read back by recall and the lifetime checks.
pub(crate) fn date(s: &str) -> Result<()> {
    if s.len() != 10
        || !s
            .chars()
            .enumerate()
            .all(|(i, ch)| i == 4 || i == 7 || ch.is_ascii_digit())
        || parse_days(s).is_none()
    {
        bail!("`observed_at` must be a date YYYY-MM-DD");
    }
    Ok(())
}

fn parse_two_digits(b: &[u8]) -> Option<u8> {
    if b.len() == 2 && b[0].is_ascii_digit() && b[1].is_ascii_digit() {
        Some((b[0] - b'0') * 10 + (b[1] - b'0'))
    } else {
        None
    }
}

/// Whether `rest` (the suffix after `YYYY-MM-DD`) is a valid RFC 3339 time and timezone offset:
/// `[Tt ]HH:MM:SS(.frac)?(Z|z|[+-]HH:MM)`.
fn is_valid_rfc3339_time_and_offset(rest: &str) -> bool {
    let b = rest.as_bytes();
    if !rest.is_ascii() || b.len() < 10 || !matches!(b[0], b'T' | b't' | b' ') {
        return false;
    }
    if b[3] != b':' || b[6] != b':' {
        return false;
    }
    let Some(hh) = parse_two_digits(&b[1..3]) else {
        return false;
    };
    let Some(mm) = parse_two_digits(&b[4..6]) else {
        return false;
    };
    let Some(ss) = parse_two_digits(&b[7..9]) else {
        return false;
    };
    if hh > 23 || mm > 59 || ss > 60 {
        return false;
    }
    let mut pos = 9;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while b.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == frac_start {
            return false;
        }
    }
    match &b[pos..] {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            matches!(parse_two_digits(&[*h1, *h2]), Some(0..=23))
                && matches!(parse_two_digits(&[*m1, *m2]), Some(0..=59))
        }
        _ => false,
    }
}

/// Normalize an `observed_at` input to `YYYY-MM-DD`: accepts a bare `YYYY-MM-DD` date or a full
/// RFC 3339 datetime (keeping its validated `YYYY-MM-DD` calendar date).
pub(crate) fn normalize_observed_at(s: &str) -> Result<&str> {
    if s.is_ascii() && s.len() >= 10 && s.len() <= 64 {
        let day = &s[..10];
        if date(day).is_ok() && (s.len() == 10 || is_valid_rfc3339_time_and_offset(&s[10..])) {
            return Ok(day);
        }
    }
    bail!("`observed_at` must be a date YYYY-MM-DD (or RFC 3339 datetime)")
}
