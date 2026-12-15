// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod registry_generated {
    include!(concat!(env!("OUT_DIR"), "/registry_generated.rs"));
}

use beamshift_harness::{HarnessLayer, HarnessLayerError};

pub fn load_harness_layer() -> Result<HarnessLayer, HarnessLayerError> {
    let registry = registry_generated::register_all();
    HarnessLayer::from_registry(&registry)
}

#[cfg(test)]
mod tests {
    use beamshift_harness::HarnessLayerError;

    use super::load_harness_layer;

    #[test]
    fn loads_non_empty_sorted_harness_layer() -> Result<(), HarnessLayerError> {
        let layer = load_harness_layer()?;
        assert!(!layer.is_empty());
        let orders: Vec<u16> = layer
            .descriptors()
            .iter()
            .map(|desc| desc.sort_order)
            .collect();
        let mut sorted = orders.clone();
        sorted.sort_unstable();
        assert_eq!(orders, sorted);
        Ok(())
    }
}
