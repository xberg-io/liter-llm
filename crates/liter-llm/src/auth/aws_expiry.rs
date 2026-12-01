//! RFC 3339 expiry parsing shared by the AWS credential sources.
//!
//! AWS STS, SSO and the instance metadata service all return an absolute
//! `Expiration`.  The credential cache must use that value rather than assume a
//! lifetime, so a role with a session limit below the requested duration does
//! not leave the client holding expired credentials.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds between `expiration` and now.
///
/// Returns `None` when `expiration` is not an RFC 3339 timestamp, which accepts
/// `Z`, `UTC` and numeric `±HH:MM` offsets.  A value already in the past yields
/// `0`, which the caches treat as expired.
pub(crate) fn remaining_secs(expiration: &str) -> Option<u64> {
    let expires = parse_rfc3339(expiration)?;
    Some(
        expires
            .duration_since(SystemTime::now())
            .map_or(0, |remaining| remaining.as_secs()),
    )
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM|UTC)` into a [`SystemTime`].
pub(crate) fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }

    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;

    let offset = &value[19..];
    let offset_secs = match parse_offset(offset) {
        Some(offset_secs) => offset_secs,
        None => {
            // ~keep Fractional seconds are allowed before the timezone marker.
            let fraction = offset.strip_prefix('.')?;
            let rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
            if fraction.len() == rest.len() {
                return None;
            }
            parse_offset(rest)?
        }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    if seconds >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(u64::try_from(-seconds).ok()?))
    }
}

/// Parse a `Z`, `UTC` or numeric `±HH:MM` suffix into seconds east of UTC.
fn parse_offset(value: &str) -> Option<i64> {
    if matches!(value, "Z" | "UTC") {
        return Some(0);
    }
    let (sign, rest) = match value.as_bytes().first()? {
        b'+' => (1, &value[1..]),
        b'-' => (-1, &value[1..]),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utc_timestamp() {
        let parsed = parse_rfc3339("2024-01-02T03:04:05Z").expect("valid timestamp");
        let epoch = parsed.duration_since(UNIX_EPOCH).expect("after the epoch").as_secs();
        assert_eq!(epoch, 1_704_164_645);
    }

    #[test]
    fn accepts_fractional_seconds_and_zero_offset() {
        assert!(parse_rfc3339("2024-01-02T03:04:05.123Z").is_some());
        assert!(parse_rfc3339("2024-01-02T03:04:05+00:00").is_some());
        assert!(
            parse_rfc3339("2024-01-02T03:04:05UTC").is_some(),
            "AWS SSO cache files spell the UTC suffix as `UTC`"
        );
    }

    #[test]
    fn numeric_offsets_denote_the_same_instant() {
        assert_eq!(
            parse_rfc3339("2030-01-02T03:04:05+02:00"),
            parse_rfc3339("2030-01-02T01:04:05Z"),
            "a +02:00 local time is two hours behind the same UTC instant"
        );
        assert_eq!(
            parse_rfc3339("2030-01-02T03:04:05-05:30"),
            parse_rfc3339("2030-01-02T08:34:05Z"),
            "a fractional-hour offset must be subtracted as a whole"
        );
        assert!(parse_rfc3339("2030-01-02T03:04:05.500+02:00").is_some());
    }

    #[test]
    fn rejects_malformed_timestamps_or_out_of_range_offsets() {
        assert!(parse_rfc3339("2030-01-02T03:04:05+24:00").is_none());
        assert!(parse_rfc3339("2030-01-02T03:04:05+02:60").is_none());
        assert!(parse_rfc3339("not-a-time").is_none());
        assert!(parse_rfc3339("2024-13-02T03:04:05Z").is_none());
    }

    #[test]
    fn remaining_seconds_never_negative() {
        assert_eq!(remaining_secs("2000-01-01T00:00:00Z"), Some(0));
        assert!(remaining_secs("2999-01-01T00:00:00Z").is_some_and(|seconds| seconds > 0));
        assert_eq!(remaining_secs("garbage"), None);
    }
}
