// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use beamshift_contracts::SPAN_WIDE;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabOwner, TerminalSize};
use beamshift_isolated_vm::{VmHostFile, VmToolchain};

use crate::grid::{GridDimensions, capture_frame, capture_history_slice};
use crate::scrollback::{PrimaryScrollback, unbounded_term_config};
use crate::{InvalidHostFileReason, PtyError, PtyRuntime};

fn sample_vm_spec() -> LaunchSpec {
    LaunchSpec::LaunchVm {
        owner: TabOwner::Project(ProjectId::new("proj-1")),
        workdir: String::from("/tmp/work"),
        git_repo_dir: None,
        entrypoint: None,
        label: String::from("vm"),
    }
}

fn sample_toolchain() -> VmToolchain {
    VmToolchain {
        launcher_bin: Some(PathBuf::from("/bin/true")),
        ..VmToolchain::with_default_nix()
    }
}

fn host_file(env_var: &str, path: &str) -> VmHostFile {
    VmHostFile {
        env_var: env_var.to_owned(),
        path: PathBuf::from(path),
    }
}

#[test]
fn build_command_accepts_valid_host_files() {
    let files = vec![
        host_file("BEAMSHIFT_CLIPBOARD_HOST_FILE", "/run/cb.json"),
        host_file("BEAMSHIFT_MCP_HOST_FILE", "/run/mcp.json"),
        host_file("BEAMSHIFT_AGENTD_HOST_FILE", "/run/agentd.json"),
        host_file("BEAMSHIFT_CUSTOM_HOST_FILE", "/run/custom.json"),
        host_file("BEAMSHIFT_TOOL_2_HOST_FILE", "/run/tool2.json"),
    ];
    assert!(PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain()).is_ok());
}

#[test]
fn build_command_rejects_disallowed_host_file_env_vars() {
    let spec = sample_vm_spec();
    let toolchain = sample_toolchain();
    for rejected in [
        "",
        "PATH",
        "LD_PRELOAD",
        "HOME",
        "NIX_PATH",
        "TERM",
        "COLORTERM",
        "NIXPKGS_ALLOW_UNFREE",
        "BEAMSHIFT_GIT_REPO_DIR",
        "ULTRA_VM_APPROVAL_SOCKET",
        "BEAMSHIFT_HOST_FILE",
        "BEAMSHIFT__HOST_FILE",
        "BEAMSHIFT___HOST_FILE",
        "BEAMSHIFT__TOOL_HOST_FILE",
        "BEAMSHIFT_TOOL__HOST_FILE",
        "BEAMSHIFT_A__B_HOST_FILE",
        "BEAMSHIFT_lower_HOST_FILE",
        "BEAMSHIFT_BAD=NAME_HOST_FILE",
        "BAD=NAME",
        "BEAMSHIFT_BAD\0NAME_HOST_FILE",
        "BAD\0NAME",
    ] {
        let files = vec![host_file(rejected, "/run/file.json")];
        let outcome = PtyRuntime::build_command(&spec, &files, &toolchain);
        assert!(
            matches!(
                outcome,
                Err(PtyError::InvalidHostFile {
                    ref env_var,
                    reason: InvalidHostFileReason::InvalidEnvVarName,
                }) if env_var == rejected
            ),
            "expected disallowed env var {rejected:?} to be rejected"
        );
    }
}

#[test]
fn build_command_rejects_duplicate_host_file_env_vars() {
    let files = vec![
        host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/a.json"),
        host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/b.json"),
    ];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::DuplicateEnvVar,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}

#[test]
fn build_command_rejects_empty_host_file_path() {
    let files = vec![host_file("BEAMSHIFT_EXTRA_HOST_FILE", "")];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::EmptyPath,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}

#[test]
fn build_command_rejects_nul_in_host_file_path() {
    let files = vec![host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/a\0b.json")];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::PathContainsNul,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}

fn feed_term(term: &mut Term<VoidListener>, bytes: &[u8]) {
    let mut processor: Processor<StdSyncHandler> = Processor::new();
    processor.advance(term, bytes);
}

const TEST_SLICE_BUDGET_BYTES: usize = 1024 * 1024;

#[test]
fn capture_history_slice_extracts_scrollback_screen_and_wide_glyphs() -> Result<(), &'static str> {
    let size = TerminalSize::new(20, 3).ok_or("invalid terminal size")?;
    let dims = GridDimensions::from_terminal_size(size);
    let mut term = Term::new(unbounded_term_config(), &dims, VoidListener);
    feed_term(
        &mut term,
        b"row-0\r\nrow-1\r\nrow-2\r\nwide-\xe4\xb8\xad!\r\nrow-4\r\nrow-5",
    );

    let slice = capture_history_slice(&term, 0, 1, 5, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected primary screen history slice")?;
    assert_eq!(slice.start_line, 1);
    assert_eq!(slice.history_base, 0);
    assert_eq!(slice.history_size, 3);
    assert!(!slice.has_more);
    assert_eq!(slice.lines.len(), 5);
    assert_eq!(slice.lines[0].spans[0].text, "row-1");
    assert_eq!(slice.lines[1].spans[0].text, "row-2");
    assert_eq!(slice.lines[2].spans[0].text, "wide-");
    assert_eq!(slice.lines[2].spans[1].text, "\u{4e2d}");
    assert_eq!(slice.lines[2].spans[1].flags & SPAN_WIDE, SPAN_WIDE);
    assert_eq!(slice.lines[2].spans[2].text, "!");
    assert_eq!(slice.lines[3].spans[0].text, "row-4");
    assert_eq!(slice.lines[4].spans[0].text, "row-5");

    let clamped = capture_history_slice(&term, 0, 4, u64::MAX, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected clamped slice")?;
    assert_eq!(clamped.lines.len(), 2);
    assert!(!clamped.has_more);
    assert_eq!(clamped.lines[1].spans[0].text, "row-5");

    let out_of_range = capture_history_slice(&term, 0, 50, 60, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected out-of-range slice")?;
    assert!(out_of_range.lines.is_empty());
    assert!(!out_of_range.has_more);

    let inverted = capture_history_slice(&term, 0, 4, 2, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected inverted slice")?;
    assert!(inverted.lines.is_empty());
    assert!(!inverted.has_more);
    Ok(())
}

#[test]
fn capture_history_slice_returns_none_in_alt_screen() -> Result<(), &'static str> {
    let size = TerminalSize::new(20, 3).ok_or("invalid terminal size")?;
    let dims = GridDimensions::from_terminal_size(size);
    let mut term = Term::new(unbounded_term_config(), &dims, VoidListener);
    feed_term(&mut term, b"line-0\r\nline-1\r\nline-2\r\nline-3");
    feed_term(&mut term, b"\x1b[?1049halt-screen");

    assert!(capture_history_slice(&term, 0, 0, 3, TEST_SLICE_BUDGET_BYTES).is_none());

    feed_term(&mut term, b"\x1b[?1049l");
    let restored = capture_history_slice(&term, 0, 0, 3, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected primary screen slice after leaving alt screen")?;
    assert_eq!(restored.lines.len(), 4);
    Ok(())
}

#[test]
fn capture_history_slice_while_scrolled_up_and_paginated_by_byte_budget() -> Result<(), &'static str>
{
    let size = TerminalSize::new(20, 3).ok_or("invalid terminal size")?;
    let dims = GridDimensions::from_terminal_size(size);
    let mut term = Term::new(unbounded_term_config(), &dims, VoidListener);
    feed_term(
        &mut term,
        b"line-0\r\nline-1\r\nline-2\r\nline-3\r\nline-4\r\nline-5\r\nline-6",
    );
    term.scroll_display(Scroll::Delta(3));
    let frame = capture_frame(&term, 0);
    assert_eq!(frame.display_offset, 3);
    assert_eq!(frame.history_size, 4);

    let full = capture_history_slice(&term, 0, 0, u64::MAX, TEST_SLICE_BUDGET_BYTES)
        .ok_or("expected slice while scrolled up")?;
    let full_texts: Vec<&str> = full
        .lines
        .iter()
        .map(|row| row.spans[0].text.as_str())
        .collect();
    assert_eq!(
        full_texts,
        vec![
            "line-0", "line-1", "line-2", "line-3", "line-4", "line-5", "line-6"
        ]
    );

    let mut paged_texts = Vec::new();
    let mut cursor = 0_u64;
    let mut pages = 0_usize;
    loop {
        let page = capture_history_slice(&term, 0, cursor, u64::MAX, 600)
            .ok_or("expected paginated slice")?;
        assert!(!page.lines.is_empty());
        pages += 1;
        for row in &page.lines {
            paged_texts.push(row.spans[0].text.clone());
        }
        let received = u64::try_from(page.lines.len()).map_err(|_| "page len overflow")?;
        cursor = page.start_line.saturating_add(received);
        if !page.has_more {
            break;
        }
    }
    assert!(pages > 1);
    assert_eq!(
        paged_texts,
        vec![
            "line-0", "line-1", "line-2", "line-3", "line-4", "line-5", "line-6"
        ]
    );
    Ok(())
}

#[test]
fn primary_scrollback_history_base_tracks_trim_clear_and_simultaneous_growth()
-> Result<(), &'static str> {
    let size = TerminalSize::new(20, 3).ok_or("invalid terminal size")?;
    let dims = GridDimensions::from_terminal_size(size);
    let mut term = Term::new(unbounded_term_config(), &dims, VoidListener);
    let mut scrollback = PrimaryScrollback::default();

    feed_term(
        &mut term,
        b"L0\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6\r\nL7\r\nL8",
    );
    assert!(scrollback.record_growth(&term).is_some());
    assert_eq!(scrollback.history_base(), 0);
    assert_eq!(term.grid().history_size(), 6);

    let (before, after) = scrollback.trim_term_to(&mut term, 3);
    assert_eq!((before, after), (6, 3));
    assert_eq!(scrollback.history_base(), 3);

    feed_term(&mut term, b"\r\nL9\r\nL10");
    assert!(scrollback.record_growth(&term).is_none());
    assert_eq!(scrollback.history_base(), 3);
    assert_eq!(term.grid().history_size(), 5);

    let slice = capture_history_slice(
        &term,
        scrollback.history_base(),
        0,
        10,
        TEST_SLICE_BUDGET_BYTES,
    )
    .ok_or("expected slice after trim and growth")?;
    assert_eq!(slice.start_line, 3);
    assert_eq!(slice.history_base, 3);
    let texts: Vec<&str> = slice
        .lines
        .iter()
        .map(|row| row.spans[0].text.as_str())
        .collect();
    assert_eq!(texts, vec!["L3", "L4", "L5", "L6", "L7", "L8", "L9", "L10"]);

    feed_term(&mut term, b"\x1b[3J");
    scrollback.sync(&term);
    assert_eq!(scrollback.history_base(), 8);
    assert_eq!(term.grid().history_size(), 0);

    let frame = capture_frame(&term, scrollback.history_base());
    assert_eq!(frame.history_base, 8);
    assert_eq!(frame.history_size, 0);
    Ok(())
}

#[tokio::test]
async fn idle_shutdown_refuses_live_exited_background_boot_and_opening_tabs()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use beamshift_actor::lock_unpoison;
    use beamshift_core::change::{ChangeBus, ChangeSignal};
    use beamshift_core::terminal::{TabExitHook, TabId, TabMeta, TabState, TerminalBackend};

    use crate::runtime_tabs::OpeningReservation;

    struct NoopHooks;
    impl ChangeBus for NoopHooks {
        fn publish(&self, _signal: ChangeSignal) {}
    }
    impl TabExitHook for NoopHooks {
        fn tab_exited(&self, _meta: &TabMeta) {}
    }

    let hooks = Arc::new(NoopHooks);
    let runtime = PtyRuntime::new(
        sample_toolchain(),
        Arc::clone(&hooks) as Arc<dyn ChangeBus>,
        None,
        hooks as Arc<dyn TabExitHook>,
    );
    let size = TerminalSize::new(80, 24).ok_or("invalid terminal size")?;
    let project_id = ProjectId::new("proj-idle");
    let project_path = std::env::temp_dir().to_string_lossy().into_owned();

    let reservation = OpeningReservation::reserve(&runtime.tabs, TabId::new("opening-1"))?;
    assert_eq!(runtime.try_begin_idle_shutdown(), Err(1));
    drop(reservation);

    let live_id = TabId::new("live-tab-0001");
    let opened = runtime.open_tab_with_host_files(
        live_id.clone(),
        LaunchSpec::LocalShell {
            project_id,
            project_path,
            label: String::from("shell"),
        },
        size,
        &[],
        &sample_toolchain(),
    )?;
    assert_eq!(opened.id, live_id);
    assert_eq!(runtime.try_begin_idle_shutdown(), Err(1));

    runtime.write_input(&live_id, b"exit\n")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let meta = runtime.get_tab(&live_id)?.ok_or("tab vanished")?;
        if matches!(meta.state, TabState::Exited { .. }) {
            break;
        }
        if Instant::now() >= deadline {
            return Err("local shell tab did not exit within timeout".into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(runtime.try_begin_idle_shutdown(), Err(1));

    {
        let mut tabs = lock_unpoison(&runtime.tabs);
        let handle = tabs
            .sessions
            .remove(&live_id)
            .ok_or("missing session handle")?;
        drop(tabs.background_boots.insert(live_id.clone(), handle));
    }
    assert_eq!(runtime.try_begin_idle_shutdown(), Err(1));

    {
        let mut tabs = lock_unpoison(&runtime.tabs);
        let handle = tabs
            .background_boots
            .remove(&live_id)
            .ok_or("missing background boot handle")?;
        drop(tabs.sessions.insert(live_id.clone(), handle));
    }
    assert!(runtime.close_tab(&live_id)?);
    assert_eq!(runtime.try_begin_idle_shutdown(), Ok(()));
    Ok(())
}

#[tokio::test]
async fn open_tab_spawns_host_command_and_reports_exit_status()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use beamshift_contracts::HarnessId;
    use beamshift_core::change::{ChangeBus, ChangeSignal};
    use beamshift_core::terminal::{
        TabExitHook, TabId, TabKind, TabMeta, TabState, TerminalBackend,
    };

    struct NoopHooks;
    impl ChangeBus for NoopHooks {
        fn publish(&self, _signal: ChangeSignal) {}
    }
    impl TabExitHook for NoopHooks {
        fn tab_exited(&self, _meta: &TabMeta) {}
    }

    let hooks = Arc::new(NoopHooks);
    let runtime = PtyRuntime::new(
        sample_toolchain(),
        Arc::clone(&hooks) as Arc<dyn ChangeBus>,
        None,
        hooks as Arc<dyn TabExitHook>,
    );
    let size = TerminalSize::new(80, 24).ok_or("invalid terminal size")?;
    let tab_id = TabId::new("host-cmd-tab-1");
    let harness = HarnessId::parse("cc")?;
    let opened = runtime.open_tab_with_host_files(
        tab_id.clone(),
        LaunchSpec::HostCommand {
            owner: TabOwner::HostLogin {
                harness: harness.clone(),
            },
            program: PathBuf::from("/bin/sh"),
            args: vec![
                String::from("-c"),
                String::from(
                    "if [ \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}\" = \"1\" ]; then printf 'host-login-ready\\n'; exit 0; fi; exit 7",
                ),
            ],
            env: vec![(
                String::from("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"),
                String::from("1"),
            )],
            workdir: std::env::temp_dir().to_string_lossy().into_owned(),
            label: String::from("Claude Code login"),
        },
        size,
        &[],
        &sample_toolchain(),
    )?;
    assert_eq!(opened.id, tab_id);
    assert_eq!(opened.kind, TabKind::Local);
    assert_eq!(opened.owner, TabOwner::HostLogin { harness });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let meta = runtime
            .get_tab(&tab_id)?
            .ok_or("host command tab vanished")?;
        if let TabState::Exited { code } = meta.state {
            assert_eq!(code, 0);
            break;
        }
        if Instant::now() >= deadline {
            return Err("host command tab did not exit within timeout".into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(runtime.close_tab(&tab_id)?);
    assert_eq!(runtime.try_begin_idle_shutdown(), Ok(()));
    Ok(())
}

#[tokio::test]
async fn close_tab_notifies_active_subscriber_and_releases_clipboard_with_owner()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use beamshift_contracts::TermServerMessage;
    use beamshift_core::change::{ChangeBus, ChangeSignal};
    use beamshift_core::terminal::{
        ClipboardLifecycle, TabExitHook, TabId, TabMeta, TerminalBackend,
    };
    use tokio::time::timeout;

    struct RecordingHooks {
        released: Mutex<Vec<(TabId, TabOwner)>>,
        closed: Mutex<Vec<(TabId, TabOwner)>>,
    }

    impl ChangeBus for RecordingHooks {
        fn publish(&self, _signal: ChangeSignal) {}
    }

    impl ClipboardLifecycle for RecordingHooks {
        fn bind_vm(&self, _tab_id: &TabId, _vm_id: &str) {}

        fn release_tab(&self, tab_id: &TabId, owner: &TabOwner) {
            self.released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((tab_id.clone(), owner.clone()));
        }
    }

    impl TabExitHook for RecordingHooks {
        fn tab_exited(&self, _meta: &TabMeta) {}

        fn tab_closed(&self, tab_id: &TabId, owner: &TabOwner) {
            self.closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((tab_id.clone(), owner.clone()));
        }
    }

    let hooks = Arc::new(RecordingHooks {
        released: Mutex::new(Vec::new()),
        closed: Mutex::new(Vec::new()),
    });
    let runtime = PtyRuntime::new(
        sample_toolchain(),
        Arc::clone(&hooks) as Arc<dyn ChangeBus>,
        Some(Arc::clone(&hooks) as Arc<dyn ClipboardLifecycle>),
        Arc::clone(&hooks) as Arc<dyn TabExitHook>,
    );
    let size = TerminalSize::new(80, 24).ok_or("invalid terminal size")?;
    let project_id = ProjectId::new("proj-close-notify");
    let tab_id = TabId::new("close-notify-tab-1");
    let opened = runtime.open_tab_with_host_files(
        tab_id.clone(),
        LaunchSpec::LocalShell {
            project_id: project_id.clone(),
            project_path: std::env::temp_dir().to_string_lossy().into_owned(),
            label: String::from("shell"),
        },
        size,
        &[],
        &sample_toolchain(),
    )?;
    assert_eq!(opened.id, tab_id);

    let mut subscription = runtime.subscribe(&tab_id)?;
    assert!(runtime.close_tab(&tab_id)?);

    let mut saw_closed = false;
    for _ in 0..16 {
        match timeout(Duration::from_secs(2), subscription.updates.recv()).await? {
            Ok(TermServerMessage::Closed) => {
                saw_closed = true;
                break;
            }
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
    assert!(saw_closed);

    let released = hooks
        .released
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        released,
        vec![(tab_id.clone(), TabOwner::Project(project_id.clone()))]
    );
    let closed = hooks
        .closed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(closed, vec![(tab_id, TabOwner::Project(project_id))]);
    Ok(())
}
