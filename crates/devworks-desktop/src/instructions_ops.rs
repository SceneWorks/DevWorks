//! Frames and typed projections for the skill and role instruction owner (DW-34). Every read
//! and change goes through the registered `skills.*` / `roles.*` gateway operations; text is
//! read through `artifacts.read` and stored through `artifacts.save`. Nothing here decides
//! anything the instruction service decides.
use crate::{
    backend::{Backend, TaskOutput, screen_slot},
    frame::{self, Negotiate},
    ops::{self, Failure},
};

/// The Roles and skills requests the panel waits for. The names are persisted (see
/// [`crate::backend::Slot`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum InstructionsSlot {
    /// Settings → Roles and skills: a discovery page (load generation).
    InstructionSkills(u64),
    /// A page of the complete active project list the panel gathers (load generation).
    InstructionProjects(u64),
    SkillDeliveryReport(u64),
    /// The active record of one role (role item ID).
    InstructionRole(String),
    /// A history page of the selected item (detail generation).
    InstructionHistory(u64),
    /// The text of the shown revision (detail generation).
    InstructionText(u64),
    /// A resources page of the selected skill (detail generation).
    InstructionResources(u64),
    /// Staging a draft's text (change token).
    InstructionPrepare(u64),
    /// The draft text's `artifacts.save` (change token).
    InstructionArtifact(u64),
    /// The `*.draft` / `*.rollback` command (change token).
    InstructionCommand(u64),
    ObservedReview(u64),
}
screen_slot!(InstructionsSlot, Instructions);
use devworks_core::protocol::helpers::instructions::{
    HARNESS_ROOT_ID, MAX_TEXT_BYTES, SHARED_ROOT_ID, role_item_id,
};
use devworks_core::{
    gateway::{CommandOutcome, QueryOutcome},
    operations::{OperationInput as In, roles, skills},
    protocol::{
        DomainErrorCode,
        data::DataScope,
        provider::ArtifactRef,
        records::{
            ApprovalState, InstructionRecord, PageRequest, SkillResource, SkillResourcePageResult,
        },
        results::OperationResult,
        support::BoundedList,
    },
    settings::catalog::AgentRole,
};
use std::path::PathBuf;

/// Rows one discovery or history page asks for.
pub const PAGE: u16 = 100;
/// Media type of the instruction text this surface stores.
pub const MEDIA_TYPE: &str = "text/markdown";

/// Skill items (file-backed) or role items (one per agent role).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Skill,
    Role,
}
impl Kind {
    pub fn family(self) -> &'static str {
        match self {
            Self::Skill => "skills",
            Self::Role => "roles",
        }
    }
    pub fn history_op(self) -> &'static str {
        match self {
            Self::Skill => "skills.history",
            Self::Role => "roles.history",
        }
    }
    pub fn draft_op(self) -> &'static str {
        match self {
            Self::Skill => "skills.draft",
            Self::Role => "roles.draft",
        }
    }
    pub fn rollback_op(self) -> &'static str {
        match self {
            Self::Skill => "skills.rollback",
            Self::Role => "roles.rollback",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Status labels

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Shared,
    Harness,
    Role,
    Unknown,
}
impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Shared => "Shared",
            Self::Harness => "Harness",
            Self::Role => "Role",
            Self::Unknown => "Unknown origin",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Draft,
    Proposed,
    Approved,
    Rejected,
    Unknown,
}
impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Proposed => "proposed",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown state",
        }
    }
}

/// The visible status a record's `applicability` labels carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub origin: Origin,
    pub state: State,
    pub active: bool,
    /// `Some(true)` effective, `Some(false)` overridden by a same-name harness skill.
    pub effective: Option<bool>,
    pub disabled: bool,
    pub missing: bool,
    /// A skill folder change observed on disk that waits for a person's confirmation.
    pub awaiting_confirmation: bool,
    /// The active revision of a skill whose folder holds a newer change awaiting confirmation.
    pub disk_change_pending: bool,
    /// Role applicability and any label this surface does not interpret.
    pub other: Vec<String>,
}
pub fn status(labels: &[String]) -> Status {
    let mut s = Status {
        origin: Origin::Unknown,
        state: State::Unknown,
        active: false,
        effective: None,
        disabled: false,
        missing: false,
        awaiting_confirmation: false,
        disk_change_pending: false,
        other: Vec::new(),
    };
    for label in labels {
        match label.as_str() {
            "origin:shared" => s.origin = Origin::Shared,
            "origin:harness" => s.origin = Origin::Harness,
            "origin:role" => s.origin = Origin::Role,
            "state:draft" => s.state = State::Draft,
            "state:proposed" => s.state = State::Proposed,
            "state:approved" => s.state = State::Approved,
            "state:rejected" => s.state = State::Rejected,
            "active" => s.active = true,
            "effective" => s.effective = Some(true),
            "overridden" => s.effective = Some(false),
            "disabled" => s.disabled = true,
            "missing" => s.missing = true,
            "awaiting-confirmation" => s.awaiting_confirmation = true,
            "disk-change-pending" => s.disk_change_pending = true,
            other => s.other.push(other.to_owned()),
        }
    }
    s
}
pub fn labels(record: &InstructionRecord) -> Vec<String> {
    record.applicability.0.iter().map(|l| l.0.clone()).collect()
}
pub fn record_status(record: &InstructionRecord) -> Status {
    status(&labels(record))
}

/// The item's latest revision: the highest revision in its history, in any state. This is
/// the `expectedRevision` a draft or rollback states.
pub fn latest_revision(history: &[InstructionRecord]) -> Option<i64> {
    history.iter().map(|r| r.revision.get()).max()
}
/// The revision a history shows as current: the active one, else the newest (what a read
/// without a revision answers).
pub fn current_in(history: &[InstructionRecord]) -> Option<&InstructionRecord> {
    history
        .iter()
        .find(|r| record_status(r).active)
        .or_else(|| history.iter().max_by_key(|r| r.revision.get()))
}
/// Whether a human may restore this revision directly (approved and not already active).
pub fn restorable(record: &InstructionRecord) -> bool {
    let s = record_status(record);
    record.approved && !s.active
}
/// Whether a human may confirm this skill folder change observed on disk, which activates it
/// with the same `skills.rollback` a restore uses.
pub fn confirmable(record: &InstructionRecord) -> bool {
    let s = record_status(record);
    s.awaiting_confirmation && !s.active
}

/// Where a skill's files are, for display (`root` caption + relative directory).
pub fn location(record: &InstructionRecord) -> Option<String> {
    let path = record.source_path.as_ref()?;
    if let Some(project) = record_project(record) {
        return Some(format!(
            "<data folder>/project-skills/{project}/{}",
            path.relative.0
        ));
    }
    let root = match path.root_id.as_str() {
        SHARED_ROOT_ID => "~/.agents/skills".to_owned(),
        HARNESS_ROOT_ID => "<data folder>/skills".to_owned(),
        other => other.to_owned(),
    };
    Some(format!("{root}/{}", path.relative.0))
}

/// A new harness skill's name is its directory name: exactly one non-empty path segment.
pub fn valid_skill_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n == name
        && n != "."
        && n != ".."
        && !n.contains(['/', '\\', '\0'])
        && !(n.len() >= 2 && n.as_bytes()[1] == b':')
        && n.len() <= 255
}
/// The service refuses blank instruction text; so does the Save control.
pub fn savable_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() as u64 <= MAX_TEXT_BYTES
}

pub fn role_id(role: AgentRole) -> String {
    role_item_id(role, &devworks_core::ports::storage::ConfigScope::Workspace)
        .as_str()
        .to_owned()
}
/// The catalog default instruction text of a role (by role key), when it has one.
pub fn role_default_text(role_key: &str) -> Option<String> {
    let role = AgentRole::parse(role_key)?;
    let descriptor = devworks_core::settings::catalog::descriptor(role.instructions_key())?;
    (descriptor.default)()
        .as_str()
        .map(str::to_owned)
        .filter(|t| !t.trim().is_empty())
}
pub fn role_title(role: AgentRole) -> &'static str {
    match role {
        AgentRole::WorkspaceCoordinator => "Workspace coordinator role",
        AgentRole::FeatureCoordinator => "Feature coordinator role",
        AgentRole::IssueCoordinator => "Issue coordinator role",
        AgentRole::Worker => "Implementation agent role",
        AgentRole::CodeReviewer => "Code review agent role",
        AgentRole::Dreaming => "Dreaming agent role",
        AgentRole::PlanReviewer => "Plan reviewer role",
        AgentRole::Scheduled => "Scheduled agent role",
    }
}

// ---------------------------------------------------------------------------------------------
// Frames

fn page(cursor: Option<&str>) -> Option<PageRequest> {
    frame::page(u32::from(PAGE), cursor)
}
/// The project a record is scoped to (`None`: the workspace).
pub fn record_project(record: &InstructionRecord) -> Option<String> {
    match &record.scope {
        DataScope::Project { project_id } => Some(project_id.0.as_str().to_owned()),
        _ => None,
    }
}
/// A discovery page: the workspace's skills, or (`project`) that project's own with them.
pub fn discover(project: Option<&str>, cursor: Option<&str>) -> Option<In> {
    Some(In::Skills(skills::Input::Discover(skills::DiscoverInput {
        scope: frame::scope(project)?,
        root_ids: BoundedList(Vec::new()),
        page: page(cursor)?,
    })))
}
pub fn read(kind: Kind, id: &str, revision: Option<i64>) -> Option<In> {
    let instruction_id = frame::id(id)?;
    let revision = frame::lift(revision.map(frame::number))?;
    Some(match kind {
        Kind::Skill => In::Skills(skills::Input::Read(skills::ReadInput {
            instruction_id,
            revision,
        })),
        Kind::Role => In::Roles(roles::Input::Read(roles::ReadInput {
            instruction_id,
            revision,
        })),
    })
}
pub fn history(kind: Kind, id: &str, cursor: Option<&str>) -> Option<In> {
    let (instruction_id, page) = (frame::id(id)?, page(cursor)?);
    Some(match kind {
        Kind::Skill => In::Skills(skills::Input::History(skills::HistoryInput {
            instruction_id,
            page,
        })),
        Kind::Role => In::Roles(roles::Input::History(roles::HistoryInput {
            instruction_id,
            page,
        })),
    })
}
pub fn read_resources(id: &str, revision: i64, cursor: Option<&str>) -> Option<In> {
    Some(In::Skills(skills::Input::Resources(
        skills::ResourcesInput {
            instruction_id: frame::id(id)?,
            revision: frame::number(revision)?,
            page: page(cursor)?,
        },
    )))
}
/// A human draft. `target` is `(instructionId, latest revision)`; `None` creates a new
/// harness skill named `name`, in `project`'s own store when one is given.
pub fn draft(
    kind: Kind,
    project: Option<&str>,
    target: Option<(&str, i64)>,
    name: &str,
    content: &ArtifactRef,
) -> Option<In> {
    let (instruction_id, expected_revision) = match target {
        Some((id, expected)) => (Some(frame::id(id)?), Some(frame::number(expected)?)),
        None => (None, None),
    };
    let (name, content) = (frame::text(name)?, content.clone());
    let scope = frame::scope(project)?;
    Some(match kind {
        Kind::Skill => In::Skills(skills::Input::Draft(skills::DraftInput {
            scope,
            instruction_id,
            expected_revision,
            name,
            content: Some(content),
            content_text: None,
            rationale: None,
            lesson_ids: None,
        })),
        Kind::Role => In::Roles(roles::Input::Draft(roles::DraftInput {
            scope,
            instruction_id,
            expected_revision,
            name,
            content,
            rationale: None,
            lesson_ids: None,
        })),
    })
}
pub fn set_enabled(id: &str, expected: i64, enabled: bool) -> Option<In> {
    Some(In::Skills(skills::Input::SetEnabled(
        skills::SetEnabledInput {
            instruction_id: frame::id(id)?,
            expected_revision: frame::number(expected)?,
            enabled,
        },
    )))
}
pub fn propose_observed(id: &str, target: i64, digest: String) -> Option<In> {
    Some(In::Skills(skills::Input::Propose(skills::ProposeInput {
        instruction_id: frame::id(id)?,
        expected_revision: frame::number(target)?,
        content_digest: digest.try_into().ok()?,
    })))
}
pub fn rollback(kind: Kind, id: &str, expected: i64, target: i64) -> Option<In> {
    let instruction_id = frame::id(id)?;
    let (expected_revision, target_revision) = (frame::number(expected)?, frame::number(target)?);
    Some(match kind {
        Kind::Skill => In::Skills(skills::Input::Rollback(skills::RollbackInput {
            instruction_id,
            expected_revision,
            target_revision,
            proposal_id: None,
        })),
        Kind::Role => In::Roles(roles::Input::Rollback(roles::RollbackInput {
            instruction_id,
            expected_revision,
            target_revision,
            proposal_id: None,
        })),
    })
}
/// A request that did not convert (`None`) is sent as no bytes, which the gateway rejects like
/// any malformed request. Every instruction operation is sent at its newest schema revision
/// (`skills.resources` at 3 carries each resource's skill-relative path).
pub fn query(b: &dyn Backend, input: impl Into<Option<In>>) -> Vec<u8> {
    frame::build(b, Negotiate::Latest, input.into())
}
pub fn command(b: &dyn Backend, input: impl Into<Option<In>>) -> Vec<u8> {
    let input = input.into();
    let revision = if matches!(&input, Some(In::Skills(skills::Input::Draft(_)))) {
        Negotiate::pinned(8, "The desktop editor submits an uploaded skill document")
    } else {
        Negotiate::Latest
    };
    frame::build(b, revision, input)
}

/// Who made a revision and in which session, as a history row shows it (`None` when the
/// reply carries no author, as at an earlier revision).
pub fn made_by(record: &InstructionRecord) -> Option<String> {
    let author = &record.author.as_ref()?.0;
    Some(match &record.session_id {
        Some(session) => format!(
            "Made by {} in session {}",
            author.as_str(),
            session.as_str()
        ),
        None => format!("Made by {}", author.as_str()),
    })
}
/// The lessons a revision came from, as a history row shows them (`None` when it names none, or
/// when the reply carries no lessons, as at an earlier revision).
pub fn learned_from(record: &InstructionRecord) -> Option<String> {
    let lessons = &record.lesson_ids.as_ref()?.0;
    (!lessons.is_empty()).then(|| {
        format!(
            "From lessons {}",
            lessons
                .iter()
                .map(|l| l.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}
/// The outcome of the approval staged for a revision; `None` when none was (a person's own
/// save, a confirmed disk change, or a draft not yet proposed).
pub fn approval_outcome(record: &InstructionRecord) -> Option<&'static str> {
    Some(match record.approval_outcome.as_ref()? {
        ApprovalState::Pending => "approval pending",
        ApprovalState::Approved => "approval approved",
        ApprovalState::Rejected => "approval rejected",
        ApprovalState::Superseded => "approval superseded",
        ApprovalState::Expired => "approval expired",
    })
}

// ---------------------------------------------------------------------------------------------
// Results

pub struct Listed {
    pub items: Vec<InstructionRecord>,
    pub next: Option<String>,
}
pub fn records_page(outcome: QueryOutcome) -> Result<Listed, Failure> {
    match ops::query_result(outcome)?.0 {
        OperationResult::SkillsDiscover { value }
        | OperationResult::SkillsHistory { value }
        | OperationResult::RolesHistory { value } => Ok(Listed {
            items: value.items.0,
            next: value.next_cursor.map(|c| c.0).filter(|_| value.has_more),
        }),
        other => Err(ops::unexpected("Instruction listing", &other)),
    }
}
pub fn record(outcome: QueryOutcome) -> Result<InstructionRecord, Failure> {
    match ops::query_result(outcome)?.0 {
        OperationResult::SkillsRead { value } | OperationResult::RolesRead { value } => Ok(value),
        other => Err(ops::unexpected("Instruction read", &other)),
    }
}
pub struct Resources {
    pub items: Vec<SkillResource>,
    pub next: Option<String>,
}
pub fn resources(outcome: QueryOutcome) -> Result<Resources, Failure> {
    match ops::query_result(outcome)?.0 {
        OperationResult::SkillsResources {
            value: SkillResourcePageResult::Current(value),
        } => Ok(Resources {
            items: value.items.0,
            next: value.next_cursor.map(|c| c.0).filter(|_| value.has_more),
        }),
        // An empty page reads the same in both shapes.
        OperationResult::SkillsResources {
            value: SkillResourcePageResult::Legacy(value),
        } if value.items.0.is_empty() => Ok(Resources {
            items: Vec::new(),
            next: value.next_cursor.map(|c| c.0).filter(|_| value.has_more),
        }),
        other => Err(ops::unexpected("skills.resources", &other)),
    }
}
pub fn changed(outcome: CommandOutcome) -> Result<InstructionRecord, Failure> {
    match ops::command_result(outcome)? {
        OperationResult::SkillsDraft { value }
        | OperationResult::SkillsRollback { value }
        | OperationResult::SkillsSetEnabled { value }
        | OperationResult::RolesDraft { value }
        | OperationResult::RolesRollback { value } => Ok(value),
        other => Err(ops::unexpected("Instruction change", &other)),
    }
}
/// A stale `expectedRevision`: the item moved since it was loaded.
pub fn is_conflict(failure: &Failure) -> bool {
    matches!(failure, Failure::Refused(f) if f.code == DomainErrorCode::RevisionConflict)
}

// ---------------------------------------------------------------------------------------------
// Tasks (worker threads)

pub enum TaskResult {
    /// The complete text of one immutable instruction artifact.
    Text(String),
    /// The staged text and the exact `artifacts.save` frame that stores it.
    Prepared { frame: Vec<u8>, staged: PathBuf },
}

/// Reads the complete text of `artifact` through `artifacts.read` (paged by byte cursor, or a
/// verified stream for non-text bytes) and checks it against the reference's length and digest.
pub fn load_text(b: &dyn Backend, artifact: &ArtifactRef) -> Result<TaskOutput, String> {
    if artifact.byte_length.get() as u64 > MAX_TEXT_BYTES {
        return Err("The instruction text is larger than the editable limit.".into());
    }
    let bytes = ops::read_artifact_bytes(b, artifact)?;
    let text = String::from_utf8(bytes).map_err(|_| "The instruction text is not UTF-8.")?;
    Ok(TaskOutput::Instruction(TaskResult::Text(text)))
}

/// Stages `text` and builds the workspace `artifacts.save` frame that stores it. The frame is
/// submitted once and, if its outcome is unknown, resubmitted unchanged.
pub fn prepare_save(b: &dyn Backend, title: &str, text: &str) -> Result<TaskOutput, String> {
    use sha2::{Digest, Sha256};
    if !savable_text(text) {
        return Err("Instruction text must not be blank.".into());
    }
    let staged = b.stage_project_text(None, "md", text.as_bytes())?;
    let built = (|| {
        let ticket = b.mint_workspace_upload(&staged)?;
        let digest: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok::<_, String>(ops::save_workspace_artifact(
            b,
            ticket.as_str(),
            title,
            MEDIA_TYPE,
            &digest,
            text.len() as u64,
            &[],
        ))
    })();
    match built {
        Ok(frame) => Ok(TaskOutput::Instruction(TaskResult::Prepared {
            frame,
            staged,
        })),
        Err(e) => {
            crate::attachments::remove_owned(&staged, &b.scratch_dir());
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(revision: i64, approved: bool, labels: &[&str]) -> InstructionRecord {
        serde_json::from_value(json!({
            "id": "skill-1", "revision": revision.to_string(), "name": "lint",
            "scope": {"kind": "Workspace"},
            "content": {"artifactId": "art-1", "versionId": "ver-1",
                "sha256": "a".repeat(64), "byteLength": "3", "mediaType": "text/markdown"},
            "sourcePath": {"rootId": "skills-shared", "relative": "lint"},
            "approved": approved, "applicability": labels,
        }))
        .expect("record")
    }

    #[test]
    fn labels_parse_into_status() {
        let s = status(&[
            "origin:shared".into(),
            "state:approved".into(),
            "active".into(),
            "overridden".into(),
            "missing".into(),
            "worker".into(),
        ]);
        assert_eq!(s.origin, Origin::Shared);
        assert_eq!(s.state, State::Approved);
        assert!(s.active && s.missing && !s.disabled);
        assert_eq!(s.effective, Some(false));
        assert_eq!(s.other, vec!["worker".to_owned()]);
        let h = status(&[
            "origin:harness".into(),
            "effective".into(),
            "disabled".into(),
        ]);
        assert_eq!(h.origin, Origin::Harness);
        assert_eq!(h.effective, Some(true));
        assert!(h.disabled && !h.active);
        assert_eq!(h.state, State::Unknown);
        assert_eq!(status(&["origin:role".into()]).origin, Origin::Role);
    }

    #[test]
    fn latest_revision_is_the_highest_in_any_state() {
        let history = vec![
            rec(3, false, &["state:proposed"]),
            rec(5, false, &["state:rejected"]),
            rec(4, true, &["state:approved", "active"]),
        ];
        assert_eq!(latest_revision(&history), Some(5));
        assert_eq!(latest_revision(&[]), None);
        assert!(!restorable(&history[0]));
        assert!(!restorable(&history[2]), "already active");
        assert!(restorable(&rec(1, true, &["state:approved"])));
    }

    #[test]
    fn only_an_observed_disk_change_awaiting_confirmation_is_confirmable() {
        let observed = rec(2, false, &["state:draft", "awaiting-confirmation"]);
        assert!(confirmable(&observed) && !restorable(&observed));
        assert!(record_status(&observed).awaiting_confirmation);
        assert!(
            !confirmable(&rec(3, false, &["state:draft"])),
            "an agent draft"
        );
        let active = rec(
            1,
            true,
            &["state:approved", "active", "disk-change-pending"],
        );
        assert!(!confirmable(&active) && record_status(&active).disk_change_pending);
    }

    #[test]
    fn the_current_revision_of_a_history_is_the_active_one_else_the_newest() {
        let history = vec![
            rec(5, false, &["state:draft"]),
            rec(4, true, &["state:approved", "active"]),
        ];
        assert_eq!(current_in(&history).map(|r| r.revision.get()), Some(4));
        let drafts = vec![
            rec(1, false, &["state:draft"]),
            rec(2, false, &["state:draft"]),
        ];
        assert_eq!(current_in(&drafts).map(|r| r.revision.get()), Some(2));
        assert!(current_in(&[]).is_none());
    }

    #[test]
    fn location_names_the_root_and_directory() {
        let r = rec(1, true, &[]);
        assert_eq!(location(&r).as_deref(), Some("~/.agents/skills/lint"));
    }

    #[test]
    fn a_history_row_says_who_made_it_and_how_its_approval_ended() {
        let mut row = serde_json::to_value(rec(2, false, &["state:proposed"])).unwrap();
        assert_eq!(made_by(&rec(2, false, &[])), None);
        row["author"] = json!("agent-a");
        row["sessionId"] = json!("session-a");
        row["approvalOutcome"] = json!("Pending");
        let row: InstructionRecord = serde_json::from_value(row).unwrap();
        assert_eq!(
            made_by(&row).unwrap(),
            "Made by agent-a in session session-a"
        );
        assert_eq!(approval_outcome(&row), Some("approval pending"));
        assert_eq!(learned_from(&row), None);
        let mut row = serde_json::to_value(&row).unwrap();
        row["lessonIds"] = json!(["claim-a", "claim-b"]);
        let row: InstructionRecord = serde_json::from_value(row).unwrap();
        assert_eq!(learned_from(&row).unwrap(), "From lessons claim-a, claim-b");
        assert_eq!(approval_outcome(&rec(1, true, &[])), None);
    }

    #[test]
    fn bodies_use_camel_case_and_decimal_revisions() {
        let body = |input: Option<In>| input.expect("a typed input").body().expect("a body");
        let content: ArtifactRef = rec(1, true, &[]).content;
        let b = body(draft(
            Kind::Skill,
            None,
            Some(("skill-1", 7)),
            "lint",
            &content,
        ));
        assert_eq!(b["instructionId"], "skill-1");
        assert_eq!(b["expectedRevision"], "7");
        assert_eq!(b["scope"]["kind"], "Workspace");
        assert_eq!(b["content"]["artifactId"], "art-1");
        let new = body(draft(Kind::Role, None, None, "fresh", &content));
        assert!(new.get("instructionId").is_none() && new.get("expectedRevision").is_none());
        let scoped = body(draft(
            Kind::Skill,
            Some("project-a"),
            None,
            "fresh",
            &content,
        ));
        assert_eq!(
            scoped["scope"],
            json!({"kind": "Project", "projectId": "project-a"})
        );
        let r = body(rollback(Kind::Role, "role-worker", 4, 1));
        assert_eq!(r["expectedRevision"], "4");
        assert_eq!(r["targetRevision"], "1");
        let d = body(discover(None, Some("c1")));
        assert_eq!(d["page"]["limit"], json!(PAGE));
        assert!(d["page"]["limit"].is_u64(), "page limit is a JSON integer");
        assert_eq!(d["page"]["cursor"], "c1");
        assert_eq!(d["rootIds"], json!([]));
        assert_eq!(d["scope"]["kind"], "Workspace");
        assert_eq!(
            body(discover(Some("project-a"), None))["scope"]["projectId"],
            "project-a"
        );
        assert_eq!(body(read(Kind::Skill, "x", Some(2)))["revision"], "2");
        assert!(body(read(Kind::Role, "x", None)).get("revision").is_none());
        assert_eq!(body(read_resources("x", 3, None))["revision"], "3");
        assert_eq!(
            body(history(Kind::Skill, "x", None))["page"]["limit"],
            json!(PAGE)
        );
    }

    #[test]
    fn role_ids_are_deterministic() {
        assert_eq!(role_id(AgentRole::Worker), "role-worker");
        assert_eq!(role_id(AgentRole::CodeReviewer), "role-codeReviewer");
    }

    #[test]
    fn names_and_text_are_checked_before_saving() {
        assert!(valid_skill_name("lint-rules"));
        for bad in ["", " x", "a/b", "a\\b", "..", ".", "C:x"] {
            assert!(!valid_skill_name(bad), "{bad:?}");
        }
        assert!(!savable_text("  \n\t"));
        assert!(savable_text("# Do it"));
    }
}
