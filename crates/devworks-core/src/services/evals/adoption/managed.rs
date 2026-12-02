use super::{ComparisonEvidence, Reader};
use crate::context::InvocationContext;
use crate::ports::storage::{StorageError, WriteTransaction};
use crate::protocol::{ActorId, AssignmentId, Id, ProjectId, provider::Digest};
use crate::services::evals::{managed_profile::evidence::task_is_current, trial::BuildEvidence};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The private dependencies to recheck when settings owner displays or applies this review.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Proof {
    proposal: Id,
    proposal_binding: Digest,
    project: ProjectId,
    owner: ActorId,
    evaluator: Digest,
    task: BuildEvidence,
    sources: Vec<(AssignmentId, Digest)>,
}

impl Proof {
    pub(super) fn proposal(&self) -> &Id {
        &self.proposal
    }
    pub(super) fn proposal_binding(&self) -> &Digest {
        &self.proposal_binding
    }

    pub(super) fn displayed_provenance(&self) -> Value {
        json!({
            "assignmentProducer": self.evaluator,
            "evaluationProducer": self.evaluator,
            "taskExecutable": self.task.artifact.sha256,
            "taskSourceCommit": self.task.source_commit,
            "taskAuthorization": self.task.authorization,
            "assignmentSources": self.sources.iter().map(|(_, digest)| digest).collect::<Vec<_>>(),
        })
    }

    pub(super) fn from_comparison(
        tx: &mut dyn WriteTransaction,
        owner: &InvocationContext,
        evidence: &ComparisonEvidence,
    ) -> Result<Option<Self>, StorageError> {
        let reports = evidence
            .baseline()
            .reports
            .iter()
            .chain(&evidence.candidate().reports);
        let mut proof = None::<Self>;
        for report in reports {
            let Some(native) = report
                .native_trial
                .as_ref()
                .and_then(|n| n.managed.as_ref())
            else {
                return Ok(None);
            };
            let current = proof.get_or_insert_with(|| Self {
                proposal: native.profile.proposal.clone(),
                proposal_binding: native.proposal_binding.clone(),
                project: native.profile.project.clone(),
                owner: owner.principal().clone(),
                evaluator: native.evaluation_producer.clone(),
                task: native.task.clone(),
                sources: Vec::new(),
            });
            if current.proposal != native.profile.proposal
                || current.proposal_binding != native.proposal_binding
                || current.project != native.profile.project
                || current.evaluator != native.evaluation_producer
                || current.task != native.task
                || native.assignment_producer != current.evaluator
            {
                return Ok(None);
            }
            let source = (
                native.source_assignment.clone(),
                native.source_state.clone(),
            );
            if !current.sources.contains(&source) {
                current.sources.push(source);
            }
        }
        if let Some(proof) = &proof
            && !proof.is_current(&mut Reader::Write(tx), owner, &proof.proposal, None)?
        {
            return Ok(None);
        }
        Ok(proof)
    }

    pub(super) fn is_current(
        &self,
        read: &mut Reader<'_>,
        owner: &InvocationContext,
        proposal: &Id,
        artifacts: Option<&crate::services::artifacts::ArtifactService>,
    ) -> Result<bool, StorageError> {
        if &self.proposal != proposal
            || super::settings::managed_proposal_binding(read.config(), proposal)?.as_ref()
                != Some(&self.proposal_binding)
            || &self.owner != owner.principal()
            || read.running_image().as_ref() != Some(&self.evaluator)
            || !task_is_current(read.artifacts(), &self.project, &self.task)?
            || self.sources.is_empty()
        {
            return Ok(false);
        }
        if let Some(files) = artifacts
            && !files.exact_bytes_available(read.artifacts(), &self.task.artifact)?
        {
            return Ok(false);
        }
        for (assignment, expected) in &self.sources {
            if read
                .assignment_source(owner, assignment, artifacts)?
                .as_ref()
                != Some(expected)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
