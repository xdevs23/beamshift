// SPDX-License-Identifier: AGPL-3.0-only

mod css_scanner;
mod dark_variant_scanner;
#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

const MAX_WEB_CSS_LINES: usize = 500;
const ENTRY_STYLESHEET: &str = "style.css";
const INDEX_HTML: &str = "index.html";
const SRC_DIR: &str = "src";
const CSS_FILE_EXTENSION: &str = "css";
const RUST_FILE_EXTENSION: &str = "rs";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ViolationKind {
    StyleSheetMissing,
    CssLineLimitExceeded { total_lines: usize, limit: usize },
    DisallowedCssClass { class_name: String },
    DarkTailwindVariant { token: String },
}

impl fmt::Display for ViolationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StyleSheetMissing => write!(f, "entry stylesheet not found"),
            Self::CssLineLimitExceeded { total_lines, limit } => write!(
                f,
                "web CSS total is {total_lines} lines, exceeding the {limit}-line ceiling"
            ),
            Self::DisallowedCssClass { class_name } => write!(
                f,
                "disallowed raw CSS class selector `.{class_name}` outside minimal shared primitives"
            ),
            Self::DarkTailwindVariant { token } => write!(
                f,
                "forbidden Tailwind dark: variant `{token}`; drive theming via semantic CSS tokens"
            ),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Violation {
    pub kind: ViolationKind,
    pub path: PathBuf,
    pub line: Option<usize>,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}: {}", self.path.display(), self.kind),
            None => write!(f, "{}: {}", self.path.display(), self.kind),
        }
    }
}

#[derive(Debug)]
pub enum CssHygieneCheckError {
    WebDirUnwalkable(walkdir::Error),
    FileUnreadable { path: PathBuf, cause: io::Error },
}

impl fmt::Display for CssHygieneCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WebDirUnwalkable(_) => write!(f, "cannot walk the web crate directory"),
            Self::FileUnreadable { path, .. } => write!(f, "cannot read {}", path.display()),
        }
    }
}

impl Error for CssHygieneCheckError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WebDirUnwalkable(cause) => Some(cause),
            Self::FileUnreadable { cause, .. } => Some(cause),
        }
    }
}

fn read_text(path: &Path) -> Result<String, CssHygieneCheckError> {
    let bytes = fs::read(path).map_err(|cause| CssHygieneCheckError::FileUnreadable {
        path: path.to_owned(),
        cause,
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn should_descend(web_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(web_dir) else {
        return true;
    };
    !matches!(
        relative
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str()),
        Some("dist" | "target")
    )
}

pub fn find_violations(web_dir: &Path) -> Result<Vec<Violation>, CssHygieneCheckError> {
    let mut violations = Vec::new();
    let entry_stylesheet = web_dir.join(ENTRY_STYLESHEET);
    if !entry_stylesheet.is_file() {
        violations.push(Violation {
            kind: ViolationKind::StyleSheetMissing,
            path: entry_stylesheet.clone(),
            line: None,
        });
    }

    let mut total_css_lines: usize = 0;
    let src_dir = web_dir.join(SRC_DIR);
    let index_html = web_dir.join(INDEX_HTML);

    for entry in WalkDir::new(web_dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| should_descend(web_dir, entry.path()))
    {
        let entry = entry.map_err(CssHygieneCheckError::WebDirUnwalkable)?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(CSS_FILE_EXTENSION))
        {
            let text = read_text(path)?;
            total_css_lines += text.lines().count();
            css_scanner::scan_css_file(&text, path, &mut violations);
        } else if path.starts_with(&src_dir)
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(RUST_FILE_EXTENSION))
        {
            let text = read_text(path)?;
            dark_variant_scanner::scan_rust_source(&text, path, &mut violations);
        } else if path == index_html {
            let text = read_text(path)?;
            dark_variant_scanner::scan_html_source(&text, path, &mut violations);
        }
    }

    if total_css_lines > MAX_WEB_CSS_LINES {
        violations.push(Violation {
            kind: ViolationKind::CssLineLimitExceeded {
                total_lines: total_css_lines,
                limit: MAX_WEB_CSS_LINES,
            },
            path: entry_stylesheet,
            line: None,
        });
    }

    Ok(violations)
}
