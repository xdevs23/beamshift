// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;

use crate::board_state::CardView;

#[derive(Clone, Copy)]
pub struct ShowOnlyFilter {
    pub only: RwSignal<bool>,
    pub count: Memo<usize>,
    ids: Memo<HashSet<i64>>,
}

impl ShowOnlyFilter {
    pub fn new(
        only: RwSignal<bool>,
        cards: Memo<HashMap<i64, CardView>>,
        admits: fn(&CardView) -> bool,
    ) -> Self {
        let ids = Memo::new(move |_| {
            cards.with(|cards| {
                cards
                    .iter()
                    .filter(|(_, card)| admits(card))
                    .map(|(id, _)| *id)
                    .collect::<HashSet<i64>>()
            })
        });
        Self {
            only,
            count: Memo::new(move |_| ids.with(HashSet::len)),
            ids,
        }
    }

    pub fn with_admitted<T>(self, read: impl FnOnce(Option<&HashSet<i64>>) -> T) -> T {
        let active = self.only.get();
        self.ids.with(|ids| read(active.then_some(ids)))
    }

    pub fn toggle(self) {
        self.only.update(|value| *value = !*value);
    }
}
