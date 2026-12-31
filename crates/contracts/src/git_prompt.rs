// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitPromptOperationWire {
    Clone,
    Fetch,
    Pull,
    Push,
    #[serde(other)]
    Unknown,
}

impl GitPromptOperationWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clone => "clone",
            Self::Fetch => "fetch",
            Self::Pull => "pull",
            Self::Push => "push",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GitPromptKind {
    HostKeyConfirm {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    Confirm,
    Notice,
    Secret,
    Text,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPromptRecord {
    pub id: String,
    pub operation: GitPromptOperationWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub kind: GitPromptKind,
    pub prompt: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPromptListResponse {
    #[serde(default)]
    pub prompts: Vec<GitPromptRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitPromptRespondActionWire {
    Submit,
    Cancel,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPromptRespondRequest {
    pub action: GitPromptRespondActionWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl fmt::Debug for GitPromptRespondRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value_debug: Option<&str> = self.value.as_ref().map(|_| "<redacted>");
        formatter
            .debug_struct("GitPromptRespondRequest")
            .field("action", &self.action)
            .field("value", &value_debug)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPromptRespondResponse {
    pub id: String,
    pub action: GitPromptRespondActionWire,
}

#[cfg(test)]
mod tests {
    use super::{
        GitPromptKind, GitPromptListResponse, GitPromptOperationWire, GitPromptRecord,
        GitPromptRespondActionWire, GitPromptRespondRequest, GitPromptRespondResponse,
    };

    #[test]
    fn respond_request_debug_redacts_secret_value() {
        let secret = "super-secret-passphrase-999";
        let req = GitPromptRespondRequest {
            action: GitPromptRespondActionWire::Submit,
            value: Some(secret.to_owned()),
        };
        let rendered = format!("{req:?}");
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn git_prompt_wire_roundtrip_preserves_host_key_fields() -> Result<(), serde_json::Error> {
        let record = GitPromptRecord {
            id: String::from("prompt-1"),
            operation: GitPromptOperationWire::Clone,
            project_id: None,
            target: Some(String::from("git@github.com:org/repo.git")),
            kind: GitPromptKind::HostKeyConfirm {
                host: Some(String::from("github.com (74.161.57.176)")),
                key_type: Some(String::from("ED25519")),
                fingerprint: Some(String::from(
                    "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s",
                )),
            },
            prompt: String::from("Are you sure you want to continue connecting?"),
            created_at: 1_700_000_000_000,
        };
        let payload = GitPromptListResponse {
            prompts: vec![record.clone()],
        };
        let encoded = serde_json::to_string(&payload)?;
        let decoded: GitPromptListResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.prompts, vec![record]);

        let resp = GitPromptRespondResponse {
            id: String::from("prompt-1"),
            action: GitPromptRespondActionWire::Submit,
        };
        let resp_json = serde_json::to_string(&resp)?;
        let resp_back: GitPromptRespondResponse = serde_json::from_str(&resp_json)?;
        assert_eq!(resp_back, resp);
        Ok(())
    }

    #[test]
    fn unknown_git_prompt_kind_deserializes_gracefully() -> Result<(), serde_json::Error> {
        let decoded: GitPromptKind = serde_json::from_str(r#"{"kind":"future-kind"}"#)?;
        assert_eq!(decoded, GitPromptKind::Unknown);
        Ok(())
    }
}
