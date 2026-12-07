// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Arc, Weak};

use tokio::sync::Notify;

tokio::task_local! {
    pub static SCOPE: Arc<ScopeNotify>;
}

#[derive(Debug, Default)]
pub struct ScopeNotify {
    notify: Notify,
}

impl ScopeNotify {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn wake(&self) {
        self.notify.notify_one();
    }

    pub async fn changed(&self) {
        self.notify.notified().await;
    }
}

pub fn in_reactive_scope() -> bool {
    SCOPE.try_with(|_| ()).is_ok()
}

#[derive(Debug, Default)]
pub struct Subscribers {
    scopes: Vec<Weak<ScopeNotify>>,
}

impl Subscribers {
    pub fn track_current_scope(&mut self) {
        let Ok(current) = SCOPE.try_with(Arc::downgrade) else {
            return;
        };
        self.scopes.retain(|scope| scope.strong_count() > 0);
        if !self
            .scopes
            .iter()
            .any(|scope| Weak::ptr_eq(scope, &current))
        {
            self.scopes.push(current);
        }
    }

    pub fn take_live(&mut self) -> Vec<Arc<ScopeNotify>> {
        std::mem::take(&mut self.scopes)
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
}

pub fn wake_all(scopes: Vec<Arc<ScopeNotify>>) {
    for scope in scopes {
        scope.wake();
    }
}
