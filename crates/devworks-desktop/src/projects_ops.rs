//! The requests of All projects and Repositories. Their frames are the shared `projects.*`,
//! `repositories.*`, `settings.*` and `git.*` builders in [`crate::ops`].
use crate::backend::screen_slot;
use devworks_core::settings::catalog::{ANTIGRAVITY_DELEGATION_KEY, CLAUDE_CODE_DELEGATION_KEY};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DelegationProvider {
    Antigravity,
    ClaudeCode,
}

impl DelegationProvider {
    pub const ALL: [Self; 2] = [Self::Antigravity, Self::ClaudeCode];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::ClaudeCode => "Claude Code",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Antigravity => ANTIGRAVITY_DELEGATION_KEY,
            Self::ClaudeCode => CLAUDE_CODE_DELEGATION_KEY,
        }
    }

    pub fn availability_slot(self, project: String) -> ProjectsSlot {
        match self {
            Self::Antigravity => ProjectsSlot::AntigravityDelegationAvailability(project),
            Self::ClaudeCode => ProjectsSlot::ClaudeDelegationAvailability(project),
        }
    }
}

/// The All projects and Repositories requests the screen waits for. The names are persisted
/// (see [`crate::backend::Slot`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ProjectsSlot {
    /// Active and archived projects, the navigation selector's list.
    ProjectsList,
    /// Deleted projects (their tombstones).
    DeletedProjects,
    /// Every registered repository.
    RepositoriesList,
    /// The repositories of one project.
    ProjectRepositories(String),
    ProjectCreate,
    /// An edit, membership or lifecycle command of one project (one at a time per project).
    ProjectCommand(String),
    /// A project's repository base directory setting (read, health, save).
    ProjectSettings(String),
    ProjectSettingsHealth(String),
    ProjectSettingsSave(String),
    AntigravityDelegationAvailability(String),
    ClaudeDelegationAvailability(String),
    /// A repository's delivery settings in one project (project ID, repository ID): the read,
    /// and the save.
    RepositoryDelivery(String, String),
    RepositoryDeliverySave(String, String),
    /// A repository's README (`true`) or summary text.
    RepositoryText(String, bool),
    /// The artifact content of a repository's README (`true`) or summary.
    RepositoryContent(String, bool),
    RemoveIndex(String),
    /// What deleting a repository's folder removes, and the confirmed deletion (repository ID).
    RepositoryDeletionPreview(String),
    RepositoryDeletion(String),
    /// A repository's source control state (repository ID).
    GitInspect(String),
    GithubStatus(String),
    GithubSync(String),
    /// A patch between two commits of a repository, and its artifact text.
    GitDiff(String),
    GitDiffContent(String),
}
screen_slot!(ProjectsSlot, Projects);
