//! When a playlist item shows: optional wall-clock times in the organization's time zone.

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use chrono_tz::Tz;

const FORMAT: &str = "%Y-%m-%dT%H:%M";

/// Reads `YYYY-MM-DDTHH:MM`, the only form stored.
pub fn parse(value: &str) -> Option<NaiveDateTime> {
    (value.len() == 16)
        .then(|| NaiveDateTime::parse_from_str(value, FORMAT).ok())
        .flatten()
}

/// The instant of a wall-clock time. A repeated time means its first pass; a skipped one moves
/// forward by the hour that was skipped, as the apps do.
pub fn instant(local: NaiveDateTime, tz: Tz) -> Option<DateTime<Utc>> {
    local
        .and_local_timezone(tz)
        .earliest()
        .or_else(|| {
            (local + Duration::hours(1))
                .and_local_timezone(tz)
                .earliest()
        })
        .map(|t| t.to_utc())
}

/// Whether an item shows at `now`: from `from`, up to but not including `until`.
pub fn showing(from: Option<&str>, until: Option<&str>, tz: Tz, now: DateTime<Utc>) -> bool {
    let at = |v: Option<&str>| v.and_then(parse).and_then(|t| instant(t, tz));
    at(from).is_none_or(|t| now >= t) && at(until).is_none_or(|t| now < t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn only_the_stored_form_parses() {
        assert!(parse("2026-03-14T18:00").is_some());
        for bad in [
            "2026-03-14",
            "2026-03-14T18:00:00",
            "2026-03-14T18:00Z",
            "2026-13-01T00:00",
            "2026-3-14T8:00",
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn follows_the_zone_across_daylight_saving() {
        let tz = chrono_tz::America::Chicago;
        let at = |s: &str| instant(parse(s).unwrap(), tz).unwrap();
        // The same wall time is an hour earlier in UTC once the clocks move.
        assert_eq!(at("2027-03-13T09:00"), utc("2027-03-13T15:00:00Z"));
        assert_eq!(at("2027-03-14T09:00"), utc("2027-03-14T14:00:00Z"));
        // Skipped: 2:30 is 3:30. Repeated: the first 1:30.
        assert_eq!(at("2027-03-14T02:30"), utc("2027-03-14T08:30:00Z"));
        assert_eq!(at("2027-11-07T01:30"), utc("2027-11-07T06:30:00Z"));
    }

    #[test]
    fn from_is_included_and_until_is_not() {
        let tz = chrono_tz::UTC;
        let shows = |now| {
            showing(
                Some("2026-05-01T00:00"),
                Some("2026-05-02T00:00"),
                tz,
                utc(now),
            )
        };
        assert!(!shows("2026-04-30T23:59:59Z"));
        assert!(shows("2026-05-01T00:00:00Z"));
        assert!(!shows("2026-05-02T00:00:00Z"));
        assert!(showing(None, None, tz, utc("2026-05-02T00:00:00Z")));
    }
}
