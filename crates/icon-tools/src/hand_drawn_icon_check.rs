// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use walkdir::WalkDir;

const ICONS_MODULE: &str = "web/src/icons.rs";
const SVG_FILE_EXTENSION: &str = "svg";
const SVG_MEDIA_TYPE_PREFIX: &str = "image/svg";
const DRAWING_ELEMENT_PATTERN: &str =
    r"(?i)<(?:path|rect|circle|ellipse|line|polyline|polygon)(?:[\s/>]|\z)";
const SVG_ELEMENT_PATTERN: &str = r"(?i)<svg(?:[\s/>]|\z)";
const SPRITE_ONLY_SVG_PATTERN: &str = r#"(?i)\A<svg[^<>]*>\s*<use\s+href=(?:"/assets/lucide-sprite\.svg#[a-z0-9-]+"|format!\("/assets/lucide-sprite\.svg#\{name\}"\))\s*/>\s*</svg>"#;

#[derive(Clone, Copy, Debug)]
enum ViolationKind {
    SvgFile,
    SvgDataUri,
    DrawingElement,
    SvgOutsideIconsModule,
    SvgWithoutSprite,
    IconsModuleMissing,
}

impl fmt::Display for ViolationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SvgFile => write!(f, "SVG file committed to the source tree"),
            Self::SvgDataUri => write!(f, "inline SVG data URI"),
            Self::DrawingElement => write!(f, "hand-drawn SVG shape element"),
            Self::SvgOutsideIconsModule => write!(f, "svg element outside {ICONS_MODULE}"),
            Self::SvgWithoutSprite => write!(
                f,
                "icon svg element holding anything besides one use element of the Lucide sprite"
            ),
            Self::IconsModuleMissing => write!(f, "icon module not found"),
        }
    }
}

#[derive(Debug)]
pub struct Violation {
    kind: ViolationKind,
    path: PathBuf,
    line: Option<usize>,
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
pub enum HandDrawnIconCheckError {
    PatternInvalid(regex::Error),
    CratesDirUnwalkable(walkdir::Error),
    FileUnreadable { path: PathBuf, cause: io::Error },
}

impl fmt::Display for HandDrawnIconCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PatternInvalid(_) => write!(f, "cannot compile an SVG icon pattern"),
            Self::CratesDirUnwalkable(_) => write!(f, "cannot walk the crates directory"),
            Self::FileUnreadable { path, .. } => write!(f, "cannot read {}", path.display()),
        }
    }
}

impl Error for HandDrawnIconCheckError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PatternInvalid(cause) => Some(cause),
            Self::CratesDirUnwalkable(cause) => Some(cause),
            Self::FileUnreadable { cause, .. } => Some(cause),
        }
    }
}

struct SvgIconPatterns {
    svg_data_uri: Regex,
    drawing_element: Regex,
    svg_element: Regex,
    sprite_only_svg: Regex,
}

impl SvgIconPatterns {
    fn compile() -> Result<Self, regex::Error> {
        Ok(Self {
            svg_data_uri: Regex::new(&format!(
                "(?i)data:{}",
                regex::escape(SVG_MEDIA_TYPE_PREFIX)
            ))?,
            drawing_element: Regex::new(DRAWING_ELEMENT_PATTERN)?,
            svg_element: Regex::new(SVG_ELEMENT_PATTERN)?,
            sprite_only_svg: Regex::new(SPRITE_ONLY_SVG_PATTERN)?,
        })
    }
}

struct SourceFile<'a> {
    path: &'a Path,
    text: Cow<'a, str>,
}

impl SourceFile<'_> {
    fn line_at(&self, offset: usize) -> usize {
        self.text[..offset].matches('\n').count() + 1
    }

    fn violation_at(&self, kind: ViolationKind, offset: usize) -> Violation {
        Violation {
            kind,
            path: self.path.to_owned(),
            line: Some(self.line_at(offset)),
        }
    }

    fn opens_rust_type_arguments(&self, offset: usize) -> bool {
        self.text[..offset]
            .chars()
            .next_back()
            .is_some_and(|before| before == ':' || before == '_' || before.is_alphanumeric())
    }

    fn match_offsets<'p>(&'p self, pattern: &'p Regex) -> impl Iterator<Item = usize> + 'p {
        pattern.find_iter(&self.text).map(|found| found.start())
    }

    fn element_offsets<'p>(&'p self, pattern: &'p Regex) -> impl Iterator<Item = usize> + 'p {
        self.match_offsets(pattern)
            .filter(|&offset| !self.opens_rust_type_arguments(offset))
    }
}

fn find_violations_in_file(
    patterns: &SvgIconPatterns,
    icons_module: &Path,
    path: &Path,
) -> Result<Vec<Violation>, HandDrawnIconCheckError> {
    let is_svg_file = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(SVG_FILE_EXTENSION));
    if is_svg_file {
        return Ok(vec![Violation {
            kind: ViolationKind::SvgFile,
            path: path.to_owned(),
            line: None,
        }]);
    }
    let bytes = fs::read(path).map_err(|cause| HandDrawnIconCheckError::FileUnreadable {
        path: path.to_owned(),
        cause,
    })?;
    let file = SourceFile {
        path,
        text: String::from_utf8_lossy(&bytes),
    };
    let data_uris = file
        .match_offsets(&patterns.svg_data_uri)
        .map(|offset| file.violation_at(ViolationKind::SvgDataUri, offset));
    let drawing_elements = file
        .element_offsets(&patterns.drawing_element)
        .map(|offset| file.violation_at(ViolationKind::DrawingElement, offset));
    let svg_elements = file.element_offsets(&patterns.svg_element);
    let misplaced_svg_elements: Vec<Violation> = if path == icons_module {
        svg_elements
            .filter(|&offset| !patterns.sprite_only_svg.is_match(&file.text[offset..]))
            .map(|offset| file.violation_at(ViolationKind::SvgWithoutSprite, offset))
            .collect()
    } else {
        svg_elements
            .map(|offset| file.violation_at(ViolationKind::SvgOutsideIconsModule, offset))
            .collect()
    };
    Ok(data_uris
        .chain(drawing_elements)
        .chain(misplaced_svg_elements)
        .collect())
}

pub fn find_violations(crates_dir: &Path) -> Result<Vec<Violation>, HandDrawnIconCheckError> {
    let patterns = SvgIconPatterns::compile().map_err(HandDrawnIconCheckError::PatternInvalid)?;
    let icons_module = crates_dir.join(ICONS_MODULE);
    let mut violations = Vec::new();
    if !icons_module.is_file() {
        violations.push(Violation {
            kind: ViolationKind::IconsModuleMissing,
            path: icons_module.clone(),
            line: None,
        });
    }
    for entry in WalkDir::new(crates_dir).sort_by_file_name() {
        let entry = entry.map_err(HandDrawnIconCheckError::CratesDirUnwalkable)?;
        if entry.path().is_file() {
            violations.extend(find_violations_in_file(
                &patterns,
                &icons_module,
                entry.path(),
            )?);
        }
    }
    Ok(violations)
}
