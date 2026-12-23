// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationInsert {
    pub utf16_offset: usize,
    pub inserted_any: bool,
}

impl DictationInsert {
    #[must_use]
    pub const fn at_utf16(utf16_offset: usize) -> Self {
        Self {
            utf16_offset,
            inserted_any: false,
        }
    }

    pub const fn move_to(&mut self, utf16_offset: usize) {
        self.utf16_offset = utf16_offset;
        self.inserted_any = false;
    }

    pub fn shift_by(&mut self, added_utf16: usize, max_utf16: usize) {
        self.utf16_offset = self.utf16_offset.saturating_add(added_utf16).min(max_utf16);
    }

    pub fn apply_delta(&mut self, draft: &mut String, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        let insert_byte = utf16_offset_to_byte_index(draft, self.utf16_offset);
        let first_in_session = !self.inserted_any || draft.is_empty();
        let chunk = if first_in_session {
            let trimmed = delta.trim_start();
            if trimmed.is_empty() {
                return false;
            }
            trimmed
        } else {
            delta
        };
        let base_utf16 = byte_index_to_utf16_offset(draft, insert_byte);
        let prev_char = draft
            .get(..insert_byte)
            .and_then(|prefix| prefix.chars().next_back());
        let next_char = draft
            .get(insert_byte..)
            .and_then(|suffix| suffix.chars().next());
        let first_char = chunk.chars().next();
        let last_char = chunk.chars().next_back();
        let needs_leading_space = first_in_session
            && prev_char.is_some_and(|ch| !ch.is_whitespace() && !is_opening_punctuation(ch))
            && !first_char.is_some_and(is_closing_punctuation);
        let needs_trailing_space = next_char
            .is_some_and(|ch| !ch.is_whitespace() && !is_closing_punctuation(ch))
            && last_char.is_some_and(|ch| !ch.is_whitespace());

        let mut write_pos = insert_byte;
        let mut added_utf16 = 0_usize;
        if needs_leading_space {
            draft.insert(write_pos, ' ');
            write_pos += ' '.len_utf8();
            added_utf16 += 1;
        }
        draft.insert_str(write_pos, chunk);
        write_pos += chunk.len();
        added_utf16 += chunk.encode_utf16().count();
        if needs_trailing_space {
            draft.insert(write_pos, ' ');
        }
        self.utf16_offset = base_utf16 + added_utf16;
        self.inserted_any = true;
        true
    }
}

#[must_use]
pub fn utf16_offset_to_byte_index(text: &str, utf16_offset: usize) -> usize {
    let mut seen_utf16 = 0_usize;
    for (byte_idx, ch) in text.char_indices() {
        if seen_utf16 >= utf16_offset {
            return byte_idx;
        }
        seen_utf16 = seen_utf16.saturating_add(ch.len_utf16());
    }
    text.len()
}

#[must_use]
pub fn byte_index_to_utf16_offset(text: &str, byte_index: usize) -> usize {
    text.get(..byte_index).map_or_else(
        || text.encode_utf16().count(),
        |prefix| prefix.encode_utf16().count(),
    )
}

const fn is_closing_punctuation(ch: char) -> bool {
    matches!(ch, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}')
}

const fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`')
}

#[cfg(test)]
mod tests {
    use super::{DictationInsert, byte_index_to_utf16_offset, utf16_offset_to_byte_index};

    #[test]
    fn streams_subword_chunks_without_mid_word_spaces() {
        let mut draft = String::new();
        let mut insert = DictationInsert::at_utf16(0);
        for chunk in [" wi", "ndow", " basic", "ally", " try", "ing", " ste", "p"] {
            let applied = insert.apply_delta(&mut draft, chunk);
            assert!(applied);
        }
        assert_eq!(draft, "window basically trying step");
        assert_eq!(insert.utf16_offset, draft.encode_utf16().count());
    }

    #[test]
    fn appends_new_session_with_single_space_only_when_needed() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(draft.encode_utf16().count());
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");

        let mut trailing_space = String::from("Hello ");
        let mut insert_after_space =
            DictationInsert::at_utf16(trailing_space.encode_utf16().count());
        assert!(insert_after_space.apply_delta(&mut trailing_space, "world"));
        assert_eq!(trailing_space, "Hello world");

        let mut leading_and_trailing_space = String::from("Hello ");
        let mut insert_both_spaces =
            DictationInsert::at_utf16(leading_and_trailing_space.encode_utf16().count());
        assert!(insert_both_spaces.apply_delta(&mut leading_and_trailing_space, " world"));
        assert_eq!(leading_and_trailing_space, "Hello world");
    }

    #[test]
    fn omits_space_before_closing_punctuation_and_inserts_at_utf16_cursor() {
        let mut draft = String::from("Hello");
        let mut punct = DictationInsert::at_utf16(draft.encode_utf16().count());
        assert!(punct.apply_delta(&mut draft, ","));
        assert!(punct.apply_delta(&mut draft, " world"));
        assert!(punct.apply_delta(&mut draft, "!"));
        assert_eq!(draft, "Hello, world!");

        let mut mid = String::from("Hi 🚀!");
        let mut at_emoji_end = DictationInsert::at_utf16(5);
        assert!(at_emoji_end.apply_delta(&mut mid, "there"));
        assert!(at_emoji_end.apply_delta(&mut mid, " now"));
        assert_eq!(mid, "Hi 🚀 there now!");
        assert_eq!(at_emoji_end.utf16_offset, 15);
    }

    #[test]
    fn ignores_leading_whitespace_only_chunk_before_first_word() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(5);
        assert!(!insert.apply_delta(&mut draft, "   "));
        assert!(!insert.inserted_any);
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");
    }

    #[test]
    fn inserts_separating_space_before_existing_text_at_start_and_middle() {
        let mut start_draft = String::from("Hello world");
        let mut at_start = DictationInsert::at_utf16(0);
        assert!(at_start.apply_delta(&mut start_draft, "Thanks"));
        assert_eq!(start_draft, "Thanks Hello world");
        assert_eq!(at_start.utf16_offset, 6);
        assert!(at_start.apply_delta(&mut start_draft, "!"));
        assert_eq!(start_draft, "Thanks! Hello world");
        assert_eq!(at_start.utf16_offset, 7);

        let mut mid_draft = String::from("Hello world");
        let mut before_world = DictationInsert::at_utf16(6);
        assert!(before_world.apply_delta(&mut mid_draft, "big"));
        assert_eq!(mid_draft, "Hello big world");
        assert_eq!(before_world.utf16_offset, 9);
    }

    #[test]
    fn omits_leading_space_after_opening_punctuation() {
        let mut draft = String::from("(");
        let mut insert = DictationInsert::at_utf16(1);
        assert!(insert.apply_delta(&mut draft, "hello"));
        assert_eq!(draft, "(hello");

        let mut braces = String::from("{}");
        let mut inside_braces = DictationInsert::at_utf16(1);
        assert!(inside_braces.apply_delta(&mut braces, "hello"));
        assert_eq!(braces, "{hello}");
    }

    #[test]
    fn resets_boundary_state_after_manual_cursor_move() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(5);
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");

        draft.push(' ');
        insert.move_to(draft.encode_utf16().count());
        assert!(!insert.inserted_any);
        assert!(insert.apply_delta(&mut draft, " next"));
        assert_eq!(draft, "Hello world next");
    }

    #[test]
    fn clamps_oversized_offset_and_converts_surrogate_pairs() {
        let text = "a🚀b";
        assert_eq!(utf16_offset_to_byte_index(text, 0), 0);
        assert_eq!(utf16_offset_to_byte_index(text, 1), 1);
        assert_eq!(utf16_offset_to_byte_index(text, 2), 5);
        assert_eq!(utf16_offset_to_byte_index(text, 3), 5);
        assert_eq!(utf16_offset_to_byte_index(text, 99), text.len());
        assert_eq!(byte_index_to_utf16_offset(text, 5), 3);
        assert_eq!(byte_index_to_utf16_offset(text, 99), 4);

        let mut draft = String::from("Hi");
        let mut insert = DictationInsert::at_utf16(999);
        assert!(insert.apply_delta(&mut draft, "there"));
        assert_eq!(draft, "Hi there");
        assert_eq!(insert.utf16_offset, 8);
    }

    #[test]
    fn shifts_insertion_offset_and_clamps_to_draft_length() {
        let mut insert = DictationInsert::at_utf16(5);
        insert.shift_by(8, 20);
        assert_eq!(insert.utf16_offset, 13);

        insert.shift_by(10, 15);
        assert_eq!(insert.utf16_offset, 15);
    }
}
