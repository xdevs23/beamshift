// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::CreateProjectRequest;

use crate::project_display::{derive_repo_name, looks_like_git_url};
use crate::styles::FIELD;

pub const PROJECT_INPUT_CLS: &str = "w-full h-[38px] max-sm:h-11 px-3 rounded-[7px] border-0 font-medium disabled:text-text-muted aria-[invalid=true]:shadow-[inset_0_0_0_1px_var(--danger-text)]";

#[must_use]
pub fn project_field_class() -> String {
    format!("{FIELD} {PROJECT_INPUT_CLS}")
}

#[must_use]
pub fn project_mono_field_class() -> String {
    format!("{FIELD} {PROJECT_INPUT_CLS} font-mono [font-variant-ligatures:none]")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CreateSourceMode {
    #[default]
    NewGit,
    CloneGit,
    Local,
}

impl CreateSourceMode {
    pub const ALL: [Self; 3] = [Self::NewGit, Self::CloneGit, Self::Local];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NewGit => "New Git repo",
            Self::CloneGit => "Clone URL",
            Self::Local => "Local folder",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectCreateDraft {
    pub source_mode: CreateSourceMode,
    pub git_name: String,
    pub default_branch: String,
    pub clone_url: String,
    pub clone_name: String,
    pub clone_name_touched: bool,
    pub local_name: String,
    pub local_path: String,
}

impl ProjectCreateDraft {
    pub fn set_clone_url(&mut self, url: String) {
        if !self.clone_name_touched {
            self.clone_name = derive_repo_name(&url);
        }
        self.clone_url = url;
    }

    pub fn set_clone_name(&mut self, value: String) {
        let touched = !value.trim().is_empty();
        self.clone_name_touched = touched;
        self.clone_name = if touched {
            value
        } else {
            derive_repo_name(&self.clone_url)
        };
    }

    #[must_use]
    pub fn is_new_git_valid(&self) -> bool {
        !self.git_name.trim().is_empty()
    }

    #[must_use]
    pub fn is_clone_git_valid(&self) -> bool {
        looks_like_git_url(&self.clone_url) && !self.clone_name.trim().is_empty()
    }

    #[must_use]
    pub fn is_local_valid(&self) -> bool {
        !self.local_name.trim().is_empty() && !self.local_path.trim().is_empty()
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self.source_mode {
            CreateSourceMode::NewGit => self.is_new_git_valid(),
            CreateSourceMode::CloneGit => self.is_clone_git_valid(),
            CreateSourceMode::Local => self.is_local_valid(),
        }
    }

    pub fn build_new_git_request(&self) -> Result<CreateProjectRequest, &'static str> {
        let name = self.git_name.trim().to_owned();
        if name.is_empty() {
            return Err("Enter a project name.");
        }
        let branch = self.default_branch.trim();
        let default_branch = (!branch.is_empty()).then(|| branch.to_owned());
        Ok(CreateProjectRequest::InitGit {
            name,
            default_branch,
            on_conflict: None,
        })
    }

    pub fn build_clone_git_request(&self) -> Result<CreateProjectRequest, &'static str> {
        let remote_url = self.clone_url.trim().to_owned();
        if !looks_like_git_url(&remote_url) {
            return Err("Enter a valid HTTPS, SSH, or git@ remote URL.");
        }
        let name = self.clone_name.trim().to_owned();
        if name.is_empty() {
            return Err("Enter a project name.");
        }
        Ok(CreateProjectRequest::CloneGit {
            name,
            remote_url,
            on_conflict: None,
        })
    }

    pub fn build_local_request(&self) -> Result<CreateProjectRequest, &'static str> {
        let name = self.local_name.trim().to_owned();
        if name.is_empty() {
            return Err("Enter a project name.");
        }
        let root_path = self.local_path.trim().to_owned();
        if root_path.is_empty() {
            return Err("Enter a local directory path.");
        }
        Ok(CreateProjectRequest::Local {
            name,
            root_path,
            on_conflict: None,
        })
    }

    pub fn build_request(&self) -> Result<CreateProjectRequest, &'static str> {
        match self.source_mode {
            CreateSourceMode::NewGit => self.build_new_git_request(),
            CreateSourceMode::CloneGit => self.build_clone_git_request(),
            CreateSourceMode::Local => self.build_local_request(),
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::CreateProjectRequest;

    use super::{CreateSourceMode, ProjectCreateDraft};

    #[test]
    fn clone_url_auto_fills_and_re_derives_name_until_touched() {
        let mut draft = ProjectCreateDraft {
            source_mode: CreateSourceMode::CloneGit,
            ..ProjectCreateDraft::default()
        };
        draft.set_clone_url(String::from("https://example.com/org/ledger-sync.git"));
        assert_eq!(draft.clone_name, "ledger-sync");
        assert!(!draft.clone_name_touched);
        assert!(draft.is_valid());

        draft.set_clone_name(String::from("custom-repo"));
        assert!(draft.clone_name_touched);
        draft.set_clone_url(String::from("https://example.com/org/other-repo.git"));
        assert_eq!(draft.clone_name, "custom-repo");

        draft.set_clone_name(String::from("   "));
        assert!(!draft.clone_name_touched);
        assert_eq!(draft.clone_name, "other-repo");
    }

    #[test]
    fn build_request_validates_all_source_modes() {
        let mut draft = ProjectCreateDraft::default();
        assert!(draft.build_request().is_err());

        draft.git_name = String::from("  alpha  ");
        draft.default_branch = String::from("  trunk ");
        assert_eq!(
            draft.build_request(),
            Ok(CreateProjectRequest::InitGit {
                name: String::from("alpha"),
                default_branch: Some(String::from("trunk")),
                on_conflict: None,
            })
        );

        draft.source_mode = CreateSourceMode::CloneGit;
        draft.set_clone_url(String::from("not-a-url"));
        assert!(draft.build_request().is_err());
        draft.set_clone_url(String::from("git@example.com:team/app.git"));
        assert_eq!(
            draft.build_request(),
            Ok(CreateProjectRequest::CloneGit {
                name: String::from("app"),
                remote_url: String::from("git@example.com:team/app.git"),
                on_conflict: None,
            })
        );

        draft.source_mode = CreateSourceMode::Local;
        assert!(draft.build_request().is_err());
        draft.local_name = String::from("local-app");
        draft.local_path = String::from("/srv/local-app");
        assert_eq!(
            draft.build_request(),
            Ok(CreateProjectRequest::Local {
                name: String::from("local-app"),
                root_path: String::from("/srv/local-app"),
                on_conflict: None,
            })
        );
    }
}
