// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::LazyLock;

use math_core::{LatexToMathML, MathCoreConfig, MathDisplay, TaggingStrategy};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MathKind {
    Inline,
    Display,
}

static MATH_CONVERTER: LazyLock<Option<LatexToMathML>> = LazyLock::new(|| {
    let config = MathCoreConfig {
        tags: TaggingStrategy::None,
        id_prefix: String::from("bs-math-"),
        ..MathCoreConfig::default()
    };
    LatexToMathML::new(config, Vec::new()).ok()
});

#[must_use]
pub(crate) fn render_mathml(latex: &str, kind: MathKind) -> Option<String> {
    if latex.trim().is_empty() {
        return None;
    }
    let display = match kind {
        MathKind::Inline => MathDisplay::Inline,
        MathKind::Display => MathDisplay::Block,
    };
    let converter = MATH_CONVERTER.as_ref()?;
    let output = converter.convert_with_local_state(latex, display).ok()?;
    is_safe_mathml(&output.mathml).then_some(output.mathml)
}

#[must_use]
pub(crate) fn fallback_math_source(latex: &str, kind: MathKind) -> String {
    match kind {
        MathKind::Inline => format!("${latex}$"),
        MathKind::Display => format!("$${latex}$$"),
    }
}

fn is_safe_mathml(mathml: &str) -> bool {
    if !mathml.starts_with("<math") || !mathml.ends_with("</math>") {
        return false;
    }
    let mut rest = mathml;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            return false;
        };
        let inside = &after_open[..close];
        let trimmed = inside.strip_prefix('/').unwrap_or(inside);
        let tag_end = trimmed
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
            .unwrap_or(trimmed.len());
        let tag_name = &trimmed[..tag_end];
        if !is_allowed_mathml_tag(tag_name) {
            return false;
        }
        let attrs = &trimmed[tag_end..];
        if contains_forbidden_attribute(attrs) {
            return false;
        }
        rest = &after_open[close + 1..];
    }
    true
}

fn is_allowed_mathml_tag(tag: &str) -> bool {
    matches!(
        tag,
        "math"
            | "mi"
            | "mn"
            | "mo"
            | "mtext"
            | "mrow"
            | "mfrac"
            | "msqrt"
            | "mroot"
            | "msub"
            | "msup"
            | "msubsup"
            | "munder"
            | "mover"
            | "munderover"
            | "mmultiscripts"
            | "mprescripts"
            | "mpadded"
            | "mphantom"
            | "mtable"
            | "mtr"
            | "mtd"
            | "menclose"
            | "mspace"
            | "b"
            | "i"
            | "em"
            | "code"
            | "span"
            | "s"
            | "u"
    )
}

fn contains_forbidden_attribute(attrs: &str) -> bool {
    let lower = attrs.to_ascii_lowercase();
    if lower.contains("javascript:") {
        return true;
    }
    lower.split_ascii_whitespace().any(|token| {
        let name = token
            .split('=')
            .next()
            .unwrap_or(token)
            .trim_start_matches('/');
        matches!(name, "href" | "xlink:href" | "src" | "style") || name.starts_with("on")
    })
}
