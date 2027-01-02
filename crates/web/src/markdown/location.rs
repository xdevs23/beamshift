// SPDX-License-Identifier: AGPL-3.0-only

use crate::links::split_line_col_suffix;

pub(crate) fn split_file_location(raw: &str) -> (&str, Option<String>) {
    match split_fragment(raw) {
        (path, Some(fragment)) => (path, Some(fragment.to_owned())),
        (path, None) => match split_line_col_suffix(path) {
            Some((base, fragment)) => (base, Some(fragment)),
            None => (path, None),
        },
    }
}

fn split_fragment(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('#') {
        Some((path, fragment)) if !fragment.is_empty() => (path, Some(fragment)),
        Some((path, _)) => (path, None),
        None => (raw, None),
    }
}
