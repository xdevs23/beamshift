// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

pub(super) const JS_DATE_MAX_MILLIS: i64 = 8_640_000_000_000_000;
const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 60 * SECS_PER_MINUTE;
const SECS_PER_DAY: u64 = 24 * SECS_PER_HOUR;
const MILLIS_PER_SECOND: i64 = 1_000;
const MILLIS_PER_DAY: i64 = 86_400_000;
const SECS_PER_HOUR_I64: i64 = 3_600;
const SECS_PER_MINUTE_I64: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UtcSecondsFormat {
    Always,
    WhenNonZero,
}

#[must_use]
pub(super) fn format_duration_secs(total_secs: u64) -> String {
    if total_secs == 0 {
        return String::from("0s");
    }
    let days = total_secs / SECS_PER_DAY;
    let rem_days = total_secs % SECS_PER_DAY;
    let hours = rem_days / SECS_PER_HOUR;
    let rem_hours = rem_days % SECS_PER_HOUR;
    let minutes = rem_hours / SECS_PER_MINUTE;
    let secs = rem_hours % SECS_PER_MINUTE;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

#[must_use]
pub(super) fn format_measured_duration_ms(duration_ms: u64) -> Option<String> {
    if duration_ms == 0 {
        return None;
    }
    let duration = Duration::from_millis(duration_ms);
    let half_second = Duration::from_secs(1) / 2;
    if duration < half_second {
        return Some(String::from("<1s"));
    }
    let rounded_secs = duration.saturating_add(half_second).as_secs();
    Some(format_duration_secs(rounded_secs))
}

#[must_use]
pub(crate) fn format_elapsed_ms(
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    now_ms: i64,
) -> String {
    if let Some(done_ms) = finished_at_ms {
        let delta = u64::try_from(done_ms.saturating_sub(started_at_ms)).unwrap_or(0);
        format_measured_duration_ms(delta).unwrap_or_else(|| String::from("0s"))
    } else {
        let delta = u64::try_from(now_ms.saturating_sub(started_at_ms)).unwrap_or(0);
        let millis_per_sec = u64::try_from(MILLIS_PER_SECOND).unwrap_or(1_000);
        format_duration_secs(delta / millis_per_sec)
    }
}

#[must_use]
pub(super) fn format_timestamp_utc(timestamp_ms: i64, seconds: UtcSecondsFormat) -> Option<String> {
    if !(-JS_DATE_MAX_MILLIS..=JS_DATE_MAX_MILLIS).contains(&timestamp_ms) {
        return None;
    }
    let days = timestamp_ms.div_euclid(MILLIS_PER_DAY);
    let day_secs = timestamp_ms.rem_euclid(MILLIS_PER_DAY) / MILLIS_PER_SECOND;
    let hour = day_secs / SECS_PER_HOUR_I64;
    let minute = (day_secs % SECS_PER_HOUR_I64) / SECS_PER_MINUTE_I64;
    let second = day_secs % SECS_PER_MINUTE_I64;
    let (year, month, day) = civil_from_days(days);
    match seconds {
        UtcSecondsFormat::WhenNonZero if second == 0 => Some(format!(
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC"
        )),
        UtcSecondsFormat::Always | UtcSecondsFormat::WhenNonZero => Some(format!(
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC"
        )),
    }
}

const fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let shifted = days_since_epoch + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let raw_year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { raw_year + 1 } else { raw_year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::{
        JS_DATE_MAX_MILLIS, UtcSecondsFormat, format_duration_secs, format_measured_duration_ms,
        format_timestamp_utc,
    };

    #[test]
    fn formats_durations_with_rounding_and_subsecond_floor() {
        assert_eq!(format_duration_secs(0), "0s");
        assert_eq!(format_duration_secs(1), "1s");
        assert_eq!(format_duration_secs(38), "38s");
        assert_eq!(format_duration_secs(60), "1m");
        assert_eq!(format_duration_secs(72), "1m 12s");
        assert_eq!(format_duration_secs(3_600), "1h");
        assert_eq!(format_duration_secs(3_900), "1h 5m");
        assert_eq!(format_duration_secs(86_400), "1d");
        assert_eq!(format_duration_secs(90_061), "1d 1h 1m 1s");

        assert_eq!(format_measured_duration_ms(0), None);
        assert_eq!(format_measured_duration_ms(1).as_deref(), Some("<1s"));
        assert_eq!(format_measured_duration_ms(499).as_deref(), Some("<1s"));
        assert_eq!(format_measured_duration_ms(500).as_deref(), Some("1s"));
        assert_eq!(format_measured_duration_ms(1_499).as_deref(), Some("1s"));
        assert_eq!(format_measured_duration_ms(1_500).as_deref(), Some("2s"));
        assert_eq!(
            format_measured_duration_ms(65_400).as_deref(),
            Some("1m 5s")
        );
    }

    #[test]
    fn formats_utc_timestamps_across_pre_1970_post_2106_and_bounds() {
        assert_eq!(
            format_timestamp_utc(0, UtcSecondsFormat::Always).as_deref(),
            Some("1970-01-01 00:00:00 UTC")
        );
        assert_eq!(
            format_timestamp_utc(0, UtcSecondsFormat::WhenNonZero).as_deref(),
            Some("1970-01-01 00:00 UTC")
        );
        assert_eq!(
            format_timestamp_utc(-1_500, UtcSecondsFormat::Always).as_deref(),
            Some("1969-12-31 23:59:58 UTC")
        );
        assert_eq!(
            format_timestamp_utc(-86_400_000, UtcSecondsFormat::WhenNonZero).as_deref(),
            Some("1969-12-31 00:00 UTC")
        );
        assert_eq!(
            format_timestamp_utc(4_300_000_000_000, UtcSecondsFormat::WhenNonZero).as_deref(),
            Some("2106-04-06 12:26:40 UTC")
        );
        assert_eq!(
            format_timestamp_utc(5_000_000_000_456, UtcSecondsFormat::Always).as_deref(),
            Some("2128-06-11 08:53:20 UTC")
        );
        assert_eq!(
            format_timestamp_utc(JS_DATE_MAX_MILLIS, UtcSecondsFormat::Always).as_deref(),
            Some("275760-09-13 00:00:00 UTC")
        );
        assert_eq!(
            format_timestamp_utc(-JS_DATE_MAX_MILLIS, UtcSecondsFormat::Always).as_deref(),
            Some("-271821-04-20 00:00:00 UTC")
        );
        assert_eq!(
            format_timestamp_utc(JS_DATE_MAX_MILLIS + 1, UtcSecondsFormat::Always),
            None
        );
        assert_eq!(
            format_timestamp_utc(-JS_DATE_MAX_MILLIS - 1, UtcSecondsFormat::Always),
            None
        );
        assert_eq!(
            format_timestamp_utc(i64::MAX, UtcSecondsFormat::Always),
            None
        );
        assert_eq!(
            format_timestamp_utc(i64::MIN, UtcSecondsFormat::Always),
            None
        );
    }
}
