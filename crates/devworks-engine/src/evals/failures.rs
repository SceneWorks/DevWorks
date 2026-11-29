//! Native review of sampled eval failures. Ordinary shared Knowledge commands own both drafts.
use super::{EvalSupervisor, scope};
use crate::{runtime::Runtime, store};
use devworks_core::{
    context::{InvocationContext, PrincipalKind},
    fingerprint::canonical_digest,
    gateway::CommandOutcome,
    ports::storage::{ConfigScope, StorageError, WriteOptions, read_snapshot},
    protocol::{
        Id, ProjectId,
        provider::Digest,
        records::{EvalSubjectKind, EvalSubjectRef},
    },
    services::{
        approvals::requests,
        evals::{
            failure_review::{
                self, Assessment, CandidateDraft, FailureSample, FailureSelection, ReviewedFailure,
            },
            monitor,
        },
    },
};
use serde_json::json;

impl EvalSupervisor {
    pub async fn inspect_failing_instance(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        subject: EvalSubjectRef,
        selection: FailureSelection,
    ) -> Result<FailureSample, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |read| {
            scope::authorize(read, &ctx)?;
            scope::project(read, &ctx, &project)?;
            failure_review::inspect(read, &project, &selection, &subject)
        })
        .await
    }

    /// Bind an explicit native review to exactly the evidence the reviewer inspected.
    pub async fn review_failing_instance(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        subject: EvalSubjectRef,
        selection: FailureSelection,
        reviewed: Digest,
        assessment: Assessment,
        rationale: String,
    ) -> Result<ReviewedFailure, StorageError> {
        for _ in 0..8 {
            let owner = ctx.clone();
            let (sample, through) = {
                let project = project.clone();
                let subject = subject.clone();
                let owner = owner.clone();
                let selection = selection.clone();
                let reviewed = reviewed.clone();
                store::read(&self.store, move |read| {
                    scope::authorize(read, &owner)?;
                    scope::project(read, &owner, &project)?;
                    let sample = failure_review::inspect(read, &project, &selection, &subject)?;
                    if sample.fingerprint != reviewed {
                        return Err(StorageError::InvalidRecord(
                            "failure sample changed since inspection".into(),
                        ));
                    }
                    Ok((sample, read.stamp().committed_sequence))
                })
                .await?
            };
            let project = project.clone();
            let subject = subject.clone();
            let rationale = rationale.clone();
            let write = store::write(&self.store, WriteOptions::host_state(), move |tx| {
                if tx.committed_sequence()? != through {
                    return Err(StorageError::Busy);
                }
                failure_review::record_assessment(
                    tx, &owner, &project, &subject, &sample, assessment, rationale,
                )
            })
            .await;
            match write {
                Err(StorageError::Busy) => tokio::task::yield_now().await,
                other => return other,
            }
        }
        Err(StorageError::Busy)
    }
}

#[derive(Clone)]
pub struct ImprovementDrafts {
    pub project: ProjectId,
    pub reviews: Vec<Id>,
    pub general: CandidateDraft,
    pub local: CandidateDraft,
    /// Recorded native trial runs. The owning suite names their frozen cases and origins.
    pub general_validation: Vec<(ProjectId, Id)>,
    pub local_validation: Vec<(ProjectId, Id)>,
}

impl Runtime {
    /// Bound agents use their ordinary selected result queries for these particular sources.
    /// Knowledge still authorizes each resulting write as the same agent.
    fn authorize_drafting_agent(
        &self,
        ctx: &InvocationContext,
        drafts: &ImprovementDrafts,
    ) -> Result<i64, StorageError> {
        use devworks_core::{
            protocol::results::DomainQueryReply, services::evals::comparison::WorkSource,
        };
        let (revision, sources) = read_snapshot(&**self.store(), &Default::default(), |read| {
            if ctx.project_id() != Some(&drafts.project)
                || ctx.store_id() != &read.stamp().store_id
                || ctx.restore_epoch().get() != read.stamp().restore_epoch
            {
                return Err(StorageError::ScopeDenied);
            }
            let binding = read
                .authority()
                .principal(ctx.principal())?
                .filter(|b| {
                    b.active
                        && b.kind == PrincipalKind::Agent
                        && b.project_id.as_ref().is_none_or(|p| p == &drafts.project)
                })
                .ok_or(StorageError::ScopeDenied)?;
            let mut sources = Vec::new();
            for id in &drafts.reviews {
                let row = read
                    .evals()
                    .eval_evidence(&drafts.project, id, "failure/review")?
                    .ok_or(StorageError::ScopeDenied)?;
                let stored: ReviewedFailure =
                    serde_json::from_value(row).map_err(|_| StorageError::ScopeDenied)?;
                if stored.id != *id || stored.project != drafts.project {
                    return Err(StorageError::ScopeDenied);
                }
                sources.push(stored.selection.source);
            }
            Ok((binding.revision, sources))
        })?;
        for source in sources {
            let (op, mut body) = match source {
                WorkSource::Session { session_id } => {
                    ("evals.results", json!({"sessionId":session_id}))
                }
                WorkSource::McpCommand {
                    project_id,
                    command_id,
                } => (
                    "evals.mcp_results",
                    json!({"projectId":project_id,"commandId":command_id}),
                ),
                WorkSource::NativeTrial { .. } => return Err(StorageError::ScopeDenied),
            };
            body["kind"] = json!(op);
            body["page"] = json!({"limit":1});
            let revision = devworks_core::registry::find(op)
                .and_then(|r| r.revisions.iter().max())
                .ok_or(StorageError::ScopeDenied)?;
            let query = json!({"protocol":"1.0-draft.1","schemaRevision":revision.0,"mode":"Query","queryId":"eval-failure-draft-source","body":body});
            if !matches!(
                self.query(ctx, op, query.to_string().as_bytes()),
                Ok(DomainQueryReply::Result { .. })
            ) {
                return Err(StorageError::ScopeDenied);
            }
        }
        Ok(revision)
    }

    /// Native drafting action. Each command is idempotent, so retry after either delivery
    /// returns the same two Knowledge receipts. Project-confined actors cannot read foreign
    /// validation runs. Neither draft changes the measured subject.
    pub fn draft_eval_improvements(
        &self,
        ctx: &InvocationContext,
        drafts: ImprovementDrafts,
    ) -> Result<[CommandOutcome; 2], StorageError> {
        let bad = |s: &str| StorageError::InvalidRecord(s.to_owned());
        if [&drafts.general, &drafts.local].iter().any(|draft| {
            draft.subject.name.0.trim().is_empty()
                || draft.edit.trim().is_empty()
                || draft.rationale.trim().is_empty()
        }) || !(2..=32).contains(&drafts.reviews.len())
            || drafts.general_validation.len() > 128
            || drafts.local_validation.len() > 128
            || !matches!(
                drafts.general.subject.kind,
                EvalSubjectKind::Role | EvalSubjectKind::Skill
            )
            || !matches!(
                drafts.local.subject.kind,
                EvalSubjectKind::Convention | EvalSubjectKind::LessonRule
            )
        {
            return Err(bad(
                "recurrence requires sampled failures and separate general instruction and project Knowledge or convention drafts",
            ));
        }
        let drafter = match ctx.principal_kind() {
            PrincipalKind::Human => None,
            PrincipalKind::Agent => Some((
                ctx.principal().clone(),
                self.authorize_drafting_agent(ctx, &drafts)?,
            )),
            _ => return Err(StorageError::ScopeDenied),
        };
        let frames = read_snapshot(&**self.store(), &Default::default(), |read| {
            if drafter.is_none() {
                scope::authorize(read, ctx)?;
                scope::project(read, ctx, &drafts.project)?;
            }
            let mut reviews = Vec::new();
            let mut sources = std::collections::BTreeSet::new();
            let mut common = None;
            for id in &drafts.reviews {
                let row = read
                    .evals()
                    .eval_evidence(&drafts.project, id, "failure/review")?
                    .ok_or(StorageError::ScopeDenied)?;
                let review: ReviewedFailure =
                    serde_json::from_value(row).map_err(|_| bad("invalid stored review"))?;
                let latest = read.configuration().current(
                    &ConfigScope::Project(drafts.project.clone()),
                    &format!("eval.failure.assessment.{}", review.fingerprint.as_str()),
                )?;
                if latest
                    .as_ref()
                    .is_none_or(|entry| entry.body["review"] != json!(id))
                {
                    return Err(bad("A later failure assessment supersedes this review"));
                }
                if review.id != *id
                    || review.project != drafts.project
                    || review.assessment != Assessment::ObservedBehavior
                {
                    return Err(bad(
                        "a grader defect or unconfirmed failure cannot become an improvement",
                    ));
                }
                let sample = failure_review::inspect(
                    read,
                    &drafts.project,
                    &review.selection,
                    &review.subject,
                )?;
                if sample.fingerprint != review.fingerprint {
                    return Err(bad("reviewed failure source or measurement changed"));
                }
                let identity = json!([
                    review.subject,
                    review.selection.check,
                    review.rule,
                    review.measurement
                ]);
                if common
                    .as_ref()
                    .is_some_and(|existing| existing != &identity)
                {
                    return Err(bad("reviews concern different rules or measurements"));
                }
                common = Some(identity);
                let location = json!([review.selection.source, review.selection.step]);
                if !sources.insert(location.to_string()) {
                    return Err(bad("reviews must sample distinct failure instances"));
                }
                reviews.push(review);
            }
            let prepare = |draft: &CandidateDraft, general, receipts: &[(ProjectId, Id)]| {
                for (project, _) in receipts {
                    if drafter.is_some() {
                        if project != &drafts.project {
                            return Err(StorageError::ScopeDenied);
                        }
                    } else {
                        scope::project(read, ctx, project)?;
                    }
                }
                let mut draft = draft.clone();
                if let Some((project, id)) = receipts.first() {
                    let receipt = devworks_core::services::evals::trial::load_receipt(
                        read.evals(),
                        project,
                        id,
                    )?
                    .ok_or_else(|| bad("Missing candidate validation record"))?;
                    if draft
                        .source_id
                        .as_ref()
                        .is_some_and(|i| i != &receipt.subject)
                        || draft
                            .candidate
                            .as_ref()
                            .is_some_and(|r| r != &receipt.subject_revision)
                    {
                        return Err(bad("Candidate identity does not match its validation"));
                    }
                    draft.source_id = Some(receipt.subject.clone());
                    draft.candidate = Some(receipt.subject_revision.clone());
                    if general {
                        let raw = devworks_core::fingerprint::sha256_hex(draft.edit.as_bytes());
                        let instruction = read.instructions().instruction_revision(
                            &receipt.subject,
                            receipt.subject_revision.revision.get(),
                        )?;
                        let role_setting = matches!(draft.subject.kind, EvalSubjectKind::Role)
                            && devworks_core::settings::catalog::AgentRole::parse(
                                &draft.subject.name.0,
                            )
                            .is_some()
                            && canonical_digest(&json!(draft.edit)).ok().as_deref()
                                == Some(receipt.subject_revision.content.as_str());
                        if !instruction.is_some_and(|r| {
                            r.content_digest == receipt.subject_revision.content.as_str()
                                && r.content["sha256"] == raw
                        }) && !role_setting
                        {
                            return Err(bad(
                                "Validated general instruction bytes differ from the proposed edit",
                            ));
                        }
                    }
                }
                let (mut suites, mut unknown) = monitor::suites_and_unbound_cases(
                    read,
                    &ConfigScope::Project(drafts.project.clone()),
                    &draft.subject,
                )?;
                if general
                    && let Some(review) = reviews.first()
                    && json!(review.subject) != json!(draft.subject)
                {
                    let (motivating_suites, unbound) = monitor::suites_and_unbound_cases(
                        read,
                        &ConfigScope::Project(drafts.project.clone()),
                        &review.subject,
                    )?;
                    unknown += unbound;
                    for suite in motivating_suites {
                        if !suites.iter().any(|s| s.snapshot.id == suite.snapshot.id) {
                            suites.push(suite);
                        }
                    }
                }
                let validation = failure_review::case_validation(
                    read.evals(),
                    &drafts.project,
                    &suites,
                    unknown,
                    &draft,
                    receipts,
                )?;
                if general
                    && validation.applicable_other_project
                    && validation.status != "validated_on_other_project"
                {
                    return Err(bad(
                        "This general proposal requires a successful case from another project in its current applicable suites",
                    ));
                }
                if general
                    && (validation.status == "requires_motivating_project_validation"
                        || !validation.failed_receipts.is_empty())
                {
                    return Err(bad(
                        "The candidate requires a successful current validation before this general proposal can be drafted",
                    ));
                }
                let args = failure_review::proposal_input(
                    &drafts.project,
                    &draft,
                    general,
                    &reviews,
                    &validation,
                )?;
                let value = json!(args);
                let key = canonical_digest(&json!(["eval-improvement", general, &value]))
                    .map_err(|_| bad("draft request key"))?;
                let binding = devworks_core::registry::find("knowledge.record")
                    .and_then(|d| d.revisions.iter().max())
                    .ok_or_else(|| bad("Knowledge command unavailable"))?;
                let frame = requests::frame("knowledge.record", binding.0, &value, &key)
                    .map_err(|_| bad("invalid knowledge draft request"))?;
                let mut subjects = vec![draft.subject.clone()];
                if let Some(review) = reviews.first()
                    && json!(review.subject) != json!(draft.subject)
                {
                    subjects.push(review.subject.clone());
                }
                Ok::<_, StorageError>((
                    frame,
                    monitor::EvalWriteFence::draft(
                        read,
                        &drafts.project,
                        &reviews,
                        &subjects,
                        drafter.clone(),
                    )?,
                ))
            };
            Ok([
                prepare(&drafts.general, true, &drafts.general_validation)?,
                prepare(&drafts.local, false, &drafts.local_validation)?,
            ])
        })?;
        Ok(frames.map(|(frame, fence)| {
            self.command(
                &ctx.with_eval_write_fence(fence),
                "knowledge.record",
                frame.to_string().as_bytes(),
            )
        }))
    }
}
