//! Scoped treatments produce a single immutable request input. The session continues from
//! its unmodified head. The request ID indexes its exact input across retries and restarts.
use crate::turn_engine::TurnEngine;
use devworks_core::{
    context::InvocationContext,
    fingerprint::sha256_hex,
    ports::{
        AuthorityFence,
        storage::{
            ArtifactScope, EvalEvidence, EvalRead, ReadSnapshot, StorageError, WriteOptions,
            run_write,
        },
    },
    protocol::{
        Id, ProjectId,
        provider::{ArtifactRef, NativeBinding},
    },
    providers::context::{ProviderContext, TextBlock},
    services::{
        artifacts::{host::HostArtifactPublication, version_ref},
        evals::applicability,
    },
    settings::catalog::AgentRole,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) fn reviewer_rubric(role: AgentRole) -> Option<&'static str> {
    match role {
        AgentRole::PlanReviewer => Some(crate::plan_review::RUBRIC),
        AgentRole::CodeReviewer => Some(crate::code_review::RUBRIC),
        _ => None,
    }
}

fn apply_role(context: &mut ProviderContext, role: AgentRole, before: &str, after: String) -> bool {
    let first = context.instructions.first().map(|b| b.text.as_str());
    let rubric = reviewer_rubric(role);
    if rubric.is_some() && first == rubric {
        // The isolated reviewer has a host rubric instead of an editable first block.
        // Keep it, the tool notice, and every stamped instruction intact.
        context.instructions.insert(
            1,
            TextBlock {
                text: after,
                cache: None,
            },
        );
        true
    } else if first == Some(before) {
        context.instructions[0].text = after;
        true
    } else {
        false
    }
}

pub(crate) fn apply(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    binding: &NativeBinding,
    role: AgentRole,
    phase: &str,
    context: &mut ProviderContext,
) -> Result<Vec<AuthorityFence>, StorageError> {
    let mut fences = vec![];
    if let Some(role_edit) = applicability::scoped_role(read, ctx, role, phase)?
        && role_edit.witness.decision.model == binding.model_id
        && role_edit.witness.connection == binding.connection_id
        && apply_role(context, role, &role_edit.before, role_edit.after)
    {
        fences.push(AuthorityFence::ScopedRole {
            witness: Box::new(role_edit.witness),
        });
    }
    Ok(fences)
}

const KEY: &str = "optimization/scoped-request-input-v1";
#[derive(Serialize, Deserialize)]
pub(crate) struct Input {
    pub head: ArtifactRef,
    pub material: ArtifactRef,
    fences: Vec<AuthorityFence>,
}

pub(crate) fn lookup(
    read: &dyn EvalRead,
    project: &ProjectId,
    request: &Id,
    fences: &[AuthorityFence],
) -> Result<Option<Input>, StorageError> {
    let Some(v) = read.eval_evidence(project, request, KEY)? else {
        return Ok(None);
    };
    let row: Input = serde_json::from_value(v).map_err(|_| StorageError::ScopeDenied)?;
    if row.fences != fences {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some(row))
}

fn reuse(
    read: &dyn EvalRead,
    project: &ProjectId,
    request: &Id,
    fences: &[AuthorityFence],
    head: &ArtifactRef,
    digest: &str,
) -> Result<Option<ArtifactRef>, StorageError> {
    let Some(row) = lookup(read, project, request, fences)? else {
        return Ok(None);
    };
    if row.head != *head || row.material.sha256.as_str() != digest {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some(row.material))
}

/// One publication for the exact head, proposed material and approved revisions. Never
/// publish from sizing or a UI estimate, and never change the active context head.
pub(crate) fn publish(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    request: &Id,
    head: &ArtifactRef,
    bytes: &[u8],
    fences: &[AuthorityFence],
) -> Result<ArtifactRef, StorageError> {
    let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?.clone();
    let artifacts = engine.artifacts();
    let store = engine.store().as_ref();
    let digest = sha256_hex(bytes);
    if let Some(existing) =
        devworks_core::ports::storage::read_snapshot(store, &Default::default(), |r| {
            reuse(r.evals(), &project, request, fences, head, &digest)
        })?
    {
        return Ok(existing);
    }
    let provenance = json!({"kind":"ScopedProviderRequest","request":request,"sessionId":ctx.session_id(),"sourceContext":head,"approvals":fences});
    let staged = artifacts
        .stage_host_bytes(store, bytes, provenance.clone())?
        .map_err(StorageError::InvalidRecord)?;
    let ctx = ctx.clone();
    let request = request.clone();
    let head = head.clone();
    let fences = fences.to_vec();
    let pending = staged.clone();
    let service = artifacts.clone();
    let result = run_write(store, WriteOptions::observed(), move |tx| {
        if !devworks_core::services::fences::inference_fences_hold(tx, &ctx, &fences)? {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(existing) = reuse(tx.evals(), &project, &request, &fences, &head, &digest)? {
            return Ok((existing, false));
        }
        let version = service.commit_host_bytes_in_scope(
            tx,
            &pending,
            HostArtifactPublication {
                title: "Scoped provider request",
                media_type: "application/vnd.devworks.provider-context+json",
                scope: ArtifactScope::Project(project.clone()),
                owner: ctx.principal().clone(),
                provenance,
            },
        )?;
        let material = version_ref(&version);
        let row = Input {
            material: material.clone(),
            head: head.clone(),
            fences: fences.to_vec(),
        };
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: project.clone(),
            run_id: request.clone(),
            key: KEY.into(),
            body: json!(row),
            calibration: None,
        })?;
        Ok((material, true))
    });
    artifacts.settle_host_bytes(store, &staged, matches!(&result, Ok((_, true))));
    result.map(|(material, _)| material)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn applicability_preserves_both_reviewer_rubrics_and_tool_notice() {
        for (role, rubric) in [
            (AgentRole::PlanReviewer, crate::plan_review::RUBRIC),
            (AgentRole::CodeReviewer, crate::code_review::RUBRIC),
        ] {
            let mut context:ProviderContext=serde_json::from_value(json!({"version":1,"instructions":[{"text":rubric},{"text":crate::agent_turns::TOOL_WINDOW_NOTICE}],"messages":[],"parameters":{}})).unwrap();
            assert!(apply_role(
                &mut context,
                role,
                "configured role",
                "scoped".into()
            ));
            assert_eq!(
                context
                    .instructions
                    .iter()
                    .map(|b| b.text.as_str())
                    .collect::<Vec<_>>(),
                [rubric, "scoped", crate::agent_turns::TOOL_WINDOW_NOTICE]
            );
        }
    }
}
