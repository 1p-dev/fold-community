//! Shared utility functions.

use chrono::{DateTime, NaiveDateTime, Utc};

/// Parse a datetime string from the database or an external API into `DateTime<Utc>`.
///
/// Accepts RFC 3339 (`2026-07-03T12:34:56Z`) and SQLite's `datetime('now')`
/// format (`2026-07-03 12:34:56`, implicitly UTC). Falls back to the Unix
/// epoch so a missing or corrupt value is detectable by consumers instead of
/// masquerading as a freshly-generated timestamp.
pub fn parse_datetime(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| {
            NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").map(|ndt| ndt.and_utc())
        })
        .unwrap_or_else(|_| {
            tracing::warn!(value = %s, "unparseable datetime; falling back to Unix epoch");
            DateTime::<Utc>::UNIX_EPOCH
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn parses_sqlite_default_format() {
        assert_eq!(
            parse_datetime("2026-07-03 12:34:56"),
            Utc.with_ymd_and_hms(2026, 7, 3, 12, 34, 56).unwrap()
        );
    }

    #[test]
    fn parses_sqlite_format_with_fractional_seconds() {
        assert_eq!(
            parse_datetime("2026-07-03 12:34:56.789"),
            Utc.with_ymd_and_hms(2026, 7, 3, 12, 34, 56).unwrap()
                + chrono::Duration::milliseconds(789)
        );
    }

    #[test]
    fn parses_rfc3339() {
        assert_eq!(
            parse_datetime("2026-07-03T12:34:56Z"),
            Utc.with_ymd_and_hms(2026, 7, 3, 12, 34, 56).unwrap()
        );
        assert_eq!(
            parse_datetime("2026-07-03T12:34:56+02:00"),
            Utc.with_ymd_and_hms(2026, 7, 3, 10, 34, 56).unwrap()
        );
    }

    #[test]
    fn falls_back_to_unix_epoch() {
        assert_eq!(parse_datetime(""), DateTime::<Utc>::UNIX_EPOCH);
        assert_eq!(parse_datetime("not a date"), DateTime::<Utc>::UNIX_EPOCH);
    }
}
