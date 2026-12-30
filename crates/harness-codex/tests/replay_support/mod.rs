// SPDX-License-Identifier: AGPL-3.0-only

pub mod wire;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_agent_protocol::HarnessTurnEvent;
use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
use beamshift_harness::{
    DriverError, DriverTurnEvent, HarnessDriver, HarnessLayer, HarnessLayerError, HarnessManifest,
    HarnessManifestEntry, HarnessManifestError, SessionStartSpec, TurnEventSink,
};
use beamshift_registry::Registry;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[derive(Debug)]
pub enum ReplayError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Driver(DriverError),
    Layer(HarnessLayerError),
    Manifest(HarnessManifestError),
    InvalidId(InvalidHarnessId),
    MissingCodexDriver,
    RunnerFailed(String),
    EventStreamClosed,
    CommandChannelClosed,
    CancelReplyClosed(oneshot::error::RecvError),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Driver(err) => err.fmt(formatter),
            Self::Layer(err) => err.fmt(formatter),
            Self::Manifest(err) => err.fmt(formatter),
            Self::InvalidId(err) => err.fmt(formatter),
            Self::MissingCodexDriver => formatter.write_str("codex driver was not registered"),
            Self::RunnerFailed(message) => write!(formatter, "replay runner failed: {message}"),
            Self::EventStreamClosed => {
                formatter.write_str("turn event channel closed before expected event")
            }
            Self::CommandChannelClosed => {
                formatter.write_str("session command channel closed before sending command")
            }
            Self::CancelReplyClosed(err) => {
                write!(
                    formatter,
                    "cancel reply channel closed before completing: {err}"
                )
            }
        }
    }
}

impl Error for ReplayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Driver(err) => Some(err),
            Self::Layer(err) => Some(err),
            Self::Manifest(err) => Some(err),
            Self::InvalidId(err) => Some(err),
            Self::CancelReplyClosed(err) => Some(err),
            Self::MissingCodexDriver
            | Self::RunnerFailed(_)
            | Self::EventStreamClosed
            | Self::CommandChannelClosed => None,
        }
    }
}

impl From<std::io::Error> for ReplayError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for ReplayError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<DriverError> for ReplayError {
    fn from(err: DriverError) -> Self {
        Self::Driver(err)
    }
}

impl From<HarnessLayerError> for ReplayError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<HarnessManifestError> for ReplayError {
    fn from(err: HarnessManifestError) -> Self {
        Self::Manifest(err)
    }
}

impl From<InvalidHarnessId> for ReplayError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidId(err)
    }
}

impl From<oneshot::error::RecvError> for ReplayError {
    fn from(err: oneshot::error::RecvError) -> Self {
        Self::CancelReplyClosed(err)
    }
}

pub struct ReplaySandbox {
    root: PathBuf,
    project_dir: PathBuf,
    empty_mcp_path: PathBuf,
    capture_path: PathBuf,
    error_log_path: PathBuf,
    pub layer: HarnessLayer,
    pub codex_id: HarnessId,
}

impl ReplaySandbox {
    pub fn new(label: &str, fixture_name: &str) -> Result<Self, ReplayError> {
        let root =
            std::env::temp_dir().join(format!("beamshift-codex-replay-{label}-{}", Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let project_dir = root.join("project");
        fs::create_dir(&project_dir)?;

        let empty_mcp_path = root.join("empty-mcp.json");
        fs::write(&empty_mcp_path, r#"{"mcpServers":{}}"#)?;

        let capture_path = root.join("captured-client.ndjson");
        let error_log_path = root.join("runner-error.log");
        let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let fixture_path = tests_dir.join("fixtures").join(fixture_name);
        fs::write(
            root.join("fixture.path"),
            format!("{}\n", fixture_path.display()),
        )?;
        let runner_path = tests_dir.join("replay_support").join("codex_replay.sh");
        let script_path = root.join("codex-replay");
        symlink(&runner_path, &script_path)?;

        let codex_id = HarnessId::parse("codex")?;
        let manifest = HarnessManifest::new(
            BTreeMap::from([(
                codex_id.clone(),
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(script_path.to_string_lossy().into_owned()),
                },
            )]),
            BTreeMap::new(),
        )?;
        let mut registry = Registry::new();
        beamshift_harness_codex::register::register(&mut registry);
        let layer = HarnessLayer::from_registry(&registry, manifest)?;

        Ok(Self {
            root,
            project_dir,
            empty_mcp_path,
            capture_path,
            error_log_path,
            layer,
            codex_id,
        })
    }

    pub fn driver(&self) -> Result<Arc<dyn HarnessDriver>, ReplayError> {
        self.layer
            .get(&self.codex_id)
            .ok_or(ReplayError::MissingCodexDriver)
    }

    pub fn project_cwd(&self) -> String {
        self.project_dir.to_string_lossy().into_owned()
    }

    pub fn session_spec(&self) -> SessionStartSpec {
        SessionStartSpec {
            harness: self.codex_id.clone(),
            cwd: self.project_cwd(),
            session_dir: self.root.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: "gpt-6.1-sol".to_owned(),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: Some(self.empty_mcp_path.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
        }
    }

    pub fn assert_no_runner_error(&self) -> Result<(), ReplayError> {
        match fs::read_to_string(&self.error_log_path) {
            Ok(contents) => {
                let trimmed = contents.trim();
                if trimmed.is_empty() {
                    Ok(())
                } else {
                    Err(ReplayError::RunnerFailed(trimmed.to_owned()))
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(ReplayError::Io(err)),
        }
    }

    pub fn captured_lines(&self) -> Result<Vec<String>, ReplayError> {
        let raw = fs::read_to_string(&self.capture_path)?;
        Ok(raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub async fn collect_events_until<F>(
        &self,
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
        turn_id: &str,
        stop: F,
    ) -> Result<Vec<HarnessTurnEvent>, ReplayError>
    where
        F: Fn(&HarnessTurnEvent) -> bool,
    {
        let mut collected = Vec::new();
        while let Some(envelope) = rx.recv().await {
            assert_eq!(envelope.turn_id, turn_id);
            let done = stop(&envelope.event);
            collected.push(envelope.event);
            if done {
                return Ok(collected);
            }
        }
        self.assert_no_runner_error()?;
        Err(ReplayError::EventStreamClosed)
    }

    pub async fn collect_turn_events(
        &self,
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
        turn_id: &str,
    ) -> Result<Vec<HarnessTurnEvent>, ReplayError> {
        self.collect_events_until(rx, turn_id, |event| {
            matches!(
                event,
                HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
            )
        })
        .await
    }
}

impl Drop for ReplaySandbox {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.root)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.root.display());
        }
    }
}

struct EventCollector {
    tx: mpsc::UnboundedSender<DriverTurnEvent>,
}

impl TurnEventSink for EventCollector {
    fn emit(&self, event: DriverTurnEvent) {
        if self.tx.send(event).is_err() {
            eprintln!("replay test dropped event receiver");
        }
    }

    fn update_commands(&self, commands: Vec<beamshift_contracts::SlashCommandDescriptor>) {
        eprintln!("replay test received {} commands", commands.len());
    }
}

pub fn event_sink_pair() -> (
    Arc<dyn TurnEventSink>,
    mpsc::UnboundedReceiver<DriverTurnEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(EventCollector { tx }), rx)
}
