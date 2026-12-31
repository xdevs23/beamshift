// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use beamshift_contracts::{
    CursorShapeWire, TermClientMessage, TermCursor, TermModes, TermServerMessage,
};
use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    ClientHello, DaemonCapabilities, LEGACY_WIRE_COMPAT_VERSION, RpcRequest, RpcResponse,
    SubscribeTabInit, TabKindWire, TabMetaWire, TabOwnerWire, TabStateWire, TabStreamInbound,
    TabStreamOutbound, VmToolchainWire,
};
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_store::SqliteStore;
use futures_util::StreamExt;
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;

use super::{ClientForwardPlan, DirectReplySlot, plan_client_message};
use crate::api::tests::{ApiTestError, StopVmRouteFixture};
use crate::routes::build_router;

#[test]
fn fetch_history_lines_returns_unavailable_reply_when_daemon_lacks_capability() {
    let plan = plan_client_message(
        TermClientMessage::FetchHistoryLines {
            start_line: 40,
            end_line: 80,
        },
        true,
        false,
    );
    assert_eq!(
        plan,
        ClientForwardPlan::ReplyDirect(TermServerMessage::HistoryLines {
            start_line: 40,
            history_base: 0,
            history_size: 0,
            lines: Vec::new(),
            has_more: false,
            unavailable: true,
        })
    );

    let supported = plan_client_message(
        TermClientMessage::FetchHistoryLines {
            start_line: 40,
            end_line: 80,
        },
        true,
        true,
    );
    assert_eq!(
        supported,
        ClientForwardPlan::SendInbound(TabStreamInbound::FetchHistoryLines {
            start_line: 40,
            end_line: 80,
        })
    );
}

#[tokio::test]
async fn direct_reply_slot_delivers_latest_refusal_without_blocking() {
    let slot = DirectReplySlot::default();
    let refusal = TermServerMessage::HistoryLines {
        start_line: 5,
        history_base: 0,
        history_size: 0,
        lines: Vec::new(),
        has_more: false,
        unavailable: true,
    };
    slot.replace(refusal.clone());
    assert_eq!(slot.next().await, refusal);
}

#[derive(Clone, Copy)]
enum CloseStreamBehavior {
    SendClosedFrame,
    CloseLegacyStreamEof,
}

#[derive(Clone)]
struct FakeDaemonState {
    project_id: ProjectId,
    tab_id: String,
    tab_open: Arc<AtomicBool>,
    trigger_close: Arc<Notify>,
    behavior: CloseStreamBehavior,
}

fn empty_snapshot() -> TermServerMessage {
    TermServerMessage::Snapshot {
        cols: 80,
        rows: 24,
        display_offset: 0,
        history_size: 0,
        history_base: 0,
        cursor: TermCursor {
            col: 0,
            row: 0,
            shape: CursorShapeWire::Block,
            visible: true,
        },
        modes: TermModes::default(),
        title: None,
        lines: Vec::new(),
    }
}

async fn handle_fake_daemon_conn(
    stream: UnixStream,
    state: FakeDaemonState,
    shutdown: CancellationToken,
) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);
    let Ok(Some(hello)) = reader.read::<ClientHello>().await else {
        return;
    };
    match hello {
        ClientHello::Rpc(RpcRequest::Ping) => {
            let pong = RpcResponse::Pong {
                protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                daemon_pid: std::process::id(),
                capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
                build_hash: None,
            };
            drop(writer.write(&pong).await);
        }
        ClientHello::Rpc(RpcRequest::GetTab { tab_id }) => {
            let meta =
                (tab_id == state.tab_id && state.tab_open.load(Ordering::SeqCst)).then(|| {
                    TabMetaWire {
                        id: tab_id,
                        owner: TabOwnerWire::Project {
                            project_id: state.project_id.as_str().to_owned(),
                        },
                        kind: TabKindWire::Local,
                        label: String::from("shell"),
                        entrypoint: None,
                        vm_id: None,
                        workdir: None,
                        title: None,
                        state: TabStateWire::Running,
                        created_at: 1,
                    }
                });
            drop(writer.write(&RpcResponse::Tab(meta)).await);
        }
        ClientHello::SubscribeTab { tab_id } => {
            if tab_id != state.tab_id || !state.tab_open.load(Ordering::SeqCst) {
                drop(writer.write(&SubscribeTabInit::NotFound).await);
                return;
            }
            if writer
                .write(&SubscribeTabInit::Ready {
                    snapshot: empty_snapshot(),
                })
                .await
                .is_err()
            {
                return;
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = state.trigger_close.notified() => {}
            }
            if matches!(state.behavior, CloseStreamBehavior::SendClosedFrame) {
                drop(
                    writer
                        .write(&TabStreamOutbound::Term(TermServerMessage::Closed))
                        .await,
                );
            }
        }
        ClientHello::Rpc(_) | ClientHello::AttachServer { .. } | ClientHello::Unknown { .. } => {}
    }
}

async fn connect_fake_term_daemon(
    data_dir: PathBuf,
    state: FakeDaemonState,
    shutdown: CancellationToken,
) -> Result<(DaemonClient, tokio::task::JoinHandle<()>), ApiTestError> {
    let run_dir = RunDirectory::new(&data_dir);
    run_dir.create().map_err(ApiTestError::Io)?;
    let listener = UnixListener::bind(run_dir.socket_path()).map_err(ApiTestError::Io)?;
    let daemon_task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else {
                break;
            };
            drop(tokio::spawn(handle_fake_daemon_conn(
                stream,
                state.clone(),
                shutdown.clone(),
            )));
        }
    });
    let client = DaemonClient::connect_or_spawn(
        data_dir,
        PathBuf::from("/nonexistent/beamshift-daemon"),
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        },
    )
    .await
    .map_err(ApiTestError::Daemon)?;
    Ok((client, daemon_task))
}

fn redeem_owner_session_cookie(store: &SqliteStore) -> Result<String, Box<dyn Error>> {
    let owner_role = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (_, secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: owner_role.id,
        label: Some(String::from("term-ws-test")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    let (grant, _) = store
        .redeem_access_link(&secret, 3600)?
        .ok_or("failed to redeem access link")?;
    Ok(format!(
        "beamshift_session={}",
        grant.session.expose_secret()
    ))
}

async fn connect_terminal_ws(
    addr: SocketAddr,
    tab_id: &str,
    cookie: &str,
) -> Result<WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>, Box<dyn Error>> {
    let mut request = format!("ws://{addr}/ws/terminal/{tab_id}").into_client_request()?;
    drop(
        request
            .headers_mut()
            .insert("Cookie", HeaderValue::from_str(cookie)?),
    );
    drop(
        request
            .headers_mut()
            .insert("Origin", HeaderValue::from_str(&format!("http://{addr}"))?),
    );
    let (ws, _) = tokio_tungstenite::connect_async(request).await?;
    Ok(ws)
}

async fn run_terminal_ws_close_scenario(
    prefix: &str,
    behavior: CloseStreamBehavior,
) -> Result<(), Box<dyn Error>> {
    let project_id = ProjectId::new("proj-term-ws-close");
    let tab_id = String::from("tab-ws-close-1");
    let tab_open = Arc::new(AtomicBool::new(true));
    let trigger_close = Arc::new(Notify::new());
    let daemon_state = FakeDaemonState {
        project_id: project_id.clone(),
        tab_id: tab_id.clone(),
        tab_open: Arc::clone(&tab_open),
        trigger_close: Arc::clone(&trigger_close),
        behavior,
    };

    let (fixture, _defer_signal) = StopVmRouteFixture::new_with_daemon(
        prefix,
        move |data_dir: PathBuf, shutdown: CancellationToken| {
            connect_fake_term_daemon(data_dir, daemon_state, shutdown)
        },
    )
    .await?;

    let project_root = fixture.dir.path.join("project-root");
    std::fs::create_dir_all(&project_root)?;
    drop(fixture.context.store.create_project(&NewProject {
        id: project_id,
        name: String::from("Term WS Close"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let cookie = redeem_owner_session_cookie(&fixture.context.store)?;

    let app = build_router(Arc::clone(&fixture.context));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_shutdown = CancellationToken::new();
    let app_shutdown = server_shutdown.clone();
    let server_task = tokio::spawn(async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move { app_shutdown.cancelled().await })
            .await;
        assert!(result.is_ok());
    });

    let mut ws = connect_terminal_ws(addr, &tab_id, &cookie).await?;
    let first_frame = timeout(Duration::from_secs(2), ws.next())
        .await?
        .ok_or("terminal websocket closed before initial snapshot")??;
    assert!(matches!(
        serde_json::from_str::<TermServerMessage>(first_frame.to_text()?)?,
        TermServerMessage::Snapshot { .. }
    ));

    tab_open.store(false, Ordering::SeqCst);
    trigger_close.notify_waiters();

    let mut saw_closed_message = false;
    let mut saw_ws_close = false;
    for _ in 0..8 {
        match timeout(Duration::from_secs(2), ws.next()).await? {
            Some(Ok(WsMessage::Text(text))) => {
                let parsed: TermServerMessage = serde_json::from_str(text.as_str())?;
                if parsed == TermServerMessage::Closed {
                    saw_closed_message = true;
                }
            }
            Some(Ok(WsMessage::Close(_))) | None => {
                saw_ws_close = true;
                break;
            }
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(Box::new(err)),
        }
    }
    assert!(saw_closed_message);
    assert!(saw_ws_close);

    drop(ws);
    server_shutdown.cancel();
    server_task.await?;
    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn closing_active_terminal_tab_sends_closed_frame_on_terminal_ws()
-> Result<(), Box<dyn Error>> {
    run_terminal_ws_close_scenario(
        "beamshift-term-ws-closed-frame",
        CloseStreamBehavior::SendClosedFrame,
    )
    .await
}

#[tokio::test]
async fn legacy_daemon_stream_eof_after_tab_removal_sends_closed_frame_on_terminal_ws()
-> Result<(), Box<dyn Error>> {
    run_terminal_ws_close_scenario(
        "beamshift-term-ws-legacy-eof",
        CloseStreamBehavior::CloseLegacyStreamEof,
    )
    .await
}
