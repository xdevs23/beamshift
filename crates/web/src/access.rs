// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use beamshift_contracts::{
    AccessNamespaceDto, AccessPermissionDto, AccessSchemaDto, EffectivePermissionsDto,
    ExplicitGrantsDto, MeResponse, PermissionTargetKindWire, ProjectRecord,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::server_identity::{HTTP_FORBIDDEN, HTTP_UNAUTHORIZED, reload_for_revoked_session};
use crate::settings::SettingsSection;
use crate::supervision::SupervisionFilter;
use crate::url_state::{SheetView, Stage, UrlState, WorkspaceTarget};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceTreeNode {
    pub id: i64,
    pub name: String,
    pub path: Vec<String>,
    pub permissions: Vec<AccessPermissionDto>,
    pub children: Vec<Self>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPermissionScopes {
    pub direct_global: bool,
    pub direct_projects: BTreeSet<String>,
    pub implied_global_by: BTreeSet<i64>,
    pub implied_projects_by: BTreeMap<String, BTreeSet<i64>>,
}

impl ResolvedPermissionScopes {
    #[must_use]
    pub fn any_direct(&self) -> bool {
        self.direct_global || !self.direct_projects.is_empty()
    }

    #[must_use]
    pub fn any_implied(&self) -> bool {
        !self.implied_global_by.is_empty() || !self.implied_projects_by.is_empty()
    }

    #[must_use]
    pub fn any_effective(&self) -> bool {
        self.any_direct() || self.any_implied()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaIndex {
    ns_by_id: HashMap<i64, AccessNamespaceDto>,
    ns_children_by_name: HashMap<(Option<i64>, String), i64>,
    perm_by_ns_name: HashMap<(i64, String), i64>,
    perm_by_id: HashMap<i64, AccessPermissionDto>,
    direct_implications: HashMap<i64, Vec<i64>>,
    transitive_implications: HashMap<i64, Vec<i64>>,
    tree: Vec<NamespaceTreeNode>,
}

impl SchemaIndex {
    #[must_use]
    pub fn from_dto(schema: &AccessSchemaDto) -> Self {
        let ns_by_id: HashMap<i64, AccessNamespaceDto> = schema
            .namespaces
            .iter()
            .map(|ns| (ns.id, ns.clone()))
            .collect();
        let ns_children_by_name: HashMap<(Option<i64>, String), i64> = schema
            .namespaces
            .iter()
            .map(|ns| ((ns.parent_id, ns.name.clone()), ns.id))
            .collect();
        let mut children_by_parent: HashMap<Option<i64>, Vec<AccessNamespaceDto>> = HashMap::new();
        for ns in &schema.namespaces {
            children_by_parent
                .entry(ns.parent_id)
                .or_default()
                .push(ns.clone());
        }

        let perm_by_ns_name: HashMap<(i64, String), i64> = schema
            .permissions
            .iter()
            .map(|perm| ((perm.namespace_id, perm.name.clone()), perm.id))
            .collect();
        let perm_by_id: HashMap<i64, AccessPermissionDto> = schema
            .permissions
            .iter()
            .map(|perm| (perm.id, perm.clone()))
            .collect();
        let mut perms_by_ns: HashMap<i64, Vec<AccessPermissionDto>> = HashMap::new();
        for perm in &schema.permissions {
            perms_by_ns
                .entry(perm.namespace_id)
                .or_default()
                .push(perm.clone());
        }

        let mut direct_implications: HashMap<i64, Vec<i64>> = HashMap::new();
        for edge in &schema.implications {
            direct_implications
                .entry(edge.permission_id)
                .or_default()
                .push(edge.implies_permission_id);
        }

        let transitive_implications: HashMap<i64, Vec<i64>> = schema
            .permissions
            .iter()
            .map(|perm| {
                let mut visited = HashSet::new();
                let mut queue = VecDeque::new();
                if let Some(direct) = direct_implications.get(&perm.id) {
                    for &target in direct {
                        if target != perm.id && visited.insert(target) {
                            queue.push_back(target);
                        }
                    }
                }
                while let Some(current) = queue.pop_front() {
                    if let Some(next_targets) = direct_implications.get(&current) {
                        for &next in next_targets {
                            if next != perm.id && visited.insert(next) {
                                queue.push_back(next);
                            }
                        }
                    }
                }
                let mut list: Vec<i64> = visited.into_iter().collect();
                list.sort_unstable();
                (perm.id, list)
            })
            .collect();

        let mut visited_ns = HashSet::new();
        let tree = build_namespace_tree(
            None,
            &[],
            &children_by_parent,
            &perms_by_ns,
            &mut visited_ns,
        );

        Self {
            ns_by_id,
            ns_children_by_name,
            perm_by_ns_name,
            perm_by_id,
            direct_implications,
            transitive_implications,
            tree,
        }
    }

    #[must_use]
    pub fn tree(&self) -> &[NamespaceTreeNode] {
        &self.tree
    }

    #[must_use]
    pub fn permission_count(&self) -> usize {
        self.perm_by_id.len()
    }

    #[must_use]
    pub fn permission(&self, id: i64) -> Option<&AccessPermissionDto> {
        self.perm_by_id.get(&id)
    }

    #[must_use]
    pub fn lookup_namespace_id(&self, segments: &[&str]) -> Option<i64> {
        let mut parent_id = None;
        for segment in segments {
            let next_id = *self
                .ns_children_by_name
                .get(&(parent_id, (*segment).to_owned()))?;
            parent_id = Some(next_id);
        }
        parent_id
    }

    #[must_use]
    pub fn lookup_permission_id(&self, namespace_segments: &[&str], name: &str) -> Option<i64> {
        let ns_id = self.lookup_namespace_id(namespace_segments)?;
        self.perm_by_ns_name.get(&(ns_id, name.to_owned())).copied()
    }

    #[must_use]
    pub fn namespace_path(&self, namespace_id: i64) -> Option<Vec<String>> {
        let mut reversed = Vec::new();
        let mut current = Some(namespace_id);
        let mut visited = HashSet::new();
        while let Some(id) = current {
            if !visited.insert(id) {
                return None;
            }
            let ns = self.ns_by_id.get(&id)?;
            reversed.push(ns.name.clone());
            current = ns.parent_id;
        }
        reversed.reverse();
        Some(reversed)
    }

    #[must_use]
    pub fn permission_path(&self, permission_id: i64) -> Option<(Vec<String>, String)> {
        let perm = self.perm_by_id.get(&permission_id)?;
        let ns_path = self.namespace_path(perm.namespace_id)?;
        Some((ns_path, perm.name.clone()))
    }

    #[must_use]
    pub fn transitive_implications(&self, permission_id: i64) -> &[i64] {
        self.transitive_implications
            .get(&permission_id)
            .map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn resolve_role_dag(
        &self,
        grants: &ExplicitGrantsDto,
    ) -> HashMap<i64, ResolvedPermissionScopes> {
        let mut out: HashMap<i64, ResolvedPermissionScopes> = self
            .perm_by_id
            .keys()
            .map(|&id| (id, ResolvedPermissionScopes::default()))
            .collect();

        for &perm_id in &grants.global_permission_ids {
            if let Some(entry) = out.get_mut(&perm_id) {
                entry.direct_global = true;
            }
        }
        for (project_id, perm_ids) in &grants.project_permission_ids {
            for &perm_id in perm_ids {
                if let Some(entry) = out.get_mut(&perm_id) {
                    entry.direct_projects.extend([project_id.clone()]);
                }
            }
        }

        let mut queue: VecDeque<(i64, Option<String>, i64)> = VecDeque::new();
        for (&perm_id, entry) in &out {
            if entry.direct_global {
                queue.push_back((perm_id, None, perm_id));
            }
            for project_id in &entry.direct_projects {
                queue.push_back((perm_id, Some(project_id.clone()), perm_id));
            }
        }

        let mut visited: HashSet<(i64, Option<String>, i64)> = HashSet::new();
        while let Some((perm_id, scope, root_source)) = queue.pop_front() {
            let Some(targets) = self.direct_implications.get(&perm_id) else {
                continue;
            };
            for &target_id in targets {
                if target_id == root_source {
                    continue;
                }
                let key = (target_id, scope.clone(), root_source);
                if !visited.insert(key) {
                    continue;
                }
                if let Some(target_entry) = out.get_mut(&target_id) {
                    match &scope {
                        None => {
                            target_entry.implied_global_by.extend([root_source]);
                        }
                        Some(project_id) => {
                            target_entry
                                .implied_projects_by
                                .entry(project_id.clone())
                                .or_default()
                                .extend([root_source]);
                        }
                    }
                    queue.push_back((target_id, scope.clone(), root_source));
                }
            }
        }

        out
    }
}

fn build_namespace_tree(
    parent_id: Option<i64>,
    parent_path: &[String],
    children_by_parent: &HashMap<Option<i64>, Vec<AccessNamespaceDto>>,
    perms_by_ns: &HashMap<i64, Vec<AccessPermissionDto>>,
    visited: &mut HashSet<i64>,
) -> Vec<NamespaceTreeNode> {
    let Some(siblings) = children_by_parent.get(&parent_id) else {
        return Vec::new();
    };
    siblings
        .iter()
        .filter_map(|ns| {
            if !visited.insert(ns.id) {
                return None;
            }
            let mut path = parent_path.to_vec();
            path.push(ns.name.clone());
            let permissions = perms_by_ns.get(&ns.id).cloned().unwrap_or_default();
            let children =
                build_namespace_tree(Some(ns.id), &path, children_by_parent, perms_by_ns, visited);
            Some(NamespaceTreeNode {
                id: ns.id,
                name: ns.name.clone(),
                path,
                permissions,
                children,
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAccess {
    pub link_id: i64,
    pub label: Option<String>,
    pub role_id: i64,
    pub role_name: String,
    pub schema: SchemaIndex,
    effective_global: HashSet<i64>,
    effective_projects: HashMap<String, HashSet<i64>>,
    any_project_effective: HashSet<i64>,
}

impl ResolvedAccess {
    #[must_use]
    pub fn from_me(me: MeResponse) -> Self {
        let schema = SchemaIndex::from_dto(&me.schema);
        let (effective_global, effective_projects, any_project_effective) =
            expand_effective_permissions(&schema, &me.effective);
        Self {
            link_id: me.link_id,
            label: me.label,
            role_id: me.role_id,
            role_name: me.role_name,
            schema,
            effective_global,
            effective_projects,
            any_project_effective,
        }
    }

    #[must_use]
    pub fn can_untargeted(&self, namespace_segments: &[&str], permission_name: &str) -> bool {
        let Some(id) = self
            .schema
            .lookup_permission_id(namespace_segments, permission_name)
        else {
            return false;
        };
        let Some(perm) = self.schema.permission(id) else {
            return false;
        };
        perm.target_kind.is_none() && self.effective_global.contains(&id)
    }

    #[must_use]
    pub fn can_project(
        &self,
        namespace_segments: &[&str],
        permission_name: &str,
        project_id: &str,
    ) -> bool {
        let Some(id) = self
            .schema
            .lookup_permission_id(namespace_segments, permission_name)
        else {
            return false;
        };
        let Some(perm) = self.schema.permission(id) else {
            return false;
        };
        if perm.target_kind != Some(PermissionTargetKindWire::Project) {
            return false;
        }
        self.effective_global.contains(&id)
            || self
                .effective_projects
                .get(project_id)
                .is_some_and(|perms| perms.contains(&id))
    }

    #[must_use]
    pub fn can_any_project(&self, namespace_segments: &[&str], permission_name: &str) -> bool {
        let Some(id) = self
            .schema
            .lookup_permission_id(namespace_segments, permission_name)
        else {
            return false;
        };
        let Some(perm) = self.schema.permission(id) else {
            return false;
        };
        perm.target_kind == Some(PermissionTargetKindWire::Project)
            && self.any_project_effective.contains(&id)
    }

    #[must_use]
    pub fn can_projects_create(&self) -> bool {
        self.can_untargeted(&["projects"], "create")
    }

    #[must_use]
    pub fn can_host_dashboard_read(&self) -> bool {
        self.can_untargeted(&["host", "dashboard"], "read")
    }

    #[must_use]
    pub fn can_host_commands_read(&self) -> bool {
        self.can_untargeted(&["host", "commands"], "read")
    }

    #[must_use]
    pub fn can_host_commands_decide(&self) -> bool {
        self.can_untargeted(&["host", "commands"], "decide")
    }

    #[must_use]
    pub fn can_host_fs_browse(&self) -> bool {
        self.can_untargeted(&["host", "fs"], "browse")
    }

    #[must_use]
    pub fn can_host_fs_mkdir(&self) -> bool {
        self.can_untargeted(&["host", "fs"], "mkdir")
    }

    #[must_use]
    pub fn can_host_scratch_use(&self) -> bool {
        self.can_untargeted(&["host", "scratch"], "use")
    }

    #[must_use]
    pub fn can_host_shell_use(&self) -> bool {
        self.can_untargeted(&["host", "shell"], "use")
    }

    #[must_use]
    pub fn can_host_vms_stop(&self) -> bool {
        self.can_untargeted(&["host", "vms"], "stop")
    }

    #[must_use]
    pub fn can_host_harnesses_manage(&self) -> bool {
        self.can_untargeted(&["host", "harnesses"], "manage")
    }

    #[must_use]
    pub fn can_host_network_read(&self) -> bool {
        self.can_untargeted(&["host", "network"], "read")
    }

    #[must_use]
    pub fn can_access_roles_read(&self) -> bool {
        self.can_untargeted(&["access", "roles"], "read")
    }

    #[must_use]
    pub fn can_access_roles_write(&self) -> bool {
        self.can_untargeted(&["access", "roles"], "write")
    }

    #[must_use]
    pub fn can_access_links_read(&self) -> bool {
        self.can_untargeted(&["access", "links"], "read")
    }

    #[must_use]
    pub fn can_access_links_write(&self) -> bool {
        self.can_untargeted(&["access", "links"], "write")
    }

    #[must_use]
    pub fn can_project_update(&self, project_id: &str) -> bool {
        self.can_project(&["project"], "update", project_id)
    }

    #[must_use]
    pub fn can_project_delete(&self, project_id: &str) -> bool {
        self.can_project(&["project"], "delete", project_id)
    }

    #[must_use]
    pub fn can_project_board_read(&self, project_id: &str) -> bool {
        self.can_project(&["project", "board"], "read", project_id)
    }

    #[must_use]
    pub fn can_project_board_write(&self, project_id: &str) -> bool {
        self.can_project(&["project", "board"], "write", project_id)
    }

    #[must_use]
    pub fn can_project_board_decide(&self, project_id: &str) -> bool {
        self.can_project(&["project", "board"], "decide", project_id)
    }

    #[must_use]
    pub fn can_project_vm_read(&self, project_id: &str) -> bool {
        self.can_project(&["project", "vm"], "read", project_id)
    }

    #[must_use]
    pub fn can_project_vm_use(&self, project_id: &str) -> bool {
        self.can_project(&["project", "vm"], "use", project_id)
    }

    #[must_use]
    pub fn can_project_vm_stop(&self, project_id: &str) -> bool {
        self.can_project(&["project", "vm"], "stop", project_id)
    }

    #[must_use]
    pub fn can_project_shell_local(&self, project_id: &str) -> bool {
        self.can_project(&["project", "shell"], "local", project_id)
    }

    #[must_use]
    pub fn can_project_manager_read(&self, project_id: &str) -> bool {
        self.can_project(&["project", "manager"], "read", project_id)
    }

    #[must_use]
    pub fn can_project_manager_write(&self, project_id: &str) -> bool {
        self.can_project(&["project", "manager"], "write", project_id)
    }

    #[must_use]
    pub fn can_project_files_read(&self, project_id: &str) -> bool {
        self.can_project(&["project", "files"], "read", project_id)
    }

    #[must_use]
    pub fn can_project_worktrees_read(&self, project_id: &str) -> bool {
        self.can_project(&["project", "worktrees"], "read", project_id)
    }

    #[must_use]
    pub fn can_project_worktrees_write(&self, project_id: &str) -> bool {
        self.can_project(&["project", "worktrees"], "write", project_id)
    }

    #[must_use]
    pub fn can_read_tabs(&self) -> bool {
        self.can_any_project(&["project", "vm"], "read")
            || self.can_any_project(&["project", "shell"], "local")
            || self.can_host_scratch_use()
            || self.can_host_shell_use()
    }

    #[must_use]
    pub fn can_read_vms(&self) -> bool {
        self.can_any_project(&["project", "vm"], "read") || self.can_host_scratch_use()
    }

    #[must_use]
    pub fn can_read_headless_sessions(&self) -> bool {
        self.can_any_project(&["project", "vm"], "read") || self.can_host_scratch_use()
    }

    #[must_use]
    pub fn can_project_sessions_stage(&self, project_id: &str) -> bool {
        self.can_project_vm_read(project_id) || self.can_project_shell_local(project_id)
    }

    #[must_use]
    pub fn can_project_stage(&self, project_id: &str, stage: Stage) -> bool {
        match stage {
            Stage::Manager => self.can_project_manager_read(project_id),
            Stage::Board => self.can_project_board_read(project_id),
            Stage::Sessions => self.can_project_sessions_stage(project_id),
            Stage::Supervision => {
                self.can_project_manager_read(project_id) || self.can_project_vm_read(project_id)
            }
        }
    }

    #[must_use]
    pub fn first_permitted_stage(&self, project_id: &str) -> Option<Stage> {
        if self.can_project_board_read(project_id) {
            Some(Stage::Board)
        } else if self.can_project_manager_read(project_id) {
            Some(Stage::Manager)
        } else if self.can_project_sessions_stage(project_id) {
            Some(Stage::Sessions)
        } else {
            None
        }
    }

    #[must_use]
    pub fn first_permitted_project_stage(
        &self,
        projects: &[ProjectRecord],
    ) -> Option<(String, Stage)> {
        projects.iter().find_map(|project| {
            self.first_permitted_stage(&project.id)
                .map(|stage| (project.id.clone(), stage))
        })
    }

    #[must_use]
    pub fn reconcile_url_for_access(
        &self,
        current: &UrlState,
        projects: &[ProjectRecord],
    ) -> Option<UrlState> {
        let mut next = current.clone();
        let mut changed = false;

        match next.view {
            SheetView::AddProject if !self.can_projects_create() => {
                next.close_sheet();
                changed = true;
            }
            SheetView::EditProject => {
                let allowed = next
                    .edit_project
                    .as_deref()
                    .is_some_and(|id| self.can_project_update(id));
                if !allowed {
                    next.close_sheet();
                    changed = true;
                }
            }
            SheetView::None | SheetView::AddProject => {}
        }

        match &next.target {
            WorkspaceTarget::None => {
                if !self.can_host_dashboard_read()
                    && let Some((project_id, stage)) = self.first_permitted_project_stage(projects)
                {
                    next.enter_project_stage(project_id, stage);
                    changed = true;
                }
            }
            WorkspaceTarget::HomeTerminal { .. } => {
                if !self.can_host_shell_use() {
                    if self.can_host_dashboard_read() {
                        next.switch_project(None);
                    } else if let Some((project_id, stage)) =
                        self.first_permitted_project_stage(projects)
                    {
                        next.enter_project_stage(project_id, stage);
                    } else {
                        next.switch_project(None);
                    }
                    changed = true;
                }
            }
            WorkspaceTarget::Scratch { .. } | WorkspaceTarget::ScratchChat { .. } => {
                if !self.can_host_scratch_use() {
                    if self.can_host_dashboard_read() {
                        next.switch_project(None);
                    } else if let Some((project_id, stage)) =
                        self.first_permitted_project_stage(projects)
                    {
                        next.enter_project_stage(project_id, stage);
                    } else {
                        next.switch_project(None);
                    }
                    changed = true;
                }
            }
            WorkspaceTarget::HostLogin { .. } => {
                if !self.can_host_harnesses_manage() {
                    if self.can_host_dashboard_read() {
                        next.switch_project(None);
                    } else if let Some((project_id, stage)) =
                        self.first_permitted_project_stage(projects)
                    {
                        next.enter_project_stage(project_id, stage);
                    } else {
                        next.switch_project(None);
                    }
                    changed = true;
                }
            }
            WorkspaceTarget::Project { id, stage, .. } => {
                let project_id = id.clone();
                let current_stage = *stage;
                if !self.can_project_stage(&project_id, current_stage) {
                    if let Some(allowed_stage) = self.first_permitted_stage(&project_id) {
                        next.enter_project_stage(project_id, allowed_stage);
                        changed = true;
                    } else if let Some((fallback_project, fallback_stage)) =
                        self.first_permitted_project_stage(projects)
                    {
                        next.enter_project_stage(fallback_project, fallback_stage);
                        changed = true;
                    } else if self.can_host_dashboard_read() {
                        next.switch_project(None);
                        changed = true;
                    }
                }
            }
        }

        if self.reconcile_overlays_for_access(&mut next) {
            changed = true;
        }

        changed.then_some(next)
    }

    fn reconcile_overlays_for_access(&self, next: &mut UrlState) -> bool {
        let mut changed = false;

        if next.overlays.approvals.is_some() && !self.can_host_commands_read() {
            next.overlays.approvals = None;
            changed = true;
        }
        if next.overlays.unlock.is_some() && !self.can_host_harnesses_manage() {
            next.overlays.unlock = None;
            changed = true;
        }
        if next.overlays.supervision.filter == SupervisionFilter::Approvals
            && !self.can_host_commands_read()
        {
            next.overlays.supervision.filter = SupervisionFilter::All;
            changed = true;
        }
        if let Some(settings) = next.overlays.settings.as_mut() {
            let permitted = match settings.section {
                SettingsSection::Roles => self.can_access_roles_read(),
                SettingsSection::Links => self.can_access_links_read(),
                SettingsSection::Appearance => true,
                SettingsSection::Harnesses | SettingsSection::Models => {
                    self.can_host_harnesses_manage()
                }
            };
            if !permitted {
                settings.section = SettingsSection::Appearance;
                settings.selected_item_id = None;
                changed = true;
            }
        }
        if next.overlays.git.is_some() {
            let can_git = next
                .project_id()
                .is_some_and(|pid| self.can_project_files_read(pid));
            if !can_git {
                next.overlays.git = None;
                changed = true;
            }
        }
        if let Some(draft) = next.overlays.draft.as_ref()
            && !self.can_project_board_read(&draft.project_id)
        {
            next.overlays.draft = None;
            changed = true;
        }
        if !next.overlays.sidepane.is_empty() {
            let before_len = next.overlays.sidepane.tabs.len();
            next.overlays
                .sidepane
                .tabs
                .retain(|tab| self.can_project_board_read(tab.project_id()));
            if next.overlays.sidepane.tabs.len() != before_len {
                changed = true;
            }
            if let Some(active) = next.overlays.sidepane.active.as_ref()
                && !next.overlays.sidepane.tabs.contains(active)
            {
                next.overlays.sidepane.active = next.overlays.sidepane.tabs.first().cloned();
                changed = true;
            }
            if next.overlays.sidepane.tabs.is_empty()
                && next.overlays.sidepane.open
                && !self.can_any_project(&["project", "board"], "read")
            {
                next.overlays.sidepane.open = false;
                changed = true;
            }
        }

        changed
    }
}

fn expand_effective_permissions(
    schema: &SchemaIndex,
    effective: &EffectivePermissionsDto,
) -> (HashSet<i64>, HashMap<String, HashSet<i64>>, HashSet<i64>) {
    let mut global = HashSet::new();
    for &id in &effective.global_permission_ids {
        global.extend([id]);
        global.extend(schema.transitive_implications(id).iter().copied());
    }

    let mut any_project: HashSet<i64> = global
        .iter()
        .copied()
        .filter(|&id| {
            schema
                .permission(id)
                .is_some_and(|perm| perm.target_kind == Some(PermissionTargetKindWire::Project))
        })
        .collect();

    let projects: HashMap<String, HashSet<i64>> = effective
        .project_permission_ids
        .iter()
        .map(|(project_id, ids)| {
            let mut scoped = HashSet::new();
            for &id in ids {
                scoped.extend([id]);
                scoped.extend(schema.transitive_implications(id).iter().copied());
            }
            any_project.extend(scoped.iter().copied());
            (project_id.clone(), scoped)
        })
        .collect();

    (global, projects, any_project)
}

#[derive(Clone, Copy)]
pub struct AccessCtx {
    resolved: RwSignal<Option<ResolvedAccess>>,
    loaded: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    set_access_rev: WriteSignal<u64>,
}

impl AccessCtx {
    #[must_use]
    pub fn new(set_access_rev: WriteSignal<u64>) -> Self {
        Self {
            resolved: RwSignal::new(None),
            loaded: RwSignal::new(false),
            error: RwSignal::new(None),
            set_access_rev,
        }
    }

    pub fn refresh(self) {
        if !self.set_access_rev.is_disposed() {
            self.set_access_rev.update(|rev| *rev = rev.wrapping_add(1));
        }
    }

    #[must_use]
    pub fn is_loaded(self) -> bool {
        self.loaded.get()
    }

    #[must_use]
    pub fn error(self) -> Option<String> {
        self.error.get()
    }

    pub fn retry_load(self) {
        if !self.error.is_disposed() {
            self.error.set(None);
        }
        self.refresh();
    }

    #[must_use]
    pub fn with_resolved<R>(self, f: impl FnOnce(&ResolvedAccess) -> R) -> Option<R> {
        self.resolved.with(|opt| opt.as_ref().map(f))
    }

    #[must_use]
    pub fn with_resolved_untracked<R>(self, f: impl FnOnce(&ResolvedAccess) -> R) -> Option<R> {
        self.resolved.with_untracked(|opt| opt.as_ref().map(f))
    }

    #[must_use]
    pub fn schema(self) -> Option<SchemaIndex> {
        self.with_resolved(|access| access.schema.clone())
    }

    #[must_use]
    pub fn can_any_project(self, namespace_segments: &[&str], permission_name: &str) -> bool {
        self.with_resolved(|access| access.can_any_project(namespace_segments, permission_name))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_projects_create(self) -> bool {
        self.with_resolved(ResolvedAccess::can_projects_create)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_dashboard_read(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_dashboard_read)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_commands_read(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_commands_read)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_commands_decide(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_commands_decide)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_fs_browse(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_fs_browse)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_fs_mkdir(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_fs_mkdir)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_scratch_use(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_scratch_use)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_shell_use(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_shell_use)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_vms_stop(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_vms_stop)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_harnesses_manage(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_harnesses_manage)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_host_network_read(self) -> bool {
        self.with_resolved(ResolvedAccess::can_host_network_read)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_access_roles_read(self) -> bool {
        self.with_resolved(ResolvedAccess::can_access_roles_read)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_access_roles_write(self) -> bool {
        self.with_resolved(ResolvedAccess::can_access_roles_write)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_access_links_read(self) -> bool {
        self.with_resolved(ResolvedAccess::can_access_links_read)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_access_links_write(self) -> bool {
        self.with_resolved(ResolvedAccess::can_access_links_write)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_update(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_update(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_delete(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_delete(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_board_read(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_board_read(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_board_write(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_board_write(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_board_decide(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_board_decide(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_vm_read(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_vm_read(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_vm_use(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_vm_use(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_vm_stop(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_vm_stop(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_shell_local(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_shell_local(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_manager_read(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_manager_read(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_manager_write(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_manager_write(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_files_read(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_files_read(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_worktrees_read(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_worktrees_read(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_worktrees_write(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_worktrees_write(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_read_tabs(self) -> bool {
        self.with_resolved(ResolvedAccess::can_read_tabs)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_read_vms(self) -> bool {
        self.with_resolved(ResolvedAccess::can_read_vms)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_read_headless_sessions(self) -> bool {
        self.with_resolved(ResolvedAccess::can_read_headless_sessions)
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_sessions_stage(self, project_id: &str) -> bool {
        self.with_resolved(|access| access.can_project_sessions_stage(project_id))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn can_project_stage(self, project_id: &str, stage: Stage) -> bool {
        self.with_resolved(|access| access.can_project_stage(project_id, stage))
            .unwrap_or(false)
    }
    pub fn apply_resolved(self, next: ResolvedAccess) {
        if self.resolved.is_disposed() {
            return;
        }
        let changed = self
            .resolved
            .with_untracked(|current| should_replace_resolved(current.as_ref(), &next));
        if changed {
            self.resolved.set(Some(next));
        }
        if !self.error.is_disposed() && self.error.with_untracked(Option::is_some) {
            self.error.set(None);
        }
        if !self.loaded.is_disposed() && !self.loaded.get_untracked() {
            self.loaded.set(true);
        }
    }
}

#[must_use]
pub fn should_replace_resolved(current: Option<&ResolvedAccess>, next: &ResolvedAccess) -> bool {
    current != Some(next)
}

#[must_use]
pub fn can_project_memo(
    project_id: Memo<Option<String>>,
    check: fn(AccessCtx, &str) -> bool,
) -> Memo<bool> {
    let access = expect_context::<AccessCtx>();
    Memo::new(move |_| project_id.with(|pid| pid.as_deref().is_some_and(|id| check(access, id))))
}

#[must_use]
pub fn can_static_project_memo(
    project_id: String,
    check: fn(AccessCtx, &str) -> bool,
) -> Memo<bool> {
    let access = expect_context::<AccessCtx>();
    Memo::new(move |_| check(access, &project_id))
}

pub fn setup_access_loader(access_rev: ReadSignal<u64>, ctx: AccessCtx) {
    let req_seq = RwSignal::new(0_u64);
    let loader = Effect::new(move |_| {
        access_rev.track();
        let request = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(request);
        spawn_local(async move {
            let fetched = api::fetch_me().await;
            if req_seq.try_get_untracked() != Some(request) {
                return;
            }
            match fetched {
                Ok(me) => {
                    ctx.apply_resolved(ResolvedAccess::from_me(me));
                }
                Err(err) => {
                    leptos::logging::warn!("could not load session permissions: {err}");
                    let status = match &err {
                        ClientApiError::Server { status, .. } => Some(*status),
                        _ => None,
                    };
                    if matches!(status, Some(HTTP_UNAUTHORIZED | HTTP_FORBIDDEN)) {
                        if !ctx.resolved.is_disposed() {
                            ctx.resolved.set(None);
                            ctx.loaded.set(false);
                        }
                        if status == Some(HTTP_UNAUTHORIZED) {
                            reload_for_revoked_session();
                        }
                    }
                    if !ctx.error.is_disposed() {
                        ctx.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    });
    on_cleanup(move || loader.stop());
}

pub fn setup_access_redirect(
    ctx: AccessCtx,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    recent_projects: Memo<Vec<ProjectRecord>>,
) {
    let redirect = Effect::new(move |_| {
        let current = url_state.get();
        let projects = recent_projects.get();
        let next = ctx
            .with_resolved(|access| access.reconcile_url_for_access(&current, &projects))
            .flatten();
        if let Some(updated) = next {
            set_url_state.set(updated);
        }
    });
    on_cleanup(move || redirect.stop());
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use beamshift_contracts::{
        AccessNamespaceDto, AccessPermissionDto, AccessSchemaDto, EffectivePermissionsDto,
        ExplicitGrantsDto, MeResponse, PermissionImplicationDto, PermissionTargetKindWire,
        ProjectRecord, ProjectSourceKindWire,
    };

    use super::{ResolvedAccess, SchemaIndex, should_replace_resolved};
    use crate::url_state::{SheetView, Stage, UrlState};

    pub(crate) fn builtin_schema() -> AccessSchemaDto {
        let ns = |id: i64, parent_id: Option<i64>, name: &str| AccessNamespaceDto {
            id,
            parent_id,
            name: name.to_owned(),
        };
        let perm = |id: i64, namespace_id: i64, name: &str, scoped: bool| AccessPermissionDto {
            id,
            namespace_id,
            name: name.to_owned(),
            target_kind: scoped.then_some(PermissionTargetKindWire::Project),
        };
        let imp = |permission_id: i64, implies_permission_id: i64| PermissionImplicationDto {
            permission_id,
            implies_permission_id,
        };

        AccessSchemaDto {
            namespaces: vec![
                ns(1, None, "projects"),
                ns(2, None, "project"),
                ns(3, Some(2), "board"),
                ns(4, Some(2), "files"),
                ns(5, Some(2), "vm"),
                ns(6, Some(2), "shell"),
                ns(7, Some(2), "manager"),
                ns(8, Some(2), "worktrees"),
                ns(9, None, "host"),
                ns(10, Some(9), "commands"),
                ns(11, Some(9), "fs"),
                ns(12, Some(9), "dashboard"),
                ns(13, Some(9), "scratch"),
                ns(14, Some(9), "harnesses"),
                ns(18, Some(9), "network"),
                ns(19, Some(9), "vms"),
                ns(20, Some(9), "shell"),
                ns(15, None, "access"),
                ns(16, Some(15), "roles"),
                ns(17, Some(15), "links"),
            ],
            permissions: vec![
                perm(1, 1, "read", false),
                perm(2, 1, "create", false),
                perm(3, 2, "read", true),
                perm(4, 2, "update", true),
                perm(5, 2, "delete", true),
                perm(6, 3, "read", true),
                perm(7, 3, "write", true),
                perm(8, 3, "decide", true),
                perm(9, 4, "read", true),
                perm(10, 4, "share", true),
                perm(11, 5, "read", true),
                perm(12, 5, "use", true),
                perm(13, 5, "stop", true),
                perm(14, 6, "local", true),
                perm(15, 7, "read", true),
                perm(16, 7, "write", true),
                perm(17, 8, "read", true),
                perm(18, 8, "write", true),
                perm(19, 10, "read", false),
                perm(20, 10, "decide", false),
                perm(21, 11, "browse", false),
                perm(22, 11, "mkdir", false),
                perm(23, 12, "read", false),
                perm(24, 13, "use", false),
                perm(25, 14, "manage", false),
                perm(26, 16, "read", false),
                perm(27, 16, "write", false),
                perm(28, 17, "read", false),
                perm(29, 17, "write", false),
                perm(30, 18, "read", false),
                perm(31, 19, "stop", false),
                perm(32, 20, "use", false),
            ],
            implications: vec![
                imp(1, 3),
                imp(4, 3),
                imp(5, 3),
                imp(7, 6),
                imp(8, 7),
                imp(6, 3),
                imp(10, 9),
                imp(9, 3),
                imp(12, 11),
                imp(13, 11),
                imp(11, 3),
                imp(14, 3),
                imp(16, 15),
                imp(15, 3),
                imp(18, 17),
                imp(17, 3),
                imp(20, 19),
                imp(22, 21),
                imp(27, 26),
                imp(29, 28),
                imp(29, 26),
            ],
        }
    }

    fn sample_project(id: &str) -> ProjectRecord {
        ProjectRecord {
            id: id.to_owned(),
            name: id.to_owned(),
            root_path: format!("/srv/{id}"),
            source_kind: ProjectSourceKindWire::Local,
            remote_url: None,
            git_backed: false,
            has_managed_files: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn schema_builds_namespace_tree_and_resolves_dag_implications() {
        let index = SchemaIndex::from_dto(&builtin_schema());
        assert_eq!(index.tree().len(), 4);
        assert_eq!(
            index.lookup_permission_id(&["project", "board"], "write"),
            Some(7)
        );
        assert_eq!(
            index.lookup_permission_id(&["host", "dashboard"], "read"),
            Some(23)
        );
        assert_eq!(
            index.lookup_permission_id(&["access", "roles"], "write"),
            Some(27)
        );
        assert_eq!(index.lookup_permission_id(&["missing"], "read"), None);

        let grants = ExplicitGrantsDto {
            global_permission_ids: vec![20],
            project_permission_ids: BTreeMap::from([(String::from("beamshift"), vec![7])]),
        };
        let dag = index.resolve_role_dag(&grants);

        let cmd_read = dag.get(&19);
        assert!(cmd_read.is_some_and(|s| !s.direct_global && s.implied_global_by.contains(&20)));

        let board_write = dag.get(&7);
        assert!(board_write.is_some_and(|s| s.direct_projects.contains("beamshift")));

        let board_read = dag.get(&6);
        assert!(board_read.is_some_and(|s| {
            !s.direct_projects.contains("beamshift")
                && s.implied_projects_by
                    .get("beamshift")
                    .is_some_and(|sources| sources.contains(&7))
        }));

        let project_read = dag.get(&3);
        assert!(project_read.is_some_and(|s| {
            s.implied_projects_by
                .get("beamshift")
                .is_some_and(|sources| sources.contains(&7))
        }));
    }

    #[test]
    fn restricted_project_reviewer_gates_and_redirects_to_board() {
        let me = MeResponse {
            link_id: 2,
            label: Some(String::from("Alex: Review Machine")),
            role_id: 2,
            role_name: String::from("Project Reviewer"),
            effective: EffectivePermissionsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: BTreeMap::from([(String::from("beamshift"), vec![7])]),
            },
            schema: builtin_schema(),
        };
        let access = ResolvedAccess::from_me(me);

        assert!(!access.can_host_dashboard_read());
        assert!(!access.can_host_commands_read());
        assert!(!access.can_host_scratch_use());
        assert!(!access.can_projects_create());
        assert!(!access.can_access_roles_read());
        assert!(!access.can_access_links_read());
        assert!(!access.can_host_harnesses_manage());
        assert!(!access.can_host_network_read());

        assert!(access.can_project(&["project"], "read", "beamshift"));
        assert!(access.can_project_board_read("beamshift"));
        assert!(access.can_project_board_write("beamshift"));
        assert!(!access.can_project_board_decide("beamshift"));
        assert!(!access.can_project_manager_read("beamshift"));
        assert!(!access.can_project_sessions_stage("beamshift"));
        assert!(!access.can_project(&["project"], "read", "other"));

        let projects = vec![sample_project("other"), sample_project("beamshift")];
        assert_eq!(
            access.first_permitted_stage("beamshift"),
            Some(Stage::Board)
        );
        assert_eq!(access.first_permitted_stage("other"), None);

        let root_redirect = access.reconcile_url_for_access(&UrlState::parse_path("/"), &projects);
        assert_eq!(
            root_redirect.as_ref().map(UrlState::to_path).as_deref(),
            Some("/p/beamshift/board")
        );

        let disallowed_stage =
            access.reconcile_url_for_access(&UrlState::parse_path("/p/beamshift"), &projects);
        assert_eq!(
            disallowed_stage.as_ref().map(UrlState::to_path).as_deref(),
            Some("/p/beamshift/board")
        );

        let disallowed_add =
            access.reconcile_url_for_access(&UrlState::parse_path("/projects/new"), &projects);
        assert_eq!(
            disallowed_add.as_ref().map(|u| u.view),
            Some(SheetView::None)
        );
        assert_eq!(
            disallowed_add.as_ref().map(UrlState::to_path).as_deref(),
            Some("/p/beamshift/board")
        );
    }

    #[test]
    fn landing_stage_priority_follows_board_then_manager_then_sessions() {
        let make = |perm_ids: Vec<i64>| {
            ResolvedAccess::from_me(MeResponse {
                link_id: 1,
                label: None,
                role_id: 1,
                role_name: String::from("Custom"),
                effective: EffectivePermissionsDto {
                    global_permission_ids: Vec::new(),
                    project_permission_ids: BTreeMap::from([(String::from("p1"), perm_ids)]),
                },
                schema: builtin_schema(),
            })
        };

        assert_eq!(
            make(vec![6, 15, 11]).first_permitted_stage("p1"),
            Some(Stage::Board)
        );
        assert_eq!(
            make(vec![15, 11]).first_permitted_stage("p1"),
            Some(Stage::Manager)
        );
        assert_eq!(
            make(vec![11]).first_permitted_stage("p1"),
            Some(Stage::Sessions)
        );
        assert_eq!(
            make(vec![14]).first_permitted_stage("p1"),
            Some(Stage::Sessions)
        );
    }

    #[test]
    fn host_network_read_is_granted_only_when_effective_globally() {
        let with_perm = ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 1,
            role_name: String::from("Owner"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![30],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(with_perm.can_host_network_read());

        let without_perm = ResolvedAccess::from_me(MeResponse {
            link_id: 2,
            label: None,
            role_id: 2,
            role_name: String::from("Dashboard"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![23],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(!without_perm.can_host_network_read());
    }

    #[test]
    fn host_vms_stop_is_granted_only_when_effective_globally() {
        let with_perm = ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 1,
            role_name: String::from("Owner"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![31],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(with_perm.can_host_vms_stop());

        let without_perm = ResolvedAccess::from_me(MeResponse {
            link_id: 2,
            label: None,
            role_id: 2,
            role_name: String::from("Dashboard"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![23, 24],
                project_permission_ids: BTreeMap::from([(String::from("p1"), vec![13])]),
            },
            schema: builtin_schema(),
        });
        assert!(!without_perm.can_host_vms_stop());
    }

    #[test]
    fn resolved_access_deduplicates_unchanged_refreshes_and_detects_changes() {
        let make = |global_permission_ids: Vec<i64>| {
            ResolvedAccess::from_me(MeResponse {
                link_id: 7,
                label: Some(String::from("Phone")),
                role_id: 1,
                role_name: String::from("Owner"),
                effective: EffectivePermissionsDto {
                    global_permission_ids,
                    project_permission_ids: BTreeMap::from([(
                        String::from("beamshift"),
                        vec![15, 11],
                    )]),
                },
                schema: builtin_schema(),
            })
        };

        let first = make(vec![23, 24]);
        let identical = make(vec![23, 24]);
        let changed = make(vec![23, 24, 30]);

        assert!(should_replace_resolved(None, &first));
        assert!(!should_replace_resolved(Some(&first), &identical));
        assert!(should_replace_resolved(Some(&first), &changed));
    }

    #[test]
    fn board_decide_implies_board_write_and_links_write_implies_roles_read() {
        let decider = ResolvedAccess::from_me(MeResponse {
            link_id: 3,
            label: None,
            role_id: 3,
            role_name: String::from("Decider"),
            effective: EffectivePermissionsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: BTreeMap::from([(String::from("beamshift"), vec![8])]),
            },
            schema: builtin_schema(),
        });
        assert!(decider.can_project_board_decide("beamshift"));
        assert!(decider.can_project_board_write("beamshift"));
        assert!(decider.can_project_board_read("beamshift"));

        let link_writer = ResolvedAccess::from_me(MeResponse {
            link_id: 4,
            label: None,
            role_id: 4,
            role_name: String::from("Link Admin"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![29],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(link_writer.can_access_links_write());
        assert!(link_writer.can_access_links_read());
        assert!(link_writer.can_access_roles_read());
    }

    #[test]
    fn schema_guards_against_namespace_cycles_duplicates_and_self_implications() {
        let schema = AccessSchemaDto {
            namespaces: vec![
                AccessNamespaceDto {
                    id: 1,
                    parent_id: None,
                    name: String::from("root"),
                },
                AccessNamespaceDto {
                    id: 1,
                    parent_id: None,
                    name: String::from("root"),
                },
                AccessNamespaceDto {
                    id: 2,
                    parent_id: Some(1),
                    name: String::from("child"),
                },
                AccessNamespaceDto {
                    id: 1,
                    parent_id: Some(2),
                    name: String::from("cycle_back"),
                },
            ],
            permissions: vec![
                AccessPermissionDto {
                    id: 10,
                    namespace_id: 1,
                    name: String::from("a"),
                    target_kind: None,
                },
                AccessPermissionDto {
                    id: 11,
                    namespace_id: 2,
                    name: String::from("b"),
                    target_kind: None,
                },
            ],
            implications: vec![
                PermissionImplicationDto {
                    permission_id: 10,
                    implies_permission_id: 11,
                },
                PermissionImplicationDto {
                    permission_id: 11,
                    implies_permission_id: 10,
                },
                PermissionImplicationDto {
                    permission_id: 10,
                    implies_permission_id: 10,
                },
            ],
        };

        let index = SchemaIndex::from_dto(&schema);
        assert_eq!(index.tree().len(), 1);
        assert_eq!(index.tree()[0].children.len(), 1);
        assert!(index.tree()[0].children[0].children.is_empty());
        assert_eq!(index.transitive_implications(10), &[11]);
        assert_eq!(index.transitive_implications(11), &[10]);

        let dag = index.resolve_role_dag(&ExplicitGrantsDto {
            global_permission_ids: vec![10],
            project_permission_ids: BTreeMap::new(),
        });
        assert!(
            dag.get(&10)
                .is_some_and(|entry| entry.direct_global && entry.implied_global_by.is_empty())
        );
        assert!(
            dag.get(&11)
                .is_some_and(|entry| !entry.direct_global && entry.implied_global_by.contains(&10))
        );
    }

    #[test]
    fn host_shell_use_gates_tab_reading_and_home_terminal_route() {
        let with_home = ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 1,
            role_name: String::from("Owner"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![32],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(with_home.can_host_shell_use());
        assert!(with_home.can_read_tabs());
        let home_url = UrlState::parse_path("/home-terminal/tab-home-1");
        assert_eq!(with_home.reconcile_url_for_access(&home_url, &[]), None);

        let without_home = ResolvedAccess::from_me(MeResponse {
            link_id: 2,
            label: None,
            role_id: 2,
            role_name: String::from("Dashboard"),
            effective: EffectivePermissionsDto {
                global_permission_ids: vec![23],
                project_permission_ids: BTreeMap::new(),
            },
            schema: builtin_schema(),
        });
        assert!(!without_home.can_host_shell_use());
        assert!(!without_home.can_read_tabs());
        let reconciled = without_home.reconcile_url_for_access(&home_url, &[]);
        assert_eq!(
            reconciled.as_ref().map(|url| &url.target),
            Some(&super::WorkspaceTarget::None)
        );
    }
}
