//! Datetimes as the records of the python implementation hold them.
//!
//! pydantic writes a datetime in ISO 8601 with the microseconds only when they are
//! not zero and `Z` for UTC (`2026-11-29T12:00:00.123456Z`), another offset as
//! `+02:00`; it reads the other forms of ISO 8601 as well (`+00:00`, fewer digits of
//! the fraction, a date alone, a number of seconds since the epoch). A datetime
//! without an offset is naive and written without one. A [`Timestamp`] keeps the
//! instant in microseconds and the offset it was written with, so a record read
//! and written again keeps its bytes; a naive one counts as UTC for its instant.

use std::fmt::{self, Write as _};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An instant with the offset of its text, to the microsecond.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timestamp {
    /// Microseconds since the epoch, UTC.
    micros: i64,
    /// The offset of the text in minutes east of UTC.
    offset_minutes: i32,
    /// Whether the text had no offset (a naive datetime of python).
    naive: bool,
}

impl PartialOrd for Timestamp {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timestamp {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.micros.cmp(&other.micros)
    }
}

/// A text which is no datetime of ISO 8601.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid datetime {0:?}")]
pub struct TimestampError(pub String);

impl Timestamp {
    /// The instant of microseconds since the epoch, in UTC.
    #[must_use]
    pub fn from_micros(micros: i64) -> Self {
        Self {
            micros,
            offset_minutes: 0,
            naive: false,
        }
    }

    /// The instant of seconds since the epoch, in UTC, to the microsecond.
    #[must_use]
    pub fn from_secs_f64(seconds: f64) -> Self {
        Self::from_micros((seconds * 1e6).round() as i64)
    }

    /// The instant of a system time, in UTC.
    #[must_use]
    pub fn from_system(time: SystemTime) -> Self {
        let micros = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => after.as_micros() as i64,
            Err(before) => -(before.duration().as_micros() as i64),
        };
        Self::from_micros(micros)
    }

    /// Now, in UTC.
    #[must_use]
    pub fn now() -> Self {
        Self::from_system(SystemTime::now())
    }

    /// Microseconds since the epoch.
    pub fn micros(self) -> i64 {
        self.micros
    }

    /// Seconds since the epoch.
    pub fn secs_f64(self) -> f64 {
        self.micros as f64 / 1e6
    }

    /// The system time of the instant.
    pub fn system(self) -> SystemTime {
        if self.micros >= 0 {
            UNIX_EPOCH + Duration::from_micros(self.micros as u64)
        } else {
            UNIX_EPOCH - Duration::from_micros(self.micros.unsigned_abs())
        }
    }

    /// The same instant in UTC.
    #[must_use]
    pub fn utc(self) -> Self {
        Self::from_micros(self.micros)
    }

    /// Seconds from `earlier` to this instant.
    pub fn seconds_since(self, earlier: Self) -> f64 {
        (self.micros - earlier.micros) as f64 / 1e6
    }

    /// This instant moved by seconds.
    #[must_use]
    pub fn plus_secs_f64(self, seconds: f64) -> Self {
        Self {
            micros: self.micros + (seconds * 1e6).round() as i64,
            ..self
        }
    }

    /// The date and time of the day in the offset of the instant:
    /// (year, month, day, hour, minute, second, microsecond).
    fn fields(self) -> (i64, u32, u32, u32, u32, u32, u32) {
        let local = self.micros + i64::from(self.offset_minutes) * 60_000_000;
        let seconds = local.div_euclid(1_000_000);
        let micro = local.rem_euclid(1_000_000) as u32;
        let days = seconds.div_euclid(86_400);
        let second_of_day = seconds.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        (
            year,
            month,
            day,
            second_of_day / 3600,
            second_of_day / 60 % 60,
            second_of_day % 60,
            micro,
        )
    }

    /// The text pydantic writes: ISO 8601, the fraction when not zero, `Z` for UTC.
    pub fn isoformat(self) -> String {
        let (year, month, day, hour, minute, second, micro) = self.fields();
        let mut out = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
        if micro != 0 {
            let _ = write!(out, ".{micro:06}");
        }
        if !self.naive {
            if self.offset_minutes == 0 {
                out.push('Z');
            } else {
                let sign = if self.offset_minutes < 0 { '-' } else { '+' };
                let minutes = self.offset_minutes.unsigned_abs();
                let _ = write!(out, "{sign}{:02}:{:02}", minutes / 60, minutes % 60);
            }
        }
        out
    }

    /// The text python's `datetime.isoformat()` writes: the fraction when not zero
    /// and the offset as `+00:00`, none for a naive datetime.
    pub fn python_isoformat(self) -> String {
        let text = self.isoformat();
        match text.strip_suffix('Z') {
            Some(rest) => format!("{rest}+00:00"),
            None => text,
        }
    }

    /// The date and time as `strftime` with `%Y%m%d-%H%M%S` writes it (UTC).
    pub fn compact_utc(self) -> String {
        let (year, month, day, hour, minute, second, _) = self.utc().fields();
        format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
    }

    /// Parse a datetime as pydantic reads one: `YYYY-MM-DD`, `T` or a space,
    /// `HH:MM[:SS[.f]]`, then `Z`, `±HH:MM`, `±HHMM` or nothing (naive); a date
    /// alone (naive midnight); a number of seconds since the epoch (UTC).
    pub fn parse(text: &str) -> Result<Self, TimestampError> {
        let error = || TimestampError(text.to_owned());
        let bytes = text.as_bytes();
        if let Some(number) = epoch_number(text) {
            return Self::from_epoch_number(number).ok_or_else(error);
        }
        if bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-' {
            return Self::parse(&format!("{text}T00:00"));
        }
        let number = |range: std::ops::Range<usize>| -> Result<i64, TimestampError> {
            let part = text.get(range).ok_or_else(error)?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(error());
            }
            part.parse().map_err(|_| error())
        };
        if bytes.len() < 16 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' {
            return Err(error());
        }
        if bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ' {
            return Err(error());
        }
        let year = number(0..4)?;
        let month = number(5..7)?;
        let day = number(8..10)?;
        let hour = number(11..13)?;
        let minute = number(14..16)?;
        let mut at = 16;
        let mut second = 0;
        let mut micro = 0;
        if bytes.get(at) == Some(&b':') {
            second = number(at + 1..at + 3)?;
            at += 3;
            if matches!(bytes.get(at), Some(b'.' | b',')) {
                let start = at + 1;
                let mut end = start;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                if end == start {
                    return Err(error());
                }
                let digits = &text[start..end];
                let mut padded: String = digits.chars().take(6).collect();
                while padded.len() < 6 {
                    padded.push('0');
                }
                micro = padded.parse::<i64>().map_err(|_| error())?;
                at = end;
            }
        }
        let rest = &text[at..];
        let naive = rest.is_empty();
        let offset_minutes = match rest {
            "" | "Z" | "z" => 0,
            _ => {
                let sign = match rest.as_bytes()[0] {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return Err(error()),
                };
                let digits: String = rest[1..].chars().filter(|c| *c != ':').collect();
                if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(error());
                }
                let hours: i32 = digits[..2].parse().map_err(|_| error())?;
                let minutes: i32 = digits[2..].parse().map_err(|_| error())?;
                if hours > 23 || minutes > 59 {
                    return Err(error());
                }
                sign * (hours * 60 + minutes)
            }
        };
        if !(1..=12).contains(&month)
            || day < 1
            || day > i64::from(days_in_month(year, month as u32))
            || hour > 23
            || minute > 59
            || second > 59
        {
            return Err(error());
        }
        let days = days_from_civil(year, month as u32, day as u32);
        let local = ((days * 24 + hour) * 60 + minute) * 60 + second;
        let micros = (local - i64::from(offset_minutes) * 60) * 1_000_000 + micro;
        Ok(Self {
            micros,
            offset_minutes,
            naive,
        })
    }

    /// The instant of a number of seconds since the epoch as pydantic reads it:
    /// milliseconds when its magnitude exceeds `2e10`.
    fn from_epoch_number(number: f64) -> Option<Self> {
        if !number.is_finite() {
            return None;
        }
        let seconds = if number.abs() > 2e10 {
            number / 1e3
        } else {
            number
        };
        let micros = (seconds * 1e6).round();
        (micros.abs() < 9e18).then(|| Self::from_micros(micros as i64))
    }

    /// Whether the datetime had no offset.
    pub fn is_naive(self) -> bool {
        self.naive
    }
}

/// A text which is a number, which pydantic reads as seconds since the epoch.
fn epoch_number(text: &str) -> Option<f64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let plain = !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && digits.bytes().filter(|b| *b == b'.').count() <= 1
        && digits.bytes().next().is_some_and(|b| b.is_ascii_digit());
    if plain { text.parse().ok() } else { None }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.isoformat())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.isoformat())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(TimestampVisitor)
    }
}

struct TimestampVisitor;

impl serde::de::Visitor<'_> for TimestampVisitor {
    type Value = Timestamp;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a datetime")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Timestamp, E> {
        Timestamp::parse(v).map_err(E::custom)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Timestamp, E> {
        self.visit_f64(v as f64)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Timestamp, E> {
        self.visit_f64(v as f64)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Timestamp, E> {
        Timestamp::from_epoch_number(v).ok_or_else(|| E::custom(format!("invalid datetime {v}")))
    }
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date of days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_what_pydantic_writes() {
        for (text, written) in [
            ("2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z"),
            ("2026-01-02T03:04:05.000120Z", "2026-01-02T03:04:05.000120Z"),
            ("2026-01-02T03:04:05+02:00", "2026-01-02T03:04:05+02:00"),
            ("2026-01-02T03:04:05.1+00:00", "2026-01-02T03:04:05.100000Z"),
            (
                "2024-02-29 23:59:59.999999-0130",
                "2024-02-29T23:59:59.999999-01:30",
            ),
            ("1969-12-31T23:59:59.5Z", "1969-12-31T23:59:59.500000Z"),
            ("2026-01-02", "2026-01-02T00:00:00"),
            ("2026-01-02 03:04:05", "2026-01-02T03:04:05"),
            ("2026-01-02T03:04:05-00:00", "2026-01-02T03:04:05Z"),
            ("1700000000", "2023-11-14T22:13:20Z"),
        ] {
            assert_eq!(
                Timestamp::parse(text).unwrap().isoformat(),
                written,
                "{text}"
            );
        }
        let offset = Timestamp::parse("2026-01-02T03:04:05+02:00").unwrap();
        assert_eq!(offset.utc().isoformat(), "2026-01-02T01:04:05Z");
        assert_eq!(
            Timestamp::parse("2026-11-29T12:00:00Z")
                .unwrap()
                .compact_utc(),
            "20261129-120000"
        );
        assert_eq!(
            Timestamp::parse("2026-11-29T12:00:00Z")
                .unwrap()
                .python_isoformat(),
            "2026-11-29T12:00:00+00:00"
        );
        for bad in [
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "yesterday",
            "2026-01-02T03:04:05+2",
            "2026-01-02T03:04:05+24:00",
            "2026-01-02T03:04:05.Z",
        ] {
            assert!(Timestamp::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn days_round_trip() {
        for days in -800_000..800_000 {
            if days % 997 == 0 {
                let (y, m, d) = civil_from_days(days);
                assert_eq!(days_from_civil(y, m, d), days);
            }
        }
    }
}
