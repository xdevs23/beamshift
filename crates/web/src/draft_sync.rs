// SPDX-License-Identifier: AGPL-3.0-only

mod background;
mod controller;
mod live_remote;
mod live_save;
pub(crate) mod machine;
mod machine_types;
mod model;
mod runs;
mod send_clear;
mod textarea;
mod transport;
mod unload;

#[cfg(test)]
mod machine_tests;
#[cfg(test)]
mod runs_tests;
#[cfg(test)]
mod send_clear_tests;

pub use background::{
    delete_server_draft_bg, merge_and_persist_server_draft_bg,
    merge_source_into_target_server_draft_bg, persist_server_draft_bg,
};
pub use controller::DraftSyncController;
pub use model::{
    BoardTaskDraftField, DraftSnapshot, DraftSyncTarget, DraftToastCtx, DraftsRevs,
    chat_draft_target_id, dtos_to_quotes, quotes_to_dtos,
};
pub use runs::should_render_body_mirror;
pub use send_clear::{SendClearOutcome, SendClearToken};
pub use textarea::{DraftSyncMirror, SyncedTextarea, draft_sync_textarea_class};
pub use transport::install_draft_socket;
pub use unload::{flush_all_dirty_keepalive, install_unload_flush_listeners};
