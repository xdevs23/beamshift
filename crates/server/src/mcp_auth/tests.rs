// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_core::board::{TaskId, TaskStatus};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject, McpTabScope};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner, TabState};
use beamshift_guest_wire::McpBridgeConfig;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use uuid::Uuid;

use crate::guest_credentials::{GuestCredentials, GuestService};

use super::{
    JWT_ISSUER, JwtClaims, McpAuthError, McpSigningKey, McpTokenBroker, SIGNING_KEY_LEN,
    SessionRegistration, SessionRegistry, SignedMcpToken, mint_jwt, verify_jwt,
};

fn test_signing_key(seed: u8) -> McpSigningKey {
    McpSigningKey([seed; SIGNING_KEY_LEN])
}

fn sample_principal() -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-test-1"),
        McpSubject::Tab(TabId::new("tab-1")),
        ProjectId::new("proj-1"),
        McpRole::ManualSession,
        String::from("claude"),
    )
}

fn sample_claims(iss: &str) -> JwtClaims {
    let principal = sample_principal();
    JwtClaims {
        iss: iss.to_owned(),
        jti: principal.jti,
        sub: principal.sub.to_string(),
        project_id: principal.project_id.as_str().to_owned(),
        role: principal.role.as_str().to_owned(),
        role_id: None,
        link_id: None,
        author_label: principal.author_label,
        perms: principal
            .permissions
            .iter()
            .map(|permission| permission.as_str().to_owned())
            .collect(),
        tracks: principal
            .allowed_tracks
            .iter()
            .map(|track| track.as_str().to_owned())
            .collect(),
        target_statuses: principal
            .allowed_target_statuses
            .iter()
            .map(|status| status.as_str().to_owned())
            .collect(),
        subtask_target_statuses: Some(
            principal
                .allowed_subtask_target_statuses
                .iter()
                .map(|status| status.as_str().to_owned())
                .collect(),
        ),
        task_id: None,
        subagent_depth: 0,
        iat: 1_700_000_000,
    }
}

#[test]
fn mint_and_verify_roundtrips_principal() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(0x42);
    let expected = sample_principal();
    let signed = mint_jwt(&key, &expected)?;
    let verified = verify_jwt(&key, signed.as_str())?;
    assert_eq!(verified, expected);
    Ok(())
}

#[test]
fn mint_and_verify_roundtrips_scoped_task_id() -> Result<(), McpAuthError> {
    let key = test_signing_key(0x43);
    let expected = McpPrincipal::for_role(
        String::from("jti-orch-1"),
        McpSubject::Tab(TabId::new("tab-orch")),
        ProjectId::new("proj-1"),
        McpRole::OrchestratedAgent,
        String::from("Worker"),
    )
    .with_scoped_task(TaskId::new(42));
    let signed = mint_jwt(&key, &expected)?;
    let verified = verify_jwt(&key, signed.as_str())?;
    assert_eq!(verified.scoped_task_id, Some(TaskId::new(42)));
    assert_eq!(verified, expected);
    Ok(())
}

#[test]
fn debug_redacts_signing_key_and_signed_token() {
    let key = test_signing_key(0xAB);
    let token = SignedMcpToken(String::from("secret.jwt.token"));
    let key_debug = format!("{key:?}");
    let token_debug = format!("{token:?}");
    assert_eq!(key_debug, "McpSigningKey(<redacted>)");
    assert_eq!(token_debug, "SignedMcpToken(<redacted>)");
    assert!(!token_debug.contains("secret.jwt.token"));
}

#[test]
fn rejects_alg_none_unsigned_token() -> Result<(), Box<dyn Error>> {
    #[derive(Serialize)]
    struct NoneHeader<'a> {
        alg: &'a str,
        typ: &'a str,
    }

    let key = test_signing_key(0x42);
    let header_json = serde_json::to_vec(&NoneHeader {
        alg: "none",
        typ: "JWT",
    })?;
    let claims_json = serde_json::to_vec(&sample_claims(JWT_ISSUER))?;
    let forged = format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(header_json),
        URL_SAFE_NO_PAD.encode(claims_json)
    );
    let outcome = verify_jwt(&key, &forged);
    assert!(matches!(outcome, Err(McpAuthError::InvalidHeader)));
    Ok(())
}

#[test]
fn rejects_hs384_algorithm_confusion() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(0x42);
    let claims = sample_claims(JWT_ISSUER);
    let hs384_token = encode(
        &Header::new(Algorithm::HS384),
        &claims,
        &EncodingKey::from_secret(&key.0),
    )?;
    let outcome = verify_jwt(&key, &hs384_token);
    assert!(matches!(outcome, Err(McpAuthError::InvalidHeader)));
    Ok(())
}

#[test]
fn rejects_wrong_signing_key_signature() -> Result<(), Box<dyn Error>> {
    let signing_key = test_signing_key(0x11);
    let other_key = test_signing_key(0x22);
    let signed = mint_jwt(&signing_key, &sample_principal())?;
    let outcome = verify_jwt(&other_key, signed.as_str());
    assert!(matches!(outcome, Err(McpAuthError::InvalidSignature)));
    Ok(())
}

#[test]
fn rejects_tampered_claims_payload() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(0x42);
    let signed = mint_jwt(&key, &sample_principal())?;
    let parts: Vec<&str> = signed.as_str().split('.').collect();
    assert_eq!(parts.len(), 3);
    let mut tampered_claims = sample_claims(JWT_ISSUER);
    tampered_claims.project_id = String::from("proj-other");
    let tampered_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&tampered_claims)?);
    let tampered = format!("{}.{}.{}", parts[0], tampered_b64, parts[2]);
    let outcome = verify_jwt(&key, &tampered);
    assert!(matches!(outcome, Err(McpAuthError::InvalidSignature)));
    Ok(())
}

#[test]
fn rejects_wrong_issuer() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(0x42);
    let claims = sample_claims("other-issuer");
    let token = encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(&key.0),
    )?;
    let outcome = verify_jwt(&key, &token);
    assert!(matches!(outcome, Err(McpAuthError::InvalidClaims)));
    Ok(())
}

#[test]
fn rejects_missing_required_claims() -> Result<(), Box<dyn Error>> {
    #[derive(Serialize)]
    struct MissingJtiClaims<'a> {
        iss: &'a str,
        sub: &'a str,
        project_id: &'a str,
        role: &'a str,
        author_label: &'a str,
        perms: Vec<&'a str>,
        tracks: Vec<&'a str>,
        target_statuses: Vec<&'a str>,
        iat: i64,
    }

    let key = test_signing_key(0x42);
    let claims = MissingJtiClaims {
        iss: JWT_ISSUER,
        sub: "tab:tab-1",
        project_id: "proj-1",
        role: "manual_session",
        author_label: "claude",
        perms: Vec::new(),
        tracks: Vec::new(),
        target_statuses: Vec::new(),
        iat: 1_700_000_000,
    };
    let token = encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(&key.0),
    )?;
    let outcome = verify_jwt(&key, &token);
    assert!(matches!(outcome, Err(McpAuthError::InvalidClaims)));
    Ok(())
}

#[test]
fn jwt_round_trip_preserves_subtask_target_statuses() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(7);
    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        ProjectId::new("proj-1"),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );
    let token = mint_jwt(&key, &pm)?;
    let decoded = verify_jwt(&key, token.as_str())?;
    assert!(decoded.allows_target_status(TaskStatus::Recorded));
    assert!(!decoded.allows_subtask_target_status(TaskStatus::Recorded));
    assert!(!decoded.allows_target_status(TaskStatus::Done));
    assert!(decoded.allows_subtask_target_status(TaskStatus::Done));

    let manual = McpPrincipal::for_role(
        String::from("jti-manual"),
        McpSubject::ManagerConversation(ConversationId::new(2)),
        ProjectId::new("proj-1"),
        McpRole::ManualSession,
        String::from("Manual"),
    );
    let manual_token = mint_jwt(&key, &manual)?;
    let decoded_manual = verify_jwt(&key, manual_token.as_str())?;
    assert!(!decoded_manual.allows_target_status(TaskStatus::Recorded));
    assert!(!decoded_manual.allows_subtask_target_status(TaskStatus::Recorded));
    assert!(!decoded_manual.allows_target_status(TaskStatus::Done));
    assert!(decoded_manual.allows_subtask_target_status(TaskStatus::Done));

    let orchestrated = McpPrincipal::for_role(
        String::from("jti-orchestrated"),
        McpSubject::ManagerConversation(ConversationId::new(3)),
        ProjectId::new("proj-1"),
        McpRole::OrchestratedAgent,
        String::from("Worker"),
    );
    let orchestrated_token = mint_jwt(&key, &orchestrated)?;
    let decoded_orchestrated = verify_jwt(&key, orchestrated_token.as_str())?;
    assert!(!decoded_orchestrated.allows_target_status(TaskStatus::Recorded));
    assert!(!decoded_orchestrated.allows_subtask_target_status(TaskStatus::Recorded));
    assert!(!decoded_orchestrated.allows_target_status(TaskStatus::Done));
    assert!(!decoded_orchestrated.allows_subtask_target_status(TaskStatus::Done));
    Ok(())
}

#[test]
fn rejects_unexpected_typ_header() -> Result<(), Box<dyn Error>> {
    let key = test_signing_key(0x42);
    let mut header = Header::new(Algorithm::HS256);
    header.typ = Some(String::from("at+jwt"));
    let token = encode(
        &header,
        &sample_claims(JWT_ISSUER),
        &EncodingKey::from_secret(&key.0),
    )?;
    let outcome = verify_jwt(&key, &token);
    assert!(matches!(outcome, Err(McpAuthError::InvalidHeader)));
    Ok(())
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up MCP auth test temp dir"
            );
        }
    }
}

#[tokio::test]
async fn broker_provisions_authenticates_and_revokes_tab_and_manager_sessions()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-mcp-broker")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x55),
        credentials.handle(),
    );

    let tab_id = TabId::new("tab-mcp-1");
    let project_id = ProjectId::new("proj-mcp-1");
    let tab_file = broker
        .provision_tab(
            &tab_id,
            &project_id,
            McpTabScope::ManualSession,
            String::from("manual-agent"),
            None,
        )
        .await?;
    let tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_file)?)?;
    assert_eq!(
        tab_cfg.events_url.as_deref(),
        Some("http://host.internal:8787/api/mcp/board-events")
    );
    assert_eq!(tab_cfg.notify_enabled, Some(true));
    let tab_principal = broker.authenticate(&tab_cfg.token)?;
    assert_eq!(tab_principal.project_id, project_id);
    assert_eq!(tab_principal.sub, McpSubject::Tab(tab_id.clone()));
    assert_eq!(tab_principal.scoped_task_id, None);

    broker.release_tab(&tab_id).await;
    assert!(!tab_file.exists());
    assert!(matches!(
        broker.authenticate(&tab_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    let orch_tab_id = TabId::new("tab-orch-1");
    let orch_task_id = TaskId::new(77);
    let orch_file = broker
        .provision_tab(
            &orch_tab_id,
            &project_id,
            McpTabScope::OrchestratedAgent(orch_task_id),
            String::from("worker"),
            None,
        )
        .await?;
    let orch_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&orch_file)?)?;
    assert_eq!(
        orch_cfg.events_url.as_deref(),
        Some("http://host.internal:8787/api/mcp/board-events")
    );
    assert_eq!(orch_cfg.notify_enabled, Some(true));
    let orch_principal = broker.authenticate(&orch_cfg.token)?;
    assert_eq!(orch_principal.role, McpRole::OrchestratedAgent);
    assert_eq!(orch_principal.scoped_task_id, Some(orch_task_id));

    broker.bind_vm(&orch_tab_id, "vm-orch-1").await;
    assert!(broker.has_vm_session("vm-orch-1"));
    let still_valid = broker.authenticate(&orch_cfg.token)?;
    assert_eq!(still_valid.scoped_task_id, Some(orch_task_id));
    broker.revoke_vm("vm-orch-1").await;
    assert!(matches!(
        broker.authenticate(&orch_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    let conv_id = ConversationId::new(17);
    let mgr_file = broker
        .provision_manager_conversation(conv_id, &project_id, None)
        .await?;
    let mgr_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mgr_file)?)?;
    assert_eq!(
        mgr_cfg.events_url.as_deref(),
        Some("http://host.internal:8787/api/mcp/board-events")
    );
    assert_eq!(mgr_cfg.notify_enabled, Some(false));
    let mgr_principal = broker.authenticate(&mgr_cfg.token)?;
    assert_eq!(mgr_principal.role, McpRole::ProjectManager);
    assert_eq!(mgr_principal.sub, McpSubject::ManagerConversation(conv_id));

    broker.revoke_conversation(conv_id).await;
    assert!(!mgr_file.exists());
    assert!(matches!(
        broker.authenticate(&mgr_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    credentials.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reconcile_live_tabs_then_sweep_stale_manager_files_preserves_kept_tabs()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-mcp-reconcile-sweep")?;
    let creds_root = temp.path.join("guest-credentials");
    let credentials = GuestCredentials::start(creds_root.clone()).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x77),
        credentials.handle(),
    );

    let tab_id = TabId::new("tab-booting-1");
    let project_id = ProjectId::new("proj-mcp-2");
    let tab_file = broker
        .provision_tab(
            &tab_id,
            &project_id,
            McpTabScope::ManualSession,
            String::from("manual-agent"),
            None,
        )
        .await?;
    let stale_conv_file = broker
        .provision_manager_conversation(ConversationId::new(91), &project_id, None)
        .await?;
    credentials.shutdown().await;

    let legacy_mcp_dir = temp.path.join(GuestService::Mcp.legacy_dir_name());
    fs::create_dir_all(&legacy_mcp_dir)?;
    let stale_legacy_manager = legacy_mcp_dir.join("manager-105.json");
    fs::write(&stale_legacy_manager, b"{\"url\":\"\",\"token\":\"old\"}")?;

    let restarted_creds = GuestCredentials::start(creds_root).await?;
    let restarted_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x77),
        restarted_creds.handle(),
    );
    let live_tab = TabMeta {
        id: tab_id.clone(),
        owner: TabOwner::Project(project_id),
        kind: TabKind::Vm,
        label: String::from("claude"),
        entrypoint: Some(String::from("claude")),
        vm_id: None,
        workdir: None,
        title: None,
        state: TabState::Running,
        created_at: 1_700_000_000,
    };
    let kept_tab = tab_id.clone();
    restarted_broker
        .reconcile_live_tabs(&[live_tab], move || HashSet::from([kept_tab.clone()]))
        .await;

    fs::write(&stale_conv_file, b"{\"url\":\"\",\"token\":\"stale-conv\"}")?;
    fs::create_dir_all(&legacy_mcp_dir)?;
    fs::write(
        &stale_legacy_manager,
        b"{\"url\":\"\",\"token\":\"stale-mgr\"}",
    )?;

    restarted_broker.sweep_stale_manager_files().await;

    assert!(tab_file.exists());
    assert!(!stale_conv_file.exists());
    assert!(!stale_legacy_manager.exists());
    assert!(!legacy_mcp_dir.exists());

    restarted_creds.shutdown().await;
    Ok(())
}

#[test]
fn stale_write_seq_does_not_clobber_newer_session_registration() {
    let mut registry = SessionRegistry::default();
    let tab_id = TabId::new("tab-race");
    let project_id = ProjectId::new("proj-race");
    let vm_id = "vm-race";

    registry.register_vm_session(
        &tab_id,
        vm_id,
        SessionRegistration {
            jti: String::from("jti-newer"),
            subject: McpSubject::Vm(vm_id.to_owned()),
            role: McpRole::ManualSession,
            access_binding: super::LiveAccessBinding::Unconstrained,
            scoped_task_id: None,
            subagent_depth: 0,
            project_id: project_id.clone(),
            write_seq: 10,
        },
    );
    registry.register_vm_session(
        &tab_id,
        vm_id,
        SessionRegistration {
            jti: String::from("jti-stale"),
            subject: McpSubject::Vm(vm_id.to_owned()),
            role: McpRole::ManualSession,
            access_binding: super::LiveAccessBinding::Unconstrained,
            scoped_task_id: None,
            subagent_depth: 0,
            project_id: project_id.clone(),
            write_seq: 4,
        },
    );
    assert_eq!(
        registry.jti_by_vm.get(vm_id).map(String::as_str),
        Some("jti-newer")
    );
    assert!(registry.by_jti.contains_key("jti-newer"));
    assert!(!registry.by_jti.contains_key("jti-stale"));

    let conv_id = ConversationId::new(8);
    registry.register_manager_conversation(
        conv_id,
        SessionRegistration {
            jti: String::from("mgr-newer"),
            subject: McpSubject::ManagerConversation(conv_id),
            role: McpRole::ProjectManager,
            access_binding: super::LiveAccessBinding::Unconstrained,
            scoped_task_id: None,
            subagent_depth: 0,
            project_id: project_id.clone(),
            write_seq: 12,
        },
    );
    registry.register_manager_conversation(
        conv_id,
        SessionRegistration {
            jti: String::from("mgr-stale"),
            subject: McpSubject::ManagerConversation(conv_id),
            role: McpRole::ProjectManager,
            access_binding: super::LiveAccessBinding::Unconstrained,
            scoped_task_id: None,
            subagent_depth: 0,
            project_id,
            write_seq: 9,
        },
    );
    assert_eq!(
        registry.jti_by_manager.get(&conv_id).map(String::as_str),
        Some("mgr-newer")
    );
    assert!(!registry.by_jti.contains_key("mgr-stale"));
}

#[derive(Debug)]
enum SubagentAuthTestError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Jwt(jsonwebtoken::errors::Error),
    Credentials(crate::guest_credentials::GuestCredentialsError),
    Auth(McpAuthError),
}

impl std::fmt::Display for SubagentAuthTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Jwt(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::Auth(err) => err.fmt(formatter),
        }
    }
}

impl Error for SubagentAuthTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::Json(source) => Some(source),
            Self::Jwt(source) => Some(source),
            Self::Credentials(source) => Some(source),
            Self::Auth(source) => Some(source),
        }
    }
}

impl From<std::io::Error> for SubagentAuthTestError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for SubagentAuthTestError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<jsonwebtoken::errors::Error> for SubagentAuthTestError {
    fn from(error: jsonwebtoken::errors::Error) -> Self {
        Self::Jwt(error)
    }
}

impl From<crate::guest_credentials::GuestCredentialsError> for SubagentAuthTestError {
    fn from(error: crate::guest_credentials::GuestCredentialsError) -> Self {
        Self::Credentials(error)
    }
}

impl From<McpAuthError> for SubagentAuthTestError {
    fn from(error: McpAuthError) -> Self {
        Self::Auth(error)
    }
}

#[tokio::test]
async fn subagent_provision_authenticates_attenuated_principal_and_rejects_escalation()
-> Result<(), SubagentAuthTestError> {
    use std::collections::BTreeSet;

    use beamshift_core::board::TaskTrack;
    use beamshift_core::mcp_auth::{McpPermission, SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentAttenuationError, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-subagent-attenuate")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x66),
        credentials.handle(),
    );

    let project_id = ProjectId::new("proj-sub-auth");
    let parent_conv = ConversationId::new(101);
    let subagent_dir = temp.path.join("session-101-mcp");

    let parent_file = broker
        .provision_manager_conversation(parent_conv, &project_id, None)
        .await?;
    let parent_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&parent_file)?)?;
    let parent_principal = broker.authenticate(&parent_cfg.token)?;

    let escalation = broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: parent_principal.clone(),
                parent_conversation_id: parent_conv,
                subagent_id: SubagentId::new(999),
                author_label: String::from("Escalated"),
                attenuation: SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::BoardEvidenceWrite])),
                    ..SubagentAttenuation::default()
                },
            },
            &subagent_dir,
        )
        .await;
    assert!(matches!(
        escalation,
        Err(McpAuthError::Attenuation(
            SubagentAttenuationError::PermissionEscalation(McpPermission::BoardEvidenceWrite)
        ))
    ));
    assert!(!subagent_dir.join("subagent-999.json").exists());

    let sub1_id = SubagentId::new(11);
    let sub1_file = broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: parent_principal,
                parent_conversation_id: parent_conv,
                subagent_id: sub1_id,
                author_label: String::from("Researcher"),
                attenuation: SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([
                        McpPermission::BoardTasksRead,
                        McpPermission::SubagentsManage,
                    ])),
                    allow_nested_subagents: true,
                    allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
                    allowed_target_statuses: Some(BTreeSet::from([TaskStatus::InReview])),
                    allowed_subtask_target_statuses: Some(BTreeSet::from([TaskStatus::Done])),
                    scoped_task_id: Some(TaskId::new(174)),
                },
            },
            &subagent_dir,
        )
        .await?;
    let sub1_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&sub1_file)?)?;
    assert_eq!(sub1_cfg.notify_enabled, Some(false));

    let sub1_principal = broker.authenticate(&sub1_cfg.token)?;
    assert_eq!(sub1_principal.sub, McpSubject::Subagent(sub1_id));
    assert_eq!(sub1_principal.project_id, project_id);
    assert_eq!(sub1_principal.subagent_depth, 1);
    assert_eq!(sub1_principal.scoped_task_id, Some(TaskId::new(174)));
    assert_eq!(
        sub1_principal.permissions,
        BTreeSet::from([
            McpPermission::BoardTasksRead,
            McpPermission::SubagentsManage,
            McpPermission::SubagentSubmitResult,
        ])
    );
    assert!(!sub1_principal.has_permission(McpPermission::BoardTasksCreate));
    assert!(!sub1_principal.has_permission(McpPermission::SchedulesManageOwn));
    assert_eq!(
        sub1_principal.allowed_tracks,
        BTreeSet::from([TaskTrack::Manual])
    );
    assert_eq!(
        sub1_principal.allowed_target_statuses,
        BTreeSet::from([TaskStatus::InReview])
    );
    assert_eq!(
        sub1_principal.allowed_subtask_target_statuses,
        BTreeSet::from([TaskStatus::Done])
    );

    broker.revoke_conversation(parent_conv).await;
    credentials.shutdown().await;
    Ok(())
}

async fn provision_manager_config(
    broker: &McpTokenBroker,
    conv_id: ConversationId,
    project_id: &ProjectId,
) -> Result<(PathBuf, McpBridgeConfig, McpPrincipal), SubagentAuthTestError> {
    let path = broker
        .provision_manager_conversation(conv_id, project_id, None)
        .await?;
    let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&path)?)?;
    let principal = broker.authenticate(&cfg.token)?;
    Ok((path, cfg, principal))
}

async fn provision_subagent_config(
    broker: &McpTokenBroker,
    request: &beamshift_core::mcp_auth::SubagentTokenRequest,
    dir: &std::path::Path,
) -> Result<(PathBuf, McpBridgeConfig), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::SubagentMcpBroker;

    let path = broker.provision_subagent_in_dir(request, dir).await?;
    let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&path)?)?;
    Ok((path, cfg))
}

#[tokio::test]
async fn subagent_revocation_and_parent_manager_cascade() -> Result<(), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::{McpPermission, SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-subagent-revoke")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x67),
        credentials.handle(),
    );

    let project_id = ProjectId::new("proj-sub-revoke");
    let parent_conv = ConversationId::new(101);
    let other_conv = ConversationId::new(202);
    let subagent_dir = temp.path.join("session-101-mcp");
    let other_dir = temp.path.join("session-202-mcp");

    let (parent_file, parent_cfg, parent_principal) =
        provision_manager_config(&broker, parent_conv, &project_id).await?;
    let (other_file, other_cfg, other_principal) =
        provision_manager_config(&broker, other_conv, &project_id).await?;

    let (sub1_file, sub1_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: parent_principal.clone(),
            parent_conversation_id: parent_conv,
            subagent_id: SubagentId::new(11),
            author_label: String::from("Lead"),
            attenuation: SubagentAttenuation {
                allow_nested_subagents: true,
                ..SubagentAttenuation::default()
            },
        },
        &subagent_dir,
    )
    .await?;
    let sub1_principal = broker.authenticate(&sub1_cfg.token)?;
    assert_eq!(sub1_principal.subagent_depth, 1);

    let (sub2_file, sub2_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: sub1_principal,
            parent_conversation_id: parent_conv,
            subagent_id: SubagentId::new(12),
            author_label: String::from("Leaf"),
            attenuation: SubagentAttenuation::default(),
        },
        &subagent_dir,
    )
    .await?;
    let sub2_principal = broker.authenticate(&sub2_cfg.token)?;
    assert_eq!(sub2_principal.subagent_depth, 2);
    assert!(!sub2_principal.has_permission(McpPermission::SubagentsManage));
    assert!(sub2_principal.has_permission(McpPermission::SubagentSubmitResult));

    let sub3_id = SubagentId::new(13);
    let (sub3_file, sub3_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: parent_principal,
            parent_conversation_id: parent_conv,
            subagent_id: sub3_id,
            author_label: String::from("ShortLived"),
            attenuation: SubagentAttenuation::default(),
        },
        &subagent_dir,
    )
    .await?;
    let (other_sub_file, other_sub_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: other_principal,
            parent_conversation_id: other_conv,
            subagent_id: SubagentId::new(21),
            author_label: String::from("OtherConvWorker"),
            attenuation: SubagentAttenuation::default(),
        },
        &other_dir,
    )
    .await?;

    broker.revoke_subagent(sub3_id).await;
    assert!(!sub3_file.exists());
    assert!(matches!(
        broker.authenticate(&sub3_cfg.token),
        Err(McpAuthError::Revoked)
    ));
    assert!(broker.authenticate(&sub1_cfg.token).is_ok());

    broker.revoke_conversation(parent_conv).await;
    assert!(!parent_file.exists() && !sub1_file.exists() && !sub2_file.exists());
    for token in [&parent_cfg.token, &sub1_cfg.token, &sub2_cfg.token] {
        assert!(matches!(
            broker.authenticate(token),
            Err(McpAuthError::Revoked)
        ));
    }

    assert!(other_file.exists() && other_sub_file.exists());
    assert!(broker.authenticate(&other_cfg.token).is_ok());
    assert!(broker.authenticate(&other_sub_cfg.token).is_ok());

    broker.revoke_conversation(other_conv).await;
    credentials.shutdown().await;
    Ok(())
}

#[test]
fn verify_jwt_rejects_forged_subagent_submit_result_and_subagent_escalations()
-> Result<(), SubagentAuthTestError> {
    let key = test_signing_key(0x88);

    let mut non_subagent_submit = sample_claims(JWT_ISSUER);
    non_subagent_submit
        .perms
        .push(String::from("subagents:submit_result"));
    let forged_non_subagent = encode(
        &Header::new(Algorithm::HS256),
        &non_subagent_submit,
        &EncodingKey::from_secret(&key.0),
    )?;
    assert!(matches!(
        verify_jwt(&key, &forged_non_subagent),
        Err(McpAuthError::InvalidClaims)
    ));

    let subagent_with_schedules = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: String::from("jti-sub-sched"),
        sub: String::from("subagent:5"),
        project_id: String::from("proj-1"),
        role: String::from("project_manager"),
        role_id: None,
        link_id: None,
        author_label: String::from("Sub"),
        perms: vec![
            String::from("schedules:manage_own"),
            String::from("subagents:submit_result"),
        ],
        tracks: vec![String::from("manual")],
        target_statuses: vec![String::from("in_review")],
        subtask_target_statuses: Some(vec![String::from("done")]),
        task_id: None,
        subagent_depth: 1,
        iat: 1_700_000_000,
    };
    let token_with_schedules = encode(
        &Header::new(Algorithm::HS256),
        &subagent_with_schedules,
        &EncodingKey::from_secret(&key.0),
    )?;
    assert!(matches!(
        verify_jwt(&key, &token_with_schedules),
        Err(McpAuthError::InvalidClaims)
    ));

    let subagent_missing_subtask_statuses = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: String::from("jti-sub-missing"),
        sub: String::from("subagent:6"),
        project_id: String::from("proj-1"),
        role: String::from("project_manager"),
        role_id: None,
        link_id: None,
        author_label: String::from("Sub"),
        perms: vec![String::from("subagents:submit_result")],
        tracks: vec![String::from("manual")],
        target_statuses: vec![String::from("in_review")],
        subtask_target_statuses: None,
        task_id: None,
        subagent_depth: 1,
        iat: 1_700_000_000,
    };
    let token_missing_subtask = encode(
        &Header::new(Algorithm::HS256),
        &subagent_missing_subtask_statuses,
        &EncodingKey::from_secret(&key.0),
    )?;
    assert!(matches!(
        verify_jwt(&key, &token_missing_subtask),
        Err(McpAuthError::InvalidClaims)
    ));

    let subagent_outside_role = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: String::from("jti-sub-role"),
        sub: String::from("subagent:7"),
        project_id: String::from("proj-1"),
        role: String::from("project_manager"),
        role_id: None,
        link_id: None,
        author_label: String::from("Sub"),
        perms: vec![
            String::from("board:evidence:write"),
            String::from("subagents:submit_result"),
        ],
        tracks: vec![String::from("manual")],
        target_statuses: vec![String::from("in_review")],
        subtask_target_statuses: Some(vec![String::from("done")]),
        task_id: None,
        subagent_depth: 1,
        iat: 1_700_000_000,
    };
    let token_outside_role = encode(
        &Header::new(Algorithm::HS256),
        &subagent_outside_role,
        &EncodingKey::from_secret(&key.0),
    )?;
    assert!(matches!(
        verify_jwt(&key, &token_outside_role),
        Err(McpAuthError::InvalidClaims)
    ));
    Ok(())
}

fn subagent_claims(jti: &str, sub: &str, perms: Vec<&str>, subagent_depth: u32) -> JwtClaims {
    JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: jti.to_owned(),
        sub: sub.to_owned(),
        project_id: String::from("proj-1"),
        role: String::from("project_manager"),
        role_id: None,
        link_id: None,
        author_label: String::from("Sub"),
        perms: perms.into_iter().map(str::to_owned).collect(),
        tracks: vec![String::from("manual")],
        target_statuses: vec![String::from("in_review")],
        subtask_target_statuses: Some(vec![String::from("done")]),
        task_id: None,
        subagent_depth,
        iat: 1_700_000_000,
    }
}

#[test]
fn verify_jwt_enforces_subagent_depth_bounds_and_manage_cap() -> Result<(), SubagentAuthTestError> {
    let key = test_signing_key(0x89);
    let mut non_subagent_nonzero_depth = sample_claims(JWT_ISSUER);
    non_subagent_nonzero_depth.subagent_depth = 1;

    let cases = [
        non_subagent_nonzero_depth,
        subagent_claims(
            "jti-sub-zero",
            "subagent:8",
            vec!["subagents:submit_result"],
            0,
        ),
        subagent_claims(
            "jti-sub-deep",
            "subagent:9",
            vec!["subagents:submit_result"],
            beamshift_core::subagent::MAX_SUBAGENT_DEPTH + 1,
        ),
        subagent_claims(
            "jti-sub-max-manage",
            "subagent:10",
            vec!["subagents:manage", "subagents:submit_result"],
            beamshift_core::subagent::MAX_SUBAGENT_DEPTH,
        ),
    ];
    for claims in &cases {
        let token = encode(
            &Header::new(Algorithm::HS256),
            claims,
            &EncodingKey::from_secret(&key.0),
        )?;
        assert!(matches!(
            verify_jwt(&key, &token),
            Err(McpAuthError::InvalidClaims)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn revoking_depth_one_subagent_recursively_revokes_depth_two_child()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::{SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-subagent-recursive-revoke")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x68),
        credentials.handle(),
    );

    let project_id = ProjectId::new("proj-sub-recursive");
    let parent_conv = ConversationId::new(301);
    let subagent_dir = temp.path.join("session-301-mcp");

    let (_, parent_cfg, parent_principal) =
        provision_manager_config(&broker, parent_conv, &project_id).await?;
    let sub1_id = SubagentId::new(31);
    let (sub1_file, sub1_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: parent_principal.clone(),
            parent_conversation_id: parent_conv,
            subagent_id: sub1_id,
            author_label: String::from("Depth1"),
            attenuation: SubagentAttenuation {
                allow_nested_subagents: true,
                ..SubagentAttenuation::default()
            },
        },
        &subagent_dir,
    )
    .await?;
    let sub1_principal = broker.authenticate(&sub1_cfg.token)?;

    let (sub2_file, sub2_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: sub1_principal,
            parent_conversation_id: parent_conv,
            subagent_id: SubagentId::new(32),
            author_label: String::from("Depth2"),
            attenuation: SubagentAttenuation::default(),
        },
        &subagent_dir,
    )
    .await?;
    let (sibling_file, sibling_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: parent_principal,
            parent_conversation_id: parent_conv,
            subagent_id: SubagentId::new(33),
            author_label: String::from("Sibling"),
            attenuation: SubagentAttenuation::default(),
        },
        &subagent_dir,
    )
    .await?;

    broker.revoke_subagent(sub1_id).await;
    assert!(!sub1_file.exists());
    assert!(!sub2_file.exists());
    assert!(matches!(
        broker.authenticate(&sub1_cfg.token),
        Err(McpAuthError::Revoked)
    ));
    assert!(matches!(
        broker.authenticate(&sub2_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    assert!(sibling_file.exists());
    assert!(broker.authenticate(&sibling_cfg.token).is_ok());
    assert!(broker.authenticate(&parent_cfg.token).is_ok());

    broker.revoke_conversation(parent_conv).await;
    credentials.shutdown().await;
    Ok(())
}

fn default_subagent_request(
    parent: McpPrincipal,
    parent_conversation_id: ConversationId,
    subagent_id: i64,
    author_label: &str,
) -> beamshift_core::mcp_auth::SubagentTokenRequest {
    beamshift_core::mcp_auth::SubagentTokenRequest {
        parent,
        parent_conversation_id,
        subagent_id: beamshift_core::subagent::SubagentId::new(subagent_id),
        author_label: author_label.to_owned(),
        attenuation: beamshift_core::subagent::SubagentAttenuation::default(),
    }
}

#[tokio::test]
async fn provision_subagent_rejects_revoked_parent_and_mismatched_parent_ownership()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::{SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-subagent-parent-check")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x69),
        credentials.handle(),
    );

    let project_id = ProjectId::new("proj-sub-parent-check");
    let conv_a = ConversationId::new(401);
    let conv_b = ConversationId::new(402);
    let subagent_dir = temp.path.join("session-401-mcp");

    let (_, _, parent_a) = provision_manager_config(&broker, conv_a, &project_id).await?;
    let (_, _, parent_b) = provision_manager_config(&broker, conv_b, &project_id).await?;
    assert_eq!(parent_b.sub, McpSubject::ManagerConversation(conv_b));

    let wrong_conv = broker
        .provision_subagent_in_dir(
            &default_subagent_request(parent_a.clone(), conv_b, 41, "WrongConv"),
            &subagent_dir,
        )
        .await;
    assert!(matches!(wrong_conv, Err(McpAuthError::InvalidClaims)));
    assert!(!subagent_dir.join("subagent-41.json").exists());

    let (_, sub1_cfg) = provision_subagent_config(
        &broker,
        &SubagentTokenRequest {
            parent: parent_a.clone(),
            parent_conversation_id: conv_a,
            subagent_id: SubagentId::new(42),
            author_label: String::from("LeadA"),
            attenuation: SubagentAttenuation {
                allow_nested_subagents: true,
                ..SubagentAttenuation::default()
            },
        },
        &subagent_dir,
    )
    .await?;
    let sub1_principal = broker.authenticate(&sub1_cfg.token)?;
    let wrong_sub_conv = broker
        .provision_subagent_in_dir(
            &default_subagent_request(sub1_principal, conv_b, 43, "WrongSubConv"),
            &subagent_dir,
        )
        .await;
    assert!(matches!(wrong_sub_conv, Err(McpAuthError::InvalidClaims)));
    assert!(!subagent_dir.join("subagent-43.json").exists());

    let tab_id = TabId::new("tab-not-manager");
    let tab_file = broker
        .provision_tab(
            &tab_id,
            &project_id,
            McpTabScope::ManualSession,
            String::from("manual"),
            None,
        )
        .await?;
    let tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_file)?)?;
    let tab_principal = broker.authenticate(&tab_cfg.token)?;
    let tab_parent = broker
        .provision_subagent_in_dir(
            &default_subagent_request(tab_principal, conv_a, 44, "TabParent"),
            &subagent_dir,
        )
        .await;
    assert!(matches!(tab_parent, Err(McpAuthError::InvalidClaims)));
    assert!(!subagent_dir.join("subagent-44.json").exists());

    broker.revoke_conversation(conv_a).await;
    let revoked_parent = broker
        .provision_subagent_in_dir(
            &default_subagent_request(parent_a, conv_a, 45, "AfterRevoke"),
            &subagent_dir,
        )
        .await;
    assert!(matches!(revoked_parent, Err(McpAuthError::Revoked)));
    assert!(!subagent_dir.join("subagent-45.json").exists());

    broker.release_tab(&tab_id).await;
    broker.revoke_conversation(conv_b).await;
    credentials.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn provision_subagent_rejects_symlinked_config_dir_and_target_file()
-> Result<(), SubagentAuthTestError> {
    use std::os::unix::fs::symlink;

    use beamshift_confined_fs::ConfinedPathError;
    use beamshift_core::mcp_auth::{SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-subagent-symlink")?;
    let credentials = GuestCredentials::start(temp.path.join("guest-credentials")).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0x6A),
        credentials.handle(),
    );

    let project_id = ProjectId::new("proj-sub-symlink");
    let conv_id = ConversationId::new(501);
    let (_, _, parent_principal) = provision_manager_config(&broker, conv_id, &project_id).await?;

    let victim_dir = temp.path.join("victim-dir");
    fs::create_dir_all(&victim_dir)?;
    let symlink_dir = temp.path.join("symlink-config-dir");
    symlink(&victim_dir, &symlink_dir)?;

    let symlink_dir_outcome = broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: parent_principal.clone(),
                parent_conversation_id: conv_id,
                subagent_id: SubagentId::new(51),
                author_label: String::from("SymlinkDir"),
                attenuation: SubagentAttenuation::default(),
            },
            &symlink_dir,
        )
        .await;
    assert!(matches!(
        symlink_dir_outcome,
        Err(McpAuthError::SubagentConfigDir {
            source: ConfinedPathError::Symlink,
            ..
        })
    ));
    assert!(!victim_dir.join("subagent-51.json").exists());

    let real_dir = temp.path.join("real-config-dir");
    fs::create_dir_all(&real_dir)?;
    let victim_file = temp.path.join("victim.txt");
    fs::write(&victim_file, b"original")?;
    symlink(&victim_file, real_dir.join("subagent-52.json"))?;

    let symlink_target_outcome = broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: parent_principal,
                parent_conversation_id: conv_id,
                subagent_id: SubagentId::new(52),
                author_label: String::from("SymlinkTarget"),
                attenuation: SubagentAttenuation::default(),
            },
            &real_dir,
        )
        .await;
    assert!(matches!(
        symlink_target_outcome,
        Err(McpAuthError::SubagentConfigTarget {
            source: ConfinedPathError::Symlink,
            ..
        })
    ));
    assert_eq!(fs::read(&victim_file)?, b"original");

    broker.revoke_conversation(conv_id).await;
    credentials.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn coding_conversation_token_uses_manual_session_role_and_revokes()
-> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("beamshift-mcp-coding-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir)?;
    let credentials = GuestCredentials::start(dir.clone()).await?;
    let broker = McpTokenBroker::new(
        String::from("http://127.0.0.1:4100/api/mcp"),
        test_signing_key(0x55),
        credentials.handle(),
    );
    let conv_id = ConversationId::new(88);
    let project_id = ProjectId::new("proj-coding-mcp");

    let config_path = broker
        .provision_coding_conversation(conv_id, &project_id, None)
        .await?;
    let config: McpBridgeConfig = serde_json::from_slice(&fs::read(&config_path)?)?;
    assert_eq!(config.notify_enabled, Some(false));

    let principal = broker.authenticate(&config.token)?;
    assert_eq!(principal.sub, McpSubject::CodingConversation(conv_id));
    assert_eq!(principal.role, McpRole::ManualSession);
    assert_eq!(principal.project_id, project_id);
    assert!(principal.has_permission(beamshift_core::mcp_auth::McpPermission::SubagentsManage));

    broker.revoke_conversation(conv_id).await;
    assert!(matches!(
        broker.authenticate(&config.token),
        Err(McpAuthError::Revoked)
    ));
    assert!(!config_path.exists());

    credentials.shutdown().await;
    if let Err(err) = fs::remove_dir_all(&dir) {
        tracing::warn!(path = %dir.display(), %err, "failed to clean coding MCP test dir");
    }
    Ok(())
}

async fn assert_adopt_conversation_mismatches_rejected(
    broker: &McpTokenBroker,
    creds_dir: &std::path::Path,
    project_id: &ProjectId,
    mgr_conv: ConversationId,
    coding_conv: ConversationId,
    mgr_file_path: &std::path::Path,
) -> Result<(), SubagentAuthTestError> {
    use beamshift_core::ledger::ConversationKind;

    assert!(matches!(
        broker
            .adopt_conversation(
                mgr_conv,
                &ProjectId::new("other-project"),
                ConversationKind::Manager
            )
            .await,
        Err(McpAuthError::InvalidClaims)
    ));
    assert!(matches!(
        broker
            .adopt_conversation(mgr_conv, project_id, ConversationKind::Coding)
            .await,
        Err(McpAuthError::InvalidClaims)
    ));
    assert!(matches!(
        broker
            .adopt_conversation(coding_conv, project_id, ConversationKind::Manager)
            .await,
        Err(McpAuthError::InvalidClaims)
    ));

    let wrong_conv = ConversationId::new(704);
    let wrong_conv_path = creds_dir.join("mcp").join("conv-704.json");
    assert!(fs::copy(mgr_file_path, &wrong_conv_path)? > 0);
    assert!(matches!(
        broker
            .adopt_conversation(wrong_conv, project_id, ConversationKind::Manager)
            .await,
        Err(McpAuthError::InvalidClaims)
    ));
    Ok(())
}

#[tokio::test]
async fn adopt_conversation_reloads_persisted_jwt_and_rejects_mismatches()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::ledger::ConversationKind;

    let temp = TempDirGuard::new("beamshift-mcp-adopt-conv")?;
    let creds_dir = temp.path.join("guest-credentials");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-adopt-mcp");
    let mgr_conv = ConversationId::new(701);
    let coding_conv = ConversationId::new(702);
    let missing_conv = ConversationId::new(703);

    let (mgr_token, coding_token, mgr_file_path) = {
        let key = super::load_or_create_signing_key(&signing_key_dir)?;
        let credentials = GuestCredentials::start(creds_dir.clone()).await?;
        let broker = McpTokenBroker::new(
            String::from("http://host.internal:8787/mcp"),
            key,
            credentials.handle(),
        );
        let mgr_path = broker
            .provision_manager_conversation(mgr_conv, &project_id, None)
            .await?;
        let coding_path = broker
            .provision_coding_conversation(coding_conv, &project_id, None)
            .await?;
        let mgr_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mgr_path)?)?;
        let coding_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&coding_path)?)?;
        credentials.shutdown().await;
        (mgr_cfg.token, coding_cfg.token, mgr_path)
    };

    let reloaded_key = super::load_or_create_signing_key(&signing_key_dir)?;
    let restarted_creds = GuestCredentials::start(creds_dir.clone()).await?;
    let restarted_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        reloaded_key,
        restarted_creds.handle(),
    );

    assert!(matches!(
        restarted_broker.authenticate(&mgr_token),
        Err(McpAuthError::Revoked)
    ));
    assert!(
        !restarted_broker
            .adopt_conversation(missing_conv, &project_id, ConversationKind::Manager)
            .await?
    );
    assert_adopt_conversation_mismatches_rejected(
        &restarted_broker,
        &creds_dir,
        &project_id,
        mgr_conv,
        coding_conv,
        &mgr_file_path,
    )
    .await?;

    assert!(
        restarted_broker
            .adopt_conversation(mgr_conv, &project_id, ConversationKind::Manager)
            .await?
    );
    assert!(
        restarted_broker
            .adopt_conversation(coding_conv, &project_id, ConversationKind::Coding)
            .await?
    );
    restarted_broker.sweep_stale_manager_files().await;
    assert!(mgr_file_path.exists());

    let mgr_principal = restarted_broker.authenticate(&mgr_token)?;
    assert_eq!(mgr_principal.sub, McpSubject::ManagerConversation(mgr_conv));
    assert_eq!(mgr_principal.role, McpRole::ProjectManager);
    assert_eq!(mgr_principal.project_id, project_id);

    let coding_principal = restarted_broker.authenticate(&coding_token)?;
    assert_eq!(
        coding_principal.sub,
        McpSubject::CodingConversation(coding_conv)
    );
    assert_eq!(coding_principal.role, McpRole::ManualSession);

    let wrong_key_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        test_signing_key(0xAA),
        restarted_creds.handle(),
    );
    assert!(matches!(
        wrong_key_broker
            .adopt_conversation(mgr_conv, &project_id, ConversationKind::Manager)
            .await,
        Err(McpAuthError::InvalidSignature)
    ));

    restarted_creds.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn adopt_subagent_config_restores_authentication_after_restart()
-> Result<(), SubagentAuthTestError> {
    use beamshift_confined_fs::ConfinedDir;
    use beamshift_core::mcp_auth::SubagentTokenRequest;
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};
    use std::ffi::OsString;

    let temp = TempDirGuard::new("beamshift-mcp-adopt-subagent")?;
    let creds_dir = temp.path.join("guest-credentials");
    let sessions_root = temp.path.join("sessions");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-adopt-sub");
    let conv_id = ConversationId::new(711);
    let subagent_id = SubagentId::new(91);

    let subagent_token = {
        let key = super::load_or_create_signing_key(&signing_key_dir)?;
        let credentials = GuestCredentials::start(creds_dir.clone()).await?;
        let broker = McpTokenBroker::new(
            String::from("http://host.internal:8787/mcp"),
            key,
            credentials.handle(),
        );
        let (_, _, parent_principal) =
            provision_manager_config(&broker, conv_id, &project_id).await?;
        let mcp_dir_path = sessions_root
            .join("conv-711")
            .join("subagents")
            .join("subagent-91")
            .join("mcp");
        let confined_dir = ConfinedDir::ensure_private(&mcp_dir_path).map_err(|source| {
            McpAuthError::SubagentConfigDir {
                path: mcp_dir_path.clone(),
                source,
            }
        })?;
        let cfg_path = broker
            .provision_subagent_in_confined_dir(
                &SubagentTokenRequest {
                    parent: parent_principal,
                    parent_conversation_id: conv_id,
                    subagent_id,
                    author_label: String::from("Subagent #91: worker"),
                    attenuation: SubagentAttenuation::default(),
                },
                confined_dir,
                sessions_root.clone(),
                vec![
                    OsString::from("conv-711"),
                    OsString::from("subagents"),
                    OsString::from("subagent-91"),
                    OsString::from("mcp"),
                ],
            )
            .await?;
        let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(cfg_path)?)?;
        credentials.shutdown().await;
        cfg.token
    };

    let reloaded_key = super::load_or_create_signing_key(&signing_key_dir)?;
    let restarted_creds = GuestCredentials::start(creds_dir).await?;
    let restarted_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        reloaded_key,
        restarted_creds.handle(),
    );

    assert!(
        restarted_broker
            .adopt_conversation(
                conv_id,
                &project_id,
                beamshift_core::ledger::ConversationKind::Manager
            )
            .await?
    );
    assert!(matches!(
        restarted_broker
            .adopt_subagent_config(conv_id, None, subagent_id, &project_id, 2, &sessions_root)
            .await,
        Err(McpAuthError::InvalidClaims)
    ));
    assert!(
        restarted_broker
            .adopt_subagent_config(conv_id, None, subagent_id, &project_id, 1, &sessions_root)
            .await?
    );
    let sub_principal = restarted_broker.authenticate(&subagent_token)?;
    assert_eq!(sub_principal.sub, McpSubject::Subagent(subagent_id));
    assert_eq!(sub_principal.project_id, project_id);

    restarted_creds.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn adopt_subagent_config_rejects_oversized_config_file() -> Result<(), SubagentAuthTestError>
{
    use beamshift_core::subagent::SubagentId;

    let temp = TempDirGuard::new("beamshift-mcp-adopt-oversized")?;
    let creds_dir = temp.path.join("guest-credentials");
    let sessions_root = temp.path.join("sessions");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-adopt-oversized");
    let conv_id = ConversationId::new(712);
    let subagent_id = SubagentId::new(92);

    let mcp_dir_path = sessions_root
        .join("conv-712")
        .join("subagents")
        .join("subagent-92")
        .join("mcp");
    fs::create_dir_all(&mcp_dir_path)?;
    let oversized = vec![b'x'; 64 * 1024 + 1];
    fs::write(mcp_dir_path.join("subagent-92.json"), oversized)?;

    let key = super::load_or_create_signing_key(&signing_key_dir)?;
    let credentials = GuestCredentials::start(creds_dir).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        key,
        credentials.handle(),
    );
    let outcome = broker
        .adopt_subagent_config(conv_id, None, subagent_id, &project_id, 1, &sessions_root)
        .await;
    assert!(matches!(
        outcome,
        Err(McpAuthError::ConfigTooLarge {
            limit_bytes: 65_536,
            ..
        })
    ));

    credentials.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn vm_and_tab_sessions_omit_and_reject_subagents_manage() -> Result<(), SubagentAuthTestError>
{
    use beamshift_core::mcp_auth::McpPermission;

    let temp = TempDirGuard::new("beamshift-mcp-classic-no-subagents")?;
    let creds_dir = temp.path.join("guest-credentials");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-classic-sub");
    let key = super::load_or_create_signing_key(&signing_key_dir)?;
    let credentials = GuestCredentials::start(creds_dir.clone()).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        key,
        credentials.handle(),
    );

    let tab_id = TabId::new("tab-classic");
    let tab_path = broker
        .provision_tab(
            &tab_id,
            &project_id,
            McpTabScope::ManualSession,
            String::from("Terminal"),
            None,
        )
        .await?;
    let tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_path)?)?;
    let tab_principal = broker.authenticate(&tab_cfg.token)?;
    assert!(!tab_principal.has_permission(McpPermission::SubagentsManage));

    let verify_key = super::load_or_create_signing_key(&signing_key_dir)?;
    let vm_principal = McpPrincipal::for_role(
        String::from("jti-vm-classic"),
        McpSubject::Vm(String::from("vm-classic")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Terminal"),
    );
    assert!(!vm_principal.has_permission(McpPermission::SubagentsManage));
    let vm_jwt = super::mint_jwt(&verify_key, &vm_principal)?;
    let verified_vm = verify_jwt(&verify_key, vm_jwt.as_str())?;
    assert_eq!(verified_vm.sub, McpSubject::Vm(String::from("vm-classic")));
    assert!(!verified_vm.has_permission(McpPermission::SubagentsManage));

    for forged_sub in ["vm:classic-1", "tab:classic-1"] {
        let mut forged_claims = sample_claims(JWT_ISSUER);
        forged_claims.sub = String::from(forged_sub);
        forged_claims.perms.push(String::from("subagents:manage"));
        let forged_jwt = encode(
            &Header::new(Algorithm::HS256),
            &forged_claims,
            &EncodingKey::from_secret(&verify_key.0),
        )?;
        assert!(matches!(
            verify_jwt(&verify_key, &forged_jwt),
            Err(McpAuthError::InvalidClaims)
        ));
    }

    credentials.shutdown().await;
    Ok(())
}

async fn provision_coding_subagent_tree(
    creds_dir: &std::path::Path,
    sessions_root: &std::path::Path,
    signing_key_dir: &std::path::Path,
    project_id: &ProjectId,
    conv_id: ConversationId,
    sub1_id: beamshift_core::subagent::SubagentId,
    sub2_id: beamshift_core::subagent::SubagentId,
) -> Result<(String, String), SubagentAuthTestError> {
    use beamshift_confined_fs::ConfinedDir;
    use beamshift_core::mcp_auth::{McpPermission, SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::SubagentAttenuation;
    use std::ffi::OsString;

    let key = super::load_or_create_signing_key(signing_key_dir)?;
    let credentials = GuestCredentials::start(creds_dir.to_path_buf()).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        key,
        credentials.handle(),
    );
    let coding_path = broker
        .provision_coding_conversation(conv_id, project_id, None)
        .await?;
    let coding_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&coding_path)?)?;
    let coding_principal = broker.authenticate(&coding_cfg.token)?;
    assert!(coding_principal.has_permission(McpPermission::SubagentsManage));

    let sub1_dir = sessions_root
        .join(format!("conv-{}", conv_id.as_i64()))
        .join("subagents")
        .join(format!("subagent-{}", sub1_id.as_i64()))
        .join("mcp");
    let sub1_confined = ConfinedDir::ensure_private(&sub1_dir).map_err(|source| {
        McpAuthError::SubagentConfigDir {
            path: sub1_dir.clone(),
            source,
        }
    })?;
    let sub1_cfg_path = broker
        .provision_subagent_in_confined_dir(
            &SubagentTokenRequest {
                parent: coding_principal,
                parent_conversation_id: conv_id,
                subagent_id: sub1_id,
                author_label: String::from("Subagent #101: impl"),
                attenuation: SubagentAttenuation {
                    allow_nested_subagents: true,
                    ..SubagentAttenuation::default()
                },
            },
            sub1_confined,
            sessions_root.to_path_buf(),
            vec![
                OsString::from(format!("conv-{}", conv_id.as_i64())),
                OsString::from("subagents"),
                OsString::from(format!("subagent-{}", sub1_id.as_i64())),
                OsString::from("mcp"),
            ],
        )
        .await?;
    let sub1_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&sub1_cfg_path)?)?;
    let sub1_principal = broker.authenticate(&sub1_cfg.token)?;
    assert_eq!(sub1_principal.role, McpRole::ManualSession);
    assert_eq!(sub1_principal.subagent_depth, 1);
    assert!(sub1_principal.has_permission(McpPermission::SubagentsManage));
    assert!(sub1_principal.has_permission(McpPermission::SubagentSubmitResult));
    assert!(sub1_principal.has_permission(McpPermission::BoardEvidenceWrite));
    assert!(!sub1_principal.has_permission(McpPermission::BoardDraftsWrite));

    let sub2_cfg_path = broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: sub1_principal,
                parent_conversation_id: conv_id,
                subagent_id: sub2_id,
                author_label: String::from("Subagent #102: leaf"),
                attenuation: SubagentAttenuation::default(),
            },
            &sessions_root.join("sub2-mcp"),
        )
        .await?;
    let sub2_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&sub2_cfg_path)?)?;
    let sub2_principal = broker.authenticate(&sub2_cfg.token)?;
    assert_eq!(sub2_principal.role, McpRole::ManualSession);
    assert_eq!(sub2_principal.subagent_depth, 2);
    assert!(!sub2_principal.has_permission(McpPermission::SubagentsManage));
    assert!(sub2_principal.has_permission(McpPermission::SubagentSubmitResult));

    credentials.shutdown().await;
    Ok((sub1_cfg.token, sub2_cfg.token))
}

#[tokio::test]
async fn coding_conversation_spawns_nested_and_adopts_subagent_after_restart()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::subagent::SubagentId;

    let temp = TempDirGuard::new("beamshift-mcp-coding-subagents")?;
    let creds_dir = temp.path.join("guest-credentials");
    let sessions_root = temp.path.join("sessions");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-coding-sub");
    let conv_id = ConversationId::new(810);
    let sub1_id = SubagentId::new(101);
    let sub2_id = SubagentId::new(102);

    let (sub1_token, sub2_token) = provision_coding_subagent_tree(
        &creds_dir,
        &sessions_root,
        &signing_key_dir,
        &project_id,
        conv_id,
        sub1_id,
        sub2_id,
    )
    .await?;

    let reloaded_key = super::load_or_create_signing_key(&signing_key_dir)?;
    let restarted_creds = GuestCredentials::start(creds_dir).await?;
    let restarted_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        reloaded_key,
        restarted_creds.handle(),
    );
    assert!(
        restarted_broker
            .adopt_conversation(conv_id, &project_id, ConversationKind::Coding)
            .await?
    );
    assert!(
        restarted_broker
            .adopt_subagent_config(conv_id, None, sub1_id, &project_id, 1, &sessions_root)
            .await?
    );
    let adopted = restarted_broker.authenticate(&sub1_token)?;
    assert_eq!(adopted.sub, McpSubject::Subagent(sub1_id));
    assert_eq!(adopted.role, McpRole::ManualSession);
    assert!(matches!(
        restarted_broker.authenticate(&sub2_token),
        Err(McpAuthError::Revoked)
    ));

    restarted_creds.shutdown().await;
    Ok(())
}

fn assert_no_board_write_or_schedule_permissions(principal: &McpPrincipal) {
    use beamshift_core::mcp_auth::McpPermission;

    for denied in [
        McpPermission::BoardEvidenceWrite,
        McpPermission::BoardCommentsCreate,
        McpPermission::BoardCommentsReply,
        McpPermission::BoardRequestsCreate,
        McpPermission::BoardTasksMoveStatus,
        McpPermission::BoardTasksCreate,
        McpPermission::BoardTasksEditFields,
        McpPermission::BoardMilestonesWrite,
        McpPermission::BoardSnippetsWrite,
        McpPermission::SchedulesManageOwn,
    ] {
        assert!(!principal.has_permission(denied));
    }
}

#[tokio::test]
async fn role_attenuation_strips_disallowed_board_and_schedule_permissions()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::access::{
        LedgerEventType, Permission as AccessPermission, PermissionLedgerEvent, PermissionRegistry,
        PermissionScope, fold_role_permissions,
    };
    use beamshift_core::mcp_auth::McpPermission;

    let temp = TempDirGuard::new("beamshift-mcp-role-attenuation")?;
    let creds_dir = temp.path.join("creds");
    let signing_key = super::load_or_create_signing_key(&temp.path)?;
    let credentials = GuestCredentials::start(creds_dir).await?;
    let broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        signing_key,
        credentials.handle(),
    );

    let p1 = ProjectId::new("proj-attenuated-1");
    let p2 = ProjectId::new("proj-attenuated-2");
    let registry = PermissionRegistry::build_builtin()?;

    let board_read_only = super::McpAccessPolicy {
        role_id: None,
        link_id: None,
        effective: std::sync::Arc::new(fold_role_permissions(
            &registry,
            [
                PermissionLedgerEvent {
                    permission: AccessPermission::ProjectBoardRead,
                    scope: PermissionScope::Project(p1.clone()),
                    event_type: LedgerEventType::Granted,
                },
                PermissionLedgerEvent {
                    permission: AccessPermission::ProjectVmUse,
                    scope: PermissionScope::Project(p1.clone()),
                    event_type: LedgerEventType::Granted,
                },
            ],
        )?),
    };

    let tab_file = broker
        .provision_tab(
            &TabId::new("tab-ro-1"),
            &p1,
            McpTabScope::ManualSession,
            String::from("manual-ro"),
            Some(&board_read_only),
        )
        .await?;
    let tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_file)?)?;
    assert_eq!(tab_cfg.notify_enabled, Some(true));
    let tab_principal = broker.authenticate(&tab_cfg.token)?;
    assert!(tab_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(tab_principal.has_permission(McpPermission::BoardMilestonesRead));
    assert!(tab_principal.has_permission(McpPermission::BoardDraftsRead));
    assert!(tab_principal.has_permission(McpPermission::BoardCommentsRead));
    assert_no_board_write_or_schedule_permissions(&tab_principal);

    let tab_no_board_file = broker
        .provision_tab(
            &TabId::new("tab-no-board-1"),
            &p2,
            McpTabScope::ManualSession,
            String::from("manual-no-board"),
            Some(&board_read_only),
        )
        .await?;
    let tab_no_board_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_no_board_file)?)?;
    assert_eq!(tab_no_board_cfg.notify_enabled, Some(false));
    let tab_no_board_principal = broker.authenticate(&tab_no_board_cfg.token)?;
    assert!(!tab_no_board_principal.has_permission(McpPermission::BoardTasksRead));
    assert_no_board_write_or_schedule_permissions(&tab_no_board_principal);

    let coding_file = broker
        .provision_coding_conversation(ConversationId::new(77), &p1, Some(&board_read_only))
        .await?;
    let coding_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&coding_file)?)?;
    let coding_principal = broker.authenticate(&coding_cfg.token)?;
    assert!(coding_principal.has_permission(McpPermission::BoardTasksRead));
    assert_no_board_write_or_schedule_permissions(&coding_principal);

    let mgr_ro_file = broker
        .provision_manager_conversation(ConversationId::new(78), &p1, Some(&board_read_only))
        .await?;
    let mgr_ro_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mgr_ro_file)?)?;
    assert_eq!(mgr_ro_cfg.notify_enabled, Some(false));
    let mgr_ro_principal = broker.authenticate(&mgr_ro_cfg.token)?;
    assert!(mgr_ro_principal.has_permission(McpPermission::BoardTasksRead));
    assert_no_board_write_or_schedule_permissions(&mgr_ro_principal);

    let mgr_no_board_file = broker
        .provision_manager_conversation(ConversationId::new(79), &p2, Some(&board_read_only))
        .await?;
    let mgr_no_board_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mgr_no_board_file)?)?;
    assert_eq!(mgr_no_board_cfg.notify_enabled, Some(false));
    let mgr_no_board_principal = broker.authenticate(&mgr_no_board_cfg.token)?;
    assert!(!mgr_no_board_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(!mgr_no_board_principal.has_permission(McpPermission::BoardDraftsRead));
    assert!(!mgr_no_board_principal.has_permission(McpPermission::BoardCommentsRead));
    assert_no_board_write_or_schedule_permissions(&mgr_no_board_principal);

    credentials.shutdown().await;
    Ok(())
}

#[test]
fn git_read_role_attenuation_requires_project_files_read_for_target_project()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::access::{
        LedgerEventType, Permission as AccessPermission, PermissionLedgerEvent, PermissionRegistry,
        PermissionScope, fold_role_permissions,
    };
    use beamshift_core::mcp_auth::McpPermission;

    let p1 = ProjectId::new("proj-git-rbac-1");
    let p2 = ProjectId::new("proj-git-rbac-2");
    let registry = PermissionRegistry::build_builtin()?;
    let base = [
        McpPermission::BoardTasksRead,
        McpPermission::GitRead,
        McpPermission::FilesRead,
    ];

    let without_files_read = fold_role_permissions(
        &registry,
        [
            PermissionLedgerEvent {
                permission: AccessPermission::ProjectManagerRead,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: AccessPermission::ProjectWorktreesRead,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: AccessPermission::ProjectVmRead,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: AccessPermission::ProjectBoardRead,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Granted,
            },
        ],
    )?;
    let attenuated_without =
        super::attenuate_mcp_permissions_for_role(&base, &without_files_read, &p1);
    assert!(attenuated_without.contains(&McpPermission::BoardTasksRead));
    assert!(!attenuated_without.contains(&McpPermission::GitRead));
    assert!(!attenuated_without.contains(&McpPermission::FilesRead));

    let with_files_read = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: AccessPermission::ProjectFilesRead,
            scope: PermissionScope::Project(p1.clone()),
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let attenuated_p1 = super::attenuate_mcp_permissions_for_role(&base, &with_files_read, &p1);
    assert!(attenuated_p1.contains(&McpPermission::GitRead));
    assert!(attenuated_p1.contains(&McpPermission::FilesRead));
    let attenuated_p2 = super::attenuate_mcp_permissions_for_role(&base, &with_files_read, &p2);
    assert!(!attenuated_p2.contains(&McpPermission::GitRead));
    assert!(!attenuated_p2.contains(&McpPermission::FilesRead));
    Ok(())
}

const LEGACY_REMOVED_MANUAL_PERMISSIONS: [beamshift_core::mcp_auth::McpPermission; 4] = [
    beamshift_core::mcp_auth::McpPermission::BoardTasksCreate,
    beamshift_core::mcp_auth::McpPermission::BoardTasksEditFields,
    beamshift_core::mcp_auth::McpPermission::BoardTasksSetTrack,
    beamshift_core::mcp_auth::McpPermission::BoardMilestonesWrite,
];

#[test]
fn verify_jwt_clamps_legacy_manual_session_permissions() -> Result<(), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::McpPermission;

    let key = test_signing_key(0x91);

    for (subject, expects_subagents_manage) in [
        ("tab:legacy-tab", false),
        ("vm:legacy-vm", false),
        ("coding:901", true),
    ] {
        let mut claims = sample_claims(JWT_ISSUER);
        claims.sub = String::from(subject);
        for perm in LEGACY_REMOVED_MANUAL_PERMISSIONS {
            claims.perms.push(perm.as_str().to_owned());
        }
        if expects_subagents_manage {
            claims
                .perms
                .push(McpPermission::SubagentsManage.as_str().to_owned());
        }
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(&key.0),
        )?;
        let verified = verify_jwt(&key, &token)?;
        for perm in LEGACY_REMOVED_MANUAL_PERMISSIONS {
            assert!(!verified.has_permission(perm));
        }
        assert_eq!(
            verified.has_permission(McpPermission::SubagentsManage),
            expects_subagents_manage
        );
        assert!(verified.has_permission(McpPermission::BoardTasksRead));
        assert!(verified.has_permission(McpPermission::BoardTasksMoveStatus));
        assert!(verified.has_permission(McpPermission::BoardTasksClaim));
        assert!(verified.has_permission(McpPermission::BoardCommentsCreate));
        assert!(verified.has_permission(McpPermission::BoardEvidenceWrite));
        assert!(verified.has_permission(McpPermission::BoardRequestsCreate));
    }
    Ok(())
}

#[test]
fn verify_jwt_clamps_retired_manual_subagent_permissions_and_rejects_forged()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::mcp_auth::McpPermission;

    let key = test_signing_key(0x91);
    let mut legacy_subagent_perms: Vec<String> = LEGACY_REMOVED_MANUAL_PERMISSIONS
        .iter()
        .map(|perm| perm.as_str().to_owned())
        .collect();
    legacy_subagent_perms.push(McpPermission::BoardTasksRead.as_str().to_owned());
    legacy_subagent_perms.push(McpPermission::SubagentSubmitResult.as_str().to_owned());
    let legacy_subagent = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: String::from("jti-legacy-sub-411"),
        sub: String::from("subagent:411"),
        project_id: String::from("proj-1"),
        role: String::from("manual_session"),
        role_id: None,
        link_id: None,
        author_label: String::from("LegacySub"),
        perms: legacy_subagent_perms,
        tracks: vec![String::from("manual")],
        target_statuses: vec![String::from("in_review")],
        subtask_target_statuses: Some(vec![String::from("done")]),
        task_id: None,
        subagent_depth: 1,
        iat: 1_700_000_000,
    };
    let legacy_sub_token = encode(
        &Header::new(Algorithm::HS256),
        &legacy_subagent,
        &EncodingKey::from_secret(&key.0),
    )?;
    let verified_legacy_sub = verify_jwt(&key, &legacy_sub_token)?;
    for perm in LEGACY_REMOVED_MANUAL_PERMISSIONS {
        assert!(!verified_legacy_sub.has_permission(perm));
    }
    assert!(verified_legacy_sub.has_permission(McpPermission::BoardTasksRead));
    assert!(verified_legacy_sub.has_permission(McpPermission::SubagentSubmitResult));

    for forbidden_perm in [
        McpPermission::BoardDraftsWrite,
        McpPermission::BoardSnippetsWrite,
        McpPermission::SchedulesManageOwn,
    ] {
        let forged_subagent = JwtClaims {
            iss: String::from(JWT_ISSUER),
            jti: format!("jti-forged-sub-{}", forbidden_perm.as_str()),
            sub: String::from("subagent:412"),
            project_id: String::from("proj-1"),
            role: String::from("manual_session"),
            role_id: None,
            link_id: None,
            author_label: String::from("ForgedSub"),
            perms: vec![
                forbidden_perm.as_str().to_owned(),
                McpPermission::SubagentSubmitResult.as_str().to_owned(),
            ],
            tracks: vec![String::from("manual")],
            target_statuses: vec![String::from("in_review")],
            subtask_target_statuses: Some(vec![String::from("done")]),
            task_id: None,
            subagent_depth: 1,
            iat: 1_700_000_000,
        };
        let forged_token = encode(
            &Header::new(Algorithm::HS256),
            &forged_subagent,
            &EncodingKey::from_secret(&key.0),
        )?;
        assert!(matches!(
            verify_jwt(&key, &forged_token),
            Err(McpAuthError::InvalidClaims)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn adopt_conversation_clamps_legacy_manual_session_permissions_and_prevents_escalation()
-> Result<(), SubagentAuthTestError> {
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::mcp_auth::{McpPermission, SubagentMcpBroker, SubagentTokenRequest};
    use beamshift_core::subagent::{SubagentAttenuation, SubagentAttenuationError, SubagentId};

    let temp = TempDirGuard::new("beamshift-mcp-adopt-legacy-manual")?;
    let creds_dir = temp.path.join("guest-credentials");
    let signing_key_dir = temp.path.join("keys");
    let project_id = ProjectId::new("proj-adopt-legacy");
    let conv_id = ConversationId::new(902);

    let legacy_token = {
        let loaded_key = super::load_or_create_signing_key(&signing_key_dir)?;
        let credentials = GuestCredentials::start(creds_dir.clone()).await?;
        let broker = McpTokenBroker::new(
            String::from("http://host.internal:8787/mcp"),
            loaded_key,
            credentials.handle(),
        );
        let cfg_path = broker
            .provision_coding_conversation(conv_id, &project_id, None)
            .await?;
        let mut cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&cfg_path)?)?;

        let signing_key = super::load_or_create_signing_key(&signing_key_dir)?;
        let mut legacy_claims = sample_claims(JWT_ISSUER);
        legacy_claims.jti = String::from("jti-legacy-coding-902");
        legacy_claims.sub = McpSubject::CodingConversation(conv_id).to_string();
        legacy_claims.project_id = project_id.as_str().to_owned();
        legacy_claims
            .perms
            .push(McpPermission::SubagentsManage.as_str().to_owned());
        for perm in LEGACY_REMOVED_MANUAL_PERMISSIONS {
            legacy_claims.perms.push(perm.as_str().to_owned());
        }
        let encoded_legacy = encode(
            &Header::new(Algorithm::HS256),
            &legacy_claims,
            &EncodingKey::from_secret(&signing_key.0),
        )?;
        cfg.token = encoded_legacy.clone();
        fs::write(&cfg_path, serde_json::to_vec(&cfg)?)?;
        credentials.shutdown().await;
        encoded_legacy
    };

    let reloaded_key = super::load_or_create_signing_key(&signing_key_dir)?;
    let restarted_creds = GuestCredentials::start(creds_dir).await?;
    let restarted_broker = McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        reloaded_key,
        restarted_creds.handle(),
    );
    assert!(
        restarted_broker
            .adopt_conversation(conv_id, &project_id, ConversationKind::Coding)
            .await?
    );
    let adopted = restarted_broker.authenticate(&legacy_token)?;
    assert_eq!(adopted.role, McpRole::ManualSession);
    assert_eq!(adopted.sub, McpSubject::CodingConversation(conv_id));
    for perm in LEGACY_REMOVED_MANUAL_PERMISSIONS {
        assert!(!adopted.has_permission(perm));
    }
    assert!(adopted.has_permission(McpPermission::SubagentsManage));
    assert!(adopted.has_permission(McpPermission::BoardTasksRead));
    assert!(adopted.has_permission(McpPermission::BoardCommentsCreate));

    let subagent_dir = temp.path.join("subagent-mcp");
    let escalation = restarted_broker
        .provision_subagent_in_dir(
            &SubagentTokenRequest {
                parent: adopted,
                parent_conversation_id: conv_id,
                subagent_id: SubagentId::new(412),
                author_label: String::from("Subagent"),
                attenuation: SubagentAttenuation {
                    allowed_permissions: Some(std::collections::BTreeSet::from([
                        McpPermission::BoardTasksCreate,
                    ])),
                    ..SubagentAttenuation::default()
                },
            },
            &subagent_dir,
        )
        .await;
    assert!(matches!(
        escalation,
        Err(McpAuthError::Attenuation(
            SubagentAttenuationError::PermissionEscalation(McpPermission::BoardTasksCreate)
        ))
    ));

    restarted_creds.shutdown().await;
    Ok(())
}
