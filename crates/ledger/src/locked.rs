// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Mutex, PoisonError};

pub fn with_locked<T, R>(mutex: &Mutex<T>, work: impl FnOnce(&mut T) -> R) -> R {
    let mut guard = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    work(&mut guard)
}
