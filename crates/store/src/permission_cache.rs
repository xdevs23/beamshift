// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;
use beamshift_core::access::{AccessStore, EffectiveRolePermissions, RoleId};

use crate::{SqliteStore, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionCacheMode {
    Caching,
    Disabled,
}

#[derive(Default)]
struct CacheState {
    last_data_version: Option<i64>,
    generation: u64,
    entries: HashMap<RoleId, Arc<EffectiveRolePermissions>>,
}

enum CacheLookup {
    Hit(Arc<EffectiveRolePermissions>),
    Miss { generation: u64 },
}

pub struct PermissionCache {
    mode: PermissionCacheMode,
    state: Mutex<CacheState>,
}

impl PermissionCache {
    #[must_use]
    pub(crate) fn new(mode: PermissionCacheMode) -> Self {
        Self {
            mode,
            state: Mutex::new(CacheState::default()),
        }
    }

    #[must_use]
    pub const fn mode(&self) -> PermissionCacheMode {
        self.mode
    }

    pub(crate) fn get_or_load(
        &self,
        store: &SqliteStore,
        role_id: RoleId,
    ) -> Result<Option<Arc<EffectiveRolePermissions>>, StoreError> {
        if self.mode == PermissionCacheMode::Disabled {
            return Ok(store.fold_role_permissions_uncached(role_id)?.map(Arc::new));
        }

        let current_version = store.data_version()?;
        let start_generation = match self.lookup_for_version(role_id, current_version) {
            CacheLookup::Hit(entry) => return Ok(Some(entry)),
            CacheLookup::Miss { generation } => generation,
        };

        let (loaded_version, effective) = store.fold_role_permissions_with_data_version(role_id)?;
        let Some(effective) = effective else {
            return Ok(None);
        };
        let entry = Arc::new(effective);
        self.insert_loaded(
            role_id,
            start_generation,
            loaded_version,
            Arc::clone(&entry),
        );
        Ok(Some(entry))
    }

    pub(crate) async fn get_or_load_async(
        &self,
        store: &SqliteStore,
        role_id: RoleId,
    ) -> Result<Option<Arc<EffectiveRolePermissions>>, StoreError> {
        if self.mode == PermissionCacheMode::Disabled {
            let (_, effective) = store
                .fold_role_permissions_with_data_version_async(role_id)
                .await?;
            return Ok(effective.map(Arc::new));
        }

        let current_version = store.data_version_async().await?;
        let start_generation = match self.lookup_for_version(role_id, current_version) {
            CacheLookup::Hit(entry) => return Ok(Some(entry)),
            CacheLookup::Miss { generation } => generation,
        };

        let (loaded_version, effective) = store
            .fold_role_permissions_with_data_version_async(role_id)
            .await?;
        let Some(effective) = effective else {
            return Ok(None);
        };
        let entry = Arc::new(effective);
        self.insert_loaded(
            role_id,
            start_generation,
            loaded_version,
            Arc::clone(&entry),
        );
        Ok(Some(entry))
    }

    fn lookup_for_version(&self, role_id: RoleId, current_version: i64) -> CacheLookup {
        with_locked(&self.state, |state| match state.last_data_version {
            None => {
                state.last_data_version = Some(current_version);
                state.generation = state.generation.wrapping_add(1);
                CacheLookup::Miss {
                    generation: state.generation,
                }
            }
            Some(prev) if current_version > prev => {
                state.entries.clear();
                state.last_data_version = Some(current_version);
                state.generation = state.generation.wrapping_add(1);
                CacheLookup::Miss {
                    generation: state.generation,
                }
            }
            Some(prev) if current_version == prev => match state.entries.get(&role_id) {
                Some(entry) => CacheLookup::Hit(Arc::clone(entry)),
                None => CacheLookup::Miss {
                    generation: state.generation,
                },
            },
            Some(_) => CacheLookup::Miss {
                generation: state.generation,
            },
        })
    }

    fn insert_loaded(
        &self,
        role_id: RoleId,
        start_generation: u64,
        loaded_version: i64,
        entry: Arc<EffectiveRolePermissions>,
    ) {
        with_locked(&self.state, |state| {
            if state.generation != start_generation {
                return;
            }
            match state.last_data_version {
                Some(prev) if loaded_version == prev => {
                    state.entries.extend([(role_id, entry)]);
                }
                None => {
                    state.last_data_version = Some(loaded_version);
                    state.generation = state.generation.wrapping_add(1);
                    state.entries.extend([(role_id, entry)]);
                }
                Some(prev) if loaded_version > prev => {
                    state.entries.clear();
                    state.last_data_version = Some(loaded_version);
                    state.generation = state.generation.wrapping_add(1);
                    state.entries.extend([(role_id, entry)]);
                }
                Some(_) => {}
            }
        });
    }

    pub(crate) fn invalidate_role(&self, role_id: RoleId) {
        with_locked(&self.state, |state| {
            state.entries.retain(|&id, _| id != role_id);
            state.generation = state.generation.wrapping_add(1);
        });
    }

    #[must_use]
    pub fn cached_role_count(&self) -> usize {
        with_locked(&self.state, |state| state.entries.len())
    }
}
