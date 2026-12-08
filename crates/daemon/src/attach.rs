// SPDX-License-Identifier: AGPL-3.0-only

use std::process;
use std::time::Duration;

use beamshift_daemon::frame::{FrameError, FrameReader, FrameWriter};
use beamshift_daemon::protocol::{
    DAEMON_PROTOCOL_VERSION, ServerEvent, TabMetaWire, VmToolchainWire,
};
use beamshift_pty::PtyRuntime;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::events::{ServerAttach, ServerEventRelay, ServerSubscription};

const REPLACED_NOTICE_TIMEOUT: Duration = Duration::from_secs(1);

pub struct AttachRequest {
    pub protocol_version: u32,
    pub server_id: String,
    pub toolchain: VmToolchainWire,
}

pub async fn serve(
    pty: &PtyRuntime,
    relay: &ServerEventRelay,
    request: AttachRequest,
    mut reader: FrameReader<OwnedReadHalf>,
    mut writer: FrameWriter<OwnedWriteHalf>,
) -> Result<(), FrameError> {
    let daemon_pid = process::id();
    if request.protocol_version != DAEMON_PROTOCOL_VERSION {
        warn!(
            server_protocol_version = request.protocol_version,
            "refusing a server that speaks another protocol version"
        );
        return writer
            .write(&ServerEvent::ProtocolMismatch {
                daemon_protocol_version: DAEMON_PROTOCOL_VERSION,
                daemon_pid,
            })
            .await;
    }
    let ServerSubscription {
        mut events,
        replaced,
        overflowed,
    } = match relay.attach_server(request.server_id) {
        ServerAttach::Subscribed(subscription) => subscription,
        ServerAttach::AlreadyReplaced => {
            info!("a server that another server replaced tried to attach again");
            return notify_replaced(&mut writer).await;
        }
    };
    pty.update_toolchain(request.toolchain.into());
    let (live_tabs, background_boots) = pty.snapshot_attach_tabs();
    writer
        .write(&ServerEvent::Welcome {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            daemon_pid,
            live_tabs: live_tabs.into_iter().map(TabMetaWire::from).collect(),
            background_boots: background_boots
                .into_iter()
                .map(TabMetaWire::from)
                .collect(),
        })
        .await?;
    info!("server attached");

    loop {
        let event = tokio::select! {
            biased;
            () = replaced.cancelled() => return notify_replaced(&mut writer).await,
            () = overflowed.cancelled() => return Ok(()),
            event = events.recv() => {
                let Some(event) = event else {
                    info!("server event relay detached this server");
                    return Ok(());
                };
                event
            }
            frame = reader.read_frame() => {
                if frame?.is_none() {
                    info!("server detached, terminals keep running");
                    return Ok(());
                }
                warn!("ignoring a frame an attached server sent");
                continue;
            }
        };
        tokio::select! {
            written = writer.write(&event) => written?,
            () = overflowed.cancelled() => return Ok(()),
            () = expire_after_replacement(&replaced) => {
                info!("replaced server stopped reading events, closing its connection");
                return Ok(());
            }
        }
    }
}

async fn notify_replaced(writer: &mut FrameWriter<OwnedWriteHalf>) -> Result<(), FrameError> {
    info!("another server attached, detaching this one");
    match timeout(
        REPLACED_NOTICE_TIMEOUT,
        writer.write(&ServerEvent::Replaced),
    )
    .await
    {
        Ok(written) => written,
        Err(elapsed) => {
            debug!(%elapsed, "replaced server did not take the replacement notice");
            Ok(())
        }
    }
}

async fn expire_after_replacement(replaced: &CancellationToken) {
    replaced.cancelled().await;
    sleep(REPLACED_NOTICE_TIMEOUT).await;
}
