// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod build_codegen;
mod build_validate;
mod schema;

use serde::Deserialize;
use serde::de::DeserializeOwned;

pub(crate) use schema::{SkillAction, SkillDelivery, SkillRole, SkillTier};

const SKILLS_DIR: &str = "skills";
const MODEL_GUIDANCE_DIR: &str = "model-guidance";
const REVIEW_LENSES_DIR: &str = "review-lenses";
const REVIEW_PROTOCOL_FILE: &str = "review-protocol.md";
const GENERATED_FILE: &str = "embedded_registry.rs";
const FRONTMATTER_DELIMITER: &str = "+++";

#[derive(Debug)]
pub(crate) enum SkillsBuildError {
    MissingEnvVar {
        name: &'static str,
        source: env::VarError,
    },
    ReadDir {
        path: PathBuf,
        source: io::Error,
    },
    ReadFile {
        path: PathBuf,
        source: io::Error,
    },
    WriteFile {
        path: PathBuf,
        source: io::Error,
    },
    NonUtf8Path(PathBuf),
    MissingFrontmatter(PathBuf),
    ParseFrontmatter {
        path: PathBuf,
        source: toml::de::Error,
    },
    Validation {
        path: PathBuf,
        message: String,
    },
    Format(fmt::Error),
}

impl fmt::Display for SkillsBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEnvVar { name, .. } => {
                write!(f, "missing build environment variable {name}")
            }
            Self::ReadDir { path, .. } => write!(f, "failed to read directory {}", path.display()),
            Self::ReadFile { path, .. } => write!(f, "failed to read {}", path.display()),
            Self::WriteFile { path, .. } => write!(f, "failed to write {}", path.display()),
            Self::NonUtf8Path(path) => write!(f, "non-utf-8 path: {}", path.display()),
            Self::MissingFrontmatter(path) => {
                write!(
                    f,
                    "missing TOML frontmatter delimited by {FRONTMATTER_DELIMITER} in {}",
                    path.display()
                )
            }
            Self::ParseFrontmatter { path, .. } => {
                write!(f, "invalid TOML frontmatter in {}", path.display())
            }
            Self::Validation { path, message } => {
                write!(f, "invalid frontmatter in {}: {message}", path.display())
            }
            Self::Format(_) => f.write_str("failed to format generated skills registry"),
        }
    }
}

impl Error for SkillsBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MissingEnvVar { source, .. } => Some(source),
            Self::ReadDir { source, .. }
            | Self::ReadFile { source, .. }
            | Self::WriteFile { source, .. } => Some(source),
            Self::ParseFrontmatter { source, .. } => Some(source),
            Self::Format(source) => Some(source),
            Self::NonUtf8Path(_) | Self::MissingFrontmatter(_) | Self::Validation { .. } => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSkillFrontmatter {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) delivery: String,
    pub(crate) tier: String,
    #[serde(default)]
    pub(crate) roles: Vec<String>,
    #[serde(default)]
    pub(crate) default_for_roles: Vec<String>,
    #[serde(default)]
    pub(crate) actions: Vec<String>,
    #[serde(default)]
    pub(crate) extensions: Vec<String>,
    #[serde(default)]
    pub(crate) repo_path_patterns: Vec<String>,
    #[serde(default)]
    pub(crate) touched_path_patterns: Vec<String>,
    #[serde(default)]
    pub(crate) signal_terms: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawModelGuidanceFrontmatter {
    pub(crate) models: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawReviewLensFrontmatter {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) always: Option<bool>,
    #[serde(default)]
    pub(crate) require_touched_surface: Option<bool>,
    #[serde(default)]
    pub(crate) inherit_language_extensions: Option<bool>,
    #[serde(default)]
    pub(crate) include_language_skills: bool,
    #[serde(default)]
    pub(crate) include_board_context: bool,
    #[serde(default)]
    pub(crate) include_agents_md: bool,
    #[serde(default)]
    pub(crate) actions: Vec<String>,
    #[serde(default)]
    pub(crate) extensions: Vec<String>,
    #[serde(default)]
    pub(crate) path_patterns: Vec<String>,
    #[serde(default)]
    pub(crate) signal_terms: Vec<String>,
}

pub(crate) struct ParsedSkillDoc {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) delivery: SkillDelivery,
    pub(crate) tier: SkillTier,
    pub(crate) roles: Vec<SkillRole>,
    pub(crate) default_for_roles: Vec<SkillRole>,
    pub(crate) actions: Vec<SkillAction>,
    pub(crate) extensions: Vec<String>,
    pub(crate) repo_path_patterns: Vec<String>,
    pub(crate) touched_path_patterns: Vec<String>,
    pub(crate) signal_terms: Vec<String>,
    pub(crate) body: String,
}

pub(crate) struct ParsedGuidanceDoc {
    pub(crate) id: String,
    pub(crate) models: Vec<String>,
    pub(crate) body: String,
}

pub(crate) struct ParsedReviewLensContext {
    pub(crate) include_language_skills: bool,
    pub(crate) include_board_context: bool,
    pub(crate) include_agents_md: bool,
}

pub(crate) struct ParsedReviewLensDoc {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) always: bool,
    pub(crate) require_touched_surface: bool,
    pub(crate) context: ParsedReviewLensContext,
    pub(crate) actions: Vec<SkillAction>,
    pub(crate) extensions: Vec<String>,
    pub(crate) path_patterns: Vec<String>,
    pub(crate) signal_terms: Vec<String>,
    pub(crate) body: String,
}

fn split_frontmatter<'a>(
    path: &Path,
    content: &'a str,
) -> Result<(&'a str, &'a str), SkillsBuildError> {
    let rest = content
        .strip_prefix(FRONTMATTER_DELIMITER)
        .and_then(|tail| {
            tail.strip_prefix('\n')
                .or_else(|| tail.strip_prefix("\r\n"))
        })
        .ok_or_else(|| SkillsBuildError::MissingFrontmatter(path.to_path_buf()))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == FRONTMATTER_DELIMITER {
            let frontmatter = &rest[..offset];
            let body = rest[offset + line.len()..].trim();
            if body.is_empty() {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: String::from("markdown body must not be empty"),
                });
            }
            return Ok((frontmatter, body));
        }
        offset += line.len();
    }
    Err(SkillsBuildError::MissingFrontmatter(path.to_path_buf()))
}

fn list_markdown_files(dir: &Path) -> Result<Vec<PathBuf>, SkillsBuildError> {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files = Vec::new();
    let entries = fs::read_dir(dir).map_err(|source| SkillsBuildError::ReadDir {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| SkillsBuildError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") && path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn load_markdown_docs<Raw, Out>(
    dir: &Path,
    validate: impl Fn(&Path, Raw, &str) -> Result<Out, SkillsBuildError>,
) -> Result<Vec<Out>, SkillsBuildError>
where
    Raw: DeserializeOwned,
{
    let mut docs = Vec::new();
    for path in list_markdown_files(dir)? {
        let content = fs::read_to_string(&path).map_err(|source| SkillsBuildError::ReadFile {
            path: path.clone(),
            source,
        })?;
        let (frontmatter, body) = split_frontmatter(&path, &content)?;
        let raw: Raw =
            toml::from_str(frontmatter).map_err(|source| SkillsBuildError::ParseFrontmatter {
                path: path.clone(),
                source,
            })?;
        docs.push(validate(&path, raw, body)?);
    }
    Ok(docs)
}

fn load_plain_markdown(path: &Path) -> Result<String, SkillsBuildError> {
    println!("cargo:rerun-if-changed={}", path.display());
    let content = fs::read_to_string(path).map_err(|source| SkillsBuildError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from("markdown body must not be empty"),
        });
    }
    Ok(trimmed.to_owned())
}

fn main() -> Result<(), SkillsBuildError> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").map_err(|source| {
        SkillsBuildError::MissingEnvVar {
            name: "CARGO_MANIFEST_DIR",
            source,
        }
    })?);
    let out_dir =
        PathBuf::from(
            env::var("OUT_DIR").map_err(|source| SkillsBuildError::MissingEnvVar {
                name: "OUT_DIR",
                source,
            })?,
        );

    let skills = load_markdown_docs(
        &manifest_dir.join(SKILLS_DIR),
        build_validate::validate_skill,
    )?;
    let guidance = load_markdown_docs(
        &manifest_dir.join(MODEL_GUIDANCE_DIR),
        build_validate::validate_guidance,
    )?;
    build_validate::validate_unique_guidance_models(
        &manifest_dir.join(MODEL_GUIDANCE_DIR),
        &guidance,
    )?;
    let language_extensions = build_validate::collect_language_extensions(&skills);
    let review_protocol = load_plain_markdown(&manifest_dir.join(REVIEW_PROTOCOL_FILE))?;
    let review_lenses_dir = manifest_dir.join(REVIEW_LENSES_DIR);
    let review_lenses = load_markdown_docs(&review_lenses_dir, |path, raw, body| {
        build_validate::validate_review_lens(path, raw, body, &language_extensions)
    })?;
    build_validate::validate_review_lens_set(&review_lenses_dir, &review_lenses)?;

    let generated = build_codegen::render_generated_source(
        &skills,
        &guidance,
        &review_protocol,
        &review_lenses,
    )?;
    let out_path = out_dir.join(GENERATED_FILE);
    fs::write(&out_path, generated).map_err(|source| SkillsBuildError::WriteFile {
        path: out_path,
        source,
    })
}
