// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::string::FromUtf8Error;

use quick_xml::Writer;
use quick_xml::events::{BytesStart, BytesText, Event};
use roxmltree::{Document, Node, NodeType};

const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const SVG_ELEMENT: &str = "svg";
const SYMBOL_ELEMENT: &str = "symbol";
const METADATA_ELEMENT: &str = "metadata";
const LUCIDE_VIEW_BOX: &str = "0 0 24 24";
const SPRITE_STYLE: &str = "display:none";
const LICENSE_FILE: &str = "LICENSE";
const ICONS_DIR: &str = "icons";
const ICON_EXTENSION: &str = "svg";
const INDENT_WIDTH: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IconName(String);

impl fmt::Display for IconName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug)]
pub struct IconNameNotAFileStem(String);

impl fmt::Display for IconNameNotAFileStem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "icon name {:?} is not a single file name", self.0)
    }
}

impl Error for IconNameNotAFileStem {}

impl FromStr for IconName {
    type Err = IconNameNotAFileStem;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if Path::new(name).file_name() == Some(OsStr::new(name)) {
            Ok(Self(name.to_owned()))
        } else {
            Err(IconNameNotAFileStem(name.to_owned()))
        }
    }
}

#[derive(Debug)]
pub enum SpriteBuildError {
    LicenseUnreadable {
        path: PathBuf,
        cause: io::Error,
    },
    IconsMissing {
        icons_dir: PathBuf,
        names: Vec<IconName>,
    },
    IconUnreadable {
        path: PathBuf,
        cause: io::Error,
    },
    IconNotXml {
        path: PathBuf,
        cause: roxmltree::Error,
    },
    IconRootNotSvg {
        path: PathBuf,
        namespace: Option<String>,
        name: String,
    },
    IconViewBoxNotLucide {
        path: PathBuf,
        view_box: Option<String>,
    },
    IconElementOutsideSvgNamespace {
        path: PathBuf,
        namespace: Option<String>,
        name: String,
    },
    IconAttributeNamespaced {
        path: PathBuf,
        namespace: String,
        name: String,
    },
    SpriteUnserializable(io::Error),
    SpriteNotUtf8(FromUtf8Error),
    SpriteNotXml(roxmltree::Error),
    LicenseAlteredBySerialization,
    OutputUnwritable {
        path: PathBuf,
        cause: io::Error,
    },
}

struct DisplayedNames<'a>(&'a [IconName]);

impl fmt::Display for DisplayedNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names = self.0.iter();
        if let Some(first) = names.next() {
            write!(f, "{first}")?;
        }
        names.try_for_each(|name| write!(f, ", {name}"))
    }
}

struct DisplayedName<'a> {
    namespace: Option<&'a str>,
    name: &'a str,
}

impl fmt::Display for DisplayedName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.namespace {
            Some(namespace) => write!(f, "{{{namespace}}}{}", self.name),
            None => f.write_str(self.name),
        }
    }
}

impl fmt::Display for SpriteBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LicenseUnreadable { path, .. } => {
                write!(f, "cannot read Lucide licence {}", path.display())
            }
            Self::IconsMissing { icons_dir, names } => write!(
                f,
                "Lucide icons not found in {}: {}",
                icons_dir.display(),
                DisplayedNames(names)
            ),
            Self::IconUnreadable { path, .. } => write!(f, "cannot read {}", path.display()),
            Self::IconNotXml { path, .. } => write!(f, "{} is not well-formed XML", path.display()),
            Self::IconRootNotSvg {
                path,
                namespace,
                name,
            } => write!(
                f,
                "{}: root element is {}, expected {}",
                path.display(),
                DisplayedName {
                    namespace: namespace.as_deref(),
                    name
                },
                DisplayedName {
                    namespace: Some(SVG_NAMESPACE),
                    name: SVG_ELEMENT
                },
            ),
            Self::IconViewBoxNotLucide { path, view_box } => write!(
                f,
                "{}: viewBox is {view_box:?}, expected {LUCIDE_VIEW_BOX:?}",
                path.display()
            ),
            Self::IconElementOutsideSvgNamespace {
                path,
                namespace,
                name,
            } => write!(
                f,
                "{}: element {} is outside the SVG namespace",
                path.display(),
                DisplayedName {
                    namespace: namespace.as_deref(),
                    name
                },
            ),
            Self::IconAttributeNamespaced {
                path,
                namespace,
                name,
            } => write!(
                f,
                "{}: namespaced attribute {} cannot be copied into the sprite",
                path.display(),
                DisplayedName {
                    namespace: Some(namespace),
                    name
                },
            ),
            Self::SpriteUnserializable(_) => write!(f, "cannot serialize the sprite"),
            Self::SpriteNotUtf8(_) => write!(f, "serialized sprite is not UTF-8"),
            Self::SpriteNotXml(_) => write!(f, "serialized sprite is not well-formed XML"),
            Self::LicenseAlteredBySerialization => write!(
                f,
                "Lucide licence text does not survive XML serialization unchanged"
            ),
            Self::OutputUnwritable { path, .. } => write!(f, "cannot write {}", path.display()),
        }
    }
}

impl Error for SpriteBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LicenseUnreadable { cause, .. }
            | Self::IconUnreadable { cause, .. }
            | Self::OutputUnwritable { cause, .. }
            | Self::SpriteUnserializable(cause) => Some(cause),
            Self::IconNotXml { cause, .. } | Self::SpriteNotXml(cause) => Some(cause),
            Self::SpriteNotUtf8(cause) => Some(cause),
            Self::IconsMissing { .. }
            | Self::IconRootNotSvg { .. }
            | Self::IconViewBoxNotLucide { .. }
            | Self::IconElementOutsideSvgNamespace { .. }
            | Self::IconAttributeNamespaced { .. }
            | Self::LicenseAlteredBySerialization => None,
        }
    }
}

struct IconSource<'a> {
    name: &'a IconName,
    path: PathBuf,
    markup: String,
}

struct LucideIcon<'a, 'input> {
    name: &'a IconName,
    root: Node<'a, 'input>,
}

#[derive(Clone, Copy)]
enum MarkupContent<'a, 'input> {
    Element(Node<'a, 'input>),
    Text(&'a str),
}

impl<'a, 'input> MarkupContent<'a, 'input> {
    fn of(node: Node<'a, 'input>) -> Option<Self> {
        match node.node_type() {
            NodeType::Element => Some(Self::Element(node)),
            NodeType::Text => node
                .text()
                .filter(|text| !text.trim().is_empty())
                .map(Self::Text),
            NodeType::Root | NodeType::Comment | NodeType::PI => None,
        }
    }
}

type SpriteWriter = Writer<Vec<u8>>;

fn read_license(lucide_source: &Path) -> Result<String, SpriteBuildError> {
    let path = lucide_source.join(LICENSE_FILE);
    fs::read_to_string(&path).map_err(|cause| SpriteBuildError::LicenseUnreadable { path, cause })
}

fn icon_path(icons_dir: &Path, name: &IconName) -> PathBuf {
    icons_dir.join(format!("{name}.{ICON_EXTENSION}"))
}

fn read_icon_sources<'a>(
    icons_dir: &Path,
    icon_names: &'a BTreeSet<IconName>,
) -> Result<Vec<IconSource<'a>>, SpriteBuildError> {
    let missing: Vec<IconName> = icon_names
        .iter()
        .filter(|name| !icon_path(icons_dir, name).is_file())
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(SpriteBuildError::IconsMissing {
            icons_dir: icons_dir.to_owned(),
            names: missing,
        });
    }
    icon_names
        .iter()
        .map(|name| {
            let path = icon_path(icons_dir, name);
            match fs::read_to_string(&path) {
                Ok(markup) => Ok(IconSource { name, path, markup }),
                Err(cause) => Err(SpriteBuildError::IconUnreadable { path, cause }),
            }
        })
        .collect()
}

fn check_copied_node(path: &Path, node: Node<'_, '_>) -> Result<(), SpriteBuildError> {
    if !node.is_element() {
        return Ok(());
    }
    let tag = node.tag_name();
    if tag.namespace() != Some(SVG_NAMESPACE) {
        return Err(SpriteBuildError::IconElementOutsideSvgNamespace {
            path: path.to_owned(),
            namespace: tag.namespace().map(str::to_owned),
            name: tag.name().to_owned(),
        });
    }
    node.attributes()
        .try_for_each(|attribute| match attribute.namespace() {
            Some(namespace) => Err(SpriteBuildError::IconAttributeNamespaced {
                path: path.to_owned(),
                namespace: namespace.to_owned(),
                name: attribute.name().to_owned(),
            }),
            None => Ok(()),
        })
}

fn read_lucide_icon<'a, 'input>(
    source: &IconSource<'a>,
    document: &'a Document<'input>,
) -> Result<LucideIcon<'a, 'input>, SpriteBuildError> {
    let root = document.root_element();
    let tag = root.tag_name();
    if tag.namespace() != Some(SVG_NAMESPACE) || tag.name() != SVG_ELEMENT {
        return Err(SpriteBuildError::IconRootNotSvg {
            path: source.path.clone(),
            namespace: tag.namespace().map(str::to_owned),
            name: tag.name().to_owned(),
        });
    }
    let view_box = root.attribute("viewBox");
    if view_box != Some(LUCIDE_VIEW_BOX) {
        return Err(SpriteBuildError::IconViewBoxNotLucide {
            path: source.path.clone(),
            view_box: view_box.map(str::to_owned),
        });
    }
    root.children()
        .flat_map(|child| child.descendants())
        .try_for_each(|node| check_copied_node(&source.path, node))?;
    Ok(LucideIcon {
        name: source.name,
        root,
    })
}

fn write_element<'a, 'input: 'a>(
    writer: &mut SpriteWriter,
    start: &BytesStart<'_>,
    content: impl Iterator<Item = MarkupContent<'a, 'input>>,
) -> io::Result<()> {
    let mut content = content.peekable();
    if content.peek().is_none() {
        return writer.write_event(Event::Empty(start.borrow()));
    }
    writer.write_event(Event::Start(start.borrow()))?;
    content.try_for_each(|item| write_markup_content(writer, item))?;
    writer.write_event(Event::End(start.to_end()))
}

fn write_markup_content(
    writer: &mut SpriteWriter,
    content: MarkupContent<'_, '_>,
) -> io::Result<()> {
    match content {
        MarkupContent::Text(text) => writer.write_event(Event::Text(BytesText::new(text))),
        MarkupContent::Element(node) => {
            let start = BytesStart::new(node.tag_name().name()).with_attributes(
                node.attributes()
                    .map(|attribute| (attribute.name(), attribute.value())),
            );
            write_element(
                writer,
                &start,
                node.children().filter_map(MarkupContent::of),
            )
        }
    }
}

fn write_symbol(writer: &mut SpriteWriter, icon: &LucideIcon<'_, '_>) -> io::Result<()> {
    let start = BytesStart::new(SYMBOL_ELEMENT)
        .with_attributes([("id", icon.name.0.as_str()), ("viewBox", LUCIDE_VIEW_BOX)]);
    write_element(
        writer,
        &start,
        icon.root.children().filter_map(MarkupContent::of),
    )
}

fn write_license_metadata(writer: &mut SpriteWriter, license: &str) -> io::Result<()> {
    let start = BytesStart::new(METADATA_ELEMENT);
    writer.write_event(Event::Start(start.borrow()))?;
    writer.write_event(Event::Text(BytesText::new(license)))?;
    writer.write_event(Event::End(start.to_end()))
}

fn serialize_sprite(license: &str, icons: &[LucideIcon<'_, '_>]) -> io::Result<Vec<u8>> {
    let mut writer = Writer::new_with_indent(Vec::new(), b' ', INDENT_WIDTH);
    let start = BytesStart::new(SVG_ELEMENT)
        .with_attributes([("xmlns", SVG_NAMESPACE), ("style", SPRITE_STYLE)]);
    writer.write_event(Event::Start(start.borrow()))?;
    write_license_metadata(&mut writer, license)?;
    icons
        .iter()
        .try_for_each(|icon| write_symbol(&mut writer, icon))?;
    writer.write_event(Event::End(start.to_end()))?;
    let mut document = writer.into_inner();
    document.push(b'\n');
    Ok(document)
}

fn read_embedded_license(sprite: &str) -> Result<Option<String>, SpriteBuildError> {
    let document = Document::parse(sprite).map_err(SpriteBuildError::SpriteNotXml)?;
    Ok(document
        .root_element()
        .children()
        .find(|node| node.has_tag_name((SVG_NAMESPACE, METADATA_ELEMENT)))
        .map(|metadata| metadata.text().unwrap_or_default().to_owned()))
}

pub fn write_sprite(
    lucide_source: &Path,
    icon_names: &BTreeSet<IconName>,
    output: &Path,
) -> Result<(), SpriteBuildError> {
    let license = read_license(lucide_source)?;
    let sources = read_icon_sources(&lucide_source.join(ICONS_DIR), icon_names)?;
    let documents = sources
        .iter()
        .map(|source| {
            Document::parse(&source.markup).map_err(|cause| SpriteBuildError::IconNotXml {
                path: source.path.clone(),
                cause,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let icons = sources
        .iter()
        .zip(&documents)
        .map(|(source, document)| read_lucide_icon(source, document))
        .collect::<Result<Vec<_>, _>>()?;
    let sprite =
        serialize_sprite(&license, &icons).map_err(SpriteBuildError::SpriteUnserializable)?;
    let sprite = String::from_utf8(sprite).map_err(SpriteBuildError::SpriteNotUtf8)?;
    if read_embedded_license(&sprite)?.as_deref() != Some(license.as_str()) {
        return Err(SpriteBuildError::LicenseAlteredBySerialization);
    }
    fs::write(output, sprite).map_err(|cause| SpriteBuildError::OutputUnwritable {
        path: output.to_owned(),
        cause,
    })
}
