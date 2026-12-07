//! Native first-generation routing uses the assigned source for both classifier transports.
use crate::dispatch::EffectCapacity;
use crate::providers::driver::NativeInvocation;
use crate::providers::sink::ProviderResult;
use crate::turn_engine::TurnEngine;
use crate::turn_error::TurnError;
use devworks_core::context::InvocationContext;
use devworks_core::fingerprint::sha256_hex;
use devworks_core::operations::router::DecideInput;
use devworks_core::ports::storage::*;
use devworks_core::ports::usage::{PriceQuery, PriceResolver};
use devworks_core::protocol::provider::*;
use devworks_core::protocol::records::{
    DecisionCriterion, DecisionQuestion, EffortName, MediaRef, NamedQuestion, RouteIntent, TierName,
};
use devworks_core::protocol::results::{OperationCompletion, OperationResult};
use devworks_core::protocol::support::{BoundedList, BoundedText, DynamicJson, PositiveCounter};
use devworks_core::protocol::{
    Counter, DomainErrorCode, Id, OperationId, Protocol, RetryAdvice, Revision,
};
use devworks_core::providers::context::{
    ContentBlock, GenerationParameters, Message, MessageRole, ProviderContext, TextBlock,
};
use devworks_core::services::artifacts::{
    host::HostArtifactPublication, lifecycle::ExactReadRefusal, version_ref,
};
use devworks_core::services::prices::CatalogPriceResolver;
use devworks_core::services::router::auto_routing::Source;
use devworks_core::services::router::{
    CLAUDE_SUBSCRIPTION_RETIRED_BINDING, CLAUDE_SUBSCRIPTION_RETIRED_TARGET, Purpose,
    RequestAdmission,
    accounting::{AttemptSelection, ReportCategory},
    auto_routing::{
        self, Assignment, CLASSIFIER_INSTRUCTIONS, ClassifierKind, LowCandidate, RUBRIC,
        RUBRIC_VERSION,
    },
};
use devworks_core::services::router::{
    HISTORICAL_ROUTE_UNVERIFIED, HISTORICAL_ROUTE_UNVERIFIED_TARGET,
};
use devworks_core::services::usage::{
    accounting::{Admission, AttemptEnd, AttemptRequest},
    auxiliary,
    host::DriveOutcome,
    meter::InputSemantics,
    pricing::PricingContext,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const OUTPUT_TOKENS: i64 = 16;

/// Recover the requested route before pinning. A previously chosen tier also survives removal
/// of the initial default. An explicit pin takes precedence until it is deliberately changed.
pub(crate) fn unpinned_selection(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    session: &Id,
) -> Result<(RouteIntent, EffortName), StorageError> {
    if let Some(route) = ctx
        .workspace_reply()
        .and_then(|reply| reply.preference.clone())
    {
        let route: ConversationRoutePreference = serde_json::from_value(route)
            .map_err(|error| StorageError::InvalidRecord(error.to_string()))?;
        return Ok((route.intent, route.effort));
    }
    if let Some((run, _)) = crate::agent_turns::scheduled_job(ctx) {
        // A scheduled run's first route is the one its job saved.
        let run = read.jobs().job_run(run)?.ok_or(StorageError::ScopeDenied)?;
        return match serde_json::from_str(&run.definition)
            .map_err(|error| StorageError::InvalidRecord(error.to_string()))?
        {
            devworks_core::protocol::records::JobDefinition::Inference {
                route, effort, ..
            } => Ok((route, effort)),
            _ => Err(StorageError::ScopeDenied),
        };
    }
    let existing = read.router().auto_route(session)?.is_some();
    let managed_auto = if ctx.root_id().is_some() {
        let descriptor = devworks_core::settings::catalog::descriptor(
            devworks_core::settings::catalog::MANAGED_AUTO_KEY,
        )
        .expect("known routing setting");
        let layers = devworks_core::settings::model::current_chain(
            read.configuration(),
            &ConfigScope::Workspace,
        )?;
        devworks_core::settings::model::chain(descriptor, &layers)
            .map_err(|_| invalid("managed routing setting schema"))?
            .first()
            .is_some_and(|value| value.value.value.0.as_bool() == Some(true))
    } else {
        false
    };
    let intent = if existing || managed_auto {
        RouteIntent::DevWorksAuto {}
    } else {
        RouteIntent::Tier {
            tier: TierName::High,
        }
    };
    Ok((intent, EffortName::Default))
}

pub(crate) fn needs_assignment(
    engine: &TurnEngine,
    ctx: &InvocationContext,
) -> Result<bool, StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        if read.router().session_pin(session)?.is_some()
            || read
                .router()
                .auto_route(session)?
                .is_some_and(|entry| entry.decision.is_some())
        {
            return Ok(false);
        }
        Ok(matches!(
            unpinned_selection(read, ctx, session)?.0,
            RouteIntent::DevWorksAuto {}
        ))
    })
}

pub(crate) async fn assign(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    origin: String,
    material: ProviderContext,
    cancel: &Cancellation,
    capacity: Option<&mut EffectCapacity<'_>>,
) -> Result<(), TurnError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?.clone();
    check_cancel(cancel)?;

    let (source, bytes) = {
        let (engine, ctx, cancel) = (engine.clone(), ctx.clone(), cancel.clone());
        crate::store::blocking(move || {
            read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
                auxiliary::ownership(read, &engine.store().info(), &ctx)
                    .map_err(|_| StorageError::ScopeDenied)
                    .map(|_| ())
            })?;
            let material = classifier_material(engine.store().as_ref(), &ctx, material)?;
            let source = capture_source(
                engine.store().as_ref(),
                engine.artifacts(),
                &ctx,
                origin,
                material,
                &cancel,
            )?;
            let record = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
                read.router()
                    .auto_route(&session)?
                    .ok_or(StorageError::ScopeDenied)
            })?;
            if record.decision.is_some() {
                return Ok::<_, StorageError>((source, None));
            }
            let (bytes, _) = engine
                .artifacts()
                .read_exact(
                    engine.store().as_ref(),
                    &ctx,
                    &source.material,
                    8 * 1024 * 1024,
                )
                .map_err(|_| StorageError::ScopeDenied)?;
            Ok((source, Some(bytes)))
        })
        .await?
    };
    let Some(bytes) = bytes else {
        return check_cancel(cancel);
    };
    let material: ProviderContext = serde_json::from_slice(&bytes).map_err(invalid)?;
    let (text, media) = material_for_decision(&material)?;

    if let Some(classification) =
        classify_systemone(engine, ctx, &source, &text, &media, cancel, capacity).await?
    {
        return commit_assignment(engine.store(), ctx, &source, classification, cancel).await;
    }
    let router = engine
        .inference_router
        .clone()
        .ok_or(StorageError::ScopeDenied)?;
    assign_low(
        engine.store(),
        engine.clock.as_ref(),
        &router,
        engine,
        ctx,
        &source,
        !media.is_empty(),
        cancel,
    )
    .await
}

/// Direct and isolated assignments use the same Low pool, physical cursor, cooldowns and
/// decision commit. Only custody of the charged classifier request differs.
pub(crate) trait LowClassifier: Sync {
    fn classify(
        &self,
        ctx: &InvocationContext,
        source: &Source,
        candidate: &LowCandidate,
        required: &[String],
        has_images: bool,
        cancel: &Cancellation,
    ) -> impl std::future::Future<Output = Result<LowResult, TurnError>> + Send;
}
impl LowClassifier for TurnEngine {
    async fn classify(
        &self,
        ctx: &InvocationContext,
        source: &Source,
        candidate: &LowCandidate,
        required: &[String],
        has_images: bool,
        cancel: &Cancellation,
    ) -> Result<LowResult, TurnError> {
        classify_low(self, ctx, source, candidate, required, has_images, cancel).await
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn assign_low(
    store: &Arc<dyn ApplicationStore>,
    clock: &dyn devworks_core::ports::Clock,
    router: &std::sync::Arc<devworks_core::services::router::InferenceRouter>,
    transport: &impl LowClassifier,
    ctx: &InvocationContext,
    source: &Source,
    has_images: bool,
    cancel: &Cancellation,
) -> Result<(), TurnError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let mut required = vec![format!(
        "context:{}",
        source
            .material
            .byte_length
            .get()
            .saturating_add(OUTPUT_TOKENS)
    )];
    if has_images {
        required.push("vision".into());
    }
    let candidates = loop {
        check_cancel(cancel)?;
        let (ctx, session, required, router) = (
            ctx.clone(),
            session.clone(),
            required.clone(),
            router.clone(),
        );
        let plan = crate::store::write(store, WriteOptions::observed(), move |tx| {
            auto_routing::current_authority(tx, &ctx)?;
            router.auto_low_candidates(tx, &session, &required, false, &[])
        })
        .await?;
        match plan {
            Ok(plan) => break plan,
            Err(blocked) => match blocked.unavailable {
                devworks_core::services::router::select::Unavailable::Cooling(until) => {
                    wait_until_clock(clock, until, cancel).await?;
                }
                _ => return Err(low_route_failure(&blocked)),
            },
        }
    };
    let mut next = Some(candidates);
    let mut cooling = std::collections::HashMap::<Id, i64>::new();
    loop {
        let candidates = match next.take() {
            Some(candidates) => candidates,
            None => {
                let now = clock.now_ms().get();
                let elapsed = cooling
                    .iter()
                    .filter(|(_, until)| **until <= now)
                    .map(|(model, _)| model.clone())
                    .collect::<Vec<_>>();
                let (ctx, session, required, router) = (
                    ctx.clone(),
                    session.clone(),
                    required.clone(),
                    router.clone(),
                );
                let plan = crate::store::write(store, WriteOptions::observed(), move |tx| {
                    auto_routing::current_authority(tx, &ctx)?;
                    router.auto_low_candidates(tx, &session, &required, true, &elapsed)
                })
                .await?;
                match plan {
                    Ok(plan) if !plan.is_empty() => plan,
                    other => {
                        if let Err(blocked) = &other
                            && historical_route_failure(blocked).is_some()
                        {
                            return Err(low_route_failure(blocked));
                        }
                        let from_router =
                            other.err().and_then(|blocked| match blocked.unavailable {
                                devworks_core::services::router::select::Unavailable::Cooling(
                                    until,
                                ) => Some(until),
                                _ => None,
                            });
                        let earliest = from_router
                            .into_iter()
                            .chain(cooling.values().copied().filter(|until| *until > now))
                            .min();
                        if let Some(until) = earliest {
                            wait_until_clock(clock, until, cancel).await?;
                            continue;
                        }
                        break;
                    }
                }
            }
        };
        for candidate in candidates {
            check_cancel(cancel)?;
            if candidate.ordinal != 0 {
                cooling.remove(&candidate.model_id);
            }
            match transport
                .classify(ctx, source, &candidate, &required, has_images, cancel)
                .await?
            {
                LowResult::Assigned(classification) => {
                    return commit_assignment(store, ctx, source, classification, cancel).await;
                }
                LowResult::Cooling(until) if candidate.ordinal == 0 => {
                    cooling.insert(candidate.model_id, until);
                }
                _ => {}
            }
        }
    }
    let session = session.clone();
    if crate::store::read(store, move |read| {
        Ok(read
            .router()
            .auto_route(&session)?
            .is_some_and(|record| record.decision.is_some()))
    })
    .await?
    {
        return check_cancel(cancel);
    }
    Err(failure(
        "No eligible classifier returned a valid tier.".into(),
        RetryAdvice::AfterBlockerClears,
    ))
}

fn low_route_failure(blocked: &devworks_core::services::router::RouteBlocked) -> TurnError {
    if let Some(reason) = historical_route_failure(blocked) {
        return failure(reason.into(), RetryAdvice::Never);
    }
    failure(
        format!("No eligible Low classifier: {}.", blocked.codes.join(", ")),
        RetryAdvice::AfterBlockerClears,
    )
}

fn historical_route_failure(
    blocked: &devworks_core::services::router::RouteBlocked,
) -> Option<&'static str> {
    if blocked.codes.contains(&CLAUDE_SUBSCRIPTION_RETIRED_BINDING) {
        Some(CLAUDE_SUBSCRIPTION_RETIRED_TARGET)
    } else if blocked.codes.contains(&HISTORICAL_ROUTE_UNVERIFIED) {
        Some(HISTORICAL_ROUTE_UNVERIFIED_TARGET)
    } else {
        None
    }
}

fn check_cancel(cancel: &Cancellation) -> Result<(), TurnError> {
    if cancel.is_cancelled() {
        return Err(StorageError::Cancelled.into());
    }
    Ok(())
}

fn invalid(error: impl std::fmt::Display) -> StorageError {
    StorageError::InvalidRecord(format!("automatic route: {error}"))
}

fn failure(detail: String, retry: RetryAdvice) -> TurnError {
    TurnError::Command { detail, retry }
}

pub(crate) fn capture_source(
    store: &dyn ApplicationStore,
    service: &std::sync::Arc<devworks_core::services::artifacts::ArtifactService>,
    ctx: &InvocationContext,
    origin: String,
    material: ProviderContext,
    cancel: &Cancellation,
) -> Result<Source, StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    if let Some(current) = read_snapshot(store, &ReadOptions::default(), |read| {
        read.router().auto_route(session)
    })? {
        return serde_json::from_value(current.source).map_err(invalid);
    }
    material
        .validate()
        .map_err(|_| invalid("invalid initial assignment"))?;
    let bytes = serde_json::to_vec(&material).map_err(invalid)?;
    let provenance =
        json!({"kind":"AutoTierInput","sessionId":session,"rubricVersion":RUBRIC_VERSION});
    let staged = service
        .stage_host_bytes(store, &bytes, provenance.clone())
        .map_err(|_| StorageError::ScopeDenied)?
        .map_err(|_| StorageError::ScopeDenied)?;
    let (artifacts, pending, ctx, session, cancel) = (
        service.clone(),
        staged.clone(),
        ctx.clone(),
        session.clone(),
        cancel.clone(),
    );
    let committed = run_write(store, WriteOptions::observed(), move |tx| {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if let Some(current) = tx.router().auto_route(&session)? {
            return Ok((
                serde_json::from_value(current.source).map_err(invalid)?,
                false,
            ));
        }
        let fences = auto_routing::current_authority(tx, &ctx)?;
        if tx.router().session_pin(&session)?.is_some() {
            return Err(StorageError::ScopeDenied);
        }
        let policy_digest = fences
            .into_iter()
            .find_map(|fence| match fence {
                devworks_core::ports::AuthorityFence::Policy { digest, .. } => Some(digest),
                _ => None,
            })
            .ok_or(StorageError::ScopeDenied)?;
        let version = artifacts.commit_host_bytes_in_scope(
            tx,
            &pending,
            HostArtifactPublication {
                title: "DevWorks Auto initial assignment",
                media_type: "application/vnd.devworks.provider-context+json",
                provenance,
                scope: ctx
                    .project_id()
                    .cloned()
                    .map_or(ArtifactScope::Workspace, ArtifactScope::Project),
                owner: ctx.principal().clone(),
            },
        )?;
        let source = Source {
            material: version_ref(&version),
            origin,
            rubric_version: RUBRIC_VERSION,
            authority_digest: policy_digest,
            criteria: RUBRIC
                .iter()
                .map(|(name, description)| (name.to_string(), description.to_string()))
                .collect(),
            classifier_instructions: CLASSIFIER_INSTRUCTIONS.into(),
        };
        tx.router()
            .begin_auto_route(&session, &serde_json::to_value(&source).map_err(invalid)?)?;
        Ok((source, true))
    });
    service.settle_host_bytes(store, &staged, matches!(committed, Ok((_, true))));
    committed.map(|(source, _)| source)
}

/// The exact initial assignment that the native typed and Low classifiers consume.
pub(crate) fn classifier_material(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    material: ProviderContext,
) -> Result<ProviderContext, StorageError> {
    let owner_context = read_snapshot(store, &ReadOptions::default(), |read| {
        use devworks_core::context::PrincipalKind;
        if read.stamp().store_id != *ctx.store_id()
            || read.stamp().restore_epoch != ctx.restore_epoch().get()
            || ctx.principal_kind() != PrincipalKind::Agent
            || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Agent)
        {
            return Err(StorageError::ScopeDenied);
        }
        let session = read
            .sessions()
            .session(ctx.session_id().ok_or(StorageError::ScopeDenied)?)?
            .filter(|session| {
                !session.closed()
                    && session.agent_id == *ctx.principal()
                    && session.project_id.as_ref() == ctx.project_id()
                    && session.root_id.as_ref() == ctx.root_id()
            })
            .ok_or(StorageError::ScopeDenied)?;
        let role = read
            .authority()
            .principal(ctx.principal())?
            .filter(|principal| {
                principal.active
                    && principal.kind == PrincipalKind::Agent
                    && principal.project_id == session.project_id
            })
            .and_then(|principal| principal.role)
            .ok_or(StorageError::ScopeDenied)?;
        let mut context = format!("Assigned role: {role:?}");
        if let (Some(project_id), Some(root_id)) = (ctx.project_id(), ctx.root_id()) {
            let project = read
                .projects()
                .project(project_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let root = read
                .work()
                .work(&root_id.0)?
                .ok_or(StorageError::ScopeDenied)?;
            if root.project_id != *project_id || project.lifecycle != "Active" {
                return Err(StorageError::ScopeDenied);
            }
            context.push_str(&format!(
                "\nProject: {}\nWork: {}",
                project.name, root.title
            ));
        }
        Ok(context)
    })?;
    render_classifier_prompt(owner_context, material)
}

pub(crate) fn render_classifier_prompt(
    owner_context: String,
    mut material: ProviderContext,
) -> Result<ProviderContext, StorageError> {
    let saved_role = std::mem::take(&mut material.instructions)
        .into_iter()
        .map(|block| block.text)
        .collect::<Vec<_>>()
        .join("\n");
    let owner_context = if saved_role.is_empty() {
        owner_context
    } else {
        format!("{owner_context}\nAssigned role instructions:\n{saved_role}")
    };
    let rubric = RUBRIC
        .iter()
        .map(|(tier, description)| format!("{tier}: {description}"))
        .collect::<Vec<_>>()
        .join("\n");
    material.instructions = vec![TextBlock {
        text: format!(
            "{CLASSIFIER_INSTRUCTIONS}\nReturn exactly one of Low, Mid, High, Max.\nRubric version {RUBRIC_VERSION}\n{rubric}"
        ),
        cache: None,
    }];
    material.messages.insert(
        0,
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: owner_context,
                cache: None,
            }],
        },
    );
    // The common encoder applies the request's response headroom as the output limit on
    // endpoints that support it. A Codex subscription must omit that wire parameter.
    material.parameters = GenerationParameters::default();
    material
        .validate()
        .map_err(|_| invalid("classifier context"))?;
    Ok(material)
}

pub(crate) fn material_for_decision(
    material: &ProviderContext,
) -> Result<(Vec<String>, Vec<MediaRef>), StorageError> {
    let mut text = Vec::new();
    let mut media = Vec::new();
    for block in material
        .messages
        .iter()
        .flat_map(|message| &message.content)
    {
        match block {
            ContentBlock::Text { text: value, .. } => text.push(value.clone()),
            ContentBlock::Image { artifact, .. } => media.push(MediaRef::Artifact {
                artifact: artifact.clone(),
            }),
            _ => return Err(invalid("unsupported initial assignment content")),
        }
    }
    Ok((text, media))
}

pub(crate) fn auto_decision_input(
    source: &Source,
    text: &[String],
    media: &[MediaRef],
) -> DecideInput {
    DecideInput {
        model_id: None,
        expected_model_revision: None,
        state: DynamicJson(
            json!({"rubricVersion": source.rubric_version, "initialAssignment": text}),
        ),
        questions: BoundedList(vec![NamedQuestion {
            name: BoundedText("tier".into()),
            question: DecisionQuestion::Choice {
                instructions: BoundedText(source.classifier_instructions.clone()),
                criteria: BoundedList(
                    source
                        .criteria
                        .iter()
                        .map(|(name, description)| DecisionCriterion {
                            name: BoundedText(name.clone()),
                            description: Some(BoundedText(description.clone())),
                        })
                        .collect(),
                ),
                instruction_parts: None,
            },
        }]),
        images: BoundedList(media.to_vec()),
        videos: BoundedList(Vec::new()),
        timeout_ms: PositiveCounter("30000".into()),
        use_pool: Some(true),
    }
}

async fn classify_systemone(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    text: &[String],
    media: &[MediaRef],
    cancel: &Cancellation,
    capacity: Option<&mut EffectCapacity<'_>>,
) -> Result<Option<Assignment>, TurnError> {
    let Some(service) = &engine.auto_decisions else {
        return Ok(None);
    };
    let request = auto_decision_input(source, text, media);
    let operation = {
        let (service, ctx, cancel) = (service.clone(), ctx.clone(), cancel.clone());
        crate::store::write(engine.store(), WriteOptions::observed(), move |tx| {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            service.enqueue_auto(tx, &ctx, &request)
        })
        .await?
    };
    let Some(operation) = operation else {
        return Ok(None);
    };
    let wait = wait_for_systemone(engine, ctx, source, &operation, cancel);
    match capacity {
        Some(capacity) => capacity.while_waiting(cancel, wait).await?,
        None => wait.await,
    }
}

async fn wait_for_systemone(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    operation: &OperationId,
    cancel: &Cancellation,
) -> Result<Option<Assignment>, TurnError> {
    let mut changes = engine.commit_changes();
    let wake = std::sync::Arc::new(Wake::default());
    cancel.wake_on_cancel(&wake);
    loop {
        let before = wake.generation();
        check_cancel(cancel)?;
        let completion = {
            let (store, ctx, operation) = (engine.store().clone(), ctx.clone(), operation.clone());
            crate::store::blocking(move || {
                Ok::<_, StorageError>(crate::providers::systemone::completion(
                    store.as_ref(),
                    &ctx,
                    &operation,
                ))
            })
            .await?
        };
        match completion.map_err(|fault| {
            failure(
                format!("SystemOne classification: {:?}", fault.code),
                fault.retry,
            )
        })? {
            Some(OperationCompletion::Succeeded {
                result: OperationResult::RouterDecide { value },
                ..
            }) => {
                let tier = tier_at(&value.output.value.0);
                return Ok(tier.map(|tier| {
                    assignment(
                        source,
                        tier,
                        ClassifierKind::SystemOne,
                        value.model_id,
                        value.request_id,
                    )
                }));
            }
            Some(OperationCompletion::Failed { fault, .. }) => {
                return match fault.code {
                    DomainErrorCode::BudgetHold | DomainErrorCode::PermissionDenied => {
                        Err(failure(
                            format!("SystemOne classification: {:?}", fault.code),
                            fault.retry,
                        ))
                    }
                    DomainErrorCode::Cancelled => Err(StorageError::Cancelled.into()),
                    _ => Ok(None),
                };
            }
            Some(_) => {
                return Err(failure(
                    "The SystemOne classification outcome is unknown.".into(),
                    RetryAdvice::AfterBlockerClears,
                ));
            }
            None => {}
        }
        tokio::select! {
            _ = wake.changed_after(before) => {},
            _ = changes.changed() => {},
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}

pub(crate) fn tier_at(value: &Value) -> Option<TierName> {
    value
        .pointer("/answers/tier/choice")
        .and_then(Value::as_str)
        .and_then(auto_routing::parse_tier)
}

pub(crate) fn assignment(
    source: &Source,
    tier: TierName,
    classifier: ClassifierKind,
    model_id: Id,
    request_id: Id,
) -> Assignment {
    Assignment {
        tier,
        rubric_version: source.rubric_version,
        input_digest: source.material.sha256.as_str().to_owned(),
        classifier,
        model_id,
        request_id,
    }
}

async fn commit_assignment(
    store: &Arc<dyn ApplicationStore>,
    ctx: &InvocationContext,
    source: &Source,
    decision: Assignment,
    cancel: &Cancellation,
) -> Result<(), TurnError> {
    let (ctx, source, cancelling) = (ctx.clone(), source.clone(), cancel.clone());
    crate::store::write(store, WriteOptions::observed(), move |tx| {
        if matches!(decision.classifier, ClassifierKind::SystemOne) {
            let route = tx
                .router()
                .route_request(&decision.request_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let operation = tx
                .operations()
                .operation(&route.operation_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let attempt = operation
                .latest_attempt()
                .ok_or(StorageError::ScopeDenied)?;
            let inference = tx
                .usage()
                .inference_attempt(&attempt.id.0)?
                .ok_or(StorageError::ScopeDenied)?;
            if inference.request_id != decision.request_id
                || inference.catalog_model_id != decision.model_id
                || inference.session_id.as_ref() != ctx.session_id()
                || inference.state != devworks_core::ports::storage::AttemptState::Settled
            {
                return Err(StorageError::ScopeDenied);
            }
            devworks_core::services::approvals::disclosure::validate_publication(
                tx.router(),
                ctx.session_id(),
                &inference.attempt_id,
            )?;
        }
        commit_assignment_in(tx, &ctx, &source, &decision, &cancelling)
    })
    .await?;
    // Cancellation after the decision commits must still stop the generation of this request.
    check_cancel(cancel)
}

pub(crate) fn commit_assignment_in(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    source: &Source,
    decision: &Assignment,
    cancel: &Cancellation,
) -> Result<(), StorageError> {
    if cancel.is_cancelled() {
        return Err(StorageError::Cancelled);
    }
    auto_routing::current_authority(tx, ctx)?;
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let current = tx
        .router()
        .auto_route(session)?
        .ok_or(StorageError::ScopeDenied)?;
    let saved: Source = serde_json::from_value(current.source).map_err(invalid)?;
    if source.material.sha256 != saved.material.sha256 {
        return Err(StorageError::ScopeDenied);
    }
    tx.router()
        .finish_auto_route(session, &serde_json::to_value(decision).map_err(invalid)?)?;
    Ok(())
}

pub(crate) enum LowResult {
    Assigned(Assignment),
    Cooling(i64),
    Unusable,
}

async fn classify_low(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    candidate: &LowCandidate,
    required: &[String],
    has_images: bool,
    cancel: &Cancellation,
) -> Result<LowResult, TurnError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let providers = engine.providers().ok_or(StorageError::ScopeDenied)?;
    let identity = sha256_hex(
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}",
            session.as_str(),
            source.material.sha256.as_str(),
            candidate.model_id.as_str(),
            candidate.connection_id.as_str(),
            candidate.model_revision,
            candidate.account_revision,
            candidate.ordinal,
        )
        .as_bytes(),
    );
    let (request_id, recorded) = recover_low_attempt_off_runtime(engine, &identity).await?;
    let result = if let Some(result) = recorded {
        result
    } else {
        let invocation = {
            let (engine, ctx, source, candidate, required, request) = (
                engine.clone(),
                ctx.clone(),
                source.clone(),
                candidate.clone(),
                required.to_vec(),
                request_id.clone(),
            );
            crate::store::blocking(move || {
                low_invocation(
                    &engine, &ctx, &source, &candidate, &required, has_images, &request,
                )
            })
            .await?
        };
        let Some(invocation) = invocation else {
            return Ok(LowResult::Unusable);
        };
        // The driver does synchronous store and transport work. It runs exactly as the agent
        // turn's own provider call does (spawn_blocking + block_on, a join failure reported as a
        // worker failure), so the two provider paths fail the same way.
        let produced = {
            let (providers, stopped) = (std::sync::Arc::clone(providers), cancel.clone());
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                handle.block_on(providers.produce_cancellable(invocation, Some(stopped)))
            })
            .await
            .map_err(|error| TurnError::Worker(format!("Low classifier worker: {error}")))?
        };
        let produced = match produced {
            Ok(produced) => produced,
            Err(StorageError::Cancelled) => return Err(StorageError::Cancelled.into()),
            Err(error) => match recover_low_attempt_off_runtime(engine, &identity).await? {
                (_, Some(result)) => {
                    return low_classification_off_runtime(
                        engine, ctx, source, candidate, request_id, result,
                    )
                    .await;
                }
                _ if !matches!(error, StorageError::CommitUnknown | StorageError::Busy) => {
                    // A source that failed before the durable transport boundary is safe to skip.
                    let ctx = ctx.clone();
                    crate::store::write(engine.store(), WriteOptions::observed(), move |tx| {
                        auto_routing::current_authority(tx, &ctx).map(|_| ())
                    })
                    .await?;
                    return Ok(LowResult::Unusable);
                }
                _ => return Err(error.into()),
            },
        };
        match produced.accounting {
            DriveOutcome::Refused(Admission::Blocked(block)) => {
                return Err(failure(
                    format!("Low classifier blocked by feature budget: {block:?}"),
                    RetryAdvice::AfterBlockerClears,
                ));
            }
            DriveOutcome::Refused(Admission::Fenced(fence)) => {
                return Err(failure(
                    format!("Low classifier authority changed: {fence:?}"),
                    RetryAdvice::AfterBlockerClears,
                ));
            }
            DriveOutcome::Refused(_) => return Ok(LowResult::Unusable),
            DriveOutcome::CancelledBeforeDispatch => return Err(StorageError::Cancelled.into()),
            _ => produced.result,
        }
    };
    low_classification_off_runtime(engine, ctx, source, candidate, request_id, result).await
}

/// [`recover_low_attempt`] off the runtime thread.
async fn recover_low_attempt_off_runtime(
    engine: &TurnEngine,
    identity: &str,
) -> Result<(Id, Option<ProviderResult>), TurnError> {
    let (engine, identity) = (engine.clone(), identity.to_owned());
    crate::store::blocking(move || recover_low_attempt(&engine, &identity)).await
}

/// [`low_classification_from_result`] off the runtime thread: it reads the classifier output.
async fn low_classification_off_runtime(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    candidate: &LowCandidate,
    request_id: Id,
    result: ProviderResult,
) -> Result<LowResult, TurnError> {
    let (engine, ctx, source, candidate) = (
        engine.clone(),
        ctx.clone(),
        source.clone(),
        candidate.clone(),
    );
    crate::store::blocking(move || {
        low_classification_from_result(&engine, &ctx, &source, &candidate, request_id, result)
    })
    .await
}

/// A logical receipt may precede admission. Only an attempt that could have dispatched
/// can prevent retrying this exact source, and only a settled provider result is replayed.
fn recover_low_attempt(
    engine: &TurnEngine,
    identity: &str,
) -> Result<(Id, Option<ProviderResult>), TurnError> {
    let providers = engine.providers().ok_or(StorageError::ScopeDenied)?;
    for ordinal in 0..16 {
        let request = Id::new(format!("auto-low-{identity}-{ordinal}")).map_err(invalid)?;
        let state = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
            let Some(route) = read.router().route_request(&request)? else {
                return Ok(None);
            };
            let operation = read
                .operations()
                .operation(&route.operation_id)?
                .ok_or(StorageError::ScopeDenied)?;
            for last in operation.attempts.iter().rev() {
                if let Some(attempt) = read.usage().inference_attempt(&last.id.0)? {
                    let balance = read
                        .usage()
                        .attempt_balance(&attempt.attempt_id)?
                        .map(|balance| {
                            devworks_core::services::usage::accounting::summary(&balance)
                        })
                        .transpose()?;
                    return Ok(Some((
                        attempt.state,
                        balance.and_then(|summary| summary.outcome),
                    )));
                }
            }
            Ok(None)
        })?;
        match state {
            None => return Ok((request, None)),
            Some((AttemptState::CancelledBeforeDispatch, _)) => continue,
            Some((state, outcome)) => {
                let mut result = providers.recorded_result(&request, &request)?;
                if result.outcome.is_none()
                    && state == AttemptState::Settled
                    && outcome.as_deref() == Some("Failed")
                {
                    // Encoding or another known pre-transport failure can settle Usage
                    // without a materialized provider sink.
                    result.outcome = Some(AttemptEnd::Failed);
                }
                return Ok((request, Some(result)));
            }
        }
    }
    Err(failure(
        "The Low classifier reached its safe admission retry limit.".into(),
        RetryAdvice::Never,
    ))
}

fn low_classification_from_result(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    candidate: &LowCandidate,
    request_id: Id,
    result: ProviderResult,
) -> Result<LowResult, TurnError> {
    if result.outcome == Some(AttemptEnd::UnknownTail) || result.outcome.is_none() {
        return Err(failure(
            "The Low classifier outcome is unknown.".into(),
            RetryAdvice::AfterBlockerClears,
        ));
    }
    if result.outcome != Some(AttemptEnd::Completed) {
        return Ok(result
            .retry_at_ms
            .map_or(LowResult::Unusable, LowResult::Cooling));
    }
    let Some(output) = result.result_artifact else {
        return Ok(LowResult::Unusable);
    };
    let (bytes, _) =
        match engine
            .artifacts()
            .read_exact(engine.store().as_ref(), ctx, &output, 1024)
        {
            Ok(output) => output,
            Err(ExactReadRefusal::TooLarge { .. }) => return Ok(LowResult::Unusable),
            Err(error) => return Err(crate::turn_error::artifact_read_fault(error).into()),
        };
    let tier = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| auto_routing::parse_tier(text.trim()));
    Ok(tier.map_or(LowResult::Unusable, |tier| {
        LowResult::Assigned(assignment(
            source,
            tier,
            ClassifierKind::Low,
            candidate.model_id.clone(),
            request_id,
        ))
    }))
}

fn low_invocation(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    source: &Source,
    candidate: &LowCandidate,
    required: &[String],
    has_images: bool,
    request_id: &Id,
) -> Result<Option<NativeInvocation>, StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let info = engine.store().info();
    let fences = {
        let ctx = ctx.clone();
        run_write(
            engine.store().as_ref(),
            WriteOptions::observed(),
            move |tx| auto_routing::current_authority(tx, &ctx),
        )?
    };
    read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let Some(model) = read.router().route_model(&candidate.model_id)? else {
            return Ok(None);
        };
        let Some(connection) = read.router().connection(&candidate.connection_id)? else {
            return Ok(None);
        };
        if model.revision != candidate.model_revision
            || connection.account_revision != candidate.account_revision
            || model.upstream_model_id != candidate.upstream
            || connection.profile != candidate.endpoint
        {
            return Ok(None);
        }
        let owner =
            auxiliary::ownership(read, &info, ctx).map_err(|_| StorageError::ScopeDenied)?;
        let root = ctx.root_id();
        let control = root
            .map(|id| read.runs().root_control(id))
            .transpose()?
            .flatten();
        let attribution = match (root, ctx.project_id()) {
            (Some(root), Some(project)) => {
                let work = read
                    .work()
                    .work(&root.0)?
                    .ok_or(StorageError::ScopeDenied)?;
                if work.project_id != *project {
                    return Err(StorageError::ScopeDenied);
                }
                if work.is_feature() {
                    Attribution::Feature {
                        project_id: project.clone(),
                        root_id: root.clone(),
                        assignment_id: ctx.assignment_id().cloned(),
                        job_run_id: owner.job_run_id.clone(),
                    }
                } else {
                    Attribution::Issue {
                        project_id: project.clone(),
                        root_id: root.clone(),
                        assignment_id: ctx.assignment_id().cloned(),
                        job_run_id: owner.job_run_id.clone(),
                    }
                }
            }
            (None, None) => crate::agent_turns::unrooted_attribution(ctx, session),
            (None, Some(_)) if crate::agent_turns::scheduled_job(ctx).is_some() => {
                crate::agent_turns::unrooted_attribution(ctx, session)
            }
            _ => return Err(StorageError::ScopeDenied),
        };
        let output_headroom = if candidate.endpoint == "CodexSubscriptionResponses" {
            // Apply the same conservative reserve as a conversational subscription request.
            crate::agent_turns::output_headroom(model.context_tokens)
        } else {
            OUTPUT_TOKENS
        };
        let query = PriceQuery {
            catalog_model_id: model.id.clone(),
            provider_model_id: Some(model.upstream_model_id),
            connection_id: connection.id.clone(),
            endpoint_profile: connection.profile,
            service_tier: None,
            input_tokens: None,
            cache_write_ttl_ms: None,
            processing_region: None,
            required_modalities: if has_images {
                vec!["Text".into(), "Image".into()]
            } else {
                vec!["Text".into()]
            },
        };
        let (generation, instruction, stop) = control.map_or((1, 1, 1), |c| {
            (
                c.generation,
                c.instruction_revision.max(1),
                c.stop_epoch.saturating_add(1),
            )
        });
        let revision = |n| Revision::new(n).map_err(invalid);
        let logical = RequestAdmission {
            request_id: request_id.clone(),
            purpose: Purpose::TierClassification,
            session_id: Some(session.clone()),
            project_id: ctx.project_id().cloned(),
            root_id: root.cloned(),
            model_id: model.id.clone(),
            connection_id: connection.id,
            pin_id: None,
            args_digest: String::new(),
        };
        let attempt = AttemptRequest {
            admission_key: request_id.clone(),
            request_id: request_id.clone(),
            actor_id: ctx.principal().clone(),
            work_id: owner.work_id,
            job_run_id: owner.job_run_id,
            role: owner.role.clone(),
            quote: CatalogPriceResolver.quote(read, &query)?,
            price_generation: read.usage().price_revision()?,
            override_revision: read.usage().price_override_revision(&model.id)?,
            query,
            pricing: PricingContext {
                input_semantics: InputSemantics::Unknown,
                cache_read_possible: false,
                cache_write_possible: false,
                cache_write_ttl_ms: None,
            },
            selection: AttemptSelection::TierClassifier {
                model_revision: candidate.model_revision,
                account_revision: candidate.account_revision,
                required_capabilities: required.to_vec(),
            },
            input_tokens: source.material.byte_length.get(),
            output_headroom,
            unit_headroom: Vec::new(),
            expected_context_epoch: owner.expected_context_epoch,
            dispatch: owner.dispatch,
            cache_diagnostics: Vec::new(),
        };
        Ok(Some(NativeInvocation {
            source_fences: fences,
            instruction_targets: Some(Vec::new()),
            context: ctx.clone(),
            logical,
            category: ReportCategory::for_agent_role(&owner.role),
            attempt,
            request: InferenceRequest {
                options: InferenceOptions {
                    selection: ModelSelection::Model { model_id: model.id },
                    effort: None,
                    output_schema: None,
                    deadline_ms: 30000,
                },
                authority_revision: ctx.policy_revision().clone(),
                control_generation: revision(generation)?,
                instruction_revision: revision(instruction)?,
                cancellation_revision: revision(stop)?,
                protocol: Protocol::Draft1,
                request_id: request_id.clone(),
                purpose: InferencePurpose::Semantic,
                attribution,
                input: InferenceInput::Generation {
                    session_id: session.clone(),
                    context: source.material.clone(),
                    context_epoch: Counter::new(owner.expected_context_epoch.unwrap_or(0))
                        .map_err(invalid)?,
                    tools: Vec::new(),
                    response_headroom_tokens: revision(output_headroom)?,
                    requires_images: has_images,
                    requires_parallel_tools: false,
                },
            },
            nested: None,
        }))
    })
}

pub(crate) fn cooldown_for(
    store: &dyn ApplicationStore,
    router: &devworks_core::services::router::InferenceRouter,
    session: &Id,
    intent: &RouteIntent,
    effort: &EffortName,
    required: &[String],
) -> Result<Option<i64>, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        let pin = read.router().session_pin(session)?;
        let capabilities: Vec<_> = required.iter().map(String::as_str).collect();
        router
            .availability_of(
                read,
                intent,
                effort,
                &capabilities,
                (Some(session), pin.as_ref()),
                false,
            )
            .map(|route| route.retry_at_ms.map(|time| time.get()))
            .map_err(|failure| failure.into_storage())
    })
}

pub(crate) async fn wait_until(
    engine: &TurnEngine,
    until_ms: i64,
    cancel: &Cancellation,
) -> Result<(), TurnError> {
    wait_until_clock(engine.clock.as_ref(), until_ms, cancel).await
}

async fn wait_until_clock(
    clock: &dyn devworks_core::ports::Clock,
    until_ms: i64,
    cancel: &Cancellation,
) -> Result<(), TurnError> {
    let now = clock.now_ms().get();
    let delay = Duration::from_millis(until_ms.saturating_sub(now).max(1) as u64);
    let wake = std::sync::Arc::new(Wake::default());
    cancel.wake_on_cancel(&wake);
    let before = wake.generation();
    check_cancel(cancel)?;
    tokio::select! {
        _ = wake.changed_after(before) => check_cancel(cancel),
        _ = tokio::time::sleep(delay) => check_cancel(cancel),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::services::router::{
        CLAUDE_SUBSCRIPTION_RETIRED, RouteBlocked, select::Unavailable,
    };

    #[test]
    fn only_a_retired_binding_permanently_stops_classifier_retry() {
        let mixed_pool = RouteBlocked {
            unavailable: Unavailable::Connection,
            codes: vec![CLAUDE_SUBSCRIPTION_RETIRED, "CredentialsRequired"],
        };
        assert!(matches!(
            low_route_failure(&mixed_pool),
            TurnError::Command {
                retry: RetryAdvice::AfterBlockerClears,
                ..
            }
        ));
        let retired_binding = RouteBlocked {
            unavailable: Unavailable::Unsupported,
            codes: vec![CLAUDE_SUBSCRIPTION_RETIRED_BINDING],
        };
        assert!(matches!(
            low_route_failure(&retired_binding),
            TurnError::Command {
                retry: RetryAdvice::Never,
                ..
            }
        ));
    }
}
