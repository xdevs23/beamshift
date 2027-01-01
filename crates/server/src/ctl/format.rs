// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ComponentKind, ComponentUpdateDecision, compare_component_hash};
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::control::{
    AuthorizeResponse, ServerStatus, TlsMode, format_component_rollout_warning_lines,
};

use super::{CommandOutput, CtlError};

pub(super) fn format_authorize_text(response: &AuthorizeResponse) -> CommandOutput {
    let stderr = if response.notices.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = response
            .notices
            .iter()
            .map(|notice| format!("beamshift-ctl: note: {notice}"))
            .collect();
        let mut text = lines.join("\n");
        text.push('\n');
        text
    };
    let mut lines = Vec::with_capacity(response.redeem_urls.len() + 1);
    lines.push(format_authorize_header(response));
    lines.extend(response.redeem_urls.iter().cloned());
    let mut stdout = lines.join("\n");
    stdout.push('\n');
    CommandOutput { stdout, stderr }
}

fn format_authorize_header(response: &AuthorizeResponse) -> String {
    let mut details = vec![format!("role: {}", response.role_name)];
    if let Some(label) = response.label.as_deref() {
        details.push(format!("label: {label}"));
    }
    if let Some(minutes) = response.ttl_mins {
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        details.push(format!("expires in {minutes} {unit}"));
    }
    let lead = match (response.single_use, response.redeem_urls.len() > 1) {
        (false, false) => "Open this reusable permanent link in your browser",
        (false, true) => "Open one of these reusable permanent links in your browser",
        (true, false) => "Open this one-time link in your browser",
        (true, true) => "Open one of these one-time links in your browser",
    };
    format!("{lead} ({}):", details.join(", "))
}

pub(super) fn format_status_text(status: &ServerStatus) -> String {
    let mut lines = vec![
        format!("beamshift-server is running (pid {})", status.pid),
        String::from("  Health: ok"),
        format!("  Version: {}", status.version),
        format!("  Web assets: {}", status.web_assets_hash),
    ];
    if !status.components.is_empty() {
        lines.push(String::from("  Components:"));
        for (name, hash) in status.components.iter() {
            if name == ComponentKind::Daemon.as_str()
                && let Some(running) = status.running_daemon_hash.as_deref()
            {
                match compare_component_hash(Some(running), Some(hash)) {
                    ComponentUpdateDecision::UpdateRequired => {
                        lines.push(format!(
                            "    {name}: {hash} (running: {running}, update available)"
                        ));
                    }
                    ComponentUpdateDecision::Unchanged | ComponentUpdateDecision::Missing => {
                        lines.push(format!("    {name}: {hash}"));
                    }
                }
            } else {
                lines.push(format!("    {name}: {hash}"));
            }
        }
    }
    if status.components.get_known(ComponentKind::Daemon).is_none()
        && let Some(running) = status.running_daemon_hash.as_deref()
    {
        lines.push(format!("  Running daemon: {running}"));
    }
    lines.extend(format_component_rollout_warning_lines(status));
    lines.push(format!("  Boot ID: {}", status.boot_id));
    lines.push(format!(
        "  Started: {}",
        format_started_at(status.started_at_ms)
    ));
    if status.bind_addr == status.bound_addr {
        lines.push(format!("  Bound: {}", status.bound_addr));
    } else {
        lines.push(format!(
            "  Bound: {} (configured: {})",
            status.bound_addr, status.bind_addr
        ));
    }
    if let Some(vm_bridge_addr) = status.vm_bridge_addr {
        lines.push(format!("  VM bridge: {vm_bridge_addr}"));
    }
    lines.push(format!("  TLS: {}", format_tls_mode(status.tls_mode)));
    match status.discovered_urls.as_slice() {
        [single] => lines.push(format!("  URL: {single}")),
        many if !many.is_empty() => {
            lines.push(String::from("  URLs:"));
            for url in many {
                lines.push(format!("    {url}"));
            }
        }
        _ => {}
    }
    lines.push(format!("  Data dir: {}", status.data_dir.display()));
    lines.push(format!(
        "  Control socket: {}",
        status.control_socket_path.display()
    ));
    lines.push(format!("  Log file: {}", status.log_path.display()));
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

const fn format_tls_mode(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Disabled => "disabled",
        TlsMode::SelfSigned => "self-signed",
        TlsMode::Tailscale => "tailscale",
    }
}

fn format_started_at(started_at_ms: i64) -> String {
    let nanos = time::Duration::milliseconds(started_at_ms).whole_nanoseconds();
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|timestamp| timestamp.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{started_at_ms} ms"))
}

pub(super) fn format_json<T: Serialize>(value: &T) -> Result<String, CtlError> {
    let mut encoded = serde_json::to_string_pretty(value).map_err(CtlError::EncodeJson)?;
    encoded.push('\n');
    Ok(encoded)
}
