// SPDX-License-Identifier: AGPL-3.0-only

const CLOSING_PUNCTUATION: [char; 9] = [',', '.', '!', '?', ';', ':', ')', ']', '}'];

/// Turns the growing hypothesis of each recognizer segment into append-only text for a terminal.
#[derive(Debug, Default)]
pub(crate) struct DeltaTracker {
    committed_bytes: usize,
    dictation_tail: DictationTail,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DictationTail {
    #[default]
    Empty,
    Whitespace,
    Word,
}

impl DeltaTracker {
    pub(crate) fn update(&mut self, hypothesis: &str) -> Option<String> {
        let text = clean_segment_text(hypothesis);
        let start =
            (self.committed_bytes..text.len()).find(|&index| text.is_char_boundary(index))?;
        let suffix = text.get(start..)?;
        let separated = self.committed_bytes == 0
            && self.dictation_tail == DictationTail::Word
            && !suffix.starts_with(|first: char| {
                first.is_whitespace() || CLOSING_PUNCTUATION.contains(&first)
            });
        self.committed_bytes = text.len();
        self.dictation_tail = if suffix.ends_with(char::is_whitespace) {
            DictationTail::Whitespace
        } else {
            DictationTail::Word
        };
        Some(if separated {
            format!(" {suffix}")
        } else {
            suffix.to_owned()
        })
    }

    pub(crate) fn finish_segment(&mut self) {
        self.committed_bytes = 0;
    }
}

/// Control characters become spaces so dictation never submits a command line. A language tag still
/// being spelled out at the end is held back until it completes.
fn clean_segment_text(hypothesis: &str) -> String {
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
