// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::any;
use beamshift_contracts::{
    ClientMessage, HarnessConsentEntryDto, MeResponse, SetTitleGenerationSettingsRequest,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;
use uuid::Uuid;

use crate::cdp::{
    ChromiumProcess, console_error_matches_declared_failure, is_allowed_request_url,
    is_allowed_ws_url,
};
use crate::diff::{
    COLOR_ADDED, COLOR_NEUTRAL, COLOR_REMOVED, DIFF_REGION_MARGIN, DiffColoringParams, PixelBBox,
    compare_images, pixel_luma,
};
use crate::env::{
    LauncherEnv, ensure_private_dir, parse_port_str, validate_safe_name, validate_single_filename,
    write_private_file,
};
use crate::error::{HarnessError, HarnessResult};
use crate::png_codec::{RgbaImage, decode_png, encode_png};
use crate::receipt::{
    CaptureReceipt, CheckpointRecord, ComparisonOptions, ComparisonResult, CompatibilityGroup,
    FIXED_CLOCK_PAUSE_MS, FixedCaptureSettings, PROJECTION_VERSION, RECEIPT_FORMAT_VERSION,
    ReadinessRecord, RunGroup, SourceGroup, ThemeChoice, VariantConfig, fingerprint_inputs,
    verify_compatible,
};
use crate::runner::run_compare;
use crate::server::{
    FixturePolicy, FixtureSet, HttpMethod, LoopbackServer, ResponseFixture, normalize_query,
};
use crate::sheet::{
    SHEET_MAX_BYTES, SHEET_WIDTH_PX, group_variant_checkpoints, place_sheet_png_checked,
    render_evidence_sheet, resolve_sheet_output_path, validate_sheet_inputs,
};

type SyncTestFn = fn() -> HarnessResult<()>;

fn remove_dir_quiet(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("selftest cleanup dir {} warning: {err}", path.display());
    }
}

fn remove_file_quiet(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("selftest cleanup file {} warning: {err}", path.display());
    }
}

fn record_outcome(
    name: &str,
    res: HarnessResult<()>,
    passed: &mut usize,
    failures: &mut Vec<String>,
) {
    match res {
        Ok(()) => {
            println!("PASS {name}");
            *passed += 1;
        }
        Err(err) => {
            eprintln!("FAIL {name}: {err}");
            failures.push(format!("{name}: {err}"));
        }
    }
}

pub async fn run_self_tests(
    env: &LauncherEnv,
    shutdown_rx: watch::Receiver<Option<&'static str>>,
) -> HarnessResult<()> {
    let mut failures = Vec::new();
    let mut passed = 0_usize;

    let sync_tests: &[(&str, SyncTestFn)] = &[
        ("zero_tolerance_pixel_comparison", test_zero_tolerance),
        ("diff_coloring_acceptance_rules", test_diff_coloring_rules),
        ("region_bbox_and_clamping", test_region_bbox),
        (
            "query_normalization_and_dto_drift",
            test_query_and_dto_drift,
        ),
        ("compatibility_check_refusals", test_compatibility_refusals),
        ("port_and_name_validation", test_port_and_name_validation),
        (
            "strict_url_and_console_matching",
            test_strict_url_and_console_matching,
        ),
    ];

    for (name, func) in sync_tests {
        record_outcome(name, func(), &mut passed, &mut failures);
    }

    record_outcome(
        "receipt_path_redaction_and_input_change_detection",
        test_redaction_and_mid_run_input_change(env),
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "comparison_extra_missing_and_size_mismatch",
        test_comparison_edge_cases(env),
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "sheet_size_limit_and_symlink_escape_protection",
        test_sheet_size_limit_and_symlink_escape(env),
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "boundary_request_matching_traversal_and_held_http",
        test_boundary_request_matching(env).await,
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "sheet_grouping_refusals_and_2738px_render",
        test_sheet_grouping_refusals_and_rendering(env, shutdown_rx.clone()).await,
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "clock_frame_stepping_and_clean_chromium_exit",
        test_clock_frame_stepping_and_clean_exit(env).await,
        &mut passed,
        &mut failures,
    );
    record_outcome(
        "chromium_network_denial_and_iframe_escape_probe",
        test_chromium_network_denial_probe(env).await,
        &mut passed,
        &mut failures,
    );

    println!(
        "self-test summary: {passed} passed, {} failed",
        failures.len()
    );
    if failures.is_empty() {
        Ok(())
    } else {
        Err(HarnessError::SelfTestFailed { failures })
    }
}

fn check(cond: bool, msg: impl Into<String>) -> HarnessResult<()> {
    if cond {
        Ok(())
    } else {
        Err(HarnessError::assertion(msg))
    }
}

fn default_compare(
    checkpoint: &str,
    before: &RgbaImage,
    after: &RgbaImage,
) -> HarnessResult<crate::diff::PixelDiffOutput> {
    compare_images(
        checkpoint,
        before,
        after,
        &ComparisonOptions::default(),
        &DiffColoringParams::default(),
    )
}

fn test_zero_tolerance() -> HarnessResult<()> {
    let img_a = RgbaImage::filled(16, 16, [255, 255, 255, 255])?;
    let same = default_compare("self", &img_a, &img_a)?;
    check(
        same.changed_pixels == 0,
        "identical image must have 0 changed pixels",
    )?;
    check(
        same.added_pixels == 0 && same.removed_pixels == 0 && same.neutral_pixels == 0,
        "identical image must have 0 colored pixels",
    )?;
    check(
        same.changed_bbox.is_none(),
        "identical image must have no changed bbox",
    )?;

    let mut img_b = img_a.clone();
    img_b.set_pixel(7, 8, [254, 255, 255, 255])?;
    let one = default_compare("one-px", &img_a, &img_b)?;
    check(
        one.changed_pixels == 1,
        format!("expected 1 changed pixel, got {}", one.changed_pixels),
    )?;

    let smaller = RgbaImage::filled(15, 16, [255, 255, 255, 255])?;
    match default_compare("dims", &img_a, &smaller) {
        Err(HarnessError::DifferentDimensions { .. }) => Ok(()),
        other => Err(HarnessError::assertion(format!(
            "expected DifferentDimensions error, got {other:?}"
        ))),
    }
}

fn verify_coloring_invariants(
    label: &str,
    diff: &crate::diff::PixelDiffOutput,
) -> HarnessResult<()> {
    check(
        diff.changed_pixels == diff.added_pixels + diff.removed_pixels + diff.neutral_pixels,
        format!("{label}: kind counts do not sum to changed_pixels"),
    )?;
    for idx in 0..(diff.raw_mask_image.pixels.len() / 4) {
        let off = idx * 4;
        let raw = &diff.raw_mask_image.pixels[off..off + 4];
        let col = &diff.colored_diff_image.pixels[off..off + 4];
        if raw == [255, 0, 0, 255] {
            check(
                col == COLOR_ADDED || col == COLOR_REMOVED || col == COLOR_NEUTRAL,
                format!("{label}: changed pixel {idx} has non-legend color {col:?}"),
            )?;
        } else {
            check(
                col == raw,
                format!("{label}: unchanged pixel {idx} was modified"),
            )?;
        }
    }
    Ok(())
}

fn test_diff_coloring_rules() -> HarnessResult<()> {
    for (field_name, field_rgba, mark_rgba) in [
        ("white", [255, 255, 255, 255], [0, 0, 0, 255]),
        ("near-black", [16, 16, 16, 255], [240, 240, 240, 255]),
    ] {
        let base = RgbaImage::filled(20, 20, field_rgba)?;
        let mut inserted = base.clone();
        inserted.fill_rect(8, 8, 3, 3, mark_rgba)?;

        let d_ins = default_compare(field_name, &base, &inserted)?;
        verify_coloring_invariants(field_name, &d_ins)?;
        check(
            d_ins.changed_pixels == 9 && d_ins.added_pixels == 9,
            format!(
                "{field_name} insert 3x3 expected 9 green, got added={} changed={}",
                d_ins.added_pixels, d_ins.changed_pixels
            ),
        )?;

        let d_rem = default_compare(field_name, &inserted, &base)?;
        verify_coloring_invariants(field_name, &d_rem)?;
        check(
            d_rem.changed_pixels == 9 && d_rem.removed_pixels == 9,
            format!(
                "{field_name} remove 3x3 expected 9 red, got removed={}",
                d_rem.removed_pixels
            ),
        )?;

        let mut moved = base.clone();
        moved.fill_rect(14, 14, 3, 3, mark_rgba)?;
        let d_mov = default_compare(field_name, &inserted, &moved)?;
        verify_coloring_invariants(field_name, &d_mov)?;
        check(
            d_mov.changed_pixels == 18 && d_mov.removed_pixels == 9 && d_mov.added_pixels == 9,
            format!(
                "{field_name} move 3x3 expected 9 red + 9 green, got r={} g={} c={}",
                d_mov.removed_pixels, d_mov.added_pixels, d_mov.changed_pixels
            ),
        )?;
    }

    let mut faint = RgbaImage::filled(20, 20, [255, 255, 255, 255])?;
    faint.fill_rect(8, 8, 3, 3, [200, 200, 200, 255])?;
    let mut bold = RgbaImage::filled(20, 20, [255, 255, 255, 255])?;
    bold.fill_rect(8, 8, 3, 3, [20, 20, 20, 255])?;
    let d_fb = default_compare("faint-to-bold", &faint, &bold)?;
    check(
        d_fb.added_pixels == 9,
        format!("faint->bold expected 9 green, got {}", d_fb.added_pixels),
    )?;
    let d_bf = default_compare("bold-to-faint", &bold, &faint)?;
    check(
        d_bf.removed_pixels == 9,
        format!("bold->faint expected 9 red, got {}", d_bf.removed_pixels),
    )?;

    let fill_a = RgbaImage::filled(10, 10, [100, 100, 100, 255])?;
    let fill_b = RgbaImage::filled(10, 10, [180, 180, 180, 255])?;
    let d_fill = default_compare("uniform-fill", &fill_a, &fill_b)?;
    check(
        d_fill.neutral_pixels == 100,
        format!(
            "uniform fill expected 100 neutral, got {}",
            d_fill.neutral_pixels
        ),
    )?;

    let hue_a = [200, 100, 100, 255];
    let hue_b = [74, 134, 255, 255];
    let luma_diff = (pixel_luma(hue_a) - pixel_luma(hue_b)).abs();
    check(
        luma_diff < 2.0,
        format!("test hue pair luma diff too large: {luma_diff}"),
    )?;
    let mut hue_before = RgbaImage::filled(16, 16, [255, 255, 255, 255])?;
    hue_before.fill_rect(6, 6, 3, 3, hue_a)?;
    let mut hue_after = RgbaImage::filled(16, 16, [255, 255, 255, 255])?;
    hue_after.fill_rect(6, 6, 3, 3, hue_b)?;
    let d_hue = default_compare("hue-equal-luma", &hue_before, &hue_after)?;
    check(
        d_hue.neutral_pixels == 9,
        format!(
            "equal-luma hue change expected 9 neutral, got {}",
            d_hue.neutral_pixels
        ),
    )?;

    let one_a = RgbaImage::filled(1, 1, [0, 0, 0, 255])?;
    let one_b = RgbaImage::filled(1, 1, [255, 255, 255, 255])?;
    let d_one = default_compare("1x1", &one_a, &one_b)?;
    check(
        d_one.neutral_pixels == 1,
        "1x1 image change must be neutral",
    )?;

    test_diff_coloring_edge_and_alpha_cases()
}

fn test_diff_coloring_edge_and_alpha_cases() -> HarnessResult<()> {
    let corner_base = RgbaImage::filled(12, 12, [255, 255, 255, 255])?;
    let mut corner_2 = corner_base.clone();
    corner_2.fill_rect(0, 0, 2, 2, [0, 0, 0, 255])?;
    let d_c2 = default_compare("corner-2x2", &corner_base, &corner_2)?;
    check(
        d_c2.added_pixels == 4 && d_c2.neutral_pixels == 0,
        format!(
            "corner 2x2 expected 4 green, got added={} neutral={}",
            d_c2.added_pixels, d_c2.neutral_pixels
        ),
    )?;

    let mut corner_3 = corner_base.clone();
    corner_3.fill_rect(0, 0, 3, 3, [0, 0, 0, 255])?;
    let d_c3 = default_compare("corner-3x3", &corner_base, &corner_3)?;
    check(
        d_c3.added_pixels == 8 && d_c3.neutral_pixels == 1,
        format!(
            "corner 3x3 expected 8 green + 1 neutral, got added={} neutral={}",
            d_c3.added_pixels, d_c3.neutral_pixels
        ),
    )?;

    let half_luma = pixel_luma([0, 0, 0, 128]);
    check(
        (half_luma - 127.0).abs() < 0.01,
        format!("half-opaque black luma expected 127.0, got {half_luma}"),
    )?;

    let transp = RgbaImage::filled(16, 16, [0, 0, 0, 0])?;
    let white = RgbaImage::filled(16, 16, [255, 255, 255, 255])?;
    let d_clear = default_compare("white-to-transparent", &white, &transp)?;
    check(
        d_clear.neutral_pixels == 256,
        format!(
            "clearing white to transparent expected 256 neutral, got {}",
            d_clear.neutral_pixels
        ),
    )?;

    let mut half_mark = transp.clone();
    half_mark.fill_rect(6, 6, 3, 3, [0, 0, 0, 128])?;
    let mut opaque_mark = transp.clone();
    opaque_mark.fill_rect(6, 6, 3, 3, [0, 0, 0, 255])?;

    check(
        default_compare("half-appear", &transp, &half_mark)?.added_pixels == 9,
        "half-opaque appearing on transparent must be green",
    )?;
    check(
        default_compare("half-vanish", &half_mark, &transp)?.removed_pixels == 9,
        "half-opaque vanishing on transparent must be red",
    )?;
    check(
        default_compare("half-to-opaque", &half_mark, &opaque_mark)?.added_pixels == 9,
        "half-opaque becoming opaque must be green",
    )?;
    check(
        default_compare("opaque-to-half", &opaque_mark, &half_mark)?.removed_pixels == 9,
        "opaque fading to half-opaque must be red",
    )?;

    Ok(())
}

fn test_region_bbox() -> HarnessResult<()> {
    let base = RgbaImage::filled(100, 80, [255, 255, 255, 255])?;
    let mut after = base.clone();
    after.fill_rect(10, 12, 5, 7, [0, 0, 0, 255])?;
    let diff = default_compare("bbox", &base, &after)?;
    let bbox = diff
        .changed_bbox
        .ok_or_else(|| HarnessError::assertion("expected non-empty bbox"))?;
    check(
        bbox == PixelBBox {
            x: 10,
            y: 12,
            width: 5,
            height: 7,
        },
        format!("unexpected bbox: {bbox:?}"),
    )?;
    let region = bbox.expand_clamped(DIFF_REGION_MARGIN, 100, 80);
    check(
        region
            == PixelBBox {
                x: 0,
                y: 0,
                width: 39,
                height: 43,
            },
        format!("unexpected clamped region: {region:?}"),
    )?;
    Ok(())
}

fn test_query_and_dto_drift() -> HarnessResult<()> {
    check(
        normalize_query(Some("b=2&a=1")) == normalize_query(Some("a=1&b=2")),
        "query normalization must be order-independent",
    )?;
    check(
        normalize_query(Some("a=1&b=2&c=3")) != normalize_query(Some("a=1&b=2")),
        "extra query parameter must not match",
    )?;
    check(
        serde_json::from_str::<MeResponse>(r#"{"link_id":1}"#).is_err(),
        "MeResponse missing required fields must fail deserialization",
    )?;
    check(
        serde_json::from_str::<HarnessConsentEntryDto>(r#"{"harness":"cc","allowed":true}"#)
            .is_err(),
        "HarnessConsentEntryDto missing required fields must fail deserialization",
    )?;
    check(
        serde_json::from_str::<SetTitleGenerationSettingsRequest>(r"{}").is_err(),
        "SetTitleGenerationSettingsRequest missing target must fail deserialization",
    )?;
    Ok(())
}

fn test_strict_url_and_console_matching() -> HarnessResult<()> {
    let allowed = Url::parse("http://127.0.0.1:1234")
        .map_err(|err| HarnessError::assertion(format!("parse allowed url: {err}")))?;
    check(
        is_allowed_request_url("http://127.0.0.1:1234/api/me", &allowed),
        "exact origin HTTP must be allowed",
    )?;
    check(
        !is_allowed_request_url("http://127.0.0.1:12345/api/me", &allowed),
        "prefix-matching port 12345 must be blocked",
    )?;
    check(
        !is_allowed_request_url("http://127.0.0.2:1234/api/me", &allowed),
        "other IP literal must be blocked",
    )?;
    check(
        !is_allowed_request_url("http://[::1]:1234/api/me", &allowed),
        "IPv6 loopback must be blocked when IPv4 allowed",
    )?;
    check(
        !is_allowed_request_url("blob:http://127.0.0.1:12345/abc", &allowed),
        "cross-port blob URL must be blocked",
    )?;
    check(
        is_allowed_ws_url("ws://127.0.0.1:1234/ws", &allowed),
        "exact origin WS must be allowed",
    )?;
    check(
        !is_allowed_ws_url("ws://127.0.0.1:12345/ws", &allowed),
        "prefix-matching WS port 12345 must be blocked",
    )?;
    check(
        !is_allowed_ws_url("wss://127.0.0.1:1234/ws", &allowed),
        "wrong WS scheme must be blocked",
    )?;

    let declared = vec![(String::from("/api/err"), 500_u16)];
    check(
        console_error_matches_declared_failure(
            "Failed to load http://127.0.0.1:1234/api/err status 500",
            "http://127.0.0.1:1234",
            &declared,
        ),
        "exact URL + status must match declared failure",
    )?;
    check(
        !console_error_matches_declared_failure(
            "Failed to load http://127.0.0.1:1234/api/error-other status 500",
            "http://127.0.0.1:1234",
            &declared,
        ),
        "prefix-only path must not be excused",
    )?;
    check(
        !console_error_matches_declared_failure(
            "Failed to load http://127.0.0.1:1234/api/err status 404",
            "http://127.0.0.1:1234",
            &declared,
        ),
        "wrong status code must not be excused",
    )?;
    Ok(())
}

fn test_redaction_and_mid_run_input_change(env: &LauncherEnv) -> HarnessResult<()> {
    let raw = format!(
        "failed reading {} and {} and {}",
        env.repo_root.join("crates/web/src/lib.rs").display(),
        env.harness_dir.join("captures/c1").display(),
        env.scratch_dir.join("p0").display(),
    );
    let redacted = env.redact_paths(&raw);
    let root_str = env.repo_root.display().to_string();
    let scratch_str = env.scratch_dir.display().to_string();
    check(
        !redacted.contains(&root_str) && !redacted.contains(&scratch_str),
        format!("redacted string still leaked machine path: {redacted}"),
    )?;
    check(
        redacted.contains("<repo>")
            && redacted.contains("<harness>")
            && redacted.contains("<scratch>"),
        format!("redacted string missing expected placeholders: {redacted}"),
    )?;

    let uid = Uuid::new_v4().simple().to_string();
    let tmp_dir = env.harness_dir.join(format!("selftest-fp-{uid}"));
    ensure_private_dir(&tmp_dir)?;
    let res = (|| -> HarnessResult<()> {
        let fake_scene = tmp_dir.join("scene.rs");
        let fake_cargo_lock = tmp_dir.join("Cargo.lock");
        let fake_flake_lock = tmp_dir.join("flake.lock");
        write_private_file(&fake_scene, b"v1")?;
        write_private_file(&fake_cargo_lock, b"cargo-lock-v1")?;
        write_private_file(&fake_flake_lock, b"flake-lock-v1")?;

        let rel_scene = env.relative_to_repo(&fake_scene);
        let fp1 = fingerprint_inputs(env, &[rel_scene.as_str()], Some(&tmp_dir))?;
        write_private_file(&fake_scene, b"v2")?;
        let fp2 = fingerprint_inputs(env, &[rel_scene.as_str()], Some(&tmp_dir))?;
        check(
            fp1 != fp2 && fp1.scene_fingerprint != fp2.scene_fingerprint,
            "mid-run scene file mutation must change input fingerprint",
        )?;

        write_private_file(&fake_cargo_lock, b"cargo-lock-v2")?;
        let fp3 = fingerprint_inputs(env, &[rel_scene.as_str()], Some(&tmp_dir))?;
        check(
            fp2.app_lock_hash != fp3.app_lock_hash,
            "exported revision Cargo.lock must govern app_lock_hash",
        )?;
        Ok(())
    })();
    remove_dir_quiet(&tmp_dir);
    res
}

fn synthetic_receipt(
    name: &str,
    scene: &str,
    rev: &str,
    app_lock: &str,
    cps: Vec<(&str, &str, &str)>,
) -> CaptureReceipt {
    let checkpoints = cps
        .into_iter()
        .map(|(variant, cp, file)| CheckpointRecord {
            name: format!("{variant}__{cp}"),
            variant: variant.to_owned(),
            checkpoint: cp.to_owned(),
            image_file: file.to_owned(),
            target: String::from("viewport"),
            readiness: ReadinessRecord {
                loaded_fonts: vec![String::from("Figtree@400")],
                scroll_positions: Vec::new(),
                frames_advanced: 0,
            },
            measurements: Vec::new(),
        })
        .collect();

    CaptureReceipt {
        format_version: RECEIPT_FORMAT_VERSION,
        scene: scene.to_owned(),
        capture_name: name.to_owned(),
        compatibility: CompatibilityGroup {
            scene_fingerprint: String::from("fp-scene"),
            harness_code_hash: String::from("fp-harness"),
            projection_version: PROJECTION_VERSION,
            fixture_digests: BTreeMap::from([(String::from("desktop-dark"), String::from("fd-1"))]),
            variants: vec![VariantConfig {
                name: String::from("desktop-dark"),
                width: 1440,
                height: 900,
                locale: String::from("en-US"),
                theme: ThemeChoice::Dark,
            }],
            app_lock_hash: app_lock.to_owned(),
            harness_lock_hash: String::from("hl-1"),
            env_lock_hash: String::from("el-1"),
            system: String::from("x86_64-linux"),
            harness_version: String::from("0.1.0"),
            engine_version: String::from("Chrome/159"),
            engine_binary_hash: String::from("eh-1"),
            fontconfig_hash: String::from("fc-1"),
            shipped_fonts_hash: String::from("sf-1"),
            fixed_settings: FixedCaptureSettings::default(),
        },
        source: SourceGroup {
            revision: rev.to_owned(),
            working_tree_fingerprint: String::new(),
            staged_diff_fingerprint: String::new(),
            export_dir: String::new(),
            web_dist_override: false,
            web_dist_hash: String::from("wd-1"),
        },
        checkpoints,
        run: RunGroup {
            failures: Vec::new(),
            boundaries: Vec::new(),
            inputs_stable: true,
            passed: true,
        },
    }
}

fn test_compatibility_refusals() -> HarnessResult<()> {
    let base = synthetic_receipt(
        "cap-a",
        "scene-1",
        "rev-aaa",
        "lock-1",
        vec![("desktop-dark", "home", "home.png")],
    );
    let diff_rev = synthetic_receipt(
        "cap-b",
        "scene-1",
        "rev-bbb",
        "lock-1",
        vec![("desktop-dark", "home", "home.png")],
    );
    verify_compatible(&base, &diff_rev)?;

    let diff_scene = synthetic_receipt(
        "cap-c",
        "scene-2",
        "rev-bbb",
        "lock-1",
        vec![("desktop-dark", "home", "home.png")],
    );
    check(
        verify_compatible(&base, &diff_scene).is_err(),
        "different scenes must fail compatibility check",
    )?;

    let diff_lock = synthetic_receipt(
        "cap-d",
        "scene-1",
        "rev-bbb",
        "lock-2",
        vec![("desktop-dark", "home", "home.png")],
    );
    check(
        verify_compatible(&base, &diff_lock).is_err(),
        "different app_lock_hash must fail compatibility check",
    )?;

    let empty_cps = synthetic_receipt("cap-e", "scene-1", "rev-bbb", "lock-1", Vec::new());
    check(
        verify_compatible(&base, &empty_cps).is_err(),
        "empty checkpoints must fail compatibility check",
    )?;

    let extra_cp = synthetic_receipt(
        "cap-f",
        "scene-1",
        "rev-bbb",
        "lock-1",
        vec![
            ("desktop-dark", "home", "home.png"),
            ("desktop-dark", "modal", "modal.png"),
        ],
    );
    check(
        verify_compatible(&base, &extra_cp).is_err(),
        "mismatched checkpoint set must fail compatibility check",
    )?;
    Ok(())
}

fn test_comparison_edge_cases(env: &LauncherEnv) -> HarnessResult<()> {
    let uid = Uuid::new_v4().simple().to_string();
    let short = uid.get(..8).unwrap_or(&uid);
    let cap_a = format!("selftest_cmp_a_{short}");
    let cap_b = format!("selftest_cmp_b_{short}");
    let cap_extra = format!("selftest_cmp_extra_{short}");
    let dir_a = env.captures_dir().join(&cap_a);
    let dir_b = env.captures_dir().join(&cap_b);
    let dir_extra = env.captures_dir().join(&cap_extra);
    let cmp_dir = env.comparisons_dir().join(format!("{cap_a}__vs__{cap_b}"));
    let cmp_extra_dir = env
        .comparisons_dir()
        .join(format!("{cap_a}__vs__{cap_extra}"));

    let outcome = (|| -> HarnessResult<()> {
        for d in [&dir_a, &dir_b, &dir_extra] {
            ensure_private_dir(d)?;
        }
        let img_a = RgbaImage::filled(120, 80, [240, 240, 240, 255])?;
        let img_b = RgbaImage::filled(100, 80, [240, 240, 240, 255])?;
        write_private_file(&dir_a.join("home.png"), &encode_png(&img_a)?)?;
        write_private_file(&dir_b.join("home.png"), &encode_png(&img_b)?)?;
        write_private_file(&dir_extra.join("home.png"), &encode_png(&img_a)?)?;
        write_private_file(&dir_extra.join("extra.png"), &encode_png(&img_a)?)?;

        let rec_a = synthetic_receipt(
            &cap_a,
            "cmp-scene",
            "rev-1",
            "lock-1",
            vec![("desktop-dark", "home", "home.png")],
        );
        let rec_b = synthetic_receipt(
            &cap_b,
            "cmp-scene",
            "rev-2",
            "lock-1",
            vec![("desktop-dark", "home", "home.png")],
        );
        let rec_extra = synthetic_receipt(
            &cap_extra,
            "cmp-scene",
            "rev-3",
            "lock-1",
            vec![
                ("desktop-dark", "home", "home.png"),
                ("desktop-dark", "extra", "extra.png"),
            ],
        );
        rec_a.write_to(&dir_a.join("receipt.json"))?;
        rec_b.write_to(&dir_b.join("receipt.json"))?;
        rec_extra.write_to(&dir_extra.join("receipt.json"))?;

        check(
            matches!(
                run_compare(env, &cap_a, &cap_extra),
                Err(HarnessError::IncompatibleCaptures { .. })
            ),
            "extra checkpoint must fail run_compare as IncompatibleCaptures",
        )?;

        let size_out = run_compare(env, &cap_a, &cap_b)?;
        check(
            !size_out.passed,
            "dimension mismatch comparison must report passed=false",
        )?;
        let cmp_json_path = cmp_dir.join("comparison.json");
        let cmp_html_path = cmp_dir.join("report.html");
        check(
            cmp_json_path.is_file() && cmp_html_path.is_file(),
            "dimension mismatch comparison must still write comparison.json and report.html",
        )?;
        let raw_json = fs::read(&cmp_json_path)
            .map_err(|err| HarnessError::io("read comparison.json", err))?;
        let parsed: ComparisonResult = serde_json::from_slice(&raw_json)
            .map_err(|err| HarnessError::json("parse comparison.json", err))?;
        check(
            !parsed.passed
                && parsed.checkpoints.len() == 1
                && parsed.checkpoints[0].dimensions_differ
                && parsed.checkpoints[0].diff_image.is_none(),
            "comparison.json must record dimensions_differ=true and diff_image=None",
        )?;
        let raw_html = fs::read_to_string(&cmp_html_path)
            .map_err(|err| HarnessError::io("read comparison report.html", err))?;
        check(
            raw_html.contains("Dimensions differ") && raw_html.contains("120x80"),
            "comparison report.html must display dimension mismatch details",
        )?;
        Ok(())
    })();

    remove_dir_quiet(&dir_a);
    remove_dir_quiet(&dir_b);
    remove_dir_quiet(&dir_extra);
    remove_dir_quiet(&cmp_dir);
    remove_dir_quiet(&cmp_extra_dir);
    outcome
}

fn test_sheet_size_limit_and_symlink_escape(env: &LauncherEnv) -> HarnessResult<()> {
    let uid = Uuid::new_v4().simple().to_string();
    let short = uid.get(..8).unwrap_or(&uid);
    let tmp_dir = env.harness_dir.join(format!("selftest-sheet-lim-{short}"));
    ensure_private_dir(&tmp_dir)?;
    let existing = tmp_dir.join("existing.png");
    let link_dir = tmp_dir.join("escape-link");

    let outcome = (|| -> HarnessResult<()> {
        write_private_file(&existing, b"sentinel-keep")?;

        let oversized_len = usize::try_from(SHEET_MAX_BYTES + 1)
            .map_err(|_| HarnessError::overflow("SHEET_MAX_BYTES+1 overflow"))?;
        let oversized = vec![0x5a_u8; oversized_len];
        let res = place_sheet_png_checked(&existing, &oversized, SHEET_MAX_BYTES);
        check(
            matches!(res, Err(HarnessError::SheetSizeLimitExceeded { .. })),
            "oversized sheet must return SheetSizeLimitExceeded",
        )?;
        let kept = fs::read(&existing)
            .map_err(|err| HarnessError::io("read sentinel existing sheet", err))?;
        check(
            kept == b"sentinel-keep",
            "existing file must not be modified or deleted when sheet exceeds 10 MiB limit",
        )?;

        let remaining_tmps: Vec<_> = fs::read_dir(&tmp_dir)
            .map_err(|err| HarnessError::io("read tmp_dir", err))?
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".vh-sheet-tmp-")
            })
            .collect();
        check(
            remaining_tmps.is_empty(),
            "oversized sheet rejection must clean up its private temp file",
        )?;

        symlink("/tmp", &link_dir)
            .map_err(|err| HarnessError::io("create test escape symlink", err))?;
        let escaped_target = link_dir.join("outside.png");
        let escape_res = resolve_sheet_output_path(env, &escaped_target);
        check(
            matches!(escape_res, Err(HarnessError::InvalidOutputPath { .. })),
            "symlink escaping project cache must be rejected by resolve_sheet_output_path",
        )?;
        Ok(())
    })();

    remove_dir_quiet(&tmp_dir);
    outcome
}

fn test_port_and_name_validation() -> HarnessResult<()> {
    check(parse_port_str("1024")? == 1024, "port 1024 must be valid")?;
    check(
        parse_port_str("65535")? == 65535,
        "port 65535 must be valid",
    )?;
    for bad in ["0", "80", "1023", "65536", "80.5", "http", ""] {
        match parse_port_str(bad) {
            Err(err) => {
                check(
                    err.to_string().contains("--port"),
                    format!("invalid port error must mention --port: {err}"),
                )?;
            }
            Ok(p) => {
                return Err(HarnessError::assertion(format!(
                    "port {bad:?} unexpectedly parsed as {p}"
                )));
            }
        }
    }
    validate_safe_name("capture", "cap_1-ok")?;
    for bad_name in ["", "../escape", "-leading", "a/b", "has space"] {
        check(
            validate_safe_name("capture", bad_name).is_err(),
            format!("name {bad_name:?} must be rejected"),
        )?;
    }
    validate_single_filename("image_file", "desktop-dark__home.png")?;
    for bad_file in ["", "../x.png", "a/b.png", "/etc/passwd", "x\\y.png"] {
        check(
            validate_single_filename("image_file", bad_file).is_err(),
            format!("filename {bad_file:?} must be rejected"),
        )?;
    }
    Ok(())
}

async fn assert_http_status(
    port: u16,
    method: &str,
    path_and_query: &str,
    body: Option<&str>,
    expected: u16,
    label: &str,
) -> HarnessResult<String> {
    let (status, full) = raw_http_request(port, method, path_and_query, body).await?;
    check(
        status == expected,
        format!("{label} expected {expected}, got {status}"),
    )?;
    Ok(full)
}

fn build_boundary_probe_fixtures() -> HarnessResult<FixtureSet> {
    let mut initial_state = BTreeMap::new();
    if initial_state
        .insert(String::from("counter"), json!(0))
        .is_some()
    {
        return Err(HarnessError::fixture("duplicate counter key"));
    }
    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures: vec![
            ResponseFixture::held_ws("probe.ws", "/ws").with_optional(),
            ResponseFixture::get_json(
                "probe.read",
                "/api/items",
                FixturePolicy::Repeat,
                &json!({ "ok": true }),
            )?
            .with_query(&[("a", "1"), ("b", "2")]),
            ResponseFixture::get_json(
                "probe.dynamic",
                "/api/state",
                FixturePolicy::Repeat,
                &json!({ "counter": 0 }),
            )?
            .with_dynamic_read(Arc::new(|state: &BTreeMap<String, Value>| {
                json!({ "counter": state.get("counter").cloned().unwrap_or(Value::Null) })
            }))
            .with_optional(),
            ResponseFixture::write_json(
                "probe.write_once",
                HttpMethod::Post,
                "/api/items",
                &json!({ "name": "alpha" }),
                &json!({ "saved": true }),
                FixturePolicy::Once,
            )?
            .with_exact_count(1)
            .with_write_mutation(Arc::new(
                |_: &Value, state: &mut BTreeMap<String, Value>| {
                    let prev = state.insert(String::from("counter"), json!(1));
                    json!({ "saved": true, "hadPrev": prev.is_some() })
                },
            )),
            ResponseFixture::get_json(
                "probe.expected_fail",
                "/api/expected-err",
                FixturePolicy::Once,
                &json!({ "code": "boom", "message": "expected failure" }),
            )?
            .with_status(500),
            ResponseFixture::get_json(
                "probe.held_http",
                "/api/held",
                FixturePolicy::Held,
                &json!({}),
            )?
            .with_optional(),
        ],
        initial_state,
    })
}

async fn verify_ws_recording(
    port: u16,
    boundary: &crate::server::BoundaryHandle,
) -> HarnessResult<()> {
    let ws_url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = connect_async(&ws_url)
        .await
        .map_err(|err| HarnessError::ws("selftest connect /ws", err))?;
    let hello = ws.next().await;
    check(hello.is_some(), "expected ServerMessage::Hello on /ws")?;
    let ping_text = serde_json::to_string(&ClientMessage::Ping { seq: 7 })
        .map_err(|err| HarnessError::json("serialize Ping", err))?;
    ws.send(WsMessage::Text(ping_text.into()))
        .await
        .map_err(|err| HarnessError::ws("selftest send Ping", err))?;
    let pong = ws.next().await;
    check(pong.is_some(), "expected ServerMessage::Pong on /ws")?;
    if let Err(err) = ws.close(None).await {
        eprintln!("selftest ws close warning: {err}");
    }
    let recorded = boundary.ws_client_messages()?;
    check(
        recorded
            .iter()
            .any(|(path, msg)| path == "/ws" && msg.contains("\"seq\":7")),
        format!("expected recorded WS client message, got {recorded:?}"),
    )?;
    Ok(())
}

async fn verify_boundary_http_cases(port: u16) -> HarnessResult<()> {
    let cases: [(&str, &str, Option<&str>, u16, &str); 7] = [
        ("GET", "/api/items?b=2&a=1", None, 200, "reordered query"),
        ("GET", "/api/items?a=1&b=2&c=3", None, 403, "extra query"),
        (
            "GET",
            "/api/items?a=1&b=2",
            Some(r#"{"unexpected":1}"#),
            400,
            "GET with non-empty body",
        ),
        (
            "POST",
            "/api/items",
            Some(r#"{"name":"alpha","extra":1}"#),
            403,
            "write with extra field",
        ),
        (
            "POST",
            "/api/items",
            Some(r#"{"name":"alpha"}"#),
            200,
            "first Once write",
        ),
        (
            "POST",
            "/api/items",
            Some(r#"{"name":"alpha"}"#),
            429,
            "second Once write",
        ),
        (
            "GET",
            "/api/expected-err",
            None,
            500,
            "declared failing status",
        ),
    ];
    for (method, path, body, expected, label) in cases {
        let resp = assert_http_status(port, method, path, body, expected, label).await?;
        check(!resp.is_empty(), "empty HTTP response")?;
    }
    let state_resp =
        assert_http_status(port, "GET", "/api/state", None, 200, "dynamic read").await?;
    check(
        state_resp.contains("\"counter\":1"),
        format!("dynamic read must reflect write mutation, got {state_resp}"),
    )?;
    for trav in [
        "/assets//etc/passwd",
        "/assets/fonts//etc/passwd",
        "/assets/../Cargo.toml",
    ] {
        let (status, body) = raw_http_request(port, "GET", trav, None).await?;
        check(
            matches!(status, 400 | 403 | 404),
            format!("path traversal {trav} must return 400/403/404, got {status}"),
        )?;
        check(
            !body.contains("root:") && !body.contains("[workspace]"),
            format!("path traversal {trav} leaked file contents!"),
        )?;
    }
    Ok(())
}

async fn test_boundary_request_matching(env: &LauncherEnv) -> HarnessResult<()> {
    let overlap_fixtures = FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures: vec![
            ResponseFixture::get_json("dup.a", "/api/dup", FixturePolicy::Repeat, &json!({}))?,
            ResponseFixture::get_json("dup.b", "/api/dup", FixturePolicy::Repeat, &json!({}))?,
        ],
        initial_state: BTreeMap::new(),
    };
    check(
        LoopbackServer::start(
            env.web_dist.clone(),
            env.fonts_dir.clone(),
            String::from("overlap"),
            overlap_fixtures,
            None,
        )
        .await
        .is_err(),
        "overlapping fixtures must fail LoopbackServer::start",
    )?;

    let server = LoopbackServer::start(
        env.web_dist.clone(),
        env.fonts_dir.clone(),
        String::from("test-variant"),
        build_boundary_probe_fixtures()?,
        None,
    )
    .await?;
    let port = server.port;

    let outcome = async {
        check(
            port >= 1024,
            format!("ephemeral port must be >= 1024, got {port}"),
        )?;
        verify_boundary_http_cases(port).await?;
        verify_ws_recording(port, &server.boundary).await?;

        let held_task =
            tokio::spawn(async move { raw_http_request(port, "GET", "/api/held", None).await });
        let held_matched = tokio::time::timeout(Duration::from_millis(150), async {
            loop {
                if let Ok(rec) = server.boundary.snapshot_record()
                    && rec
                        .deliveries
                        .iter()
                        .any(|d| d.key == "probe.held_http" && d.matched_count == 1)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        check(
            held_matched.is_ok() && !held_task.is_finished(),
            "FixturePolicy::Held HTTP request must stay open until server shutdown",
        )?;
        check(
            server.boundary.verify_checkpoint_delivery().is_err(),
            "boundary with recorded failures must fail verify_checkpoint_delivery",
        )?;
        Ok(held_task)
    }
    .await;

    server.shutdown().await;
    let held_task = outcome?;
    let held_join = tokio::time::timeout(Duration::from_secs(5), held_task)
        .await
        .map_err(|_| HarnessError::assertion("held HTTP task did not close on server shutdown"))?
        .map_err(|err| HarnessError::assertion(format!("held HTTP task join error: {err}")))?;
    if let Ok((status, _)) = held_join {
        check(
            status == 503,
            format!("held HTTP request closed with unexpected status {status}"),
        )?;
    }
    Ok(())
}

async fn raw_http_request(
    port: u16,
    method: &str,
    path_and_query: &str,
    body: Option<&str>,
) -> HarnessResult<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|err| HarnessError::io("raw_http_request connect", err))?;
    let payload = body.unwrap_or("");
    let req = if body.is_some() {
        format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
    };
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|err| HarnessError::io("raw_http_request write", err))?;
    let mut buf = Vec::new();
    let read_bytes = stream
        .read_to_end(&mut buf)
        .await
        .map_err(|err| HarnessError::io("raw_http_request read", err))?;
    check(read_bytes > 0, "HTTP response was empty")?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, text))
}

struct SyntheticSheetCaps {
    before: String,
    after: String,
    other: String,
    no_rev: String,
    dir_before: std::path::PathBuf,
    dir_after: std::path::PathBuf,
    dir_other: std::path::PathBuf,
    dir_norev: std::path::PathBuf,
    rec_before: CaptureReceipt,
    rec_after: CaptureReceipt,
}

fn setup_sheet_test_captures(env: &LauncherEnv, short: &str) -> HarnessResult<SyntheticSheetCaps> {
    let before = format!("selftest_before_{short}");
    let after = format!("selftest_after_{short}");
    let other = format!("selftest_other_{short}");
    let no_rev = format!("selftest_norev_{short}");

    let dir_before = env.captures_dir().join(&before);
    let dir_after = env.captures_dir().join(&after);
    let dir_other = env.captures_dir().join(&other);
    let dir_norev = env.captures_dir().join(&no_rev);
    for d in [&dir_before, &dir_after, &dir_other, &dir_norev] {
        ensure_private_dir(d)?;
    }

    let img_same = RgbaImage::filled(120, 80, [240, 240, 240, 255])?;
    let mut img_changed = img_same.clone();
    img_changed.fill_rect(40, 30, 12, 12, [20, 20, 20, 255])?;

    write_private_file(&dir_before.join("same.png"), &encode_png(&img_same)?)?;
    write_private_file(&dir_before.join("changed.png"), &encode_png(&img_same)?)?;
    write_private_file(&dir_before.join("before_only.png"), &encode_png(&img_same)?)?;

    write_private_file(&dir_after.join("same.png"), &encode_png(&img_same)?)?;
    write_private_file(&dir_after.join("changed.png"), &encode_png(&img_changed)?)?;
    write_private_file(&dir_after.join("new_cp.png"), &encode_png(&img_changed)?)?;

    let rec_before = synthetic_receipt(
        &before,
        "selftest-scene",
        "111111111111",
        "lock-1",
        vec![
            ("desktop-dark", "same", "same.png"),
            ("desktop-dark", "changed", "changed.png"),
            ("desktop-dark", "only-old", "before_only.png"),
            ("mobile-dark", "ignored", "same.png"),
        ],
    );
    let rec_after = synthetic_receipt(
        &after,
        "selftest-scene",
        "222222222222",
        "lock-1",
        vec![
            ("desktop-dark", "changed", "changed.png"),
            ("desktop-dark", "new-one", "new_cp.png"),
            ("desktop-dark", "same", "same.png"),
        ],
    );
    let rec_other = synthetic_receipt(
        &other,
        "different-scene",
        "333333333333",
        "lock-1",
        vec![("desktop-dark", "same", "same.png")],
    );
    let rec_norev = synthetic_receipt(
        &no_rev,
        "selftest-scene",
        "",
        "lock-1",
        vec![("desktop-dark", "same", "same.png")],
    );

    rec_before.write_to(&dir_before.join("receipt.json"))?;
    rec_after.write_to(&dir_after.join("receipt.json"))?;
    rec_other.write_to(&dir_other.join("receipt.json"))?;
    rec_norev.write_to(&dir_norev.join("receipt.json"))?;

    Ok(SyntheticSheetCaps {
        before,
        after,
        other,
        no_rev,
        dir_before,
        dir_after,
        dir_other,
        dir_norev,
        rec_before,
        rec_after,
    })
}

fn verify_sheet_refusals(env: &LauncherEnv, caps: &SyntheticSheetCaps) -> HarnessResult<()> {
    match validate_sheet_inputs(env, &caps.before, &caps.other, &[]) {
        Err(err) => {
            let s = err.to_string();
            check(
                s.contains(&caps.before)
                    && s.contains(&caps.other)
                    && s.contains("selftest-scene")
                    && s.contains("different-scene"),
                format!("different-scene refusal missing names: {s}"),
            )?;
        }
        Ok(_) => {
            return Err(HarnessError::assertion(
                "different scenes must be refused by sheet",
            ));
        }
    }

    match validate_sheet_inputs(env, &caps.before, &caps.no_rev, &[]) {
        Err(err) => {
            check(
                err.to_string().contains(&caps.no_rev),
                format!("missing-revision refusal missing capture name: {err}"),
            )?;
        }
        Ok(_) => {
            return Err(HarnessError::assertion(
                "empty source revision must be refused by sheet",
            ));
        }
    }

    match validate_sheet_inputs(env, "nonexistent_cap_xyz", &caps.after, &[]) {
        Err(err) => {
            check(
                err.to_string().contains("nonexistent_cap_xyz"),
                format!("missing-capture refusal missing capture name: {err}"),
            )?;
        }
        Ok(_) => {
            return Err(HarnessError::assertion(
                "missing capture must be refused by sheet",
            ));
        }
    }
    Ok(())
}

async fn test_sheet_grouping_refusals_and_rendering(
    env: &LauncherEnv,
    shutdown_rx: watch::Receiver<Option<&'static str>>,
) -> HarnessResult<()> {
    let uid = Uuid::new_v4().simple().to_string();
    let short = uid.get(..8).unwrap_or(&uid);
    let caps = setup_sheet_test_captures(env, short)?;
    let sheet_out = env.harness_dir.join(format!("selftest-sheet-{short}.png"));

    let outcome = async {
        let grouped = group_variant_checkpoints(
            "desktop-dark",
            &caps.dir_before,
            &caps.dir_after,
            &caps.rec_before.checkpoints,
            &caps.rec_after.checkpoints,
        )?;
        check(grouped.changed.len() == 1, "expected 1 changed checkpoint")?;
        check(grouped.new_items.len() == 1, "expected 1 new checkpoint")?;
        check(
            grouped.identical.len() == 1,
            "expected 1 identical checkpoint",
        )?;
        check(
            grouped.before_only.len() == 1,
            "expected 1 before-only checkpoint",
        )?;
        verify_sheet_refusals(env, &caps)?;

        let written = render_evidence_sheet(
            env,
            &caps.before,
            &caps.after,
            &sheet_out,
            &[],
            shutdown_rx.clone(),
        )
        .await?;
        let png_bytes = fs::read(&written)
            .map_err(|err| HarnessError::io("read rendered evidence sheet", err))?;
        let decoded = decode_png(&png_bytes)?;
        check(
            decoded.width == SHEET_WIDTH_PX,
            format!(
                "evidence sheet width expected {SHEET_WIDTH_PX}px, got {}px",
                decoded.width
            ),
        )?;

        let second =
            render_evidence_sheet(env, &caps.before, &caps.after, &sheet_out, &[], shutdown_rx)
                .await;
        check(
            matches!(second, Err(HarnessError::ExistingOutput { .. })),
            "second render to existing sheet path must refuse overwrite",
        )?;

        Ok(())
    }
    .await;

    remove_dir_quiet(&caps.dir_before);
    remove_dir_quiet(&caps.dir_after);
    remove_dir_quiet(&caps.dir_other);
    remove_dir_quiet(&caps.dir_norev);
    remove_file_quiet(&sheet_out);

    outcome
}

async fn verify_clock_page_behavior(
    page: &crate::cdp::PageSession,
    origin: &str,
    boundary: &crate::server::BoundaryHandle,
) -> HarnessResult<()> {
    page.navigate(&format!("{origin}/")).await?;
    page.wait_for_condition(
        "clock page ready",
        "document.getElementById('ready')?.textContent === 'ok'",
        Duration::from_secs(10),
    )
    .await?;

    let init = page
        .eval_json(
            r"(() => {
                const strVal = Date();
                const inst = new Date();
                window.__secondRan = false;
                window.__rafRan = false;
                setTimeout(() => { throw new Error('intentional-timer-error'); }, 10);
                setTimeout(() => { window.__secondRan = true; }, 12);
                requestAnimationFrame((ts) => { window.__rafRan = ts; });
                return {
                    strType: typeof strVal,
                    strLen: strVal.length,
                    isInstance: inst instanceof Date,
                    instMs: inst.getTime(),
                    dateNow: Date.now(),
                    perfNow: performance.now(),
                };
            })()",
        )
        .await?;
    check(
        init.get("strType").and_then(Value::as_str) == Some("string")
            && init.get("strLen").and_then(Value::as_u64).unwrap_or(0) > 10,
        format!("Date() without new must return a non-empty string, got {init}"),
    )?;
    check(
        init.get("isInstance").and_then(Value::as_bool) == Some(true)
            && init.get("instMs").and_then(Value::as_i64) == Some(FIXED_CLOCK_PAUSE_MS)
            && init.get("dateNow").and_then(Value::as_i64) == Some(FIXED_CLOCK_PAUSE_MS)
            && init.get("perfNow").and_then(Value::as_f64) == Some(0.0),
        format!("initial clock values mismatch: {init}"),
    )?;

    let elapsed = page.advance_frames(1).await?;
    check(
        elapsed == 16,
        format!("expected 16ms virtual elapsed after 1 frame, got {elapsed}"),
    )?;

    let after = page
        .eval_json(
            r"(new Promise((resolve) => {
                window.__vhClock.realSetTimeout(() => {
                    resolve({
                        dateNow: Date.now(),
                        perfNow: performance.now(),
                        secondRan: window.__secondRan,
                        rafRan: window.__rafRan,
                    });
                }, 0);
            }))",
        )
        .await?;
    check(
        after.get("dateNow").and_then(Value::as_i64) == Some(FIXED_CLOCK_PAUSE_MS + 16)
            && after.get("perfNow").and_then(Value::as_f64) == Some(16.0),
        format!("Date.now() and performance.now() fell out of sync: {after}"),
    )?;
    check(
        after.get("secondRan").and_then(Value::as_bool) == Some(true)
            && after.get("rafRan").and_then(Value::as_f64) == Some(16.0),
        format!("throwing timer aborted subsequent timer or rAF: {after}"),
    )?;

    let rec = boundary.snapshot_record()?;
    check(
        rec.failures
            .iter()
            .any(|f| f.contains("intentional-timer-error")),
        format!(
            "throwing timer must record page exception, got {:?}",
            rec.failures
        ),
    )?;
    Ok(())
}

async fn test_clock_frame_stepping_and_clean_exit(env: &LauncherEnv) -> HarnessResult<()> {
    let clock_dir = env
        .harness_dir
        .join(format!("selftest-clock-{}", Uuid::new_v4().simple()));
    ensure_private_dir(&clock_dir)?;
    write_private_file(
        &clock_dir.join("index.html"),
        b"<!doctype html><html><head><meta charset='utf-8'></head><body><div id='ready'>ok</div></body></html>",
    )?;

    let fixtures = FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures: Vec::new(),
        initial_state: BTreeMap::new(),
    };
    let server = LoopbackServer::start(
        clock_dir.clone(),
        env.fonts_dir.clone(),
        String::from("clock"),
        fixtures,
        None,
    )
    .await?;
    let variant = VariantConfig {
        name: String::from("clock"),
        width: 800,
        height: 600,
        locale: String::from("en-US"),
        theme: ThemeChoice::Dark,
    };

    let chromium = match ChromiumProcess::launch(env).await {
        Ok(c) => c,
        Err(err) => {
            server.shutdown().await;
            remove_dir_quiet(&clock_dir);
            return Err(err);
        }
    };
    let chrome_pid = chromium.pid();
    let page = match chromium
        .open_page(&variant, &server.origin, server.boundary.clone())
        .await
    {
        Ok(p) => p,
        Err(err) => {
            chromium.shutdown().await;
            server.shutdown().await;
            remove_dir_quiet(&clock_dir);
            return Err(err);
        }
    };

    let outcome = verify_clock_page_behavior(&page, &server.origin, &server.boundary).await;

    page.close().await;
    chromium.shutdown().await;
    server.shutdown().await;
    remove_dir_quiet(&clock_dir);

    outcome?;

    if let Some(pid) = chrome_pid {
        let proc_dir = format!("/proc/{pid}");
        check(
            !Path::new(&proc_dir).exists(),
            format!("Chromium PID {pid} still exists at {proc_dir} after shutdown"),
        )?;
    }
    Ok(())
}

fn build_network_probe_html(trap_port: u16) -> String {
    format!(
        r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Network Denial Probe</title></head>
<body>
<div id="status">starting</div>
<script>
(async () => {{
  const trap = 'http://127.0.0.1:{trap_port}';
  const trapWs = 'ws://127.0.0.1:{trap_port}/trap-ws';

  const imgDone = new Promise((resolve) => {{
    const img = document.createElement('img');
    img.onload = resolve;
    img.onerror = resolve;
    img.src = trap + '/trap.png';
    document.body.appendChild(img);
  }});

  const frameDone = new Promise((resolve) => {{
    const iframe = document.createElement('iframe');
    iframe.onload = resolve;
    iframe.onerror = resolve;
    iframe.src = trap + '/trap-frame';
    document.body.appendChild(iframe);
  }});

  const srcdocDone = new Promise((resolve) => {{
    window.addEventListener('message', (ev) => {{
      if (ev.data === 'srcdoc-probe-done') resolve();
    }}, {{ once: true }});
    const inner = document.createElement('iframe');
    inner.srcdoc = `<script>(async () => {{
      try {{ await fetch('${{trap}}/srcdoc-escape'); }} catch (_) {{}}
      parent.postMessage('srcdoc-probe-done', '*');
    }})();<\/script>`;
    document.body.appendChild(inner);
  }});

  try {{ await fetch(trap + '/trap-data'); }} catch (_) {{}}
  try {{ await fetch('http://127.0.0.2:1/ip-literal'); }} catch (_) {{}}
  try {{
    const ws = new WebSocket(trapWs);
    ws.onerror = () => {{}};
  }} catch (_) {{}}
  try {{ await fetch('/api/undeclared-probe'); }} catch (_) {{}}
  try {{
    if ('serviceWorker' in navigator) {{
      await navigator.serviceWorker.register('/sw.js');
    }}
  }} catch (_) {{}}
  for (let i = 0; i < 2; i++) {{
    try {{
      await fetch('/api/probe-write', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify({{ k: 1 }})
      }});
    }} catch (_) {{}}
  }}
  await Promise.all([imgDone, frameDone, srcdocDone]);
  document.getElementById('status').textContent = 'done';
}})();
</script>
</body>
</html>"#
    )
}

async fn start_trap_server() -> HarnessResult<(
    u16,
    Arc<AtomicUsize>,
    watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
)> {
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let trap_hits_handler = Arc::clone(&trap_hits);
    let trap_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .map_err(|err| HarnessError::io("bind trap server", err))?;
    let trap_port = trap_listener
        .local_addr()
        .map_err(|err| HarnessError::io("trap server local_addr", err))?
        .port();
    let trap_router = Router::new().fallback(any(move || {
        let hits = Arc::clone(&trap_hits_handler);
        async move {
            let prev = hits.fetch_add(1, Ordering::SeqCst);
            if prev == usize::MAX {
                return (StatusCode::INTERNAL_SERVER_ERROR, "overflow");
            }
            (StatusCode::OK, "trap")
        }
    }));
    let (trap_tx, mut trap_rx) = watch::channel(false);
    let trap_task = tokio::spawn(async move {
        if let Err(err) = axum::serve(trap_listener, trap_router)
            .with_graceful_shutdown(async move {
                while !*trap_rx.borrow_and_update() {
                    if trap_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
        {
            eprintln!("trap server exited with error: {err}");
        }
    });
    Ok((trap_port, trap_hits, trap_tx, trap_task))
}

async fn run_network_probe_assertions(
    page: &crate::cdp::PageSession,
    origin: &str,
    boundary: &crate::server::BoundaryHandle,
    trap_hits: &AtomicUsize,
) -> HarnessResult<()> {
    page.navigate(&format!("{origin}/")).await?;
    page.wait_for_condition(
        "probe script finished",
        "(document.getElementById('status')?.textContent || '') === 'done'",
        Duration::from_secs(10),
    )
    .await?;
    let sync_ok = page.eval_json("true").await?;
    check(
        sync_ok.as_bool() == Some(true),
        "post-probe CDP round-trip failed",
    )?;

    let hits = trap_hits.load(Ordering::SeqCst);
    check(
        hits == 0,
        format!(
            "trap server standing in for external network received {hits} request(s); expected 0"
        ),
    )?;

    let rec = boundary.snapshot_record()?;
    let joined = rec.failures.join("\n");
    for (needle, desc) in [
        ("blocked external request", "blocked external request"),
        ("127.0.0.2", "blocked IP-literal"),
        (
            "unmatched data request GET /api/undeclared-probe",
            "undeclared local data request",
        ),
        ("__VH_SW_BLOCKED__", "service worker block"),
        ("exhausted fixture \"probe.write\"", "exhausted Once write"),
    ] {
        check(
            joined.contains(needle),
            format!("expected {desc} failure, got:\n{joined}"),
        )?;
    }
    check(
        joined.contains("srcdoc-escape") || joined.contains("trap-frame"),
        format!("expected blocked iframe escape failure, got:\n{joined}"),
    )?;
    check(
        joined.contains("__VH_WS_BLOCKED__") || joined.contains("blocked external websocket"),
        format!("expected blocked external websocket failure, got:\n{joined}"),
    )?;
    check(
        boundary.verify_checkpoint_delivery().is_err(),
        "delivery check before checkpoint must fail after probes",
    )?;
    check(
        boundary.verify_variant_end().is_err(),
        "variant end check must fail after probes",
    )?;
    Ok(())
}

async fn stop_trap_server(trap_tx: watch::Sender<bool>, trap_task: tokio::task::JoinHandle<()>) {
    if trap_tx.send(true).is_err() {
        eprintln!("trap server already stopped");
    }
    if let Err(err) = trap_task.await {
        eprintln!("trap server task join error: {err}");
    }
}

async fn test_chromium_network_denial_probe(env: &LauncherEnv) -> HarnessResult<()> {
    let (trap_port, trap_hits, trap_tx, trap_task) = start_trap_server().await?;
    let probe_dir = env
        .harness_dir
        .join(format!("selftest-probe-{}", Uuid::new_v4().simple()));
    ensure_private_dir(&probe_dir)?;
    write_private_file(
        &probe_dir.join("index.html"),
        build_network_probe_html(trap_port).as_bytes(),
    )?;

    let fixtures = FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures: vec![ResponseFixture::write_json(
            "probe.write",
            HttpMethod::Post,
            "/api/probe-write",
            &json!({ "k": 1 }),
            &json!({ "ok": true }),
            FixturePolicy::Once,
        )?],
        initial_state: BTreeMap::new(),
    };

    let server = LoopbackServer::start(
        probe_dir.clone(),
        env.fonts_dir.clone(),
        String::from("probe"),
        fixtures,
        None,
    )
    .await?;
    let variant = VariantConfig {
        name: String::from("probe"),
        width: 800,
        height: 600,
        locale: String::from("en-US"),
        theme: ThemeChoice::Dark,
    };

    let chromium = match ChromiumProcess::launch(env).await {
        Ok(c) => c,
        Err(err) => {
            server.shutdown().await;
            stop_trap_server(trap_tx, trap_task).await;
            remove_dir_quiet(&probe_dir);
            return Err(err);
        }
    };
    let page = match chromium
        .open_page(&variant, &server.origin, server.boundary.clone())
        .await
    {
        Ok(p) => p,
        Err(err) => {
            chromium.shutdown().await;
            server.shutdown().await;
            stop_trap_server(trap_tx, trap_task).await;
            remove_dir_quiet(&probe_dir);
            return Err(err);
        }
    };

    let outcome =
        run_network_probe_assertions(&page, &server.origin, &server.boundary, &trap_hits).await;

    page.close().await;
    chromium.shutdown().await;
    server.shutdown().await;
    stop_trap_server(trap_tx, trap_task).await;
    remove_dir_quiet(&probe_dir);

    outcome
}
