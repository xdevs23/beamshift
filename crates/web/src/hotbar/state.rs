// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

pub const MAX_HOTBAR_SLOTS: usize = 9;
pub const HOTBAR_STORAGE_KEY: &str = "beamshift.project_hotbar.v1";
pub const DRAG_THRESHOLD_PX: f64 = 5.0;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotbarPins {
    slots: Vec<String>,
}

impl HotbarPins {
    #[must_use]
    pub fn parse_stored(raw: &str) -> Self {
        let Ok(parsed) = serde_json::from_str::<Vec<String>>(raw) else {
            return Self::default();
        };
        let mut seen = HashSet::new();
        let slots = parsed
            .into_iter()
            .filter(|id| !id.is_empty() && seen.insert(id.clone()))
            .take(MAX_HOTBAR_SLOTS)
            .collect();
        Self { slots }
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.slots)
    }

    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.slots
    }

    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.slots.len() >= MAX_HOTBAR_SLOTS
    }

    #[must_use]
    pub fn contains(&self, project_id: &str) -> bool {
        self.slots.iter().any(|id| id == project_id)
    }

    #[must_use]
    pub fn slot_for(&self, project_id: &str) -> Option<usize> {
        self.slots.iter().position(|id| id == project_id)
    }

    #[must_use]
    pub fn project_at_slot(&self, slot_index: usize) -> Option<&str> {
        self.slots.get(slot_index).map(String::as_str)
    }

    pub fn pin(&mut self, project_id: &str) -> bool {
        if project_id.is_empty() || self.is_full() || self.contains(project_id) {
            return false;
        }
        self.slots.push(project_id.to_owned());
        true
    }

    pub fn unpin(&mut self, project_id: &str) -> bool {
        let before = self.slots.len();
        self.slots.retain(|id| id != project_id);
        self.slots.len() != before
    }

    pub fn prune_if_loaded(&mut self, projects_loaded: bool, valid_ids: &[String]) -> bool {
        if !projects_loaded {
            return false;
        }
        let before = self.slots.len();
        self.slots
            .retain(|id| valid_ids.iter().any(|known| known == id));
        self.slots.len() != before
    }

    #[must_use]
    pub fn resolve_hotkey_project<'a>(
        &'a self,
        code: &str,
        modifiers: KeyModifiers,
        known_project_ids: &[String],
    ) -> Option<&'a str> {
        let slot_index = alt_digit_slot_index(code, modifiers)?;
        let project_id = self.project_at_slot(slot_index)?;
        known_project_ids
            .iter()
            .any(|known| known == project_id)
            .then_some(project_id)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers(u8);

impl KeyModifiers {
    pub const NONE: Self = Self(0);
    pub const ALT: Self = Self(1 << 0);
    pub const CTRL: Self = Self(1 << 1);
    pub const META: Self = Self(1 << 2);
    pub const SHIFT: Self = Self(1 << 3);

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn is_alt_only(self) -> bool {
        self.0 == Self::ALT.0
    }
}

#[must_use]
pub fn alt_digit_slot_index(code: &str, modifiers: KeyModifiers) -> Option<usize> {
    if !modifiers.is_alt_only() {
        return None;
    }
    code.strip_prefix("Digit").and_then(parse_slot_digit)
}

fn parse_slot_digit(raw: &str) -> Option<usize> {
    let [byte] = raw.as_bytes() else {
        return None;
    };
    if (b'1'..=b'9').contains(byte) {
        Some(usize::from(byte - b'1'))
    } else {
        None
    }
}

#[must_use]
pub fn pointer_in_rect(x: f64, y: f64, left: f64, top: f64, right: f64, bottom: f64) -> bool {
    x >= left && x <= right && y >= top && y <= bottom
}

#[must_use]
pub fn exceeds_drag_threshold(start_x: f64, start_y: f64, x: f64, y: f64) -> bool {
    (x - start_x).hypot(y - start_y) >= DRAG_THRESHOLD_PX
}

#[cfg(test)]
mod tests {
    use super::{
        HotbarPins, KeyModifiers, MAX_HOTBAR_SLOTS, alt_digit_slot_index, exceeds_drag_threshold,
        pointer_in_rect,
    };

    #[test]
    fn pins_deduplicate_cap_at_nine_and_unpin_in_order() {
        let mut pins = HotbarPins::default();
        assert!(!pins.pin(""));
        for idx in 1..=MAX_HOTBAR_SLOTS {
            assert!(pins.pin(&format!("p{idx}")));
        }
        assert!(pins.is_full());
        assert!(!pins.pin("p10"));
        assert!(!pins.pin("p1"));
        assert_eq!(pins.slot_for("p1"), Some(0));
        assert_eq!(pins.slot_for("p9"), Some(8));
        assert_eq!(pins.project_at_slot(2), Some("p3"));
        assert_eq!(pins.project_at_slot(9), None);

        assert!(pins.unpin("p2"));
        assert!(!pins.unpin("p2"));
        assert!(!pins.is_full());
        assert_eq!(pins.slot_for("p3"), Some(1));
        assert!(pins.pin("p10"));
        assert_eq!(pins.project_at_slot(8), Some("p10"));
    }

    #[test]
    fn pruning_waits_for_successful_load_and_preserves_order() {
        let mut pins = HotbarPins::default();
        assert!(pins.pin("alpha"));
        assert!(pins.pin("beta"));
        assert!(pins.pin("gamma"));

        assert!(!pins.prune_if_loaded(false, &[]));
        assert_eq!(pins.as_slice(), &["alpha", "beta", "gamma"]);

        let failed_fetch_loaded = false;
        assert!(!pins.prune_if_loaded(failed_fetch_loaded, &[]));
        assert_eq!(pins.as_slice(), &["alpha", "beta", "gamma"]);

        let valid = vec![String::from("gamma"), String::from("alpha")];
        assert!(pins.prune_if_loaded(true, &valid));
        assert_eq!(pins.as_slice(), &["alpha", "gamma"]);
        assert!(!pins.prune_if_loaded(true, &valid));
    }

    #[test]
    fn json_round_trip_and_malformed_input_resilience() -> Result<(), serde_json::Error> {
        let mut pins = HotbarPins::default();
        assert!(pins.pin("beamshift"));
        assert!(pins.pin("voidport"));
        let encoded = pins.to_json()?;
        assert_eq!(HotbarPins::parse_stored(&encoded), pins);

        assert_eq!(
            HotbarPins::parse_stored("not valid json"),
            HotbarPins::default()
        );
        assert_eq!(HotbarPins::parse_stored("{\"a\":1}"), HotbarPins::default());

        let messy = r#"["", "a", "b", "a", "c", "d", "e", "f", "g", "h", "i", "j", "k"]"#;
        let parsed = HotbarPins::parse_stored(messy);
        assert_eq!(
            parsed.as_slice(),
            &["a", "b", "c", "d", "e", "f", "g", "h", "i"]
        );
        assert!(parsed.is_full());
        Ok(())
    }

    #[test]
    fn alt_digit_shortcut_matches_top_row_digits_and_rejects_numpad() {
        for digit in 1..=9_usize {
            assert_eq!(
                alt_digit_slot_index(&format!("Digit{digit}"), KeyModifiers::ALT),
                Some(digit - 1)
            );
            assert_eq!(
                alt_digit_slot_index(&format!("Numpad{digit}"), KeyModifiers::ALT),
                None
            );
        }
        assert_eq!(alt_digit_slot_index("Digit0", KeyModifiers::ALT), None);
        assert_eq!(alt_digit_slot_index("Numpad0", KeyModifiers::ALT), None);
        assert_eq!(alt_digit_slot_index("Digit1", KeyModifiers::NONE), None);
        assert_eq!(
            alt_digit_slot_index("Digit1", KeyModifiers::ALT.union(KeyModifiers::CTRL)),
            None
        );
        assert_eq!(
            alt_digit_slot_index("Digit1", KeyModifiers::ALT.union(KeyModifiers::META)),
            None
        );
        assert_eq!(
            alt_digit_slot_index("Digit1", KeyModifiers::ALT.union(KeyModifiers::SHIFT)),
            None
        );
        assert_eq!(alt_digit_slot_index("KeyA", KeyModifiers::ALT), None);
    }

    #[test]
    fn hotkey_resolution_ignores_empty_and_unknown_slots() {
        let mut pins = HotbarPins::default();
        assert!(pins.pin("alpha"));
        assert!(pins.pin("stale"));
        let known = vec![String::from("alpha")];

        assert_eq!(
            pins.resolve_hotkey_project("Digit1", KeyModifiers::ALT, &known),
            Some("alpha")
        );
        assert_eq!(
            pins.resolve_hotkey_project("Digit2", KeyModifiers::ALT, &known),
            None
        );
        assert_eq!(
            pins.resolve_hotkey_project("Digit3", KeyModifiers::ALT, &known),
            None
        );
        assert_eq!(
            pins.resolve_hotkey_project("Numpad1", KeyModifiers::ALT, &known),
            None
        );
    }

    #[test]
    fn drag_geometry_uses_exact_bounds_and_threshold() {
        assert!(pointer_in_rect(10.0, 20.0, 10.0, 20.0, 50.0, 60.0));
        assert!(pointer_in_rect(50.0, 60.0, 10.0, 20.0, 50.0, 60.0));
        assert!(!pointer_in_rect(9.9, 20.0, 10.0, 20.0, 50.0, 60.0));
        assert!(!pointer_in_rect(10.0, 60.1, 10.0, 20.0, 50.0, 60.0));

        assert!(!exceeds_drag_threshold(10.0, 10.0, 13.0, 13.0));
        assert!(exceeds_drag_threshold(10.0, 10.0, 13.0, 14.0));
    }
}
