// SPDX-License-Identifier: AGPL-3.0-only

pub mod chat_attachment_bento;
pub mod chat_scroll_autoload;
pub mod imported_chat_spine;
pub mod mobile_surfaces;
pub mod settings_title_generation;
pub mod shell;
pub mod supervision_stage;

use std::future::Future;
use std::pin::Pin;

use crate::error::HarnessResult;
use crate::receipt::VariantConfig;
use crate::runner::SceneRunContext;
use crate::server::FixtureSet;

pub type SceneFuture<'a> = Pin<Box<dyn Future<Output = HarnessResult<()>> + 'a>>;

pub struct SceneDefinition {
    pub name: &'static str,
    pub purpose: &'static str,
    pub projection_version: u32,
    pub source_files: &'static [&'static str],
    pub variants: fn() -> Vec<VariantConfig>,
    pub fixtures: fn(&VariantConfig) -> HarnessResult<FixtureSet>,
    pub run: for<'a, 'b> fn(&'b mut SceneRunContext<'a>) -> SceneFuture<'b>,
}

pub const ALL_SCENES: &[SceneDefinition] = &[
    settings_title_generation::SCENE,
    chat_attachment_bento::SCENE,
    chat_scroll_autoload::SCENE,
    imported_chat_spine::SCENE,
    mobile_surfaces::SCENE,
    supervision_stage::SCENE,
];

pub fn find_scene(name: &str) -> Option<&'static SceneDefinition> {
    ALL_SCENES.iter().find(|s| s.name == name)
}
