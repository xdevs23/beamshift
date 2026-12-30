// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use super::dark_variant_scanner::scan_dark_tokens_in_text;
use super::{Violation, ViolationKind};

const ALLOWED_CLASS_PREFIXES: &[&str] = &["bs-rim-", "bs-scroll-", "bs-shimmer-"];
const ALLOWED_EXACT_CLASSES: &[&str] = &["css-spinner", "markdown-body", "shiki"];
const SKIPPED_AT_RULES: &[&str] = &[
    "font-face",
    "keyframes",
    "-webkit-keyframes",
    "property",
    "theme",
];

fn is_allowed_css_class(class_name: &str) -> bool {
    ALLOWED_EXACT_CLASSES.contains(&class_name)
        || ALLOWED_CLASS_PREFIXES
            .iter()
            .any(|prefix| class_name.starts_with(prefix) && class_name.len() > prefix.len())
}

fn is_css_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'-' || !byte.is_ascii()
}

fn is_css_ident_continue(byte: u8) -> bool {
    is_css_ident_start(byte) || byte.is_ascii_digit()
}

struct CssCursor<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl<'a> CssCursor<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn advance(&mut self) {
        if let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == b'\n' {
                self.line += 1;
            }
        }
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        if byte == b'\n' {
            self.line += 1;
        }
        Some(byte)
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
                self.advance();
            }
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                self.advance();
                self.advance();
                while let Some(byte) = self.bump() {
                    if byte == b'*' && self.peek() == Some(b'/') {
                        self.advance();
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn skip_string(&mut self, quote: u8) {
        self.advance();
        while let Some(byte) = self.bump() {
            if byte == b'\\' {
                self.advance();
            } else if byte == quote {
                break;
            }
        }
    }

    fn starts_with_url_fn(&self) -> bool {
        self.bytes
            .get(self.pos..self.pos + 4)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(b"url("))
    }

    fn skip_url_fn(&mut self) {
        for _ in 0..4 {
            self.advance();
        }
        while let Some(byte) = self.peek() {
            match byte {
                b'"' | b'\'' => self.skip_string(byte),
                b'\\' => {
                    self.advance();
                    self.advance();
                }
                b')' => {
                    self.advance();
                    break;
                }
                _ => self.advance(),
            }
        }
    }

    fn read_ident(&mut self) -> Option<String> {
        let start = self.pos;
        let first = self.peek()?;
        if !is_css_ident_start(first) {
            return None;
        }
        self.advance();
        while self.peek().is_some_and(is_css_ident_continue) {
            self.advance();
        }
        self.source.get(start..self.pos).map(str::to_owned)
    }

    fn skip_balanced_braces(&mut self) {
        let mut depth: usize = 1;
        while depth > 0 {
            self.skip_ws_and_comments();
            let Some(byte) = self.peek() else {
                break;
            };
            match byte {
                b'"' | b'\'' => self.skip_string(byte),
                b'{' => {
                    self.advance();
                    depth += 1;
                }
                b'}' => {
                    self.advance();
                    depth -= 1;
                }
                _ => self.advance(),
            }
        }
    }

    fn scan_at_rule(&mut self, path: &Path, violations: &mut Vec<Violation>) {
        self.advance();
        let name = self.read_ident().unwrap_or_default().to_ascii_lowercase();
        let prelude_start = self.pos;
        let prelude_line = self.line;
        while let Some(byte) = self.peek() {
            match byte {
                b'/' if self.peek_at(1) == Some(b'*') => self.skip_ws_and_comments(),
                b'"' | b'\'' => self.skip_string(byte),
                b';' | b'{' | b'}' => break,
                _ => self.advance(),
            }
        }
        let prelude_end = self.pos;
        if name == "apply"
            && let Some(prelude) = self.source.get(prelude_start..prelude_end)
        {
            scan_dark_tokens_in_text(prelude, prelude_line, path, violations);
        }
        match self.peek() {
            Some(b'{') => {
                self.advance();
                if SKIPPED_AT_RULES.contains(&name.as_str()) {
                    self.skip_balanced_braces();
                } else {
                    self.scan_rule_list(true, path, violations);
                }
            }
            Some(b';') => self.advance(),
            _ => {}
        }
    }

    fn scan_rule_list(
        &mut self,
        stop_at_brace: bool,
        path: &Path,
        violations: &mut Vec<Violation>,
    ) {
        loop {
            self.skip_ws_and_comments();
            match self.peek() {
                None => return,
                Some(b'}') => {
                    self.advance();
                    if stop_at_brace {
                        return;
                    }
                }
                Some(b';') => self.advance(),
                Some(b'@') => self.scan_at_rule(path, violations),
                Some(_) => self.scan_statement_or_rule(stop_at_brace, path, violations),
            }
        }
    }

    fn scan_statement_or_rule(
        &mut self,
        stop_at_brace: bool,
        path: &Path,
        violations: &mut Vec<Violation>,
    ) {
        let mut candidates: Vec<(String, usize)> = Vec::new();
        let mut bracket_depth: usize = 0;

        while let Some(byte) = self.peek() {
            match byte {
                b'/' if self.peek_at(1) == Some(b'*') => self.skip_ws_and_comments(),
                b'"' | b'\'' => self.skip_string(byte),
                b'[' => {
                    self.advance();
                    bracket_depth += 1;
                }
                b']' => {
                    self.advance();
                    bracket_depth = bracket_depth.saturating_sub(1);
                }
                b'u' | b'U' if bracket_depth == 0 && self.starts_with_url_fn() => {
                    self.skip_url_fn();
                }
                b'.' if bracket_depth == 0 => {
                    let line = self.line;
                    self.advance();
                    if let Some(class_name) = self.read_ident() {
                        candidates.push((class_name, line));
                    }
                }
                b'{' => {
                    self.advance();
                    for (class_name, line) in candidates {
                        if !is_allowed_css_class(&class_name) {
                            violations.push(Violation {
                                kind: ViolationKind::DisallowedCssClass { class_name },
                                path: path.to_owned(),
                                line: Some(line),
                            });
                        }
                    }
                    self.scan_rule_list(true, path, violations);
                    return;
                }
                b';' => {
                    self.advance();
                    return;
                }
                b'}' => {
                    if !stop_at_brace {
                        self.advance();
                    }
                    return;
                }
                _ => self.advance(),
            }
        }
    }
}

pub(super) fn scan_css_file(source: &str, path: &Path, violations: &mut Vec<Violation>) {
    let mut cursor = CssCursor::new(source);
    cursor.scan_rule_list(false, path, violations);
}
