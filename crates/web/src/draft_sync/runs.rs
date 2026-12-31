// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftSyncTone {
    Synced,
    Unsynced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSyncRun {
    pub tone: DraftSyncTone,
    pub text: String,
}

#[must_use]
pub fn compute_draft_sync_runs(synced: &str, local: &str) -> Vec<DraftSyncRun> {
    if local.is_empty() {
        return Vec::new();
    }
    if synced == local {
        return vec![DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local.to_owned(),
        }];
    }

    let mut prefix_bytes = 0_usize;
    for (s_ch, l_ch) in synced.chars().zip(local.chars()) {
        if s_ch != l_ch {
            break;
        }
        prefix_bytes += l_ch.len_utf8();
    }

    let synced_rem = &synced[prefix_bytes..];
    let local_rem = &local[prefix_bytes..];

    let mut suffix_bytes = 0_usize;
    for (s_ch, l_ch) in synced_rem.chars().rev().zip(local_rem.chars().rev()) {
        if s_ch != l_ch {
            break;
        }
        suffix_bytes += l_ch.len_utf8();
    }

    let mid_end = local.len().saturating_sub(suffix_bytes);
    if prefix_bytes >= mid_end {
        return vec![DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local.to_owned(),
        }];
    }

    let mut runs = Vec::with_capacity(3);
    if prefix_bytes > 0 {
        runs.push(DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local[..prefix_bytes].to_owned(),
        });
    }
    runs.push(DraftSyncRun {
        tone: DraftSyncTone::Unsynced,
        text: local[prefix_bytes..mid_end].to_owned(),
    });
    if mid_end < local.len() {
        runs.push(DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local[mid_end..].to_owned(),
        });
    }
    runs
}

#[must_use]
pub fn has_unsynced_text(synced: &str, local: &str) -> bool {
    compute_draft_sync_runs(synced, local)
        .iter()
        .any(|run| run.tone == DraftSyncTone::Unsynced)
}

#[must_use]
pub fn should_render_body_mirror(is_composing: bool, synced: &str, local: &str) -> bool {
    !is_composing && has_unsynced_text(synced, local)
}

#[must_use]
pub fn reconcile_dictation_with_unsent_local(base: &str, local: &str, server: &str) -> String {
    if local == base || local == server {
        return server.to_owned();
    }
    let (s_start, s_end, s_ins) = single_edit_span(base, server);
    let (l_start, l_end, l_ins) = single_edit_span(base, local);
    if s_start == s_end {
        let insert_at = if s_start <= l_start {
            s_start
        } else if s_start >= l_end {
            s_start
                .saturating_sub(l_end.saturating_sub(l_start))
                .saturating_add(l_ins.len())
        } else {
            l_start.saturating_add(l_ins.len())
        };
        let clamped = clamp_char_boundary(local, insert_at);
        let mut merged = String::with_capacity(local.len() + s_ins.len());
        merged.push_str(&local[..clamped]);
        merged.push_str(s_ins);
        merged.push_str(&local[clamped..]);
        return merged;
    }
    local.to_owned()
}

fn single_edit_span<'a>(before: &str, after: &'a str) -> (usize, usize, &'a str) {
    let mut prefix = 0_usize;
    for (b_ch, a_ch) in before.chars().zip(after.chars()) {
        if b_ch != a_ch {
            break;
        }
        prefix += b_ch.len_utf8();
    }
    let before_rem = &before[prefix..];
    let after_rem = &after[prefix..];
    let mut suffix = 0_usize;
    for (b_ch, a_ch) in before_rem.chars().rev().zip(after_rem.chars().rev()) {
        if b_ch != a_ch {
            break;
        }
        suffix += b_ch.len_utf8();
    }
    let before_end = before.len().saturating_sub(suffix);
    let after_end = after.len().saturating_sub(suffix);
    (prefix, before_end, &after[prefix..after_end])
}

fn clamp_char_boundary(text: &str, index: usize) -> usize {
    let mut pos = index.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}
