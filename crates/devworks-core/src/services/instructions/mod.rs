//! Skills and role instructions (DW-034): `skills.*` (SkillService) and `roles.*`
//! (InstructionService) share one owner, registered through
//! [`crate::services::UseCases::with_instructions`], so the native UI, agent tools, packages and
//! MCP reach the same rules through the gateway.
//!
//! # Model
//!
//! An instruction item is one skill or role in one scope. Its revisions are immutable and their
//! contents are managed artifacts; only an `Approved` revision can be the item's active
//! revision, which is what agents adopt at their next safe step. Revisions are approved by
//!
//! * a person's confirmation of a skill folder change observed on disk (shared
//!   `~/.agents/skills`, or a harness skill edited on disk, or a skill folder seen for the first
//!   time). The host [`sync`] records the change as a draft awaiting confirmation, because it
//!   cannot tell who wrote it; the previous revision stays active until a person activates the
//!   new one with `skills.rollback`. Agent commands are refused writes into both skill folders
//!   ([`crate::authority::destructive::ProtectedRoots::with_skill_roots`]);
//! * observation of the effective role setting, recorded approved by the host [`sync`];
//! * a human save (`skills.draft` / `roles.draft` by a human principal), effective at once;
//! * a human decision over an agent proposal: `skills.propose` stages a saved
//!   `skills.rollback` request (activation of the exact proposed revision) through the shared
//!   approvals path; only after the exact human approval can the replayed request activate it.
//!
//! `skills.rollback` / `roles.rollback` are the one activation command. They are
//! approval-required for every non-human principal ([`crate::authority::policy`]), and a
//! non-human activation must name the approved proposal bound to its target revision.
//!
//! # Files
//!
//! Shared skills are read in place and never written: an approved agent improvement to a
//! shared skill becomes a same-name harness override, which takes precedence. Harness skills
//! live in the managed skill root; their approved revisions are materialized there after the
//! deciding unit of work commits, and [`sync`] repairs an interrupted materialization. Skill
//! resources (documents, scripts, assets) resolve relative to their owning skill directory;
//! scripts gain no authority from being part of a skill.
//!
//! # Project skills
//!
//! A skill can be scoped to one project (`scope: Project`). It is a harness skill whose files
//! live in that project's own store, `<data-root>/project-skills/<project-id>`, never in a
//! repository (whose content anyone with write access controls) and never in the workspace skill
//! folder. Agent commands are refused writes there like in the other skill folders. The same
//! rules apply as for workspace harness skills: a person's save is effective at once, an agent's
//! draft needs the exact human approval, and a folder first seen or changed on disk is a pending
//! revision until a person confirms it with `skills.rollback`. Only agents working in the project
//! (its own invocation project, else its session's) are offered it ([`effective_skills_in`]); an
//! invocation with no project, other than a person's, reaches no project's skills, and it is not
//! found from any other project.
//!
//! Override rule: for one name, the most specific skill is in effect: a project skill over a
//! workspace harness skill over a shared skill. Within that project the shadowed skill shows as
//! overridden, and an agent's proposal of a project skill says which workspace skill it would
//! shadow. `skills.set_enabled` works on a project skill unchanged. The project's rows and its
//! skill folder go with the project's purge (a purge owner of its own); sync never deletes a
//! project's folder and reports folders of unknown or deleted projects instead.
//!
//! Role revisions keep the `roles.<role>.instructions` setting as their single effective source:
//! activation writes the setting in the same unit of work, and a setting saved elsewhere is
//! observed as a new approved revision.
pub mod adoption;
mod approval;
mod commands;
pub(crate) mod package_suites;
mod queries;
pub(crate) use queries::{Standing, skill_items_considering};
pub mod scan;
pub mod scoped;
pub mod suite;
mod suite_ops;
mod sync;

pub use adoption::{
    EffectiveSkill, EffectiveSkills, SkillConflict, effective_skills, effective_skills_in,
};
pub use sync::SyncReport;

pub(crate) fn skill_name_key(name: &str) -> String {
    name.to_lowercase()
}

use crate::context::{InvocationContext, PrincipalKind};
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::operations::{OperationInput, roles as role_ops, skills as skill_ops};
use crate::ports::indexing::SourceTree;
use crate::ports::skill_files::SkillFiles;
use crate::ports::storage::{
    ApplicationStore, ConfigScope, InstructionKind, InstructionOrigin, InstructionRevisionState,
    ReadSnapshot, StorageError, StoredInstructionItem, StoredInstructionRevision, WriteTransaction,
};
use crate::ports::{
    CommandHandler, Decided, HandlerFailure, IdKind, IdSource, Preparation, Prepared, QueryAnswer,
    QueryHandler,
};
use crate::protocol::data::DataScope;
use crate::protocol::provider::ArtifactRef;
use crate::protocol::records::{
    ApprovalState, InstructionRecord, InstructionState, RegisteredPath,
};
use crate::protocol::support::{BoundedList, RelativePath};
use crate::protocol::{CorrelationId, DomainErrorCode, DomainFault, Id, ProjectId};
use crate::services::artifacts::ArtifactService;
use crate::services::kernel::{Failure, Refusal, decided, label, not_found, query_fault, rev};
use crate::services::settings::PrincipalRoles;
use crate::settings::catalog::AgentRole;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The twenty operations this owner is registered for.
pub const OPERATIONS: [&str; 20] = [
    "skills.discover",
    "skills.read",
    "skills.resources",
    "skills.draft",
    "skills.propose",
    "skills.history",
    "skills.rollback",
    "skills.set_enabled",
    "roles.read",
    "roles.draft",
    "roles.propose",
    "roles.history",
    "roles.rollback",
    "evals.suites",
    "evals.suite",
    "evals.suite_history",
    "evals.draft_suite",
    "evals.propose_suite",
    "evals.activate_suite",
    "evals.accept_exception",
];

/// Registered root of the user-owned shared skills (`~/.agents/skills`).
pub const SHARED_ROOT_ID: &str = "skills-shared";
/// Registered root of the harness-owned skills (`<data-root>/skills`).
pub const HARNESS_ROOT_ID: &str = "skills-harness";
/// History aggregate of an instruction item (`aggregate_id` = item ID).
pub const AGGREGATE: &str = "instruction";
/// Maximum instruction text a draft may carry.
pub const MAX_TEXT_BYTES: u64 = scan::MAX_INSTRUCTION_BYTES;
/// Origin kind of a revision captured from a skill folder on disk.
pub(crate) const OBSERVED_ORIGIN: &str = "Observed";

/// A skill folder change observed on disk that no person has confirmed yet: a human
/// reviews its proposal before the approval worker activates it.
pub(crate) fn awaiting_confirmation(revision: &StoredInstructionRevision) -> bool {
    revision.state == InstructionRevisionState::Draft && revision.origin["kind"] == OBSERVED_ORIGIN
}

/// Where file-backed skills are found.
#[derive(Clone, Debug)]
pub struct SkillRoots {
    /// `~/.agents/skills`, when a home directory is known.
    pub shared: Option<PathBuf>,
    /// `<data-root>/skills`.
    pub harness: PathBuf,
}

/// Where file-backed eval suites are found and the harness suite folder's file access.
#[derive(Clone)]
pub struct SuiteFolders {
    /// The managed harness suite root (`<data-root>/evals`).
    pub files: Arc<dyn SkillFiles>,
    /// `shared`: `~/.agents/evals`, read in place; `harness`: `<data-root>/evals`.
    pub roots: SkillRoots,
}

/// The skill, role instruction and eval suite owner.
pub struct InstructionService {
    pub(crate) store: Arc<dyn ApplicationStore>,
    pub(crate) artifacts: Arc<ArtifactService>,
    pub(crate) source: Arc<dyn SourceTree>,
    pub(crate) files: Arc<dyn SkillFiles>,
    pub(crate) roots: SkillRoots,
    /// Eval suite folders; `None` when the host keeps no suites.
    pub(crate) suites: Option<SuiteFolders>,
    pub(crate) packages: Option<Arc<crate::services::packages::PackageService>>,
    pub(crate) ids: Arc<dyn IdSource>,
    pub(crate) roles: Arc<dyn PrincipalRoles>,
    pub(crate) clock: Arc<dyn crate::ports::Clock>,
    /// One host sync at a time (observation is idempotent, but serializing avoids racing
    /// duplicate captures of one change).
    pub(crate) sync_lock: Mutex<package_suites::PackageSync>,
}

/// The host's skill directories and their file access.
#[derive(Clone)]
pub struct SkillAccess {
    pub source: Arc<dyn SourceTree>,
    pub files: Arc<dyn SkillFiles>,
    pub roots: SkillRoots,
    /// The eval suite folders (`None`: the host keeps no suites).
    pub suites: Option<SuiteFolders>,
}

impl InstructionService {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        access: SkillAccess,
        ids: Arc<dyn IdSource>,
        roles: Arc<dyn PrincipalRoles>,
        clock: Arc<dyn crate::ports::Clock>,
    ) -> Self {
        Self {
            store,
            artifacts,
            source: access.source,
            files: access.files,
            roots: access.roots,
            suites: access.suites,
            packages: None,
            ids,
            roles,
            clock,
            sync_lock: Mutex::default(),
        }
    }
    /// The skill files of a scope: the workspace folder, or a project's own store (`None`
    /// when the host keeps no project skills).
    pub(crate) fn skill_files(&self, scope: &ConfigScope) -> Option<Arc<dyn SkillFiles>> {
        match scope {
            ConfigScope::Workspace => Some(self.files.clone()),
            ConfigScope::Project(p) => self.files.project(p.0.as_str()),
            // Skills are never repository-scoped.
            ConfigScope::Repository { .. } => None,
        }
    }
    /// The folder files of `kind` in `scope`: skills as [`Self::skill_files`], eval suites in the
    /// workspace only.
    pub(crate) fn folder_files(
        &self,
        kind: InstructionKind,
        scope: &ConfigScope,
    ) -> Option<Arc<dyn SkillFiles>> {
        match (kind, scope) {
            (InstructionKind::Suite, ConfigScope::Workspace) => {
                self.suites.as_ref().map(|s| s.files.clone())
            }
            (InstructionKind::Suite | InstructionKind::Role, _) => None,
            (InstructionKind::Skill, _) => self.skill_files(scope),
        }
    }
    /// Connect the native owner of verified installed package files.
    pub fn with_packages(
        mut self,
        packages: Option<Arc<crate::services::packages::PackageService>>,
    ) -> Self {
        self.packages = packages;
        self
    }

    /// The folder items of `kind` in `scope` are written to (and observed in).
    pub(crate) fn folder_root(
        &self,
        kind: InstructionKind,
        scope: &ConfigScope,
    ) -> Option<PathBuf> {
        match (kind, scope) {
            (InstructionKind::Suite, ConfigScope::Workspace) => {
                let suites = self.suites.as_ref()?;
                suites
                    .files
                    .root()
                    .ok()
                    .or_else(|| Some(suites.roots.harness.clone()))
            }
            (InstructionKind::Suite | InstructionKind::Role, _) => None,
            (InstructionKind::Skill, _) => self.skill_root(scope),
        }
    }
    /// The folder a scope's skills are written to (and observed in).
    pub(crate) fn skill_root(&self, scope: &ConfigScope) -> Option<PathBuf> {
        let files = self.skill_files(scope)?;
        match scope {
            ConfigScope::Workspace => files
                .root()
                .ok()
                .or_else(|| Some(self.roots.harness.clone())),
            ConfigScope::Project(_) | ConfigScope::Repository { .. } => files.root().ok(),
        }
    }
    fn correlation(&self) -> CorrelationId {
        CorrelationId(self.ids.next_id(IdKind::Correlation))
    }
}

// ---------------------------------------------------------------------------------------------
// Shared rules

pub(crate) fn refusal(code: DomainErrorCode, kind: &'static str, id: Option<&Id>) -> Failure {
    Refusal::new(code, kind, id.cloned()).into()
}
pub(crate) fn invalid(kind: &'static str) -> Failure {
    refusal(DomainErrorCode::InvalidArgument, kind, None)
}
pub(crate) fn denied(kind: &'static str) -> Failure {
    refusal(DomainErrorCode::PermissionDenied, kind, None)
}
/// A revision conflict against `current`, the caller's [`visible_latest`].
pub(crate) fn stale(item: &StoredInstructionItem, expected: i64, current: i64) -> Failure {
    Failure::Storage(StorageError::conflict(
        crate::protocol::RevisionDimension::Source,
        "instruction",
        item.id.clone(),
        rev(expected),
        rev(current),
    ))
}
/// The concurrency token commands bind to: the newest revision the invocation can see (what
/// its history shows first). Another project's confined drafts are skipped, and so are numbers
/// a purge removed, so neither blocks a later save or restore.
pub(crate) fn visible_latest(
    read: &dyn crate::ports::storage::InstructionRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
) -> Result<i64, Failure> {
    let mut before = None;
    loop {
        let page = read.instruction_revisions(&item.id, before, crate::ports::storage::MAX_PAGE)?;
        if let Some(r) = page.iter().find(|r| revision_visible(ctx, r)) {
            return Ok(r.revision);
        }
        if page.len() < crate::ports::storage::MAX_PAGE as usize {
            return Ok(0);
        }
        before = page.last().map(|r| r.revision);
    }
}

/// The configuration scope a request names, within the invocation's project.
pub(crate) fn config_scope(
    ctx: &InvocationContext,
    scope: &DataScope,
) -> Result<ConfigScope, Failure> {
    match scope {
        DataScope::Workspace => Ok(ConfigScope::Workspace),
        DataScope::Project { project_id } => {
            // An invocation with no project (and no session project) reaches no project's
            // instructions unless a person made it.
            if ctx.project_id().is_none() && ctx.principal_kind() != PrincipalKind::Human {
                return Err(denied_project(project_id).into());
            }
            crate::services::kernel::require_project(ctx, project_id)?;
            Ok(ConfigScope::Project(project_id.clone()))
        }
    }
}
/// Whether the invocation may see an item of `scope`: workspace instructions apply in every
/// project, a project's only within it.
pub(crate) fn visible(ctx: &InvocationContext, scope: &ConfigScope) -> bool {
    match scope {
        ConfigScope::Workspace => true,
        ConfigScope::Project(p) | ConfigScope::Repository { project: p, .. } => {
            match ctx.project_id() {
                Some(own) => own == p,
                None => ctx.principal_kind() == PrincipalKind::Human,
            }
        }
    }
}
fn denied_project(project: &ProjectId) -> Refusal {
    Refusal::new(
        DomainErrorCode::PermissionDenied,
        "project",
        Some(project.0.clone()),
    )
}
/// The invocation with the project it works in: its own, else its session's (`sessions` is the
/// snapshot to read the session from). A person's invocation, or one with neither, is unchanged.
pub(crate) fn effective_ctx(
    ctx: &InvocationContext,
    sessions: &dyn crate::ports::storage::SessionRead,
) -> Result<InvocationContext, StorageError> {
    if ctx.project_id().is_some() || ctx.principal_kind() == PrincipalKind::Human {
        return Ok(ctx.clone());
    }
    let Some(session_id) = ctx.session_id() else {
        return Ok(ctx.clone());
    };
    Ok(
        match sessions.session(session_id)?.and_then(|s| s.project_id) {
            Some(project) => ctx.in_project(project),
            None => ctx.clone(),
        },
    )
}
/// The item if it exists, is of `kind` and is visible to the invocation (else `NotFound`).
pub(crate) fn visible_item(
    read: &dyn crate::ports::storage::InstructionRead,
    ctx: &InvocationContext,
    id: &Id,
    kind: InstructionKind,
) -> Result<StoredInstructionItem, Failure> {
    match read.instruction_item(id)? {
        Some(item) if item.kind == kind && item_visible(ctx, &item) => Ok(item),
        _ => Err(not_found(target_kind(kind), id).into()),
    }
}
/// Whether the invocation may see `confined`'s draft: a draft a project-confined agent wrote is
/// visible only within that project (and to callers not confined to any project).
fn confinement_visible(ctx: &InvocationContext, confined: Option<&ProjectId>) -> bool {
    confined.is_none_or(|p| crate::services::kernel::project_visible(ctx, Some(p)))
}
/// Whether the invocation may see the item: its scope and any draft confinement.
pub(crate) fn item_visible(ctx: &InvocationContext, item: &StoredInstructionItem) -> bool {
    visible(ctx, &item.scope) && confinement_visible(ctx, item.confined_project.as_ref())
}
/// Whether the invocation may see one revision of a visible item.
pub(crate) fn revision_visible(ctx: &InvocationContext, r: &StoredInstructionRevision) -> bool {
    confinement_visible(ctx, r.confined_project.as_ref())
}
/// The most skills a lesson lists.
pub(crate) const LESSON_SKILLS_MAX: usize = 128;
/// Link rows read per page when listing the skills that name a lesson.
pub(crate) const LESSON_LINK_PAGE: u16 = 500;

/// The skill revisions that name `lesson` and that the invocation may see, in id order, at most
/// [`LESSON_SKILLS_MAX`]. Links are read `page` rows at a time until that many are visible or the
/// links run out, so many hidden links cannot hide a visible skill.
pub(crate) fn lesson_skill_links(
    read: &dyn crate::ports::storage::InstructionRead,
    ctx: &InvocationContext,
    lesson: &Id,
    page: u16,
) -> Result<Vec<crate::protocol::records::LessonSkillLink>, StorageError> {
    let mut links = Vec::new();
    let mut after: Option<(Id, i64)> = None;
    loop {
        let rows =
            read.lesson_instruction_revisions(lesson, after.as_ref().map(|(i, n)| (i, *n)), page)?;
        for (id, revision) in &rows {
            if links.len() == LESSON_SKILLS_MAX {
                return Ok(links);
            }
            let Some(item) = read.instruction_item(id)? else {
                continue;
            };
            let Some(stored) = read.instruction_revision(id, *revision)? else {
                continue;
            };
            if item.kind == InstructionKind::Skill
                && item_visible(ctx, &item)
                && revision_visible(ctx, &stored)
            {
                links.push(crate::protocol::records::LessonSkillLink {
                    instruction_id: id.clone(),
                    name: label(&item.name, "-"),
                    revision: rev(*revision),
                });
            }
        }
        match rows.last() {
            Some((id, n)) if rows.len() == usize::from(page) => after = Some((id.clone(), *n)),
            _ => return Ok(links),
        }
    }
}
/// Revision `n` of a visible item if the invocation may see it (else `NotFound`).
pub(crate) fn visible_revision(
    read: &dyn crate::ports::storage::InstructionRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
    n: i64,
) -> Result<StoredInstructionRevision, Failure> {
    match read.instruction_revision(&item.id, n)? {
        Some(r) if revision_visible(ctx, &r) => Ok(r),
        _ => Err(not_found(target_kind(item.kind), &item.id).into()),
    }
}
/// The project a draft by this invocation is confined to: a non-human author confined to one
/// project (by its invocation or its binding) writing a workspace instruction, whose draft
/// would otherwise be readable from every project before any approval. A non-human author
/// without an active host binding has no reach and is refused.
pub(crate) fn draft_confinement(
    authority: &dyn crate::ports::storage::AuthorityRead,
    ctx: &InvocationContext,
    scope: &ConfigScope,
) -> Result<Option<ProjectId>, Failure> {
    if ctx.principal_kind() == crate::context::PrincipalKind::Human {
        return Ok(None);
    }
    let reach = crate::services::knowledge::reach(authority, ctx)?;
    if *scope != ConfigScope::Workspace {
        return Ok(None);
    }
    if let Some(p) = ctx.project_id() {
        return Ok(Some(p.clone()));
    }
    Ok(match reach {
        crate::authority::reach::Reach::Workspace => None,
        crate::authority::reach::Reach::Project(p) => Some(p),
    })
}
pub(crate) fn target_kind(kind: InstructionKind) -> &'static str {
    match kind {
        InstructionKind::Skill => "skill",
        InstructionKind::Role => "role",
        InstructionKind::Suite => "eval_suite",
    }
}
/// The instruction file of a file-backed item of `kind`.
pub(crate) fn manifest(kind: InstructionKind) -> &'static str {
    match kind {
        InstructionKind::Suite => suite::SUITE_FILE,
        _ => scan::SKILL_FILE,
    }
}

/// Who may author content: humans save, agents with a writable role draft. Read-only roles
/// (code reviewers), unresolved roles and every other principal are refused.
pub(crate) fn require_author(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    roles: &dyn PrincipalRoles,
) -> Result<(), Failure> {
    match ctx.principal_kind() {
        PrincipalKind::Human => require_human(tx, ctx),
        PrincipalKind::Agent => match roles.role(ctx) {
            None => Err(denied("role_unresolved")),
            Some(role) if role.read_only() => Err(denied("read_only_role")),
            Some(_) => Ok(()),
        },
        _ => Err(denied("instruction_author")),
    }
}
pub(crate) fn require_human(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
) -> Result<(), Failure> {
    if ctx.principal_kind() == PrincipalKind::Human
        && tx.actors().actor_kind(ctx.principal())? == Some(PrincipalKind::Human)
    {
        Ok(())
    } else {
        Err(denied("human_decision"))
    }
}

/// Deterministic identity of a role item, so every surface (and the retained prompt list)
/// addresses `roles.read` without a separate listing operation.
pub fn role_item_id(role: AgentRole, scope: &ConfigScope) -> Id {
    let key = role.as_str();
    let id = match scope {
        ConfigScope::Workspace => format!("role-{key}"),
        ConfigScope::Project(p) | ConfigScope::Repository { project: p, .. } => format!(
            "role-{key}-{}",
            &crate::fingerprint::sha256_hex(p.0.as_str().as_bytes())[..24]
        ),
    };
    Id::new(id).expect("valid role item id")
}

/// The wire record of one revision. `applicability` carries the item's visible status labels
/// (`origin:*`, `state:*`, `awaiting-confirmation`, `active`, `disk-change-pending`,
/// `effective`/`overridden`/`conflict`, `disabled`, `missing`) followed by role applicability,
/// so every surface shows origin, which version is active and which on-disk change waits for a
/// person.
pub(crate) fn record(
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    standing: Option<queries::Standing>,
) -> Result<InstructionRecord, Failure> {
    let content: ArtifactRef = serde_json::from_value(revision.content.clone())
        .map_err(|e| StorageError::InvalidRecord(format!("instruction content: {e}")))?;
    let mut labels = vec![
        format!("origin:{}", item.origin.as_str().to_ascii_lowercase()),
        format!("state:{}", revision.state.as_str().to_ascii_lowercase()),
    ];
    if awaiting_confirmation(revision) {
        labels.push("awaiting-confirmation".into());
    }
    if item.active_revision == Some(revision.revision) {
        labels.push("active".into());
        // The folder on disk holds a newer change that waits for a person's confirmation.
        if item.kind == InstructionKind::Skill
            && item.present
            && item
                .observed_digest
                .as_deref()
                .is_some_and(|d| d != revision.content_digest)
        {
            labels.push("disk-change-pending".into());
        }
    }
    if let Some(standing) = standing {
        labels.push(standing.label().into());
    }
    if !item.enabled {
        labels.push("disabled".into());
    }
    if !item.present {
        labels.push("missing".into());
    }
    // The authoritative revision digest (`*.propose` binds to it).
    labels.push(format!("digest:{}", revision.content_digest));
    labels.extend(revision.applicability.iter().cloned());
    labels.truncate(128);
    let source_path = match (&item.origin, &item.source_path) {
        (InstructionOrigin::Shared | InstructionOrigin::Harness, Some(_)) => Some(RegisteredPath {
            root_id: Id::new(if item.origin == InstructionOrigin::Shared {
                SHARED_ROOT_ID
            } else {
                HARNESS_ROOT_ID
            })
            .expect("static root id"),
            relative: RelativePath(item.name.clone()),
        }),
        _ => None,
    };
    Ok(InstructionRecord {
        id: item.id.clone(),
        revision: rev(revision.revision),
        name: label(&item.name, "instruction"),
        scope: DataScope::from(&item.scope),
        content,
        source_path,
        approved: revision.state == InstructionRevisionState::Approved,
        applicability: BoundedList(labels.iter().map(|l| label(l, "label")).collect()),
        author: Some(revision.author.clone()),
        session_id: session_of(&revision.origin),
        rationale: revision.origin["rationale"]
            .as_str()
            .and_then(|r| serde_json::from_value(Value::String(r.to_owned())).ok()),
        state: Some(match revision.state {
            InstructionRevisionState::Draft => InstructionState::Draft,
            InstructionRevisionState::Proposed => InstructionState::Proposed,
            InstructionRevisionState::Approved => InstructionState::Approved,
            InstructionRevisionState::Rejected => InstructionState::Rejected,
        }),
        // Set by `with_approval_outcome` where the staged approval is read.
        approval_outcome: None,
        // Set by `with_lessons` where the revision's links are read.
        lesson_ids: None,
    })
}

/// `record` plus the lessons the revision came from that the invocation may see (the record's
/// `lessonIds`, absent when there are none). A lesson of another project, or one that was
/// deleted, is left out, so a workspace revision never shows a project's lessons elsewhere.
pub(crate) fn with_lessons(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    mut record: InstructionRecord,
    id: &Id,
    revision: i64,
) -> Result<InstructionRecord, Failure> {
    let linked = snapshot
        .instructions()
        .instruction_revision_lessons(id, revision)?;
    if linked.is_empty() {
        return Ok(record);
    }
    let Some(reach) = crate::authority::reach::reach(snapshot.authority(), ctx)? else {
        return Ok(record);
    };
    let mut seen = Vec::new();
    for lesson in linked {
        if snapshot
            .knowledge()
            .knowledge_claim(&lesson)?
            .is_some_and(|c| crate::services::knowledge::lesson_visible(ctx, &reach, &c))
        {
            seen.push(lesson);
        }
    }
    if !seen.is_empty() {
        record.lesson_ids = Some(BoundedList(seen));
    }
    Ok(record)
}

/// The session that made a revision, from its recorded provenance.
fn session_of(origin: &Value) -> Option<Id> {
    origin["provenance"]["sessionId"]
        .as_str()
        .or_else(|| origin["sessionId"].as_str())
        .and_then(|s| Id::new(s).ok())
}

/// `record` plus the outcome of the approval staged for the revision. An agent's draft has one
/// once proposed (`Pending`, then `Approved` or `Rejected`, or `Superseded`/`Expired` as the
/// approval itself ended); a person's direct save and a skill folder change a person confirmed
/// had none, so the outcome is absent for them and for a draft not yet proposed.
pub(crate) fn record_with_approval(
    decisions: &dyn crate::ports::storage::DecisionRead,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    standing: Option<queries::Standing>,
) -> Result<InstructionRecord, Failure> {
    let mut record = record(item, revision, standing)?;
    record.approval_outcome = approval_outcome(decisions, revision)?;
    Ok(record)
}
/// The outcome of the approval staged for a revision (`None`: it never had one).
pub(crate) fn approval_outcome(
    decisions: &dyn crate::ports::storage::DecisionRead,
    revision: &StoredInstructionRevision,
) -> Result<Option<ApprovalState>, Failure> {
    let Some(id) = &revision.approval_id else {
        return Ok(None);
    };
    Ok(Some(match decisions.approval(id)?.map(|a| a.state) {
        Some(state) => match state.as_str() {
            "Approved" => ApprovalState::Approved,
            "Rejected" => ApprovalState::Rejected,
            "Superseded" => ApprovalState::Superseded,
            "Expired" => ApprovalState::Expired,
            _ => ApprovalState::Pending,
        },
        // The approval row is gone: what the revision's own state recorded stands.
        None => match revision.state {
            InstructionRevisionState::Approved => ApprovalState::Approved,
            InstructionRevisionState::Rejected => ApprovalState::Rejected,
            _ => ApprovalState::Pending,
        },
    }))
}
/// The suite record of a revision with its approval outcome. `latest` is the newest revision
/// the invocation can see ([`visible_latest`]), so another project's confined drafts are not
/// counted.
pub(crate) fn suite_record(
    decisions: &dyn crate::ports::storage::DecisionRead,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    latest: i64,
) -> Result<crate::protocol::records::EvalSuiteRecord, Failure> {
    suite::record(
        item,
        revision,
        latest,
        approval_outcome(decisions, revision)?,
    )
}

/// The revision a read without an explicit revision shows: the active one, else the latest.
pub(crate) fn current_revision(
    read: &dyn crate::ports::storage::InstructionRead,
    item: &StoredInstructionItem,
) -> Result<StoredInstructionRevision, Failure> {
    let number = item.active_revision.unwrap_or(item.latest_revision);
    read.instruction_revision(&item.id, number)?
        .ok_or_else(|| not_found(target_kind(item.kind), &item.id).into())
}
/// The revision the invocation sees as current: the active one, else its newest visible one
/// (another project's confined drafts are skipped).
pub(crate) fn visible_current(
    read: &dyn crate::ports::storage::InstructionRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
) -> Result<StoredInstructionRevision, Failure> {
    if item.active_revision.is_some() {
        return current_revision(read, item);
    }
    let mut before = None;
    loop {
        let page = read.instruction_revisions(&item.id, before, crate::ports::storage::MAX_PAGE)?;
        if let Some(r) = page.iter().find(|r| revision_visible(ctx, r)) {
            return Ok(r.clone());
        }
        if page.len() < crate::ports::storage::MAX_PAGE as usize {
            return Err(not_found(target_kind(item.kind), &item.id).into());
        }
        before = page.last().map(|r| r.revision);
    }
}

/// Event provenance of the invocation (responsible agent, work and session).
pub(crate) fn provenance(ctx: &InvocationContext) -> Value {
    serde_json::json!({
        "principal": ctx.principal().0.as_str(),
        "principalKind": ctx.principal_kind().as_str().to_string(),
        "invocationId": ctx.invocation_id().as_str(),
        "sessionId": ctx.session_id().map(Id::as_str),
        "projectId": ctx.project_id().map(|p| p.0.as_str()),
        "rootId": ctx.root_id().map(|r| r.0.as_str()),
        "assignmentId": ctx.assignment_id().map(|a| a.0.as_str()),
    })
}

pub(crate) fn event(
    tx: &mut dyn WriteTransaction,
    actor: &crate::protocol::ActorId,
    item: &StoredInstructionItem,
    kind: &str,
    payload: Value,
) -> Result<(), StorageError> {
    event_in(tx, actor, item, None, kind, payload)
}
/// An item event; `confined` names the project of a confined revision it describes, so the
/// event is visible (and purged) with that project only.
pub(crate) fn event_in(
    tx: &mut dyn WriteTransaction,
    actor: &crate::protocol::ActorId,
    item: &StoredInstructionItem,
    confined: Option<&ProjectId>,
    kind: &str,
    payload: Value,
) -> Result<(), StorageError> {
    let id = crate::protocol::EventId(tx.new_id(IdKind::Event));
    tx.history().append(crate::ports::storage::NewEvent {
        id,
        actor: actor.clone(),
        project_id: item
            .scope
            .project_id()
            .or(confined)
            .or(item.confined_project.as_ref())
            .cloned(),
        root_id: None,
        operation_id: None,
        aggregate_kind: AGGREGATE.into(),
        aggregate_id: item.id.as_str().to_owned(),
        aggregate_revision: item.version,
        kind: kind.into(),
        payload,
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Handlers

impl QueryHandler for InstructionService {
    fn prepare(
        &self,
        _ctx: &InvocationContext,
        query: &AdmittedQuery,
        env: &Preparation<'_>,
    ) -> Result<Option<Prepared>, DomainFault> {
        // Observe changed skill files and role settings before answering, so discovery shows
        // the current sources. Observation is host provenance, complete on its own.
        if env.stopped(self.clock.now_ms().get()) {
            return Err(query_fault(
                StorageError::Cancelled.into(),
                "instruction",
                self.correlation(),
            ));
        }
        self.sync_kind(kind_of(query.input()))
            .map_err(|e| query_fault(e.into(), "instruction", self.correlation()))?;
        Ok(None)
    }
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        read: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let ctx = &effective_ctx(ctx, read.sessions())
            .map_err(|e| query_fault(e.into(), "instruction", self.correlation()))?;
        let result = match query.input() {
            OperationInput::Skills(input) => self.skill_query(read, ctx, input),
            OperationInput::Roles(input) => self.role_query(read, ctx, input),
            OperationInput::Evals(input) => {
                self.suite_query(read, ctx, input, query.schema_revision().0)
            }
            _ => Err(invalid("instruction_operation")),
        };
        let (result, revision) =
            result.map_err(|e| query_fault(e, "instruction", self.correlation()))?;
        Ok(QueryAnswer {
            stamp: read
                .stamp()
                .read_stamp(ctx.policy_revision().clone(), rev(revision)),
            result,
        })
    }
}

impl CommandHandler for InstructionService {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        env: &Preparation<'_>,
    ) -> Result<Option<Prepared>, StorageError> {
        // Observe live sources first: a skill directory or role setting changed since the
        // caller read it becomes a newer revision, so a stale expectedRevision is refused as a
        // conflict instead of a save materializing an older snapshot over the change.
        let ctx =
            &crate::ports::storage::read_snapshot(&*self.store, &Default::default(), |read| {
                effective_ctx(ctx, read.sessions())
            })?;
        if let Some(kind) = kind_of(command.input()) {
            let report = self.sync_kind(Some(kind))?;
            // A save or activation may replace the harness directory of its target: refuse it
            // while that directory (or the harness root) cannot be observed completely, so a
            // stale snapshot never replaces live changes that could not be captured.
            if kind != InstructionKind::Role
                && let Some(name) = self.target_folder_name(command)?
                && (report
                    .failures
                    .iter()
                    .any(|f| f.starts_with(harness_label(kind)))
                    || report.skipped.iter().any(|(n, reason)| {
                        n.eq_ignore_ascii_case(&name)
                            && reason.starts_with(&format!("{}:", harness_label(kind)))
                    }))
            {
                return Ok(Some(Prepared::new(commands::PreparedRefusal(
                    Refusal::new(
                        DomainErrorCode::SourceChanged,
                        if kind == InstructionKind::Suite {
                            "eval_suite_source"
                        } else {
                            "skill_source"
                        },
                        None,
                    ),
                ))));
            }
        }
        let result = match command.input() {
            OperationInput::Skills(skill_ops::Input::Draft(i)) => {
                match (&i.content, &i.content_text) {
                    (Some(content), None) => self.prepare_draft(ctx, env, content),
                    (None, Some(text)) => self.stage_draft_text(text.0.clone(), None),
                    _ => Err(invalid("instruction_content")),
                }
            }
            OperationInput::Roles(role_ops::Input::Draft(i)) => {
                self.prepare_draft(ctx, env, &i.content)
            }
            OperationInput::Skills(skill_ops::Input::Propose(i)) => self.prepare_proposal(
                ctx,
                env,
                &i.instruction_id,
                i.expected_revision.get(),
                command.schema_revision().0,
            ),
            OperationInput::Roles(role_ops::Input::Propose(i)) => self.prepare_proposal(
                ctx,
                env,
                &i.instruction_id,
                i.expected_revision.get(),
                command.schema_revision().0,
            ),
            OperationInput::Skills(skill_ops::Input::Rollback(i)) => {
                self.prepare_activation(ctx, env, &i.instruction_id, i.target_revision.get())
            }
            OperationInput::Roles(role_ops::Input::Rollback(i)) => {
                self.prepare_activation(ctx, env, &i.instruction_id, i.target_revision.get())
            }
            OperationInput::Evals(input) => {
                self.prepare_suite_command(ctx, env, input, command.schema_revision().0)
            }
            _ => Ok(None),
        };
        match result {
            Ok(p) => Ok(p),
            Err(Failure::Storage(e)) => Err(e),
            Err(Failure::Refused(r)) => Ok(Some(Prepared::new(commands::PreparedRefusal(r)))),
        }
    }
    fn settle(
        &self,
        _ctx: &InvocationContext,
        prepared: Option<&Prepared>,
        reply: Option<&crate::protocol::results::DomainCommandReply>,
        env: &Preparation<'_>,
    ) {
        self.settle_command(prepared, reply, env);
        self.settle_suite(prepared, reply);
    }
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        if let Some(refusal) = command.prepared::<commands::PreparedRefusal>() {
            return decided(tx, Err(refusal.0.clone().into()));
        }
        let ctx = &effective_ctx(ctx, tx.sessions()).map_err(HandlerFailure::from)?;
        let outcome = self.decide_command(ctx, command, tx);
        decided(tx, outcome)
    }
}

impl InstructionService {
    /// The skill or suite folder name a draft, activation or exception writes (`None` for other
    /// commands).
    fn target_folder_name(
        &self,
        command: &AdmittedCommand,
    ) -> Result<Option<String>, StorageError> {
        use crate::operations::evals as eval_ops;
        let id = match command.input() {
            OperationInput::Skills(skill_ops::Input::Draft(i)) => {
                return Ok(Some(i.name.0.trim().to_owned()));
            }
            OperationInput::Evals(eval_ops::Input::DraftSuite(i)) => {
                return Ok(Some(i.name.0.trim().to_owned()));
            }
            OperationInput::Skills(skill_ops::Input::Rollback(i)) => i.instruction_id.clone(),
            OperationInput::Evals(eval_ops::Input::ActivateSuite(i)) => i.suite_id.clone(),
            OperationInput::Evals(eval_ops::Input::AcceptException(i)) => i.suite_id.clone(),
            _ => return Ok(None),
        };
        crate::ports::storage::read_snapshot(&*self.store, &Default::default(), |read| {
            Ok(read
                .instructions()
                .instruction_item(&id)?
                .filter(|i| i.origin != InstructionOrigin::Package)
                .map(|i| i.name))
        })
    }
}

/// How sync names failures and skipped folders of the harness root of `kind`.
pub(crate) fn harness_label(kind: InstructionKind) -> &'static str {
    match kind {
        InstructionKind::Suite => "harness suites",
        _ => "harness",
    }
}

pub(crate) fn kind_of(input: &OperationInput) -> Option<InstructionKind> {
    match input {
        OperationInput::Skills(_) => Some(InstructionKind::Skill),
        OperationInput::Roles(_) => Some(InstructionKind::Role),
        OperationInput::Evals(
            crate::operations::evals::Input::Suites(_)
            | crate::operations::evals::Input::Suite(_)
            | crate::operations::evals::Input::SuiteHistory(_)
            | crate::operations::evals::Input::DraftSuite(_)
            | crate::operations::evals::Input::ProposeSuite(_)
            | crate::operations::evals::Input::ActivateSuite(_)
            | crate::operations::evals::Input::AcceptException(_),
        ) => Some(InstructionKind::Suite),
        _ => None,
    }
}

pub(crate) fn not_found_failure(kind: InstructionKind, id: &Id) -> Failure {
    not_found(target_kind(kind), id).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::storage::{
        AuthorityGrant, AuthorityRead, PrincipalBinding, RegisteredRepository,
    };
    use crate::protocol::{ActorId, Counter, Revision, StoreId};
    use crate::settings::catalog::AgentRole;

    /// The authority records of one agent: its binding (if any).
    struct Bound(Option<PrincipalBinding>);
    impl AuthorityRead for Bound {
        fn principal(&self, _: &ActorId) -> Result<Option<PrincipalBinding>, StorageError> {
            Ok(self.0.clone())
        }
        fn authority_grant(&self, _: &Id) -> Result<Option<AuthorityGrant>, StorageError> {
            Ok(None)
        }
        fn registered_repositories(&self) -> Result<Vec<RegisteredRepository>, StorageError> {
            Ok(Vec::new())
        }
    }
    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }
    fn agent() -> InvocationContext {
        InvocationContext::new(
            ActorId(id("agent")),
            PrincipalKind::Agent,
            id("invocation"),
            id("namespace"),
            StoreId(id("store")),
            Counter::new(0).unwrap(),
            Revision::new(1).unwrap(),
        )
    }
    fn binding(active: bool, project: Option<&str>) -> PrincipalBinding {
        PrincipalBinding {
            actor: ActorId(id("agent")),
            kind: PrincipalKind::Agent,
            role: Some(AgentRole::Worker),
            project_id: project.map(|p| ProjectId(id(p))),
            tool_families: None,
            active,
            revision: 1,
            bound_by: ActorId(id("user")),
            updated_at_ms: 0,
        }
    }

    #[test]
    fn an_agent_without_an_active_binding_is_refused_an_instruction_draft() {
        let ctx = agent();
        for (case, authority) in [
            ("missing binding", Bound(None)),
            ("inactive binding", Bound(Some(binding(false, None)))),
        ] {
            for scope in [
                ConfigScope::Workspace,
                ConfigScope::Project(ProjectId(id("project-a"))),
            ] {
                assert!(
                    matches!(
                        draft_confinement(&authority, &ctx, &scope),
                        Err(Failure::Refused(Refusal {
                            code: DomainErrorCode::PermissionDenied,
                            ..
                        }))
                    ),
                    "{case} {scope:?}"
                );
            }
        }
        // An active binding drafts: unconfined workspace-wide, confined to its bound project.
        let unconfined = Bound(Some(binding(true, None)));
        assert_eq!(
            draft_confinement(&unconfined, &ctx, &ConfigScope::Workspace).ok(),
            Some(None)
        );
        let confined = Bound(Some(binding(true, Some("project-a"))));
        assert_eq!(
            draft_confinement(&confined, &ctx, &ConfigScope::Workspace).ok(),
            Some(Some(ProjectId(id("project-a"))))
        );
    }
}
