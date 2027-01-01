// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::llm::{InvalidProviderInstanceId, ProviderConfigError};

use crate::StoreError;

#[derive(Debug)]
pub enum ProviderInstanceStoreError {
    Store(StoreError),
    Config(ProviderConfigError),
    InvalidId(InvalidProviderInstanceId),
    InvalidStoredValue { column: &'static str, raw: String },
    IntegerOverflow { column: &'static str },
}

impl fmt::Display for ProviderInstanceStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => err.fmt(formatter),
            Self::Config(err) => err.fmt(formatter),
            Self::InvalidId(err) => err.fmt(formatter),
            Self::InvalidStoredValue { column, raw } => {
                write!(formatter, "invalid stored {column}: {raw}")
            }
            Self::IntegerOverflow { column } => {
                write!(formatter, "integer value out of range for {column}")
            }
        }
    }
}

impl Error for ProviderInstanceStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Config(err) => Some(err),
            Self::InvalidId(err) => Some(err),
            Self::InvalidStoredValue { .. } | Self::IntegerOverflow { .. } => None,
        }
    }
}

impl From<StoreError> for ProviderInstanceStoreError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<ProviderConfigError> for ProviderInstanceStoreError {
    fn from(err: ProviderConfigError) -> Self {
        Self::Config(err)
    }
}

impl From<InvalidProviderInstanceId> for ProviderInstanceStoreError {
    fn from(err: InvalidProviderInstanceId) -> Self {
        Self::InvalidId(err)
    }
}
