// SPDX-License-Identifier: AGPL-3.0-only

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
use beamshift_core::auth::{
    AuthSessionGrant, AuthStore, AuthTokenGrant, MAX_TOKEN_CHARS, MIN_TOKEN_CHARS, SecretToken,
};
use sha2::{Digest, Sha256};

use crate::access_error::AccessStoreError;
use crate::{SqliteStore, StoreError};

const HASH_PREFIX: &str = "sha256:";
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

impl AuthStore for SqliteStore {
    type Error = StoreError;

    fn create_auth_token(&self, ttl_secs: i64) -> Result<AuthTokenGrant, Self::Error> {
        let owner_role = self.get_role_by_name(SEEDED_OWNER_ROLE_NAME)?.ok_or(
            AccessStoreError::MissingSeededRole {
                name: SEEDED_OWNER_ROLE_NAME,
            },
        )?;
        if !owner_role.immutable {
            return Err(StoreError::from(AccessStoreError::SeededRoleNotImmutable {
                name: SEEDED_OWNER_ROLE_NAME,
                id: owner_role.id,
            }));
        }
        let clamped_ttl = ttl_secs.max(1).cast_unsigned();
        let (link, token) = self.create_access_link(&CreateAccessLinkSpec {
            role_id: owner_role.id,
            label: None,
            single_use: true,
            ttl_secs: Some(clamped_ttl),
            created_by_link_id: None,
        })?;
        let expires_at = link.expires_at.ok_or(AccessStoreError::InvalidTtl {
            ttl_secs: clamped_ttl,
        })?;
        Ok(AuthTokenGrant { token, expires_at })
    }

    fn redeem_auth_token(
        &self,
        token: &SecretToken,
        session_ttl_secs: i64,
    ) -> Result<Option<AuthSessionGrant>, Self::Error> {
        let clamped_ttl = session_ttl_secs.max(1).cast_unsigned();
        Ok(self
            .redeem_access_link(token, clamped_ttl)?
            .map(|(grant, _)| grant))
    }

    fn is_valid_session(&self, session: &SecretToken) -> Result<bool, Self::Error> {
        Ok(self.resolve_auth_session(session)?.is_some())
    }
}

pub(crate) fn generate_random_bytes<const N: usize>() -> Result<[u8; N], StoreError> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|err| StoreError::RandomSource {
        code: err.raw_os_error().unwrap_or(0).cast_unsigned(),
    })?;
    Ok(bytes)
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    encoded
}

pub(crate) fn generate_secret_token() -> Result<SecretToken, StoreError> {
    let bytes = generate_random_bytes::<32>()?;
    Ok(SecretToken::new(URL_SAFE_NO_PAD.encode(bytes)))
}

pub(crate) fn hash_secret(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut encoded = String::with_capacity(HASH_PREFIX.len() + digest.len() * 2);
    encoded.push_str(HASH_PREFIX);
    encoded.push_str(&encode_hex(&digest));
    encoded
}

pub(crate) fn is_well_formed_token(raw: &str) -> bool {
    (MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}
