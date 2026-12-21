// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NamespaceId(i64);

impl NamespaceId {
    pub const fn new(value: i64) -> Result<Self, NamespaceParseError> {
        if value <= 0 {
            return Err(NamespaceParseError::InvalidId { raw: value });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn constant<const ID: i64>() -> Self {
        const {
            assert!(ID > 0, "namespace id must be greater than zero");
        }
        Self(ID)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for NamespaceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl TryFrom<i64> for NamespaceId {
    type Error = NamespaceParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

const fn is_valid_segment_byte(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
}

const fn validate_segment_bytes(bytes: &[u8]) -> Result<(), NamespaceParseError> {
    if bytes.is_empty() {
        return Err(NamespaceParseError::EmptySegment);
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !is_valid_segment_byte(byte) {
            return Err(NamespaceParseError::InvalidSegmentChar { byte });
        }
        index += 1;
    }
    Ok(())
}

const fn assert_valid_segment(name: &'static str) {
    let result = validate_segment_bytes(name.as_bytes());
    assert!(
        !matches!(result, Err(NamespaceParseError::EmptySegment)),
        "namespace segment cannot be empty"
    );
    assert!(
        result.is_ok(),
        "namespace segment must contain only ASCII lowercase letters, digits, '_' or '-'"
    );
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NamespaceSegment(String);

impl NamespaceSegment {
    pub fn parse(raw: &str) -> Result<Self, NamespaceParseError> {
        validate_segment_bytes(raw.as_bytes())?;
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for NamespaceSegment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for NamespaceSegment {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for NamespaceSegment {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for NamespaceSegment {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for NamespaceSegment {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl FromStr for NamespaceSegment {
    type Err = NamespaceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<&str> for NamespaceSegment {
    type Error = NamespaceParseError;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for NamespaceSegment {
    type Error = NamespaceParseError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamespaceNode {
    pub id: NamespaceId,
    pub parent_id: Option<NamespaceId>,
    pub name: NamespaceSegment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NamespaceDecl {
    id: NamespaceId,
    parent_id: Option<NamespaceId>,
    name: &'static str,
}

impl NamespaceDecl {
    #[must_use]
    pub const fn root(id: NamespaceId, name: &'static str) -> Self {
        assert_valid_segment(name);
        Self {
            id,
            parent_id: None,
            name,
        }
    }

    #[must_use]
    pub const fn child(id: NamespaceId, parent_id: NamespaceId, name: &'static str) -> Self {
        assert_valid_segment(name);
        Self {
            id,
            parent_id: Some(parent_id),
            name,
        }
    }

    #[must_use]
    pub const fn id(self) -> NamespaceId {
        self.id
    }

    #[must_use]
    pub const fn parent_id(self) -> Option<NamespaceId> {
        self.parent_id
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        self.name
    }

    #[must_use]
    pub fn to_node(self) -> NamespaceNode {
        NamespaceNode {
            id: self.id,
            parent_id: self.parent_id,
            name: NamespaceSegment(self.name.to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceParseError {
    InvalidId { raw: i64 },
    EmptySegment,
    InvalidSegmentChar { byte: u8 },
}

impl fmt::Display for NamespaceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { raw } => {
                write!(formatter, "namespace id must be positive, got {raw}")
            }
            Self::EmptySegment => formatter.write_str("namespace segment cannot be empty"),
            Self::InvalidSegmentChar { byte } => {
                if byte.is_ascii_graphic() || *byte == b' ' {
                    write!(
                        formatter,
                        "namespace segment contains invalid character '{}'",
                        char::from(*byte)
                    )
                } else {
                    write!(
                        formatter,
                        "namespace segment contains invalid byte 0x{byte:02x}"
                    )
                }
            }
        }
    }
}

impl Error for NamespaceParseError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceTreeError {
    DuplicateId {
        id: NamespaceId,
    },
    DuplicateName {
        parent_id: Option<NamespaceId>,
        name: NamespaceSegment,
    },
    MissingParent {
        id: NamespaceId,
        parent_id: NamespaceId,
    },
    CycleDetected {
        id: NamespaceId,
    },
}

impl fmt::Display for NamespaceTreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { id } => write!(formatter, "duplicate namespace id {id}"),
            Self::DuplicateName {
                parent_id: Some(parent_id),
                name,
            } => write!(
                formatter,
                "duplicate namespace segment '{name}' under parent {parent_id}"
            ),
            Self::DuplicateName {
                parent_id: None,
                name,
            } => write!(formatter, "duplicate root namespace segment '{name}'"),
            Self::MissingParent { id, parent_id } => {
                write!(
                    formatter,
                    "namespace {id} references missing parent {parent_id}"
                )
            }
            Self::CycleDetected { id } => {
                write!(formatter, "namespace {id} participates in a parent cycle")
            }
        }
    }
}

impl Error for NamespaceTreeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedNamespace {
    node: NamespaceNode,
    canonical_path: String,
    ancestors: Vec<NamespaceId>,
    children: Vec<NamespaceId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceResolver {
    nodes: Vec<ResolvedNamespace>,
    by_id: HashMap<NamespaceId, usize>,
    roots: Vec<NamespaceId>,
    by_path: HashMap<String, NamespaceId>,
    by_parent_name: HashMap<Option<NamespaceId>, HashMap<NamespaceSegment, NamespaceId>>,
}

struct PendingNode {
    node: NamespaceNode,
    canonical_path: String,
    ancestors: Vec<NamespaceId>,
}

type NodesByParent = HashMap<Option<NamespaceId>, BTreeMap<NamespaceSegment, NamespaceNode>>;
type ParentNameIndex = HashMap<Option<NamespaceId>, HashMap<NamespaceSegment, NamespaceId>>;

impl NamespaceResolver {
    pub fn build(nodes: Vec<NamespaceNode>) -> Result<Self, NamespaceTreeError> {
        let raw_by_id = index_nodes_by_id(nodes)?;
        validate_parent_links(&raw_by_id)?;
        let total_nodes = raw_by_id.len();
        let mut nodes_by_parent = group_nodes_by_parent(raw_by_id)?;

        let mut resolved_nodes = Vec::with_capacity(total_nodes);
        let mut parent_name_entries = Vec::new();
        let mut queue = VecDeque::new();
        let mut roots = Vec::new();

        if let Some(root_map) = nodes_by_parent.remove(&None) {
            roots.reserve(root_map.len());
            let mut root_names = Vec::with_capacity(root_map.len());
            for (name, node) in root_map {
                let id = node.id;
                let canonical_path = node.name.as_str().to_owned();
                roots.push(id);
                root_names.push((name, id));
                queue.push_back(PendingNode {
                    node,
                    canonical_path,
                    ancestors: Vec::new(),
                });
            }
            parent_name_entries.push((None, root_names.into_iter().collect()));
        }

        while let Some(PendingNode {
            node,
            canonical_path,
            ancestors,
        }) = queue.pop_front()
        {
            let id = node.id;
            let mut children = Vec::new();
            if let Some(child_map) = nodes_by_parent.remove(&Some(id)) {
                children.reserve(child_map.len());
                let mut child_names = Vec::with_capacity(child_map.len());
                for (child_name, child_node) in child_map {
                    let child_id = child_node.id;
                    children.push(child_id);
                    child_names.push((child_name, child_id));

                    let mut child_path = String::with_capacity(
                        canonical_path.len() + 1 + child_node.name.as_str().len(),
                    );
                    child_path.push_str(&canonical_path);
                    child_path.push('.');
                    child_path.push_str(child_node.name.as_str());

                    let mut child_ancestors = Vec::with_capacity(ancestors.len() + 1);
                    child_ancestors.extend_from_slice(&ancestors);
                    child_ancestors.push(id);

                    queue.push_back(PendingNode {
                        node: child_node,
                        canonical_path: child_path,
                        ancestors: child_ancestors,
                    });
                }
                parent_name_entries.push((Some(id), child_names.into_iter().collect()));
            }

            resolved_nodes.push(ResolvedNamespace {
                node,
                canonical_path,
                ancestors,
                children,
            });
        }

        if !nodes_by_parent.is_empty() {
            let remaining: BTreeMap<NamespaceId, NamespaceId> = nodes_by_parent
                .into_values()
                .flat_map(BTreeMap::into_values)
                .filter_map(|node| node.parent_id.map(|parent_id| (node.id, parent_id)))
                .collect();
            if let Some((&start_id, _)) = remaining.iter().next() {
                return Err(NamespaceTreeError::CycleDetected {
                    id: find_cycle_member(&remaining, start_id),
                });
            }
        }

        let by_id = resolved_nodes
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.node.id, index))
            .collect();
        let by_path = resolved_nodes
            .iter()
            .map(|entry| (entry.canonical_path.clone(), entry.node.id))
            .collect();
        let by_parent_name: ParentNameIndex = parent_name_entries.into_iter().collect();

        Ok(Self {
            nodes: resolved_nodes,
            by_id,
            roots,
            by_path,
            by_parent_name,
        })
    }

    pub fn from_decls(decls: &[NamespaceDecl]) -> Result<Self, NamespaceTreeError> {
        let nodes = decls.iter().copied().map(NamespaceDecl::to_node).collect();
        Self::build(nodes)
    }

    fn entry(&self, id: NamespaceId) -> Option<&ResolvedNamespace> {
        let &index = self.by_id.get(&id)?;
        self.nodes.get(index)
    }

    #[must_use]
    pub fn get(&self, id: NamespaceId) -> Option<&NamespaceNode> {
        self.entry(id).map(|entry| &entry.node)
    }

    #[must_use]
    pub fn canonical_path(&self, id: NamespaceId) -> Option<&str> {
        self.entry(id).map(|entry| entry.canonical_path.as_str())
    }

    #[must_use]
    pub fn segments(&self, id: NamespaceId) -> Option<impl Iterator<Item = &str>> {
        self.canonical_path(id).map(|path| path.split('.'))
    }

    #[must_use]
    pub fn resolve_path(&self, path: &str) -> Option<NamespaceId> {
        self.by_path.get(path).copied()
    }

    #[must_use]
    pub fn resolve_segments(&self, segments: &[&str]) -> Option<NamespaceId> {
        if segments.is_empty() {
            return None;
        }
        let mut current: Option<NamespaceId> = None;
        for &segment in segments {
            current = Some(self.resolve_child(current, segment)?);
        }
        current
    }

    #[must_use]
    pub fn resolve_child(&self, parent_id: Option<NamespaceId>, name: &str) -> Option<NamespaceId> {
        self.by_parent_name.get(&parent_id)?.get(name).copied()
    }

    #[must_use]
    pub fn root_children(&self) -> &[NamespaceId] {
        &self.roots
    }

    #[must_use]
    pub fn children(&self, parent_id: NamespaceId) -> Option<&[NamespaceId]> {
        self.entry(parent_id).map(|entry| entry.children.as_slice())
    }

    #[must_use]
    pub fn ancestors(&self, id: NamespaceId) -> Option<&[NamespaceId]> {
        self.entry(id).map(|entry| entry.ancestors.as_slice())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &NamespaceNode> {
        self.nodes.iter().map(|entry| &entry.node)
    }
}

fn index_nodes_by_id(
    nodes: Vec<NamespaceNode>,
) -> Result<BTreeMap<NamespaceId, NamespaceNode>, NamespaceTreeError> {
    let mut raw_by_id = BTreeMap::new();
    for node in nodes {
        let id = node.id;
        if raw_by_id.insert(id, node).is_some() {
            return Err(NamespaceTreeError::DuplicateId { id });
        }
    }
    Ok(raw_by_id)
}

fn validate_parent_links(
    raw_by_id: &BTreeMap<NamespaceId, NamespaceNode>,
) -> Result<(), NamespaceTreeError> {
    for (&id, node) in raw_by_id {
        if let Some(parent_id) = node.parent_id {
            if parent_id == id {
                return Err(NamespaceTreeError::CycleDetected { id });
            }
            if !raw_by_id.contains_key(&parent_id) {
                return Err(NamespaceTreeError::MissingParent { id, parent_id });
            }
        }
    }
    Ok(())
}

fn group_nodes_by_parent(
    raw_by_id: BTreeMap<NamespaceId, NamespaceNode>,
) -> Result<NodesByParent, NamespaceTreeError> {
    let mut nodes_by_parent: NodesByParent = HashMap::new();
    for node in raw_by_id.into_values() {
        let parent_id = node.parent_id;
        let name = node.name.clone();
        if nodes_by_parent
            .entry(parent_id)
            .or_default()
            .insert(name.clone(), node)
            .is_some()
        {
            return Err(NamespaceTreeError::DuplicateName { parent_id, name });
        }
    }
    Ok(nodes_by_parent)
}

fn find_cycle_member(
    remaining: &BTreeMap<NamespaceId, NamespaceId>,
    start_id: NamespaceId,
) -> NamespaceId {
    let mut visited = HashSet::new();
    let mut current = start_id;
    while visited.insert(current) {
        let Some(&parent_id) = remaining.get(&current) else {
            return current;
        };
        current = parent_id;
    }
    current
}

pub trait NamespaceStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_namespaces(&self) -> Result<Vec<NamespaceNode>, Self::Error>;

    fn get_namespace(&self, id: NamespaceId) -> Result<Option<NamespaceNode>, Self::Error>;

    fn upsert_namespace(&self, node: &NamespaceNode) -> Result<(), Self::Error>;

    fn sync_namespace_tree(
        &self,
        decls: &[NamespaceDecl],
    ) -> Result<NamespaceResolver, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::{
        NamespaceDecl, NamespaceId, NamespaceNode, NamespaceParseError, NamespaceResolver,
        NamespaceSegment, NamespaceTreeError,
    };

    const PROJECT: NamespaceId = NamespaceId::constant::<1>();
    const BOARD: NamespaceId = NamespaceId::constant::<2>();
    const TASKS: NamespaceId = NamespaceId::constant::<3>();
    const HOST: NamespaceId = NamespaceId::constant::<10>();
    const COMMANDS: NamespaceId = NamespaceId::constant::<11>();
    const FILES: NamespaceId = NamespaceId::constant::<12>();

    const STATIC_DECLS: &[NamespaceDecl] = &[
        NamespaceDecl::child(TASKS, BOARD, "tasks"),
        NamespaceDecl::root(HOST, "host"),
        NamespaceDecl::child(FILES, HOST, "files"),
        NamespaceDecl::child(BOARD, PROJECT, "board"),
        NamespaceDecl::root(PROJECT, "project"),
        NamespaceDecl::child(COMMANDS, HOST, "commands"),
    ];

    fn node(
        id: i64,
        parent_id: Option<i64>,
        name: &str,
    ) -> Result<NamespaceNode, NamespaceParseError> {
        Ok(NamespaceNode {
            id: NamespaceId::new(id)?,
            parent_id: parent_id.map(NamespaceId::new).transpose()?,
            name: NamespaceSegment::parse(name)?,
        })
    }

    #[test]
    fn builds_multi_level_resolver_and_resolves_paths_and_relations()
    -> Result<(), Box<dyn std::error::Error>> {
        let resolver = NamespaceResolver::from_decls(STATIC_DECLS)?;
        assert_eq!(resolver.len(), 6);
        assert!(!resolver.is_empty());

        assert_eq!(resolver.canonical_path(PROJECT), Some("project"));
        assert_eq!(resolver.canonical_path(BOARD), Some("project.board"));
        assert_eq!(resolver.canonical_path(TASKS), Some("project.board.tasks"));
        assert_eq!(resolver.canonical_path(HOST), Some("host"));
        assert_eq!(resolver.canonical_path(COMMANDS), Some("host.commands"));
        assert_eq!(resolver.canonical_path(FILES), Some("host.files"));
        assert_eq!(resolver.canonical_path(NamespaceId::new(999)?), None);

        assert_eq!(resolver.resolve_path("project"), Some(PROJECT));
        assert_eq!(resolver.resolve_path("project.board"), Some(BOARD));
        assert_eq!(resolver.resolve_path("project.board.tasks"), Some(TASKS));
        assert_eq!(resolver.resolve_path("host.commands"), Some(COMMANDS));
        assert_eq!(resolver.resolve_path(""), None);
        assert_eq!(resolver.resolve_path("project."), None);
        assert_eq!(resolver.resolve_path(".project"), None);
        assert_eq!(resolver.resolve_path("project..board"), None);
        assert_eq!(resolver.resolve_path("unknown"), None);

        assert_eq!(resolver.resolve_segments(&[]), None);
        assert_eq!(resolver.resolve_segments(&["project"]), Some(PROJECT));
        assert_eq!(
            resolver.resolve_segments(&["project", "board", "tasks"]),
            Some(TASKS)
        );
        assert_eq!(resolver.resolve_segments(&["host", "files"]), Some(FILES));
        assert_eq!(resolver.resolve_segments(&["host", "missing"]), None);

        assert_eq!(resolver.resolve_child(None, "project"), Some(PROJECT));
        assert_eq!(resolver.resolve_child(Some(PROJECT), "board"), Some(BOARD));
        assert_eq!(resolver.resolve_child(Some(HOST), "board"), None);

        let task_segments: Vec<&str> = resolver
            .segments(TASKS)
            .ok_or("expected segments for tasks namespace")?
            .collect();
        assert_eq!(task_segments, vec!["project", "board", "tasks"]);
        assert!(resolver.segments(NamespaceId::new(999)?).is_none());

        assert_eq!(resolver.ancestors(PROJECT), Some(&[][..]));
        assert_eq!(resolver.ancestors(BOARD), Some(&[PROJECT][..]));
        assert_eq!(resolver.ancestors(TASKS), Some(&[PROJECT, BOARD][..]));
        assert_eq!(resolver.ancestors(NamespaceId::new(999)?), None);

        assert_eq!(resolver.root_children(), &[HOST, PROJECT]);
        assert_eq!(resolver.children(HOST), Some(&[COMMANDS, FILES][..]));
        assert_eq!(resolver.children(PROJECT), Some(&[BOARD][..]));
        assert_eq!(resolver.children(TASKS), Some(&[][..]));
        assert_eq!(resolver.children(NamespaceId::new(999)?), None);

        let expected_board = NamespaceNode {
            id: BOARD,
            parent_id: Some(PROJECT),
            name: NamespaceSegment::parse("board")?,
        };
        assert_eq!(resolver.get(BOARD), Some(&expected_board));
        assert_eq!(resolver.get(NamespaceId::new(999)?), None);

        let iterated_ids: Vec<NamespaceId> = resolver.iter().map(|item| item.id).collect();
        assert_eq!(
            iterated_ids,
            vec![HOST, PROJECT, COMMANDS, FILES, BOARD, TASKS]
        );

        let empty = NamespaceResolver::build(Vec::new())?;
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.root_children(), &[]);
        assert_eq!(empty.children(PROJECT), None);
        Ok(())
    }

    #[test]
    fn orders_children_by_name_even_when_ids_are_reversed() -> Result<(), Box<dyn std::error::Error>>
    {
        let root_zeta = NamespaceId::new(1)?;
        let root_alpha = NamespaceId::new(50)?;
        let child_z = NamespaceId::new(2)?;
        let child_m = NamespaceId::new(30)?;
        let child_a = NamespaceId::new(99)?;

        let resolver = NamespaceResolver::build(vec![
            node(1, None, "zeta")?,
            node(50, None, "alpha")?,
            node(2, Some(50), "zulu")?,
            node(30, Some(50), "mike")?,
            node(99, Some(50), "able")?,
        ])?;

        assert_eq!(resolver.root_children(), &[root_alpha, root_zeta]);
        assert_eq!(
            resolver.children(root_alpha),
            Some(&[child_a, child_m, child_z][..])
        );
        assert_eq!(resolver.children(root_zeta), Some(&[][..]));
        Ok(())
    }

    #[test]
    fn rejects_invalid_ids_and_segments() -> Result<(), NamespaceParseError> {
        assert_eq!(
            NamespaceId::new(0),
            Err(NamespaceParseError::InvalidId { raw: 0 })
        );
        assert_eq!(
            NamespaceId::new(-7),
            Err(NamespaceParseError::InvalidId { raw: -7 })
        );
        assert_eq!(NamespaceId::new(42)?.as_i64(), 42);
        assert_eq!(NamespaceId::new(42)?.to_string(), "42");

        let valid = NamespaceSegment::parse("rpc_v2-alpha")?;
        assert_eq!(valid.as_str(), "rpc_v2-alpha");
        assert_eq!(valid.to_string(), "rpc_v2-alpha");

        assert_eq!(
            NamespaceSegment::parse(""),
            Err(NamespaceParseError::EmptySegment)
        );
        assert_eq!(
            NamespaceSegment::parse("has space"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: b' ' })
        );
        assert_eq!(
            NamespaceSegment::parse("a.b"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: b'.' })
        );
        assert_eq!(
            NamespaceSegment::parse("Upper"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: b'U' })
        );
        assert_eq!(
            NamespaceSegment::parse("ctrl\nchar"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: b'\n' })
        );
        assert_eq!(
            NamespaceSegment::parse("tab\tseg"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: b'\t' })
        );
        assert_eq!(
            NamespaceSegment::parse("ü"),
            Err(NamespaceParseError::InvalidSegmentChar { byte: 0xc3 })
        );
        assert_eq!(
            NamespaceParseError::InvalidSegmentChar { byte: 0xc3 }.to_string(),
            "namespace segment contains invalid byte 0xc3"
        );
        assert_eq!(
            NamespaceParseError::InvalidSegmentChar { byte: b'.' }.to_string(),
            "namespace segment contains invalid character '.'"
        );
        Ok(())
    }

    #[test]
    #[should_panic(expected = "namespace segment cannot be empty")]
    fn decl_rejects_empty_segment() {
        let decl = NamespaceDecl::root(PROJECT, "");
        assert_eq!(decl.id(), PROJECT);
    }

    #[test]
    #[should_panic(expected = "namespace segment must contain only ASCII lowercase letters")]
    fn decl_rejects_invalid_segment_char() {
        let decl = NamespaceDecl::child(BOARD, PROJECT, "bad.segment");
        assert_eq!(decl.id(), BOARD);
    }

    #[test]
    fn rejects_cycles_missing_parents_and_duplicates() -> Result<(), Box<dyn std::error::Error>> {
        let self_cycle = vec![node(1, Some(1), "self")?];
        assert_eq!(
            NamespaceResolver::build(self_cycle),
            Err(NamespaceTreeError::CycleDetected {
                id: NamespaceId::new(1)?,
            })
        );

        let two_hop_cycle = vec![node(1, Some(2), "a")?, node(2, Some(1), "b")?];
        assert_eq!(
            NamespaceResolver::build(two_hop_cycle),
            Err(NamespaceTreeError::CycleDetected {
                id: NamespaceId::new(1)?,
            })
        );

        let three_hop_cycle = vec![
            node(1, Some(3), "a")?,
            node(2, Some(1), "b")?,
            node(3, Some(2), "c")?,
        ];
        assert_eq!(
            NamespaceResolver::build(three_hop_cycle),
            Err(NamespaceTreeError::CycleDetected {
                id: NamespaceId::new(1)?,
            })
        );

        let descending_from_cycle = vec![
            node(1, Some(2), "tail")?,
            node(2, Some(3), "loop_a")?,
            node(3, Some(2), "loop_b")?,
        ];
        assert_eq!(
            NamespaceResolver::build(descending_from_cycle),
            Err(NamespaceTreeError::CycleDetected {
                id: NamespaceId::new(2)?,
            })
        );

        let cycle_with_valid_root = vec![
            node(10, None, "valid")?,
            node(20, Some(30), "x")?,
            node(30, Some(20), "y")?,
        ];
        assert_eq!(
            NamespaceResolver::build(cycle_with_valid_root),
            Err(NamespaceTreeError::CycleDetected {
                id: NamespaceId::new(20)?,
            })
        );

        let missing_parent = vec![node(2, Some(99), "orphan")?];
        assert_eq!(
            NamespaceResolver::build(missing_parent),
            Err(NamespaceTreeError::MissingParent {
                id: NamespaceId::new(2)?,
                parent_id: NamespaceId::new(99)?,
            })
        );

        let dup_root = vec![node(1, None, "project")?, node(2, None, "project")?];
        assert_eq!(
            NamespaceResolver::build(dup_root),
            Err(NamespaceTreeError::DuplicateName {
                parent_id: None,
                name: NamespaceSegment::parse("project")?,
            })
        );

        let dup_sibling = vec![
            node(1, None, "project")?,
            node(2, Some(1), "board")?,
            node(3, Some(1), "board")?,
        ];
        assert_eq!(
            NamespaceResolver::build(dup_sibling),
            Err(NamespaceTreeError::DuplicateName {
                parent_id: Some(NamespaceId::new(1)?),
                name: NamespaceSegment::parse("board")?,
            })
        );

        let dup_id = vec![node(1, None, "first")?, node(1, None, "second")?];
        assert_eq!(
            NamespaceResolver::build(dup_id),
            Err(NamespaceTreeError::DuplicateId {
                id: NamespaceId::new(1)?,
            })
        );

        let same_name_different_parents = vec![
            node(1, None, "alpha")?,
            node(2, None, "beta")?,
            node(3, Some(1), "items")?,
            node(4, Some(2), "items")?,
        ];
        let resolver = NamespaceResolver::build(same_name_different_parents)?;
        assert_eq!(
            resolver.resolve_path("alpha.items"),
            Some(NamespaceId::new(3)?)
        );
        assert_eq!(
            resolver.resolve_path("beta.items"),
            Some(NamespaceId::new(4)?)
        );
        Ok(())
    }
}
