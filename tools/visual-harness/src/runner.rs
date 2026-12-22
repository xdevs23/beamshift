// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tokio::sync::watch;
use uuid::Uuid;

use crate::cdp::{ChromiumProcess, PageSession};
use crate::diff::{DiffColoringParams, compare_images};
use crate::env::{
    LauncherEnv, create_exclusive_private_dir, ensure_private_dir, run_command_stdout, sha256_dir,
    sha256_file, validate_safe_name, validate_single_filename, write_private_file,
};
use crate::error::{HarnessError, HarnessResult};
use crate::png_codec::{decode_png_file, encode_png};
use crate::receipt::{
    CaptureReceipt, CheckpointComparisonResult, CheckpointRecord, ComparisonOptions,
    ComparisonResult, CompatibilityGroup, FixedCaptureSettings, InputFingerprints,
    MeasurementRecord, PROJECTION_VERSION, RECEIPT_FORMAT_VERSION, RunGroup, SourceGroup,
    VariantConfig, fingerprint_inputs, verify_compatible,
};
use crate::report::{write_capture_report, write_comparison_report};
use crate::scenes::{SceneDefinition, find_scene};
use crate::server::{BoundaryHandle, LoopbackServer};

pub struct SceneRunContext<'a> {
    pub page: &'a PageSession,
    pub origin: &'a str,
    pub variant: &'a VariantConfig,
    pub boundary: &'a BoundaryHandle,
    capture_dir: &'a Path,
    pending_measurements: Vec<MeasurementRecord>,
    checkpoints: Vec<CheckpointRecord>,
    seen_checkpoints: BTreeSet<String>,
}

impl SceneRunContext<'_> {
    pub fn check(&mut self, measurement: MeasurementRecord) {
        self.pending_measurements.push(measurement);
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    pub async fn capture(
        &mut self,
        checkpoint_name: &str,
        target_selector: Option<&str>,
    ) -> HarnessResult<()> {
        validate_safe_name("checkpoint name", checkpoint_name)?;
        let full_name = format!("{}__{checkpoint_name}", self.variant.name);
        if !self.seen_checkpoints.insert(full_name.clone()) {
            return Err(HarnessError::assertion(format!(
                "duplicate checkpoint {checkpoint_name:?} in variant {:?}",
                self.variant.name
            )));
        }

        let (png_bytes, readiness) = self.page.capture_checkpoint_png(target_selector).await?;
        self.boundary.verify_checkpoint_delivery()?;

        let image_file = format!("{full_name}.png");
        write_private_file(&self.capture_dir.join(&image_file), &png_bytes)?;

        let measurements = std::mem::take(&mut self.pending_measurements);
        self.checkpoints.push(CheckpointRecord {
            name: full_name,
            variant: self.variant.name.clone(),
            checkpoint: checkpoint_name.to_owned(),
            image_file,
            target: target_selector.unwrap_or("viewport").to_owned(),
            readiness,
            measurements,
        });
        Ok(())
    }

    fn finish(self) -> (Vec<CheckpointRecord>, Option<String>) {
        let trailing = if self.pending_measurements.is_empty() {
            None
        } else {
            Some(format!(
                "variant {:?} recorded {} check(s) after its last checkpoint",
                self.variant.name,
                self.pending_measurements.len()
            ))
        };
        (self.checkpoints, trailing)
    }
}

pub struct SceneRunOptions {
    pub scene_name: String,
    pub capture_name: Option<String>,
    pub rev: Option<String>,
    pub web_dist_override: Option<PathBuf>,
    pub port: Option<u16>,
    pub variant_filter: Option<String>,
}

pub struct CaptureOutcome {
    pub capture_name: String,
    pub port: u16,
    pub report_rel_path: String,
    pub passed: bool,
    pub failures: Vec<String>,
}

struct VariantBatchOutput {
    checkpoints: Vec<CheckpointRecord>,
    boundaries: Vec<crate::receipt::BoundaryRecord>,
    fixture_digests: BTreeMap<String, String>,
    failures: Vec<String>,
    inputs_stable: bool,
    reported_port: u16,
}

struct VariantBatchArgs<'a> {
    env: &'a LauncherEnv,
    scene: &'a SceneDefinition,
    variants: &'a [VariantConfig],
    active_web_dist: &'a Path,
    exported_src_dir: Option<&'a Path>,
    before_fp: &'a InputFingerprints,
    capture_dir: &'a Path,
    requested_port: Option<u16>,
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

struct SingleVariantOutcome {
    checkpoints: Vec<CheckpointRecord>,
    boundary: Option<crate::receipt::BoundaryRecord>,
    digest: String,
    failures: Vec<String>,
    inputs_stable: bool,
    port: u16,
}

async fn execute_single_variant(
    args: &VariantBatchArgs<'_>,
    variant: &VariantConfig,
    chromium: &ChromiumProcess,
    shutdown_rx: &mut watch::Receiver<Option<&'static str>>,
) -> HarnessResult<SingleVariantOutcome> {
    let mut failures = Vec::new();
    let fixture_set = (args.scene.fixtures)(variant)?;
    let digest = fixture_set.digest()?;

    let server = LoopbackServer::start(
        args.active_web_dist.to_path_buf(),
        args.env.fonts_dir.clone(),
        variant.name.clone(),
        fixture_set,
        args.requested_port,
    )
    .await?;
    let port = server.port;

    let page = match chromium
        .open_page(variant, &server.origin, server.boundary.clone())
        .await
    {
        Ok(page) => page,
        Err(err) => {
            server.shutdown().await;
            return Err(err);
        }
    };

    let mut ctx = SceneRunContext {
        page: &page,
        origin: &server.origin,
        variant,
        boundary: &server.boundary,
        capture_dir: args.capture_dir,
        pending_measurements: Vec::new(),
        checkpoints: Vec::new(),
        seen_checkpoints: BTreeSet::new(),
    };

    let run_or_interrupt = tokio::select! {
        res = (args.scene.run)(&mut ctx) => Ok(res),
        sig = wait_for_interrupt(shutdown_rx) => Err(sig),
    };

    let (checkpoints, trailing_err) = ctx.finish();
    let interrupted = match run_or_interrupt {
        Ok(run_result) => {
            if let Err(err) = run_result {
                failures.push(format!(
                    "scene={} variant={}: {}",
                    args.scene.name,
                    variant.name,
                    args.env.redact_paths(&err.to_string())
                ));
            }
            if let Some(msg) = trailing_err {
                failures.push(format!(
                    "scene={} {}",
                    args.scene.name,
                    args.env.redact_paths(&msg)
                ));
            }
            if let Err(err) = server.boundary.verify_variant_end() {
                failures.push(format!(
                    "scene={} variant={}: {}",
                    args.scene.name,
                    variant.name,
                    args.env.redact_paths(&err.to_string())
                ));
            }
            None
        }
        Err(sig) => Some(sig),
    };

    page.close().await;
    let boundary_rec = server.boundary.snapshot_record();
    server.shutdown().await;

    if let Some(sig) = interrupted {
        return Err(HarnessError::Interrupted { signal: sig });
    }

    let boundary = finalize_variant_boundary(
        args.env,
        args.scene.name,
        &variant.name,
        boundary_rec,
        &mut failures,
    );
    let inputs_stable = revalidate_inputs_after_variant(args, &variant.name, &mut failures);

    Ok(SingleVariantOutcome {
        checkpoints,
        boundary,
        digest,
        failures,
        inputs_stable,
        port,
    })
}

fn revalidate_inputs_after_variant(
    args: &VariantBatchArgs<'_>,
    variant_name: &str,
    failures: &mut Vec<String>,
) -> bool {
    match fingerprint_inputs(args.env, args.scene.source_files, args.exported_src_dir) {
        Ok(fp) if fp == *args.before_fp => true,
        Ok(_) => {
            failures.push(format!(
                "scene={} variant={variant_name}: inputs changed during capture; repeat capture on a stable working tree",
                args.scene.name
            ));
            false
        }
        Err(err) => {
            failures.push(format!(
                "scene={} variant={variant_name}: inputs could not be revalidated after capture ({}); repeat capture on a stable tree",
                args.scene.name,
                args.env.redact_paths(&err.to_string())
            ));
            false
        }
    }
}

fn finalize_variant_boundary(
    env: &LauncherEnv,
    scene_name: &str,
    variant_name: &str,
    boundary_rec: HarnessResult<crate::receipt::BoundaryRecord>,
    failures: &mut Vec<String>,
) -> Option<crate::receipt::BoundaryRecord> {
    match boundary_rec {
        Ok(mut rec) => {
            for failure in &mut rec.failures {
                *failure = env.redact_paths(failure);
            }
            Some(rec)
        }
        Err(err) => {
            failures.push(format!(
                "scene={scene_name} variant={variant_name}: {}",
                env.redact_paths(&err.to_string())
            ));
            None
        }
    }
}

async fn execute_variants(
    args: VariantBatchArgs<'_>,
    chromium: &ChromiumProcess,
    shutdown_rx: &mut watch::Receiver<Option<&'static str>>,
) -> HarnessResult<VariantBatchOutput> {
    let mut checkpoints = Vec::new();
    let mut boundaries = Vec::new();
    let mut fixture_digests = BTreeMap::new();
    let mut failures = Vec::new();
    let mut inputs_stable = true;
    let mut reported_port = args.requested_port.unwrap_or(0);

    for variant in args.variants {
        if let Some(sig) = *shutdown_rx.borrow_and_update() {
            return Err(HarnessError::Interrupted { signal: sig });
        }
        let single = execute_single_variant(&args, variant, chromium, shutdown_rx).await?;
        reported_port = single.port;
        if fixture_digests
            .insert(variant.name.clone(), single.digest)
            .is_some()
        {
            return Err(HarnessError::fixture(format!(
                "duplicate variant {:?} while recording fixture digest",
                variant.name
            )));
        }
        checkpoints.extend(single.checkpoints);
        if let Some(rec) = single.boundary {
            boundaries.push(rec);
        }
        failures.extend(single.failures);
        if !single.inputs_stable {
            inputs_stable = false;
        }
    }

    for cp in &checkpoints {
        for m in &cp.measurements {
            if !m.diagnostic && !m.passed {
                failures.push(args.env.redact_paths(&format!(
                    "scene={} checkpoint={} failed measurement: {} (actual={})",
                    args.scene.name, cp.name, m.predicate, m.actual
                )));
            }
        }
    }

    Ok(VariantBatchOutput {
        checkpoints,
        boundaries,
        fixture_digests,
        failures,
        inputs_stable,
        reported_port,
    })
}

fn resolve_variants(
    scene: &SceneDefinition,
    variant_filter: Option<&str>,
) -> HarnessResult<Vec<VariantConfig>> {
    let all_variants = (scene.variants)();
    let Some(filter) = variant_filter else {
        return Ok(all_variants);
    };
    let filtered: Vec<VariantConfig> = all_variants
        .iter()
        .filter(|v| v.name == filter)
        .cloned()
        .collect();
    if filtered.is_empty() {
        let available: Vec<String> = all_variants.into_iter().map(|v| v.name).collect();
        return Err(HarnessError::VariantNotFound {
            requested: filter.to_owned(),
            available,
        });
    }
    Ok(filtered)
}

pub async fn run_scene_capture(
    env: &LauncherEnv,
    opts: SceneRunOptions,
    mut shutdown_rx: watch::Receiver<Option<&'static str>>,
) -> HarnessResult<CaptureOutcome> {
    if opts.rev.is_some() && opts.web_dist_override.is_some() {
        return Err(HarnessError::ConflictingArgs {
            detail: String::from("--rev and --web-dist cannot be used together"),
        });
    }

    let scene = find_scene(&opts.scene_name).ok_or_else(|| HarnessError::SceneNotFound {
        name: opts.scene_name.clone(),
    })?;
    validate_scene_definition(scene)?;

    let capture_name = if let Some(name) = opts.capture_name {
        validate_safe_name("capture name", &name)?;
        name
    } else {
        let short_id = Uuid::new_v4().simple().to_string();
        let suffix = short_id.get(..8).unwrap_or(&short_id);
        format!("{}-{suffix}", scene.name)
    };

    let capture_dir = env.captures_dir().join(&capture_name);
    create_exclusive_private_dir(&capture_dir)?;

    let variants = resolve_variants(scene, opts.variant_filter.as_deref())?;
    let prepared = prepare_web_dist(env, opts.rev.as_deref(), opts.web_dist_override.as_deref())?;
    let before_fp = fingerprint_inputs(
        env,
        scene.source_files,
        prepared.exported_src_dir.as_deref(),
    )?;

    let engine_binary_hash = sha256_file(&env.chromium_bin)?;
    let fontconfig_hash = sha256_file(&env.fontconfig_file)?;
    let shipped_fonts_hash = sha256_dir(&env.fonts_dir)?;
    let web_dist_hash = sha256_dir(&prepared.web_dist)?;

    let chromium = ChromiumProcess::launch(env).await?;
    let engine_version = chromium.browser_version.clone();

    let batch_res = execute_variants(
        VariantBatchArgs {
            env,
            scene,
            variants: &variants,
            active_web_dist: &prepared.web_dist,
            exported_src_dir: prepared.exported_src_dir.as_deref(),
            before_fp: &before_fp,
            capture_dir: &capture_dir,
            requested_port: opts.port,
        },
        &chromium,
        &mut shutdown_rx,
    )
    .await;
    chromium.shutdown().await;
    let batch = batch_res?;

    let mut receipt = CaptureReceipt {
        format_version: RECEIPT_FORMAT_VERSION,
        scene: scene.name.to_owned(),
        capture_name: capture_name.clone(),
        compatibility: CompatibilityGroup {
            scene_fingerprint: before_fp.scene_fingerprint,
            harness_code_hash: before_fp.harness_code_hash,
            projection_version: scene.projection_version,
            fixture_digests: batch.fixture_digests,
            variants,
            app_lock_hash: before_fp.app_lock_hash,
            harness_lock_hash: before_fp.harness_lock_hash,
            env_lock_hash: before_fp.env_lock_hash,
            system: env.system.clone(),
            harness_version: String::from(env!("CARGO_PKG_VERSION")),
            engine_version,
            engine_binary_hash,
            fontconfig_hash,
            shipped_fonts_hash,
            fixed_settings: FixedCaptureSettings::default(),
        },
        source: SourceGroup {
            revision: prepared.revision,
            working_tree_fingerprint: before_fp.working_tree_fingerprint,
            staged_diff_fingerprint: before_fp.staged_diff_fingerprint,
            export_dir: prepared.export_rel,
            web_dist_override: prepared.web_dist_override,
            web_dist_hash,
        },
        checkpoints: batch.checkpoints,
        run: RunGroup {
            failures: batch.failures.clone(),
            boundaries: batch.boundaries,
            inputs_stable: batch.inputs_stable,
            passed: false,
        },
    };
    receipt.run.passed = receipt.compute_passed();

    receipt.write_to(&capture_dir.join("receipt.json"))?;
    let report_path = capture_dir.join("report.html");
    write_capture_report(&capture_dir, &receipt, &report_path)?;

    Ok(CaptureOutcome {
        capture_name,
        port: batch.reported_port,
        report_rel_path: env.relative_to_repo(&report_path),
        passed: receipt.run.passed,
        failures: batch.failures,
    })
}

fn validate_scene_definition(scene: &SceneDefinition) -> HarnessResult<()> {
    if scene.projection_version != PROJECTION_VERSION {
        return Err(HarnessError::fixture(format!(
            "scene {:?} declares projection version {}, expected {PROJECTION_VERSION}",
            scene.name, scene.projection_version
        )));
    }
    let variants = (scene.variants)();
    if variants.is_empty() {
        return Err(HarnessError::fixture(format!(
            "scene {:?} declares zero variants",
            scene.name
        )));
    }
    let mut names = BTreeSet::new();
    for v in &variants {
        if !names.insert(v.name.clone()) {
            return Err(HarnessError::fixture(format!(
                "scene {:?} declares duplicate variant {:?}",
                scene.name, v.name
            )));
        }
    }
    Ok(())
}

struct PreparedWebDist {
    revision: String,
    export_rel: String,
    web_dist: PathBuf,
    exported_src_dir: Option<PathBuf>,
    web_dist_override: bool,
}

fn stream_git_archive_to_dir(repo_root: &Path, rev: &str, dest_dir: &Path) -> HarnessResult<()> {
    let mut git_child = Command::new("git")
        .args(["archive", "--format=tar", rev])
        .current_dir(repo_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| HarnessError::io("spawn git archive", err))?;

    let git_stdout = git_child.stdout.take().ok_or_else(|| {
        HarnessError::io(
            "take git archive stdout",
            std::io::Error::other("missing stdout"),
        )
    })?;

    let tar_child = Command::new("tar")
        .args(["-xf", "-", "-C"])
        .arg(dest_dir)
        .stdin(Stdio::from(git_stdout))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| HarnessError::io("spawn tar -xf", err))?;

    let tar_out = tar_child
        .wait_with_output()
        .map_err(|err| HarnessError::io("wait for tar -xf", err))?;
    let git_out = git_child
        .wait_with_output()
        .map_err(|err| HarnessError::io("wait for git archive", err))?;

    if !git_out.status.success() {
        return Err(HarnessError::CommandFailed {
            command: format!("git archive --format=tar {rev}"),
            detail: String::from_utf8_lossy(&git_out.stderr).trim().to_owned(),
        });
    }
    if !tar_out.status.success() {
        return Err(HarnessError::CommandFailed {
            command: String::from("tar -xf -"),
            detail: String::from_utf8_lossy(&tar_out.stderr).trim().to_owned(),
        });
    }
    Ok(())
}

fn prepare_web_dist(
    env: &LauncherEnv,
    rev: Option<&str>,
    web_dist_override: Option<&Path>,
) -> HarnessResult<PreparedWebDist> {
    if let Some(git_rev) = rev {
        let rev_spec = format!("{git_rev}^{{commit}}");
        let resolved =
            run_command_stdout("git", &["rev-parse", "--verify", &rev_spec], &env.repo_root)?;
        let export_dir = env.exports_dir().join(&resolved);
        let src_dir = export_dir.join("src");
        let dist_dir = export_dir.join("web-dist");
        let complete_marker = export_dir.join(".complete");

        let cache_valid = complete_marker.is_file()
            && dist_dir.join("beamshift_web_bg.wasm").is_file()
            && src_dir.join("Cargo.lock").is_file()
            && src_dir.join("flake.lock").is_file();

        if !cache_valid {
            ensure_private_dir(&export_dir)?;
            if complete_marker.exists() {
                fs::remove_file(&complete_marker).map_err(|err| {
                    HarnessError::io(format!("remove {}", complete_marker.display()), err)
                })?;
            }
            for dir in [&src_dir, &dist_dir] {
                if dir.exists() {
                    fs::remove_dir_all(dir)
                        .map_err(|err| HarnessError::io(format!("clear {}", dir.display()), err))?;
                }
            }
            ensure_private_dir(&src_dir)?;
            stream_git_archive_to_dir(&env.repo_root, &resolved, &src_dir)?;

            let built_out = run_command_stdout(
                "nix",
                &[
                    "build",
                    "--no-link",
                    "--print-out-paths",
                    &format!("path:{}#beamshift-web", src_dir.display()),
                ],
                &env.repo_root,
            )?;
            let built_line = built_out
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .ok_or_else(|| HarnessError::CommandFailed {
                    command: String::from("nix build --print-out-paths beamshift-web"),
                    detail: String::from("nix build returned empty store path"),
                })?;
            let built_path = PathBuf::from(built_line);
            copy_dir_recursive(&built_path, &dist_dir)?;
            write_private_file(&complete_marker, resolved.as_bytes())?;
        }
        let rel = export_dir.strip_prefix(&env.harness_dir).map_or_else(
            |_| export_dir.display().to_string(),
            |r| r.display().to_string(),
        );
        return Ok(PreparedWebDist {
            revision: resolved,
            export_rel: rel,
            web_dist: dist_dir,
            exported_src_dir: Some(src_dir),
            web_dist_override: false,
        });
    }

    let head_rev = run_command_stdout("git", &["rev-parse", "HEAD"], &env.repo_root)?;
    let (dist, is_override) = match web_dist_override {
        Some(custom) => (custom.to_path_buf(), true),
        None => (env.web_dist.clone(), false),
    };
    if !dist.join("index.html").is_file() || !dist.join("beamshift_web_bg.wasm").is_file() {
        return Err(HarnessError::InvalidOutputPath {
            path: dist,
            reason: String::from(
                "web-dist directory must contain index.html and beamshift_web_bg.wasm",
            ),
        });
    }
    Ok(PreparedWebDist {
        revision: head_rev,
        export_rel: String::new(),
        web_dist: dist,
        exported_src_dir: None,
        web_dist_override: is_override,
    })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> HarnessResult<()> {
    ensure_private_dir(dst)?;
    let read_dir = fs::read_dir(src)
        .map_err(|err| HarnessError::io(format!("read {}", src.display()), err))?;
    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|err| HarnessError::io(format!("read entry in {}", src.display()), err))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            let bytes = fs::read(&src_path)
                .map_err(|err| HarnessError::io(format!("read {}", src_path.display()), err))?;
            write_private_file(&dst_path, &bytes)?;
        }
    }
    Ok(())
}

pub struct CompareOutcome {
    pub report_rel_path: String,
    pub passed: bool,
    pub failures: Vec<String>,
}

struct CheckpointCompareCtx<'a> {
    before_dir: &'a Path,
    after_dir: &'a Path,
    comparison_dir: &'a Path,
    options: &'a ComparisonOptions,
    coloring: &'a DiffColoringParams,
}

fn compare_checkpoint_pair(
    ctx: &CheckpointCompareCtx<'_>,
    before_cp: &CheckpointRecord,
    after_cp: &CheckpointRecord,
    failures: &mut Vec<String>,
) -> HarnessResult<CheckpointComparisonResult> {
    validate_single_filename("before image_file", &before_cp.image_file)?;
    validate_single_filename("after image_file", &after_cp.image_file)?;
    let before_img = decode_png_file(&ctx.before_dir.join(&before_cp.image_file))?;
    let after_img = decode_png_file(&ctx.after_dir.join(&after_cp.image_file))?;
    let before_dims = (before_img.width, before_img.height);
    let after_dims = (after_img.width, after_img.height);

    match compare_images(
        &before_cp.name,
        &before_img,
        &after_img,
        ctx.options,
        ctx.coloring,
    ) {
        Ok(diff) => {
            let diff_file = format!("{}__diff.png", before_cp.name);
            let diff_png = encode_png(&diff.colored_diff_image)?;
            write_private_file(&ctx.comparison_dir.join(&diff_file), &diff_png)?;

            if diff.changed_pixels > ctx.options.max_changed_pixels {
                failures.push(format!(
                    "checkpoint {:?} has {} changed pixel(s) (added={}, removed={}, neutral={})",
                    before_cp.name,
                    diff.changed_pixels,
                    diff.added_pixels,
                    diff.removed_pixels,
                    diff.neutral_pixels
                ));
            }

            Ok(CheckpointComparisonResult {
                checkpoint: before_cp.name.clone(),
                before_image: before_cp.image_file.clone(),
                after_image: after_cp.image_file.clone(),
                diff_image: Some(diff_file),
                dimensions_differ: false,
                before_dimensions: before_dims,
                after_dimensions: after_dims,
                total_pixels: diff.total_pixels,
                changed_pixels: diff.changed_pixels,
                added_pixels: diff.added_pixels,
                removed_pixels: diff.removed_pixels,
                neutral_pixels: diff.neutral_pixels,
                changed_ratio: diff.changed_ratio,
                changed_bbox: diff.changed_bbox,
                before_measurements: before_cp.measurements.clone(),
                after_measurements: after_cp.measurements.clone(),
            })
        }
        Err(HarnessError::DifferentDimensions {
            checkpoint,
            before,
            after,
        }) => {
            failures.push(format!(
                "checkpoint {checkpoint:?} has different dimensions: before={}x{}, after={}x{}; capture identical checkpoint bounds",
                before.0, before.1, after.0, after.1
            ));
            Ok(CheckpointComparisonResult {
                checkpoint,
                before_image: before_cp.image_file.clone(),
                after_image: after_cp.image_file.clone(),
                diff_image: None,
                dimensions_differ: true,
                before_dimensions: before,
                after_dimensions: after,
                total_pixels: u64::from(after.0) * u64::from(after.1),
                changed_pixels: 0,
                added_pixels: 0,
                removed_pixels: 0,
                neutral_pixels: 0,
                changed_ratio: 0.0,
                changed_bbox: None,
                before_measurements: before_cp.measurements.clone(),
                after_measurements: after_cp.measurements.clone(),
            })
        }
        Err(err) => Err(err),
    }
}

fn load_capture_for_compare(
    env: &LauncherEnv,
    name: &str,
) -> HarnessResult<(PathBuf, CaptureReceipt)> {
    validate_safe_name("capture name", name)?;
    let dir = env.captures_dir().join(name);
    if !dir.is_dir() {
        return Err(HarnessError::MissingCapture {
            name: name.to_owned(),
        });
    }
    let receipt = CaptureReceipt::read_from(name, &dir.join("receipt.json"))?;
    Ok((dir, receipt))
}

pub fn run_compare(
    env: &LauncherEnv,
    before_name: &str,
    after_name: &str,
) -> HarnessResult<CompareOutcome> {
    let (before_dir, before_receipt) = load_capture_for_compare(env, before_name)?;
    let (after_dir, after_receipt) = load_capture_for_compare(env, after_name)?;
    verify_compatible(&before_receipt, &after_receipt)?;

    let comparison_dir = env
        .comparisons_dir()
        .join(format!("{before_name}__vs__{after_name}"));
    create_exclusive_private_dir(&comparison_dir)?;

    let mut failures = Vec::new();
    if !before_receipt.run.passed {
        failures.push(format!(
            "before capture {before_name:?} failed its own checks"
        ));
    }
    if !after_receipt.run.passed {
        failures.push(format!(
            "after capture {after_name:?} failed its own checks"
        ));
    }

    let mut after_map = BTreeMap::new();
    for cp in &after_receipt.checkpoints {
        if after_map.insert(cp.name.clone(), cp).is_some() {
            return Err(HarnessError::InvalidReceipt {
                capture: after_name.to_owned(),
                reason: format!("duplicate checkpoint name {:?}", cp.name),
            });
        }
    }

    let options = before_receipt
        .compatibility
        .fixed_settings
        .comparison_options
        .clone();
    let coloring = before_receipt
        .compatibility
        .fixed_settings
        .diff_coloring
        .clone();
    let cmp_ctx = CheckpointCompareCtx {
        before_dir: &before_dir,
        after_dir: &after_dir,
        comparison_dir: &comparison_dir,
        options: &options,
        coloring: &coloring,
    };

    let mut cp_results = Vec::with_capacity(before_receipt.checkpoints.len());
    for before_cp in &before_receipt.checkpoints {
        let Some(after_cp) = after_map.get(&before_cp.name).copied() else {
            return Err(HarnessError::IncompatibleCaptures {
                before: before_name.to_owned(),
                after: after_name.to_owned(),
                reasons: vec![format!(
                    "missing checkpoint {:?} in after capture",
                    before_cp.name
                )],
            });
        };
        cp_results.push(compare_checkpoint_pair(
            &cmp_ctx,
            before_cp,
            after_cp,
            &mut failures,
        )?);
    }

    let passed = failures.is_empty();
    let result = ComparisonResult {
        format_version: RECEIPT_FORMAT_VERSION,
        scene: before_receipt.scene.clone(),
        before_capture: before_name.to_owned(),
        after_capture: after_name.to_owned(),
        before_revision: before_receipt.source.revision.clone(),
        after_revision: after_receipt.source.revision.clone(),
        passed,
        failures: failures.clone(),
        comparison_options: options,
        diff_coloring: coloring,
        checkpoints: cp_results,
    };

    result.write_to(&comparison_dir.join("comparison.json"))?;
    let report_path = comparison_dir.join("report.html");
    write_comparison_report(
        &before_dir,
        &after_dir,
        &comparison_dir,
        &result,
        &report_path,
    )?;

    Ok(CompareOutcome {
        report_rel_path: env.relative_to_repo(&report_path),
        passed,
        failures,
    })
}
