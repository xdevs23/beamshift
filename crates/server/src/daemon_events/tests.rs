// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use beamshift_contracts::HarnessId;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{ScratchSession, TabId, TabKind, TabMeta, TabOwner, TabState};
use beamshift_daemon_protocol::client::DaemonEvent;
use tokio::time::timeout;

use super::{DaemonEventHandler, DaemonEventHandlerConfig};
use crate::api::tests::StopVmRouteFixture;

fn build_handler(fixture: &StopVmRouteFixture) -> DaemonEventHandler {
    let context = &fixture.context;
    DaemonEventHandler::new(DaemonEventHandlerConfig {
        server_id: String::from("test-server-daemon-events"),
        data_dir: context.data_dir.clone(),
        store: Arc::clone(&context.store),
        clipboard: Arc::clone(&context.clipboard),
        mcp_auth: Arc::clone(&context.mcp_auth),
        agentd: Arc::clone(&context.agentd),
        manager_vms: Arc::new(OnceLock::new()),
        scratch_cleanup: Arc::clone(&context.scratch_cleanup),
        local_attachments: Arc::clone(&context.local_attachments),
        opening_tabs: Arc::clone(&context.opening_tabs),
        bus: Arc::clone(&context.bus),
        host_command_conclusions: Arc::clone(&context.host_command_conclusions),
        component_rollouts: None,
    })
}

#[tokio::test]
async fn tab_released_absent_from_snapshots_still_emits_scoped_tabs_signal()
-> Result<(), Box<dyn Error>> {
    let (fixture, _defer_signal) = StopVmRouteFixture::new("beamshift-daemon-events-close").await?;
    let handler = build_handler(&fixture);
    let (mut rx, _) = fixture.context.bus.attach(None);

    let project_id = ProjectId::new("proj-uncached-close");
    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabReleased {
                tab_id: TabId::new("tab-uncached-project"),
                owner: Some(TabOwner::Project(project_id.clone())),
            },
        )
        .await;
    let project_signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected project Tabs change signal")?;
    assert_eq!(
        project_signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::Project(project_id))
    );

    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabReleased {
                tab_id: TabId::new("tab-uncached-scratch"),
                owner: Some(TabOwner::Scratch(ScratchSession {
                    name: String::from("scratch-a"),
                    dir: PathBuf::from("/tmp/scratch-a"),
                })),
            },
        )
        .await;
    let scratch_signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected scratch Tabs change signal")?;
    assert_eq!(
        scratch_signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::Scratch)
    );

    let harness = HarnessId::parse("cc")?;
    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabReleased {
                tab_id: TabId::new("tab-uncached-login"),
                owner: Some(TabOwner::HostLogin { harness }),
            },
        )
        .await;
    let login_signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected host login Tabs change signal")?;
    assert_eq!(
        login_signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::HostHarnesses)
    );

    let booting_project = ProjectId::new("proj-booting-close");
    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabClosed {
                tab_id: TabId::new("tab-booting-close"),
                owner: TabOwner::Project(booting_project.clone()),
            },
        )
        .await;
    let booting_signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected TabClosed scoped Tabs change signal")?;
    assert_eq!(
        booting_signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::Project(booting_project))
    );

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn legacy_tab_released_without_owner_falls_back_to_cached_snapshot()
-> Result<(), Box<dyn Error>> {
    let (fixture, _defer_signal) =
        StopVmRouteFixture::new("beamshift-daemon-events-legacy-close").await?;
    let handler = build_handler(&fixture);
    let project_id = ProjectId::new("proj-cached-legacy");
    let tab_id = TabId::new("tab-cached-legacy");
    let initial_scopes = handler.replace_tab_snapshots(&[TabMeta {
        id: tab_id.clone(),
        owner: TabOwner::Project(project_id.clone()),
        kind: TabKind::Local,
        label: String::from("shell"),
        entrypoint: None,
        vm_id: None,
        workdir: None,
        title: None,
        state: TabState::Running,
        created_at: 1,
    }]);
    assert_eq!(
        initial_scopes,
        vec![ChangeScope::Project(project_id.clone())]
    );

    let (mut rx, _) = fixture.context.bus.attach(None);
    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabReleased {
                tab_id,
                owner: None,
            },
        )
        .await;
    let signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected fallback Tabs change signal")?;
    assert_eq!(
        signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::Project(project_id))
    );

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn implicit_home_terminal_daemon_events_emit_home_terminal_scope()
-> Result<(), Box<dyn Error>> {
    let (fixture, _defer_signal) = StopVmRouteFixture::new("bs-de-home").await?;
    let handler = build_handler(&fixture);
    let tab_id = TabId::new("tab-home-daemon");
    let owner = TabOwner::Project(ProjectId::implicit_home());
    let tab = TabMeta {
        id: tab_id,
        owner,
        kind: TabKind::Local,
        label: String::from("bash"),
        entrypoint: None,
        vm_id: None,
        workdir: None,
        title: None,
        state: TabState::Running,
        created_at: 1,
    };
    let initial_scopes = handler.replace_tab_snapshots(std::slice::from_ref(&tab));
    assert_eq!(initial_scopes, vec![ChangeScope::HomeTerminal]);

    let (mut rx, _) = fixture.context.bus.attach(None);
    let mut exited = tab;
    exited.state = TabState::Exited { code: 0 };
    handler
        .apply(
            &fixture.context.daemon,
            DaemonEvent::TabExited {
                meta: Box::new(exited),
            },
        )
        .await;
    let signal = timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("expected HomeTerminal Tabs change signal on exit")?;
    assert_eq!(
        signal.event,
        ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::HomeTerminal)
    );

    fixture.shutdown_context().await;
    Ok(())
}
