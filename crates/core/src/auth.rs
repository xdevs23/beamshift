// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

pub const DEFAULT_TOKEN_TTL_SECS: i64 = 10 * 60;
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;
pub const MIN_TOKEN_CHARS: usize = 32;
pub const MAX_TOKEN_CHARS: usize = 128;

#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretToken([REDACTED])")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthTokenGrant {
    pub token: SecretToken,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSessionGrant {
    pub session: SecretToken,
    pub expires_at: i64,
}

pub trait AuthStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    /// Returns [`Self::Error`] if random generation or inserting fails.
    fn create_auth_token(&self, ttl_secs: i64) -> Result<AuthTokenGrant, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if querying, redeeming, or creating the session fails.
    fn redeem_auth_token(
        &self,
        token: &SecretToken,
        session_ttl_secs: i64,
    ) -> Result<Option<AuthSessionGrant>, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if querying sessions fails.
    fn is_valid_session(&self, session: &SecretToken) -> Result<bool, Self::Error>;
}
