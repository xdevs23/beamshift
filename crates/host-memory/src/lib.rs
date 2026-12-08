// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::error::Error;
use std::num::{ParseFloatError, ParseIntError};
use std::{fmt, fs, io};

const MEMINFO_PATH: &str = "/proc/meminfo";
const MEMORY_PRESSURE_PATH: &str = "/proc/pressure/memory";
const KIB_BYTES: u64 = 1024;
const FULL_STALL_AVG10: &str = "avg10";
const FULL_STALL_TOTAL: &str = "total";

#[derive(Debug, Clone, Copy)]
pub struct HostMemory {
    total_kib: u64,
    available_kib: u64,
}

impl HostMemory {
    #[must_use]
    pub fn total_kib(self) -> u64 {
        self.total_kib
    }

    #[must_use]
    pub fn available_kib(self) -> u64 {
        self.available_kib
    }

    #[must_use]
    pub fn available_bytes(self) -> u64 {
        self.available_kib.saturating_mul(KIB_BYTES)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FullMemoryStall {
    avg10_percent: f64,
    total_micros: u64,
}

impl FullMemoryStall {
    #[must_use]
    pub fn avg10_percent(self) -> f64 {
        self.avg10_percent
    }

    #[must_use]
    pub fn total_micros(self) -> u64 {
        self.total_micros
    }
}

#[derive(Debug)]
pub enum HostMemoryError {
    Read {
        path: &'static str,
        source: io::Error,
    },
    MissingField {
        path: &'static str,
        field: &'static str,
    },
    MissingKibUnit {
        path: &'static str,
        field: &'static str,
    },
    InvalidInteger {
        path: &'static str,
        field: &'static str,
        source: ParseIntError,
    },
    InvalidPercent {
        path: &'static str,
        field: &'static str,
        source: ParseFloatError,
    },
}

impl fmt::Display for HostMemoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, .. } => write!(formatter, "failed to read {path}"),
            Self::MissingField { path, field } => write!(formatter, "{path} has no {field} field"),
            Self::MissingKibUnit { path, field } => {
                write!(formatter, "{field} in {path} is not given in kB")
            }
            Self::InvalidInteger { path, field, .. } => {
                write!(formatter, "{field} in {path} is not a whole number")
            }
            Self::InvalidPercent { path, field, .. } => {
                write!(formatter, "{field} in {path} is not a percentage")
            }
        }
    }
}

impl Error for HostMemoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::InvalidInteger { source, .. } => Some(source),
            Self::InvalidPercent { source, .. } => Some(source),
            Self::MissingField { .. } | Self::MissingKibUnit { .. } => None,
        }
    }
}

/// # Errors
///
/// Returns an error when `/proc/meminfo` cannot be read or lacks a valid `MemTotal` or
/// `MemAvailable` entry.
pub fn read_meminfo() -> Result<HostMemory, HostMemoryError> {
    let meminfo = read(MEMINFO_PATH)?;
    Ok(HostMemory {
        total_kib: meminfo_kib(&meminfo, "MemTotal")?,
        available_kib: meminfo_kib(&meminfo, "MemAvailable")?,
    })
}

/// # Errors
///
/// Returns an error when `/proc/pressure/memory` cannot be read or lacks a valid `full` line.
pub fn read_full_memory_stall() -> Result<FullMemoryStall, HostMemoryError> {
    let report = read(MEMORY_PRESSURE_PATH)?;
    let fields = report
        .lines()
        .find_map(|line| line.strip_prefix("full "))
        .ok_or(HostMemoryError::MissingField {
            path: MEMORY_PRESSURE_PATH,
            field: "full",
        })?;
    Ok(FullMemoryStall {
        avg10_percent: stall_field(fields, FULL_STALL_AVG10)?
            .parse()
            .map_err(|source| HostMemoryError::InvalidPercent {
                path: MEMORY_PRESSURE_PATH,
                field: FULL_STALL_AVG10,
                source,
            })?,
        total_micros: stall_field(fields, FULL_STALL_TOTAL)?
            .parse()
            .map_err(|source| HostMemoryError::InvalidInteger {
                path: MEMORY_PRESSURE_PATH,
                field: FULL_STALL_TOTAL,
                source,
            })?,
    })
}

fn read(path: &'static str) -> Result<String, HostMemoryError> {
    fs::read_to_string(path).map_err(|source| HostMemoryError::Read { path, source })
}

fn meminfo_kib(meminfo: &str, field: &'static str) -> Result<u64, HostMemoryError> {
    let value = meminfo
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(key, _)| *key == field)
                .map(|(_, value)| value)
        })
        .ok_or(HostMemoryError::MissingField {
            path: MEMINFO_PATH,
            field,
        })?;
    value
        .trim()
        .strip_suffix("kB")
        .ok_or(HostMemoryError::MissingKibUnit {
            path: MEMINFO_PATH,
            field,
        })?
        .trim_end()
        .parse()
        .map_err(|source| HostMemoryError::InvalidInteger {
            path: MEMINFO_PATH,
            field,
            source,
        })
}

fn stall_field<'report>(
    fields: &'report str,
    field: &'static str,
) -> Result<&'report str, HostMemoryError> {
    fields
        .split_whitespace()
        .find_map(|entry| {
            entry
                .split_once('=')
                .filter(|(key, _)| *key == field)
                .map(|(_, value)| value)
        })
        .ok_or(HostMemoryError::MissingField {
            path: MEMORY_PRESSURE_PATH,
            field,
        })
}
