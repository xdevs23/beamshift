// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::PathBuf;

use serde::Deserialize;

const MANIFEST_FILE: &str = "lucide-icons.json";
const GENERATED_FILE: &str = "lucide_icons.rs";
const COMPONENT_PREFIX: &str = "Icon";

enum InvalidManifestValue {
    ComponentName(String),
    LucideName(String),
    EmptyFixedClass,
}

impl fmt::Display for InvalidManifestValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ComponentName(name) => write!(
                f,
                "component {name:?} is not an {COMPONENT_PREFIX}<UpperCamelCase> identifier"
            ),
            Self::LucideName(name) => write!(
                f,
                "Lucide icon name {name:?} is not lowercase words joined by single hyphens"
            ),
            Self::EmptyFixedClass => write!(f, "fixed_class must not be empty"),
        }
    }
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct ComponentName(String);

impl TryFrom<String> for ComponentName {
    type Error = InvalidManifestValue;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let is_component_name = name.strip_prefix(COMPONENT_PREFIX).is_some_and(|rest| {
            rest.starts_with(|first: char| first.is_ascii_uppercase())
                && rest.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if is_component_name {
            Ok(Self(name))
        } else {
            Err(InvalidManifestValue::ComponentName(name))
        }
    }
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct LucideName(String);

impl TryFrom<String> for LucideName {
    type Error = InvalidManifestValue;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let is_lucide_name = name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
        if is_lucide_name {
            Ok(Self(name))
        } else {
            Err(InvalidManifestValue::LucideName(name))
        }
    }
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct FixedClass(String);

impl TryFrom<String> for FixedClass {
    type Error = InvalidManifestValue;

    fn try_from(class: String) -> Result<Self, Self::Error> {
        if class.trim().is_empty() {
            Err(InvalidManifestValue::EmptyFixedClass)
        } else {
            Ok(Self(class))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LucideIconManifest {
    icons: Vec<LucideIconEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LucideIconEntry {
    component: ComponentName,
    lucide_name: LucideName,
    fixed_class: Option<FixedClass>,
}

impl fmt::Display for LucideIconEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ComponentName(component) = &self.component;
        let LucideName(lucide_name) = &self.lucide_name;
        match &self.fixed_class {
            Some(FixedClass(class)) => {
                writeln!(f, "lucide_icon!({component}, {lucide_name:?}, {class:?});")
            }
            None => writeln!(f, "lucide_icon!({component}, {lucide_name:?});"),
        }
    }
}

#[derive(Debug)]
enum LucideIconsBuildError {
    ReadManifest(io::Error),
    ParseManifest(serde_json::Error),
    MissingOutDir(env::VarError),
    WriteGeneratedModule(io::Error),
}

impl fmt::Display for LucideIconsBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadManifest(_) => write!(f, "cannot read {MANIFEST_FILE}"),
            Self::ParseManifest(_) => write!(f, "cannot parse {MANIFEST_FILE}"),
            Self::MissingOutDir(_) => write!(f, "cargo did not set OUT_DIR"),
            Self::WriteGeneratedModule(_) => write!(f, "cannot write {GENERATED_FILE}"),
        }
    }
}

impl Error for LucideIconsBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadManifest(cause) | Self::WriteGeneratedModule(cause) => Some(cause),
            Self::ParseManifest(cause) => Some(cause),
            Self::MissingOutDir(cause) => Some(cause),
        }
    }
}

fn read_manifest() -> Result<LucideIconManifest, LucideIconsBuildError> {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(MANIFEST_FILE);
    let manifest = File::open(manifest_path).map_err(LucideIconsBuildError::ReadManifest)?;
    serde_json::from_reader(BufReader::new(manifest)).map_err(LucideIconsBuildError::ParseManifest)
}

fn main() -> Result<(), LucideIconsBuildError> {
    println!("cargo:rerun-if-changed={MANIFEST_FILE}");

    let manifest = read_manifest()?;
    let generated_module: String = manifest.icons.iter().map(ToString::to_string).collect();
    let out_dir = env::var("OUT_DIR").map_err(LucideIconsBuildError::MissingOutDir)?;
    fs::write(
        PathBuf::from(out_dir).join(GENERATED_FILE),
        generated_module,
    )
    .map_err(LucideIconsBuildError::WriteGeneratedModule)
}
