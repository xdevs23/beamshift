// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use tracing::debug;

const MEMINFO_PATH: &str = "/proc/meminfo";
// Product choice: the host counts as under pressure below 15 % or about 1.5 GiB of available memory.
const LOW_AVAILABLE_PERCENT: u64 = 15;
const LOW_AVAILABLE_KIB: u64 = 1_536_000;

pub(crate) fn is_high_pressure() -> bool {
    match fs::read_to_string(MEMINFO_PATH) {
        Ok(text) => HostMemory::parse(&text).is_some_and(HostMemory::is_high_pressure),
        Err(error) => {
            debug!(%error, "host memory information unavailable");
            false
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HostMemory {
    total_kib: u64,
    available_kib: u64,
}

impl HostMemory {
    fn parse(meminfo: &str) -> Option<Self> {
        let mut total_kib = None;
        let mut available_kib = None;
        for line in meminfo.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key {
                "MemTotal" => total_kib = parse_kib(value),
                "MemAvailable" => available_kib = parse_kib(value),
                _ => {}
            }
        }
        Some(Self {
            total_kib: total_kib?,
            available_kib: available_kib?,
        })
    }

    fn is_high_pressure(self) -> bool {
        self.available_kib < LOW_AVAILABLE_KIB
            || self.available_kib.saturating_mul(100)
                < self.total_kib.saturating_mul(LOW_AVAILABLE_PERCENT)
    }
}

fn parse_kib(value: &str) -> Option<u64> {
    value.trim().strip_suffix("kB")?.trim_end().parse().ok()
}
