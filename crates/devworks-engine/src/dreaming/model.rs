//! Dreaming-specific selection and reporting through the shared native router and Usage owner.
use super::{NativeDreaming, invalid};
use crate::providers::driver::{NativeInvocation, NativeProviders};
use devworks_core::context::InvocationContext;
use devworks_core::ports::storage::{
    Cancellation, DreamCheckpoint, DreamRunRow, KnowledgeScope, ReadOptions, ReadSnapshot,
    StorageError, StoredAttemptBalance, StoredInferenceAttempt, read_snapshot,
};
use devworks_core::ports::usage::{PriceQuery, PriceResolver};
use devworks_core::protocol::provider::{
    ArtifactRef, Attribution, InferenceInput, InferenceOptions, InferencePurpose, InferenceRequest,
    ModelSelection, NativeBinding, ToolSchema,
};
use devworks_core::protocol::records::{EffortName, RouteIntent, TierName};
use devworks_core::protocol::{Counter, Id, Protocol, Revision};
use devworks_core::providers::{context::ProviderContext, context_policy::StableCachePrefix};
use devworks_core::services::dreaming::{DreamTools, SweepLease};
use devworks_core::services::evals::{
    applicability,
    policy::{self, GuardedMaterial, Policy},
};
use devworks_core::services::prices::CatalogPriceResolver;
use devworks_core::services::router::accounting::{AttemptSelection, ReportCategory};
use devworks_core::services::router::{
    AuxiliaryRequest, AuxiliaryRoute, Purpose, RequestAdmission, RouteBlocked,
};
use devworks_core::services::usage::accounting::{self, AttemptRequest};
use devworks_core::services::usage::pricing;
use devworks_core::services::usage::{auxiliary, host::DriveOutcome};
use serde_json::json;

pub(super) enum RoundGate {
    Ready(Box<NativeInvocation>),
    Blocked,
    Budget,
    Unmeasured,
}

pub(super) struct RoundObservation {
    pub attempt: StoredInferenceAttempt,
    pub balance: StoredAttemptBalance,
    pub result: crate::providers::sink::ProviderResult,
}

pub(super) fn prompt_overhead(tools: &[ToolSchema]) -> Result<u64, StorageError> {
    tools.iter().try_fold(16_384u64, |total, tool| {
        let schema = DreamTools::frozen()
            .resolve(tool)
            .map_err(|_| StorageError::ScopeDenied)?;
        let document = serde_json::to_vec(&schema.schema)
            .map_err(|_| invalid("invalid private tool schema"))?;
        Ok(total.saturating_add(document.len() as u64 + 256))
    })
}

impl NativeDreaming {
    /// Dreaming can inherit a named local override. Only the unpinned, configured Low pool is eligible.
    fn dream_route(
        &self,
        read: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        run: &DreamRunRow,
    ) -> Result<(AuxiliaryRequest, Result<AuxiliaryRoute, RouteBlocked>), StorageError> {
        let query = AuxiliaryRequest {
            purpose: Purpose::Enrichment,
            session_id: None,
            intent: run.policy.model_id.clone().map_or(
                RouteIntent::Tier {
                    tier: TierName::Low,
                },
                |model_id| RouteIntent::Model { model_id },
            ),
            effort: run.policy.effort.clone().unwrap_or(EffortName::Default),
            required_capabilities: vec!["tools".to_owned()],
        };
        let route = self
            .router
            .route_auxiliary_for(read, &query, ctx.session_id())?;
        Ok((query, route))
    }

    pub(super) fn guarded_frame(
        &self,
        lease: &SweepLease,
        ctx: &InvocationContext,
        run: &DreamRunRow,
        frame: ArtifactRef,
    ) -> Result<(ArtifactRef, Option<GuardedMaterial>), StorageError> {
        let Some(project) = run.scope.project() else {
            return Ok((frame, None));
        };
        let guard = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            if run.policy.model_id.is_some()
                || run.policy.effort.is_some()
                || !applicability::has_decisions(read.evals(), project, &Policy::source())?
            {
                return Ok(None);
            }
            let Ok(route) = self.dream_route(read, ctx, run)?.1 else {
                return Ok(None);
            };
            if route.pin_id.is_some() {
                return Ok(None);
            }
            let Some(d) = policy::dream_scope(run, ctx, &route.model_id, &route.connection_id)
            else {
                return Ok(None);
            };
            GuardedMaterial::resolve(read, d)
        })?;
        let Some(guard) = guard else {
            return Ok((frame, None));
        };
        let bytes = self.exact(ctx, &frame, 2 * 1024 * 1024)?;
        let mut material: devworks_core::providers::context::ProviderContext =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid Dreaming frame"))?;
        crate::guard_material::insert_instructions(&mut material)?;
        let material =
            serde_json::to_vec(&material).map_err(|_| invalid("invalid Dreaming frame"))?;
        let frame = self.publish(
            lease,
            ctx,
            "Dreaming guarded request",
            "application/vnd.devworks.provider-context+json",
            &material,
        )?;
        Ok((frame, Some(guard)))
    }
    pub(super) fn round(
        &self,
        ctx: &InvocationContext,
        lease: &SweepLease,
        run: &DreamRunRow,
        request_id: &Id,
        (frame, guarded): (ArtifactRef, Option<GuardedMaterial>),
        elapsed_ms: u64,
    ) -> Result<RoundGate, StorageError> {
        let checkpoint = run.checkpoint.as_ref().cloned().unwrap_or_default();
        if checkpoint.usage_uncertain {
            return Ok(RoundGate::Unmeasured);
        }
        let input_remaining = u64::from(run.policy.max_tokens)
            .saturating_sub(checkpoint.input_tokens)
            .saturating_sub(checkpoint.output_tokens);
        let tools = DreamTools::frozen().aliases();
        // The source owner also verifies the full encoded body before send. UTF-8 bytes
        // conservatively reserve prompt tokens, including tool definitions and framing.
        let reserve_input = u64::try_from(frame.byte_length.get())
            .map_err(|_| invalid("negative prompt length"))?
            .saturating_add(prompt_overhead(&tools)?);
        let remaining_ms = u64::from(run.policy.max_elapsed_ms).saturating_sub(elapsed_ms);
        if checkpoint.turn >= run.policy.max_turns
            || remaining_ms < 1
            || reserve_input >= input_remaining
        {
            return Ok(RoundGate::Budget);
        }
        let output = input_remaining.saturating_sub(reserve_input).min(8192);
        let remaining_ms = u32::try_from(remaining_ms).unwrap_or(run.policy.max_elapsed_ms);
        let store_info = self.store.info();
        let provider = self
            .providers
            .upgrade()
            .ok_or(StorageError::ViewUnavailable)?;
        let cache_material = if run.scope.project().is_some()
            && run.policy.model_id.is_none()
            && run.policy.effort.is_none()
            && provider.capability_registrations().iter().any(|caps| {
                StableCachePrefix::for_profile(&caps.binding.endpoint_profile).is_some()
            }) {
            let bytes = self.exact(ctx, &frame, 8 * 1024 * 1024)?;
            Some(
                serde_json::from_slice::<ProviderContext>(&bytes)
                    .map_err(|_| invalid("invalid Dreaming frame"))?,
            )
        } else {
            None
        };
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            let (query, route) = self.dream_route(read, ctx, run)?;
            let AuxiliaryRequest {
                intent,
                effort,
                required_capabilities,
                ..
            } = query;
            let Ok(route) = route else {
                return Ok(RoundGate::Blocked);
            };
            if guarded.as_ref().is_some_and(|g| {
                g.connection != route.connection_id
                    || g.applied.context.model != route.model_id
                    || route.pin_id.is_some()
            }) {
                return Ok(RoundGate::Blocked);
            }
            if route.endpoint_profile == "CodexSubscriptionResponses" {
                return Ok(RoundGate::Blocked);
            }
            let owner = match auxiliary::ownership(read, &store_info, ctx) {
                Ok(owner) => owner,
                Err(auxiliary::AuxiliaryError::Unavailable(_)) => return Ok(RoundGate::Blocked),
                Err(auxiliary::AuxiliaryError::Storage(error)) => return Err(error),
            };
            let concrete = route.endpoint_profile != "OpenRouterChat"
                || !devworks_core::ports::router::is_open_router_auto(&route.upstream_model_id);
            let (intent, pin) = route.selection(read.router(), ctx.session_id(), intent)?;
            let prefix = if let (Some(material), Some(project), RouteIntent::Tier { .. }, None) =
                (&cache_material, ctx.project_id(), &intent, &pin)
                && applicability::has_decisions(read.evals(), project, &Policy::source())?
                && let Some(current) = read
                    .dreaming()?
                    .dream_live_run(&KnowledgeScope::Project(project.clone()))?
                    .filter(|current| current.operation_id.as_ref() == Some(&lease.operation().id))
                && let Some(decision) =
                    policy::dream_scope(&current, ctx, &route.model_id, &route.connection_id)
                && policy::resolve(read, decision)?
                    .is_some_and(|active| active.policy.context.stable_cache_prefixes)
            {
                let connection = read
                    .router()
                    .connection(&route.connection_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                let binding = NativeBinding {
                    connection_id: route.connection_id.clone(),
                    account_revision: Revision::new(connection.account_revision)
                        .map_err(invalid)?,
                    endpoint_profile: serde_json::from_value(json!(route.endpoint_profile))
                        .map_err(|_| invalid("invalid Dreaming endpoint profile"))?,
                    model_id: route.model_id.clone(),
                    context_epoch: Counter::new(owner.expected_context_epoch.unwrap_or(0))
                        .map_err(invalid)?,
                };
                provider
                    .registered_capabilities(&binding)
                    .and_then(|caps| StableCachePrefix::select(material, caps))
            } else {
                None
            };
            let pricing = crate::providers::cache_pricing::pricing(prefix);
            let price = PriceQuery {
                catalog_model_id: route.model_id.clone(),
                provider_model_id: concrete.then_some(route.upstream_model_id),
                connection_id: route.connection_id.clone(),
                endpoint_profile: route.endpoint_profile,
                service_tier: None,
                input_tokens: None,
                cache_write_ttl_ms: pricing.cache_write_ttl_ms,
                processing_region: None,
                required_modalities: vec!["Text".into()],
            };
            let quote = CatalogPriceResolver.quote(read, &price)?;
            let (input, output) = (reserve_input as i64, output as i64);
            if let Some(cap) = run.policy.max_micro_usd {
                let estimate = pricing::reservation(&quote, input, output, &pricing, &[])
                    .map_err(|_| invalid("Dreaming reservation could not be computed"))?;
                if !estimate.unknown_components.is_empty()
                    || estimate.tracked_micro_usd.is_none_or(|amount| {
                        checkpoint.priced_micro_usd.saturating_add(amount as u64) > cap
                    })
                {
                    return Ok(RoundGate::Budget);
                }
            }
            let root = ctx
                .root_id()
                .map(|root| read.runs().root_control(root))
                .transpose()?
                .flatten();
            let (generation, cancellation) = root.map_or((1, 1), |row| {
                (row.generation, row.stop_epoch.saturating_add(1))
            });
            let revision = |value| Revision::new(value).map_err(invalid);
            let logical = RequestAdmission {
                request_id: request_id.clone(),
                purpose: Purpose::Enrichment,
                session_id: ctx.session_id().cloned(),
                project_id: ctx.project_id().cloned(),
                root_id: ctx.root_id().cloned(),
                model_id: route.model_id.clone(),
                connection_id: route.connection_id,
                pin_id: route.pin_id.clone(),
                args_digest: String::new(),
            };
            let request = InferenceRequest {
                options: InferenceOptions {
                    selection: ModelSelection::Model {
                        model_id: route.model_id.clone(),
                    },
                    effort: None,
                    output_schema: None,
                    deadline_ms: remaining_ms,
                },
                authority_revision: ctx.policy_revision().clone(),
                control_generation: revision(generation)?,
                instruction_revision: revision(run.cutoffs.base_instruction_revision.max(1))?,
                cancellation_revision: revision(cancellation)?,
                protocol: Protocol::Draft1,
                request_id: request_id.clone(),
                purpose: InferencePurpose::Dreaming,
                attribution: Attribution::Service {
                    operation_id: lease.operation().id.clone(),
                    project_id: ctx.project_id().cloned(),
                },
                input: InferenceInput::Generation {
                    session_id: ctx
                        .session_id()
                        .cloned()
                        .unwrap_or_else(|| lease.operation().id.0.clone()),
                    context: frame,
                    context_epoch: Counter::new(owner.expected_context_epoch.unwrap_or(0))
                        .map_err(invalid)?,
                    tools: tools.clone(),
                    response_headroom_tokens: revision(output)?,
                    requires_images: false,
                    requires_parallel_tools: false,
                },
            };
            let attempt = AttemptRequest {
                admission_key: request_id.clone(),
                request_id: request_id.clone(),
                actor_id: ctx.principal().clone(),
                work_id: owner.work_id,
                job_run_id: owner.job_run_id,
                role: "Dreaming".to_owned(),
                quote,
                price_generation: read.usage().price_revision()?,
                override_revision: read.usage().price_override_revision(&route.model_id)?,
                query: price,
                pricing,
                selection: AttemptSelection::Conversation {
                    intent,
                    effort,
                    required_capabilities,
                    pin,
                },
                input_tokens: input,
                output_headroom: output,
                unit_headroom: vec![],
                expected_context_epoch: owner.expected_context_epoch,
                dispatch: owner.dispatch,
                cache_diagnostics: vec![],
            };
            let mut fences = lease.send_fences(request_id);
            if let Some(witness) = guarded {
                fences.push(devworks_core::ports::AuthorityFence::GuardedMaterial {
                    witness: Box::new(witness),
                });
            }
            Ok(RoundGate::Ready(Box::new(NativeInvocation {
                source_fences: fences,
                instruction_targets: Some(vec![]),
                context: ctx.clone(),
                logical,
                category: ReportCategory::Other,
                attempt,
                request,
                nested: None,
            })))
        })
    }

    pub(super) fn send(
        &self,
        lease: &SweepLease,
        invocation: NativeInvocation,
        cancel: &Cancellation,
    ) -> Result<DriveOutcome, StorageError> {
        let provider = self
            .providers
            .upgrade()
            .ok_or(StorageError::ViewUnavailable)?;
        self.runtime
            .block_on(provider.produce_dreaming(invocation, cancel.clone(), lease.clone()))
            .map(|outcome| outcome.accounting)
    }

    pub(super) fn recorded_round(
        &self,
        ctx: &InvocationContext,
        run: &DreamRunRow,
        request: &Id,
    ) -> Result<Option<RoundObservation>, StorageError> {
        let saved = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            let Some(route) = read.router().route_request(request)? else {
                return Ok(None);
            };
            if route.purpose != Purpose::Enrichment.as_str()
                || route.project_id.as_ref() != ctx.project_id()
            {
                return Err(StorageError::ScopeDenied);
            }
            let operation = read
                .operations()
                .operation(&route.operation_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let Some(journal) = operation.latest_attempt() else {
                return Ok(None);
            };
            let attempt = read
                .usage()
                .inference_attempt(&journal.id.0)?
                .ok_or(StorageError::ScopeDenied)?;
            if attempt.request_id != *request
                || attempt.role != "Dreaming"
                || accounting::snapshot(&attempt)?.admission_key != *request
            {
                return Err(StorageError::ScopeDenied);
            }
            if attempt.actor_id != *ctx.principal() {
                let mut parent = run.continued_from.clone();
                let mut authorized = false;
                let dreams = read.dreaming()?;
                while let Some(id) = parent {
                    let row = dreams
                        .dream_run(&id)?
                        .filter(|row| row.scope == run.scope)
                        .ok_or(StorageError::ScopeDenied)?;
                    if row.initiator == attempt.actor_id
                        && row
                            .checkpoint
                            .as_ref()
                            .and_then(|checkpoint| checkpoint.request.as_ref())
                            .is_some_and(|original| {
                                original.logical_id == *request
                                    && original
                                        .attempt_id
                                        .as_ref()
                                        .is_some_and(|id| id.0 == attempt.attempt_id)
                            })
                    {
                        authorized = true;
                        break;
                    }
                    parent = row.continued_from;
                }
                if !authorized {
                    return Err(StorageError::ScopeDenied);
                }
            }
            let balance = read
                .usage()
                .attempt_balance(&attempt.attempt_id)?
                .ok_or(StorageError::ScopeDenied)?;
            Ok(Some((attempt, balance)))
        })?;
        let Some((attempt, balance)) = saved else {
            return Ok(None);
        };
        let providers = self
            .providers
            .upgrade()
            .ok_or(StorageError::ViewUnavailable)?;
        let result = NativeProviders::recorded_result(&providers, request, request)?;
        Ok(Some(RoundObservation {
            attempt,
            balance,
            result,
        }))
    }
}

impl RoundObservation {
    pub(super) fn meter(&self, checkpoint: &mut DreamCheckpoint) -> Result<(), StorageError> {
        let summary = accounting::summary(&self.balance)?;
        let quantities = summary.meter.quantities;
        let pricing = accounting::snapshot(&self.attempt)?.pricing;
        let count = |amount: Option<i64>| {
            amount
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(0)
        };
        let input = quantities
            .total_input(pricing.input_semantics)
            .map_err(|_| invalid("invalid retained Dreaming token count"))?;
        checkpoint.usage_uncertain |= input.is_none() || quantities.output_tokens.is_none();
        checkpoint.input_tokens = checkpoint.input_tokens.saturating_add(count(input));
        checkpoint.output_tokens = checkpoint
            .output_tokens
            .saturating_add(count(quantities.output_tokens));
        checkpoint.priced_micro_usd = checkpoint.priced_micro_usd.saturating_add(
            self.balance
                .priced_micro_usd
                .and_then(|price| u64::try_from(price).ok())
                .unwrap_or(0),
        );
        checkpoint.turn = checkpoint.turn.saturating_add(1);
        Ok(())
    }

    pub(super) fn identity(&self) -> serde_json::Value {
        json!({
            "modelId": self.attempt.catalog_model_id,
            "connectionId": self.attempt.connection_id,
            "attemptId": self.attempt.attempt_id,
            "inputSource": self.result.source_context,
            "modelResult": self.result.result_artifact,
            "monetaryComplete": self.balance.monetary_complete,
        })
    }
}
