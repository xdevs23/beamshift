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
pub fn IconChevronDown(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M6 9l6 6 6-6"/>
        </svg>
    }
}

#[component]
pub fn IconChevronRight(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M9 6l6 6-6 6"/>
        </svg>
    }
}

#[component]
pub fn IconPlus(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 5v14M5 12h14"/>
        </svg>
    }
}

#[component]
pub fn IconClose(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M18 6L6 18M6 6l12 12"/>
        </svg>
    }
}

#[component]
pub fn IconCheck(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M5 13l4 4L19 7"/>
        </svg>
    }
}

#[component]
pub fn IconPencil(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 20h9"/>
            <path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4Z"/>
        </svg>
    }
}

#[component]
pub fn IconServer(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <rect x="3" y="4" width="18" height="6" rx="2"/>
            <rect x="3" y="14" width="18" height="6" rx="2"/>
            <path d="M7 7h.01M7 17h.01"/>
        </svg>
    }
}

#[component]
pub fn IconFolder(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z"/>
        </svg>
    }
}

#[component]
pub fn IconFile(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8Z"/>
            <path d="M14 3v5h5"/>
        </svg>
    }
}

#[component]
pub fn IconGitBranch(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <circle cx="6" cy="6" r="2.5"/>
            <circle cx="18" cy="6" r="2.5"/>
            <circle cx="6" cy="18" r="2.5"/>
            <path d="M6 8.5v7M18 8.5c0 4-3 5-6 5H6"/>
        </svg>
    }
}

#[component]
pub fn IconMessageSquare(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/>
        </svg>
    }
}

#[component]
pub fn IconColumns(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <rect x="3" y="4" width="5" height="16" rx="1.5"/>
            <rect x="10" y="4" width="5" height="11" rx="1.5"/>
            <rect x="17" y="4" width="4" height="14" rx="1.5"/>
        </svg>
    }
}

#[component]
pub fn IconTerminal(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <path d="m4 17 6-6-6-6"/>
            <path d="M12 19h8"/>
        </svg>
    }
}

#[component]
pub fn IconRadar(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <circle cx="12" cy="12" r="9"/>
            <circle cx="12" cy="12" r="3"/>
        </svg>
    }
}

#[component]
pub fn IconSun() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <circle cx="12" cy="12" r="4"/>
            <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>
        </svg>
    }
}

#[component]
pub fn IconMoon() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8Z"/>
        </svg>
    }
}

#[component]
pub fn IconMonitor() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <rect x="3" y="4" width="18" height="12" rx="2"/>
            <path d="M8 20h8M12 16v4"/>
        </svg>
    }
}

#[component]
pub fn IconStop(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <rect x="6" y="6" width="12" height="12" rx="2"/>
        </svg>
    }
}

#[component]
pub fn IconArrowLeft() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M19 12H5M11 6l-6 6 6 6"/>
        </svg>
    }
}

#[component]
pub fn IconArrowUp() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 19V5M6 11l6-6 6 6"/>
        </svg>
    }
}

#[component]
pub fn IconArrowDown() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 5v14M18 13l-6 6-6-6"/>
        </svg>
    }
}

#[component]
pub fn IconArrowRight() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M5 12h14M13 6l6 6-6 6"/>
        </svg>
    }
}

#[component]
pub fn IconKeyboard() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <rect x="2.5" y="5" width="19" height="14" rx="2.5"/>
            <path d="M6.5 9.5h1.5m3 0h2m3 0h1.5M6.5 14h2.5m3.5 0h5"/>
        </svg>
    }
}

#[component]
pub fn IconHome() -> impl IntoView {
    view! {
        <svg class=ICON_SVG viewBox="0 0 24 24" aria-hidden="true">
            <path d="M3 10.5L12 3l9 7.5"/>
            <path d="M5 9.5V20h14V9.5"/>
        </svg>
    }
}

#[component]
pub fn IconSearch(#[prop(optional)] class: &'static str) -> impl IntoView {
    let cls = icon_class(class);
    view! {
        <svg class=cls viewBox="0 0 24 24" aria-hidden="true">
            <circle cx="11" cy="11" r="7"/>
            <path d="M20 20l-3.5-3.5"/>
        </svg>
    }
}
