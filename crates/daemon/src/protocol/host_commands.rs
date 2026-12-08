// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::host_command::{
    HostCommandDecision, HostCommandId, HostCommandIdBlank, HostPrompt, HostPromptKind,
    NewHostCommandRequest, SecretAnswer,
};

use super::{HostCommandDecisionWire, HostCommandRequestWire, HostPromptKindWire, HostPromptWire};

impl From<NewHostCommandRequest> for HostCommandRequestWire {
    fn from(request: NewHostCommandRequest) -> Self {
        Self {
            id: request.id.as_str().to_owned(),
            vm_id: request.vm_id,
            project: request.project,
            cwd: request.cwd,
            description: request.description,
            reason: request.reason,
            command: request.command,
            detached: request.detached,
            prompt: request.prompt.map(|prompt| HostPromptWire {
                kind: prompt.kind.into(),
                text: prompt.text,
            }),
        }
    }
}

impl TryFrom<HostCommandRequestWire> for NewHostCommandRequest {
    type Error = HostCommandIdBlank;

    fn try_from(wire: HostCommandRequestWire) -> Result<Self, Self::Error> {
        Ok(Self {
            id: HostCommandId::new(&wire.id)?,
            vm_id: wire.vm_id,
            project: wire.project,
            cwd: wire.cwd,
            description: wire.description,
            reason: wire.reason,
            command: wire.command,
            detached: wire.detached,
            prompt: wire.prompt.map(|prompt| HostPrompt {
                kind: prompt.kind.into(),
                text: prompt.text,
            }),
        })
    }
}

impl From<HostPromptKind> for HostPromptKindWire {
    fn from(kind: HostPromptKind) -> Self {
        match kind {
            HostPromptKind::Input => Self::Input,
            HostPromptKind::Notification => Self::Notification,
        }
    }
}

impl From<HostPromptKindWire> for HostPromptKind {
    fn from(wire: HostPromptKindWire) -> Self {
        match wire {
            HostPromptKindWire::Input => Self::Input,
            HostPromptKindWire::Notification => Self::Notification,
        }
    }
}

impl From<HostCommandDecision> for HostCommandDecisionWire {
    fn from(decision: HostCommandDecision) -> Self {
        match decision {
            HostCommandDecision::Approve => Self::Approve,
            HostCommandDecision::Deny { reason } => Self::Deny { reason },
            HostCommandDecision::Answer(answer) => Self::Answer {
                answer: answer.expose().to_owned(),
            },
            HostCommandDecision::Acknowledge => Self::Acknowledge,
        }
    }
}

impl From<HostCommandDecisionWire> for HostCommandDecision {
    fn from(wire: HostCommandDecisionWire) -> Self {
        match wire {
            HostCommandDecisionWire::Approve => Self::Approve,
            HostCommandDecisionWire::Deny { reason } => Self::Deny { reason },
            HostCommandDecisionWire::Answer { answer } => Self::Answer(SecretAnswer::new(answer)),
            HostCommandDecisionWire::Acknowledge => Self::Acknowledge,
        }
    }
}
