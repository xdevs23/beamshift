// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_core::board::TaskStatus;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::TabId;
use beamshift_guest_wire::McpBridgeConfig;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use uuid::Uuid;

use crate::guest_credentials::GuestCredentials;

use super::{
    JWT_ISSUER, JwtClaims, McpAuthError, McpSigningKey, McpTokenBroker, SIGNING_KEY_LEN,
    SignedMcpToken, mint_jwt, verify_jwt,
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
    assert!(!decoded_manual.allows_target_status(TaskStatus::Done));
    assert!(!decoded_manual.allows_subtask_target_status(TaskStatus::Done));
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
            McpRole::ManualSession,
            String::from("claude"),
        )
        .await?;
    let tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&tab_file)?)?;
    let tab_principal = broker.authenticate(&tab_cfg.token)?;
    assert_eq!(tab_principal.project_id, project_id);
    assert_eq!(tab_principal.sub, McpSubject::Tab(tab_id.clone()));

    broker.release_tab(&tab_id).await;
    assert!(!tab_file.exists());
    assert!(matches!(
        broker.authenticate(&tab_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    let conv_id = ConversationId::new(17);
    let mgr_file = broker
        .provision_manager_conversation(conv_id, &project_id)
        .await?;
    let mgr_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mgr_file)?)?;
    let mgr_principal = broker.authenticate(&mgr_cfg.token)?;
    assert_eq!(mgr_principal.role, McpRole::ProjectManager);
    assert_eq!(mgr_principal.sub, McpSubject::ManagerConversation(conv_id));

    broker.revoke_manager_conversation(conv_id).await;
    assert!(!mgr_file.exists());
    assert!(matches!(
        broker.authenticate(&mgr_cfg.token),
        Err(McpAuthError::Revoked)
    ));

    credentials.shutdown().await;
    Ok(())
}
