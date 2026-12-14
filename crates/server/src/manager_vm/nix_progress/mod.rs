// SPDX-License-Identifier: AGPL-3.0-only

mod progress;
mod wire;

use std::collections::{BTreeMap, VecDeque};

use beamshift_contracts::ManagerNixProgressDto;

use progress::{
    ActiveBuild, MIB, ProgressCounts, ProgressSnapshot, TransferCounts, compute_progress_bps,
    sum_progress_counts,
};
use wire::{
    NixActivityType, NixField, NixLogEvent, NixResultType, extract_store_drv_name,
    strip_ansi_and_controls,
};

const NIX_JSON_PREFIX: &str = "@nix ";
const NIX_MSG_MAX_LOG_LEVEL: u32 = 3;
const MAX_LINE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NixProgressUpdate {
    pub(super) nix: ManagerNixProgressDto,
    pub(super) progress_bps: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NixEmitKey {
    builds_done: u64,
    builds_expected: u64,
    copies_done: u64,
    copies_expected: u64,
    download_mib: u64,
    download_expected_mib: u64,
    download_complete: bool,
    active_derivation: Option<String>,
    active_phase: Option<String>,
    querying: bool,
    fetching: bool,
    progress_pct: u16,
}

impl NixEmitKey {
    fn from_update(update: &NixProgressUpdate) -> Self {
        let nix = &update.nix;
        Self {
            builds_done: nix.builds_done,
            builds_expected: nix.builds_expected,
            copies_done: nix.copies_done,
            copies_expected: nix.copies_expected,
            download_mib: nix.download_done_bytes / MIB,
            download_expected_mib: nix.download_expected_bytes / MIB,
            download_complete: nix.download_expected_bytes > 0
                && nix.download_done_bytes >= nix.download_expected_bytes,
            active_derivation: nix.active_derivation.clone(),
            active_phase: nix.active_phase.clone(),
            querying: nix.querying,
            fetching: nix.fetching,
            progress_pct: update.progress_bps / 100,
        }
    }
}

pub(super) struct NixProgressTracker {
    activity_types: BTreeMap<u64, NixActivityType>,
    builds_by_id: BTreeMap<u64, ProgressCounts>,
    copies_by_id: BTreeMap<u64, ProgressCounts>,
    active_transfers: BTreeMap<u64, TransferCounts>,
    completed_dl_bytes: u64,
    expected_dl_by_id: BTreeMap<u64, u64>,
    active_builds: BTreeMap<u64, ActiveBuild>,
    saw_realise: bool,
    querying_paths_count: usize,
    queries_completed: u64,
    fetching_trees_count: usize,
    fetches_completed: u64,
    active_substitutes_count: usize,
    max_progress_bps: u16,
    last_emitted_key: Option<NixEmitKey>,
    line_buf: Vec<u8>,
    discarding_long_line: bool,
    stderr_tail: VecDeque<String>,
    stderr_tail_bytes: usize,
    max_tail_bytes: usize,
}

impl NixProgressTracker {
    #[must_use]
    pub(super) fn new(max_tail_bytes: usize) -> Self {
        Self {
            activity_types: BTreeMap::new(),
            builds_by_id: BTreeMap::new(),
            copies_by_id: BTreeMap::new(),
            active_transfers: BTreeMap::new(),
            completed_dl_bytes: 0,
            expected_dl_by_id: BTreeMap::new(),
            active_builds: BTreeMap::new(),
            saw_realise: false,
            querying_paths_count: 0,
            queries_completed: 0,
            fetching_trees_count: 0,
            fetches_completed: 0,
            active_substitutes_count: 0,
            max_progress_bps: 0,
            last_emitted_key: None,
            line_buf: Vec::new(),
            discarding_long_line: false,
            stderr_tail: VecDeque::new(),
            stderr_tail_bytes: 0,
            max_tail_bytes,
        }
    }

    pub(super) fn feed_bytes(&mut self, bytes: &[u8]) -> Option<NixProgressUpdate> {
        let mut state_changed = false;
        for &byte in bytes {
            if byte == b'\n' || byte == b'\r' {
                if self.discarding_long_line {
                    self.discarding_long_line = false;
                    self.line_buf.clear();
                } else if !self.line_buf.is_empty() {
                    let raw = std::mem::take(&mut self.line_buf);
                    let line = String::from_utf8_lossy(&raw);
                    if self.feed_line(&line) {
                        state_changed = true;
                    }
                }
            } else if !self.discarding_long_line {
                if self.line_buf.len() < MAX_LINE_BYTES {
                    self.line_buf.push(byte);
                } else {
                    self.line_buf.clear();
                    self.discarding_long_line = true;
                }
            }
        }
        if !state_changed {
            return None;
        }
        self.next_progress_update()
    }

    pub(super) fn finish(mut self) -> String {
        if !self.discarding_long_line && !self.line_buf.is_empty() {
            let raw = std::mem::take(&mut self.line_buf);
            let line = String::from_utf8_lossy(&raw);
            self.capture_error_line(&line);
        }
        let mut out = String::with_capacity(self.stderr_tail_bytes);
        for (idx, line) in self.stderr_tail.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        out
    }

    fn next_progress_update(&mut self) -> Option<NixProgressUpdate> {
        let snapshot = self.snapshot();
        let progress_bps = compute_progress_bps(&snapshot, self.max_progress_bps);
        let active_build = snapshot.active_builds.values().next_back();
        let nix = ManagerNixProgressDto {
            builds_done: snapshot.builds.done.min(snapshot.builds.expected),
            builds_expected: snapshot.builds.expected,
            copies_done: snapshot.copies.done.min(snapshot.copies.expected),
            copies_expected: snapshot.copies.expected,
            download_done_bytes: if snapshot.downloads.expected > 0 {
                snapshot.downloads.done.min(snapshot.downloads.expected)
            } else {
                snapshot.downloads.done
            },
            download_expected_bytes: snapshot.downloads.expected,
            active_derivation: active_build.map(|build| build.drv_name.clone()),
            active_phase: active_build.and_then(|build| build.phase.clone()),
            querying: snapshot.querying_paths_count > 0,
            fetching: snapshot.fetching_trees_count > 0,
        };
        self.max_progress_bps = progress_bps;
        let update = NixProgressUpdate { nix, progress_bps };
        let key = NixEmitKey::from_update(&update);
        if self.last_emitted_key.as_ref() == Some(&key) {
            return None;
        }
        self.last_emitted_key = Some(key);
        Some(update)
    }

    fn snapshot(&self) -> ProgressSnapshot<'_> {
        ProgressSnapshot {
            builds: sum_progress_counts(self.builds_by_id.values()),
            copies: sum_progress_counts(self.copies_by_id.values()),
            downloads: self.download_totals(),
            active_builds: &self.active_builds,
            querying_paths_count: self.querying_paths_count,
            queries_completed: self.queries_completed,
            fetching_trees_count: self.fetching_trees_count,
            fetches_completed: self.fetches_completed,
            active_substitutes_count: self.active_substitutes_count,
            saw_realise: self.saw_realise,
        }
    }

    fn feed_line(&mut self, raw_line: &str) -> bool {
        if let Some(json_payload) = raw_line.strip_prefix(NIX_JSON_PREFIX) {
            let Ok(event) = serde_json::from_str::<NixLogEvent>(json_payload) else {
                return false;
            };
            return self.apply_event(event);
        }
        self.append_sanitized_text(raw_line);
        false
    }

    fn capture_error_line(&mut self, raw_line: &str) {
        if let Some(json_payload) = raw_line.strip_prefix(NIX_JSON_PREFIX) {
            if let Ok(NixLogEvent::Msg { level, msg }) =
                serde_json::from_str::<NixLogEvent>(json_payload)
                && level <= NIX_MSG_MAX_LOG_LEVEL
            {
                self.append_sanitized_text(&msg);
            }
            return;
        }
        self.append_sanitized_text(raw_line);
    }

    fn apply_event(&mut self, event: NixLogEvent) -> bool {
        match event {
            NixLogEvent::Start {
                id,
                activity_type,
                text,
                fields,
            } => self.handle_start(id, NixActivityType::from_id(activity_type), &text, &fields),
            NixLogEvent::Stop { id } => self.handle_stop(id),
            NixLogEvent::Result {
                id,
                result_type,
                fields,
            } => self.handle_result(id, NixResultType::from_id(result_type), &fields),
            NixLogEvent::Msg { level, msg } => {
                if level <= NIX_MSG_MAX_LOG_LEVEL {
                    self.append_sanitized_text(&msg);
                }
                false
            }
            NixLogEvent::Unknown => false,
        }
    }

    fn handle_start(
        &mut self,
        id: u64,
        kind: NixActivityType,
        text: &str,
        fields: &[NixField],
    ) -> bool {
        let prev = self.activity_types.insert(id, kind);
        let replaced_different = prev != Some(kind);
        match kind {
            NixActivityType::Realise => {
                let first_realise = !self.saw_realise;
                self.saw_realise = true;
                first_realise || replaced_different
            }
            NixActivityType::Build => {
                let drv_name = fields
                    .first()
                    .and_then(NixField::as_str)
                    .and_then(extract_store_drv_name)
                    .or_else(|| extract_store_drv_name(text))
                    .unwrap_or_else(|| String::from("derivation"));
                let next = ActiveBuild {
                    drv_name,
                    phase: None,
                };
                self.active_builds.insert(id, next).is_none() || replaced_different
            }
            NixActivityType::FileTransfer => {
                self.active_transfers
                    .insert(id, TransferCounts::default())
                    .is_none()
                    || replaced_different
            }
            NixActivityType::QueryPathInfo => {
                self.querying_paths_count = self.querying_paths_count.saturating_add(1);
                true
            }
            NixActivityType::FetchTree => {
                self.fetching_trees_count = self.fetching_trees_count.saturating_add(1);
                true
            }
            NixActivityType::CopyPath | NixActivityType::Substitute => {
                self.active_substitutes_count = self.active_substitutes_count.saturating_add(1);
                true
            }
            NixActivityType::CopyPaths | NixActivityType::Builds | NixActivityType::Other => {
                replaced_different
            }
        }
    }

    fn handle_stop(&mut self, id: u64) -> bool {
        let Some(kind) = self.activity_types.remove(&id) else {
            return false;
        };
        match kind {
            NixActivityType::Realise | NixActivityType::Other => false,
            NixActivityType::Build => self.active_builds.remove(&id).is_some(),
            NixActivityType::FileTransfer => {
                if let Some(transfer) = self.active_transfers.remove(&id) {
                    self.completed_dl_bytes = self.completed_dl_bytes.saturating_add(transfer.done);
                    return true;
                }
                false
            }
            NixActivityType::Builds => {
                if let Some(entry) = self.builds_by_id.get_mut(&id) {
                    entry.running = 0;
                    return true;
                }
                false
            }
            NixActivityType::CopyPaths => {
                if let Some(entry) = self.copies_by_id.get_mut(&id) {
                    entry.running = 0;
                    return true;
                }
                false
            }
            NixActivityType::QueryPathInfo => {
                self.querying_paths_count = self.querying_paths_count.saturating_sub(1);
                self.queries_completed = self.queries_completed.saturating_add(1);
                true
            }
            NixActivityType::FetchTree => {
                self.fetching_trees_count = self.fetching_trees_count.saturating_sub(1);
                self.fetches_completed = self.fetches_completed.saturating_add(1);
                true
            }
            NixActivityType::CopyPath | NixActivityType::Substitute => {
                self.active_substitutes_count = self.active_substitutes_count.saturating_sub(1);
                true
            }
        }
    }

    fn handle_result(&mut self, id: u64, kind: NixResultType, fields: &[NixField]) -> bool {
        match kind {
            NixResultType::SetPhase => {
                let Some(phase_name) = fields.first().and_then(NixField::as_str) else {
                    return false;
                };
                let trimmed = phase_name.trim();
                let next_phase = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                if let Some(build) = self.active_builds.get_mut(&id)
                    && build.phase != next_phase
                {
                    build.phase = next_phase;
                    return true;
                }
                false
            }
            NixResultType::Progress => self.handle_progress_result(id, fields),
            NixResultType::SetExpected => {
                let Some(raw_type) = fields.first().and_then(NixField::as_u64) else {
                    return false;
                };
                let Some(expected) = fields.get(1).and_then(NixField::as_u64) else {
                    return false;
                };
                let Ok(type_id) = u32::try_from(raw_type) else {
                    return false;
                };
                if NixActivityType::from_id(type_id) == NixActivityType::FileTransfer {
                    return self.expected_dl_by_id.insert(id, expected) != Some(expected);
                }
                false
            }
            NixResultType::Other => false,
        }
    }

    fn handle_progress_result(&mut self, id: u64, fields: &[NixField]) -> bool {
        let Some(done) = fields.first().and_then(NixField::as_u64) else {
            return false;
        };
        let Some(expected) = fields.get(1).and_then(NixField::as_u64) else {
            return false;
        };
        let running = fields.get(2).and_then(NixField::as_u64).unwrap_or(0);
        match self.activity_types.get(&id).copied() {
            Some(NixActivityType::Builds) => {
                let next = ProgressCounts {
                    done,
                    expected,
                    running,
                };
                self.builds_by_id.insert(id, next) != Some(next)
            }
            Some(NixActivityType::CopyPaths) => {
                let next = ProgressCounts {
                    done,
                    expected,
                    running,
                };
                self.copies_by_id.insert(id, next) != Some(next)
            }
            Some(NixActivityType::FileTransfer) => {
                let next = TransferCounts { done, expected };
                self.active_transfers.insert(id, next) != Some(next)
            }
            _ => false,
        }
    }

    fn download_totals(&self) -> TransferCounts {
        let active_done: u64 = self
            .active_transfers
            .values()
            .fold(0_u64, |acc, item| acc.saturating_add(item.done));
        let active_expected: u64 = self.active_transfers.values().fold(0_u64, |acc, item| {
            acc.saturating_add(item.expected.max(item.done))
        });
        let declared_expected: u64 = self
            .expected_dl_by_id
            .values()
            .fold(0_u64, |acc, &val| acc.saturating_add(val));
        let done = self.completed_dl_bytes.saturating_add(active_done);
        let sum_active = self.completed_dl_bytes.saturating_add(active_expected);
        let expected = declared_expected.max(sum_active);
        TransferCounts {
            done,
            expected: if expected > 0 { expected.max(done) } else { 0 },
        }
    }

    fn append_sanitized_text(&mut self, text: &str) {
        for sub_line in text.split(['\n', '\r']) {
            let cleaned = strip_ansi_and_controls(sub_line);
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                self.append_tail_line(trimmed);
            }
        }
    }

    fn append_tail_line(&mut self, line: &str) {
        if self.max_tail_bytes == 0 || line.is_empty() {
            return;
        }
        let entry = truncate_utf8_tail(line, self.max_tail_bytes);
        let separator = usize::from(!self.stderr_tail.is_empty());
        self.stderr_tail_bytes = self
            .stderr_tail_bytes
            .saturating_add(separator)
            .saturating_add(entry.len());
        self.stderr_tail.push_back(entry);
        while self.stderr_tail_bytes > self.max_tail_bytes
            && self.stderr_tail.len() > 1
            && let Some(removed) = self.stderr_tail.pop_front()
        {
            self.stderr_tail_bytes = self
                .stderr_tail_bytes
                .saturating_sub(removed.len().saturating_add(1));
        }
    }
}

fn truncate_utf8_tail(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let mut start = line.len().saturating_sub(max_bytes);
    while start < line.len() && !line.is_char_boundary(start) {
        start += 1;
    }
    line[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerNixProgressDto;

    use super::progress::MIB;
    use super::wire::{extract_store_drv_name, strip_ansi_and_controls};
    use super::{MAX_LINE_BYTES, NixProgressTracker, NixProgressUpdate};

    #[test]
    fn extracts_derivation_name_from_store_paths() {
        assert_eq!(
            extract_store_drv_name("/nix/store/0123456789abcdefghijklmnpqrstuvw-beamshift-vm.drv")
                .as_deref(),
            Some("beamshift-vm")
        );
        assert_eq!(
            extract_store_drv_name(
                "building '/nix/store/0123456789abcdefghijklmnpqrstuvw-beamshift-agentd-0.1.0.drv'"
            )
            .as_deref(),
            Some("beamshift-agentd-0.1.0")
        );
        assert_eq!(
            extract_store_drv_name("plain text without store path"),
            None
        );
    }

    #[test]
    fn strips_ansi_and_control_sequences() {
        assert_eq!(
            strip_ansi_and_controls("\x1b[31;1merror:\x1b[0m flake evaluation failed"),
            "error: flake evaluation failed"
        );
        assert_eq!(
            strip_ansi_and_controls("\u{009b}33mwarning:\u{009b}0m c1 csi"),
            "warning: c1 csi"
        );
        assert_eq!(
            strip_ansi_and_controls(
                "prefix \x1b]8;;https://example.com\x07link\x1b]8;;\x1b\\ suffix"
            ),
            "prefix link suffix"
        );
        assert_eq!(
            strip_ansi_and_controls("\x1b(B\x1b)0charset\x00\x07\x08\tindented\x7f"),
            "charset indented"
        );
    }

    #[test]
    fn tracks_query_and_fetch_stages() {
        let mut tracker = NixProgressTracker::new(4096);
        let fetch = tracker.feed_bytes(
            b"@nix {\"action\":\"start\",\"id\":1,\"type\":112,\"text\":\"fetching tree\"}\n",
        );
        assert!(matches!(
            fetch,
            Some(NixProgressUpdate { ref nix, progress_bps })
                if nix.fetching && !nix.querying && progress_bps >= 400
        ));

        let query = tracker.feed_bytes(
            b"@nix {\"action\":\"stop\",\"id\":1}\n@nix {\"action\":\"start\",\"id\":2,\"type\":109,\"text\":\"querying\"}\n",
        );
        assert!(matches!(
            query,
            Some(NixProgressUpdate { ref nix, progress_bps })
                if !nix.fetching && nix.querying && progress_bps >= 800
        ));
    }

    #[test]
    fn tracks_copy_download_and_multi_build_progress_monotonically() {
        let mut tracker = NixProgressTracker::new(4096);
        let expected_bytes = 48 * MIB;
        let done_bytes = (142 * MIB) / 10;

        let line1 = format!(
            "@nix {{\"action\":\"start\",\"id\":1,\"type\":102}}\n\
             @nix {{\"action\":\"start\",\"id\":2,\"type\":103}}\n\
             @nix {{\"action\":\"result\",\"id\":2,\"type\":106,\"fields\":[101,{expected_bytes}]}}\n\
             @nix {{\"action\":\"result\",\"id\":2,\"type\":105,\"fields\":[3,12,2,0]}}\n\
             @nix {{\"action\":\"start\",\"id\":3,\"type\":101}}\n\
             @nix {{\"action\":\"result\",\"id\":3,\"type\":105,\"fields\":[{done_bytes},{done_bytes},1,0]}}\n"
        );
        let update1 = tracker.feed_bytes(line1.as_bytes());
        assert_eq!(
            update1.as_ref().map(|item| &item.nix),
            Some(&ManagerNixProgressDto {
                builds_done: 0,
                builds_expected: 0,
                copies_done: 3,
                copies_expected: 12,
                download_done_bytes: done_bytes,
                download_expected_bytes: expected_bytes,
                active_derivation: None,
                active_phase: None,
                querying: false,
                fetching: false,
            })
        );
        let bps1 = update1.map_or(0, |item| item.progress_bps);
        assert!(bps1 > 1_500);

        let line2 = concat!(
            "@nix {\"action\":\"start\",\"id\":4,\"type\":104}\n",
            "@nix {\"action\":\"result\",\"id\":4,\"type\":105,\"fields\":[2,5,1,0]}\n",
            "@nix {\"action\":\"start\",\"id\":5,\"type\":105,\"fields\":[\"/nix/store/0123456789abcdefghijklmnpqrstuvw-beamshift-vm.drv\"]}\n",
            "@nix {\"action\":\"result\",\"id\":5,\"type\":104,\"fields\":[\"buildPhase\"]}\n"
        );
        let update2 = tracker.feed_bytes(line2.as_bytes());
        assert_eq!(
            update2.as_ref().map(|item| &item.nix),
            Some(&ManagerNixProgressDto {
                builds_done: 2,
                builds_expected: 5,
                copies_done: 3,
                copies_expected: 12,
                download_done_bytes: done_bytes,
                download_expected_bytes: expected_bytes,
                active_derivation: Some(String::from("beamshift-vm")),
                active_phase: Some(String::from("buildPhase")),
                querying: false,
                fetching: false,
            })
        );
        let bps2 = update2.map_or(0, |item| item.progress_bps);
        assert!(bps2 >= bps1);
    }

    #[test]
    fn continues_tracking_after_sub_realise_and_plain_stderr_lines() {
        let mut tracker = NixProgressTracker::new(4096);
        let sub_realise = tracker.feed_bytes(
            b"@nix {\"action\":\"start\",\"id\":1,\"type\":102}\n@nix {\"action\":\"stop\",\"id\":1}\n",
        );
        assert!(sub_realise.is_some());

        assert_eq!(
            tracker.feed_bytes(b"warning: Git tree '/repo' is dirty\n"),
            None
        );

        let later_build = tracker.feed_bytes(
            concat!(
                "@nix {\"action\":\"start\",\"id\":2,\"type\":104}\n",
                "@nix {\"action\":\"result\",\"id\":2,\"type\":105,\"fields\":[1,4,1,0]}\n",
                "@nix {\"action\":\"start\",\"id\":3,\"type\":105,\"fields\":[\"/nix/store/0123456789abcdefghijklmnpqrstuvw-microvm-rootfs.drv\"]}\n"
            )
            .as_bytes(),
        );
        assert!(matches!(
            later_build,
            Some(NixProgressUpdate { ref nix, .. })
                if nix.builds_done == 1
                    && nix.builds_expected == 4
                    && nix.active_derivation.as_deref() == Some("microvm-rootfs")
        ));
        assert_eq!(tracker.finish(), "warning: Git tree '/repo' is dirty");
    }

    #[test]
    fn caps_unbounded_stderr_lines_and_recovers_after_newline() {
        let mut tracker = NixProgressTracker::new(4096);
        let oversized = vec![b'x'; MAX_LINE_BYTES + 2048];
        assert_eq!(tracker.feed_bytes(&oversized), None);
        assert_eq!(tracker.feed_bytes(b"still-too-long\n"), None);

        let recovered = tracker.feed_bytes(
            b"@nix {\"action\":\"start\",\"id\":9,\"type\":109,\"text\":\"querying\"}\n",
        );
        assert!(matches!(
            recovered,
            Some(NixProgressUpdate { ref nix, .. }) if nix.querying
        ));
        assert_eq!(tracker.finish(), "");
    }

    #[test]
    fn preserves_valid_utf8_when_truncating_stderr_tail() {
        let mut tracker = NixProgressTracker::new(10);
        assert_eq!(
            tracker.feed_bytes("first line\n\u{1f680}\u{1f680}\u{1f680}\u{1f680}\n".as_bytes()),
            None
        );
        let tail = tracker.finish();
        assert_eq!(tail, "\u{1f680}\u{1f680}");
        assert!(tail.len() <= 10);
    }

    #[test]
    fn rejects_nix_events_missing_required_type_or_level() {
        let mut tracker = NixProgressTracker::new(4096);
        let malformed = concat!(
            "@nix {\"action\":\"start\",\"id\":1}\n",
            "@nix {\"action\":\"result\",\"id\":1,\"fields\":[1,2]}\n",
            "@nix {\"action\":\"msg\",\"msg\":\"should be rejected\"}\n"
        );
        assert_eq!(tracker.feed_bytes(malformed.as_bytes()), None);
        assert_eq!(tracker.finish(), "");
    }

    #[test]
    fn buffers_partial_chunks_and_ignores_malformed_nix_lines() {
        let mut tracker = NixProgressTracker::new(4096);
        assert_eq!(
            tracker.feed_bytes(
                b"@nix {\"action\":\"start\",\"id\":1,\"type\":104}\n@nix {not-json}\n"
            ),
            Some(NixProgressUpdate {
                nix: ManagerNixProgressDto::default(),
                progress_bps: 0,
            })
        );
        assert_eq!(
            tracker.feed_bytes(b"@nix {\"action\":\"result\",\"id\":1,\"ty"),
            None
        );
        let resumed = tracker.feed_bytes(
            b"pe\":105,\"fields\":[1,3,1,0]}\n@nix {\"action\":\"start\",\"id\":2,\"type\":105,\"fields\":[\"/nix/store/0123456789abcdefghijklmnpqrstuvw-beamshift-agentd.drv\"]}\n",
        );
        assert!(matches!(
            resumed,
            Some(NixProgressUpdate { ref nix, .. })
                if nix.builds_done == 1
                    && nix.builds_expected == 3
                    && nix.active_derivation.as_deref() == Some("beamshift-agentd")
        ));
    }

    #[test]
    fn extracts_ansi_stripped_error_messages_into_clean_stderr_tail() {
        let mut tracker = NixProgressTracker::new(4096);
        let input = concat!(
            "@nix {\"action\":\"start\",\"id\":1,\"type\":102}\n",
            "@nix {\"action\":\"msg\",\"level\":0,\"msg\":\"\\u001b[31;1merror:\\u001b[0m attribute 'multi' missing\\n  at flake.nix:12\"}\n",
            "launcher fatal line"
        );
        assert!(tracker.feed_bytes(input.as_bytes()).is_some());
        assert_eq!(
            tracker.finish(),
            "error: attribute 'multi' missing\nat flake.nix:12\nlauncher fatal line"
        );
    }
}
