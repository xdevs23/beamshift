// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::engine::general_purpose::STANDARD;
use base64::write::EncoderStringWriter;
use beamshift_agent_protocol::TurnAttachment;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_contracts::{SNIFF_HEADER_BYTES, is_model_inline_image, sniff_attachment_media_type};
use tokio::task;
use tracing::warn;

const WORKSPACE_ATTACHMENTS_DIR: &str = "attachments";
pub const MAX_INLINE_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedImageAttachment {
    pub media_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalImageAttachment {
    pub path: String,
    pub media_type: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedTurnAttachments {
    pub images: Vec<EncodedImageAttachment>,
    pub file_references: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedLocalTurnAttachments {
    pub images: Vec<LocalImageAttachment>,
    pub file_references: Vec<String>,
}

enum InlineImageRejection {
    OutsideAttachmentsDir,
    NotRegularOrMissing,
    NotSafeImage { sniffed: &'static str },
    Empty,
    Oversized,
    Confined(ConfinedPathError),
    Io(io::Error),
}

struct ValidatedInlineImage {
    file: std::fs::File,
    header: [u8; SNIFF_HEADER_BYTES],
    header_len: usize,
    sniffed: &'static str,
}

pub async fn prepare_turn_attachments(
    attachments_root: &Path,
    attachments: &[TurnAttachment],
    allow_inline_images: bool,
) -> PreparedTurnAttachments {
    let mut prepared = PreparedTurnAttachments::default();
    for attachment in attachments {
        if allow_inline_images && is_model_inline_image(&attachment.media_type) {
            let root_buf = attachments_root.to_path_buf();
            let raw_path = attachment.path.clone();
            match read_confined_inline_image(root_buf, raw_path).await {
                Ok(encoded) => {
                    prepared.images.push(encoded);
                    continue;
                }
                Err(rejection) => log_inline_image_rejection(attachment, &rejection),
            }
        }
        prepared
            .file_references
            .push(format_file_reference(attachment));
    }
    prepared
}

pub async fn prepare_turn_local_images(
    attachments_root: &Path,
    attachments: &[TurnAttachment],
) -> PreparedLocalTurnAttachments {
    let mut prepared = PreparedLocalTurnAttachments::default();
    for attachment in attachments {
        if is_model_inline_image(&attachment.media_type) {
            let root_buf = attachments_root.to_path_buf();
            let raw_path = attachment.path.clone();
            match validate_confined_local_image(root_buf, raw_path).await {
                Ok(local) => {
                    prepared.images.push(local);
                    continue;
                }
                Err(rejection) => log_inline_image_rejection(attachment, &rejection),
            }
        }
        prepared
            .file_references
            .push(format_file_reference(attachment));
    }
    prepared
}

fn log_inline_image_rejection(attachment: &TurnAttachment, rejection: &InlineImageRejection) {
    match rejection {
        InlineImageRejection::NotSafeImage { sniffed } => warn!(
            path = %attachment.path,
            display_name = %attachment.display_name,
            claimed = %attachment.media_type,
            sniffed,
            "image attachment magic bytes did not match a safe raster format; projecting path reference only"
        ),
        InlineImageRejection::Oversized => warn!(
            path = %attachment.path,
            display_name = %attachment.display_name,
            max_bytes = MAX_INLINE_IMAGE_BYTES,
            "image attachment exceeds inline size cap; projecting path reference only"
        ),
        InlineImageRejection::Confined(err) => warn!(
            path = %attachment.path,
            display_name = %attachment.display_name,
            error = %err,
            "image attachment failed workspace confinement check; projecting path reference only"
        ),
        InlineImageRejection::Io(err) => warn!(
            path = %attachment.path,
            display_name = %attachment.display_name,
            error = %err,
            "failed to read image attachment for multimodal prompt; projecting path reference only"
        ),
        InlineImageRejection::OutsideAttachmentsDir
        | InlineImageRejection::NotRegularOrMissing
        | InlineImageRejection::Empty => {
            let reason = match rejection {
                InlineImageRejection::OutsideAttachmentsDir => {
                    "image attachment path is outside workspace attachments directory; projecting path reference only"
                }
                InlineImageRejection::NotRegularOrMissing => {
                    "image attachment is missing, a symlink, or not a regular file; projecting path reference only"
                }
                _ => "image attachment was empty; projecting path reference only",
            };
            warn!(path = %attachment.path, display_name = %attachment.display_name, "{reason}");
        }
    }
}

#[must_use]
pub fn compose_turn_text(prompt: &str, prepared: &PreparedTurnAttachments) -> String {
    compose_turn_text_from_references(prompt, &prepared.file_references)
}

#[must_use]
pub fn compose_turn_text_from_references(prompt: &str, file_references: &[String]) -> String {
    if file_references.is_empty() {
        return prompt.to_owned();
    }
    let header = format!(
        "Attached files available in your workspace:\n{}",
        file_references.join("\n")
    );
    if prompt.trim().is_empty() {
        header
    } else {
        format!("{header}\n\n{prompt}")
    }
}

fn format_file_reference(attachment: &TurnAttachment) -> String {
    format!(
        "- {} ({}, {} bytes): {}",
        attachment.display_name, attachment.media_type, attachment.size_bytes, attachment.path
    )
}

fn extract_attachment_file_name(attachments_root: &Path, raw_path: &str) -> Option<OsString> {
    let candidate = Path::new(raw_path);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(attachments_root).ok()?
    } else {
        candidate
    };
    let mut components = relative.components();
    let Some(Component::Normal(dir_name)) = components.next() else {
        return None;
    };
    if dir_name != OsStr::new(WORKSPACE_ATTACHMENTS_DIR) {
        return None;
    }
    let Some(Component::Normal(file_name)) = components.next() else {
        return None;
    };
    if components.next().is_some() {
        return None;
    }
    let text = file_name.to_str()?;
    if text.is_empty()
        || text == "."
        || text == ".."
        || text.contains('/')
        || text.contains('\\')
        || text.contains('\0')
    {
        return None;
    }
    Some(file_name.to_os_string())
}

async fn read_confined_inline_image(
    attachments_root: PathBuf,
    raw_path: String,
) -> Result<EncodedImageAttachment, InlineImageRejection> {
    let Some(file_name) = extract_attachment_file_name(&attachments_root, &raw_path) else {
        return Err(InlineImageRejection::OutsideAttachmentsDir);
    };
    match task::spawn_blocking(move || {
        read_confined_inline_image_sync(&attachments_root, &file_name)
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => Err(InlineImageRejection::Io(io::Error::other(err))),
    }
}

async fn validate_confined_local_image(
    attachments_root: PathBuf,
    raw_path: String,
) -> Result<LocalImageAttachment, InlineImageRejection> {
    let Some(file_name) = extract_attachment_file_name(&attachments_root, &raw_path) else {
        return Err(InlineImageRejection::OutsideAttachmentsDir);
    };
    match task::spawn_blocking(move || {
        let validated = open_validated_inline_image_sync(&attachments_root, &file_name)?;
        let resolved_path = attachments_root
            .join(WORKSPACE_ATTACHMENTS_DIR)
            .join(&file_name)
            .to_string_lossy()
            .into_owned();
        Ok(LocalImageAttachment {
            path: resolved_path,
            media_type: validated.sniffed.to_owned(),
        })
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => Err(InlineImageRejection::Io(io::Error::other(err))),
    }
}

fn open_validated_inline_image_sync(
    attachments_root: &Path,
    file_name: &OsStr,
) -> Result<ValidatedInlineImage, InlineImageRejection> {
    let workspace = match ConfinedDir::open_nofollow(attachments_root) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Err(InlineImageRejection::NotRegularOrMissing),
        Err(err) => return Err(InlineImageRejection::Confined(err)),
    };
    let attachments_dir =
        match workspace.open_subdir_nofollow(OsStr::new(WORKSPACE_ATTACHMENTS_DIR)) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => {
                return Err(InlineImageRejection::NotRegularOrMissing);
            }
            Err(err) => return Err(InlineImageRejection::Confined(err)),
        };
    let mut file = match attachments_dir.open_regular_file_nofollow(file_name) {
        Ok(Some(file)) => file,
        Ok(None) => return Err(InlineImageRejection::NotRegularOrMissing),
        Err(err) => return Err(InlineImageRejection::Io(err)),
    };
    let file_len = file.metadata().map_err(InlineImageRejection::Io)?.len();
    if file_len == 0 {
        return Err(InlineImageRejection::Empty);
    }
    if file_len > MAX_INLINE_IMAGE_BYTES {
        return Err(InlineImageRejection::Oversized);
    }

    let mut header = [0_u8; SNIFF_HEADER_BYTES];
    let mut header_len = 0_usize;
    while header_len < header.len() {
        match file.read(&mut header[header_len..]) {
            Ok(0) => break,
            Ok(read_now) => header_len += read_now,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(InlineImageRejection::Io(err)),
        }
    }
    if header_len == 0 {
        return Err(InlineImageRejection::Empty);
    }

    let name_str = file_name.to_str().unwrap_or("");
    let sniffed = sniff_attachment_media_type(name_str, &header[..header_len]);
    if !is_model_inline_image(sniffed) {
        return Err(InlineImageRejection::NotSafeImage { sniffed });
    }

    Ok(ValidatedInlineImage {
        file,
        header,
        header_len,
        sniffed,
    })
}

fn read_confined_inline_image_sync(
    attachments_root: &Path,
    file_name: &OsStr,
) -> Result<EncodedImageAttachment, InlineImageRejection> {
    let mut validated = open_validated_inline_image_sync(attachments_root, file_name)?;
    let mut encoder = EncoderStringWriter::new(&STANDARD);
    encoder
        .write_all(&validated.header[..validated.header_len])
        .map_err(InlineImageRejection::Io)?;
    let header_u64 = u64::try_from(validated.header_len).unwrap_or(MAX_INLINE_IMAGE_BYTES);
    let remaining_cap = MAX_INLINE_IMAGE_BYTES.saturating_sub(header_u64);
    let mut bounded = Read::by_ref(&mut validated.file).take(remaining_cap);
    let copied = io::copy(&mut bounded, &mut encoder).map_err(InlineImageRejection::Io)?;
    debug_assert!(copied <= remaining_cap);
    let mut overflow_probe = [0_u8; 1];
    loop {
        match validated.file.read(&mut overflow_probe) {
            Ok(0) => break,
            Ok(_) => return Err(InlineImageRejection::Oversized),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(InlineImageRejection::Io(err)),
        }
    }

    Ok(EncodedImageAttachment {
        media_type: validated.sniffed.to_owned(),
        data_base64: encoder.into_inner(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use beamshift_agent_protocol::TurnAttachment;
    use uuid::Uuid;

    use super::{
        MAX_INLINE_IMAGE_BYTES, compose_turn_text, compose_turn_text_from_references,
        prepare_turn_attachments, prepare_turn_local_images,
    };

    struct AttachmentTestWorkspace {
        cwd: PathBuf,
        png_att: TurnAttachment,
        avif_att: TurnAttachment,
        spoofed_avif_att: TurnAttachment,
        pdf_att: TurnAttachment,
        symlink_att: TurnAttachment,
        huge_att: TurnAttachment,
        missing_att: TurnAttachment,
        svg_att: TurnAttachment,
        spoofed_att: TurnAttachment,
        outside_att: TurnAttachment,
    }

    impl AttachmentTestWorkspace {
        fn create(label: &str) -> Result<Self, std::io::Error> {
            let cwd = std::env::temp_dir().join(format!("beamshift-{label}-{}", Uuid::new_v4()));
            let att_dir = cwd.join("attachments");
            fs::create_dir_all(&att_dir)?;

            let png_bytes = b"\x89PNG\r\n\x1a\npayload".to_vec();
            let png_path = att_dir.join("shot.png");
            fs::write(&png_path, &png_bytes)?;
            let avif_bytes = b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00mif1avif";
            let avif_path = att_dir.join("hero.avif");
            fs::write(&avif_path, avif_bytes)?;
            let spoofed_avif_path = att_dir.join("spoofed-avif.png");
            fs::write(&spoofed_avif_path, avif_bytes)?;
            let pdf_path = att_dir.join("spec.pdf");
            fs::write(&pdf_path, b"%PDF-1.7\n")?;
            let svg_path = att_dir.join("vector.svg");
            fs::write(&svg_path, b"\x3csvg\x3e\x3c/svg\x3e")?;
            let spoofed_path = att_dir.join("spoofed.png");
            fs::write(&spoofed_path, b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e")?;
            let link_path = att_dir.join("link.png");
            symlink(&png_path, &link_path)?;
            let outside_path = cwd.join("outside.png");
            fs::write(&outside_path, &png_bytes)?;
            let huge_path = att_dir.join("huge.png");
            let mut huge_file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&huge_path)?;
            huge_file.write_all(&png_bytes)?;
            huge_file.set_len(MAX_INLINE_IMAGE_BYTES + 1)?;
            drop(huge_file);

            let png_len = u64::try_from(png_bytes.len()).unwrap_or(0);
            let avif_len = u64::try_from(avif_bytes.len()).unwrap_or(0);
            Ok(Self {
                png_att: make_att(&png_path, "shot.png", "image/png", png_len),
                avif_att: make_att(&avif_path, "hero.avif", "image/avif", avif_len),
                spoofed_avif_att: make_att(
                    &spoofed_avif_path,
                    "spoofed-avif.png",
                    "image/png",
                    avif_len,
                ),
                pdf_att: make_att(&pdf_path, "spec.pdf", "application/pdf", 9),
                symlink_att: make_att(&link_path, "link.png", "image/png", png_len),
                huge_att: make_att(
                    &huge_path,
                    "huge.png",
                    "image/png",
                    MAX_INLINE_IMAGE_BYTES + 1,
                ),
                missing_att: make_att(&att_dir.join("missing.png"), "missing.png", "image/png", 10),
                svg_att: make_att(&svg_path, "vector.svg", "image/svg+xml", 11),
                spoofed_att: make_att(&spoofed_path, "spoofed.png", "image/png", 27),
                outside_att: make_att(&outside_path, "outside.png", "image/png", png_len),
                cwd,
            })
        }
    }

    impl Drop for AttachmentTestWorkspace {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.cwd)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.cwd.display());
            }
        }
    }

    fn make_att(
        path: &std::path::Path,
        display_name: &str,
        media_type: &str,
        size_bytes: u64,
    ) -> TurnAttachment {
        TurnAttachment {
            path: path.to_string_lossy().into_owned(),
            display_name: display_name.to_owned(),
            media_type: media_type.to_owned(),
            size_bytes,
        }
    }

    #[tokio::test]
    async fn prepares_inline_images_only_for_verified_confined_rasters_and_omits_inlined_headers()
    -> Result<(), std::io::Error> {
        let ws = AttachmentTestWorkspace::create("harness-att")?;

        let prepared_img =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), true).await;
        assert_eq!(prepared_img.images.len(), 1);
        assert_eq!(prepared_img.images[0].media_type, "image/png");
        assert!(prepared_img.file_references.is_empty());
        assert_eq!(compose_turn_text("", &prepared_img), "");
        assert_eq!(
            compose_turn_text("Describe this", &prepared_img),
            "Describe this"
        );

        let prepared_disabled =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), false).await;
        assert!(prepared_disabled.images.is_empty());
        assert_eq!(prepared_disabled.file_references.len(), 1);

        let mixed = vec![
            ws.png_att.clone(),
            ws.avif_att.clone(),
            ws.spoofed_avif_att.clone(),
            ws.pdf_att.clone(),
            ws.missing_att.clone(),
            ws.svg_att.clone(),
            ws.spoofed_att.clone(),
            ws.symlink_att.clone(),
            ws.outside_att.clone(),
            ws.huge_att.clone(),
        ];
        let prepared = prepare_turn_attachments(&ws.cwd, &mixed, true).await;
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(prepared.images[0].media_type, "image/png");
        assert!(!prepared.images[0].data_base64.is_empty());
        assert_eq!(prepared.file_references.len(), 9);

        let text = compose_turn_text("Look at these", &prepared);
        assert!(!text.contains("shot.png"));
        for expected in [
            "hero.avif",
            "spoofed-avif.png",
            "spec.pdf",
            "missing.png",
            "vector.svg",
            "spoofed.png",
            "link.png",
            "outside.png",
            "huge.png",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
        assert!(text.ends_with("\n\nLook at these"));

        let local = prepare_turn_local_images(&ws.cwd, &mixed).await;
        assert_eq!(local.images.len(), 1);
        assert_eq!(local.images[0].media_type, "image/png");
        assert_eq!(local.images[0].path, ws.png_att.path);
        assert_eq!(local.file_references.len(), 9);
        assert_eq!(
            compose_turn_text_from_references("Look at these", &local.file_references),
            text
        );
        Ok(())
    }

    #[tokio::test]
    async fn confines_inline_images_to_separate_attachments_root_and_rejects_project_cwd_files()
    -> Result<(), std::io::Error> {
        let root = std::env::temp_dir().join(format!("beamshift-separate-root-{}", Uuid::new_v4()));
        let project_cwd = root.join("project-checkout");
        let project_att_dir = project_cwd.join("attachments");
        let workspace_root = root.join("manager-workspace");
        let workspace_att_dir = workspace_root.join("attachments");
        fs::create_dir_all(&project_att_dir)?;
        fs::create_dir_all(&workspace_att_dir)?;

        let png_bytes = b"\x89PNG\r\n\x1a\nworkspace-img";
        let png_len = u64::try_from(png_bytes.len()).unwrap_or(0);
        let workspace_img_path = workspace_att_dir.join("uploaded.png");
        fs::write(&workspace_img_path, png_bytes)?;
        let cwd_att_img_path = project_att_dir.join("in-project-attachments.png");
        fs::write(&cwd_att_img_path, png_bytes)?;
        let cwd_img_path = project_cwd.join("in-project-root.png");
        fs::write(&cwd_img_path, png_bytes)?;

        let workspace_att = make_att(&workspace_img_path, "uploaded.png", "image/png", png_len);
        let cwd_att = make_att(
            &cwd_att_img_path,
            "in-project-attachments.png",
            "image/png",
            png_len,
        );
        let cwd_root_att = make_att(&cwd_img_path, "in-project-root.png", "image/png", png_len);
        let attachments = [workspace_att.clone(), cwd_att, cwd_root_att];

        let prepared = prepare_turn_attachments(&workspace_root, &attachments, true).await;
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(prepared.images[0].media_type, "image/png");
        assert_eq!(prepared.file_references.len(), 2);
        let text = compose_turn_text("Inspect", &prepared);
        assert!(!text.contains("uploaded.png"));
        assert!(text.contains("in-project-attachments.png"));
        assert!(text.contains("in-project-root.png"));

        let local = prepare_turn_local_images(&workspace_root, &attachments).await;
        assert_eq!(local.images.len(), 1);
        assert_eq!(local.images[0].path, workspace_att.path);
        assert_eq!(local.images[0].media_type, "image/png");
        assert_eq!(local.file_references.len(), 2);

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
