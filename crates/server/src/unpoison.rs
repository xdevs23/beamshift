// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Mutex, MutexGuard, PoisonError};

pub fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
