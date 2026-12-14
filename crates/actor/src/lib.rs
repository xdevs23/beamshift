// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod actor;
mod latest;
mod lock;

pub use actor::{
    Actor, ActorContext, ActorError, ActorHandle, ActorJoinError, ActorRunner, Control,
    PressureLevel, Reply, WeakActorHandle, spawn_actor, spawn_actor_with_pressure,
};
pub use latest::Latest;
pub use lock::{lock_unpoison, with_locked};

#[cfg(test)]
mod tests;
