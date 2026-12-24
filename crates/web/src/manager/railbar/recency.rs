// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::time::Duration;

use beamshift_contracts::ManagerConversationDto;
use wasm_bindgen::JsValue;

use crate::float_convert::float_to_u64;
use crate::manager::time_format::JS_DATE_MAX_MILLIS;

const ONE_MINUTE: Duration = Duration::from_mins(1);
const ONE_HOUR: Duration = Duration::from_hours(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RecencyGroup {
    Today,
    Yesterday,
    Earlier,
}

impl RecencyGroup {
    pub(super) const ORDERED: [Self; 3] = [Self::Today, Self::Yesterday, Self::Earlier];

    #[must_use]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Yesterday => "Yesterday",
            Self::Earlier => "Earlier",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalCalendarBounds {
    pub(super) now_ms: i64,
    pub(super) today_start_ms: i64,
    pub(super) yesterday_start_ms: i64,
    pub(super) current_year: i32,
}

#[must_use]
pub(super) fn conversation_title(conv: &ManagerConversationDto) -> Cow<'_, str> {
    match conv.title.as_deref().map(str::trim) {
        Some(title) if !title.is_empty() => Cow::Borrowed(title),
        _ => match conv.scratch.as_ref().map(|s| s.name.trim()) {
            Some(name) if !name.is_empty() => Cow::Borrowed(name),
            _ => Cow::Owned(format!("Chat #{}", conv.id)),
        },
    }
}

#[must_use]
pub(super) fn conversation_preview(conv: &ManagerConversationDto) -> &str {
    let trimmed = conv.preview.trim();
    if trimmed.is_empty() {
        "No messages yet"
    } else {
        trimmed
    }
}

#[must_use]
pub(super) fn conversation_timestamp_ms(conv: &ManagerConversationDto) -> i64 {
    conv.last_activity_at.unwrap_or(conv.created_at)
}

#[must_use]
pub(super) const fn classify_recency(
    timestamp_ms: i64,
    bounds: Option<LocalCalendarBounds>,
) -> RecencyGroup {
    let Some(bounds) = bounds else {
        return RecencyGroup::Earlier;
    };
    if timestamp_ms >= bounds.today_start_ms {
        RecencyGroup::Today
    } else if timestamp_ms >= bounds.yesterday_start_ms {
        RecencyGroup::Yesterday
    } else {
        RecencyGroup::Earlier
    }
}

#[must_use]
pub(super) fn format_chat_age(timestamp_ms: i64, bounds: Option<LocalCalendarBounds>) -> String {
    format_chat_age_with(timestamp_ms, bounds, format_intl_date)
}

#[must_use]
pub(super) fn format_chat_age_with(
    timestamp_ms: i64,
    bounds: Option<LocalCalendarBounds>,
    format_calendar: impl FnOnce(i64, RecencyGroup, Option<i32>) -> Option<String>,
) -> String {
    match classify_recency(timestamp_ms, bounds) {
        RecencyGroup::Today => {
            let Some(bounds) = bounds else {
                return String::from("Earlier");
            };
            let elapsed_ms = u64::try_from(bounds.now_ms.saturating_sub(timestamp_ms)).unwrap_or(0);
            let elapsed = Duration::from_millis(elapsed_ms);
            if elapsed < ONE_MINUTE {
                String::from("now")
            } else if elapsed < ONE_HOUR {
                format!("{}m", elapsed.as_secs() / ONE_MINUTE.as_secs())
            } else {
                format!("{}h", elapsed.as_secs() / ONE_HOUR.as_secs())
            }
        }
        RecencyGroup::Yesterday => format_calendar(
            timestamp_ms,
            RecencyGroup::Yesterday,
            bounds.map(|b| b.current_year),
        )
        .unwrap_or_else(|| String::from("Yesterday")),
        RecencyGroup::Earlier => format_calendar(
            timestamp_ms,
            RecencyGroup::Earlier,
            bounds.map(|b| b.current_year),
        )
        .unwrap_or_else(|| String::from("Earlier")),
    }
}

#[must_use]
pub(super) fn current_local_calendar_bounds() -> Option<LocalCalendarBounds> {
    let now = js_sys::Date::new_0();
    let now_ms = js_f64_to_i64_millis(now.get_time())?;
    let year = now.get_full_year();
    let current_year = i32::try_from(year).ok()?;
    let month = i32::try_from(now.get_month()).ok()?;
    let day = i32::try_from(now.get_date()).ok()?;
    let yesterday_day = day.checked_sub(1)?;
    let today_start = js_sys::Date::new_with_year_month_day(year, month, day);
    let yesterday_start = js_sys::Date::new_with_year_month_day(year, month, yesterday_day);
    let today_start_ms = js_f64_to_i64_millis(today_start.get_time())?;
    let yesterday_start_ms = js_f64_to_i64_millis(yesterday_start.get_time())?;
    Some(LocalCalendarBounds {
        now_ms,
        today_start_ms,
        yesterday_start_ms,
        current_year,
    })
}

fn format_intl_date(
    timestamp_ms: i64,
    group: RecencyGroup,
    current_year: Option<i32>,
) -> Option<String> {
    let millis_f64 = epoch_millis_to_f64(timestamp_ms)?;
    let date = js_sys::Date::new(&JsValue::from_f64(millis_f64));
    if !date.get_time().is_finite() {
        return None;
    }
    let options = js_sys::Object::new();
    match group {
        RecencyGroup::Today => return None,
        RecencyGroup::Yesterday => {
            set_js_option(&options, "hour", &JsValue::from_str("2-digit"))?;
            set_js_option(&options, "minute", &JsValue::from_str("2-digit"))?;
            set_js_option(&options, "hour12", &JsValue::from_bool(false))?;
        }
        RecencyGroup::Earlier => {
            set_js_option(&options, "month", &JsValue::from_str("short"))?;
            set_js_option(&options, "day", &JsValue::from_str("numeric"))?;
            let date_year = i32::try_from(date.get_full_year()).ok()?;
            if current_year != Some(date_year) {
                set_js_option(&options, "year", &JsValue::from_str("numeric"))?;
            }
        }
    }
    js_sys::Intl::DateTimeFormat::new(&js_sys::Array::new(), &options)
        .format()
        .call1(&JsValue::NULL, &date)
        .ok()
        .and_then(|value| value.as_string())
}

fn set_js_option(target: &js_sys::Object, key: &str, value: &JsValue) -> Option<()> {
    js_sys::Reflect::set(target, &JsValue::from_str(key), value)
        .ok()
        .filter(|&ok| ok)
        .map(|_| ())
}

fn js_f64_to_i64_millis(millis_f64: f64) -> Option<i64> {
    if !millis_f64.is_finite() {
        return None;
    }
    let magnitude = float_to_u64(millis_f64.abs());
    let signed = if millis_f64.is_sign_negative() {
        if magnitude == 0 {
            0
        } else {
            i64::try_from(magnitude).ok()?.checked_neg()?
        }
    } else {
        i64::try_from(magnitude).ok()?
    };
    (-JS_DATE_MAX_MILLIS..=JS_DATE_MAX_MILLIS)
        .contains(&signed)
        .then_some(signed)
}

fn epoch_millis_to_f64(timestamp_ms: i64) -> Option<f64> {
    if !(-JS_DATE_MAX_MILLIS..=JS_DATE_MAX_MILLIS).contains(&timestamp_ms) {
        return None;
    }
    let millis = i32::try_from(timestamp_ms.rem_euclid(1_000)).ok()?;
    if let Ok(secs) = i32::try_from(timestamp_ms.div_euclid(1_000)) {
        Some(f64::from(secs) * 1_000.0 + f64::from(millis))
    } else {
        let hi = i32::try_from(timestamp_ms.div_euclid(1_000_000_000)).ok()?;
        let lo = i32::try_from(timestamp_ms.rem_euclid(1_000_000_000)).ok()?;
        Some(f64::from(hi) * 1_000_000_000.0 + f64::from(lo))
    }
}
