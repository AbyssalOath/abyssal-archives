//! Dates and times as text. Everything is stored and shown in UTC; the
//! formats are kept in one place because pages, files.json and the R2
//! request signature depend on them.

use std::time::SystemTime;

use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime};

const DAY: &[BorrowedFormatItem<'_>] = format_description!("[year]-[month]-[day]");
const MINUTE: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day] [hour]:[minute] UTC");
const SECOND: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second] UTC");
const AMZ: &[BorrowedFormatItem<'_>] =
    format_description!("[year][month][day]T[hour][minute][second]Z");

/// The current time, as the database stores it (UTC, no offset).
pub fn now() -> PrimitiveDateTime {
    OffsetDateTime::now_utc().in_utc()
}

/// Texts for pages. A trait, so templates can call it on a field.
pub trait DateText {
    fn in_utc(&self) -> PrimitiveDateTime;

    /// `2026-01-05`
    fn day_text(&self) -> String {
        text(self.in_utc(), DAY)
    }
    /// `2026-01-05 07:08 UTC`
    fn minute_text(&self) -> String {
        text(self.in_utc(), MINUTE)
    }
    /// `2026-01-05 07:08:09 UTC`
    fn second_text(&self) -> String {
        text(self.in_utc(), SECOND)
    }
    /// `20260105T070809Z` (x-amz-date)
    fn amz_text(&self) -> String {
        text(self.in_utc(), AMZ)
    }
}

impl DateText for Date {
    fn in_utc(&self) -> PrimitiveDateTime {
        self.midnight()
    }
}

impl DateText for PrimitiveDateTime {
    fn in_utc(&self) -> PrimitiveDateTime {
        *self
    }
}

impl DateText for OffsetDateTime {
    fn in_utc(&self) -> PrimitiveDateTime {
        let t = self.to_offset(time::UtcOffset::UTC);
        PrimitiveDateTime::new(t.date(), t.time())
    }
}

fn text(t: PrimitiveDateTime, format: &[BorrowedFormatItem<'_>]) -> String {
    t.format(format).expect("only date and time parts are used")
}

/// A file's modification time. Files can carry any value, also ones no
/// calendar date exists for; those must not take the page down.
pub fn file_time_text(t: SystemTime) -> String {
    let nanos = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i128::try_from(after.as_nanos()).ok(),
        Err(before) => i128::try_from(before.duration().as_nanos())
            .ok()
            .map(|n| -n),
    };
    nanos
        .and_then(|n| OffsetDateTime::from_unix_timestamp_nanos(n).ok())
        .map_or_else(|| "unknown".to_string(), |t| t.minute_text())
}

/// Reads `YYYY-MM-DD`; `2026-1-5` is fine too.
pub fn parse_day(s: &str) -> Option<Date> {
    let digits = |s: &str, max: usize| {
        ((1..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse())
    };
    let mut parts = s.splitn(3, '-');
    let year: i32 = digits(parts.next()?, 4)?.ok()?;
    let month: i32 = digits(parts.next()?, 2)?.ok()?;
    let day: i32 = digits(parts.next()?, 2)?.ok()?;
    let month = Month::try_from(u8::try_from(month).ok()?).ok()?;
    Date::from_calendar_date(year, month, u8::try_from(day).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use time::macros::{date, datetime};

    #[test]
    fn texts() {
        let t = datetime!(2026-01-05 07:08:09.987);
        assert_eq!(t.day_text(), "2026-01-05");
        assert_eq!(t.minute_text(), "2026-01-05 07:08 UTC");
        assert_eq!(t.second_text(), "2026-01-05 07:08:09 UTC");
        assert_eq!(t.amz_text(), "20260105T070809Z");
        assert_eq!(date!(2026 - 12 - 31).day_text(), "2026-12-31");
        // Shown in UTC, whatever offset it carries.
        assert_eq!(
            datetime!(2026-01-01 00:30 +2).minute_text(),
            "2025-12-31 22:30 UTC"
        );
    }

    #[test]
    fn release_dates() {
        assert_eq!(parse_day("2026-12-17"), Some(date!(2026 - 12 - 17)));
        assert_eq!(parse_day("2026-1-5"), Some(date!(2026 - 01 - 05)));
        assert_eq!(parse_day("2028-02-29"), Some(date!(2028 - 02 - 29)));
        for bad in [
            "",
            "2026",
            "2026-12",
            "2026-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-01-32",
            "-2026-01-01",
            "20260-01-01",
            "2026-01-01x",
            "2026-01-01-1",
            "2026-+1-01",
            "01/02/2026",
            "2026-01-0\u{661}",
        ] {
            assert_eq!(parse_day(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn file_times() {
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(file_time_text(at(0)), "1970-01-01 00:00 UTC");
        assert_eq!(file_time_text(at(1_767_596_889)), "2026-01-05 07:08 UTC");
        assert_eq!(
            file_time_text(SystemTime::UNIX_EPOCH - Duration::from_secs(60)),
            "1969-12-31 23:59 UTC"
        );
        assert_eq!(file_time_text(at(1 << 40)), "unknown", "year 36812");
    }
}
