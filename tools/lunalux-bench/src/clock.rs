//! Timestamps, in the two shapes the bench uses: the folder name a run is
//! stored under, and an ISO 8601 instant for manifests.
//!
//! Local time comes from `date`, the same way `scripts/bench-run.sh` got it
//! — the folder names have to keep matching the ones already in
//! `fixtures/validation/`, and a time zone database is not a dependency
//! worth taking for two format strings. Without `date` (not macOS, empty
//! PATH) both fall back to UTC computed from the system clock, which is
//! never wrong, only less friendly.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The stamp a results folder is named with: `20260819-193000`, local time.
pub fn folder_stamp() -> String {
    match date(&["+%Y%m%d-%H%M%S"]) {
        Some(stamp) => stamp,
        None => {
            let (y, mo, d, h, mi, s) = civil_utc(unix_ms() / 1000);
            format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
        }
    }
}

/// An instant for a manifest: `2026-08-19T19:30:00Z`.
pub fn iso8601() -> String {
    match date(&["-u", "+%Y-%m-%dT%H:%M:%SZ"]) {
        Some(stamp) => stamp,
        None => {
            let (y, mo, d, h, mi, s) = civil_utc(unix_ms() / 1000);
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
        }
    }
}

fn date(args: &[&str]) -> Option<String> {
    let out = Command::new("date").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Days-since-epoch to a civil date, by the standard `days_from_civil`
/// inverse (Howard Hinnant's algorithm). Only used when `date` is missing.
fn civil_utc(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (secs_of_day / 3600) as u32,
        (secs_of_day % 3600 / 60) as u32,
        (secs_of_day % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_stamps_are_sortable_and_the_right_shape() {
        let stamp = folder_stamp();
        assert_eq!(stamp.len(), 15, "{stamp}");
        assert_eq!(stamp.as_bytes()[8], b'-', "{stamp}");
        assert!(
            stamp.chars().filter(char::is_ascii_digit).count() == 14,
            "{stamp}"
        );
    }

    #[test]
    fn the_fallback_clock_agrees_with_known_instants() {
        // 2026-08-19T19:30:00Z and the epoch itself.
        assert_eq!(civil_utc(1_787_167_800), (2026, 8, 19, 19, 30, 0));
        assert_eq!(civil_utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil_utc(1_709_164_800), (2024, 2, 29, 0, 0, 0));
    }

    #[test]
    fn iso_instants_are_the_shape_a_manifest_expects() {
        let stamp = iso8601();
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(stamp.len(), 20, "{stamp}");
    }
}
