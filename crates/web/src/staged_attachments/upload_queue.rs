// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;

#[derive(Debug, Default)]
pub(super) struct UploadQueue {
    active_upload: Option<u64>,
    waiting: VecDeque<u64>,
}

impl UploadQueue {
    pub(super) fn push_back(&mut self, local_id: u64) {
        self.release(local_id);
        self.waiting.push_back(local_id);
    }

    pub(super) fn push_front(&mut self, local_id: u64) {
        self.release(local_id);
        self.waiting.push_front(local_id);
    }

    pub(super) fn release(&mut self, local_id: u64) {
        if self.active_upload == Some(local_id) {
            self.active_upload = None;
        }
        self.waiting.retain(|waiting_id| *waiting_id != local_id);
    }

    pub(super) fn activate_next(&mut self) -> Option<u64> {
        if self.active_upload.is_some() {
            return None;
        }
        self.active_upload = self.waiting.pop_front();
        self.active_upload
    }
}
