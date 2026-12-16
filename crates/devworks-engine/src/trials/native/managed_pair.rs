use super::*;
use devworks_core::protocol::{
    records::{EvalSubjectKind, EvalSubjectRef},
    support::BoundedText,
};
use devworks_core::services::evals::{
    managed_profile::assignment::FrozenAssignment,
    trial::{ManagedTrialEffect, ManagedTrialEvidence},
};
use devworks_core::settings::catalog::MANAGED_AUTO_KEY;
use managed_effect::{ManagedRecovery, ManagedResponse};

impl NativeTrials {
    pub(super) async fn execute_managed_repetition(
        &self,
        ctx: &InvocationContext,
        manifest: &Manifest,
        case: &FrozenTrial,
        repetition: u16,
        id: Id,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        let started = std::time::Instant::now();
        let binding = manifest
            .managed_trial
            .as_ref()
            .ok_or(StorageError::ViewUnavailable)?;
        let parent = self
            .parent_runtime
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or(StorageError::ViewUnavailable)?;
        let profile = Arc::new(
            Box::pin(
                self.managed_assignments
                    .as_ref()
                    .ok_or(StorageError::ViewUnavailable)?
                    .open(
                        ctx,
                        binding.campaign.clone(),
                        manifest.arm.subject.clone(),
                        binding.assignment.clone(),
                        case,
                        manifest.arm.check_id.clone(),
                        binding.policy,
                        repetition,
                    ),
            )
            .await?,
        );
        if profile.key().preparation != binding.preparation
            || profile.assignment_producer() != &binding.evaluator
        {
            return Err(StorageError::ViewUnavailable);
        }
        let run = || {
            self.execute_managed_case(
                parent.clone(),
                profile.clone(),
                case,
                repetition,
                &binding.task,
                cancel.clone(),
            )
        };
        // Retain this private boot across a recoverable interruption. The effect journal
        // knows whether the next pass may start an unsent claim or must replay a receipt.
        let observed = match Box::pin(run()).await {
            Err(StorageError::Busy | StorageError::CommitUnknown) => Box::pin(run()).await?,
            result => result?,
        };
        let mut result = receipt(manifest, case, &observed.run, id)?;
        result.subject = binding.subject.clone();
        result.subject_revision = binding.setting.clone();
        result.isolation_verified = false;
        if let (Some(launched), Some(pin), Some(tier)) =
            (&observed.launch, &observed.pin, &observed.tier)
            && launched.native
            && launched.executable == binding.task.artifact.sha256
            && launched.authorization == binding.task.authorization
            && launched.protocol == binding.task.worker_protocol
            && observed.run.unavailable.is_none()
            && !observed.stages.is_empty()
            && observed.stages.iter().all(|stage| matches!(stage,
                ManagedRecovery::ReceiptOnly { result, .. } if result.monetary_complete
                && result.priced_micro_usd.is_some()
                && matches!(result.response, ManagedResponse::Tier { .. } | ManagedResponse::Text { .. }
                    | ManagedResponse::Turn { .. } | ManagedResponse::Unusable { .. })))
        {
            let (ctx, source_assignment) = (ctx.clone(), binding.assignment.clone());
            let source_state = store::read(&self.store, move |snapshot| {
                FrozenAssignment::capture(snapshot, &ctx, &source_assignment)?.digest()
            }).await?;
            let mut effects = Vec::new();
            for stage in &observed.stages {
                let ManagedRecovery::ReceiptOnly { reference, result } = stage else {
                    return Err(StorageError::ScopeDenied);
                };
                let digest = devworks_core::fingerprint::canonical_digest(&json!(result))
                    .map_err(|_| invalid("managed effect receipt"))?;
                effects.push(ManagedTrialEffect {
                    effect: reference.clone(),
                    request: result.request.clone(),
                    attempt: result.attempt.clone(),
                    receipt_digest: Digest::try_from(digest).map_err(invalid)?,
                });
            }
            result.configuration.instructions_digest = profile.agent_input().clone();
            result.verified_subject = Some(EvalSubjectRef {
                kind: EvalSubjectKind::Routing,
                name: BoundedText(MANAGED_AUTO_KEY.into()),
            });
            result.proposal_preparation = Some(binding.preparation.as_str().to_owned());
            result.isolation_verified = true;
            result.managed = Some(ManagedTrialEvidence {
                profile: profile.key().clone(),
                proposal_binding: binding.proposal_binding.clone(),
                source: profile.source_digest().clone(),
                routing: profile.routing_digest().clone(),
                assignment_producer: profile.assignment_producer().clone(),
                evaluation_producer: binding.evaluator.clone(),
                task: binding.task.clone(),
                task_environment: digest(&(&launched.profile, &launched.environment)),
                source_assignment: binding.assignment.clone(),
                source_state,
                child_store: profile.store().info().store_id,
                child_assignment: profile.actor().assignment_id().cloned().ok_or(StorageError::ScopeDenied)?,
                child_session: observed.session,
                pin: pin.pin_id.clone(),
                tier: tier.clone(),
                classifier: observed.decision,
                policy_enabled: binding.enabled,
                effects,
            });
        }
        if !result.isolation_verified {
            result.score = None;
            result.passed = None;
            if result.unavailable.is_none() {
                result.unavailable = Some("managed trial evidence unavailable".into());
                result.outcome = Some(TrialOutcome::InfrastructureFailure {
                    infra_error_class: InfraErrorClass::SandboxSetup,
                    detail: "managed trial evidence unavailable".into(),
                });
            }
        }
        self.persist_repetition(
            ctx,
            result,
            observed.run,
            Some(profile),
            None,
            started.elapsed(),
        )
        .await
    }
}
