// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use crate::namespace::{
    NamespaceDecl, NamespaceId, NamespaceParseError, NamespaceResolver, NamespaceSegment,
    NamespaceTreeError,
};

pub const NS_PROJECTS: NamespaceId = NamespaceId::constant::<1>();
pub const NS_PROJECT: NamespaceId = NamespaceId::constant::<2>();
pub const NS_PROJECT_BOARD: NamespaceId = NamespaceId::constant::<3>();
pub const NS_PROJECT_FILES: NamespaceId = NamespaceId::constant::<4>();
pub const NS_PROJECT_VM: NamespaceId = NamespaceId::constant::<5>();
pub const NS_PROJECT_SHELL: NamespaceId = NamespaceId::constant::<6>();
pub const NS_PROJECT_MANAGER: NamespaceId = NamespaceId::constant::<7>();
pub const NS_PROJECT_WORKTREES: NamespaceId = NamespaceId::constant::<8>();
pub const NS_HOST: NamespaceId = NamespaceId::constant::<9>();
pub const NS_HOST_COMMANDS: NamespaceId = NamespaceId::constant::<10>();
pub const NS_HOST_FS: NamespaceId = NamespaceId::constant::<11>();
pub const NS_HOST_DASHBOARD: NamespaceId = NamespaceId::constant::<12>();
pub const NS_HOST_SCRATCH: NamespaceId = NamespaceId::constant::<13>();
pub const NS_HOST_HARNESSES: NamespaceId = NamespaceId::constant::<14>();
pub const NS_ACCESS: NamespaceId = NamespaceId::constant::<15>();
pub const NS_ACCESS_ROLES: NamespaceId = NamespaceId::constant::<16>();
pub const NS_ACCESS_LINKS: NamespaceId = NamespaceId::constant::<17>();
pub const NS_HOST_NETWORK: NamespaceId = NamespaceId::constant::<18>();
pub const NS_HOST_VMS: NamespaceId = NamespaceId::constant::<19>();
pub const NS_HOST_SHELL: NamespaceId = NamespaceId::constant::<20>();

pub const PERMISSION_NAMESPACE_DECLS: &[NamespaceDecl] = &[
    NamespaceDecl::root(NS_PROJECTS, "projects"),
    NamespaceDecl::root(NS_PROJECT, "project"),
    NamespaceDecl::child(NS_PROJECT_BOARD, NS_PROJECT, "board"),
    NamespaceDecl::child(NS_PROJECT_FILES, NS_PROJECT, "files"),
    NamespaceDecl::child(NS_PROJECT_VM, NS_PROJECT, "vm"),
    NamespaceDecl::child(NS_PROJECT_SHELL, NS_PROJECT, "shell"),
    NamespaceDecl::child(NS_PROJECT_MANAGER, NS_PROJECT, "manager"),
    NamespaceDecl::child(NS_PROJECT_WORKTREES, NS_PROJECT, "worktrees"),
    NamespaceDecl::root(NS_HOST, "host"),
    NamespaceDecl::child(NS_HOST_COMMANDS, NS_HOST, "commands"),
    NamespaceDecl::child(NS_HOST_FS, NS_HOST, "fs"),
    NamespaceDecl::child(NS_HOST_DASHBOARD, NS_HOST, "dashboard"),
    NamespaceDecl::child(NS_HOST_SCRATCH, NS_HOST, "scratch"),
    NamespaceDecl::child(NS_HOST_HARNESSES, NS_HOST, "harnesses"),
    NamespaceDecl::child(NS_HOST_NETWORK, NS_HOST, "network"),
    NamespaceDecl::child(NS_HOST_VMS, NS_HOST, "vms"),
    NamespaceDecl::child(NS_HOST_SHELL, NS_HOST, "shell"),
    NamespaceDecl::root(NS_ACCESS, "access"),
    NamespaceDecl::child(NS_ACCESS_ROLES, NS_ACCESS, "roles"),
    NamespaceDecl::child(NS_ACCESS_LINKS, NS_ACCESS, "links"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessParseError {
    InvalidId { entity: &'static str, raw: i64 },
    UnknownTargetKind { raw: String },
    UnknownLedgerEventType { raw: String },
}

impl fmt::Display for AccessParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { entity, raw } => {
                write!(formatter, "{entity} id must be positive, got {raw}")
            }
            Self::UnknownTargetKind { raw } => {
                write!(formatter, "unknown permission target kind: {raw}")
            }
            Self::UnknownLedgerEventType { raw } => {
                write!(formatter, "unknown ledger event type: {raw}")
            }
        }
    }
}

impl Error for AccessParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PermissionId(i64);

impl PermissionId {
    pub const fn new(value: i64) -> Result<Self, AccessParseError> {
        if value <= 0 {
            return Err(AccessParseError::InvalidId {
                entity: "permission",
                raw: value,
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn constant<const ID: i64>() -> Self {
        const {
            assert!(ID > 0, "permission id must be greater than zero");
        }
        Self(ID)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for PermissionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl TryFrom<i64> for PermissionId {
    type Error = AccessParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PermissionTargetKind {
    Project,
}

impl PermissionTargetKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
        }
    }
}

impl fmt::Display for PermissionTargetKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PermissionTargetKind {
    type Err = AccessParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "project" => Ok(Self::Project),
            other => Err(AccessParseError::UnknownTargetKind {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PermissionSpec {
    pub permission: Permission,
    pub id: PermissionId,
    pub namespace_id: NamespaceId,
    pub name: &'static str,
    pub target_kind: Option<PermissionTargetKind>,
}

macro_rules! define_permissions {
    (
        $(
            $variant:ident => {
                id: $id:literal,
                namespace: $namespace:ident,
                name: $name:literal,
                target_kind: $target_kind:expr,
            }
        ),* $(,)?
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Permission {
            $($variant,)*
        }

        impl Permission {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            #[must_use]
            pub const fn id(self) -> PermissionId {
                match self {
                    $(Self::$variant => PermissionId::constant::<$id>(),)*
                }
            }

            #[must_use]
            pub const fn from_id(id: PermissionId) -> Option<Self> {
                match id.as_i64() {
                    $($id => Some(Self::$variant),)*
                    _ => None,
                }
            }

            #[must_use]
            pub const fn namespace_id(self) -> NamespaceId {
                match self {
                    $(Self::$variant => $namespace,)*
                }
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            #[must_use]
            pub const fn target_kind(self) -> Option<PermissionTargetKind> {
                match self {
                    $(Self::$variant => $target_kind,)*
                }
            }

            #[must_use]
            pub const fn spec(self) -> PermissionSpec {
                PermissionSpec {
                    permission: self,
                    id: self.id(),
                    namespace_id: self.namespace_id(),
                    name: self.name(),
                    target_kind: self.target_kind(),
                }
            }
        }
    };
}

define_permissions! {
    ProjectsRead => {
        id: 1,
        namespace: NS_PROJECTS,
        name: "read",
        target_kind: None,
    },
    ProjectsCreate => {
        id: 2,
        namespace: NS_PROJECTS,
        name: "create",
        target_kind: None,
    },
    ProjectRead => {
        id: 3,
        namespace: NS_PROJECT,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectUpdate => {
        id: 4,
        namespace: NS_PROJECT,
        name: "update",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectDelete => {
        id: 5,
        namespace: NS_PROJECT,
        name: "delete",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectBoardRead => {
        id: 6,
        namespace: NS_PROJECT_BOARD,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectBoardWrite => {
        id: 7,
        namespace: NS_PROJECT_BOARD,
        name: "write",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectBoardDecide => {
        id: 8,
        namespace: NS_PROJECT_BOARD,
        name: "decide",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectFilesRead => {
        id: 9,
        namespace: NS_PROJECT_FILES,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectFilesShare => {
        id: 10,
        namespace: NS_PROJECT_FILES,
        name: "share",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectVmRead => {
        id: 11,
        namespace: NS_PROJECT_VM,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectVmUse => {
        id: 12,
        namespace: NS_PROJECT_VM,
        name: "use",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectVmStop => {
        id: 13,
        namespace: NS_PROJECT_VM,
        name: "stop",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectShellLocal => {
        id: 14,
        namespace: NS_PROJECT_SHELL,
        name: "local",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectManagerRead => {
        id: 15,
        namespace: NS_PROJECT_MANAGER,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectManagerWrite => {
        id: 16,
        namespace: NS_PROJECT_MANAGER,
        name: "write",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectWorktreesRead => {
        id: 17,
        namespace: NS_PROJECT_WORKTREES,
        name: "read",
        target_kind: Some(PermissionTargetKind::Project),
    },
    ProjectWorktreesWrite => {
        id: 18,
        namespace: NS_PROJECT_WORKTREES,
        name: "write",
        target_kind: Some(PermissionTargetKind::Project),
    },
    HostCommandsRead => {
        id: 19,
        namespace: NS_HOST_COMMANDS,
        name: "read",
        target_kind: None,
    },
    HostCommandsDecide => {
        id: 20,
        namespace: NS_HOST_COMMANDS,
        name: "decide",
        target_kind: None,
    },
    HostFsBrowse => {
        id: 21,
        namespace: NS_HOST_FS,
        name: "browse",
        target_kind: None,
    },
    HostFsMkdir => {
        id: 22,
        namespace: NS_HOST_FS,
        name: "mkdir",
        target_kind: None,
    },
    HostDashboardRead => {
        id: 23,
        namespace: NS_HOST_DASHBOARD,
        name: "read",
        target_kind: None,
    },
    HostScratchUse => {
        id: 24,
        namespace: NS_HOST_SCRATCH,
        name: "use",
        target_kind: None,
    },
    HostHarnessesManage => {
        id: 25,
        namespace: NS_HOST_HARNESSES,
        name: "manage",
        target_kind: None,
    },
    AccessRolesRead => {
        id: 26,
        namespace: NS_ACCESS_ROLES,
        name: "read",
        target_kind: None,
    },
    AccessRolesWrite => {
        id: 27,
        namespace: NS_ACCESS_ROLES,
        name: "write",
        target_kind: None,
    },
    AccessLinksRead => {
        id: 28,
        namespace: NS_ACCESS_LINKS,
        name: "read",
        target_kind: None,
    },
    AccessLinksWrite => {
        id: 29,
        namespace: NS_ACCESS_LINKS,
        name: "write",
        target_kind: None,
    },
    HostNetworkRead => {
        id: 30,
        namespace: NS_HOST_NETWORK,
        name: "read",
        target_kind: None,
    },
    HostVmsStop => {
        id: 31,
        namespace: NS_HOST_VMS,
        name: "stop",
        target_kind: None,
    },
    HostShellUse => {
        id: 32,
        namespace: NS_HOST_SHELL,
        name: "use",
        target_kind: None,
    },
}

fn builtin_namespace_resolver() -> Option<&'static NamespaceResolver> {
    static RESOLVER: OnceLock<Option<NamespaceResolver>> = OnceLock::new();
    RESOLVER
        .get_or_init(|| NamespaceResolver::from_decls(PERMISSION_NAMESPACE_DECLS).ok())
        .as_ref()
}

impl fmt::Display for Permission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(resolver) = builtin_namespace_resolver()
            && let Some(path) = resolver.canonical_path(self.namespace_id())
        {
            return write!(formatter, "{path}.{}", self.name());
        }
        write!(formatter, "{self:?}")
    }
}

pub const PERMISSION_IMPLICATIONS: &[(Permission, Permission)] = &[
    (Permission::ProjectsRead, Permission::ProjectRead),
    (Permission::ProjectUpdate, Permission::ProjectRead),
    (Permission::ProjectDelete, Permission::ProjectRead),
    (Permission::ProjectBoardWrite, Permission::ProjectBoardRead),
    (
        Permission::ProjectBoardDecide,
        Permission::ProjectBoardWrite,
    ),
    (Permission::ProjectBoardRead, Permission::ProjectRead),
    (Permission::ProjectFilesShare, Permission::ProjectFilesRead),
    (Permission::ProjectFilesRead, Permission::ProjectRead),
    (Permission::ProjectVmUse, Permission::ProjectVmRead),
    (Permission::ProjectVmStop, Permission::ProjectVmRead),
    (Permission::ProjectVmRead, Permission::ProjectRead),
    (Permission::ProjectShellLocal, Permission::ProjectRead),
    (
        Permission::ProjectManagerWrite,
        Permission::ProjectManagerRead,
    ),
    (Permission::ProjectManagerRead, Permission::ProjectRead),
    (
        Permission::ProjectWorktreesWrite,
        Permission::ProjectWorktreesRead,
    ),
    (Permission::ProjectWorktreesRead, Permission::ProjectRead),
    (Permission::HostCommandsDecide, Permission::HostCommandsRead),
    (Permission::HostFsMkdir, Permission::HostFsBrowse),
    (Permission::AccessRolesWrite, Permission::AccessRolesRead),
    (Permission::AccessLinksWrite, Permission::AccessLinksRead),
    (Permission::AccessLinksWrite, Permission::AccessRolesRead),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionRegistryError {
    NamespaceTree(NamespaceTreeError),
    InvalidPermissionName {
        permission: Permission,
        source: NamespaceParseError,
    },
    DuplicatePermission {
        permission: Permission,
    },
    DuplicatePermissionId {
        id: PermissionId,
    },
    DuplicatePermissionName {
        namespace_id: NamespaceId,
        name: String,
    },
    MissingNamespace {
        permission: Permission,
        namespace_id: NamespaceId,
    },
    UnknownImplicationPermission {
        permission: Permission,
    },
    SelfImplication {
        permission: Permission,
    },
    DuplicateImplication {
        from: Permission,
        implies: Permission,
    },
    TargetWidening {
        from: Permission,
        implies: Permission,
    },
    IncompatibleTargetKind {
        from: Permission,
        from_kind: PermissionTargetKind,
        implies: Permission,
        implies_kind: PermissionTargetKind,
    },
    CycleDetected {
        permission: Permission,
    },
}

impl fmt::Display for PermissionRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NamespaceTree(err) => err.fmt(formatter),
            Self::InvalidPermissionName { permission, source } => {
                write!(
                    formatter,
                    "invalid name for permission {permission}: {source}"
                )
            }
            Self::DuplicatePermission { permission } => {
                write!(
                    formatter,
                    "duplicate permission declaration for {permission}"
                )
            }
            Self::DuplicatePermissionId { id } => {
                write!(formatter, "duplicate permission id {id}")
            }
            Self::DuplicatePermissionName { namespace_id, name } => write!(
                formatter,
                "duplicate permission name '{name}' in namespace {namespace_id}"
            ),
            Self::MissingNamespace {
                permission,
                namespace_id,
            } => write!(
                formatter,
                "permission {permission} references missing namespace {namespace_id}"
            ),
            Self::UnknownImplicationPermission { permission } => write!(
                formatter,
                "implication edge references undeclared permission {permission}"
            ),
            Self::SelfImplication { permission } => {
                write!(formatter, "permission {permission} cannot imply itself")
            }
            Self::DuplicateImplication { from, implies } => {
                write!(formatter, "duplicate implication edge {from} -> {implies}")
            }
            Self::TargetWidening { from, implies } => write!(
                formatter,
                "targeted permission {from} cannot imply untargeted permission {implies}"
            ),
            Self::IncompatibleTargetKind {
                from,
                from_kind,
                implies,
                implies_kind,
            } => write!(
                formatter,
                "permission {from} ({from_kind}) cannot imply {implies} ({implies_kind})"
            ),
            Self::CycleDetected { permission } => write!(
                formatter,
                "permission implication graph contains a cycle involving {permission}"
            ),
        }
    }
}

impl Error for PermissionRegistryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NamespaceTree(source) => Some(source),
            Self::InvalidPermissionName { source, .. } => Some(source),
            Self::DuplicatePermission { .. }
            | Self::DuplicatePermissionId { .. }
            | Self::DuplicatePermissionName { .. }
            | Self::MissingNamespace { .. }
            | Self::UnknownImplicationPermission { .. }
            | Self::SelfImplication { .. }
            | Self::DuplicateImplication { .. }
            | Self::TargetWidening { .. }
            | Self::IncompatibleTargetKind { .. }
            | Self::CycleDetected { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRegistry {
    namespaces: NamespaceResolver,
    specs: Vec<PermissionSpec>,
    by_permission: HashMap<Permission, PermissionSpec>,
    canonical_by_permission: HashMap<Permission, String>,
    by_canonical: HashMap<String, Permission>,
    implications: Vec<(Permission, Permission)>,
    root_permissions: Vec<Permission>,
    direct: HashMap<Permission, Vec<Permission>>,
    transitive: HashMap<Permission, Vec<Permission>>,
}

impl PermissionRegistry {
    pub fn build_builtin() -> Result<Self, PermissionRegistryError> {
        let specs: Vec<PermissionSpec> = Permission::ALL
            .iter()
            .copied()
            .map(Permission::spec)
            .collect();
        Self::build(PERMISSION_NAMESPACE_DECLS, &specs, PERMISSION_IMPLICATIONS)
    }

    pub fn build(
        namespace_decls: &[NamespaceDecl],
        specs: &[PermissionSpec],
        implications: &[(Permission, Permission)],
    ) -> Result<Self, PermissionRegistryError> {
        let namespaces = NamespaceResolver::from_decls(namespace_decls)
            .map_err(PermissionRegistryError::NamespaceTree)?;

        let mut by_permission = HashMap::with_capacity(specs.len());
        let mut seen_ids = HashSet::with_capacity(specs.len());
        let mut seen_names = HashSet::with_capacity(specs.len());
        let mut canonical_entries = Vec::with_capacity(specs.len());

        for &spec in specs {
            let segment = NamespaceSegment::parse(spec.name).map_err(|source| {
                PermissionRegistryError::InvalidPermissionName {
                    permission: spec.permission,
                    source,
                }
            })?;
            if by_permission.insert(spec.permission, spec).is_some() {
                return Err(PermissionRegistryError::DuplicatePermission {
                    permission: spec.permission,
                });
            }
            if !seen_ids.insert(spec.id) {
                return Err(PermissionRegistryError::DuplicatePermissionId { id: spec.id });
            }
            if !seen_names.insert((spec.namespace_id, spec.name)) {
                return Err(PermissionRegistryError::DuplicatePermissionName {
                    namespace_id: spec.namespace_id,
                    name: segment.into_string(),
                });
            }
            let Some(namespace_path) = namespaces.canonical_path(spec.namespace_id) else {
                return Err(PermissionRegistryError::MissingNamespace {
                    permission: spec.permission,
                    namespace_id: spec.namespace_id,
                });
            };
            let resolved = format!("{namespace_path}.{segment}");
            canonical_entries.push((spec.permission, resolved));
        }

        let canonical_by_permission: HashMap<Permission, String> =
            canonical_entries.iter().cloned().collect();
        let by_canonical: HashMap<String, Permission> = canonical_entries
            .into_iter()
            .map(|(permission, canonical)| (canonical, permission))
            .collect();

        let direct = validate_implication_edges(&by_permission, implications)?;
        let (topo_order, root_permissions) = topological_sort(&by_permission, &direct)?;
        let transitive = compute_transitive_closure(&topo_order, &direct);

        Ok(Self {
            namespaces,
            specs: specs.to_vec(),
            by_permission,
            canonical_by_permission,
            by_canonical,
            implications: implications.to_vec(),
            root_permissions,
            direct,
            transitive,
        })
    }

    #[must_use]
    pub fn namespaces(&self) -> &NamespaceResolver {
        &self.namespaces
    }

    #[must_use]
    pub fn specs(&self) -> &[PermissionSpec] {
        &self.specs
    }

    #[must_use]
    pub fn implications(&self) -> &[(Permission, Permission)] {
        &self.implications
    }

    #[must_use]
    pub fn root_permissions(&self) -> &[Permission] {
        &self.root_permissions
    }

    #[must_use]
    pub fn spec(&self, permission: Permission) -> Option<PermissionSpec> {
        self.by_permission.get(&permission).copied()
    }

    #[must_use]
    pub fn canonical_name(&self, permission: Permission) -> Option<&str> {
        self.canonical_by_permission
            .get(&permission)
            .map(String::as_str)
    }

    #[must_use]
    pub fn resolve_canonical_name(&self, canonical: &str) -> Option<Permission> {
        self.by_canonical.get(canonical).copied()
    }

    #[must_use]
    pub fn direct_implications(&self, permission: Permission) -> &[Permission] {
        self.direct.get(&permission).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn transitive_implications(&self, permission: Permission) -> &[Permission] {
        self.transitive.get(&permission).map_or(&[], Vec::as_slice)
    }
}

fn validate_implication_edges(
    by_permission: &HashMap<Permission, PermissionSpec>,
    implications: &[(Permission, Permission)],
) -> Result<HashMap<Permission, Vec<Permission>>, PermissionRegistryError> {
    let mut direct_sets: BTreeMap<Permission, BTreeSet<Permission>> = BTreeMap::new();
    for &(from, implies) in implications {
        let Some(&from_spec) = by_permission.get(&from) else {
            return Err(PermissionRegistryError::UnknownImplicationPermission { permission: from });
        };
        let Some(&implies_spec) = by_permission.get(&implies) else {
            return Err(PermissionRegistryError::UnknownImplicationPermission {
                permission: implies,
            });
        };
        if from == implies {
            return Err(PermissionRegistryError::SelfImplication { permission: from });
        }
        match (from_spec.target_kind, implies_spec.target_kind) {
            (Some(_), None) => {
                return Err(PermissionRegistryError::TargetWidening { from, implies });
            }
            (Some(from_kind), Some(implies_kind)) if from_kind != implies_kind => {
                return Err(PermissionRegistryError::IncompatibleTargetKind {
                    from,
                    from_kind,
                    implies,
                    implies_kind,
                });
            }
            (None, None | Some(_)) | (Some(_), Some(_)) => {}
        }
        if !direct_sets.entry(from).or_default().insert(implies) {
            return Err(PermissionRegistryError::DuplicateImplication { from, implies });
        }
    }

    Ok(direct_sets
        .into_iter()
        .map(|(from, targets)| (from, targets.into_iter().collect()))
        .collect())
}

fn topological_sort(
    by_permission: &HashMap<Permission, PermissionSpec>,
    direct: &HashMap<Permission, Vec<Permission>>,
) -> Result<(Vec<Permission>, Vec<Permission>), PermissionRegistryError> {
    let mut in_degree: BTreeMap<Permission, usize> = by_permission
        .keys()
        .copied()
        .map(|perm| (perm, 0))
        .collect();
    for targets in direct.values() {
        for &target in targets {
            if let Some(count) = in_degree.get_mut(&target) {
                *count += 1;
            }
        }
    }

    let root_permissions: Vec<Permission> = in_degree
        .iter()
        .filter_map(|(&perm, &degree)| (degree == 0).then_some(perm))
        .collect();
    let mut queue: VecDeque<Permission> = root_permissions.iter().copied().collect();
    let mut ordered = Vec::with_capacity(by_permission.len());

    while let Some(node) = queue.pop_front() {
        ordered.push(node);
        if let Some(targets) = direct.get(&node) {
            for &target in targets {
                if let Some(degree) = in_degree.get_mut(&target) {
                    *degree -= 1;
                    if *degree == 0 {
                        queue.push_back(target);
                    }
                }
            }
        }
    }

    if let Some(cycle_member) = in_degree
        .into_iter()
        .find_map(|(perm, degree)| (degree > 0).then_some(perm))
    {
        return Err(PermissionRegistryError::CycleDetected {
            permission: cycle_member,
        });
    }

    Ok((ordered, root_permissions))
}

fn compute_transitive_closure(
    topo_order: &[Permission],
    direct: &HashMap<Permission, Vec<Permission>>,
) -> HashMap<Permission, Vec<Permission>> {
    let mut closure_sets: HashMap<Permission, BTreeSet<Permission>> =
        HashMap::with_capacity(topo_order.len());

    for &node in topo_order.iter().rev() {
        let mut implied = BTreeSet::new();
        if let Some(targets) = direct.get(&node) {
            implied.extend(targets.iter().copied());
            for &target in targets {
                if let Some(child_closure) = closure_sets.get(&target) {
                    implied.extend(child_closure.iter().copied());
                }
            }
        }
        closure_sets.entry(node).or_default().extend(implied);
    }

    closure_sets
        .into_iter()
        .map(|(perm, implied)| (perm, implied.into_iter().collect()))
        .collect()
}
