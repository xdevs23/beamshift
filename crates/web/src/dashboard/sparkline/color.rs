// SPDX-License-Identifier: AGPL-3.0-only

pub(super) fn resolve_css_var(element: &web_sys::Element, name: &str) -> String {
    web_sys::window()
        .and_then(|win| win.get_computed_style(element).ok().flatten())
        .and_then(|style| style.get_property_value(name).ok())
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| String::from("#888888"))
}

pub(super) fn color_with_alpha(color: &str, alpha: f64) -> String {
    let trimmed = color.trim();
    let clamped = alpha.clamp(0.0, 1.0);
    if let Some(hex) = trimmed.strip_prefix('#')
        && let Some((r, g, b)) = parse_hex_rgb(hex)
    {
        return format!("rgba({r}, {g}, {b}, {clamped:.3})");
    }
    if let Some((prefix, body)) = split_css_func(trimmed) {
        if matches!(prefix, "oklch" | "oklab" | "lab" | "lch" | "hsl" | "hwb") {
            let channels = body.split('/').next().unwrap_or(body).trim();
            return format!("{prefix}({channels} / {clamped:.3})");
        }
        if prefix == "rgb" || prefix == "rgba" {
            if body.contains(',') {
                let mut parts = body.split(',').map(str::trim);
                if let (Some(r), Some(g), Some(b)) = (parts.next(), parts.next(), parts.next()) {
                    return format!("rgba({r}, {g}, {b}, {clamped:.3})");
                }
            } else {
                let channels = body.split('/').next().unwrap_or(body).trim();
                return format!("rgb({channels} / {clamped:.3})");
            }
        }
    }
    let pct = clamped * 100.0;
    format!("color-mix(in srgb, {trimmed} {pct:.1}%, transparent)")
}

fn split_css_func(color: &str) -> Option<(&str, &str)> {
    let open = color.find('(')?;
    let body = color.get(open + 1..)?.strip_suffix(')')?;
    let prefix = color.get(..open)?.trim();
    Some((prefix, body))
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    match hex.len() {
        6 => Some((
            u8::from_str_radix(hex.get(0..2)?, 16).ok()?,
            u8::from_str_radix(hex.get(2..4)?, 16).ok()?,
            u8::from_str_radix(hex.get(4..6)?, 16).ok()?,
        )),
        3 => {
            let r = u8::from_str_radix(hex.get(0..1)?, 16).ok()?;
            let g = u8::from_str_radix(hex.get(1..2)?, 16).ok()?;
            let b = u8::from_str_radix(hex.get(2..3)?, 16).ok()?;
            Some((r * 17, g * 17, b * 17))
        }
        _ => None,
    }
}
