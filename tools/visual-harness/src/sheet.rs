// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use tokio::sync::watch;
use uuid::Uuid;

use crate::cdp::ChromiumProcess;
use crate::diff::{DIFF_REGION_MARGIN, DiffColoringParams, PixelBBox, compare_images};
use crate::env::{
    LauncherEnv, ensure_dir_exists, ensure_private_dir, normalize_path_lexical, validate_safe_name,
    validate_single_filename,
};
use crate::error::{HarnessError, HarnessResult};
use crate::png_codec::{decode_png_file, encode_png};
use crate::receipt::{CaptureReceipt, CheckpointRecord, ComparisonOptions};
use crate::report::{
    escape_html, format_thousands, png_data_uri, png_file_data_uri, push_fmt,
    render_diff_legend_html,
};

pub const SHEET_WIDTH_PX: u32 = 2738;
pub const SHEET_MAX_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ChangedSheetEntry {
    pub name: String,
    pub before_file: String,
    pub after_file: String,
    pub dimensions_differ: bool,
    pub before_dims: (u32, u32),
    pub after_dims: (u32, u32),
    pub changed_pixels: u64,
    pub region: Option<PixelBBox>,
    pub before_crop_png: Option<Vec<u8>>,
    pub after_crop_png: Option<Vec<u8>>,
    pub diff_crop_png: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct NamedImageEntry {
    pub name: String,
    pub file: String,
}

#[derive(Debug, Clone, Default)]
pub struct VariantSheetGroups {
    pub variant: String,
    pub changed: Vec<ChangedSheetEntry>,
    pub new_items: Vec<NamedImageEntry>,
    pub identical: Vec<NamedImageEntry>,
    pub before_only: Vec<String>,
}

fn classify_paired_checkpoint(
    before_dir: &Path,
    after_dir: &Path,
    before_rec: &CheckpointRecord,
    after_rec: &CheckpointRecord,
    groups: &mut VariantSheetGroups,
) -> HarnessResult<()> {
    validate_single_filename("before image_file", &before_rec.image_file)?;
    let before_img = decode_png_file(&before_dir.join(&before_rec.image_file))?;
    let after_img = decode_png_file(&after_dir.join(&after_rec.image_file))?;
    if before_img.width != after_img.width || before_img.height != after_img.height {
        groups.changed.push(ChangedSheetEntry {
            name: after_rec.name.clone(),
            before_file: before_rec.image_file.clone(),
            after_file: after_rec.image_file.clone(),
            dimensions_differ: true,
            before_dims: (before_img.width, before_img.height),
            after_dims: (after_img.width, after_img.height),
            changed_pixels: 0,
            region: None,
            before_crop_png: None,
            after_crop_png: None,
            diff_crop_png: None,
        });
        return Ok(());
    }

    let diff = compare_images(
        &after_rec.name,
        &before_img,
        &after_img,
        &ComparisonOptions::default(),
        &DiffColoringParams::default(),
    )?;
    if diff.changed_pixels == 0 {
        groups.identical.push(NamedImageEntry {
            name: after_rec.name.clone(),
            file: after_rec.image_file.clone(),
        });
        return Ok(());
    }

    let region = diff
        .changed_bbox
        .map(|bbox| bbox.expand_clamped(DIFF_REGION_MARGIN, before_img.width, before_img.height));
    let (before_crop_png, after_crop_png, diff_crop_png) = if let Some(reg) = region {
        let bc = before_img.crop(reg.x, reg.y, reg.width, reg.height)?;
        let ac = after_img.crop(reg.x, reg.y, reg.width, reg.height)?;
        let dc = diff
            .colored_diff_image
            .crop(reg.x, reg.y, reg.width, reg.height)?;
        (
            Some(encode_png(&bc)?),
            Some(encode_png(&ac)?),
            Some(encode_png(&dc)?),
        )
    } else {
        (None, None, None)
    };
    groups.changed.push(ChangedSheetEntry {
        name: after_rec.name.clone(),
        before_file: before_rec.image_file.clone(),
        after_file: after_rec.image_file.clone(),
        dimensions_differ: false,
        before_dims: (before_img.width, before_img.height),
        after_dims: (after_img.width, after_img.height),
        changed_pixels: diff.changed_pixels,
        region,
        before_crop_png,
        after_crop_png,
        diff_crop_png,
    });
    Ok(())
}

pub fn group_variant_checkpoints(
    variant: &str,
    before_dir: &Path,
    after_dir: &Path,
    before_checkpoints: &[CheckpointRecord],
    after_checkpoints: &[CheckpointRecord],
) -> HarnessResult<VariantSheetGroups> {
    let mut before_by_cp = BTreeMap::<String, &CheckpointRecord>::new();
    for cp in before_checkpoints.iter().filter(|c| c.variant == variant) {
        if before_by_cp.insert(cp.checkpoint.clone(), cp).is_some() {
            return Err(HarnessError::assertion(format!(
                "duplicate before checkpoint {:?} in variant {variant:?}",
                cp.checkpoint
            )));
        }
    }
    let mut after_order = Vec::new();
    let mut after_by_cp = BTreeMap::<String, &CheckpointRecord>::new();
    for cp in after_checkpoints.iter().filter(|c| c.variant == variant) {
        if after_by_cp.insert(cp.checkpoint.clone(), cp).is_some() {
            return Err(HarnessError::assertion(format!(
                "duplicate after checkpoint {:?} in variant {variant:?}",
                cp.checkpoint
            )));
        }
        after_order.push(cp.checkpoint.clone());
    }

    let mut groups = VariantSheetGroups {
        variant: variant.to_owned(),
        ..VariantSheetGroups::default()
    };

    for cp_name in &after_order {
        let Some(after_rec) = after_by_cp.get(cp_name).copied() else {
            continue;
        };
        validate_single_filename("after image_file", &after_rec.image_file)?;
        if let Some(before_rec) = before_by_cp.get(cp_name).copied() {
            classify_paired_checkpoint(before_dir, after_dir, before_rec, after_rec, &mut groups)?;
        } else {
            groups.new_items.push(NamedImageEntry {
                name: after_rec.name.clone(),
                file: after_rec.image_file.clone(),
            });
        }
    }

    for cp in before_checkpoints.iter().filter(|c| c.variant == variant) {
        if !after_by_cp.contains_key(&cp.checkpoint) {
            groups.before_only.push(cp.name.clone());
        }
    }

    Ok(groups)
}

pub fn resolve_sheet_output_path(env: &LauncherEnv, output: &Path) -> HarnessResult<PathBuf> {
    let abs = if output.is_absolute() {
        normalize_path_lexical(output)
    } else {
        normalize_path_lexical(&env.repo_root.join(output))
    };
    let is_png = abs
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
    if !is_png {
        return Err(HarnessError::InvalidOutputPath {
            path: abs,
            reason: String::from("output file path must end in .png"),
        });
    }

    let cache_root = env.repo_root.join(".cache");
    ensure_dir_exists(&cache_root)?;
    let canon_cache = fs::canonicalize(&cache_root)
        .map_err(|err| HarnessError::io(format!("canonicalize {}", cache_root.display()), err))?;

    let lex_cache = normalize_path_lexical(&cache_root);
    if !abs.starts_with(&lex_cache) && !abs.starts_with(&canon_cache) {
        return Err(HarnessError::InvalidOutputPath {
            path: abs,
            reason: format!(
                "output path must be inside project cache ({})",
                lex_cache.display()
            ),
        });
    }

    match fs::symlink_metadata(&abs) {
        Ok(_) => return Err(HarnessError::ExistingOutput { path: abs }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(HarnessError::io(
                format!("stat output path {}", abs.display()),
                err,
            ));
        }
    }

    let mut ancestor = abs.parent();
    while let Some(dir) = ancestor {
        if dir.exists() {
            let canon_dir = fs::canonicalize(dir).map_err(|err| {
                HarnessError::io(format!("canonicalize ancestor {}", dir.display()), err)
            })?;
            if !canon_dir.starts_with(&canon_cache) {
                return Err(HarnessError::InvalidOutputPath {
                    path: abs,
                    reason: format!(
                        "resolved parent directory {} escapes project cache {}",
                        canon_dir.display(),
                        canon_cache.display()
                    ),
                });
            }
            break;
        }
        ancestor = dir.parent();
    }

    Ok(abs)
}

pub fn validate_sheet_inputs(
    env: &LauncherEnv,
    before_name: &str,
    after_name: &str,
    requested_variants: &[String],
) -> HarnessResult<(
    PathBuf,
    CaptureReceipt,
    PathBuf,
    CaptureReceipt,
    Vec<String>,
)> {
    validate_safe_name("capture name", before_name)?;
    validate_safe_name("capture name", after_name)?;

    let before_dir = env.captures_dir().join(before_name);
    if !before_dir.is_dir() {
        return Err(HarnessError::MissingCapture {
            name: before_name.to_owned(),
        });
    }
    let after_dir = env.captures_dir().join(after_name);
    if !after_dir.is_dir() {
        return Err(HarnessError::MissingCapture {
            name: after_name.to_owned(),
        });
    }

    let before_receipt = CaptureReceipt::read_from(before_name, &before_dir.join("receipt.json"))?;
    let after_receipt = CaptureReceipt::read_from(after_name, &after_dir.join("receipt.json"))?;

    if before_receipt.source.revision.trim().is_empty() {
        return Err(HarnessError::InvalidReceipt {
            capture: before_name.to_owned(),
            reason: String::from("receipt does not record source revision"),
        });
    }
    if after_receipt.source.revision.trim().is_empty() {
        return Err(HarnessError::InvalidReceipt {
            capture: after_name.to_owned(),
            reason: String::from("receipt does not record source revision"),
        });
    }

    if before_receipt.scene != after_receipt.scene {
        return Err(HarnessError::IncompatibleCaptures {
            before: before_name.to_owned(),
            after: after_name.to_owned(),
            reasons: vec![format!(
                "captures show different scenes: {before_name:?} is {:?}, {after_name:?} is {:?}; capture the same scene twice",
                before_receipt.scene, after_receipt.scene
            )],
        });
    }

    let mut available_variants = Vec::new();
    let mut seen = BTreeSet::new();
    for v in &after_receipt.compatibility.variants {
        if seen.insert(v.name.clone()) {
            available_variants.push(v.name.clone());
        }
    }
    for cp in &after_receipt.checkpoints {
        if seen.insert(cp.variant.clone()) {
            available_variants.push(cp.variant.clone());
        }
    }

    let selected_variants = if requested_variants.is_empty() {
        available_variants
    } else {
        let mut chosen = Vec::new();
        for req in requested_variants {
            if !available_variants.iter().any(|v| v == req) {
                return Err(HarnessError::VariantNotFound {
                    requested: req.clone(),
                    available: available_variants,
                });
            }
            if !chosen.iter().any(|v| v == req) {
                chosen.push(req.clone());
            }
        }
        chosen
    };

    Ok((
        before_dir,
        before_receipt,
        after_dir,
        after_receipt,
        selected_variants,
    ))
}

fn short_rev(rev: &str) -> &str {
    rev.get(..12).unwrap_or(rev)
}

fn append_changed_block(
    html: &mut String,
    before_dir: &Path,
    after_dir: &Path,
    item: &ChangedSheetEntry,
) -> HarnessResult<()> {
    validate_single_filename("before_file", &item.before_file)?;
    validate_single_filename("after_file", &item.after_file)?;
    let before_uri = png_file_data_uri(&before_dir.join(&item.before_file))?;
    let after_uri = png_file_data_uri(&after_dir.join(&item.after_file))?;
    let caption = if item.dimensions_differ {
        format!(
            "{} (dimensions differ: before {}x{}, after {}x{})",
            item.name, item.before_dims.0, item.before_dims.1, item.after_dims.0, item.after_dims.1
        )
    } else {
        format!(
            "{} — {} changed pixels",
            item.name,
            format_thousands(item.changed_pixels)
        )
    };
    push_fmt(
        html,
        format_args!(
            "<div class=\"cp-block\"><div class=\"cp-caption\">{}</div><div class=\"cp-row\">",
            escape_html(&caption)
        ),
    );
    push_fmt(
        html,
        format_args!(
            "<div class=\"cell\"><div class=\"img-wrap\"><img src=\"{before_uri}\" alt=\"before\"></div></div>"
        ),
    );

    if let Some(reg) = item.region {
        let left_pct = (f64::from(reg.x) / f64::from(item.after_dims.0)) * 100.0;
        let top_pct = (f64::from(reg.y) / f64::from(item.after_dims.1)) * 100.0;
        let width_pct = (f64::from(reg.width) / f64::from(item.after_dims.0)) * 100.0;
        let height_pct = (f64::from(reg.height) / f64::from(item.after_dims.1)) * 100.0;
        push_fmt(
            html,
            format_args!(
                "<div class=\"cell\"><div class=\"img-wrap\"><img src=\"{after_uri}\" alt=\"after\"><div class=\"region-box\" style=\"left:{left_pct:.4}%;top:{top_pct:.4}%;width:{width_pct:.4}%;height:{height_pct:.4}%;\"></div></div></div>"
            ),
        );
    } else {
        push_fmt(
            html,
            format_args!(
                "<div class=\"cell\"><div class=\"img-wrap\"><img src=\"{after_uri}\" alt=\"after\"></div></div>"
            ),
        );
    }

    html.push_str("<div class=\"cell\">");
    if item.dimensions_differ {
        html.push_str(
            "<div class=\"muted-line\">Sizes differ; no pixel diff or region crop.</div>",
        );
    } else if let (Some(bc), Some(ac), Some(dc)) = (
        item.before_crop_png.as_deref(),
        item.after_crop_png.as_deref(),
        item.diff_crop_png.as_deref(),
    ) {
        push_fmt(
            html,
            format_args!(
                "<div class=\"strip-list\"><div class=\"strip\"><div class=\"strip-label\">Before</div><img src=\"{}\" alt=\"before crop\"></div><div class=\"strip\"><div class=\"strip-label\">After</div><img src=\"{}\" alt=\"after crop\"></div><div class=\"strip\"><div class=\"strip-label\">Diff</div><img src=\"{}\" alt=\"diff crop\"></div></div>",
                png_data_uri(bc),
                png_data_uri(ac),
                png_data_uri(dc),
            ),
        );
    }
    html.push_str("</div></div></div>");
    Ok(())
}

fn append_named_grid(
    html: &mut String,
    heading: &str,
    alt: &str,
    dir: &Path,
    items: &[NamedImageEntry],
) -> HarnessResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    push_fmt(html, format_args!("<h3>{heading}</h3><div class=\"grid\">"));
    for item in items {
        validate_single_filename("grid image_file", &item.file)?;
        let uri = png_file_data_uri(&dir.join(&item.file))?;
        push_fmt(
            html,
            format_args!(
                "<div class=\"grid-card\"><div class=\"grid-title\">{}</div><img src=\"{uri}\" alt=\"{alt}\"></div>",
                escape_html(&item.name)
            ),
        );
    }
    html.push_str("</div>");
    Ok(())
}

pub fn build_sheet_html(
    before_dir: &Path,
    before_receipt: &CaptureReceipt,
    after_dir: &Path,
    after_receipt: &CaptureReceipt,
    groups: &[VariantSheetGroups],
) -> HarnessResult<String> {
    let mut html = String::with_capacity(64 * 1024);
    push_fmt(
        &mut html,
        format_args!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
* {{ box-sizing: border-box; }}
html, body {{ margin: 0; padding: 0; width: {SHEET_WIDTH_PX}px; background: #f6f6f7; color: #1a1a1c; font-family: "DejaVu Sans", sans-serif; font-size: 20px; line-height: 1.4; }}
.sheet {{ width: {SHEET_WIDTH_PX}px; padding: 40px; }}
h1 {{ margin: 0 0 8px 0; font-size: 40px; font-weight: 700; }}
h2 {{ margin: 32px 0 14px 0; font-size: 32px; font-weight: 700; border-bottom: 2px solid #dcdce2; padding-bottom: 8px; }}
h3 {{ margin: 22px 0 10px 0; font-size: 24px; font-weight: 700; }}
.sub {{ color: #6b6b70; margin-bottom: 24px; }}
.col-head {{ display: grid; grid-template-columns: 870px 870px 870px; gap: 24px; font-weight: 700; color: #6b6b70; margin-bottom: 12px; }}
.cp-block {{ margin-bottom: 28px; }}
.cp-caption {{ font-size: 24px; font-weight: 700; margin-bottom: 10px; }}
.cp-row {{ display: grid; grid-template-columns: 870px 870px 870px; gap: 24px; align-items: start; }}
.cell {{ width: 870px; background: #fff; border: 1px solid #d8d8dd; border-radius: 6px; padding: 8px; }}
.img-wrap {{ position: relative; width: 100%; }}
.img-wrap img {{ display: block; width: 100%; height: auto; }}
.region-box {{ position: absolute; border: 3px solid #d3202a; pointer-events: none; }}
.strip-list {{ display: flex; flex-direction: column; gap: 10px; }}
.strip-label {{ font-size: 16px; font-weight: 700; color: #6b6b70; margin-bottom: 4px; }}
.strip img {{ display: block; max-width: 100%; height: auto; border: 1px solid #d8d8dd; }}
.grid {{ display: grid; grid-template-columns: 870px 870px 870px; gap: 24px; margin-bottom: 20px; }}
.grid-card {{ width: 870px; background: #fff; border: 1px solid #d8d8dd; border-radius: 6px; padding: 8px; }}
.grid-card img {{ display: block; width: 100%; height: auto; }}
.grid-title {{ font-size: 18px; font-weight: 700; margin-bottom: 6px; }}
.muted-line {{ color: #6b6b70; margin: 14px 0; }}
.legend {{ margin-top: 32px; background: #fff; border: 1px solid #d8d8dd; border-radius: 8px; padding: 20px 24px; }}
.legend h2 {{ margin: 0 0 10px 0; font-size: 24px; border: none; padding: 0; }}
.legend ul {{ margin: 8px 0 0 0; padding-left: 24px; }}
.swatch {{ display: inline-block; width: 16px; height: 16px; border-radius: 3px; margin-right: 8px; vertical-align: middle; }}
</style>
</head>
<body>
<div class="sheet">
<h1>{scene}</h1>
<div class="sub">Before: {before_cap} ({before_rev}) &nbsp;|&nbsp; After: {after_cap} ({after_rev})</div>
"#,
            scene = escape_html(&after_receipt.scene),
            before_cap = escape_html(&before_receipt.capture_name),
            before_rev = escape_html(short_rev(&before_receipt.source.revision)),
            after_cap = escape_html(&after_receipt.capture_name),
            after_rev = escape_html(short_rev(&after_receipt.source.revision)),
        ),
    );

    for grp in groups {
        push_fmt(
            &mut html,
            format_args!("<h2>{}</h2>", escape_html(&grp.variant)),
        );
        if !grp.changed.is_empty() {
            html.push_str(
                "<div class=\"col-head\"><div>Before</div><div>After</div><div>Region</div></div>",
            );
            for item in &grp.changed {
                append_changed_block(&mut html, before_dir, after_dir, item)?;
            }
        }
        append_named_grid(
            &mut html,
            "New checkpoints (before capture does not have a baseline for them)",
            "new",
            after_dir,
            &grp.new_items,
        )?;
        append_named_grid(
            &mut html,
            "Identical checkpoints (both captures are identical for them)",
            "identical",
            after_dir,
            &grp.identical,
        )?;
        if !grp.before_only.is_empty() {
            push_fmt(
                &mut html,
                format_args!(
                    "<div class=\"muted-line\">Before-only checkpoints: {}</div>",
                    escape_html(&grp.before_only.join(", "))
                ),
            );
        }
    }

    html.push_str(&render_diff_legend_html(&DiffColoringParams::default()));
    html.push_str("</div></body></html>");
    Ok(html)
}

pub fn place_sheet_png_checked(
    out_path: &Path,
    png_bytes: &[u8],
    max_bytes: u64,
) -> HarnessResult<()> {
    let parent = out_path
        .parent()
        .ok_or_else(|| HarnessError::InvalidOutputPath {
            path: out_path.to_path_buf(),
            reason: String::from("sheet output path has no parent directory"),
        })?;
    ensure_private_dir(parent)?;

    let tmp_name = format!(".vh-sheet-tmp-{}.png", Uuid::new_v4().simple());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> HarnessResult<u64> {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|err| {
                HarnessError::io(format!("create temp sheet {}", tmp_path.display()), err)
            })?;
        tmp_file.write_all(png_bytes).map_err(|err| {
            HarnessError::io(format!("write temp sheet {}", tmp_path.display()), err)
        })?;
        tmp_file.sync_all().map_err(|err| {
            HarnessError::io(format!("sync temp sheet {}", tmp_path.display()), err)
        })?;
        let meta = fs::metadata(&tmp_path).map_err(|err| {
            HarnessError::io(format!("stat temp sheet {}", tmp_path.display()), err)
        })?;
        Ok(meta.len())
    })();

    let size_bytes = match write_res {
        Ok(sz) => sz,
        Err(err) => {
            if let Err(rm_err) = fs::remove_file(&tmp_path)
                && rm_err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("temp sheet cleanup warning: {rm_err}");
            }
            return Err(err);
        }
    };

    if size_bytes > max_bytes {
        if let Err(rm_err) = fs::remove_file(&tmp_path)
            && rm_err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("temp sheet cleanup warning: {rm_err}");
        }
        return Err(HarnessError::SheetSizeLimitExceeded {
            path: out_path.to_path_buf(),
            size_bytes,
            limit_bytes: max_bytes,
        });
    }

    let link_res = fs::hard_link(&tmp_path, out_path);
    if let Err(rm_err) = fs::remove_file(&tmp_path)
        && rm_err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("temp sheet cleanup warning: {rm_err}");
    }

    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(HarnessError::ExistingOutput {
                path: out_path.to_path_buf(),
            })
        }
        Err(err) => Err(HarnessError::io(
            format!("place sheet at {}", out_path.display()),
            err,
        )),
    }
}

pub async fn render_evidence_sheet(
    env: &LauncherEnv,
    before_name: &str,
    after_name: &str,
    output: &Path,
    requested_variants: &[String],
    mut shutdown_rx: watch::Receiver<Option<&'static str>>,
) -> HarnessResult<PathBuf> {
    let out_path = resolve_sheet_output_path(env, output)?;
    let (before_dir, before_receipt, after_dir, after_receipt, selected_variants) =
        validate_sheet_inputs(env, before_name, after_name, requested_variants)?;

    let mut groups = Vec::with_capacity(selected_variants.len());
    for variant in &selected_variants {
        groups.push(group_variant_checkpoints(
            variant,
            &before_dir,
            &after_dir,
            &before_receipt.checkpoints,
            &after_receipt.checkpoints,
        )?);
    }

    let html = build_sheet_html(
        &before_dir,
        &before_receipt,
        &after_dir,
        &after_receipt,
        &groups,
    )?;

    let chromium = ChromiumProcess::launch(env).await?;
    let render_res = tokio::select! {
        res = chromium.render_html_full_page(&html, SHEET_WIDTH_PX) => res,
        sig = wait_for_interrupt(&mut shutdown_rx) => Err(HarnessError::Interrupted { signal: sig }),
    };
    chromium.shutdown().await;
    let png_bytes = render_res?;

    place_sheet_png_checked(&out_path, &png_bytes, SHEET_MAX_BYTES)?;
    Ok(out_path)
}

async fn wait_for_interrupt(rx: &mut watch::Receiver<Option<&'static str>>) -> &'static str {
    loop {
        if let Some(sig) = *rx.borrow_and_update() {
            return sig;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
