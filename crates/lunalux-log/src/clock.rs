//! Wall-clock stamps, computed rather than shelled out for.
//!
//! `lunalux-bench`'s `clock.rs` asks `date(1)` because its folder names
//! have to keep matching ones already on disk in local time. This crate
//! cannot: a record is stamped on the writer thread for every line it
//! writes, and a subprocess per line is not a cost a diagnostics file may
//! impose on the run it is describing.
//!
//! So everything here is UTC and arithmetic. UTC is also the right answer
//! for the job L-01 gives the file — it is read on *another* machine, in
//! another time zone, next to a file from a third — and `Z` says so on
//! every line.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch, or 0 if the system clock is before
/// it (which only happens on a machine whose clock has not been set).
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// An instant with milliseconds: `2026-09-01T12:43:00.250Z`.
///
/// Milliseconds are not decoration: the ticks in this file are one a
/// second and the events between them are not, so ordering two records
/// inside the same second is a question a reader will actually ask.
pub fn iso8601_ms(unix_ms: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_utc(unix_ms / 1000);
    let ms = unix_ms % 1000;
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// The stamp a log file is named with: `2026-09-01T12-43-00Z`.
///
/// The brief's example spelling, with the colons a filename cannot
/// portably carry replaced by dashes, and second resolution — one file per
/// run, and two runs of the same tool in the same second are separated by
/// the suffix the writer adds rather than by a longer stamp.
pub fn file_stamp(unix_ms: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_utc(unix_ms / 1000);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}-{mi:02}-{s:02}Z")
}

/// Seconds-since-epoch to a civil UTC date, by Howard Hinnant's
/// `civil_from_days`. The same algorithm `lunalux-bench` falls back to,
/// deliberately: two files describing one run should not disagree about
/// what day it was because they computed the date differently.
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
    fn the_epoch_is_the_epoch() {
        assert_eq!(iso8601_ms(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn a_known_instant_round_trips() {
        // 2026-09-01T12:43:00Z is 1788266580 seconds after the epoch —
        // the brief's own example, so the filename it shows is the
        // filename this produces.
        assert_eq!(iso8601_ms(1_788_266_580_250), "2026-09-01T12:43:00.250Z");
        assert_eq!(file_stamp(1_788_266_580_250), "2026-09-01T12-43-00Z");
    }

    #[test]
    fn leap_days_are_not_off_by_one() {
        // 2024-02-29T00:00:00Z — a leap day in a leap year that is also a
        // multiple of four but not a century, which is where a naive
        // conversion goes wrong.
        assert_eq!(iso8601_ms(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        // 2000-03-01T00:00:00Z — the century that *is* a leap year, the
        // other half of the rule.
        assert_eq!(iso8601_ms(951_868_800_000), "2000-03-01T00:00:00.000Z");
    }

    #[test]
    fn file_stamps_sort_chronologically_as_text() {
        // Rotation keeps the newest few by sorting filenames, so this is
        // load-bearing rather than cosmetic.
        let mut stamps = [
            file_stamp(1_788_266_580_000),
            file_stamp(1_709_164_800_000),
            file_stamp(1_788_266_581_000),
        ];
        stamps.sort();
        assert_eq!(
            stamps,
            [
                "2024-02-29T00-00-00Z",
                "2026-09-01T12-43-00Z",
                "2026-09-01T12-43-01Z"
            ]
        );
    }

    #[test]
    fn a_filename_stamp_has_nothing_a_filesystem_dislikes() {
        let stamp = file_stamp(unix_ms());
        assert!(!stamp.contains(':'), "{stamp} has a colon in it");
        assert!(!stamp.contains('/'), "{stamp} has a slash in it");
    }
}
