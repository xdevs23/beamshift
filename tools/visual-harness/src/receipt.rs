// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff::{DiffColoringParams, PixelBBox};
use crate::env::{
    LauncherEnv, run_command_stdout, sha256_bytes, sha256_dir, sha256_file, sha256_json,
    validate_single_filename, write_private_file,
};
use crate::error::{HarnessError, HarnessResult};

pub const RECEIPT_FORMAT_VERSION: u32 = 1;
pub const PROJECTION_VERSION: u32 = 1;
pub const FIXED_CLOCK_START_ISO: &str = "2026-01-15T12:00:00.000Z";
pub const FIXED_CLOCK_START_MS: i64 = 1_768_478_400_000;
pub const FIXED_CLOCK_PAUSE_MS: i64 = 1_768_478_460_000;
pub const FRAME_INTERVAL_MS: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeChoice {
    Dark,
    Light,
}

impl ThemeChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariantConfig {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub locale: String,
    pub theme: ThemeChoice,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonOptions {
    pub threshold: f64,
    pub max_changed_pixels: u64,
}

impl Default for ComparisonOptions {
    fn default() -> Self {
        Self {
            threshold: 0.0,
            max_changed_pixels: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixedCaptureSettings {
    pub device_scale_factor: f64,
    pub timezone: String,
    pub clock_installed_at: String,
    pub clock_paused_at_ms: i64,
    pub frame_interval_ms: u64,
    pub reduced_motion: String,
    pub screenshot_animations: String,
    pub screenshot_caret: String,
    pub screenshot_scale: String,
    pub comparison_options: ComparisonOptions,
    pub diff_coloring: DiffColoringParams,
}

impl Default for FixedCaptureSettings {
    fn default() -> Self {
        Self {
            device_scale_factor: 1.0,
            timezone: String::from("UTC"),
            clock_installed_at: String::from(FIXED_CLOCK_START_ISO),
            clock_paused_at_ms: FIXED_CLOCK_PAUSE_MS,
            frame_interval_ms: FRAME_INTERVAL_MS,
            reduced_motion: String::from("reduce"),
            screenshot_animations: String::from("disabled"),
            screenshot_caret: String::from("hide"),
            screenshot_scale: String::from("css"),
            comparison_options: ComparisonOptions::default(),
            diff_coloring: DiffColoringParams::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompatibilityGroup {
    pub scene_fingerprint: String,
    pub harness_code_hash: String,
    pub projection_version: u32,
    pub fixture_digests: BTreeMap<String, String>,
    pub variants: Vec<VariantConfig>,
    pub app_lock_hash: String,
    pub harness_lock_hash: String,
    pub env_lock_hash: String,
    pub system: String,
    pub harness_version: String,
    pub engine_version: String,
    pub engine_binary_hash: String,
    pub fontconfig_hash: String,
    pub shipped_fonts_hash: String,
    pub fixed_settings: FixedCaptureSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceGroup {
    pub revision: String,
    pub working_tree_fingerprint: String,
    pub staged_diff_fingerprint: String,
    pub export_dir: String,
    pub web_dist_override: bool,
    pub web_dist_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementRecord {
    pub predicate: String,
    pub passed: bool,
    pub actual: Value,
    pub diagnostic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollPositionRecord {
    pub selector: String,
    pub scroll_top: f64,
    pub scroll_left: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadinessRecord {
    pub loaded_fonts: Vec<String>,
    pub scroll_positions: Vec<ScrollPositionRecord>,
    pub frames_advanced: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub name: String,
    pub variant: String,
    pub checkpoint: String,
    pub image_file: String,
    pub target: String,
    pub readiness: ReadinessRecord,
    pub measurements: Vec<MeasurementRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureDeliveryRecord {
    pub key: String,
    pub method: String,
    pub path: String,
    pub policy: String,
    pub matched_count: usize,
    pub delivered_count: usize,
    pub expected_count: Option<usize>,
    pub expected_status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryRecord {
    pub variant: String,
    pub required_keys: Vec<String>,
    pub deliveries: Vec<FixtureDeliveryRecord>,
    pub held_keys: Vec<String>,
    pub failures: Vec<String>,
    pub pending_local_assets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunGroup {
    pub failures: Vec<String>,
    pub boundaries: Vec<BoundaryRecord>,
    pub inputs_stable: bool,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureReceipt {
    pub format_version: u32,
    pub scene: String,
    pub capture_name: String,
    pub compatibility: CompatibilityGroup,
    pub source: SourceGroup,
    pub checkpoints: Vec<CheckpointRecord>,
    pub run: RunGroup,
}

impl CaptureReceipt {
    pub fn compute_passed(&self) -> bool {
        if !self.run.inputs_stable {
            return false;
        }
        if !self.run.failures.is_empty() {
            return false;
        }
        if self.checkpoints.is_empty() {
            return false;
        }
        for boundary in &self.run.boundaries {
            if !boundary.failures.is_empty() || !boundary.pending_local_assets.is_empty() {
                return false;
            }
        }
        for cp in &self.checkpoints {
            for m in &cp.measurements {
                if !m.diagnostic && !m.passed {
                    return false;
                }
            }
        }
        true
    }

    pub fn write_to(&self, path: &Path) -> HarnessResult<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| HarnessError::json("serialize capture receipt", err))?;
        write_private_file(path, &bytes)
    }

    pub fn read_from(capture_name: &str, path: &Path) -> HarnessResult<Self> {
        let bytes = fs::read(path).map_err(|err| HarnessError::InvalidReceipt {
            capture: capture_name.to_owned(),
            reason: format!("cannot read {}: {err}", path.display()),
        })?;
        let receipt: Self =
            serde_json::from_slice(&bytes).map_err(|err| HarnessError::InvalidReceipt {
                capture: capture_name.to_owned(),
                reason: format!("invalid JSON: {err}"),
            })?;
        for cp in &receipt.checkpoints {
            validate_single_filename("checkpoint image_file", &cp.image_file).map_err(|_| {
                HarnessError::InvalidReceipt {
                    capture: capture_name.to_owned(),
                    reason: format!(
                        "checkpoint {:?} has unsafe image_file {:?}",
                        cp.name, cp.image_file
                    ),
                }
            })?;
        }
        Ok(receipt)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointComparisonResult {
    pub checkpoint: String,
    pub before_image: String,
    pub after_image: String,
    pub diff_image: Option<String>,
    pub dimensions_differ: bool,
    pub before_dimensions: (u32, u32),
    pub after_dimensions: (u32, u32),
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub added_pixels: u64,
    pub removed_pixels: u64,
    pub neutral_pixels: u64,
    pub changed_ratio: f64,
    pub changed_bbox: Option<PixelBBox>,
    pub before_measurements: Vec<MeasurementRecord>,
    pub after_measurements: Vec<MeasurementRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonResult {
    pub format_version: u32,
    pub scene: String,
    pub before_capture: String,
    pub after_capture: String,
    pub before_revision: String,
    pub after_revision: String,
    pub passed: bool,
    pub failures: Vec<String>,
    pub comparison_options: ComparisonOptions,
    pub diff_coloring: DiffColoringParams,
    pub checkpoints: Vec<CheckpointComparisonResult>,
}

impl ComparisonResult {
    pub fn write_to(&self, path: &Path) -> HarnessResult<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| HarnessError::json("serialize comparison result", err))?;
        write_private_file(path, &bytes)
    }
}

pub fn verify_compatible(before: &CaptureReceipt, after: &CaptureReceipt) -> HarnessResult<()> {
    let mut reasons = Vec::new();
    if before.format_version != after.format_version {
        reasons.push(format!(
            "format_version differs (before={}, after={})",
            before.format_version, after.format_version
        ));
    }
    if before.scene != after.scene {
        reasons.push(format!(
            "scene differs (before={:?}, after={:?})",
            before.scene, after.scene
        ));
    }
    let before_digest = sha256_json(&before.compatibility)?;
    let after_digest = sha256_json(&after.compatibility)?;
    if before_digest != after_digest {
        describe_compat_diffs(&before.compatibility, &after.compatibility, &mut reasons);
    }

    let before_names = collect_unique_checkpoint_names(&before.checkpoints, &before.capture_name)?;
    let after_names = collect_unique_checkpoint_names(&after.checkpoints, &after.capture_name)?;
    if before_names.is_empty() {
        reasons.push(format!(
            "before capture {:?} has zero checkpoints",
            before.capture_name
        ));
    }
    if after_names.is_empty() {
        reasons.push(format!(
            "after capture {:?} has zero checkpoints",
            after.capture_name
        ));
    }
    if before_names != after_names {
        let missing_in_after: Vec<&str> = before_names
            .difference(&after_names)
            .map(String::as_str)
            .collect();
        let extra_in_after: Vec<&str> = after_names
            .difference(&before_names)
            .map(String::as_str)
            .collect();
        if !missing_in_after.is_empty() {
            reasons.push(format!(
                "checkpoints missing in after capture: {}",
                missing_in_after.join(", ")
            ));
        }
        if !extra_in_after.is_empty() {
            reasons.push(format!(
                "extra checkpoints in after capture: {}",
                extra_in_after.join(", ")
            ));
        }
    }

    if reasons.is_empty() {
        Ok(())
    } else {
        Err(HarnessError::IncompatibleCaptures {
            before: before.capture_name.clone(),
            after: after.capture_name.clone(),
            reasons,
        })
    }
}

fn collect_unique_checkpoint_names(
    checkpoints: &[CheckpointRecord],
    capture_name: &str,
) -> HarnessResult<BTreeSet<String>> {
    let mut set = BTreeSet::new();
    for cp in checkpoints {
        if !set.insert(cp.name.clone()) {
            return Err(HarnessError::InvalidReceipt {
                capture: capture_name.to_owned(),
                reason: format!("duplicate checkpoint name {:?}", cp.name),
            });
        }
    }
    Ok(set)
}

fn describe_compat_diffs(
    before: &CompatibilityGroup,
    after: &CompatibilityGroup,
    reasons: &mut Vec<String>,
) {
    if before.scene_fingerprint != after.scene_fingerprint {
        reasons.push(String::from("scene_fingerprint differs"));
    }
    if before.harness_code_hash != after.harness_code_hash {
        reasons.push(String::from("harness_code_hash differs"));
    }
    if before.projection_version != after.projection_version {
        reasons.push(String::from("projection_version differs"));
    }
    if before.fixture_digests != after.fixture_digests {
        reasons.push(String::from("fixture_digests differ"));
    }
    if before.variants != after.variants {
        reasons.push(String::from("variants differ"));
    }
    if before.app_lock_hash != after.app_lock_hash {
        reasons.push(String::from("app_lock_hash differs"));
    }
    if before.harness_lock_hash != after.harness_lock_hash {
        reasons.push(String::from("harness_lock_hash differs"));
    }
    if before.env_lock_hash != after.env_lock_hash {
        reasons.push(String::from("env_lock_hash differs"));
    }
    if before.system != after.system {
        reasons.push(String::from("system differs"));
    }
    if before.engine_version != after.engine_version
        || before.engine_binary_hash != after.engine_binary_hash
    {
        reasons.push(String::from(
            "rendering engine version or binary hash differs",
        ));
    }
    if before.fontconfig_hash != after.fontconfig_hash
        || before.shipped_fonts_hash != after.shipped_fonts_hash
    {
        reasons.push(String::from("font configuration or shipped fonts differ"));
    }
    if before.fixed_settings != after.fixed_settings {
        reasons.push(String::from("fixed capture settings differ"));
    }
    if reasons.is_empty() {
        reasons.push(String::from("compatibility digest differs"));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFingerprints {
    pub harness_code_hash: String,
    pub scene_fingerprint: String,
    pub app_lock_hash: String,
    pub harness_lock_hash: String,
    pub env_lock_hash: String,
    pub working_tree_fingerprint: String,
    pub staged_diff_fingerprint: String,
}

pub fn fingerprint_inputs(
    env: &LauncherEnv,
    scene_rel_paths: &[&str],
    exported_src_dir: Option<&Path>,
) -> HarnessResult<InputFingerprints> {
    let harness_src_dir = env.repo_root.join("tools/visual-harness/src");
    let harness_code_hash = sha256_dir(&harness_src_dir)?;

    let mut scene_files = BTreeMap::<String, String>::new();
    for rel in scene_rel_paths {
        let full = env.repo_root.join(rel);
        let hash = sha256_file(&full)?;
        if scene_files.insert((*rel).to_owned(), hash).is_some() {
            return Err(HarnessError::fixture(format!(
                "duplicate scene source path {rel:?}"
            )));
        }
    }
    let scene_fingerprint = sha256_json(&scene_files)?;

    let harness_lock_hash = sha256_file(&env.repo_root.join("tools/visual-harness/Cargo.lock"))?;
    let (app_lock_hash, env_lock_hash, working_tree_fingerprint, staged_diff_fingerprint) =
        if let Some(src_dir) = exported_src_dir {
            (
                sha256_file(&src_dir.join("Cargo.lock"))?,
                sha256_file(&src_dir.join("flake.lock"))?,
                String::new(),
                String::new(),
            )
        } else {
            (
                sha256_file(&env.repo_root.join("Cargo.lock"))?,
                sha256_file(&env.flake_lock_path)?,
                fingerprint_working_tree_app_inputs(&env.repo_root)?,
                fingerprint_staged_app_diff(&env.repo_root)?,
            )
        };

    Ok(InputFingerprints {
        harness_code_hash,
        scene_fingerprint,
        app_lock_hash,
        harness_lock_hash,
        env_lock_hash,
        working_tree_fingerprint,
        staged_diff_fingerprint,
    })
}

fn fingerprint_working_tree_app_inputs(repo_root: &Path) -> HarnessResult<String> {
    let output = run_command_stdout(
        "git",
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "crates/web",
            "crates/contracts",
            "Cargo.toml",
            "Cargo.lock",
        ],
        repo_root,
    )?;
    let mut map = BTreeMap::<String, String>::new();
    for line in output.lines().filter(|line| !line.is_empty()) {
        let full = repo_root.join(line);
        let hash = if full.is_file() {
            sha256_file(&full)?
        } else {
            String::from("DELETED")
        };
        if map.insert(line.to_owned(), hash).is_some() {
            return Err(HarnessError::assertion(format!(
                "duplicate working tree path reported by git ls-files: {line}"
            )));
        }
    }
    sha256_json(&map)
}

fn fingerprint_staged_app_diff(repo_root: &Path) -> HarnessResult<String> {
    let output = std::process::Command::new("git")
        .args([
            "diff",
            "--cached",
            "--binary",
            "--",
            "crates/web",
            "crates/contracts",
            "Cargo.toml",
            "Cargo.lock",
        ])
        .current_dir(repo_root)
        .output()
        .map_err(|err| HarnessError::io("run git diff --cached", err))?;
    if !output.status.success() {
        return Err(HarnessError::CommandFailed {
            command: String::from("git diff --cached"),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(sha256_bytes(&output.stdout))
}
