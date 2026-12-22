// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::icons::IconSearch;

#[must_use]
pub(super) const fn should_show_tray_search(count: usize) -> bool {
    count > 1
}

#[component]
pub fn TraySearchBar(
    count: Memo<usize>,
    query: RwSignal<String>,
    search_aria: &'static str,
    search_placeholder: &'static str,
) -> impl IntoView {
    let show_search = Memo::new(move |_| should_show_tray_search(count.get()));
    let reset_query = Effect::new(move |_| {
        if !show_search.get() && !query.with_untracked(String::is_empty) {
            query.set(String::new());
        }
    });
    on_cleanup(move || reset_query.stop());

    view! {
        <Show when=move || show_search.get()>
            <div class="px-2 py-1.5 border-b border-divider flex items-center flex-none">
                <label class="bs-search-field w-full">
                    <IconSearch class="!w-3 !h-3 text-text-faint flex-none" />
                    <input
                        type="search"
                        class="flex-1 w-full"
                        aria-label=search_aria
                        placeholder=search_placeholder
                        prop:value=move || query.get()
                        on:input=move |event| query.set(event_target_value(&event))
                        on:keydown=move |event: KeyboardEvent| {
                            if event.key() == "Escape" && !query.with_untracked(String::is_empty) {
                                event.prevent_default();
                                event.stop_propagation();
                                query.set(String::new());
                            }
                        }
                    />
                </label>
            </div>
        </Show>
    }
}
