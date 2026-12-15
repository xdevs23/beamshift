// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeTopic {
    System,
    Projects,
    Tabs,
    Board,
    Ledger,
    Catalog,
    Hostdo,
    Voice,
    Schedules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeSignal {
    pub topic: ChangeTopic,
}

impl ChangeSignal {
    #[must_use]
    pub const fn new(topic: ChangeTopic) -> Self {
        Self { topic }
    }
}

pub trait ChangeBus: Send + Sync {
    fn publish(&self, signal: ChangeSignal);
}
