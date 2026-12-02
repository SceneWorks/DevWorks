//! The business owner of saved `skills.rollback` / `roles.rollback` approvals: the reviewed
//! content of an agent proposal and the exact binding the replayed activation must match.
use super::{InstructionService, event_in, invalid, target_kind};
use crate::admission::DecodedRequest;
use crate::context::InvocationContext;
use crate::operations::{OperationInput, roles as role_ops, skills as skill_ops};
use crate::ports::Preparation;
use crate::ports::storage::{
    InstructionKind, InstructionOrigin, InstructionRead, InstructionRevisionState,
    StoredInstructionItem, StoredInstructionRevision, WriteTransaction,
};
use crate::protocol::{DomainErrorCode, Id};
use crate::services::approvals::OwnerPreview;
use crate::services::kernel::{Failure, Refusal};
use serde_json::{Value, json};

/// The reviewed contents and binding of one proposed revision.
pub(crate) fn preview(
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
    proposal_id: &Id,
    expected: i64,
    shadows: Option<&str>,
) -> OwnerPreview {
    let kind = target_kind(item.kind);
    let name = target.origin["packageOrigin"]["contributionId"]
        .as_str()
        .unwrap_or(&item.name);
    OwnerPreview {
        // A confined draft is reviewed in its own project, where alone it is visible.
        scope: target.confined_project.clone().map_or_else(
            || item.scope.clone(),
            crate::ports::storage::ConfigScope::Project,
        ),
        target_id: item.id.clone(),
        target_revision: target.revision,
        summary: format!(
            "Review {kind} {} revision {} before it can become active{}",
            name,
            target.revision,
            shadows.map_or(String::new(), |name| format!(
                "; in this project it shadows workspace skill {name}"
            )),
        ),
        reviewed: json!({
            "artifact": target.content,
            "instruction": {
                "id": item.id.as_str(), "kind": item.kind.as_str(), "name": name,
                "origin": item.origin.as_str(), "sourcePath": item.source_path,
                "activeRevision": item.active_revision,
            },
            "revision": target.revision,
            "contentDigest": target.content_digest,
            "resources": target.resources,
            "origin": target.origin,
            "author": target.author.0.as_str(),
            "shadows": shadows.map(|name| format!("workspace skill {name}")),
            "effect": if item.kind == InstructionKind::Suite {
                "Activation only: the suite changes how the subjects it measures are graded and grants no tool, permission or scope; it changes no subject."
            } else {
                "Activation only: a skill or role instruction grants no tool, permission or scope."
            },
        }),
        binding: binding(item, target, proposal_id, expected),
    }
}
fn binding(
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
    proposal_id: &Id,
    expected: i64,
) -> Value {
    let mut binding = json!({
        "source": "Instruction",
        "instructionId": item.id.as_str(),
        "kind": item.kind.as_str(),
        "targetRevision": target.revision,
        "expectedRevision": expected,
        "contentDigest": target.content_digest,
        "proposalId": proposal_id.as_str(),
    });
    if item.origin == InstructionOrigin::Package {
        binding["packageOrigin"] = target.origin["packageOrigin"].clone();
    }
    binding
}
/// Whether a stored approval binding names exactly this item, revision, content and proposal.
pub(crate) fn binding_matches(
    stored: &Value,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
    proposal: &Id,
) -> bool {
    stored["source"] == "Instruction"
        && stored["instructionId"] == item.id.as_str()
        && stored["kind"] == item.kind.as_str()
        && stored["targetRevision"] == target.revision
        && stored["contentDigest"] == target.content_digest.as_str()
        && stored["proposalId"] == proposal.as_str()
        && (item.origin != InstructionOrigin::Package
            || stored["packageOrigin"] == target.origin["packageOrigin"])
}

struct Request<'a> {
    kind: InstructionKind,
    id: &'a Id,
    expected: i64,
    target: i64,
    proposal: &'a Id,
}
fn request(request: &DecodedRequest) -> Result<Request<'_>, Failure> {
    let (kind, id, expected, target, proposal) = match &request.input {
        OperationInput::Skills(skill_ops::Input::Rollback(i)) => (
            InstructionKind::Skill,
            &i.instruction_id,
            i.expected_revision.get(),
            i.target_revision.get(),
            i.proposal_id.as_ref(),
        ),
        OperationInput::Roles(role_ops::Input::Rollback(i)) => (
            InstructionKind::Role,
            &i.instruction_id,
            i.expected_revision.get(),
            i.target_revision.get(),
            i.proposal_id.as_ref(),
        ),
        OperationInput::Evals(crate::operations::evals::Input::ActivateSuite(i)) => (
            InstructionKind::Suite,
            &i.suite_id,
            i.expected_revision.get(),
            i.target_revision.get(),
            i.proposal_id.as_ref(),
        ),
        _ => return Err(invalid("saved_activation")),
    };
    Ok(Request {
        kind,
        id,
        expected,
        target,
        proposal: proposal.ok_or_else(|| invalid("saved_activation"))?,
    })
}
fn current(
    read: &dyn InstructionRead,
    ctx: &InvocationContext,
    r: &Request<'_>,
) -> Result<(StoredInstructionItem, StoredInstructionRevision), Failure> {
    let item = super::visible_item(read, ctx, r.id, r.kind)?;
    let target = super::visible_revision(read, ctx, &item, r.target)?;
    Ok((item, target))
}
pub(super) fn expected_revision(
    read: &dyn InstructionRead,
    ctx: &InvocationContext,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<i64, Failure> {
    if item.origin == InstructionOrigin::Package {
        super::package_suites::latest_for_review(read, item, target)
    } else {
        super::visible_latest(read, ctx, item)
    }
}

fn changed(id: &Id) -> Failure {
    Refusal::new(
        DomainErrorCode::SourceChanged,
        "instruction_proposal",
        Some(id.clone()),
    )
    .into()
}

impl InstructionService {
    /// Owner attestation for a saved activation: the actual current target and contents.
    pub fn approval_preview(
        &self,
        ctx: &InvocationContext,
        decoded: &DecodedRequest,
        env: &Preparation<'_>,
    ) -> Result<OwnerPreview, Failure> {
        let r = request(decoded)?;
        let (item, target, latest, shadows) = env.read(|read| {
            Ok((|| {
                let ctx = &super::effective_ctx(ctx, read.sessions())?;
                let (item, target) = current(read.instructions(), ctx, &r)?;
                super::package_suites::require_current(
                    read.packages(),
                    ctx,
                    &item,
                    &target,
                    decoded.revision.0,
                )?;
                let latest = expected_revision(read.instructions(), ctx, &item, &target)?;
                let shadows = shadowed_workspace_skill(read.instructions(), &item)?;
                Ok::<_, Failure>((item, target, latest, shadows))
            })())
        })??;
        if !matches!(
            target.state,
            InstructionRevisionState::Draft | InstructionRevisionState::Proposed
        ) || latest != r.expected
        {
            return Err(changed(&item.id));
        }
        Ok(preview(
            &item,
            &target,
            r.proposal,
            r.expected,
            shadows.as_deref(),
        ))
    }
    /// The reviewed binding still describes the current item and revision.
    pub fn validate_approval(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        decoded: &DecodedRequest,
        reviewed: &OwnerPreview,
    ) -> Result<(), Failure> {
        let r = request(decoded)?;
        let ctx = &super::effective_ctx(ctx, tx.sessions())?;
        let (item, target) = current(tx.instructions(), ctx, &r)?;
        super::package_suites::require_current(
            tx.packages(),
            ctx,
            &item,
            &target,
            decoded.revision.0,
        )?;
        if expected_revision(tx.instructions(), ctx, &item, &target)? != r.expected
            || preview(&item, &target, r.proposal, r.expected, None).binding != reviewed.binding
        {
            return Err(changed(&item.id));
        }
        Ok(())
    }
    /// A human decision over a proposal: a rejection leaves the active revision unchanged and
    /// records the outcome on the revision. Approval itself activates nothing; the replayed
    /// activation does, under its original actor and current authority.
    pub fn decide_approval(
        &self,
        tx: &mut dyn WriteTransaction,
        human: &InvocationContext,
        decoded: &DecodedRequest,
        reviewed: &OwnerPreview,
        approve: bool,
    ) -> Result<(), Failure> {
        let r = request(decoded)?;
        let Some(item) = tx.instructions().instruction_item(r.id)? else {
            return Ok(());
        };
        let Some(target) = tx.instructions().instruction_revision(&item.id, r.target)? else {
            return Ok(());
        };
        if !binding_matches(&reviewed.binding, &item, &target, r.proposal) {
            return if approve {
                Err(changed(&item.id))
            } else {
                Ok(())
            };
        }
        let mut item = item;
        item.version += 1;
        item.updated_at_ms = tx.now_ms();
        if !approve && target.state == InstructionRevisionState::Proposed {
            tx.instructions().update_instruction_item(&item)?;
            let now = tx.now_ms();
            tx.instructions().set_instruction_revision_state(
                &item.id,
                target.revision,
                InstructionRevisionState::Proposed,
                InstructionRevisionState::Rejected,
                target.approval_id.as_ref(),
                Some(now),
            )?;
            event_in(
                tx,
                human.principal(),
                &item,
                target.confined_project.as_ref(),
                "InstructionProposalRejected",
                json!({"revision": target.revision, "approvalId": target.approval_id.as_ref().map(Id::as_str)}),
            )
            .map_err(Failure::from)?;
        } else if approve {
            tx.instructions().update_instruction_item(&item)?;
            event_in(
                tx,
                human.principal(),
                &item,
                target.confined_project.as_ref(),
                "InstructionProposalApproved",
                json!({"revision": target.revision, "approvalId": target.approval_id.as_ref().map(Id::as_str)}),
            )
            .map_err(Failure::from)?;
        }
        Ok(())
    }
}

/// The workspace skill a project skill takes over from, if one is in effect under its name.
pub(crate) fn shadowed_workspace_skill(
    read: &dyn crate::ports::storage::InstructionRead,
    item: &StoredInstructionItem,
) -> Result<Option<String>, crate::ports::storage::StorageError> {
    use super::queries::{Standing, skill_items_in};
    if item.kind != InstructionKind::Skill
        || !matches!(item.scope, crate::ports::storage::ConfigScope::Project(_))
    {
        return Ok(None);
    }
    let name = super::skill_name_key(&item.name);
    Ok(skill_items_in(read, None)?
        .into_iter()
        .find(|(i, standing)| {
            *standing == Standing::Effective && super::skill_name_key(&i.name) == name
        })
        .map(|(i, _)| i.name))
}

impl crate::services::approvals::SavedOperationOwners for InstructionService {
    fn supports(&self, operation: &str) -> bool {
        matches!(
            operation,
            "skills.rollback" | "roles.rollback" | "evals.activate_suite"
        )
    }
    fn prepare(
        &self,
        ctx: &crate::context::InvocationContext,
        request: &crate::admission::DecodedRequest,
        env: &crate::ports::Preparation<'_>,
    ) -> Result<crate::services::approvals::OwnerPreview, crate::services::kernel::Failure> {
        self.approval_preview(ctx, request, env)
    }
    fn validate(
        &self,
        tx: &mut dyn crate::ports::storage::WriteTransaction,
        ctx: &crate::context::InvocationContext,
        request: &crate::admission::DecodedRequest,
        preview: &crate::services::approvals::OwnerPreview,
    ) -> Result<(), crate::services::kernel::Failure> {
        self.validate_approval(tx, ctx, request, preview)
    }
    fn decide_source(
        &self,
        tx: &mut dyn crate::ports::storage::WriteTransaction,
        human: &crate::context::InvocationContext,
        request: &crate::admission::DecodedRequest,
        preview: &crate::services::approvals::OwnerPreview,
        approve: bool,
    ) -> Result<(), crate::services::kernel::Failure> {
        // A review sealed into evidence is decided over its complete original binding.
        let expanded = if approve {
            crate::services::approvals::review_evidence::expand(tx.artifacts(), preview)?
        } else {
            crate::services::approvals::review_evidence::expand_historical(preview)?
        };
        self.decide_approval(tx, human, request, &expanded, approve)
    }
}
