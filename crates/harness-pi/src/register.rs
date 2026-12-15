// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_harness::HarnessDriver;
use beamshift_registry::Registry;

use crate::PiDriver;

pub fn register(registry: &mut Registry) {
    registry.push::<dyn HarnessDriver>(Arc::new(PiDriver::new()));
}
