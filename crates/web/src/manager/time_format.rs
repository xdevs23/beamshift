// SPDX-License-Identifier: AGPL-3.0-only

pub(super) const JS_DATE_MAX_MILLIS: i64 = 8_640_000_000_000_000;
const MILLIS_PER_SECOND: i64 = 1_000;
const MILLIS_PER_DAY: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UtcSecondsFormat {
    Always,
    WhenNonZero,
}

#[must_use]
pub(super) fn format_timestamp_utc(timestamp_ms: i64, seconds: UtcSecondsFormat) -> Option<String> {
    if !(-JS_DATE_MAX_MILLIS..=JS_DATE_MAX_MILLIS).contains(&timestamp_ms) {
        return None;
    }
    let days = timestamp_ms.div_euclid(MILLIS_PER_DAY);
    let day_secs = timestamp_ms.rem_euclid(MILLIS_PER_DAY) / MILLIS_PER_SECOND;
    let hour = day_secs / 3_600;
    let minute = (day_secs % 3_600) / 60;
    let second = day_secs % 60;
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
    use super::{JS_DATE_MAX_MILLIS, UtcSecondsFormat, format_timestamp_utc};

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
