// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use crate::{DuplicateRegistration, LayerRegistry, Registry};

trait HarnessCapability: Send + Sync {
    fn id(&self) -> &'static str;
}

trait StorageCapability: Send + Sync {
    fn kind(&self) -> &'static str;
}

trait UnregisteredCapability: Send + Sync {}

struct AlphaHarness;

impl HarnessCapability for AlphaHarness {
    fn id(&self) -> &'static str {
        "alpha"
    }
}

struct BetaHarness;

impl HarnessCapability for BetaHarness {
    fn id(&self) -> &'static str {
        "beta"
    }
}

struct SqliteStorage;

impl StorageCapability for SqliteStorage {
    fn kind(&self) -> &'static str {
        "sqlite"
    }
}

struct MemoryStorage;

impl StorageCapability for MemoryStorage {
    fn kind(&self) -> &'static str {
        "memory"
    }
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn registry_is_send_and_sync() {
    assert_send_sync::<Registry>();
    assert_send_sync::<LayerRegistry<String, u32>>();
}

#[test]
fn registry_stores_and_fetches_trait_objects_in_registration_order() {
    let mut registry = Registry::new();
    assert!(registry.is_empty());
    assert_eq!(registry.len::<dyn HarnessCapability>(), 0);
    assert!(registry.all::<dyn HarnessCapability>().is_empty());
    assert!(registry.all::<dyn UnregisteredCapability>().is_empty());

    let alpha: Arc<dyn HarnessCapability> = Arc::new(AlphaHarness);
    let beta: Arc<dyn HarnessCapability> = Arc::new(BetaHarness);
    let sqlite: Arc<dyn StorageCapability> = Arc::new(SqliteStorage);
    let memory: Arc<dyn StorageCapability> = Arc::new(MemoryStorage);

    registry.push(alpha);
    registry.push(sqlite);
    registry.push(beta);
    registry.push(memory);

    assert!(!registry.is_empty());
    assert_eq!(registry.len::<dyn HarnessCapability>(), 2);
    assert_eq!(registry.len::<dyn StorageCapability>(), 2);
    assert_eq!(registry.len::<dyn UnregisteredCapability>(), 0);

    let harness_ids: Vec<&str> = registry
        .all::<dyn HarnessCapability>()
        .iter()
        .map(|entry| entry.id())
        .collect();
    assert_eq!(harness_ids, vec!["alpha", "beta"]);

    let storage_kinds: Vec<&str> = registry
        .all::<dyn StorageCapability>()
        .iter()
        .map(|entry| entry.kind())
        .collect();
    assert_eq!(storage_kinds, vec!["sqlite", "memory"]);
    assert!(registry.all::<dyn UnregisteredCapability>().is_empty());
}

#[test]
fn layer_registry_preserves_insertion_order_and_lookup() -> Result<(), DuplicateRegistration<String>>
{
    let mut layer = LayerRegistry::new();
    assert!(layer.is_empty());
    assert_eq!(layer.len(), 0);
    assert!(!layer.contains("second"));
    assert_eq!(layer.get("second"), None);

    layer.register(String::from("zeta"), 10)?;
    layer.register(String::from("alpha"), 20)?;
    layer.register(String::from("middle"), 30)?;

    assert!(!layer.is_empty());
    assert_eq!(layer.len(), 3);
    assert!(layer.contains("alpha"));
    assert_eq!(layer.get("zeta"), Some(&10));
    assert_eq!(layer.get("alpha"), Some(&20));
    assert_eq!(layer.get("middle"), Some(&30));
    assert_eq!(layer.get("missing"), None);

    let keys: Vec<&str> = layer.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["zeta", "alpha", "middle"]);

    let values: Vec<u32> = layer.values().copied().collect();
    assert_eq!(values, vec![10, 20, 30]);

    let pairs: Vec<(&str, u32)> = layer.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    assert_eq!(pairs, vec![("zeta", 10), ("alpha", 20), ("middle", 30)]);

    let borrowed_pairs: Vec<(&str, u32)> = (&layer)
        .into_iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    assert_eq!(borrowed_pairs, pairs);

    let owned_values: Vec<u32> = layer.into_values().collect();
    assert_eq!(owned_values, vec![10, 20, 30]);

    let mut owned_layer = LayerRegistry::new();
    owned_layer.register(String::from("first"), 1_u8)?;
    owned_layer.register(String::from("second"), 2_u8)?;
    let owned_pairs: Vec<(String, u8)> = owned_layer.into_iter().collect();
    assert_eq!(
        owned_pairs,
        vec![(String::from("first"), 1), (String::from("second"), 2)]
    );
    Ok(())
}

#[test]
fn layer_registry_rejects_duplicate_key_without_overwriting()
-> Result<(), DuplicateRegistration<&'static str>> {
    let mut layer = LayerRegistry::new();
    layer.register("claude", 1)?;

    let err = layer.register("claude", 2);
    assert_eq!(err, Err(DuplicateRegistration::new("claude")));
    if let Err(duplicate) = err {
        assert_eq!(duplicate.key(), &"claude");
        assert_eq!(
            duplicate.to_string(),
            "duplicate registration for key 'claude'"
        );
        assert_eq!(duplicate.into_key(), "claude");
    }

    assert_eq!(layer.len(), 1);
    assert_eq!(layer.get("claude"), Some(&1));
    Ok(())
}
