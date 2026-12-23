// SPDX-License-Identifier: AGPL-3.0-only

use std::process;
use std::time::Duration;

use beamshift_daemon_protocol::frame::{FrameError, FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    DaemonCapabilities, HostCommandRequestWire, LEGACY_WIRE_COMPAT_VERSION, ServerEvent,
    TabMetaWire, VmToolchainWire,
};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::context::DaemonContext;
use crate::events::{ServerAttach, ServerSubscription};

const REPLACED_NOTICE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_FLUSH_LIMIT: Duration = Duration::from_secs(1);

pub struct AttachRequest {
    pub protocol_version: Option<u32>,
    pub server_id: String,
    pub toolchain: VmToolchainWire,
}

pub async fn serve(
    context: &DaemonContext,
    request: AttachRequest,
    reader: FrameReader<OwnedReadHalf>,
    mut writer: FrameWriter<OwnedWriteHalf>,
    shutdown: &CancellationToken,
) -> Result<(), FrameError> {
    if let Some(version) = request.protocol_version
        && version < LEGACY_WIRE_COMPAT_VERSION
    {
        warn!(
            server_protocol_version = version,
            min_protocol_version = LEGACY_WIRE_COMPAT_VERSION,
            "refusing server with unsupported legacy protocol version"
        );
        return writer
            .write(&ServerEvent::ProtocolMismatch {
                daemon_protocol_version: LEGACY_WIRE_COMPAT_VERSION,
                daemon_pid: process::id(),
            })
            .await;
    }
    let subscription = match context.relay.attach_server(request.server_id) {
        ServerAttach::Subscribed(subscription) => subscription,
        ServerAttach::AlreadyReplaced => {
            info!("a server that another server replaced tried to attach again");
            return notify_replaced(&mut writer).await;
        }
    };
    let session = AttachedSession {
        context,
        attach_seq: subscription.attach_seq,
    };
    session
        .serve(request.toolchain, subscription, reader, writer, shutdown)
        .await
}

struct AttachedSession<'a> {
    context: &'a DaemonContext,
    attach_seq: u64,
}

impl AttachedSession<'_> {
    async fn serve(
        &self,
        toolchain: VmToolchainWire,
        subscription: ServerSubscription,
        mut reader: FrameReader<OwnedReadHalf>,
        mut writer: FrameWriter<OwnedWriteHalf>,
        shutdown: &CancellationToken,
    ) -> Result<(), FrameError> {
        let ServerSubscription {
            mut events,
            replaced,
            overflowed,
            ..
        } = subscription;
        writer.write(&self.welcome(toolchain)).await?;
        info!("server attached");

        loop {
            let event = tokio::select! {
                biased;
                () = replaced.cancelled() => return notify_replaced(&mut writer).await,
                () = overflowed.cancelled() => return Ok(()),
                () = shutdown.cancelled() => return flush_queued_events(&mut events, &mut writer).await,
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
                () = expire_after_shutdown(shutdown) => {
                    info!("server stopped reading events during shutdown, closing its connection");
                    return Ok(());
                }
            }
        }
    }

    fn welcome(&self, toolchain: VmToolchainWire) -> ServerEvent {
        let pty = &self.context.pty;
        pty.update_toolchain(self.context.vm_toolchain(toolchain));
        let (live_tabs, background_boots) = pty.snapshot_attach_tabs();
        ServerEvent::Welcome {
            protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
            daemon_pid: process::id(),
            capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
            build_hash: Some(crate::DAEMON_BUILD_HASH.to_owned()),
            live_tabs: live_tabs.into_iter().map(TabMetaWire::from).collect(),
            background_boots: background_boots
                .into_iter()
                .map(TabMetaWire::from)
                .collect(),
            pending_host_commands: self
                .context
                .hostdo
                .attach_snapshot(self.attach_seq)
                .into_iter()
                .map(HostCommandRequestWire::from)
                .collect(),
        }
    }
}

impl Drop for AttachedSession<'_> {
    fn drop(&mut self) {
        if self.context.relay.detach_server(self.attach_seq) {
            self.context.hostdo.on_server_detached();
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

async fn flush_queued_events(
    events: &mut mpsc::Receiver<ServerEvent>,
    writer: &mut FrameWriter<OwnedWriteHalf>,
) -> Result<(), FrameError> {
    events.close();
    let flushed = timeout(SHUTDOWN_FLUSH_LIMIT, async {
        while let Some(event) = events.recv().await {
            writer.write(&event).await?;
        }
        Ok(())
    })
    .await;
    flushed.unwrap_or_else(|elapsed| {
        debug!(%elapsed, "server did not take the queued events before shutdown");
        Ok(())
    })
}

async fn expire_after_shutdown(shutdown: &CancellationToken) {
    shutdown.cancelled().await;
    sleep(SHUTDOWN_FLUSH_LIMIT).await;
}

async fn expire_after_replacement(replaced: &CancellationToken) {
    replaced.cancelled().await;
    sleep(REPLACED_NOTICE_TIMEOUT).await;
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
    use beamshift_daemon_protocol::frame::{FrameError, FrameReader, FrameWriter};
    use beamshift_daemon_protocol::protocol::{
        DaemonCapabilities, LEGACY_WIRE_COMPAT_VERSION, ServerEvent, VmToolchainWire,
    };
    use tokio::net::UnixStream;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::{AttachRequest, serve};
    use crate::context::DaemonContext;

    struct TestAttachClient {
        reader: FrameReader<UnixStream>,
        task: JoinHandle<Result<(), FrameError>>,
    }

    fn sample_toolchain() -> VmToolchainWire {
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        }
    }

    fn spawn_attach(
        context: &Arc<DaemonContext>,
        protocol_version: Option<u32>,
        server_id: &str,
        shutdown: &CancellationToken,
    ) -> Result<TestAttachClient, Box<dyn Error>> {
        let (server_stream, client_stream) = UnixStream::pair()?;
        let (read_half, write_half) = server_stream.into_split();
        let context = Arc::clone(context);
        let shutdown = shutdown.clone();
        let server_id = server_id.to_owned();
        let task = tokio::spawn(async move {
            serve(
                &context,
                AttachRequest {
                    protocol_version,
                    server_id,
                    toolchain: sample_toolchain(),
                },
                FrameReader::new(read_half),
                FrameWriter::new(write_half),
                &shutdown,
            )
            .await
        });
        Ok(TestAttachClient {
            reader: FrameReader::new(client_stream),
            task,
        })
    }

    #[tokio::test]
    async fn pre_v5_attach_receives_protocol_mismatch_without_replacing_live_server()
    -> Result<(), Box<dyn Error>> {
        let context = Arc::new(DaemonContext::new(PathBuf::from("/tmp/hostdo.sock")));
        let shutdown = CancellationToken::new();

        let mut live = spawn_attach(
            &context,
            Some(LEGACY_WIRE_COMPAT_VERSION),
            "live-srv",
            &shutdown,
        )?;
        let Some(ServerEvent::Welcome {
            protocol_version,
            capabilities,
            build_hash,
            ..
        }) = live.reader.read::<ServerEvent>().await?
        else {
            return Err("expected Welcome for v5 server".into());
        };
        assert_eq!(protocol_version, Some(LEGACY_WIRE_COMPAT_VERSION));
        assert_eq!(
            capabilities,
            Some(DaemonCapabilities::current_daemon().to_wire())
        );
        assert_eq!(build_hash.as_deref(), Some(crate::DAEMON_BUILD_HASH));
        assert!(!crate::DAEMON_BUILD_HASH.is_empty());

        let mut old = spawn_attach(&context, Some(4), "old-srv", &shutdown)?;
        old.task.await??;
        assert_eq!(
            old.reader.read::<ServerEvent>().await?,
            Some(ServerEvent::ProtocolMismatch {
                daemon_protocol_version: LEGACY_WIRE_COMPAT_VERSION,
                daemon_pid: std::process::id(),
            })
        );
        assert_eq!(old.reader.read::<ServerEvent>().await?, None);

        context.relay.publish(ChangeSignal::new(ChangeTopic::Tabs));
        assert_eq!(
            live.reader.read::<ServerEvent>().await?,
            Some(ServerEvent::TabsChanged)
        );

        let mut future = spawn_attach(&context, None, "future-srv", &shutdown)?;
        let Some(ServerEvent::Welcome {
            protocol_version, ..
        }) = future.reader.read::<ServerEvent>().await?
        else {
            return Err("expected Welcome for capability-only server".into());
        };
        assert_eq!(protocol_version, Some(LEGACY_WIRE_COMPAT_VERSION));
        assert_eq!(
            live.reader.read::<ServerEvent>().await?,
            Some(ServerEvent::Replaced)
        );

        shutdown.cancel();
        live.task.await??;
        future.task.await??;
        Ok(())
    }
}
