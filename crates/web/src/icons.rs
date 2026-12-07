// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::styles::ICON_SVG;

fn icon_class(extra: &'static str) -> String {
    if extra.is_empty() {
        String::from(ICON_SVG)
    } else {
        format!("{ICON_SVG} {extra}")
    }
}

#[component]
fn LucideIcon(name: &'static str, extra_class: &'static str) -> impl IntoView {
    view! {
        <svg class=icon_class(extra_class) viewBox="0 0 24 24" aria-hidden="true">
            <use href=format!("/assets/lucide-sprite.svg#{name}") />
        </svg>
    }
}

macro_rules! lucide_icon {
    ($component:ident, $name:literal) => {
        #[component]
        pub fn $component(#[prop(optional)] class: &'static str) -> impl IntoView {
            view! { <LucideIcon name=$name extra_class=class /> }
        }
    };
    ($component:ident, $name:literal, $fixed_class:literal) => {
        #[component]
        pub fn $component() -> impl IntoView {
            view! { <LucideIcon name=$name extra_class=$fixed_class /> }
        }
    };
}

include!(concat!(env!("OUT_DIR"), "/lucide_icons.rs"));
