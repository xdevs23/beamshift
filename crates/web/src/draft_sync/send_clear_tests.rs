// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    DraftScopeKindWire, PutServerDraftResponse, ServerDraftConflictResponse, ServerDraftDto,
};

use super::machine::DraftSyncMachine;
use super::machine_types::{
    ConflictResolution, DRAFT_DEBOUNCE_MS, DraftScheduleAction, RemoteDraftOutcome, SaveAckOutcome,
    SaveTicket,
};
use super::model::{DraftSnapshot, DraftSyncTarget};
use super::send_clear::{SendClearFollowUp, SendClearOutcome, SendClearToken};
use crate::api::PutServerDraftOutcome;

fn snap(body: &str) -> DraftSnapshot {
    DraftSnapshot {
        body: body.to_owned(),
        ..DraftSnapshot::default()
    }
}

fn chat_target(target_id: &str) -> DraftSyncTarget {
    DraftSyncTarget::new("proj-1", DraftScopeKindWire::ManagerChat, target_id)
}

fn synced_machine(body: &str, revision: i64) -> DraftSyncMachine {
    let mut machine = DraftSyncMachine::new();
    let (_, op_gen) = machine.switch_target(Some(chat_target("a")));
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap(body)), Some(revision)),
        RemoteDraftOutcome::Applied
    );
    machine
}

fn begin_send(machine: &mut DraftSyncMachine) -> Result<SendClearToken, &'static str> {
    machine.begin_send_clear().ok_or("send has no draft target")
}

fn start_put(machine: &mut DraftSyncMachine, body: &str) -> Result<SaveTicket, &'static str> {
    assert_eq!(
        machine.record_local_edit(snap(body), 0),
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
    );
    let op_gen = machine.op_gen();
    machine
        .on_timer_fired(op_gen)
        .ok_or("timer should emit save ticket")
}

fn conflict_with(body: &str, revision: i64) -> PutServerDraftOutcome {
    PutServerDraftOutcome::Conflict(ServerDraftConflictResponse {
        code: String::from("draft_revision_conflict"),
        message: String::from("Draft revision conflict."),
        draft: Some(ServerDraftDto {
            project_id: Some(String::from("proj-1")),
            scope_kind: DraftScopeKindWire::ManagerChat,
            target_id: String::from("a"),
            body: body.to_owned(),
            title: None,
            attachment_ids: Vec::new(),
            attachments: Vec::new(),
            quotes: Vec::new(),
            revision,
            updated_at: 0,
            updated_by_link_id: None,
        }),
        revision: Some(revision),
    })
}

fn saved_at(revision: i64) -> PutServerDraftOutcome {
    PutServerDraftOutcome::Saved(PutServerDraftResponse {
        draft: None,
        revision: Some(revision),
    })
}

const UNCONFIRMED: SendClearOutcome = SendClearOutcome::Sent {
    cleared_revision: None,
};

const fn cleared_at(revision: i64) -> SendClearOutcome {
    SendClearOutcome::Sent {
        cleared_revision: Some(revision),
    }
}

#[test]
fn fetch_racing_confirmed_send_clear_never_repastes_acknowledged_draft() -> Result<(), &'static str>
{
    let mut machine = synced_machine("ship", 4);
    let ticket = start_put(&mut machine, "ship it")?;
    assert_eq!(
        machine.on_save_ack(ticket.op_gen, ticket.save_gen, Some(5)),
        SaveAckOutcome::Idle
    );

    let send = begin_send(&mut machine)?;
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(5)),
        RemoteDraftOutcome::Ignored
    );
    assert!(machine.local().is_empty());

    assert_eq!(
        machine.finish_send_clear(send, cleared_at(6)),
        SendClearFollowUp::RefetchActive
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(5)),
        RemoteDraftOutcome::Ignored
    );
    assert!(machine.local().is_empty());

    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(7)),
        RemoteDraftOutcome::Applied
    );
    Ok(())
}

#[test]
fn sent_draft_at_newer_server_revision_is_discarded_once_instead_of_repasted()
-> Result<(), &'static str> {
    let mut machine = synced_machine("ship it", 5);
    let send = begin_send(&mut machine)?;
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.finish_send_clear(send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(6)),
        RemoteDraftOutcome::DiscardSentDraft { revision: 6 }
    );
    assert!(machine.local().is_empty());
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(6)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(8)),
        RemoteDraftOutcome::Applied
    );
    Ok(())
}

#[test]
fn lost_put_response_discards_sent_text_but_keeps_different_drafts() -> Result<(), &'static str> {
    for (remote, expected) in [
        (
            "ship it",
            RemoteDraftOutcome::DiscardSentDraft { revision: 6 },
        ),
        ("from phone", RemoteDraftOutcome::Applied),
    ] {
        let mut machine = synced_machine("ship", 5);
        drop(start_put(&mut machine, "ship it")?);
        let send = begin_send(&mut machine)?;
        let detached_put = machine.track_pending_clear().ok_or("no detached PUT")?;
        assert_eq!(
            machine.finish_detached_put(detached_put, None),
            SendClearFollowUp::None
        );
        assert_eq!(
            machine.finish_send_clear(send, UNCONFIRMED),
            SendClearFollowUp::RefetchActive
        );
        let op_gen = machine.op_gen();
        assert_eq!(
            machine.apply_remote_snapshot(op_gen, Some(&snap(remote)), Some(6)),
            expected
        );
        assert!(!machine.needs_remote_refetch());
    }
    Ok(())
}

#[test]
fn same_text_is_kept_after_local_edit_empty_server_or_failed_send() -> Result<(), &'static str> {
    let mut edited = synced_machine("go", 5);
    let edited_send = begin_send(&mut edited)?;
    assert_eq!(
        edited.finish_send_clear(edited_send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    let ticket = start_put(&mut edited, "next")?;
    assert_eq!(
        edited.on_save_ack(ticket.op_gen, ticket.save_gen, Some(7)),
        SaveAckOutcome::Idle
    );
    let edited_op_gen = edited.op_gen();
    assert_eq!(
        edited.apply_remote_snapshot(edited_op_gen, Some(&snap("go")), Some(8)),
        RemoteDraftOutcome::Applied
    );

    let mut emptied = synced_machine("go", 5);
    let emptied_send = begin_send(&mut emptied)?;
    let emptied_op_gen = emptied.op_gen();
    assert_eq!(
        emptied.finish_send_clear(emptied_send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    assert_eq!(
        emptied.apply_remote_snapshot(emptied_op_gen, None, Some(6)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        emptied.apply_remote_snapshot(emptied_op_gen, Some(&snap("go")), Some(7)),
        RemoteDraftOutcome::Applied
    );

    let mut failed = synced_machine("go", 5);
    let failed_send = begin_send(&mut failed)?;
    let failed_op_gen = failed.op_gen();
    assert_eq!(
        failed.finish_send_clear(failed_send, SendClearOutcome::NotSent),
        SendClearFollowUp::None
    );
    assert_eq!(
        failed.apply_remote_snapshot(failed_op_gen, Some(&snap("go")), Some(5)),
        RemoteDraftOutcome::Applied
    );
    Ok(())
}

#[test]
fn detached_put_conflict_and_failed_send_rules_protect_user_drafts() -> Result<(), &'static str> {
    let mut machine = synced_machine("ship", 5);
    drop(start_put(&mut machine, "ship it")?);
    let send = begin_send(&mut machine)?;
    let detached_put = machine.track_pending_clear().ok_or("no detached PUT")?;
    let discard = |outcome: &PutServerDraftOutcome| {
        machine.detached_put_revision_to_discard(&detached_put, &snap("ship it"), outcome)
    };
    assert_eq!(discard(&conflict_with("from phone", 6)), None);
    assert_eq!(discard(&conflict_with("ship it", 6)), Some(6));
    assert_eq!(discard(&saved_at(6)), Some(6));

    assert_eq!(
        machine.finish_detached_put(detached_put, None),
        SendClearFollowUp::None
    );
    assert_eq!(
        machine.finish_send_clear(send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("from phone")), Some(6)),
        RemoteDraftOutcome::Applied
    );
    assert_eq!(machine.local(), &snap("from phone"));

    let mut failed = synced_machine("ship", 5);
    drop(start_put(&mut failed, "ship it")?);
    let failed_send = begin_send(&mut failed)?;
    let failed_put = failed.track_pending_clear().ok_or("no detached PUT")?;
    assert_eq!(
        failed.finish_send_clear(failed_send, SendClearOutcome::NotSent),
        SendClearFollowUp::None
    );
    for outcome in [conflict_with("ship it", 6), saved_at(6)] {
        assert_eq!(
            failed.detached_put_revision_to_discard(&failed_put, &snap("ship it"), &outcome),
            None
        );
    }
    Ok(())
}

#[test]
fn fetch_racing_detached_put_cleanup_and_plain_clear_never_repaste() -> Result<(), &'static str> {
    let mut machine = synced_machine("ship", 5);
    drop(start_put(&mut machine, "ship it")?);
    let send = begin_send(&mut machine)?;
    let detached_put = machine.track_pending_clear().ok_or("no detached PUT")?;
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(6)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        machine.finish_send_clear(send, UNCONFIRMED),
        SendClearFollowUp::None
    );
    assert_eq!(
        machine.finish_detached_put(detached_put, Some(6)),
        SendClearFollowUp::RefetchActive
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(6)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("from phone")), Some(8)),
        RemoteDraftOutcome::Applied
    );

    let mut plain = synced_machine("done", 3);
    plain.mark_cleared();
    let plain_op = plain.op_gen();
    assert_eq!(
        plain.apply_remote_snapshot(plain_op, Some(&snap("done")), Some(3)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        plain.apply_remote_snapshot(plain_op, Some(&snap("next")), Some(4)),
        RemoteDraftOutcome::Applied
    );
    Ok(())
}

#[test]
fn target_switch_mid_send_and_parked_reconcile_never_cross_contaminate() -> Result<(), &'static str>
{
    let mut machine = synced_machine("sent in a", 9);
    let send_in_a = begin_send(&mut machine)?;
    let (_, op_b) = machine.switch_target(Some(chat_target("b")));
    assert_eq!(
        machine.apply_remote_snapshot(op_b, Some(&snap("draft in b")), Some(1)),
        RemoteDraftOutcome::Applied
    );
    let send_in_b = begin_send(&mut machine)?;
    let op_b_after_send = machine.op_gen();
    assert_eq!(
        machine.finish_send_clear(send_in_a, UNCONFIRMED),
        SendClearFollowUp::ReconcileParked(chat_target("a"))
    );
    assert_eq!(
        machine.reconcile_parked_send(&chat_target("a"), Some(&snap("sent in a")), Some(10)),
        Some(10)
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_b_after_send, Some(&snap("draft in b")), Some(2)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        machine.finish_send_clear(send_in_b, cleared_at(3)),
        SendClearFollowUp::RefetchActive
    );
    let (_, op_a2) = machine.switch_target(Some(chat_target("a")));
    assert_eq!(
        machine.apply_remote_snapshot(op_a2, Some(&snap("sent in a")), Some(10)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_a2, Some(&snap("sent in a")), Some(12)),
        RemoteDraftOutcome::Applied
    );
    Ok(())
}

#[test]
fn save_conflict_against_sent_draft_keeps_local_text_and_never_repastes() -> Result<(), &'static str>
{
    let mut restored = synced_machine("sent", 5);
    let restored_send = begin_send(&mut restored)?;
    let ticket = start_put(&mut restored, "sent")?;
    let ConflictResolution::RetryLocal { ticket: retry, .. } = restored.on_save_conflict(
        ticket.op_gen,
        ticket.save_gen,
        Some(&snap("sent")),
        Some(6),
        true,
        false,
    ) else {
        return Err("expected retry local");
    };
    assert_eq!(retry.payload, snap("sent"));
    assert_eq!(
        restored.finish_send_clear(restored_send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    Ok(())
}

#[test]
fn failed_send_delete_retries_discard_at_same_revision_until_confirmed() -> Result<(), &'static str>
{
    let mut machine = synced_machine("ship it", 5);
    let send = begin_send(&mut machine)?;
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.finish_send_clear(send, UNCONFIRMED),
        SendClearFollowUp::RefetchActive
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(5)),
        RemoteDraftOutcome::DiscardSentDraft { revision: 5 }
    );
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("ship it")), Some(5)),
        RemoteDraftOutcome::Ignored
    );
    Ok(())
}
