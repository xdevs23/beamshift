// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::path::Path;

use beamshift_harness::{
    DriverError, SessionStartSpec, inject_beamshift_mcp_config_env, resolve_mcp_config_path,
    validate_beamshift_mcp_config_path,
};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};

use crate::descriptor::CODEX_DESCRIPTOR;
use crate::protocol::non_empty_trimmed;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CodexThreadConfig {
    pub(crate) mcp_servers: BTreeMap<String, CodexMcpServerConfig>,
    pub(crate) disable_multi_agent: bool,
}

impl CodexThreadConfig {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty() && !self.disable_multi_agent
    }
}

const DISABLED_MULTI_AGENT_FEATURES: &[&str] = &["features.multi_agent", "features.multi_agent_v2"];

impl Serialize for CodexThreadConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let feature_entries = if self.disable_multi_agent {
            DISABLED_MULTI_AGENT_FEATURES
        } else {
            &[]
        };
        let len = self.mcp_servers.len() + feature_entries.len();
        let mut map = serializer.serialize_map(Some(len))?;
        for key in feature_entries {
            map.serialize_entry(key, &false)?;
        }
        for (name, server) in &self.mcp_servers {
            let key = format!("mcp_servers.{name}");
            map.serialize_entry(&key, server)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum CodexMcpServerConfig {
    Stdio {
        command: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    Http {
        url: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        http_headers: BTreeMap<String, String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, McpServerEntry>,
}

#[derive(Deserialize)]
struct McpServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

pub(crate) fn build_thread_config(
    spec: &SessionStartSpec,
) -> Result<Option<CodexThreadConfig>, DriverError> {
    let mcp_path = (!spec.disable_tools)
        .then(|| {
            resolve_mcp_config_path(
                spec.mcp_config_path.as_deref(),
                CODEX_DESCRIPTOR.mcp_config_env_var,
            )
        })
        .flatten();
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
    build_thread_config_from_path(mcp_path.as_deref(), beamshift_mcp, spec.disable_subagents)
}

pub(crate) fn build_thread_config_from_path(
    mcp_path: Option<&str>,
    beamshift_mcp_config_path: Option<&str>,
    disable_subagents: bool,
) -> Result<Option<CodexThreadConfig>, DriverError> {
    let mut mcp_servers = match mcp_path {
        Some(path) => parse_mcp_servers_file(Path::new(path))?,
        None => BTreeMap::new(),
    };
    if let Some(cred_path) = validate_beamshift_mcp_config_path(beamshift_mcp_config_path)? {
        for (name, server) in &mut mcp_servers {
            if let CodexMcpServerConfig::Stdio { command, env, .. } = server {
                inject_beamshift_mcp_config_env(name, command, env, cred_path);
            }
        }
    }
    let config = CodexThreadConfig {
        mcp_servers,
        disable_multi_agent: disable_subagents,
    };
    if config.is_empty() {
        Ok(None)
    } else {
        Ok(Some(config))
    }
}

pub(crate) fn parse_mcp_servers_json(
    raw: &str,
) -> Result<BTreeMap<String, CodexMcpServerConfig>, DriverError> {
    let parsed: McpConfigFile =
        serde_json::from_str(raw).map_err(|source| DriverError::Deserialize { source })?;
    parsed
        .mcp_servers
        .into_iter()
        .map(|(name, entry)| {
            if name.trim().is_empty() {
                return Err(DriverError::Protocol {
                    message: "mcp server config contains an empty server name".to_owned(),
                });
            }
            let command = entry.command.as_deref().and_then(non_empty_trimmed);
            let url = entry.url.as_deref().and_then(non_empty_trimmed);
            let cwd = entry.cwd.as_deref().and_then(non_empty_trimmed);
            let config = match (command, url) {
                (Some(command), None) => CodexMcpServerConfig::Stdio {
                    command,
                    args: entry.args,
                    env: entry.env,
                    cwd,
                },
                (None, Some(url)) => CodexMcpServerConfig::Http {
                    url,
                    http_headers: entry.headers,
                },
                (Some(_), Some(_)) => {
                    return Err(DriverError::Protocol {
                        message: format!(
                            "mcp server '{name}' must not specify both command and url"
                        ),
                    });
                }
                (None, None) => {
                    return Err(DriverError::Protocol {
                        message: format!("mcp server '{name}' must specify either command or url"),
                    });
                }
            };
            Ok((name, config))
        })
        .collect()
}

fn parse_mcp_servers_file(
    path: &Path,
) -> Result<BTreeMap<String, CodexMcpServerConfig>, DriverError> {
    let content = std::fs::read_to_string(path).map_err(|source| DriverError::Io {
        context: "read mcp config file",
        source,
    })?;
    parse_mcp_servers_json(&content)
}
