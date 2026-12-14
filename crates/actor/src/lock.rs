// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Mutex, MutexGuard, PoisonError};

pub fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn with_locked<T, R>(mutex: &Mutex<T>, work: impl FnOnce(&mut T) -> R) -> R {
    let mut guard = lock_unpoison(mutex);
    work(&mut guard)
}
