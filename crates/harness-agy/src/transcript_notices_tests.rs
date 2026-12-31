// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use beamshift_agent_protocol::SystemNoticeCategoryWire;
use uuid::Uuid;

use super::{
    CapturedSystemNotice, scan_new_system_notices, snapshot_notice_cursor,
    unwrap_system_message_envelope,
};

struct TempBrain {
    dir: PathBuf,
}

impl TempBrain {
    fn new() -> Result<Self, std::io::Error> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-notices-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn append_log(&self, session_id: &str, file_name: &str, body: &str) -> std::io::Result<()> {
        let logs = self.dir.join(session_id).join(".system_generated/logs");
        fs::create_dir_all(&logs)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(file_name))?;
        file.write_all(body.as_bytes())
    }
}

impl Drop for TempBrain {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.dir.display());
        }
    }
}

#[test]
fn unwraps_outer_envelope_without_corrupting_nested_tag_mentions() {
    let wrapped = concat!(
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n",
        "<SYSTEM_MESSAGE>\n",
        "The following system message was injected by a PreInvocation hook:\n",
        "Literal <SYSTEM_MESSAGE> mention inside notice body.\n",
        "</SYSTEM_MESSAGE>"
    );
    assert_eq!(
        unwrap_system_message_envelope(wrapped),
        Some(
            "The following system message was injected by a PreInvocation hook:\nLiteral <SYSTEM_MESSAGE> mention inside notice body."
        )
    );
    let truncated_boilerplate =
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user...";
    assert_eq!(unwrap_system_message_envelope(truncated_boilerplate), None);
}

#[test]
fn truncated_fallback_filters_internal_mailbox_unwraps_hooks_and_keeps_board_notices_system()
-> Result<(), std::io::Error> {
    let brain = TempBrain::new()?;
    let sid = "sess-notice-truncated-fallback";
    let cursor = snapshot_notice_cursor(Some(&brain.dir), sid);

    let lines = concat!(
        "{\"step_index\":1,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\n[Message] timestamp=2026-12-31T20:37:10Z sender=s/task-1 priority=HIGH content=very long...\",\"truncated_fields\":[\"content\"]}\n",
        "{\"step_index\":2,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 92% used (116.0 of 125.7 GiB)...\",\"truncated_fields\":[\"content\"]}\n",
        "{\"step_index\":3,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nBeamshift board notification:\\n\\nThe host was about to run out of memory, so this VM stopped rustc\\n</SYSTEM_MESSAGE>\"}\n"
    );
    brain.append_log(sid, "transcript.jsonl", lines)?;

    let (_cursor, notices) = scan_new_system_notices(Some(&brain.dir), sid, cursor, true);
    assert_eq!(
        notices,
        vec![
            CapturedSystemNotice {
                step_index: Some(2),
                category: SystemNoticeCategoryWire::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 92% used (116.0 of 125.7 GiB)..."),
            },
            CapturedSystemNotice {
                step_index: Some(3),
                category: SystemNoticeCategoryWire::System,
                source: String::from("PreInvocation hook"),
                content: String::from(
                    "Beamshift board notification:\n\nThe host was about to run out of memory, so this VM stopped rustc"
                ),
            },
        ]
    );
    Ok(())
}

#[test]
fn snapshots_history_captures_new_notices_dedups_by_step_and_skips_internal_mailbox()
-> Result<(), std::io::Error> {
    let brain = TempBrain::new()?;
    let sid = "sess-notice-1";
    let historical = concat!(
        "{\"step_index\":10,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nOver the last 5 minutes, processes in this VM have kept 9.0 cores busy. Look inside the VM.\\n</SYSTEM_MESSAGE>\"}\n",
        "{\"step_index\":11,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"ok\"}\n"
    );
    brain.append_log(sid, "transcript.jsonl", historical)?;
    brain.append_log(sid, "transcript_full.jsonl", historical)?;

    let cursor = snapshot_notice_cursor(Some(&brain.dir), sid);
    assert_eq!(cursor.last_seen_step, Some(11));

    let (cursor, initial) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
    assert!(initial.is_empty());

    let new_lines = concat!(
        "{\"step_index\":12,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\"}\n",
        "{\"step_index\":13,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\n[Message] timestamp=2026-12-31T20:37:10Z sender=s/task-1 priority=HIGH content=done\\n</SYSTEM_MESSAGE>\"}\n",
        "{\"step_index\":14,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 91% used (114.5 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it.\\n</SYSTEM_MESSAGE>\"}\n"
    );
    brain.append_log(sid, "transcript.jsonl", new_lines)?;
    brain.append_log(sid, "transcript_full.jsonl", new_lines)?;

    let (cursor, captured) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
    assert_eq!(
        captured,
        vec![CapturedSystemNotice {
            step_index: Some(14),
            category: SystemNoticeCategoryWire::VmMemory,
            source: String::from("PreInvocation hook"),
            content: String::from(
                "Host memory is 91% used (114.5 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it."
            ),
        }]
    );
    assert_eq!(cursor.last_seen_step, Some(14));

    let (_cursor, replay) = scan_new_system_notices(Some(&brain.dir), sid, cursor, true);
    assert!(replay.is_empty());
    Ok(())
}

#[test]
fn waits_for_full_transcript_when_compact_notice_is_truncated_until_flush()
-> Result<(), std::io::Error> {
    let brain = TempBrain::new()?;
    let sid = "sess-notice-trunc";
    let cursor = snapshot_notice_cursor(Some(&brain.dir), sid);

    let truncated_compact = "{\"step_index\":5,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 92% used (116.0 of 125.7 GiB)...\",\"truncated_fields\":[\"content\"]}\n";
    brain.append_log(sid, "transcript.jsonl", truncated_compact)?;

    let (cursor, live_notices) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
    assert!(live_notices.is_empty());

    let full_line = "{\"step_index\":5,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 92% used (116.0 of 125.7 GiB), shared by every VM on this host.\\n\\nHost Available 9.7G, Used 116.0G, Free 1.2G, PSI 4.5\\n</SYSTEM_MESSAGE>\"}\n";
    brain.append_log(sid, "transcript_full.jsonl", full_line)?;

    let (cursor, resolved) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].step_index, Some(5));
    assert_eq!(resolved[0].category, SystemNoticeCategoryWire::VmMemory);
    assert!(resolved[0].content.contains("PSI 4.5"));

    let (_cursor, after_flush) = scan_new_system_notices(Some(&brain.dir), sid, cursor, true);
    assert!(after_flush.is_empty());
    Ok(())
}
