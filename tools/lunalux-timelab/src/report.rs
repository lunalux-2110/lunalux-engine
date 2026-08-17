//! The envelope every `--json` run is wrapped in.
//!
//! A measurement is worthless without the machine and moment that produced
//! it (timing-research.md: findings state setup, method, numbers, date,
//! hardware). Every subcommand's JSON therefore carries the same header.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::Json;

/// Wraps one subcommand's results with tool identity, timestamp, machine
/// state and the exact configuration that produced them.
pub fn envelope(command: &str, machine: Json, config: Json, results: Json) -> Json {
    Json::obj([
        ("tool", Json::str("lunalux-timelab")),
        ("tool_version", Json::str(env!("CARGO_PKG_VERSION"))),
        ("command", Json::str(command)),
        ("started_utc", Json::str(utc_now())),
        ("machine", machine),
        ("config", config),
        ("results", results),
    ])
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_utc(secs)
}

/// Formats a Unix timestamp as RFC 3339 UTC.
///
/// Hand-rolled rather than pulling in a date crate for one line of output:
/// the civil-from-days conversion below is Howard Hinnant's standard
/// algorithm (`chrono`-the-C++-proposal, `civil_from_days`), which is exact
/// for the proleptic Gregorian calendar.
pub fn format_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        secs_of_day / 3600,
        (secs_of_day / 60) % 60,
        secs_of_day % 60
    )
}

/// Days since 1970-01-01 to `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_formats_as_1970() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn known_timestamps_round_trip() {
        // Values cross-checked against `date -u -r <secs>`.
        assert_eq!(format_utc(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(format_utc(1_755_302_400), "2025-08-16T00:00:00Z");
    }

    #[test]
    fn leap_day_is_handled() {
        // 2024-02-29T12:00:00Z
        assert_eq!(format_utc(1_709_208_000), "2024-02-29T12:00:00Z");
    }

    #[test]
    fn pre_epoch_times_do_not_panic() {
        assert_eq!(format_utc(-1), "1969-12-31T23:59:59Z");
    }
}
