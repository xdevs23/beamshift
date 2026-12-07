// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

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
