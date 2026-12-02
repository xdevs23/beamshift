// SPDX-License-Identifier: AGPL-3.0-only

mod change_log;
mod scope;
mod signal;

pub use change_log::{ChangeLog, Consumer, Watcher};
#[doc(hidden)]
pub use scope::SCOPE;
pub use scope::ScopeNotify;
pub use signal::{
    DeferSignal, DeferTrigger, ReadSignal, WriteSignal, create_defer_signal, create_signal,
};

/// Runs the body, then reruns it each time a signal, consumer or watcher read in it changes.
/// Expands to a loop that never ends; cancel the task that awaits it to stop it.
#[macro_export]
macro_rules! reactive {
    ($($body:tt)*) => {
        loop {
            let scope = ::std::sync::Arc::new($crate::reactivity::ScopeNotify::new());
            $crate::reactivity::SCOPE
                .scope(::std::sync::Arc::clone(&scope), async { $($body)* })
                .await;
            scope.changed().await;
        }
    };
}
