// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Default)]
pub(crate) struct DeltaTracker {
    committed_bytes: usize,
}

impl DeltaTracker {
    pub(crate) fn update(&mut self, hypothesis: &str) -> Option<String> {
        let text = clean_transcript(hypothesis);
        let start =
            (self.committed_bytes..text.len()).find(|&index| text.is_char_boundary(index))?;
        let suffix = text.get(start..)?.to_owned();
        self.committed_bytes = text.len();
        Some(suffix)
    }
}

fn clean_transcript(hypothesis: &str) -> String {
    let mut cleaned = String::with_capacity(hypothesis.len());
    let mut rest = hypothesis;
    while let Some((before, after_open)) = rest.split_once('<') {
        push_printable(&mut cleaned, before);
        match scan_language_tag(after_open) {
            TagScan::Complete { rest: after_tag } => rest = after_tag,
            TagScan::Unterminated => return cleaned.trim_start().to_owned(),
            TagScan::NotATag => {
                cleaned.push('<');
                rest = after_open;
            }
        }
    }
    push_printable(&mut cleaned, rest);
    cleaned.trim_start().to_owned()
}

fn push_printable(cleaned: &mut String, text: &str) {
    cleaned.extend(text.chars().map(|character| {
        if character.is_control() {
            ' '
        } else {
            character
        }
    }));
}

enum TagScan<'text> {
    Complete { rest: &'text str },
    Unterminated,
    NotATag,
}

fn scan_language_tag(after_open: &str) -> TagScan<'_> {
    let is_tag_character =
        |character: char| character.is_ascii_alphanumeric() || matches!(character, '-' | '_');
    match after_open.find(|character: char| !is_tag_character(character)) {
        None => TagScan::Unterminated,
        Some(0) => TagScan::NotATag,
        Some(end) => after_open
            .get(end..)
            .and_then(|tail| tail.strip_prefix('>'))
            .map_or(TagScan::NotATag, |rest| TagScan::Complete { rest }),
    }
}
