// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillDelivery {
    Auto,
    OnDemand,
}

impl SkillDelivery {
    pub const ALL: &[Self] = &[Self::Auto, Self::OnDemand];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::OnDemand => "on_demand",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|item| item.as_str() == raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillTier {
    Universal,
    CodingCore,
    Scoped,
    Language,
}

impl SkillTier {
    pub const ALL: &[Self] = &[
        Self::Universal,
        Self::CodingCore,
        Self::Scoped,
        Self::Language,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Universal => "universal",
            Self::CodingCore => "coding_core",
            Self::Scoped => "scoped",
            Self::Language => "language",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|item| item.as_str() == raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillRole {
    Coding,
    Implementer,
    LowLevelEngineering,
    QuickMechanical,
    Security,
    Designer,
    Copywriter,
    Reviewer,
    ProjectManager,
    Scratch,
}

impl SkillRole {
    pub const ALL: &[Self] = &[
        Self::Coding,
        Self::Implementer,
        Self::LowLevelEngineering,
        Self::QuickMechanical,
        Self::Security,
        Self::Designer,
        Self::Copywriter,
        Self::Reviewer,
        Self::ProjectManager,
        Self::Scratch,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Implementer => "implementer",
            Self::LowLevelEngineering => "low_level_engineering",
            Self::QuickMechanical => "quick_mechanical",
            Self::Security => "security",
            Self::Designer => "designer",
            Self::Copywriter => "copywriter",
            Self::Reviewer => "reviewer",
            Self::ProjectManager => "project_manager",
            Self::Scratch => "scratch",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|item| item.as_str() == raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillAction {
    StoringData,
    SecurityAndPrivacy,
    WritingTests,
    ChangingTheBuild,
    DesignUi,
    DesignDrafts,
    Copywriting,
}

impl SkillAction {
    pub const ALL: &[Self] = &[
        Self::StoringData,
        Self::SecurityAndPrivacy,
        Self::WritingTests,
        Self::ChangingTheBuild,
        Self::DesignUi,
        Self::DesignDrafts,
        Self::Copywriting,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StoringData => "storing_data",
            Self::SecurityAndPrivacy => "security_and_privacy",
            Self::WritingTests => "writing_tests",
            Self::ChangingTheBuild => "changing_the_build",
            Self::DesignUi => "design_ui",
            Self::DesignDrafts => "design_drafts",
            Self::Copywriting => "copywriting",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|item| item.as_str() == raw)
    }
}
