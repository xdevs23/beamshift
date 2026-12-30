// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use wasm_bindgen::JsCast;
use web_sys::{CssStyleDeclaration, Element, HtmlElement};

const STORAGE_KEY: &str = "beamshift.theme";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    System,
    Dark,
    Light,
}

impl ThemeMode {
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::System => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::System,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "Theme: System (click for dark)",
            Self::Dark => "Theme: Dark (click for light)",
            Self::Light => "Theme: Light (click for system)",
        }
    }

    #[must_use]
    pub fn load() -> Self {
        let Some(window) = web_sys::window() else {
            return Self::System;
        };
        let Ok(Some(storage)) = window.local_storage() else {
            return Self::System;
        };
        storage
            .get_item(STORAGE_KEY)
            .ok()
            .flatten()
            .and_then(|raw| raw.parse::<Self>().ok())
            .unwrap_or(Self::System)
    }

    pub fn persist_and_apply(self) {
        if let Some(window) = web_sys::window() {
            if let Ok(Some(storage)) = window.local_storage() {
                match storage.set_item(STORAGE_KEY, self.as_str()) {
                    Ok(()) | Err(_) => {}
                }
            }
            if let Some(document) = window.document()
                && let Some(root) = document.document_element()
            {
                match self {
                    Self::System => {
                        let _removed = root.remove_attribute("data-theme");
                    }
                    Self::Dark | Self::Light => {
                        let _set = root.set_attribute("data-theme", self.as_str());
                    }
                }
            }
        }
    }
}

impl FromStr for ThemeMode {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "system" => Ok(Self::System),
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            _ => Err(()),
        }
    }
}

struct InlineColorGuard {
    style: CssStyleDeclaration,
    previous_value: String,
    previous_priority: String,
}

impl Drop for InlineColorGuard {
    fn drop(&mut self) {
        if self.previous_value.is_empty() {
            if let Err(err) = self.style.remove_property("color") {
                leptos::logging::warn!("failed to restore inline color property: {err:?}");
            }
        } else if let Err(err) = self.style.set_property_with_priority(
            "color",
            &self.previous_value,
            &self.previous_priority,
        ) {
            leptos::logging::warn!("failed to restore inline color property: {err:?}");
        }
    }
}

#[must_use]
pub fn resolve_css_color(element: &Element, var_name: &str) -> Option<String> {
    if !var_name.starts_with("--") {
        return None;
    }
    let window = web_sys::window()?;
    let initial_computed = window.get_computed_style(element).ok().flatten()?;
    let raw = initial_computed
        .get_property_value(var_name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())?;
    let Some(html_el) = element.dyn_ref::<HtmlElement>() else {
        return Some(raw);
    };
    let inline_style = html_el.style();
    let previous_value = inline_style.get_property_value("color").unwrap_or_default();
    let previous_priority = inline_style.get_property_priority("color");
    let restore = InlineColorGuard {
        style: inline_style.clone(),
        previous_value,
        previous_priority,
    };
    let expr = format!("var({var_name})");
    if inline_style
        .set_property_with_priority("color", &expr, "important")
        .is_err()
    {
        drop(restore);
        return Some(raw);
    }
    let resolved = window
        .get_computed_style(element)
        .ok()
        .flatten()
        .and_then(|computed| computed.get_property_value("color").ok())
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .unwrap_or(raw);
    drop(restore);
    Some(resolved)
}
