//! The clock of the harness: seconds since the epoch and the ISO 8601 time of
//! python's `datetime.now(UTC).isoformat()`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch, `time.time()`.
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// The date of days since the epoch (the civil calendar of H. Hinnant).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A time as `datetime.isoformat()` of an aware UTC datetime writes it:
/// `2026-11-29T12:00:00.123456+00:00`, without the fraction when it is 0.
pub fn isoformat(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs() as i64;
    let micros = since.subsec_micros();
    let (y, m, d) = civil(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (rest / 3600, rest % 3600 / 60, rest % 60);
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{fraction}+00:00")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn isoformat_as_python() {
        let t = UNIX_EPOCH + Duration::from_secs(1_795_000_000) + Duration::from_micros(123_456);
        // datetime.fromtimestamp(1795000000.123456, UTC).isoformat()
        assert_eq!(isoformat(t), "2026-11-18T11:06:40.123456+00:00");
        assert_eq!(isoformat(UNIX_EPOCH), "1970-01-01T00:00:00+00:00");
        // 2000-02-29, 11016 days after the epoch
        let leap = UNIX_EPOCH + Duration::new(951_782_400, 0);
        assert_eq!(isoformat(leap), "2000-02-29T00:00:00+00:00");
    }
}
