// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

const SPINNER_BASE_CLASS: &str = "css-spinner";

fn spinner_class(extra: &str) -> String {
    let trimmed = extra.trim();
    if trimmed.is_empty() {
        String::from(SPINNER_BASE_CLASS)
    } else {
        format!("{SPINNER_BASE_CLASS} {trimmed}")
    }
}

#[component]
pub fn Spinner(#[prop(optional)] class: &'static str) -> impl IntoView {
    view! {
        <span class=spinner_class(class) aria-hidden="true"></span>
    }
}

#[cfg(test)]
mod tests {
    use super::spinner_class;

    #[test]
    fn spinner_class_omits_trailing_space_when_empty() {
        assert_eq!(spinner_class(""), "css-spinner");
        assert_eq!(spinner_class("   "), "css-spinner");
    }

    #[test]
    fn spinner_class_joins_extra_classes() {
        assert_eq!(spinner_class("!w-3.5 !h-3.5"), "css-spinner !w-3.5 !h-3.5");
        assert_eq!(
            spinner_class(" !w-4 !h-4 text-text-strong "),
            "css-spinner !w-4 !h-4 text-text-strong"
        );
    }
}
