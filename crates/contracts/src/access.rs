// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessNamespaceDto {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTargetKindWire {
    Project,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessPermissionDto {
    pub id: i64,
    pub namespace_id: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<PermissionTargetKindWire>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PermissionImplicationDto {
    pub permission_id: i64,
    pub implies_permission_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessSchemaDto {
    #[serde(default)]
    pub namespaces: Vec<AccessNamespaceDto>,
    #[serde(default)]
    pub permissions: Vec<AccessPermissionDto>,
    #[serde(default)]
    pub implications: Vec<PermissionImplicationDto>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePermissionsDto {
    #[serde(default)]
    pub global_permission_ids: Vec<i64>,
    #[serde(default)]
    pub project_permission_ids: BTreeMap<String, Vec<i64>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitGrantsDto {
    #[serde(default)]
    pub global_permission_ids: Vec<i64>,
    #[serde(default)]
    pub project_permission_ids: BTreeMap<String, Vec<i64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeResponse {
    pub link_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub role_id: i64,
    pub role_name: String,
    pub effective: EffectivePermissionsDto,
    pub schema: AccessSchemaDto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerEventTypeWire {
    Granted,
    Revoked,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSummaryDto {
    pub id: i64,
    pub name: String,
    pub immutable: bool,
    pub explicit_grants: ExplicitGrantsDto,
    pub effective: EffectivePermissionsDto,
    pub active_link_count: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionLedgerEntryDto {
    pub id: i64,
    pub role_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub permission_id: i64,
    pub event_type: LedgerEventTypeWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_label: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDetailResponse {
    pub role: RoleSummaryDto,
    pub ledger: Vec<PermissionLedgerEntryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRoleRequest {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRoleRequest {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutateRolePermissionRequest {
    pub permission_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub event_type: LedgerEventTypeWire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessLinkStatusWire {
    Active,
    Used,
    Expired,
    Revoked,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessLinkDto {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub role_id: i64,
    pub role_name: String,
    pub single_use: bool,
    pub status: AccessLinkStatusWire,
    pub active_session_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by_link_id: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateAccessLinkRequest {
    pub role_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub single_use: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_mins: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateAccessLinkResponse {
    pub link: AccessLinkDto,
    pub redeem_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAccessLinkRequest {
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeAccessLinkResponse {
    pub link: AccessLinkDto,
    pub disconnected_sessions: u64,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        AccessLinkDto, AccessLinkStatusWire, AccessNamespaceDto, AccessPermissionDto,
        AccessSchemaDto, CreateAccessLinkRequest, CreateAccessLinkResponse, CreateRoleRequest,
        EffectivePermissionsDto, ExplicitGrantsDto, LedgerEventTypeWire, MeResponse,
        MutateRolePermissionRequest, PermissionImplicationDto, PermissionLedgerEntryDto,
        PermissionTargetKindWire, RevokeAccessLinkResponse, RoleDetailResponse, RoleSummaryDto,
        UpdateAccessLinkRequest, UpdateRoleRequest,
    };

    #[test]
    fn wire_enums_round_trip_and_decode_unknown() -> Result<(), serde_json::Error> {
        assert_eq!(
            serde_json::to_string(&PermissionTargetKindWire::Project)?,
            "\"project\""
        );
        assert_eq!(
            serde_json::from_str::<PermissionTargetKindWire>("\"future\"")?,
            PermissionTargetKindWire::Unknown
        );

        assert_eq!(
            serde_json::to_string(&LedgerEventTypeWire::Granted)?,
            "\"granted\""
        );
        assert_eq!(
            serde_json::to_string(&LedgerEventTypeWire::Revoked)?,
            "\"revoked\""
        );
        assert_eq!(
            serde_json::from_str::<LedgerEventTypeWire>("\"future\"")?,
            LedgerEventTypeWire::Unknown
        );

        for (variant, expected) in [
            (AccessLinkStatusWire::Active, "\"active\""),
            (AccessLinkStatusWire::Used, "\"used\""),
            (AccessLinkStatusWire::Expired, "\"expired\""),
            (AccessLinkStatusWire::Revoked, "\"revoked\""),
        ] {
            assert_eq!(serde_json::to_string(&variant)?, expected);
            assert_eq!(
                serde_json::from_str::<AccessLinkStatusWire>(expected)?,
                variant
            );
        }
        assert_eq!(
            serde_json::from_str::<AccessLinkStatusWire>("\"future\"")?,
            AccessLinkStatusWire::Unknown
        );
        Ok(())
    }

    #[test]
    fn me_and_role_detail_dtos_round_trip() -> Result<(), serde_json::Error> {
        let project_perms = BTreeMap::from([(String::from("beamshift"), vec![3, 6, 7])]);

        let me = MeResponse {
            link_id: 2,
            label: Some(String::from("Alex: Review Machine")),
            role_id: 2,
            role_name: String::from("Project Reviewer"),
            effective: EffectivePermissionsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: project_perms.clone(),
            },
            schema: AccessSchemaDto {
                namespaces: vec![
                    AccessNamespaceDto {
                        id: 2,
                        parent_id: None,
                        name: String::from("project"),
                    },
                    AccessNamespaceDto {
                        id: 3,
                        parent_id: Some(2),
                        name: String::from("board"),
                    },
                ],
                permissions: vec![
                    AccessPermissionDto {
                        id: 3,
                        namespace_id: 2,
                        name: String::from("read"),
                        target_kind: Some(PermissionTargetKindWire::Project),
                    },
                    AccessPermissionDto {
                        id: 7,
                        namespace_id: 3,
                        name: String::from("write"),
                        target_kind: Some(PermissionTargetKindWire::Project),
                    },
                ],
                implications: vec![PermissionImplicationDto {
                    permission_id: 7,
                    implies_permission_id: 3,
                }],
            },
        };
        let encoded_me = serde_json::to_string(&me)?;
        assert_eq!(serde_json::from_str::<MeResponse>(&encoded_me)?, me);

        let role = RoleSummaryDto {
            id: 2,
            name: String::from("Project Reviewer"),
            immutable: false,
            explicit_grants: ExplicitGrantsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: BTreeMap::from([(String::from("beamshift"), vec![7])]),
            },
            effective: EffectivePermissionsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: project_perms,
            },
            active_link_count: 1,
            created_at: 100,
            updated_at: 200,
        };
        let detail = RoleDetailResponse {
            role,
            ledger: vec![PermissionLedgerEntryDto {
                id: 1,
                role_id: 2,
                project_id: Some(String::from("beamshift")),
                permission_id: 7,
                event_type: LedgerEventTypeWire::Granted,
                actor_link_id: Some(1),
                actor_link_label: Some(String::from("Bootstrap")),
                created_at: 150,
            }],
        };
        let encoded_detail = serde_json::to_string(&detail)?;
        assert_eq!(
            serde_json::from_str::<RoleDetailResponse>(&encoded_detail)?,
            detail
        );
        let req_create_role: CreateRoleRequest = serde_json::from_str(r#"{"name":"Reviewer"}"#)?;
        assert_eq!(req_create_role.name, "Reviewer");
        let req_update_role: UpdateRoleRequest = serde_json::from_str(r#"{"name":"Renamed"}"#)?;
        assert_eq!(req_update_role.name, "Renamed");
        let req_mutate: MutateRolePermissionRequest = serde_json::from_str(
            r#"{"permission_id":7,"project_id":"beamshift","event_type":"granted"}"#,
        )?;
        assert_eq!(req_mutate.permission_id, 7);
        assert_eq!(req_mutate.project_id.as_deref(), Some("beamshift"));
        assert_eq!(req_mutate.event_type, LedgerEventTypeWire::Granted);
        Ok(())
    }

    #[test]
    fn access_link_dtos_round_trip() -> Result<(), serde_json::Error> {
        let link = AccessLinkDto {
            id: 5,
            label: Some(String::from("Review box")),
            role_id: 2,
            role_name: String::from("Project Reviewer"),
            single_use: true,
            status: AccessLinkStatusWire::Active,
            active_session_count: 0,
            expires_at: Some(900),
            used_at: None,
            revoked_at: None,
            created_by_link_id: Some(1),
            created_at: 300,
        };
        let created = CreateAccessLinkResponse {
            link: link.clone(),
            redeem_path: String::from("/auth/redeem?token=abc"),
        };
        assert_eq!(
            serde_json::from_str::<CreateAccessLinkResponse>(&serde_json::to_string(&created)?)?,
            created
        );

        let revoked = RevokeAccessLinkResponse {
            link,
            disconnected_sessions: 2,
        };
        assert_eq!(
            serde_json::from_str::<RevokeAccessLinkResponse>(&serde_json::to_string(&revoked)?)?,
            revoked
        );
        let req_create_link: CreateAccessLinkRequest =
            serde_json::from_str(r#"{"role_id":2,"label":"Box","single_use":true,"ttl_mins":30}"#)?;
        assert_eq!(req_create_link.role_id, 2);
        assert_eq!(req_create_link.label.as_deref(), Some("Box"));
        assert!(req_create_link.single_use);
        assert_eq!(req_create_link.ttl_mins, Some(30));
        let req_update_link: UpdateAccessLinkRequest = serde_json::from_str(r#"{"label":null}"#)?;
        assert_eq!(req_update_link.label, None);
        Ok(())
    }
}
