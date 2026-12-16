// SPDX-License-Identifier: AGPL-3.0-only

use time::OffsetDateTime;
use time::convert::{Millisecond, Second};

#[must_use]
pub(crate) fn current_unix_millis() -> i64 {
    let now = OffsetDateTime::now_utc();
    let millis_per_second = i64::from(Millisecond::per(Second));
    now.unix_timestamp()
        .saturating_mul(millis_per_second)
        .saturating_add(i64::from(now.millisecond()))
}
