// SPDX-License-Identifier: AGPL-3.0-only

const KIB: u64 = 1024;
const MIB: u64 = KIB * 1024;
const GIB: u64 = MIB * 1024;
const TIB: u64 = GIB * 1024;

#[derive(Clone, Copy)]
struct UnitStep {
    divisor: u64,
    suffix: &'static str,
    decimals: u8,
    drop_decimals_at: Option<u64>,
}

const BYTE_UNITS: [UnitStep; 5] = [
    UnitStep {
        divisor: 1,
        suffix: "B",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: KIB,
        suffix: "KiB",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: MIB,
        suffix: "MiB",
        decimals: 1,
        drop_decimals_at: Some(100),
    },
    UnitStep {
        divisor: GIB,
        suffix: "GiB",
        decimals: 1,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: TIB,
        suffix: "TiB",
        decimals: 1,
        drop_decimals_at: None,
    },
];

const COMPACT_BYTE_UNITS: [UnitStep; 5] = [
    UnitStep {
        divisor: 1,
        suffix: "B",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: KIB,
        suffix: "K",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: MIB,
        suffix: "M",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: GIB,
        suffix: "G",
        decimals: 1,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: TIB,
        suffix: "T",
        decimals: 1,
        drop_decimals_at: None,
    },
];

const RATE_UNITS: [UnitStep; 5] = [
    UnitStep {
        divisor: 1,
        suffix: "B/s",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: KIB,
        suffix: "KiB/s",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: MIB,
        suffix: "MiB/s",
        decimals: 1,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: GIB,
        suffix: "GiB/s",
        decimals: 1,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: TIB,
        suffix: "TiB/s",
        decimals: 1,
        drop_decimals_at: None,
    },
];

const COUNT_UNITS: [UnitStep; 4] = [
    UnitStep {
        divisor: 1,
        suffix: "",
        decimals: 0,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: 1_000,
        suffix: "k",
        decimals: 1,
        drop_decimals_at: Some(10),
    },
    UnitStep {
        divisor: 1_000_000,
        suffix: "M",
        decimals: 1,
        drop_decimals_at: None,
    },
    UnitStep {
        divisor: 1_000_000_000,
        suffix: "B",
        decimals: 1,
        drop_decimals_at: None,
    },
];

pub(super) fn format_bytes(bytes: u64) -> String {
    let (number, unit) = scale_with_units(bytes, &BYTE_UNITS);
    format!("{number} {unit}")
}

pub(super) fn format_optional_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| String::from("—"), format_bytes)
}

pub(super) fn format_bytes_compact(bytes: u64) -> String {
    let (number, unit) = scale_with_units(bytes, &COMPACT_BYTE_UNITS);
    format!("{number}{unit}")
}

pub(super) fn format_rate(bytes_per_sec: u64) -> String {
    let (number, unit) = split_rate(bytes_per_sec);
    format!("{number} {unit}")
}

pub(super) fn split_rate(bytes_per_sec: u64) -> (String, &'static str) {
    scale_with_units(bytes_per_sec, &RATE_UNITS)
}

pub(super) fn format_compact_count(value: u64) -> String {
    let (number, unit) = scale_with_units(value, &COUNT_UNITS);
    format!("{number}{unit}")
}

pub(super) fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

pub(super) fn format_freq_mhz(freq_mhz: u64) -> String {
    if freq_mhz >= 1000 {
        let ghz_hundredths = freq_mhz / 10;
        let whole = ghz_hundredths / 100;
        let frac = ghz_hundredths % 100;
        format!("{whole}.{frac:02} GHz")
    } else {
        format!("{freq_mhz} MHz")
    }
}

pub(super) fn format_whole_percent(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return String::from("0");
    }
    let clamped = value.clamp(0.0, 100.0);
    format!("{clamped:.0}")
}

pub(super) fn format_psi(avg10: f64) -> String {
    if !avg10.is_finite() || avg10 < 0.0 {
        return String::from("0.00%");
    }
    format!("{avg10:.2}%")
}

pub(super) fn ratio_percent(part: u64, total: u64) -> f64 {
    if total == 0 || part == 0 {
        return 0.0;
    }
    let scaled = u128::from(part.min(total)).saturating_mul(10_000) / u128::from(total);
    let basis_points = u32::try_from(scaled).unwrap_or(10_000);
    f64::from(basis_points) / 100.0
}

pub(super) fn width_style(percent: f64) -> String {
    let clamped = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    format!("width:{clamped:.2}%")
}

pub(super) fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    let word = if count == 1 { singular } else { plural };
    format!("{count} {word}")
}

fn scale_with_units(value: u64, units: &[UnitStep]) -> (String, &'static str) {
    let mut index = units
        .iter()
        .rposition(|step| value >= step.divisor)
        .unwrap_or(0);

    loop {
        let step = units[index];
        let mut decimals = step.decimals;
        let mut rounded = rounded_scaled(value, step.divisor, decimals);

        if decimals > 0
            && let Some(threshold) = step.drop_decimals_at
            && rounded >= u128::from(threshold) * decimal_scale(decimals)
        {
            decimals = 0;
            rounded = rounded_scaled(value, step.divisor, 0);
        }

        if let Some(next_step) = units.get(index + 1) {
            let ratio = u128::from(next_step.divisor / step.divisor);
            if rounded >= ratio * decimal_scale(decimals) {
                index += 1;
                continue;
            }
        }

        let formatted = if decimals == 0 {
            rounded.to_string()
        } else {
            let scale = decimal_scale(decimals);
            let whole = rounded / scale;
            let frac = rounded % scale;
            format!("{whole}.{frac}")
        };
        return (formatted, step.suffix);
    }
}

const fn decimal_scale(decimals: u8) -> u128 {
    if decimals == 0 { 1 } else { 10 }
}

fn rounded_scaled(value: u64, divisor: u64, decimals: u8) -> u128 {
    let scale = decimal_scale(decimals);
    let div = u128::from(divisor);
    (u128::from(value)
        .saturating_mul(scale)
        .saturating_add(div / 2))
        / div
}
