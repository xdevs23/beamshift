// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::Write;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_core::auth::{
    AuthSessionGrant, AuthStore, AuthTokenGrant, MAX_TOKEN_CHARS, MIN_TOKEN_CHARS, SecretToken,
};
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::{SqliteStore, StoreError, unix_millis_now};

const HASH_PREFIX: &str = "sha256:";

impl AuthStore for SqliteStore {
    type Error = StoreError;

    fn create_auth_token(&self, ttl_secs: i64) -> Result<AuthTokenGrant, Self::Error> {
        let now = unix_millis_now()?;
        let ttl_ms = ttl_secs.max(1).saturating_mul(1_000);
        let expires_at = now.saturating_add(ttl_ms);
        let secret = generate_secret_token()?;
        let token_hash = hash_secret(secret.expose_secret());

        self.transact(move |transaction| {
            let _purged_tokens = transaction
                .execute(
                    "DELETE FROM auth_tokens WHERE expires_at <= ?1 OR used_at IS NOT NULL;",
                    params![now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "purge expired auth_tokens",
                    source,
                })?;
            let _purged_sessions = transaction
                .execute(
                    "DELETE FROM auth_sessions WHERE expires_at <= ?1;",
                    params![now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "purge expired auth_sessions",
                    source,
                })?;
            let inserted = transaction
                .execute(
                    "INSERT INTO auth_tokens (token_hash, expires_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4);",
                    params![token_hash.as_str(), expires_at, now, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert auth_token",
                    source,
                })?;
            if inserted != 1 {
                return Err(StoreError::VerifyPragma {
                    pragma: "create_auth_token affected rows",
                    expected: "1",
                    actual: inserted.to_string(),
                });
            }
            Ok(())
        })?;

        Ok(AuthTokenGrant {
            token: secret,
            expires_at,
        })
    }

    fn redeem_auth_token(
        &self,
        token: &SecretToken,
        session_ttl_secs: i64,
    ) -> Result<Option<AuthSessionGrant>, Self::Error> {
        let raw = token.expose_secret();
        if !is_well_formed_token(raw) {
            return Ok(None);
        }

        let now = unix_millis_now()?;
        let token_hash = hash_secret(raw);
        let session_ttl_ms = session_ttl_secs.max(1).saturating_mul(1_000);
        let session_expires_at = now.saturating_add(session_ttl_ms);
        let session_secret = generate_secret_token()?;
        let session_hash = hash_secret(session_secret.expose_secret());

        let redeemed = self.transact(move |transaction| {
            let affected = transaction
                .execute(
                    "UPDATE auth_tokens
                     SET used_at = ?2, updated_at = ?2
                     WHERE token_hash = ?1 AND used_at IS NULL AND expires_at > ?2;",
                    params![token_hash.as_str(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "redeem auth_token",
                    source,
                })?;
            if affected != 1 {
                return Ok(false);
            }

            let inserted = transaction
                .execute(
                    "INSERT INTO auth_sessions (token_hash, expires_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4);",
                    params![session_hash.as_str(), session_expires_at, now, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert auth_session",
                    source,
                })?;
            if inserted != 1 {
                return Err(StoreError::VerifyPragma {
                    pragma: "insert auth_session affected rows",
                    expected: "1",
                    actual: inserted.to_string(),
                });
            }
            Ok(true)
        })?;

        if redeemed {
            Ok(Some(AuthSessionGrant {
                session: session_secret,
                expires_at: session_expires_at,
            }))
        } else {
            Ok(None)
        }
    }

    fn is_valid_session(&self, session: &SecretToken) -> Result<bool, Self::Error> {
        let raw = session.expose_secret();
        if !is_well_formed_token(raw) {
            return Ok(false);
        }

        let now = unix_millis_now()?;
        let session_hash = hash_secret(raw);
        self.with_connection(move |connection| {
            let found: Option<i64> = connection
                .query_row(
                    "SELECT 1
                     FROM auth_sessions
                     WHERE token_hash = ?1 AND expires_at > ?2;",
                    params![session_hash.as_str(), now],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "validate auth_session",
                    source,
                })?;
            Ok(found.is_some())
        })
    }
}

fn generate_secret_token() -> Result<SecretToken, StoreError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| StoreError::RandomSource {
        code: err.raw_os_error().unwrap_or(0).cast_unsigned(),
    })?;
    Ok(SecretToken::new(URL_SAFE_NO_PAD.encode(bytes)))
}

fn hash_secret(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut encoded = String::with_capacity(HASH_PREFIX.len() + digest.len() * 2);
    encoded.push_str(HASH_PREFIX);
    for byte in digest {
        let _written = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn is_well_formed_token(raw: &str) -> bool {
    (MIN_TOKEN_CHARS..=MAX_TOKEN_CHARS).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}
