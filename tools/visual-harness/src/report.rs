// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::fs;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::diff::DiffColoringParams;
use crate::env::{validate_single_filename, write_private_file};
use crate::error::{HarnessError, HarnessResult};
use crate::receipt::{
    BoundaryRecord, CaptureReceipt, CheckpointRecord, ComparisonResult, MeasurementRecord,
};

pub fn push_fmt(buf: &mut String, args: fmt::Arguments<'_>) {
    if let Err(err) = fmt::write(buf, args) {
        eprintln!("HTML formatting error: {err}");
    }
}

pub fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

pub fn png_data_uri(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(bytes))
}

pub fn png_file_data_uri(path: &Path) -> HarnessResult<String> {
    let bytes = fs::read(path)
        .map_err(|err| HarnessError::io(format!("read PNG {}", path.display()), err))?;
    Ok(png_data_uri(&bytes))
}

pub fn format_thousands(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    let len = raw.len();
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn render_diff_legend_html(params: &DiffColoringParams) -> String {
    let g = format!(
        "rgb({},{},{})",
        params.added_rgb[0], params.added_rgb[1], params.added_rgb[2]
    );
    let r = format!(
        "rgb({},{},{})",
        params.removed_rgb[0], params.removed_rgb[1], params.removed_rgb[2]
    );
    let b = format!(
        "rgb({},{},{})",
        params.neutral_rgb[0], params.neutral_rgb[1], params.neutral_rgb[2]
    );
    let radius = params.window_radius;
    let margin = params.contrast_margin;
    format!(
        r#"<section class="legend">
<h2>Diff coloring legend</h2>
<p>Changed pixels are recolored by a local-contrast heuristic, and the colors do not come from the element tree of the interface.</p>
<ul>
<li><span class="swatch" style="background:{g}"></span><strong>Green</strong> marks gained contrast against the pixels around them, meaning they appeared.</li>
<li><span class="swatch" style="background:{r}"></span><strong>Red</strong> marks lost contrast against the pixels around them, meaning they disappeared.</li>
<li><span class="swatch" style="background:{b}"></span><strong>Blue</strong> marks other changes without a clear direction.</li>
<li>A moved mark shows red where it used to sit and green where it sits now.</li>
<li>Window radius: {radius} pixels; contrast margin: {margin} luma units.</li>
<li>Unchanged pixels show the blended grayscale of the before image.</li>
</ul>
</section>"#
    )
}

fn append_measurements_table(
    html: &mut String,
    heading: Option<&str>,
    items: &[MeasurementRecord],
) {
    if items.is_empty() {
        return;
    }
    if let Some(title) = heading {
        push_fmt(html, format_args!("<h3>{}</h3>", escape_html(title)));
    }
    html.push_str(
        "<table><thead><tr><th>Status</th><th>Predicate</th><th>Actual</th></tr></thead><tbody>",
    );
    for m in items {
        let (cls, label) = if m.passed {
            ("ok", "PASS")
        } else if m.diagnostic {
            ("diag", "DIAGNOSTIC")
        } else {
            ("bad", "FAIL")
        };
        let actual_str = serde_json::to_string(&m.actual)
            .unwrap_or_else(|err| format!("<serialization error: {err}>"));
        push_fmt(
            html,
            format_args!(
                "<tr><td class=\"{cls}\">{label}</td><td>{}</td><td><pre>{}</pre></td></tr>",
                escape_html(&m.predicate),
                escape_html(&actual_str),
            ),
        );
    }
    html.push_str("</tbody></table>");
}

fn append_boundary_section(html: &mut String, boundaries: &[BoundaryRecord]) {
    html.push_str("<div class=\"card\"><h2>Data boundary</h2>");
    for boundary in boundaries {
        push_fmt(
            html,
            format_args!(
                "<h3>Variant: {}</h3><table><thead><tr><th>Key</th><th>Method</th><th>Path</th><th>Policy</th><th>Matched</th><th>Delivered</th></tr></thead><tbody>",
                escape_html(&boundary.variant)
            ),
        );
        for d in &boundary.deliveries {
            push_fmt(
                html,
                format_args!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    escape_html(&d.key),
                    escape_html(&d.method),
                    escape_html(&d.path),
                    escape_html(&d.policy),
                    d.matched_count,
                    d.delivered_count
                ),
            );
        }
        html.push_str("</tbody></table>");
        if !boundary.pending_local_assets.is_empty() {
            html.push_str("<h4>Pending / missing local assets</h4><ul>");
            for asset in &boundary.pending_local_assets {
                push_fmt(
                    html,
                    format_args!("<li class=\"bad\">{}</li>", escape_html(asset)),
                );
            }
            html.push_str("</ul>");
        }
        if !boundary.failures.is_empty() {
            html.push_str("<ul>");
            for f in &boundary.failures {
                push_fmt(
                    html,
                    format_args!("<li class=\"bad\">{}</li>", escape_html(f)),
                );
            }
            html.push_str("</ul>");
        }
    }
    html.push_str("</div>");
}

fn append_checkpoint_cards(
    html: &mut String,
    capture_dir: &Path,
    checkpoints: &[CheckpointRecord],
) -> HarnessResult<()> {
    html.push_str("<h2>Checkpoints</h2>");
    for cp in checkpoints {
        validate_single_filename("checkpoint image_file", &cp.image_file)?;
        let uri = png_file_data_uri(&capture_dir.join(&cp.image_file))?;
        push_fmt(
            html,
            format_args!(
                "<div class=\"card\"><h3>{}</h3><div class=\"meta\">Target: {} | Fonts: {} | Frames advanced: {}</div><img src=\"{uri}\" alt=\"{}\">",
                escape_html(&cp.name),
                escape_html(&cp.target),
                escape_html(&cp.readiness.loaded_fonts.join(", ")),
                cp.readiness.frames_advanced,
                escape_html(&cp.name),
            ),
        );
        append_measurements_table(html, None, &cp.measurements);
        html.push_str("</div>");
    }
    Ok(())
}

pub fn write_capture_report(
    capture_dir: &Path,
    receipt: &CaptureReceipt,
    out_path: &Path,
) -> HarnessResult<()> {
    let mut html = String::with_capacity(16 * 1024);
    let verdict_class = if receipt.run.passed { "pass" } else { "fail" };
    let verdict_text = if receipt.run.passed { "PASS" } else { "FAIL" };

    push_fmt(
        &mut html,
        format_args!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Capture report: {scene} ({cap})</title>
<style>
body {{ font-family: "DejaVu Sans", sans-serif; background: #f6f6f7; color: #1a1a1c; margin: 0; padding: 32px; }}
h1 {{ margin: 0 0 8px 0; font-size: 26px; }}
h2 {{ margin: 24px 0 10px 0; font-size: 20px; }}
h3 {{ margin: 18px 0 8px 0; font-size: 16px; }}
.verdict {{ display: inline-block; padding: 6px 14px; border-radius: 6px; font-weight: 700; color: #fff; margin-bottom: 16px; }}
.verdict.pass {{ background: #1e7f34; }}
.verdict.fail {{ background: #c51d24; }}
.meta {{ color: #555; font-size: 13px; margin-bottom: 16px; }}
.card {{ background: #fff; border: 1px solid #d8d8dd; border-radius: 8px; padding: 16px; margin-bottom: 16px; }}
.fail-list {{ background: #fff0f0; border: 1px solid #e2a2a2; border-radius: 8px; padding: 12px 24px; }}
img {{ max-width: 100%; border: 1px solid #d0d0d5; display: block; margin-top: 8px; }}
table {{ width: 100%; border-collapse: collapse; margin-top: 8px; font-size: 13px; }}
th, td {{ border: 1px solid #e0e0e5; padding: 6px 8px; text-align: left; vertical-align: top; }}
th {{ background: #f0f0f3; }}
.ok {{ color: #1e7f34; font-weight: 700; }}
.bad {{ color: #c51d24; font-weight: 700; }}
.diag {{ color: #7a5200; font-weight: 700; }}
pre {{ margin: 0; white-space: pre-wrap; word-break: break-word; font-size: 12px; }}
</style>
</head>
<body>
<h1>Capture: {scene}</h1>
<div class="verdict {verdict_class}">{verdict_text}</div>
<div class="meta">Capture: {cap} | Revision: {rev} | Inputs stable: {stable} | Engine: {engine}</div>
"#,
            scene = escape_html(&receipt.scene),
            cap = escape_html(&receipt.capture_name),
            rev = escape_html(&receipt.source.revision),
            stable = receipt.run.inputs_stable,
            engine = escape_html(&receipt.compatibility.engine_version),
        ),
    );

    if !receipt.run.failures.is_empty() {
        html.push_str("<div class=\"fail-list\"><h2>Failures</h2><ul>");
        for failure in &receipt.run.failures {
            push_fmt(&mut html, format_args!("<li>{}</li>", escape_html(failure)));
        }
        html.push_str("</ul></div>");
    }

    append_boundary_section(&mut html, &receipt.run.boundaries);
    append_checkpoint_cards(&mut html, capture_dir, &receipt.checkpoints)?;
    html.push_str("</body></html>");
    write_private_file(out_path, html.as_bytes())
}

fn append_comparison_checkpoint_card(
    html: &mut String,
    before_dir: &Path,
    after_dir: &Path,
    comparison_dir: &Path,
    cp: &crate::receipt::CheckpointComparisonResult,
) -> HarnessResult<()> {
    validate_single_filename("before_image", &cp.before_image)?;
    validate_single_filename("after_image", &cp.after_image)?;
    let before_uri = png_file_data_uri(&before_dir.join(&cp.before_image))?;
    let after_uri = png_file_data_uri(&after_dir.join(&cp.after_image))?;

    let meta_line = if cp.dimensions_differ {
        format!(
            "Dimensions differ: before {}x{}, after {}x{} (no pixel diff)",
            cp.before_dimensions.0,
            cp.before_dimensions.1,
            cp.after_dimensions.0,
            cp.after_dimensions.1
        )
    } else {
        format!(
            "Changed pixels: {} (added: {}, removed: {}, neutral: {}) | Ratio: {:.6}",
            format_thousands(cp.changed_pixels),
            format_thousands(cp.added_pixels),
            format_thousands(cp.removed_pixels),
            format_thousands(cp.neutral_pixels),
            cp.changed_ratio,
        )
    };

    let third_col = if let Some(diff_name) = cp.diff_image.as_deref() {
        validate_single_filename("diff_image", diff_name)?;
        let diff_uri = png_file_data_uri(&comparison_dir.join(diff_name))?;
        format!(
            "<div><div class=\"lbl\">Diff</div><img src=\"{diff_uri}\" alt=\"diff {}\"></div>",
            escape_html(&cp.checkpoint)
        )
    } else {
        format!(
            "<div><div class=\"lbl\">Diff</div><div class=\"size-note\">Dimensions differ: before {}x{}, after {}x{}. Capture identical checkpoint bounds.</div></div>",
            cp.before_dimensions.0,
            cp.before_dimensions.1,
            cp.after_dimensions.0,
            cp.after_dimensions.1
        )
    };

    push_fmt(
        html,
        format_args!(
            r#"<div class="card">
<h2>{name}</h2>
<div class="meta">{meta}</div>
<div class="triptych">
<div><div class="lbl">Before</div><img src="{before_uri}" alt="before {name}"></div>
<div><div class="lbl">After</div><img src="{after_uri}" alt="after {name}"></div>
{third_col}
</div>"#,
            name = escape_html(&cp.checkpoint),
            meta = escape_html(&meta_line),
        ),
    );
    append_measurements_table(
        html,
        Some("Before measured checks"),
        &cp.before_measurements,
    );
    append_measurements_table(html, Some("After measured checks"), &cp.after_measurements);
    html.push_str("</div>");
    Ok(())
}

pub fn write_comparison_report(
    before_dir: &Path,
    after_dir: &Path,
    comparison_dir: &Path,
    result: &ComparisonResult,
    out_path: &Path,
) -> HarnessResult<()> {
    let mut html = String::with_capacity(24 * 1024);
    let verdict_class = if result.passed { "pass" } else { "fail" };
    let verdict_text = if result.passed {
        "PASS (0 changed pixels, all checks passed)"
    } else {
        "FAIL (difference or failure detected; no baseline has been approved)"
    };

    push_fmt(
        &mut html,
        format_args!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Comparison: {before} vs {after}</title>
<style>
body {{ font-family: "DejaVu Sans", sans-serif; background: #f6f6f7; color: #1a1a1c; margin: 0; padding: 32px; }}
h1 {{ margin: 0 0 8px 0; font-size: 26px; }}
h2 {{ margin: 20px 0 10px 0; font-size: 20px; }}
h3 {{ margin: 14px 0 6px 0; font-size: 15px; }}
.verdict {{ display: inline-block; padding: 6px 14px; border-radius: 6px; font-weight: 700; color: #fff; margin-bottom: 16px; }}
.verdict.pass {{ background: #1e7f34; }}
.verdict.fail {{ background: #c51d24; }}
.meta {{ color: #555; font-size: 13px; margin-bottom: 16px; }}
.legend {{ background: #fff; border: 1px solid #d8d8dd; border-radius: 8px; padding: 16px; margin-bottom: 20px; font-size: 13px; }}
.swatch {{ display: inline-block; width: 12px; height: 12px; border-radius: 2px; margin-right: 6px; vertical-align: middle; }}
.fail-list {{ background: #fff0f0; border: 1px solid #e2a2a2; border-radius: 8px; padding: 12px 24px; margin-bottom: 16px; }}
.card {{ background: #fff; border: 1px solid #d8d8dd; border-radius: 8px; padding: 16px; margin-bottom: 20px; }}
.triptych {{ display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 12px; }}
.triptych img {{ width: 100%; border: 1px solid #d0d0d5; display: block; }}
.lbl {{ font-size: 12px; font-weight: 700; color: #555; margin-bottom: 4px; }}
.size-note {{ background: #fff0f0; border: 1px solid #e2a2a2; border-radius: 6px; padding: 12px; color: #8c1419; font-size: 13px; }}
table {{ width: 100%; border-collapse: collapse; margin-top: 8px; font-size: 13px; }}
th, td {{ border: 1px solid #e0e0e5; padding: 6px 8px; text-align: left; vertical-align: top; }}
th {{ background: #f0f0f3; }}
.ok {{ color: #1e7f34; font-weight: 700; }}
.bad {{ color: #c51d24; font-weight: 700; }}
.diag {{ color: #7a5200; font-weight: 700; }}
pre {{ margin: 0; white-space: pre-wrap; word-break: break-word; font-size: 12px; }}
</style>
</head>
<body>
<h1>Comparison: {scene}</h1>
<div class="verdict {verdict_class}">{verdict_text}</div>
<div class="meta">Before: {before} ({brev}) | After: {after} ({arev})</div>
"#,
            scene = escape_html(&result.scene),
            before = escape_html(&result.before_capture),
            after = escape_html(&result.after_capture),
            brev = escape_html(&result.before_revision),
            arev = escape_html(&result.after_revision),
        ),
    );

    if !result.failures.is_empty() {
        html.push_str("<div class=\"fail-list\"><h2>Failures</h2><ul>");
        for f in &result.failures {
            push_fmt(&mut html, format_args!("<li>{}</li>", escape_html(f)));
        }
        html.push_str("</ul></div>");
    }

    html.push_str(&render_diff_legend_html(&result.diff_coloring));

    for cp in &result.checkpoints {
        append_comparison_checkpoint_card(&mut html, before_dir, after_dir, comparison_dir, cp)?;
    }

    html.push_str("</body></html>");
    write_private_file(out_path, html.as_bytes())
}
