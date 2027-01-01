// SPDX-License-Identifier: AGPL-3.0-only

use super::{
    BoardDraftRejection, DraftId, DraftSlug, DraftStatus, MAX_DRAFT_SLUG_CHARS, StoredDraftStatus,
    derive_effective_draft_status,
};

#[test]
fn draft_slug_normalizes_and_validates_kebab_case() -> Result<(), BoardDraftRejection> {
    assert_eq!(DraftSlug::parse("login-flow")?.as_str(), "login-flow");
    assert_eq!(
        DraftSlug::parse("  Login-Flow-2  ")?.as_str(),
        "login-flow-2"
    );
    assert_eq!(DraftSlug::parse("v1")?.as_str(), "v1");

    let max_len = "a".repeat(MAX_DRAFT_SLUG_CHARS);
    assert_eq!(DraftSlug::parse(&max_len)?.as_str(), max_len);

    assert_eq!(DraftSlug::parse(""), Err(BoardDraftRejection::SlugBlank));
    assert_eq!(DraftSlug::parse("   "), Err(BoardDraftRejection::SlugBlank));

    let too_long = "a".repeat(MAX_DRAFT_SLUG_CHARS + 1);
    assert_eq!(
        DraftSlug::parse(&too_long),
        Err(BoardDraftRejection::SlugTooLong)
    );

    for invalid in [
        "-leading",
        "trailing-",
        "double--dash",
        "has_underscore",
        "has space",
        "slash/path",
        "dot.name",
        "café",
    ] {
        assert_eq!(
            DraftSlug::parse(invalid),
            Err(BoardDraftRejection::SlugInvalid),
            "expected invalid slug for {invalid:?}"
        );
    }
    Ok(())
}

#[test]
fn derive_effective_draft_status_supersedes_only_waiting_drafts() {
    let newer = Some(DraftId::new(2));
    assert_eq!(
        derive_effective_draft_status(StoredDraftStatus::Waiting, None),
        DraftStatus::Waiting
    );
    assert_eq!(
        derive_effective_draft_status(StoredDraftStatus::Waiting, newer),
        DraftStatus::Superseded
    );
    assert_eq!(
        derive_effective_draft_status(StoredDraftStatus::Approved, newer),
        DraftStatus::Approved
    );
    assert_eq!(
        derive_effective_draft_status(StoredDraftStatus::Rejected, newer),
        DraftStatus::Rejected
    );
    assert_eq!(
        derive_effective_draft_status(StoredDraftStatus::Dismissed, newer),
        DraftStatus::Dismissed
    );
}
