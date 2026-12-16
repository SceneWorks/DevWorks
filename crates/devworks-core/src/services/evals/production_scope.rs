//! Host observations captured at the native send gate. Only the bound decision and
//! delivered source identities leave the gate. A missing receipt is unknown coverage.
use super::{
    adoption::{self, Reader},
    applicability::{self, DecisionContext, RouteBinding},
    policy::{self, Policy},
    production_tools,
};
use crate::{
    context::InvocationContext,
    fingerprint::sha256_hex,
    ports::{AuthorityFence, storage::*},
    protocol::{
        Id, ProjectId,
        provider::{Digest, InferencePurpose},
    },
    providers::recording::{RecordedProviderContext, SkillDisposition},
    services::{instructions, settings::role_instructions},
    settings::catalog::AgentRole,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const SENT: &str = "optimization/production-delivery-v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub id: Id,
    pub baseline: Digest,
    pub run: Option<Id>,
    pub generation: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dream_run: Option<Id>,
    pub decision: DecisionContext,
    pub build: Digest,
    pub inputs: Digest,
    pub route: RouteBinding,
    pub sources: Vec<Source>,
}

impl Source {
    fn baseline(id: Id, baseline: Digest) -> Self {
        Self {
            id,
            baseline,
            run: None,
            generation: 0,
        }
    }

    fn approved(
        read: &dyn EvalRead,
        d: &DecisionContext,
        source: &Id,
    ) -> Result<Option<Self>, StorageError> {
        let (generation, active) = applicability::head(read, &d.project, source)?;
        Ok(active
            .filter(|a| a.candidate.is_some() && a.scope.allows(d))
            .map(|a| Self {
                id: source.clone(),
                baseline: a.baseline,
                run: Some(a.run),
                generation,
            }))
    }
}

pub fn record(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    attempt: &StoredInferenceAttempt,
    purpose: &InferencePurpose,
    material: Option<&RecordedProviderContext>,
    fences: &[AuthorityFence],
    tools: &[crate::providers::PreparedTool],
) -> Result<(), StorageError> {
    let Some(project) = ctx.project_id().filter(|p| {
        attempt.project_id.as_ref() == Some(*p) && &attempt.actor_id == ctx.principal()
    }) else {
        return Ok(());
    };
    let Some(build) = tx.running_image() else {
        return Ok(());
    };
    let mut dream_run = None;
    let decision = match purpose {
        InferencePurpose::Dreaming => tx
            .dreaming()?
            .dream_live_run(&KnowledgeScope::Project(project.clone()))?
            .filter(|r| fences.iter().any(|f| matches!(f,
                AuthorityFence::DreamingSweep {run, generation, request}
                    if run == &r.id && *generation == r.generation && request == &attempt.request_id)))
            .and_then(|r| {
                let decision = policy::dream_decision(&r, ctx, attempt)?;
                dream_run = Some(r.id);
                Some(decision)
            }),
        InferencePurpose::Planning
        | InferencePurpose::Implementation
        | InferencePurpose::Review
            if ctx.assignment_id() == attempt.assignment_id.as_ref()
                && ctx.session_id() == attempt.session_id.as_ref() =>
        {
            let phase = match purpose {
                InferencePurpose::Planning => "planning",
                InferencePurpose::Implementation => "implementation",
                _ => "review",
            };
            applicability::assignment_decision_in(tx, ctx, Some(phase))?
        }
        _ => None,
    };
    let Some(d) = decision.filter(|d| {
        d.connection == attempt.connection_id && d.context.model == attempt.catalog_model_id
    }) else {
        return Ok(());
    };
    if let Some(session) = &attempt.session_id
        && tx
            .evals()
            .eval_evidence(project, session, "trial/session-attestation")?
            .is_some()
    {
        return Ok(());
    }
    let Some(model) = tx
        .router()
        .route_model(&d.context.model)?
        .filter(|m| m.enabled)
    else {
        return Ok(());
    };
    let Some(connection) = tx.router().connection(&d.connection)?.filter(|c| c.enabled) else {
        return Ok(());
    };
    let route = RouteBinding {
        model: model.id,
        model_revision: model.revision,
        connection: d.connection,
        connection_revision: connection.revision,
        account_revision: connection.account_revision,
    };
    let mut sources = Vec::new();
    if let Some(body) = tx
        .evals()
        .eval_evidence(project, &attempt.attempt_id, policy::SENT)?
    {
        let applied: policy::Applied =
            serde_json::from_value(body).map_err(|_| StorageError::ViewUnavailable)?;
        if applied.context != d.context {
            return Ok(());
        }
        if let Some(s) = Source::approved(tx.evals(), &d.context, &Policy::source())?
            && applied.revision == s.generation
        {
            sources.push(s);
        }
    } else {
        sources.push(Source::baseline(Policy::source(), Policy::baseline()));
    }
    if let Some(input) = material {
        for f in fences {
            let id = match f {
                AuthorityFence::ScopedRole { witness } => &witness.source,
                AuthorityFence::ScopedLesson { witness }
                    if input.lessons.iter().any(|l| l.claim_id == witness.claim) =>
                {
                    &witness.claim
                }
                AuthorityFence::ScopedSkill { witness }
                    if input.sources.iter().any(|s| {
                        s.skill.instruction_id == witness.source
                            && matches!(s.disposition, SkillDisposition::Included)
                    }) =>
                {
                    &witness.source
                }
                _ => continue,
            };
            if let Some(s) = Source::approved(tx.evals(), &d.context, id)? {
                sources.push(s);
            }
        }
        baseline_sources(tx, &d.context, input, &mut sources)?;
        if let Some(session) = &attempt.session_id {
            for (call, digest) in &input.tool_results {
                if let Some(event) = tx
                    .history()
                    .event(&production_tools::event_id(session, call, digest))?
                    && event.project_id.as_ref() == Some(project)
                    && event.aggregate_id == session.as_str()
                    && event.aggregate_kind == "eval_tool_source"
                    && let Some(value) = event.payload.get("scopedConvention")
                    && !value.is_null()
                {
                    let source: Source = serde_json::from_value(value.clone())
                        .map_err(|_| StorageError::ViewUnavailable)?;
                    if !sources.contains(&source) {
                        sources.push(source);
                    }
                }
            }
        }
    }
    let mut ids = std::collections::HashSet::new();
    if sources.iter().any(|s| !ids.insert(&s.id)) {
        // Historical tool output and the current catalog can carry different revisions.
        return Ok(());
    }
    let schemas: Vec<_> = tools
        .iter()
        .map(|tool| {
            (
                &tool.wire_name,
                &tool.capability_id,
                &tool.input_schema,
                &tool.schema,
                &tool.description,
            )
        })
        .collect();
    let inputs = Digest(
        crate::fingerprint::canonical_digest(&json!([
            schemas,
            material.map(|m| &m.repository_revisions)
        ]))
        .map_err(|_| StorageError::ViewUnavailable)?,
    );
    let body = json!(Delivery {
        inputs,
        dream_run,
        decision: d.context,
        build,
        route,
        sources
    });
    if let Some(old) = tx
        .evals()
        .eval_evidence(project, &attempt.attempt_id, SENT)?
    {
        return if old == body {
            Ok(())
        } else {
            Err(StorageError::Busy)
        };
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: attempt.attempt_id.clone(),
        key: SENT.into(),
        body,
        calibration: None,
    })
}

fn baseline_sources(
    tx: &mut dyn WriteTransaction,
    decision: &DecisionContext,
    input: &RecordedProviderContext,
    sources: &mut Vec<Source>,
) -> Result<(), StorageError> {
    let project = &decision.project;
    if let Some(role) = AgentRole::parse(decision.role.as_str())
        && let Ok(current) = role_instructions(tx.configuration(), role, Some(project))
        && (input.first_instruction_digest.as_ref() == Some(&sha256_hex(current.text.as_bytes()))
            || input.reviewer_rubric
                && matches!(role, AgentRole::PlanReviewer | AgentRole::CodeReviewer))
    {
        let id = instructions::role_item_id(role, &ConfigScope::from(&current.source.source_scope));
        if !sources.iter().any(|s| s.id == id) {
            let binding = applicability::role_binding(
                tx.instructions(),
                &id,
                &current.text,
                current.source.revision.get(),
            )?;
            sources.push(Source::baseline(id, binding));
        }
    }
    if !input.sources.is_empty() {
        let set = instructions::effective_skills_in(tx.instructions(), Some(project))?;
        for skill in &set.skills {
            if !sources.iter().any(|s| s.id == skill.instruction_id)
                && input.sources.iter().any(|s| {
                    s.skill.instruction_id == skill.instruction_id
                        && s.skill.revision.get() == skill.revision
                        && matches!(s.disposition, SkillDisposition::Included)
                })
                && let Some(binding) = instructions::scoped::binding(
                    &mut Reader::Write(tx),
                    project,
                    skill,
                    &set.digest,
                )?
            {
                sources.push(Source::baseline(skill.instruction_id.clone(), binding));
            }
        }
    }
    for l in &input.lessons {
        if !sources.iter().any(|s| s.id == l.claim_id)
            && let Some(row) = tx
                .knowledge()
                .knowledge_history_at(&l.claim_id, l.revision)?
        {
            let rev = adoption::revision(
                l.revision,
                &adoption::knowledge::rule_content(&row.snapshot),
            )?;
            sources.push(Source::baseline(
                l.claim_id.clone(),
                adoption::knowledge::delivery_binding(&l.claim_id, &rev)?,
            ));
        }
    }
    Ok(())
}

/// Discovery receives counts and immutable identifiers from measured production harm.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Feedback {
    pub run: Id,
    pub source: Id,
    pub revision: usize,
    pub groups: Vec<DecisionContext>,
    pub resource: super::comparison::rsi::Resource,
    pub baseline_tasks: usize,
    pub candidate_tasks: usize,
    pub capability: String,
}

const FEEDBACK: &str = "optimization/discovery-feedback-v1";
fn feedback_index() -> Id {
    Id::new("production-regression-opportunities").expect("static index")
}
fn feedback_key(i: usize) -> String {
    format!("{FEEDBACK}/{i}")
}

pub(crate) fn record_feedback(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    summary: &serde_json::Value,
) -> Result<(), StorageError> {
    if summary["project"] != json!(project)
        || summary["run"] != json!(run)
        || summary["regressed"] != true
        || summary["confounded"] != false
    {
        return Ok(());
    }
    let decode = || StorageError::ViewUnavailable;
    let source: Id = serde_json::from_value(summary["source"].clone()).map_err(|_| decode())?;
    let (revision, active) = applicability::head(tx.evals(), project, &source)?;
    let Some(active) = active.filter(|a| {
        &a.run == run
            && a.candidate.is_some()
            && !a.scope.groups.is_empty()
            && a.scope.groups.iter().all(|g| &g.project == project)
    }) else {
        return Ok(());
    };
    if summary["revision"] != json!(revision) {
        return Ok(());
    }
    let Some(plan) = tx
        .evals()
        .eval_evidence(project, run, "optimization/plan-v1")?
    else {
        return Ok(());
    };
    if plan["run"] != json!(run) || plan["contract"]["request"]["project"] != json!(project) {
        return Ok(());
    }
    let coverage = &summary["coverage"];
    let Some((baseline_tasks, candidate_tasks)) = counts(coverage) else {
        return Ok(());
    };
    let feedback = Feedback {
        run: run.clone(),
        source,
        revision,
        groups: active.scope.groups,
        resource: serde_json::from_value(summary["resource"].clone()).map_err(|_| decode())?,
        baseline_tasks,
        candidate_tasks,
        capability: plan["contract"]["capability"]
            .as_str()
            .ok_or_else(decode)?
            .into(),
    };
    // One discovery entry per approved run, even when later observations confirm harm.
    if tx.evals().eval_evidence(project, run, FEEDBACK)?.is_some() {
        return Ok(());
    }
    let index = feedback_index();
    let (n, _) = applicability::evidence_head(|i| {
        tx.evals().eval_evidence(project, &index, &feedback_key(i))
    })?;
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: run.clone(),
        key: FEEDBACK.into(),
        body: json!(feedback),
        calibration: None,
    })?;
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: index,
        key: feedback_key(n.checked_add(1).ok_or_else(decode)?),
        body: json!(run),
        calibration: None,
    })
}

fn counts(coverage: &serde_json::Value) -> Option<(usize, usize)> {
    let tasks = |k: &str| {
        usize::try_from(coverage[k].as_u64()?)
            .ok()
            .filter(|n| *n > 0)
    };
    Some((tasks("baselineTasks")?, tasks("candidateTasks")?))
}

pub(super) fn discovery(
    read: &dyn EvalRead,
    project: &ProjectId,
) -> Result<Vec<Feedback>, StorageError> {
    let index = feedback_index();
    let mut result = Vec::new();
    for i in 1.. {
        let Some(value) = read.eval_evidence(project, &index, &feedback_key(i))? else {
            break;
        };
        let run = serde_json::from_value(value).map_err(|_| StorageError::ViewUnavailable)?;
        let body = read
            .eval_evidence(project, &run, FEEDBACK)?
            .ok_or(StorageError::ViewUnavailable)?;
        let f: Feedback =
            serde_json::from_value(body).map_err(|_| StorageError::ViewUnavailable)?;
        if f.run != run || !f.groups.iter().all(|g| &g.project == project) {
            return Err(StorageError::ScopeDenied);
        }
        result.push(f);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feedback_requires_observed_tasks_in_both_cohorts() {
        assert_eq!(
            counts(&json!({"baselineTasks":4,"candidateTasks":2})),
            Some((4, 2))
        );
        for missing in [
            json!({}),
            json!({"candidateTasks":3}),
            json!({"baselineTasks":2,"candidateTasks":0}),
        ] {
            assert_eq!(counts(&missing), None);
        }
    }
}
