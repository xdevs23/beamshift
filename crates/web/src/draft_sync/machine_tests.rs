// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::DraftScopeKindWire;

use super::machine::DraftSyncMachine;
use super::machine_types::{
    ComposingEndedOutcome, ConflictResolution, DRAFT_DEBOUNCE_MS, DRAFT_MAX_WAIT_MS,
    DRAFT_RETRY_DELAY_MS, DictationBodyOutcome, DraftScheduleAction, HandoffAction,
    RemoteDraftOutcome, SaveAckOutcome, SaveTicket,
};
use super::model::{DraftSnapshot, DraftSyncTarget};
use super::runs::{
    DraftSyncRun, DraftSyncTone, compute_draft_sync_runs, reconcile_dictation_with_unsent_local,
    should_render_body_mirror,
};

fn run(tone: DraftSyncTone, text: &str) -> DraftSyncRun {
    DraftSyncRun {
        tone,
        text: text.to_owned(),
    }
}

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

#[test]
fn sync_machine_debounces_caps_max_wait_coalesces_in_flight_and_acks() -> Result<(), &'static str> {
    let mut machine = DraftSyncMachine::new();

    assert_eq!(
        machine.record_local_edit(snap("h"), 100),
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
    );
    assert!(should_render_body_mirror(
        false,
        &machine.synced().body,
        &machine.local().body
    ));

    assert_eq!(
        machine.record_local_edit(snap("he"), 900),
        DraftScheduleAction::ScheduleTimerMs(200)
    );

    let DraftScheduleAction::FlushNow(ticket1) =
        machine.record_local_edit(snap("hel"), 100 + DRAFT_MAX_WAIT_MS)
    else {
        return Err("expected max-wait flush");
    };
    assert_eq!(ticket1.payload, snap("hel"));
    assert!(machine.is_in_flight());

    assert_eq!(
        machine.record_local_edit(snap("hello"), 1_200),
        DraftScheduleAction::WaitForInFlight
    );

    let SaveAckOutcome::NextSave(ticket2) =
        machine.on_save_ack(ticket1.op_gen, ticket1.save_gen, Some(1))
    else {
        return Err("expected follow-up save ticket");
    };
    assert_eq!(ticket2.payload, snap("hello"));
    assert!(ticket2.save_gen > ticket1.save_gen);
    assert_eq!(
        compute_draft_sync_runs(&machine.synced().body, &machine.local().body),
        vec![
            run(DraftSyncTone::Synced, "hel"),
            run(DraftSyncTone::Unsynced, "lo"),
        ]
    );

    assert_eq!(
        machine.on_save_ack(ticket2.op_gen, ticket2.save_gen, Some(2)),
        SaveAckOutcome::Idle
    );
    assert!(!machine.has_unsynced_changes());
    assert!(!should_render_body_mirror(
        false,
        &machine.synced().body,
        &machine.local().body
    ));
    assert_eq!(machine.synced_revision(), Some(2));
    Ok(())
}

#[test]
fn stale_generations_and_save_tickets_drop_structurally() -> Result<(), &'static str> {
    let mut machine = synced_machine("base", 1);
    let initial_target_gen = machine.target_gen();
    let initial_op_gen = machine.op_gen();
    let ticket = start_put(&mut machine, "edited")?;

    assert_eq!(
        machine.on_save_ack(ticket.op_gen, ticket.save_gen.wrapping_sub(1), Some(2)),
        SaveAckOutcome::Stale
    );
    assert_eq!(
        machine.on_save_conflict(
            ticket.op_gen,
            ticket.save_gen.wrapping_add(1),
            Some(&snap("other")),
            Some(9),
            true,
            false,
        ),
        ConflictResolution::Stale
    );
    assert_eq!(
        machine.on_save_error(ticket.op_gen, ticket.save_gen.wrapping_add(1), 500, false),
        None
    );
    assert!(machine.is_in_flight());

    machine.mark_cleared();
    let after_clear_op_gen = machine.op_gen();
    assert_eq!(machine.target_gen(), initial_target_gen);
    assert!(after_clear_op_gen > initial_op_gen);
    assert_eq!(
        machine.on_save_ack(ticket.op_gen, ticket.save_gen, Some(2)),
        SaveAckOutcome::Stale
    );
    assert_eq!(
        machine.apply_remote_snapshot(initial_op_gen, Some(&snap("stale")), Some(3)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(machine.on_timer_fired(initial_op_gen), None);
    machine.on_keepalive_saved(initial_op_gen, &snap("stale"), Some(10));
    assert!(machine.synced().is_empty());

    let (next_target_gen, next_op_gen) = machine.switch_target(Some(chat_target("b")));
    assert!(next_target_gen > initial_target_gen);
    assert!(next_op_gen > after_clear_op_gen);
    Ok(())
}

#[test]
fn switching_target_with_in_flight_put_plans_chained_handoff_without_dropping_edits()
-> Result<(), &'static str> {
    let mut machine = DraftSyncMachine::new();
    assert_eq!(
        machine.record_local_edit(snap("first"), 100),
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
    );
    let ticket = machine.flush_now().ok_or("expected flush ticket")?;
    assert_eq!(ticket.payload, snap("first"));
    assert!(machine.is_in_flight());
    assert_eq!(machine.plan_handoff(), HandoffAction::None);

    assert_eq!(
        machine.record_local_edit(snap("first + more"), 200),
        DraftScheduleAction::WaitForInFlight
    );
    assert_eq!(
        machine.plan_handoff(),
        HandoffAction::ChainAfterInFlight(snap("first + more"))
    );
    Ok(())
}

#[test]
fn sync_machine_defers_remote_and_dictation_updates_during_ime_composition() {
    let mut machine = DraftSyncMachine::new();
    let op_gen = machine.op_gen();
    let remote_v1 = snap("from phone");
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&remote_v1), Some(1)),
        RemoteDraftOutcome::Applied
    );
    assert_eq!(machine.local(), &remote_v1);
    assert_eq!(machine.synced(), &remote_v1);
    assert_eq!(machine.synced_revision(), Some(1));

    assert_eq!(machine.set_composing(true), ComposingEndedOutcome::None);
    let remote_v2 = snap("from phone v2");
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&remote_v2), Some(2)),
        RemoteDraftOutcome::Deferred
    );
    assert_eq!(machine.local().body, "from phone");

    assert_eq!(
        machine.set_composing(false),
        ComposingEndedOutcome::AppliedRemote
    );
    assert_eq!(machine.local().body, "from phone v2");
    assert_eq!(machine.synced_revision(), Some(2));

    assert_eq!(machine.set_composing(true), ComposingEndedOutcome::None);
    assert_eq!(
        machine.apply_server_dictation_body(String::from("from phone v2 spoken"), 3),
        None
    );
    assert_eq!(machine.local().body, "from phone v2");

    assert_eq!(
        machine.set_composing(false),
        ComposingEndedOutcome::AppliedDictation(DictationBodyOutcome {
            body: String::from("from phone v2 spoken"),
            has_unsent_local: false,
        })
    );
    assert_eq!(machine.local().body, "from phone v2 spoken");
    assert_eq!(machine.synced_revision(), Some(3));
}

#[test]
fn apply_server_dictation_body_never_erases_unsent_local_typing() {
    let mut machine = DraftSyncMachine::new();
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("Hello")), Some(1)),
        RemoteDraftOutcome::Applied
    );
    assert_eq!(
        machine.record_local_edit(snap("Hello!"), 200),
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
    );

    let outcome = machine.apply_server_dictation_body(String::from("Hello world"), 2);
    assert_eq!(
        outcome,
        Some(DictationBodyOutcome {
            body: String::from("Hello world!"),
            has_unsent_local: true,
        })
    );
    assert_eq!(machine.synced().body, "Hello world");
    assert_eq!(machine.local().body, "Hello world!");
    assert_eq!(machine.synced_revision(), Some(2));
    assert!(machine.has_unsynced_changes());

    assert_eq!(
        machine.apply_server_dictation_body(String::from("Older dictation"), 1),
        None
    );
    assert_eq!(
        reconcile_dictation_with_unsent_local("Hello world", "Hi world", "Hello world today"),
        "Hi world today"
    );
}

#[test]
fn sync_machine_reconciles_conflicts_and_stops_retrying_permanent_4xx_errors()
-> Result<(), &'static str> {
    let mut machine = DraftSyncMachine::new();
    let op_gen = machine.op_gen();
    assert_eq!(
        machine.apply_remote_snapshot(op_gen, Some(&snap("old")), Some(3)),
        RemoteDraftOutcome::Applied
    );
    machine.mark_cleared();
    assert_eq!(machine.synced_revision(), Some(3));

    assert_eq!(
        machine.record_local_edit(snap("next msg"), 100),
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
    );
    let ticket1 = machine.flush_now().ok_or("expected flush ticket")?;

    let ConflictResolution::RetryLocal {
        ticket: ticket2, ..
    } = machine.on_save_conflict(ticket1.op_gen, ticket1.save_gen, None, Some(4), true, false)
    else {
        return Err("expected retry local");
    };
    assert_eq!(ticket2.payload, snap("next msg"));
    assert_eq!(machine.synced_revision(), Some(4));

    assert_eq!(
        machine.on_save_error(ticket2.op_gen, ticket2.save_gen, 500, true),
        None
    );
    assert!(!machine.is_in_flight());
    assert!(machine.has_unsynced_changes());

    let ticket3 = machine.flush_now().ok_or("expected retry flush")?;
    assert_eq!(
        machine.on_save_error(ticket3.op_gen, ticket3.save_gen, 600, false),
        Some(1_500)
    );
    Ok(())
}

#[test]
fn keepalive_save_advances_the_revision_used_by_the_next_send() -> Result<(), &'static str> {
    let mut machine = synced_machine("ship", 5);
    drop(start_put(&mut machine, "ship i")?);
    assert_eq!(
        machine.record_local_edit(snap("ship it"), 1),
        DraftScheduleAction::WaitForInFlight
    );
    let op_gen = machine.op_gen();
    machine.on_keepalive_saved(op_gen, &snap("ship it"), Some(6));
    assert_eq!(machine.synced_revision(), Some(6));
    assert!(!machine.has_unsynced_changes());
    machine.on_keepalive_saved(op_gen, &snap("older"), Some(4));
    assert_eq!(machine.synced(), &snap("ship it"));
    Ok(())
}

#[test]
fn conflict_preserves_newer_base_reconciles_dictation_and_retries_after_budget()
-> Result<(), &'static str> {
    let mut stale = synced_machine("Hello world", 5);
    let stale_ticket = start_put(&mut stale, "Hello world!")?;
    let ConflictResolution::RetryLocal {
        ticket: retry,
        reconciled_body,
    } = stale.on_save_conflict(
        stale_ticket.op_gen,
        stale_ticket.save_gen,
        Some(&snap("Hello")),
        Some(3),
        true,
        true,
    )
    else {
        return Err("expected retry on stale conflict");
    };
    assert_eq!(reconciled_body, None);
    assert_eq!(retry.payload, snap("Hello world!"));
    assert_eq!(stale.synced(), &snap("Hello world"));
    assert_eq!(stale.synced_revision(), Some(5));

    let mut dict = synced_machine("Hello", 1);
    let dict_ticket = start_put(&mut dict, "Hello!")?;
    let ConflictResolution::RetryLocal {
        ticket: merged_ticket,
        reconciled_body,
    } = dict.on_save_conflict(
        dict_ticket.op_gen,
        dict_ticket.save_gen,
        Some(&snap("Hello world")),
        Some(2),
        true,
        true,
    )
    else {
        return Err("expected merged retry");
    };
    assert_eq!(reconciled_body.as_deref(), Some("Hello world!"));
    assert_eq!(merged_ticket.payload, snap("Hello world!"));
    assert_eq!(dict.synced(), &snap("Hello world"));
    assert_eq!(dict.synced_revision(), Some(2));

    assert_eq!(
        dict.on_save_conflict(
            merged_ticket.op_gen,
            merged_ticket.save_gen,
            Some(&snap("Hello world again")),
            Some(3),
            false,
            false,
        ),
        ConflictResolution::RetryLater(DRAFT_RETRY_DELAY_MS)
    );
    Ok(())
}

#[test]
fn ime_composition_orders_deferred_revisions_and_defers_conflicts() -> Result<(), &'static str> {
    let mut ordered = synced_machine("v1", 1);
    let op_gen = ordered.op_gen();
    assert_eq!(ordered.set_composing(true), ComposingEndedOutcome::None);
    assert_eq!(
        ordered.apply_remote_snapshot(op_gen, Some(&snap("v3")), Some(3)),
        RemoteDraftOutcome::Deferred
    );
    assert_eq!(
        ordered.apply_remote_snapshot(op_gen, Some(&snap("v2")), Some(2)),
        RemoteDraftOutcome::Ignored
    );
    assert_eq!(
        ordered.apply_server_dictation_body(String::from("v2 spoken"), 2),
        None
    );
    assert_eq!(
        ordered.set_composing(false),
        ComposingEndedOutcome::AppliedRemote
    );
    assert_eq!(ordered.local().body, "v3");
    assert_eq!(ordered.synced_revision(), Some(3));

    let mut composing_conflict = synced_machine("Hello", 1);
    let ticket = start_put(&mut composing_conflict, "Hello!")?;
    assert_eq!(
        composing_conflict.set_composing(true),
        ComposingEndedOutcome::None
    );
    assert_eq!(
        composing_conflict.on_save_conflict(
            ticket.op_gen,
            ticket.save_gen,
            Some(&snap("Hello world")),
            Some(2),
            true,
            true,
        ),
        ConflictResolution::DeferredWhileComposing
    );
    assert_eq!(
        composing_conflict.apply_server_dictation_body(String::from("Hello world"), 2),
        None
    );
    assert_eq!(
        composing_conflict.set_composing(false),
        ComposingEndedOutcome::AppliedDictation(DictationBodyOutcome {
            body: String::from("Hello world!"),
            has_unsent_local: true,
        })
    );
    assert_eq!(composing_conflict.local().body, "Hello world!");
    assert_eq!(composing_conflict.synced_revision(), Some(2));
    Ok(())
}

#[test]
fn plan_handoff_chains_when_local_reverts_to_synced_while_put_is_in_flight()
-> Result<(), &'static str> {
    let mut machine = synced_machine("base", 1);
    drop(start_put(&mut machine, "base+")?);
    assert_eq!(
        machine.record_local_edit(snap("base"), 10),
        DraftScheduleAction::WaitForInFlight
    );
    assert_eq!(
        machine.plan_handoff(),
        HandoffAction::ChainAfterInFlight(snap("base"))
    );
    Ok(())
}
