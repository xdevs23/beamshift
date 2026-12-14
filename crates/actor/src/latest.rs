// SPDX-License-Identifier: AGPL-3.0-only

use tokio::sync::watch;

#[derive(Debug)]
pub struct Latest<T> {
    tx: watch::Sender<T>,
}

impl<T> Latest<T> {
    #[must_use]
    pub fn new(initial: T) -> Self {
        Self {
            tx: watch::Sender::new(initial),
        }
    }

    pub fn publish(&self, value: T) {
        self.tx.send_modify(|slot| *slot = value);
    }

    #[must_use]
    pub fn latest(&self) -> T
    where
        T: Clone,
    {
        self.tx.borrow().clone()
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<T> {
        self.tx.subscribe()
    }
}

impl<T: Default> Default for Latest<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
