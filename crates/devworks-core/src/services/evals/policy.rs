//! Immutable execution choices shared by the optimizer and the approved runtime.
//! Empty policy means the host's existing behavior. Never infer a policy from model output.
use crate::providers::context_policy::ContextPolicy;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Policy {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guarded: bool,
    pub context: ContextPolicy,
}
impl Policy {
    pub fn unchanged(&self) -> bool {
        self == &Self::default()
    }
    /// The desktop and the search share the same switches and order.
    pub fn options(&mut self) -> [(&'static str, &mut bool); 7] {
        [
            (
                "Retrievable references",
                &mut self.context.retrievable_references,
            ),
            ("Deltas", &mut self.context.deltas),
            (
                "Relevant skill sections",
                &mut self.context.relevant_skill_sections,
            ),
            (
                "Resolved operation summaries",
                &mut self.context.resolved_operation_summaries,
            ),
            (
                "Stable cache prefixes",
                &mut self.context.stable_cache_prefixes,
            ),
            ("Compaction timing", &mut self.context.compaction_timing),
            ("Guarded actions", &mut self.guarded),
        ]
    }

    /// Test the requested bundle as well as each remaining addition to the
    /// retained parent. Never silently enable a strategy the owner left off.
    pub fn competitors(mut self, parent: Self) -> Vec<(Self, &'static str)> {
        let mut result = Vec::new();
        for (index, (label, on)) in self.options().into_iter().enumerate() {
            if !*on {
                continue;
            }
            let mut other = parent;
            *other.options()[index].1 = true;
            if other != parent {
                result.push((other, label));
            }
        }
        if result.len() > 1 {
            result.push((self, "Combined selected strategies"));
        }
        result
    }
}

// One slot per project. Replacing it requires a decision against the current head.
// An unknown policy format never opts an agent in.
use super::applicability::{self, DecisionContext, NativeDecision, Treatment};
use crate::{
    context::InvocationContext,
    ports::storage::{
        DreamRunRow, KnowledgeScope, ReadSnapshot, StorageError, StoredInferenceAttempt,
    },
    protocol::{
        Id,
        provider::{Attribution, Digest, InferencePurpose, InferenceRequest},
    },
};
impl Policy {
    pub fn source() -> Id {
        Id::new("devworks-execution-policy-v1").expect("fixed source")
    }
    pub fn baseline() -> Digest {
        crate::fingerprint::sha256_hex(b"devworks-execution-policy-v1:unchanged")
            .try_into()
            .expect("digest")
    }
    pub fn decode(treatment: Option<Treatment>) -> Self {
        if let Some(Treatment::Policy(value)) = treatment
            && let Ok(policy) = serde_json::from_value::<Self>(value)
            && policy.context.version == 1
        {
            return policy;
        }
        Self::default()
    }
}

pub fn dream_decision(
    run: &DreamRunRow,
    ctx: &InvocationContext,
    attempt: &StoredInferenceAttempt,
) -> Option<NativeDecision> {
    use crate::protocol::records::RouteIntent;
    if attempt.actor_id != *ctx.principal()
        || attempt.role != "Dreaming"
        || attempt.project_id.as_ref() != ctx.project_id()
    {
        return None;
    }
    let bound = crate::services::usage::accounting::snapshot(attempt).ok()?;
    if !matches!(
        bound.selection.conversation_intent(),
        Some(RouteIntent::Tier { .. })
    ) || bound.selection.session_pin().is_some()
    {
        return None;
    }
    dream_scope(run, ctx, &attempt.catalog_model_id, &attempt.connection_id)
}

pub fn dream_scope(
    run: &DreamRunRow,
    ctx: &InvocationContext,
    model: &Id,
    connection: &Id,
) -> Option<NativeDecision> {
    let KnowledgeScope::Project(project) = &run.scope else {
        return None;
    };
    if ctx.project_id() != Some(project)
        || run.initiator != *ctx.principal()
        || run.policy.model_id.is_some()
        || run.policy.effort.is_some()
        || run.ended_at_ms.is_some()
    {
        return None;
    }
    let dreaming = Id::new("dreaming").expect("fixed role");
    Some(NativeDecision {
        connection: connection.clone(),
        context: DecisionContext {
            project: project.clone(),
            model: model.clone(),
            family: dreaming.clone(),
            phase: dreaming.clone(),
            role: dreaming,
        },
    })
}

/// Frozen between native preparation and the last transactional send gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub policy: Policy,
    pub revision: usize,
    pub context: DecisionContext,
}
/// The precise selection whose instructions were included when sizing and freezing a frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedMaterial {
    pub applied: Applied,
    pub connection: Id,
}

impl GuardedMaterial {
    pub fn resolve(
        read: &dyn ReadSnapshot,
        decision: NativeDecision,
    ) -> Result<Option<Self>, StorageError> {
        let Some((revision, approval)) = applicability::matched_approval(
            read,
            &Policy::source(),
            &decision.context,
            &decision.connection,
            &Policy::baseline(),
        )?
        else {
            return Ok(None);
        };
        let policy = Policy::decode(Some(approval.treatment));
        Ok(policy.guarded.then_some(Self {
            applied: Applied {
                policy,
                revision,
                context: decision.context,
            },
            connection: decision.connection,
        }))
    }

    pub fn current(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<bool, StorageError> {
        let expected = &self.applied.context;
        let decision = if expected.phase.as_str() == "dreaming" {
            tx.dreaming()?
                .dream_live_run(&KnowledgeScope::Project(expected.project.clone()))?
                .and_then(|r| dream_scope(&r, ctx, &expected.model, &self.connection))
        } else {
            applicability::assignment_decision_in(tx, ctx, Some(expected.phase.as_str()))?
        };
        if !self.applied.policy.guarded
            || !decision.is_some_and(|d| d.context == *expected && d.connection == self.connection)
        {
            return Ok(false);
        }
        Ok(applicability::matched_approval_in(
            tx,
            &Policy::source(),
            expected,
            &self.connection,
            &Policy::baseline(),
        )?
        .is_some_and(|(generation, a)| {
            generation == self.applied.revision
                && Policy::decode(Some(a.treatment)) == self.applied.policy
        }))
    }
}

pub fn for_request(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    request: &InferenceRequest,
    attempt: &StoredInferenceAttempt,
) -> Result<Option<Applied>, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    let (revision, active) = applicability::head(read.evals(), project, &Policy::source())?;
    if active.is_none() {
        return Ok(None);
    }
    let decision = match request.purpose {
        InferencePurpose::Dreaming => {
            let Attribution::Service {
                operation_id,
                project_id: Some(project),
            } = &request.attribution
            else {
                return Ok(None);
            };
            read.dreaming()?
                .dream_live_run(&KnowledgeScope::Project(project.clone()))?
                .filter(|r| r.operation_id.as_ref() == Some(operation_id))
                .and_then(|r| dream_decision(&r, ctx, attempt))
        }
        InferencePurpose::Implementation
        | InferencePurpose::Planning
        | InferencePurpose::Review => {
            let phase = match request.purpose {
                InferencePurpose::Implementation => "implementation",
                InferencePurpose::Planning => "planning",
                _ => "review",
            };
            applicability::assignment_decision(read, ctx, Some(phase))?
        }
        _ => None,
    };
    let Some(d) = decision.filter(|d| {
        d.context.model == attempt.catalog_model_id
            && d.connection == attempt.connection_id
            && attempt.actor_id == *ctx.principal()
            && attempt.project_id.as_ref() == Some(&d.context.project)
    }) else {
        return Ok(None);
    };
    let policy = Policy::decode(applicability::resolve(
        read,
        &Policy::source(),
        Some(&d.context),
        &d.connection,
        &Policy::baseline(),
        false,
    )?);
    Ok((!policy.unchanged()).then_some(Applied {
        policy,
        revision,
        context: d.context,
    }))
}

use crate::ports::storage::{EvalEvidence, WriteTransaction};
pub const SENT: &str = "optimization/policy-attempt-v1";
pub fn current(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    attempt: &StoredInferenceAttempt,
    phase: &str,
) -> Result<Option<Applied>, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    if &attempt.actor_id != ctx.principal() || attempt.project_id.as_ref() != Some(project) {
        return Ok(None);
    }
    let d = match phase {
        "dreaming" => tx
            .dreaming()?
            .dream_live_run(&KnowledgeScope::Project(project.clone()))?
            .and_then(|r| dream_decision(&r, ctx, attempt)),
        "planning" | "implementation" | "review"
            if attempt.session_id.as_ref() == ctx.session_id()
                && attempt.assignment_id.as_ref() == ctx.assignment_id() =>
        {
            applicability::assignment_decision_in(tx, ctx, Some(phase))?
        }
        _ => None,
    };
    let Some(d) = d.filter(|d| {
        d.context.model == attempt.catalog_model_id && d.connection == attempt.connection_id
    }) else {
        return Ok(None);
    };
    let source = Policy::source();
    let policy = Policy::decode(applicability::resolve_in(
        tx,
        &source,
        Some(&d.context),
        &d.connection,
        &Policy::baseline(),
        false,
    )?);
    if policy.unchanged() {
        return Ok(None);
    }
    let revision = applicability::head(tx.evals(), project, &source)?.0;
    Ok(Some(Applied {
        policy,
        revision,
        context: d.context,
    }))
}

impl Applied {
    pub fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        if current(tx, ctx, attempt, self.context.phase.as_str())?.as_ref() != Some(self) {
            return Err(StorageError::ScopeDenied);
        }
        let project = &self.context.project;
        let body = serde_json::json!(self);
        if let Some(old) = tx
            .evals()
            .eval_evidence(project, &attempt.attempt_id, SENT)?
        {
            return if old == body {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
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
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_search_compares_only_selected_strategies_and_retains_the_parent() {
        let mut requested = Policy::default();
        requested.context.deltas = true;
        requested.context.retrievable_references = true;
        let options = requested.competitors(Policy::default());
        assert_eq!(options.len(), 3);
        assert_eq!(options[2].0, requested);
        let next = requested.competitors(options[0].0);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].0, requested);
        assert!(requested.competitors(requested).is_empty());
    }
}
