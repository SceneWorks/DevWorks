//! The first provider input of a materialized agent turn comes from its durable assignment
//! context. The agent cannot replace its role text, project or work brief through tool arguments.
mod native_tool_windows;

use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::fingerprint::{is_sha256_hex, sha256_hex};
use devworks_core::ports::IdKind;
use devworks_core::ports::storage::{
    ActivationOutcome, ActivationPurpose, ApplicationStore, ArtifactScope, AssignmentPurpose,
    AssignmentState, Cancellation, DeliveryFilter, ReadOptions, StorageError, StoredEpoch,
    StoredPin, WriteOptions, read_snapshot, run_write,
};
use devworks_core::ports::usage::{PriceQuery, PriceResolver};
use devworks_core::protocol::provider::{
    ArtifactRef, EndpointProfile, NativeBinding, ToolSchema, TranscriptBody,
};
use devworks_core::protocol::provider::{
    Attribution, EffortOption, InferenceInput, InferenceOptions, InferencePurpose,
    InferenceRequest, ModelSelection,
};
use devworks_core::protocol::records::{AgentRecord, EffortName, RouteChoice, RouteIntent};
use devworks_core::protocol::results::{DomainDecision, OperationResult};
use devworks_core::protocol::{
    AttemptId, CommandReply, Counter, Id, OperationState, ProjectId, Protocol, RetryAdvice,
    Revision,
};
use devworks_core::providers::context::{
    ContentBlock, GenerationParameters, Message, MessageRole, ProviderContext, ResultBlock,
    TextBlock,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Weak};
use tokio::sync::watch;

use devworks_core::services::artifacts::{host::HostArtifactPublication, version_ref};
use devworks_core::services::prices::CatalogPriceResolver;
use devworks_core::services::router::accounting::{AttemptSelection, PinFence, ReportCategory};
use devworks_core::services::router::{Purpose, RequestAdmission};
use devworks_core::services::sessions::{
    transcript::{BatchOutcome, SessionBatch, SessionWriter},
    turn,
};
use devworks_core::services::usage::accounting::AttemptRequest;
use devworks_core::services::usage::auxiliary;
use devworks_core::settings::catalog::AgentRole;

use crate::Runtime;
use crate::agent_supervisor::AgentTurnExecutor;
use crate::plan_review::{self, ScheduleResult};
use crate::providers::driver::NativeInvocation;
use crate::runs::{LaunchEnd, LaunchFuture};
use crate::store;
use crate::turn_engine::TurnEngine;
use crate::turn_error::{TurnError, artifact_read_fault};
use devworks_core::services::runs::{Target, root_assignments, substrate::ActivationFailure};
use devworks_core::services::usage::accounting::AttemptEnd;

/// The desktop-owned turn driver holds only a weak runtime reference so the supervisor does not
/// keep its own runtime alive after shutdown.
pub struct NativeAgentTurnExecutor {
    runtime: Weak<Runtime>,
}

impl NativeAgentTurnExecutor {
    pub fn new(runtime: &Arc<Runtime>) -> Self {
        Self {
            runtime: Arc::downgrade(runtime),
        }
    }
}

impl AgentTurnExecutor for NativeAgentTurnExecutor {
    fn run(
        &self,
        context: InvocationContext,
        coordinator: AgentRecord,
        stop: watch::Receiver<bool>,
    ) -> LaunchFuture {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            let Some(runtime) = runtime.upgrade() else {
                return LaunchEnd::Finished {
                    outcome: ActivationOutcome::Interrupted,
                    detail: Some("runtime stopped before agent turn".into()),
                };
            };
            // The turn holds the runtime for its whole run, as before: the engine's handles
            // alone do not keep the runtime's workers alive.
            let engine = runtime.turn_engine().clone();
            let end =
                drive_agent_turn(engine, runtime.agents().clone(), context, coordinator, stop)
                    .await;
            drop(runtime);
            end
        })
    }
}

fn turn_failure(error: impl Into<TurnError>) -> LaunchEnd {
    LaunchEnd::Failed(error.into().activation_failure())
}

fn cancelled() -> LaunchEnd {
    LaunchEnd::Finished {
        outcome: ActivationOutcome::Cancelled,
        detail: Some("agent turn stopped".into()),
    }
}

fn awaiting_plan_review() -> LaunchEnd {
    LaunchEnd::Finished {
        outcome: ActivationOutcome::Interrupted,
        detail: Some("implementation awaits a successful plan review".into()),
    }
}

async fn drive_agent_turn(
    engine: TurnEngine,
    agents: Arc<devworks_core::services::agents::AgentService>,
    ctx: InvocationContext,
    coordinator: AgentRecord,
    mut stop: watch::Receiver<bool>,
) -> LaunchEnd {
    let Some(session) = ctx.session_id() else {
        return turn_failure(StorageError::ScopeDenied);
    };
    match crate::hosted_agent::child(&engine, &ctx, &coordinator, stop.clone()).await {
        Ok(Some(end)) => return end,
        Ok(None) => {}
        Err(error) => return turn_failure(error),
    }
    let mut commits = engine.commit_changes();
    loop {
        let mut progress = TurnProgress::default();
        let end = drive_agent_turn_once(
            &engine,
            &agents,
            &ctx,
            &coordinator,
            stop.clone(),
            &mut progress,
        )
        .await;
        if !matches!(
            end,
            LaunchEnd::Finished {
                outcome: ActivationOutcome::Completed,
                ..
            }
        ) {
            return end;
        }
        loop {
            if *stop.borrow() {
                return cancelled();
            }
            commits.borrow_and_update();
            match crate::watch::agent_input(&engine, session, progress.input_sequence).await {
                Ok(crate::watch::AgentInput::Ready) => break,
                Ok(crate::watch::AgentInput::Finished) => return end,
                Ok(crate::watch::AgentInput::Waiting) => {
                    if let Err(error) = plan_review::wait_for_change(&mut commits, &mut stop).await
                    {
                        return if matches!(error, StorageError::Cancelled) {
                            cancelled()
                        } else {
                            turn_failure(error)
                        };
                    }
                }
                Err(error) => return turn_failure(error),
            }
        }
    }
}

#[derive(Default)]
struct TurnProgress {
    input_sequence: i64,
    retry_at_ms: Option<i64>,
    credentials_rejected: bool,
}

async fn drive_agent_turn_once(
    engine: &TurnEngine,
    agents: &Arc<devworks_core::services::agents::AgentService>,
    ctx: &InvocationContext,
    coordinator: &AgentRecord,
    mut stop: watch::Receiver<bool>,
    progress: &mut TurnProgress,
) -> LaunchEnd {
    if *stop.borrow() {
        return cancelled();
    }
    let Some(session_id) = ctx.session_id().cloned() else {
        return turn_failure(StorageError::ScopeDenied);
    };
    let Some(assignment_id) = ctx.assignment_id().cloned() else {
        return turn_failure(StorageError::ScopeDenied);
    };
    let Some((activation_id, epoch)) = ctx.activation() else {
        return turn_failure(StorageError::ScopeDenied);
    };
    let activation_id = activation_id.clone();
    if !is_plan_reviewer(coordinator)
        && let Err(error) = acknowledge_native_instructions(engine, ctx).await
    {
        return turn_failure(error);
    }
    let is_feature_coordinator =
        coordinator.role_id.as_str() == AgentRole::FeatureCoordinator.as_str();
    if is_feature_coordinator {
        match plan_review::schedule(engine, agents, ctx, &mut stop, false).await {
            Ok(ScheduleResult::Failed { .. }) => return awaiting_plan_review(),
            Ok(_) => {}
            Err(StorageError::Cancelled) => return cancelled(),
            Err(error) => return turn_failure(error),
        }
    }
    let control = engine.runs().service().clone();
    let session = session_id.clone();
    let turn = match store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        control.begin_turn(tx, &session, &assignment_id, &activation_id, epoch)
    })
    .await
    {
        Ok(Ok(turn)) => turn,
        Ok(Err(fenced)) => {
            return LaunchEnd::Failed(ActivationFailure::Transient(format!(
                "agent turn fenced: {fenced:?}"
            )));
        }
        Err(error) => return turn_failure(error),
    };
    let cancellation = Cancellation::new();
    let signal = cancellation.clone();
    // Set after the cancellation, so a held call's wait ends as soon as the turn is stopped.
    let (stopped_tx, stopped) = watch::channel(false);
    let mut stop_bridge = stop.clone();
    let bridge = tokio::spawn(async move {
        while !*stop_bridge.borrow() && stop_bridge.changed().await.is_ok() {}
        signal.cancel();
        stopped_tx.send_replace(true);
        // Keep the sender until the loop ends: a closed channel would end every wait at once.
        std::future::pending::<()>().await;
    });
    let is_coordinator = is_feature_coordinator
        || coordinator.role_id.as_str() == AgentRole::IssueCoordinator.as_str();
    let mut reviews = is_coordinator.then(|| CoordinatorReview {
        agents,
        offered_reports: HashSet::new(),
        feature: is_feature_coordinator,
    });
    let mut result = run_native_loop(
        engine,
        ctx,
        coordinator,
        reviews.as_mut(),
        Stop {
            cancellation: &cancellation,
            stopped: stopped.clone(),
        },
        progress,
    )
    .await;
    if is_plan_reviewer(coordinator) && !cancellation.is_cancelled() {
        let mut report = review_report(engine, ctx, result).await;
        if report.as_ref().is_ok_and(|report| report.needs_source) {
            report = match crate::plan_review::enable_sources(engine, ctx).await {
                Ok(()) => {
                    let result = run_native_loop(
                        engine,
                        ctx,
                        coordinator,
                        None,
                        Stop {
                            cancellation: &cancellation,
                            stopped: stopped.clone(),
                        },
                        progress,
                    )
                    .await;
                    review_report(engine, ctx, result).await
                }
                Err(error) => Err(error.into()),
            };
        }
        result = if cancellation.is_cancelled() {
            Err(StorageError::Cancelled.into())
        } else {
            crate::plan_review::settle(
                engine,
                ctx,
                report.map_err(|error| format!("Native plan review failed: {error:?}")),
            )
            .await
            .map_err(Into::into)
        };
    } else if coordinator.role_id.as_str() == AgentRole::CodeReviewer.as_str()
        && !cancellation.is_cancelled()
    {
        if result.is_ok() {
            result = crate::code_review::complete(engine, ctx)
                .await
                .map_err(Into::into);
        }
        if result.is_err() {
            let _ = crate::code_review::fail(engine, ctx).await;
        }
    } else if let Some(reviews) = reviews.as_mut() {
        // The active coordinator still owns any review discovered while its children drain.
        let mut commits = engine.commit_changes();
        let mut drain_stop = stopped;
        while !cancellation.is_cancelled() {
            let own_effect_held = matches!(
                result,
                Err(TurnError::PlanReviewUnavailable {
                    independent_scope: true
                })
            );
            if result.is_err() && !own_effect_held {
                break;
            }
            commits.borrow_and_update();
            if let Err(error) = crate::code_review::schedule(engine, agents, ctx).await {
                result = Err(error.into());
                break;
            }
            match crate::code_review::pending(engine, ctx).await {
                Ok(true) => {
                    if let Err(error) =
                        plan_review::wait_for_change(&mut commits, &mut drain_stop).await
                    {
                        result = Err(error.into());
                        break;
                    }
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    result = Err(error.into());
                    break;
                }
            }
            let scheduled = if reviews.feature {
                plan_review::schedule(engine, agents, ctx, &mut drain_stop, true).await
            } else {
                Ok(ScheduleResult::Idle)
            };
            let scheduled = match scheduled {
                Ok(scheduled) => scheduled,
                Err(error) => {
                    result = Err(error.into());
                    break;
                }
            };
            if matches!(
                scheduled,
                ScheduleResult::Failed {
                    independent_scope: false
                }
            ) {
                result = Err(TurnError::PlanReviewUnavailable {
                    independent_scope: false,
                });
                break;
            }
            let new_report = match reviews.offer_reports(engine, ctx, true).await {
                Ok(new_report) => new_report,
                Err(error) => {
                    result = Err(error.into());
                    break;
                }
            };
            let watcher_input = if result.is_ok() {
                match crate::watch::notice_after_input(engine, &session_id, progress.input_sequence)
                    .await
                {
                    Ok(watcher_input) => watcher_input,
                    Err(error) => {
                        result = Err(error.into());
                        break;
                    }
                }
            } else {
                false
            };
            if new_report || watcher_input || matches!(scheduled, ScheduleResult::Complete) {
                result = run_native_loop(
                    engine,
                    ctx,
                    coordinator,
                    Some(reviews),
                    Stop {
                        cancellation: &cancellation,
                        stopped: drain_stop.clone(),
                    },
                    progress,
                )
                .await;
                continue;
            }
            let review_failed = matches!(scheduled, ScheduleResult::Failed { .. });
            match children_to_drain(engine, ctx, review_failed).await {
                Ok(ChildrenToDrain { runnable: true, .. }) => {
                    if let Err(error) =
                        plan_review::wait_for_change(&mut commits, &mut drain_stop).await
                    {
                        result = Err(error.into());
                        break;
                    }
                }
                Ok(children) => {
                    // Independent children have finished. Keep held children and their effects
                    // attached to their sessions for the next activation rather than completing them.
                    if children.held || own_effect_held {
                        result = Err(TurnError::PlanReviewUnavailable {
                            independent_scope: review_failed,
                        });
                    }
                    break;
                }
                Err(error) => {
                    result = Err(error.into());
                    break;
                }
            }
        }
    }
    if *stop.borrow() {
        cancellation.cancel();
    }
    bridge.abort();
    let control = engine.runs().service().clone();
    let turn_id = turn.turn_id;
    let completed = result.is_ok() && !cancellation.is_cancelled();
    let end = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        control.end_turn(tx, &session_id, &turn_id, completed)
    })
    .await;
    match end {
        Ok(Ok(())) => {}
        Ok(Err(fenced)) => {
            return LaunchEnd::Failed(ActivationFailure::Transient(format!(
                "agent turn end fenced: {fenced:?}"
            )));
        }
        Err(error) => return turn_failure(error),
    }
    match result {
        Ok(()) if cancellation.is_cancelled() => cancelled(),
        Ok(()) => LaunchEnd::Finished {
            outcome: ActivationOutcome::Completed,
            detail: None,
        },
        Err(TurnError::PlanReviewUnavailable { .. }) => awaiting_plan_review(),
        Err(error) if error.is_cancelled() && cancellation.is_cancelled() => cancelled(),
        Err(TurnError::Cooling { until_ms }) => LaunchEnd::Failed(ActivationFailure::RateLimited {
            until_ms,
            detail: "The assigned tier is cooling down.".into(),
        }),
        Err(error) if progress.retry_at_ms.is_some() => {
            LaunchEnd::Failed(ActivationFailure::RateLimited {
                until_ms: progress.retry_at_ms.expect("checked above"),
                detail: format!("native agent provider cooldown: {error:?}"),
            })
        }
        // The provider rejected the credential: its credentials hold explains the wait and
        // clears on repair. Retrying (not escalating) lets the root resume even when the repair
        // lands before this failure is reported.
        Err(error) if progress.credentials_rejected => {
            LaunchEnd::Failed(ActivationFailure::Transient(format!(
                "native agent provider rejected the credential: {error:?}"
            )))
        }
        Err(error) => turn_failure(error),
    }
}

async fn review_report(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    result: Result<(), TurnError>,
) -> Result<devworks_core::services::work::plan_review::Report, TurnError> {
    result?;
    Ok(crate::plan_review::report(engine, ctx).await?)
}

pub(crate) fn is_plan_reviewer(agent: &AgentRecord) -> bool {
    agent.role_id.as_str() == AgentRole::PlanReviewer.as_str()
}

async fn acknowledge_native_instructions(
    engine: &TurnEngine,
    ctx: &InvocationContext,
) -> Result<(), StorageError> {
    let (activation_id, epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let control = engine.runs().service().clone();
    let coordinator_assignment = ctx
        .assignment_id()
        .ok_or(StorageError::ScopeDenied)?
        .clone();
    let execution = activation_id.clone();
    let ack = store::write(engine.store(), WriteOptions::observed(), move |tx| {
        control.acknowledge_assignment_instructions(tx, &coordinator_assignment, &execution, epoch)
    })
    .await;
    match ack {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_fenced)) => Err(StorageError::Cancelled),
        Err(error) => Err(error),
    }
}

/// Longest wait before a held tool call is dispatched again when no admitted command changed
/// state. It covers changes that are not commands, such as an edited guidance file.
const HELD_CALL_RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

/// How a turn learns it was stopped: the flag its blocking work checks, and a signal its waits
/// select on.
struct Stop<'a> {
    cancellation: &'a Cancellation,
    stopped: watch::Receiver<bool>,
}

/// Shortest time between two dispatches of a held call. A failing store answers each
/// submission "status unknown", which counts as a change; this keeps that from spinning.
const HELD_CALL_SPACING: std::time::Duration = std::time::Duration::from_millis(500);

/// Waits until an admitted command may have changed state (an approval decision, its
/// readmission, a reconcile), the turn is stopped, or [`HELD_CALL_RECHECK`] elapses, and at
/// least [`HELD_CALL_SPACING`] after the dispatch that left the call held.
async fn wait_for_state_change(
    changes: &mut watch::Receiver<u64>,
    stop: &mut Stop<'_>,
    dispatched: tokio::time::Instant,
) {
    tokio::select! {
        _ = changes.changed() => {}
        _ = stop.stopped.wait_for(|stopped| *stopped) => {}
        _ = tokio::time::sleep(HELD_CALL_RECHECK) => {}
    }
    if !*stop.stopped.borrow() {
        tokio::time::sleep_until(dispatched + HELD_CALL_SPACING).await;
    }
}

/// The turn fails on this many consecutive stale-head refusals of one request against one context
/// version. A real race changes the head or the request on the retry, so a repeat is not a race;
/// the third attempt only adds margin.
const STALE_HEAD_ATTEMPTS: u32 = 3;

struct CoordinatorReview<'a> {
    feature: bool,
    agents: &'a Arc<devworks_core::services::agents::AgentService>,
    offered_reports: HashSet<Id>,
}

impl CoordinatorReview<'_> {
    async fn offer_reports(
        &mut self,
        engine: &TurnEngine,
        ctx: &InvocationContext,
        include_pending: bool,
    ) -> Result<bool, StorageError> {
        let feature = ctx.root_id().ok_or(StorageError::ScopeDenied)?.0.clone();
        let reports = store::read(engine.store(), move |snapshot| {
            devworks_core::services::work::plan_review::reports_needing_disposition(
                snapshot.work(),
                snapshot.indexing(),
                &feature,
                include_pending,
            )
        })
        .await?;
        let previous = self.offered_reports.len();
        self.offered_reports.extend(reports);
        Ok(self.offered_reports.len() > previous)
    }
}

async fn run_native_loop(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    mut review: Option<&mut CoordinatorReview<'_>>,
    mut stop: Stop<'_>,
    turn_progress: &mut TurnProgress,
) -> Result<(), TurnError> {
    let cancellation = stop.cancellation;
    // Marked seen before each dispatch, so a change committed while a call is dispatched still
    // wakes the wait that follows it.
    let mut changes = engine.state_changes();
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let isolated_code_review = {
        let (engine, ctx, agent) = (engine.clone(), ctx.clone(), agent.clone());
        store::blocking(move || {
            ensure_membership_context(&engine, &ctx, &agent)?;
            Ok::<_, TurnError>(
                agent.role_id.as_str() == AgentRole::CodeReviewer.as_str()
                    && crate::code_review::bound(&engine, &ctx)?.is_some(),
            )
        })
        .await?
    };
    let mut recovered = recover_head(engine, ctx, session_id).await?;
    let mut sweep = ToolWindowSweep::default();
    let mut previous_tool_windows = None;
    // The digest of the last context this turn compacted to.
    let mut compacted: Option<String> = None;
    // Consecutive stale-head refusals of one request against one context version.
    let mut stale_refusals = None;
    let mut stale_preparations = None;
    loop {
        if cancellation.is_cancelled() {
            return Err(StorageError::Cancelled.into());
        }
        if is_plan_reviewer(agent) {
            let reviewer = ctx.clone();
            let current = store::read(engine.store(), move |snapshot| {
                crate::plan_review::attempt_is_current_in(snapshot, &reviewer)
            })
            .await?;
            if !current {
                return Err(StorageError::ScopeDenied.into());
            }
        }
        if let Some(review) = review.as_ref() {
            crate::code_review::schedule(engine, review.agents, ctx).await?;
        }
        if let Some(review) = review.as_ref()
            && review.feature
            && matches!(
                plan_review::schedule(engine, review.agents, ctx, &mut stop.stopped, false).await?,
                ScheduleResult::Failed { .. }
            )
        {
            return Err(TurnError::PlanReviewUnavailable {
                independent_scope: false,
            });
        }
        let (mut head, mut binding, observed_sequence) = match recovered.take() {
            Some(value) => value,
            None => {
                let material = {
                    let (engine, ctx, agent) = (engine.clone(), ctx.clone(), agent.clone());
                    store::blocking(move || {
                        if !crate::auto_routing::needs_assignment(&engine, &ctx)? {
                            return Ok(None);
                        }
                        classifier_assignment_context(engine.store().as_ref(), &ctx, &agent)
                            .map(Some)
                    })
                    .await?
                };
                if let Some(material) = material {
                    crate::auto_routing::assign(
                        engine,
                        ctx,
                        agent.assignment_id.0.as_str().to_owned(),
                        material,
                        cancellation,
                        None,
                    )
                    .await?;
                }
                let (engine, ctx, agent, session, stopped) = (
                    engine.clone(),
                    ctx.clone(),
                    agent.clone(),
                    session_id.clone(),
                    cancellation.clone(),
                );
                let (head, binding) = tokio::task::spawn_blocking(move || {
                    let tools_required = !isolated_code_review
                        && !engine
                            .providers()
                            .ok_or(StorageError::ScopeDenied)?
                            .schemas()
                            .selected_agent_tools(&ctx)?
                            .is_empty();
                    let needs_images = !isolated_code_review
                        && context_has_images(&initial_context(
                            engine.store().as_ref(),
                            &ctx,
                            &agent,
                        )?);
                    let route = route_context_head(
                        &engine,
                        &ctx,
                        &session,
                        0,
                        None,
                        tools_required,
                        needs_images,
                    )?;
                    Ok::<_, TurnError>(publish_first_context_until(
                        &engine,
                        &ctx,
                        &agent,
                        &route,
                        &|| stopped.is_cancelled(),
                    )?)
                })
                .await
                .map_err(|error| TurnError::Worker(format!("initial context worker: {error}")))??;
                (head, binding, 0)
            }
        };
        let unpublished = {
            let (engine, ctx, session) = (engine.clone(), ctx.clone(), session_id.clone());
            store::blocking(move || {
                unpublished_turn(engine.store().as_ref(), &ctx, &session, observed_sequence)
            })
            .await?
        };
        if let Some(unpublished) = unpublished {
            let (attempt_id, has_tools) = match unpublished {
                UnpublishedTurn::Settled {
                    attempt_id,
                    has_tools,
                } => (attempt_id, has_tools),
                UnpublishedTurn::Interrupted {
                    attempt_id,
                    sequence,
                    facts,
                } => {
                    let (worker, worker_ctx) = (engine.clone(), ctx.clone());
                    store::blocking(move || {
                        publish_interruption(
                            &worker,
                            &worker_ctx,
                            (&head, &binding),
                            attempt_id,
                            sequence,
                            facts,
                        )
                    })
                    .await?;
                    recovered = recover_head(engine, ctx, session_id).await?;
                    continue;
                }
            };
            if has_tools {
                changes.borrow_and_update();
                let dispatched = tokio::time::Instant::now();
                engine
                    .dispatch_pending_async(ctx, session_id, Some(cancellation))
                    .await?;
                let pending = {
                    let (engine, ctx, session) = (engine.clone(), ctx.clone(), session_id.clone());
                    store::blocking(move || {
                        crate::tool_turn::pending_calls(engine.store().as_ref(), &ctx, &session)
                    })
                    .await?
                };
                if !pending.is_empty() {
                    // A call without an answer yet (an unknown command status, a refusal that
                    // needs reconciliation) is held: dispatch it again only once something
                    // changed, never on a timer that re-admits it every few hundred ms.
                    wait_for_state_change(&mut changes, &mut stop, dispatched).await;
                    recovered = Some((head, binding, observed_sequence));
                    continue;
                }
            }
            {
                let (engine, ctx, session) = (engine.clone(), ctx.clone(), session_id.clone());
                store::blocking(move || {
                    let material = crate::tool_turn::continuation_context(
                        engine.store().as_ref(),
                        engine.artifacts(),
                        &ctx,
                        crate::tool_turn::TurnSource {
                            session_id: &session,
                            attempt_id: &attempt_id,
                            after_sequence: observed_sequence,
                            has_tools,
                        },
                        &binding,
                        &head,
                    )?;
                    publish_agent_continuation(&engine, &ctx, &attempt_id, &binding, material)
                })
                .await?;
            }
            recovered = recover_head(engine, ctx, session_id).await?;
            continue;
        }
        wait_for_running_tool_results(engine, ctx, session_id, cancellation, None).await?;
        let prepared = {
            let (engine, ctx, session, head, is_reviewer) = (
                engine.clone(),
                ctx.clone(),
                session_id.clone(),
                head.clone(),
                is_plan_reviewer(agent),
            );
            let previous = previous_tool_windows.clone();
            tokio::task::spawn_blocking(move || {
                prepare_generation_context(
                    &engine,
                    &ctx,
                    &session,
                    head,
                    binding,
                    is_reviewer,
                    previous.as_ref(),
                )
            })
            .await
            .map_err(|error| TurnError::Worker(format!("generation context worker: {error}")))?
        };
        let (prepared_head, prepared_binding, route, windows) = match prepared {
            Ok(prepared) => {
                stale_preparations = None;
                prepared
            }
            Err(TurnError::Store(StorageError::ScopeDenied)) => {
                if !head_became_stale(engine, ctx, session_id, &head).await? {
                    return Err(StorageError::ScopeDenied.into());
                }
                let position = {
                    let (owner, session) = (engine.store().clone(), session_id.clone());
                    store::blocking(move || transcript_position(owner.as_ref(), &session)).await?
                };
                let failure = (head.version_id.clone(), position);
                if stale_preparations.as_ref() == Some(&failure) {
                    return Err(StorageError::ScopeDenied.into());
                }
                stale_preparations = Some(failure);
                recovered = recover_head(engine, ctx, session_id).await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        head = prepared_head;
        binding = prepared_binding;
        let window = sweep.window(&windows);
        previous_tool_windows = Some(windows.clone());
        if !is_plan_reviewer(agent) {
            acknowledge_native_instructions(engine, ctx).await?;
        }
        // A context this turn just compacted is sent as it is, even if it still reaches the
        // threshold: compacting it again could not shrink it.
        let due = !is_plan_reviewer(agent)
            && !isolated_code_review
            && compacted.as_deref() != Some(head.sha256.as_str())
            && {
                let (engine, ctx, route, head) =
                    (engine.clone(), ctx.clone(), route.clone(), head.clone());
                let windows = windows.clone();
                store::blocking(move || {
                    compaction_due(&engine, &ctx, &route, &head, &windows, window)
                })
                .await?
            };
        if due {
            match compact(
                engine,
                ctx,
                &route,
                &binding,
                &head,
                cancellation,
                &mut turn_progress.retry_at_ms,
            )
            .await
            {
                Ok(root) => compacted = Some(root.sha256.as_str().to_owned()),
                Err(TurnError::Store(StorageError::ScopeDenied)) => {
                    if !head_became_stale(engine, ctx, session_id, &head).await? {
                        return Err(StorageError::ScopeDenied.into());
                    }
                }
                Err(error) => return Err(error),
            }
            recovered = recover_head(engine, ctx, session_id).await?;
            continue;
        }
        let invocation = {
            let (engine, ctx, binding, head, route) = (
                engine.clone(),
                ctx.clone(),
                binding.clone(),
                head.clone(),
                route.clone(),
            );
            tokio::task::spawn_blocking(move || {
                plan_prepared_generation_window(
                    &engine, &ctx, &route, &binding, &head, &windows, window,
                )
            })
            .await
            .map_err(|error| TurnError::Worker(format!("generation request worker: {error}")))??
        };
        let attempt = (
            invocation.request.request_id.clone(),
            head.version_id.clone(),
        );
        changes.borrow_and_update();
        let dispatched = tokio::time::Instant::now();
        // The worker's TurnEngine clone does not own the runtime: the launch that calls
        // drive_agent_turn holds an upgraded Arc<Runtime> for the whole turn, which keeps the
        // runtime alive until this blocking task is awaited.
        let worker = engine.clone();
        let stopped = cancellation.clone();
        let handle = tokio::runtime::Handle::current();
        let progress = tokio::task::spawn_blocking(move || {
            handle.block_on(worker.produce_and_dispatch_native_turn(invocation, Some(stopped)))
        })
        .await
        .map_err(|error| TurnError::Worker(format!("agent turn worker: {error}")))?;
        let progress = match progress {
            Ok(progress) => progress,
            Err(StorageError::ScopeDenied) => {
                if !head_became_stale(engine, ctx, session_id, &head).await? {
                    return Err(StorageError::ScopeDenied.into());
                }
                // A concurrent publication changes the head or the request on the retry. The
                // same request refused against the same head again is not a race.
                stale_refusals = match stale_refusals.take() {
                    Some((count, last)) if last == attempt => Some((count + 1, last)),
                    _ => Some((1, attempt)),
                };
                if let Some((count, (request_id, version_id))) = &stale_refusals
                    && *count >= STALE_HEAD_ATTEMPTS
                {
                    return Err(TurnError::Store(StorageError::InvalidRecord(format!(
                        "agent turn made no progress: request {} against context version {} \
                         was refused {count} times",
                        request_id.as_str(),
                        version_id.as_str()
                    ))));
                }
                recovered = recover_head(engine, ctx, session_id).await?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        stale_refusals = None;
        use devworks_core::services::usage::{accounting::Admission, host::DriveOutcome};
        if matches!(
            progress.provider.accounting,
            DriveOutcome::Refused(Admission::SourceChanged(_))
        ) {
            let session = session_id.clone();
            let changed = store::read(engine.store(), move |read| {
                Ok(read
                    .router()
                    .session_pin(&session)?
                    .is_some_and(|pin| !route_pin_matches(&pin, &route)))
            })
            .await?;
            if changed {
                return Err(TurnError::RouteChanged);
            }
        }
        if let Some(sequence) = progress.provider.result.turn_start_sequence {
            turn_progress.input_sequence = sequence;
        }
        if cancellation.is_cancelled() {
            return Err(StorageError::Cancelled.into());
        }
        match progress.provider.result.outcome {
            Some(AttemptEnd::Completed) if progress.continuation.is_some() => {
                if sweep.complete_window() {
                    if wait_for_linked_effects(
                        engine,
                        ctx,
                        session_id,
                        review.as_deref_mut(),
                        &mut stop,
                    )
                    .await?
                    {
                        // A review may have found a gap that needs the coordinator's disposition
                        // before the same durable effect can dispatch.
                        sweep.restart();
                        recovered = recover_head(engine, ctx, session_id).await?;
                        continue;
                    }
                    return Ok(());
                }
                recovered = recover_head(engine, ctx, session_id).await?;
            }
            Some(AttemptEnd::ToolCallsReady) if progress.continuation.is_some() => {
                sweep.after_tools();
                recovered = recover_head(engine, ctx, session_id).await?;
            }
            Some(AttemptEnd::ToolCallsReady) => {
                // An approval or a still-running operation can delay the initial result. The
                // native request is durable: replaying its key resumes the pending dispatches
                // without sending a second provider request.
                wait_for_state_change(&mut changes, &mut stop, dispatched).await;
                recovered = recover_head(engine, ctx, session_id).await?.or(Some((
                    head,
                    binding,
                    observed_sequence,
                )));
            }
            Some(AttemptEnd::Cancelled) => return Err(StorageError::Cancelled.into()),
            outcome => {
                turn_progress.retry_at_ms = progress.provider.result.retry_at_ms;
                turn_progress.credentials_rejected = progress
                    .provider
                    .result
                    .faults
                    .iter()
                    .any(|fault| fault.starts_with("Authentication:"));
                return Err(TurnError::Provider {
                    outcome,
                    faults: progress.provider.result.faults,
                });
            }
        }
    }
}

/// [`TurnEngine::recover_native_context_head`] off the runtime thread.
async fn recover_head(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session: &Id,
) -> Result<Option<(ArtifactRef, NativeBinding, i64)>, StorageError> {
    let (engine, ctx, session) = (engine.clone(), ctx.clone(), session.clone());
    store::blocking(move || engine.recover_native_context_head(&ctx, &session)).await
}

/// [`crate::tool_turn::native_head_became_stale`] off the runtime thread.
async fn head_became_stale(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session: &Id,
    head: &ArtifactRef,
) -> Result<bool, StorageError> {
    let (engine, ctx, session, head) = (engine.clone(), ctx.clone(), session.clone(), head.clone());
    store::blocking(move || {
        crate::tool_turn::native_head_became_stale(engine.store().as_ref(), &ctx, &session, &head)
    })
    .await
}

pub(crate) fn recover_interrupted_workspace_turn(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session: &Id,
) -> Result<(), StorageError> {
    loop {
        let Some((head, binding, observed)) = engine.recover_native_context_head(ctx, session)?
        else {
            return Ok(());
        };
        let Some(UnpublishedTurn::Interrupted {
            attempt_id,
            sequence,
            facts,
        }) = unpublished_turn(engine.store().as_ref(), ctx, session, observed)?
        else {
            return Ok(());
        };
        publish_interruption(engine, ctx, (&head, &binding), attempt_id, sequence, facts)?;
    }
}

fn publish_interruption(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    (head, binding): (&ArtifactRef, &NativeBinding),
    attempt: AttemptId,
    sequence: i64,
    facts: Vec<TranscriptBody>,
) -> Result<(), StorageError> {
    let store = engine.store().as_ref();
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let bytes = engine
        .artifacts()
        .read_exact(store, ctx, head, 8 * 1024 * 1024)
        .map_err(artifact_read_fault)?
        .0;
    let mut context: ProviderContext = serde_json::from_slice(&bytes)
        .map_err(|_| StorageError::InvalidRecord("agent context head".into()))?;
    context.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "Host notice: The previous assistant response was interrupted before completion. \
                Continue from the last completed step; do not assume the partial response was applied.".into(),
            cache: None,
        }],
    });
    for fact in facts {
        crate::tool_turn::append_context_fact(
            &mut context,
            store,
            engine.artifacts(),
            ctx,
            session,
            fact,
        )?;
    }
    publish_agent_continuation(
        engine,
        ctx,
        &attempt,
        binding,
        crate::tool_turn::ContinuationMaterial {
            context,
            observed_sequence: sequence,
        },
    )
}

/// A watcher can publish while an interrupted or settled exchange is being rebuilt. Recheck
/// the transcript from the last published head when that concurrent append rejects publication.
fn publish_agent_continuation(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    attempt: &AttemptId,
    binding: &NativeBinding,
    material: crate::tool_turn::ContinuationMaterial,
) -> Result<(), StorageError> {
    let store = engine.store().as_ref();
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let observed = material.observed_sequence;
    match crate::tool_turn::publish_continuation(
        store,
        engine.artifacts(),
        ctx,
        session,
        attempt,
        binding,
        material,
    ) {
        Ok(_) => Ok(()),
        Err(StorageError::ScopeDenied) if transcript_position(store, session)? > observed => Ok(()),
        Err(error) => Err(error),
    }
}

/// Recover the actual SessionWriter continuation, including settled native provider items,
/// initial tool responses and any later host input. Shared with source-phase trial turns.
pub(crate) fn recover_generation_context(
    store: &dyn ApplicationStore,
    artifacts: &Arc<devworks_core::services::artifacts::ArtifactService>,
    ctx: &InvocationContext,
) -> Result<(ArtifactRef, NativeBinding, i64), StorageError> {
    use crate::tool_turn;
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let (mut head, binding, sequence) =
        tool_turn::recover_context_head(store, artifacts, ctx, session)?
            .ok_or(StorageError::ScopeDenied)?;
    if let Some(turn) = unpublished_turn(store, ctx, session, sequence)? {
        let UnpublishedTurn::Settled {
            attempt_id,
            has_tools,
        } = turn
        else {
            return Err(StorageError::ScopeDenied);
        };
        let material = tool_turn::continuation_context(
            store,
            artifacts,
            ctx,
            tool_turn::TurnSource {
                session_id: session,
                attempt_id: &attempt_id,
                after_sequence: sequence,
                has_tools,
            },
            &binding,
            &head,
        )?;
        head = tool_turn::publish_continuation(
            store,
            artifacts,
            ctx,
            session,
            &attempt_id,
            &binding,
            material,
        )?;
    }
    let head = tool_turn::append_operation_updates(store, artifacts, ctx, session, &head)?;
    let (current, actual_binding, observed) =
        tool_turn::recover_context_head(store, artifacts, ctx, session)?
            .ok_or(StorageError::ScopeDenied)?;
    if current != head
        || actual_binding != binding
        || observed != transcript_position(store, session)?
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok((current, actual_binding, observed))
}

fn transcript_position(store: &dyn ApplicationStore, session: &Id) -> Result<i64, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |snapshot| {
        snapshot
            .sessions()
            .session(session)?
            .map(|row| row.last_durable_sequence())
            .ok_or(StorageError::ScopeDenied)
    })
}

struct ChildrenToDrain {
    runnable: bool,
    held: bool,
}

async fn children_to_drain(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    independent_only: bool,
) -> Result<ChildrenToDrain, StorageError> {
    let root = ctx.root_id().cloned().ok_or(StorageError::ScopeDenied)?;
    let session = ctx.session_id().cloned().ok_or(StorageError::ScopeDenied)?;
    let control = engine.runs().service().clone();
    store::read(engine.store(), move |snapshot| {
        let work = snapshot
            .sessions()
            .work_root(&root)?
            .ok_or(StorageError::ScopeDenied)?;
        use devworks_core::ports::storage::{MAX_PAGE, WatcherFilter, WatcherPhase};
        let mut watched = HashSet::new();
        let filter = WatcherFilter::Session(session);
        let mut before = None;
        loop {
            let page = snapshot.watchers().watchers(
                &filter,
                &[WatcherPhase::Active],
                before.as_ref().map(|(time, id)| (*time, id)),
                MAX_PAGE,
            )?;
            watched.extend(
                page.iter().filter_map(|watcher| {
                    watcher.assignment.as_ref().map(|source| source.id.clone())
                }),
            );
            if page.len() < usize::from(MAX_PAGE) {
                break;
            }
            before = page
                .last()
                .map(|watcher| (watcher.created_at_ms, watcher.id.clone()));
        }
        let mut held = false;
        for assignment in root_assignments(snapshot.runs(), &root, true)? {
            // The ordinary watcher wait keeps the activation alive after this turn. End
            // the turn so its own watched child can wake it through the durable event path.
            if assignment.purpose != AssignmentPurpose::Child || watched.contains(&assignment.id) {
                continue;
            }
            if !independent_only
                || control
                    .evaluate(
                        snapshot.runs(),
                        &work,
                        &Target::Assignment(assignment.id),
                        ActivationPurpose::Implementation,
                    )?
                    .eligible
            {
                return Ok(ChildrenToDrain {
                    runnable: true,
                    held,
                });
            }
            held = true;
        }
        Ok(ChildrenToDrain {
            runnable: false,
            held,
        })
    })
    .await
}

async fn held_delivery(
    engine: &TurnEngine,
    pending: Vec<devworks_core::protocol::OperationId>,
) -> Result<bool, StorageError> {
    let control = engine.runs().service().clone();
    store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        for operation_id in pending {
            let page = tx.queue().deliveries(
                &DeliveryFilter {
                    consumer: None,
                    operation_id: Some(operation_id),
                },
                None,
                500,
            )?;
            for entry in page.entries {
                if !control.permits_implementation_delivery(tx, &entry)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })
    .await
}

async fn wait_for_linked_effects(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session_id: &Id,
    mut review: Option<&mut CoordinatorReview<'_>>,
    stop: &mut Stop<'_>,
) -> Result<bool, TurnError> {
    let mut commits = engine.commit_changes();
    loop {
        if stop.cancellation.is_cancelled() {
            return Err(StorageError::Cancelled.into());
        }
        commits.borrow_and_update();
        let (worker, worker_ctx, session) = (engine.clone(), ctx.clone(), session_id.clone());
        let pending = store::blocking(move || {
            let store = worker.store().as_ref();
            let linked = crate::tool_turn::linked_operations(store, &worker_ctx, &session)?;
            read_snapshot(store, &ReadOptions::default(), |read| {
                let mut pending = Vec::new();
                for call in &linked {
                    let Some(operation_id) = &call.operation_id else {
                        continue;
                    };
                    let operation = read
                        .operations()
                        .operation(operation_id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    // An unknown outcome changes only through an explicit reconcile, so the turn
                    // ends with it held; the agent was told the outcome is unknown. An approval
                    // waits for a person: the agent was told, and the decision arrives later as
                    // an update.
                    if operation.capability
                        == devworks_core::services::approvals::held::HELD_CAPABILITY
                    {
                        continue;
                    }
                    match operation.state {
                        OperationState::ObservedComplete
                        | OperationState::Failed
                        | OperationState::CancelledBeforeDispatch
                        | OperationState::OutcomeUnknown => {}
                        _ => pending.push(operation.id),
                    }
                }
                Ok(pending)
            })
        })
        .await?;
        if pending.is_empty() {
            return Ok(false);
        }
        if let Some(review) = review.as_deref_mut() {
            let scheduled =
                plan_review::schedule(engine, review.agents, ctx, &mut stop.stopped, true).await?;
            if let ScheduleResult::Failed { independent_scope } = scheduled
                && (!independent_scope || held_delivery(engine, pending).await?)
            {
                return Err(TurnError::PlanReviewUnavailable { independent_scope });
            }
            let new_report = review.offer_reports(engine, ctx, false).await?;
            if new_report || matches!(scheduled, ScheduleResult::Complete) {
                return Ok(true);
            }
        }
        plan_review::wait_for_change(&mut commits, &mut stop.stopped).await?;
    }
}

pub(crate) fn prepare_generation_context(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session_id: &Id,
    mut head: ArtifactRef,
    mut binding: NativeBinding,
    is_reviewer: bool,
    previous: Option<&GenerationToolWindows>,
) -> Result<
    (
        ArtifactRef,
        NativeBinding,
        RouteChoice,
        GenerationToolWindows,
    ),
    TurnError,
> {
    if previous.is_none()
        && ctx.root_id().is_some()
        && binding.endpoint_profile == EndpointProfile::EmbeddedLocal
    {
        fence_managed_native_resume(engine, session_id, &head, &binding)?;
    }
    let isolated_code_review = crate::code_review::bound(engine, ctx)?.is_some();
    let selected = if isolated_code_review {
        Vec::new()
    } else {
        head = engine.refresh_native_tool_context(ctx, session_id, &head)?;
        ordered_agent_tools(engine, ctx)?
    };
    let tools_required = !selected.is_empty();
    let needs_images = context_head_has_images(engine, ctx, &head)?;
    let route = route_context_head(
        engine,
        ctx,
        session_id,
        binding.context_epoch.get(),
        Some(head.sha256.as_str()),
        tools_required,
        needs_images,
    )?;
    let next = binding_for_route(engine, &route, binding.context_epoch.get())?;
    let windows =
        GenerationToolWindows::refresh(engine, ctx, &next.endpoint_profile, selected, previous)?;
    let notice = (windows.is_native()
        || binding.endpoint_profile == EndpointProfile::EmbeddedLocal)
        .then(|| windows.len() > 1);
    if next.connection_id != binding.connection_id
        || next.model_id != binding.model_id
        || next.account_revision != binding.account_revision
        || next.endpoint_profile != binding.endpoint_profile
    {
        let epoch = binding
            .context_epoch
            .get()
            .checked_add(1)
            .ok_or(StorageError::ScopeDenied)?;
        let next = NativeBinding {
            context_epoch: Counter::new(epoch).map_err(|_| StorageError::ScopeDenied)?,
            ..next
        };
        head = engine.change_provider_epoch(ctx, session_id, &head, &binding, &next)?;
        binding = next;
    }
    if !is_reviewer && !isolated_code_review {
        head =
            engine.adopt_generation_instructions(ctx, session_id, &head, &binding, &[], notice)?;
    }
    binding = engine
        .recover_native_context_head(ctx, session_id)?
        .ok_or(StorageError::ScopeDenied)?
        .1;
    Ok((head, binding, route, windows))
}

fn fence_managed_native_resume(
    engine: &TurnEngine,
    session: &Id,
    head: &ArtifactRef,
    binding: &NativeBinding,
) -> Result<(), StorageError> {
    use devworks_core::ports::storage::{AttemptState, UsageAttemptFilter};
    read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let version = read
            .artifacts()
            .version(&head.version_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let filter = UsageAttemptFilter {
            session_id: Some(session.clone()),
            start_ms: Some(version.created_at_ms),
            ..UsageAttemptFilter::default()
        };
        let mut after = None;
        loop {
            let page = read
                .usage()
                .inference_attempts(&filter, after.as_ref(), 64)?;
            for attempt in &page {
                if attempt.endpoint_profile != "EmbeddedLocal"
                    || attempt.purpose != "Conversation"
                    || devworks_core::services::usage::accounting::snapshot(attempt)?.context_epoch
                        != Some(binding.context_epoch.get())
                {
                    continue;
                }
                match attempt.state {
                    AttemptState::Admitted | AttemptState::Dispatched => {
                        return Err(StorageError::CommitUnknown);
                    }
                    AttemptState::UnknownTail => {
                        let result = crate::providers::driver::NativeProviders::attempt_result(
                            read.history(),
                            attempt,
                        )?;
                        if result
                            .source_context
                            .as_ref()
                            .is_none_or(|source| source == head)
                        {
                            return Err(StorageError::CommitUnknown);
                        }
                    }
                    AttemptState::Settled | AttemptState::CancelledBeforeDispatch => {}
                }
            }
            if page.len() < 64 {
                return Ok(());
            }
            after = page.last().map(|attempt| attempt.attempt_id.clone());
        }
    })
}

/// MCP and SystemOne calls have their own deadlines. Wait for their results before refreshing
/// the provider context. Calls that need input or reconciliation release the turn.
pub(crate) async fn wait_for_running_tool_results(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session_id: &Id,
    cancellation: &Cancellation,
    capacity: Option<&mut crate::dispatch::EffectCapacity<'_>>,
) -> Result<(), StorageError> {
    let running = || {
        let cancelled = cancellation.is_cancelled();
        let (engine, ctx, session_id) = (engine.clone(), ctx.clone(), session_id.clone());
        store::blocking(move || {
            if cancelled {
                return Err(StorageError::Cancelled);
            }
            let store = engine.store().as_ref();
            let linked = crate::tool_turn::linked_operations(store, &ctx, &session_id)?;
            read_snapshot(store, &ReadOptions::default(), |read| {
                for operation_id in linked.iter().filter_map(|call| call.operation_id.as_ref()) {
                    let operation = read
                        .operations()
                        .operation(operation_id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    if matches!(
                        operation.capability.as_str(),
                        "mcp.tool" | devworks_core::services::router::decisions::OPERATION
                    ) && matches!(
                        operation.state,
                        OperationState::IntentRecorded
                            | OperationState::Preflighted
                            | OperationState::Dispatching
                            | OperationState::RetryPending
                    ) {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
        })
    };
    if !running().await? {
        return Ok(());
    }
    let wait = async {
        while running().await? {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Ok(())
    };
    match capacity {
        Some(capacity) => capacity.while_waiting(cancellation, wait).await?,
        None => wait.await,
    }
}

/// A provider exchange can be durable before its next context head is published. Recover that
/// exchange from the transcript cursor first; a refresh only accepts operation updates.
enum UnpublishedTurn {
    Settled {
        attempt_id: AttemptId,
        has_tools: bool,
    },
    Interrupted {
        attempt_id: AttemptId,
        sequence: i64,
        facts: Vec<TranscriptBody>,
    },
}

fn unpublished_turn(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    after_sequence: i64,
) -> Result<Option<UnpublishedTurn>, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.agent_id != *ctx.principal() || session.closed() {
            return Err(StorageError::ScopeDenied);
        }
        let mut position = after_sequence;
        let mut attempt = None;
        let mut has_tools = false;
        let mut interrupted = false;
        let mut facts = Vec::new();
        while position < session.last_durable_sequence() {
            if position - after_sequence >= 10_000 {
                return Err(StorageError::InvalidRecord(
                    "unpublished turn exceeds scan bound".into(),
                ));
            }
            let page = read.sessions().entries(session_id, position, 500)?;
            if page.is_empty() {
                return Err(StorageError::InvalidRecord(
                    "unpublished turn transcript gap".into(),
                ));
            }
            for entry in page {
                if entry.sequence != position + 1 {
                    return Err(StorageError::InvalidRecord(
                        "unpublished turn transcript gap".into(),
                    ));
                }
                position = entry.sequence;
                match serde_json::from_value::<TranscriptBody>(entry.body)
                    .map_err(|_| StorageError::ScopeDenied)?
                {
                    TranscriptBody::AssistantAttempt {
                        attempt_id,
                        interrupted: ended,
                        ..
                    } => {
                        if attempt.as_ref().is_some_and(|known| known != &attempt_id) {
                            return Err(StorageError::InvalidRecord(
                                "multiple unpublished turns".into(),
                            ));
                        }
                        attempt = Some(attempt_id);
                        interrupted = ended;
                    }
                    TranscriptBody::ToolCallRecorded { tool_call } => {
                        let call_attempt = tool_call.call.attempt_id;
                        if attempt.as_ref().is_some_and(|known| known != &call_attempt) {
                            return Err(StorageError::InvalidRecord(
                                "multiple unpublished turns".into(),
                            ));
                        }
                        attempt = Some(call_attempt);
                        has_tools = true;
                    }
                    fact @ (TranscriptBody::UserMessage { .. }
                    | TranscriptBody::HostNotice { .. })
                        if ctx
                            .workspace_reply()
                            .is_none_or(|reply| position <= reply.user_sequence)
                            || crate::watch::is_notice(&fact) =>
                    {
                        facts.push(fact)
                    }
                    fact @ TranscriptBody::OperationUpdate { .. } => facts.push(fact),
                    _ => {}
                }
            }
        }
        if has_tools && attempt.is_none() {
            return Err(StorageError::InvalidRecord(
                "tool call lacks provider attempt".into(),
            ));
        }
        if interrupted && has_tools {
            return Err(StorageError::InvalidRecord(
                "interrupted turn contains tool calls".into(),
            ));
        }
        Ok(attempt.map(|attempt_id| {
            if interrupted {
                UnpublishedTurn::Interrupted {
                    attempt_id,
                    sequence: position,
                    facts,
                }
            } else {
                UnpublishedTurn::Settled {
                    attempt_id,
                    has_tools,
                }
            }
        }))
    })
}

fn binding_for_route(
    engine: &TurnEngine,
    route: &RouteChoice,
    epoch: i64,
) -> Result<NativeBinding, StorageError> {
    read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let connection = read
            .router()
            .connection(&route.connection_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let profile = serde_json::from_value::<EndpointProfile>(Value::String(connection.profile))
            .map_err(|_| StorageError::InvalidRecord("route endpoint profile".into()))?;
        Ok(NativeBinding {
            connection_id: route.connection_id.clone(),
            account_revision: Revision::new(connection.account_revision)
                .map_err(|_| StorageError::ScopeDenied)?,
            endpoint_profile: profile,
            model_id: route.model_id.clone(),
            context_epoch: Counter::new(epoch).map_err(|_| StorageError::ScopeDenied)?,
        })
    })
}

const DEFAULT_OUTPUT_HEADROOM: i64 = 8_192;
const MAX_ALIASES_PER_TURN: usize = 256;
const EMBEDDED_TOOL_WINDOW_BYTES: usize = 48 * 1024;

pub(crate) fn tool_window<T>(all: &[T], index: usize) -> Result<&[T], StorageError> {
    let start = index
        .checked_mul(MAX_ALIASES_PER_TURN)
        .ok_or(StorageError::ScopeDenied)?;
    if start >= all.len() && !(all.is_empty() && index == 0) {
        return Err(StorageError::ScopeDenied);
    }
    Ok(&all[start..all.len().min(start.saturating_add(MAX_ALIASES_PER_TURN))])
}

pub(crate) fn tool_window_count(total: usize) -> usize {
    total.div_ceil(MAX_ALIASES_PER_TURN).max(1)
}

/// Rotate through the selected tools until each window completes without a tool call.
#[derive(Clone)]
pub(crate) struct ToolWindowSweep {
    window: usize,
    completed: usize,
    total: usize,
    partition: Option<Arc<str>>,
}

impl Default for ToolWindowSweep {
    fn default() -> Self {
        Self {
            window: 0,
            completed: 0,
            total: 1,
            partition: None,
        }
    }
}

impl ToolWindowSweep {
    pub(crate) fn checkpoint(&self) -> (usize, usize, usize) {
        (self.window, self.completed, self.total)
    }

    pub(crate) fn partition(&self) -> Option<&str> {
        self.partition.as_deref()
    }

    pub(crate) fn restore(
        checkpoint: (usize, usize, usize),
        partition: Option<String>,
    ) -> Result<Self, StorageError> {
        let (window, completed, total) = checkpoint;
        if window >= total
            || completed >= total
            || partition
                .as_ref()
                .is_some_and(|digest| !is_sha256_hex(digest))
        {
            return Err(StorageError::InvalidRecord(
                "invalid tool window checkpoint".into(),
            ));
        }
        Ok(Self {
            window,
            completed,
            total,
            partition: partition.map(Arc::from),
        })
    }

    pub(crate) fn window(&mut self, windows: &GenerationToolWindows) -> usize {
        let total = windows.len();
        let partition = windows.native.as_ref().map(|plan| &plan.identity);
        if self.partition.as_ref() != partition {
            self.partition = partition.cloned();
            self.window = 0;
            self.total = total;
            self.restart();
        } else if self.total != total {
            self.total = total;
            self.window %= total;
            self.restart();
        }
        self.window
    }

    pub(crate) fn restart(&mut self) {
        self.completed = 0;
    }

    pub(crate) fn has_more_windows(&self) -> bool {
        self.completed + 1 < self.total
    }

    fn advance(&mut self) {
        self.window = (self.window + 1) % self.total;
    }

    pub(crate) fn complete_window(&mut self) -> bool {
        self.completed += 1;
        if self.completed >= self.total {
            return true;
        }
        self.advance();
        false
    }

    pub(crate) fn after_tools(&mut self) {
        self.restart();
        self.advance();
    }
}

pub(crate) fn ordered_agent_tools(
    engine: &TurnEngine,
    ctx: &InvocationContext,
) -> Result<Vec<ToolSchema>, StorageError> {
    let mut selected = engine
        .providers()
        .ok_or(StorageError::ScopeDenied)?
        .schemas()
        .selected_agent_tools(ctx)?;
    let workspace = ctx.workspace_reply().is_some();
    // Keep the skill approval workflow in one tool window. Workspace turns also need
    // their screen queries and configured extensions in the first window.
    selected.sort_by_key(|tool| match tool.capability_id.as_str() {
        "devworks-query/ui.current_screen" if workspace => 0,
        "devworks-query/help.topic_for_screen" if workspace => 1,
        "devworks-query/help.read" if workspace => 2,
        "devworks-command/skills.draft" | "devworks-command/skills.propose" => 3,
        "devworks-query/skills.discover" | "devworks-query/skills.read" => 4,
        id if workspace && crate::providers::schemas::builtin_operation(id).is_none() => 5,
        _ => 6,
    });
    Ok(selected)
}

#[derive(Clone)]
pub(crate) struct GenerationToolWindows {
    aliases: Arc<[ToolSchema]>,
    native: Option<NativeToolWindows>,
}

#[derive(Clone)]
struct NativeToolWindows {
    windows: Arc<[native_tool_windows::Window]>,
    identity: Arc<str>,
    costs: Arc<[usize]>,
}

impl GenerationToolWindows {
    pub(crate) fn new(
        engine: &TurnEngine,
        ctx: &InvocationContext,
        profile: &EndpointProfile,
        aliases: Vec<ToolSchema>,
    ) -> Result<Self, StorageError> {
        Self::refresh(engine, ctx, profile, aliases, None)
    }

    fn refresh(
        engine: &TurnEngine,
        ctx: &InvocationContext,
        profile: &EndpointProfile,
        aliases: Vec<ToolSchema>,
        previous: Option<&Self>,
    ) -> Result<Self, StorageError> {
        use devworks_core::providers::materialize::SchemaDocuments;
        let native = if *profile == EndpointProfile::EmbeddedLocal {
            let prior = previous
                .filter(|plan| {
                    plan.aliases.len() == aliases.len()
                        && plan.aliases.iter().zip(&aliases).all(|(old, new)| {
                            old.wire_name == new.wire_name
                                && old.capability_id == new.capability_id
                                && old.input_schema == new.input_schema
                        })
                })
                .and_then(|plan| plan.native.as_ref());
            let documents = engine
                .providers()
                .ok_or(StorageError::ScopeDenied)?
                .schemas()
                .for_request(ctx);
            let costs = aliases
                .iter()
                .enumerate()
                .map(|(index, alias)| {
                    if let Some(prior) = prior
                        && crate::providers::schemas::builtin_operation(
                            alias.capability_id.as_str(),
                        )
                        .is_some()
                    {
                        return Ok(prior.costs[index]);
                    }
                    let prepared = documents.tool(ctx, alias)?;
                    native_tool_json_bytes(&prepared)
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| {
                    StorageError::InvalidRecord(format!("native tool schemas: {error:?}"))
                })?;
            Some(Self::build_native(&aliases, &costs)?)
        } else {
            None
        };
        Ok(Self {
            aliases: aliases.into(),
            native,
        })
    }

    fn build_native(
        aliases: &[ToolSchema],
        costs: &[usize],
    ) -> Result<NativeToolWindows, StorageError> {
        let windows =
            native_tool_windows::partition(costs, MAX_ALIASES_PER_TURN, EMBEDDED_TOOL_WINDOW_BYTES);
        let cuts: Vec<_> = windows.iter().map(|window| window.range.end).collect();
        let bytes =
            serde_json::to_vec(&("embedded-tool-windows-v1", aliases, &cuts)).map_err(|error| {
                StorageError::InvalidRecord(format!("native tool window identity: {error}"))
            })?;
        Ok(NativeToolWindows {
            windows: windows.into(),
            identity: Arc::from(sha256_hex(&bytes)),
            costs: Arc::from(costs),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.native.as_ref().map_or_else(
            || tool_window_count(self.aliases.len()),
            |plan| plan.windows.len(),
        )
    }

    pub(crate) fn is_native(&self) -> bool {
        self.native.is_some()
    }

    fn tools(&self, index: usize) -> Result<&[ToolSchema], StorageError> {
        if let Some(plan) = &self.native {
            let window = plan.windows.get(index).ok_or(StorageError::ScopeDenied)?;
            return Ok(&self.aliases[window.range.clone()]);
        }
        tool_window(&self.aliases, index)
    }

    fn materialized_bytes(
        &self,
        engine: &TurnEngine,
        ctx: &InvocationContext,
        index: usize,
    ) -> Result<i64, StorageError> {
        if let Some(plan) = &self.native {
            let window = plan.windows.get(index).ok_or(StorageError::ScopeDenied)?;
            return i64::try_from(window.bytes).map_err(|_| StorageError::ScopeDenied);
        }
        selected_tool_bytes(engine, ctx, self.tools(index)?)
    }
}

fn native_tool_json_bytes(
    tool: &devworks_core::providers::PreparedTool,
) -> Result<usize, devworks_core::providers::ProviderError> {
    let native = json!({"type": "function", "function": {
        "name": tool.wire_name,
        "description": tool.description.as_deref().unwrap_or_default(),
        "parameters": tool.schema,
    }});
    serde_json::to_vec(&native)
        .map(|encoded| encoded.len())
        .map_err(|_| devworks_core::providers::ProviderError::InvalidInput("native_tool_schema"))
}

pub(crate) fn verify_native_window_material(
    tools: &[devworks_core::providers::PreparedTool],
) -> Result<(), StorageError> {
    if tools.len() <= 1 {
        return Ok(());
    }
    let mut bytes = tools.len() + 1; // Brackets and separators.
    for tool in tools {
        bytes = bytes.saturating_add(native_tool_json_bytes(tool).map_err(|error| {
            StorageError::InvalidRecord(format!("native tool schemas: {error:?}"))
        })?);
        if bytes > EMBEDDED_TOOL_WINDOW_BYTES {
            return Err(StorageError::InvalidRecord("The selected native tool definitions changed or exceed the prepared window budget.".into()));
        }
    }
    Ok(())
}

/// Estimated input tokens of the next request from `head` with tool window `window`: the context
/// and the offered tool definitions, by the attributed estimate of four bytes per token. Tool-call
/// arguments and native blocks the context only references count at their artifact size, and
/// tools at their resolved definition, since the request carries their content. Between turns,
/// the estimate uses the saved context because there is no live owner for scoped material.
pub fn context_tokens(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    head: &ArtifactRef,
    window: usize,
) -> Result<i64, StorageError> {
    let endpoint = match ctx.session_id() {
        Some(session) => engine
            .recover_native_context_head(ctx, session)?
            .map(|(_, binding, _)| binding.endpoint_profile),
        None => None,
    };
    let windows = GenerationToolWindows::new(
        engine,
        ctx,
        &endpoint.unwrap_or(EndpointProfile::CompatibleChat),
        ordered_agent_tools(engine, ctx)?,
    )?;
    measure(
        engine,
        ctx,
        head,
        windows.materialized_bytes(engine, ctx, window)?,
        false,
    )
    .map(|size| size.tokens)
}

struct RequestSize {
    /// Estimated input tokens of the whole request.
    tokens: i64,
    /// Estimated tokens compaction keeps: instructions, the first message and tool definitions.
    fixed_tokens: i64,
    /// Native blocks in the context.
    natives: usize,
}

fn selected_tool_bytes(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    offered: &[ToolSchema],
) -> Result<i64, StorageError> {
    use devworks_core::providers::materialize::SchemaDocuments;
    let schemas = engine
        .providers()
        .ok_or(StorageError::ScopeDenied)?
        .schemas()
        .for_request(ctx);
    let mut tool_bytes = 0usize;
    for alias in offered {
        // The encoder sends the resolved definition; an unresolvable one is refused there.
        let bytes = match schemas.tool(ctx, alias) {
            Ok(tool) => serde_json::to_vec(&(&tool.schema, &tool.description, &tool.wire_name)),
            Err(_) => serde_json::to_vec(alias),
        }
        .map_err(|error| StorageError::InvalidRecord(format!("tool schemas: {error}")))?;
        tool_bytes = tool_bytes
            .checked_add(bytes.len())
            .ok_or(StorageError::ScopeDenied)?;
    }
    i64::try_from(tool_bytes).map_err(|_| StorageError::ScopeDenied)
}

fn measure(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    head: &ArtifactRef,
    tool_bytes: i64,
    require_live_turn: bool,
) -> Result<RequestSize, StorageError> {
    let (context_bytes, _) = engine
        .artifacts()
        .read_exact(engine.store().as_ref(), ctx, head, 32 * 1024 * 1024)
        .map_err(artifact_read_fault)?;
    let mut context: ProviderContext = serde_json::from_slice(&context_bytes)
        .map_err(|error| StorageError::InvalidRecord(format!("agent context: {error}")))?;
    let mut byte_count = head.byte_length.get();
    if ctx.assignment_id().is_some()
        && let Some(session) = ctx.session_id()
        && let Some((_, binding, _)) = engine.recover_native_context_head(ctx, session)?
    {
        let changed = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
            if !require_live_turn && read.runs().session_turn(session)?.is_none() {
                return Ok(false);
            }
            let mut owner = auxiliary::ownership(read, &engine.store().info(), ctx)
                .map_err(|_| StorageError::ScopeDenied)?;
            let role = read
                .authority()
                .principal(ctx.principal())?
                .and_then(|p| p.role);
            bind_planning_phase(read, &mut owner, role)?;
            let (fences, _) = scoped_material(read, ctx, &binding, &owner, &mut context)?;
            Ok(!fences.is_empty())
        })?;
        if changed {
            byte_count = serde_json::to_vec(&context)
                .map_err(|_| StorageError::ScopeDenied)?
                .len() as i64;
        }
    }
    measure_material(&context, byte_count, tool_bytes)
}
fn measure_material(
    context: &ProviderContext,
    byte_count: i64,
    tool_bytes: i64,
) -> Result<RequestSize, StorageError> {
    let blocks = || context.messages.iter().flat_map(|message| &message.content);
    let referenced = blocks()
        .try_fold(0i64, |total, block| match block {
            ContentBlock::ToolCall { arguments, .. } => {
                total.checked_add(arguments.byte_length.get())
            }
            ContentBlock::Native { artifact, .. } => total.checked_add(artifact.byte_length.get()),
            ContentBlock::ToolResult { content, .. } => {
                content
                    .iter()
                    .try_fold(total, |bytes, result| match result {
                        ResultBlock::DocumentEvidence { artifact } => {
                            bytes.checked_add(artifact.byte_length.get())
                        }
                        _ => Some(bytes),
                    })
            }
            _ => Some(total),
        })
        .ok_or(StorageError::ScopeDenied)?;
    let natives = blocks()
        .filter(|block| matches!(block, ContentBlock::Native { .. }))
        .count();
    let bytes = byte_count
        .checked_add(tool_bytes)
        .and_then(|bytes| bytes.checked_add(referenced))
        .ok_or(StorageError::ScopeDenied)?;
    // Compaction keeps the first message without an earlier summary, which it replaces.
    let fixed = ProviderContext {
        messages: context
            .messages
            .iter()
            .take(1)
            .map(|message| Message {
                role: message.role.clone(),
                content: message
                    .content
                    .iter()
                    .filter(|block| !crate::compaction::is_summary(block))
                    .cloned()
                    .collect(),
            })
            .collect(),
        ..context.clone()
    };
    let fixed_bytes = serde_json::to_vec(&fixed)
        .map_err(|error| StorageError::InvalidRecord(format!("agent context: {error}")))?
        .len();
    let fixed_bytes = i64::try_from(fixed_bytes)
        .ok()
        .and_then(|bytes| bytes.checked_add(tool_bytes))
        .ok_or(StorageError::ScopeDenied)?;
    Ok(RequestSize {
        tokens: devworks_core::services::sessions::token_estimate(bytes),
        fixed_tokens: devworks_core::services::sessions::token_estimate(fixed_bytes),
        natives,
    })
}

/// The next request reaches `agents.compactionThresholdPercent` of the routed model's context
/// window while the part compaction keeps stays under it, or its context holds as many native
/// blocks as one epoch change can record as omitted. When the kept part alone reaches the
/// threshold, compacting cannot help and the request is sent as before.
pub(crate) fn compaction_due(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    head: &ArtifactRef,
    windows: &GenerationToolWindows,
    window: usize,
) -> Result<bool, StorageError> {
    let (limit, percent) =
        read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
            let model = read
                .router()
                .route_model(&route.model_id)?
                .ok_or(StorageError::ScopeDenied)?;
            Ok((
                model.context_tokens,
                devworks_core::services::settings::compaction_threshold_percent(
                    read.configuration(),
                )?,
            ))
        })?;
    let size = measure(
        engine,
        ctx,
        head,
        windows.materialized_bytes(engine, ctx, window)?,
        true,
    )?;
    let reaches = |tokens: i64| {
        limit.is_some_and(|limit| tokens.saturating_mul(100) >= limit.saturating_mul(percent))
    };
    Ok(size.natives >= crate::context_epoch::MAX_OMITTED_NATIVE
        || (reaches(size.tokens) && !reaches(size.fixed_tokens)))
}

/// Summarize `head` through the agent's own pinned route and publish the summary as the root of
/// the next context epoch.
async fn compact(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
    cancellation: &Cancellation,
    retry_at_ms: &mut Option<i64>,
) -> Result<ArtifactRef, TurnError> {
    let (source, invocation) = {
        let (engine, ctx, route, binding, head) = (
            engine.clone(),
            ctx.clone(),
            route.clone(),
            binding.clone(),
            head.clone(),
        );
        store::blocking(move || prepare_compaction(&engine, &ctx, &route, &binding, &head)).await?
    };
    let providers = Arc::clone(engine.providers().ok_or(StorageError::ScopeDenied)?);
    let stopped = cancellation.clone();
    let handle = tokio::runtime::Handle::current();
    let produced = tokio::task::spawn_blocking(move || {
        handle.block_on(providers.produce_cancellable(invocation, Some(stopped)))
    })
    .await
    .map_err(|error| TurnError::Worker(format!("agent compaction worker: {error}")))??;
    let (engine, ctx, binding, stopped) = (
        engine.clone(),
        ctx.clone(),
        binding.clone(),
        cancellation.clone(),
    );
    let mut retry = *retry_at_ms;
    let (result, retry) = tokio::task::spawn_blocking(move || {
        let result = publish_compaction_result(
            &engine,
            &ctx,
            &binding,
            source,
            produced.result,
            &mut retry,
            Some(&stopped),
        );
        (result, retry)
    })
    .await
    .map_err(|error| TurnError::Worker(format!("agent compaction publication: {error}")))?;
    *retry_at_ms = retry;
    result
}

pub(crate) fn prepare_compaction(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
) -> Result<(crate::context_epoch::EpochSource, NativeInvocation), StorageError> {
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let source = crate::context_epoch::current_source(
        engine.store().as_ref(),
        engine.artifacts(),
        ctx,
        session_id,
        head,
        binding,
    )?;
    // Refuse a context the new epoch could not record before paying for its summary.
    crate::compaction::omitted_native(&source.context, binding)?;
    let input = crate::compaction::publish_input(
        engine.store().as_ref(),
        engine.artifacts(),
        ctx,
        session_id,
        binding,
        &source,
    )?;
    let invocation = plan_compaction(engine, ctx, route, binding, &input)?;
    Ok((source, invocation))
}

pub(crate) fn publish_compaction_result(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    binding: &NativeBinding,
    source: crate::context_epoch::EpochSource,
    result: crate::providers::sink::ProviderResult,
    retry_at_ms: &mut Option<i64>,
    cancellation: Option<&Cancellation>,
) -> Result<ArtifactRef, TurnError> {
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let store = engine.store().as_ref();
    let summary = match (result.outcome, result.result_artifact) {
        (Some(AttemptEnd::Completed), Some(summary)) => summary,
        (Some(AttemptEnd::Cancelled), _) => return Err(StorageError::Cancelled.into()),
        (outcome, _) => {
            *retry_at_ms = result.retry_at_ms;
            return Err(TurnError::Provider {
                outcome,
                faults: result.faults,
            });
        }
    };
    let bytes = engine
        .artifacts()
        .read_exact(store, ctx, &summary, 8 * 1024 * 1024)
        .map_err(artifact_read_fault)?
        .0;
    let mut summary = String::from_utf8(bytes)
        .map_err(|_| StorageError::InvalidRecord("compaction summary is not text".into()))?;
    if let Some(cancellation) = cancellation
        && let Some(packages) = engine.packages()
    {
        let suggestions = packages.context_suggestions_until(
            ctx,
            devworks_extension_protocol::package::HookPhase::Compact,
            &source.context,
            &|| cancellation.is_cancelled(),
        );
        let mut room = 4096;
        for suggestion in suggestions {
            if suggestion.len() + 2 > room {
                continue;
            }
            room -= suggestion.len() + 2;
            summary.push_str("\n\n");
            summary.push_str(&suggestion);
        }
    }
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(StorageError::Cancelled.into());
    }
    Ok(crate::compaction::publish_compacted(
        store,
        engine.artifacts(),
        ctx,
        session_id,
        binding,
        source,
        &summary,
    )?)
}

pub(crate) fn output_headroom(context_tokens: Option<i64>) -> i64 {
    context_tokens
        .map(|window| (window / 4).max(1))
        .unwrap_or(DEFAULT_OUTPUT_HEADROOM)
        .min(DEFAULT_OUTPUT_HEADROOM)
}

/// Route one immutable context head through the ordinary gateway. The request key is stable
/// while the head and observed pin revision are unchanged. A new head or pin permits fresh
/// availability assessment.
pub fn route_context_head(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session_id: &Id,
    context_epoch: i64,
    head_digest: Option<&str>,
    tools_required: bool,
    needs_images: bool,
) -> Result<RouteChoice, TurnError> {
    for _ in 0..3 {
        let result = route_observed_head(
            engine,
            ctx,
            session_id,
            context_epoch,
            head_digest,
            tools_required,
            needs_images,
        );
        if !matches!(result, Err(TurnError::RouteChanged)) {
            return result;
        }
    }
    Err(TurnError::RouteChanged)
}

pub(crate) fn generation_requirements(
    mut required: Vec<String>,
    tools_required: bool,
    needs_images: bool,
) -> Vec<String> {
    if tools_required && !required.iter().any(|capability| capability == "tools") {
        required.push("tools".into());
    }
    if needs_images && !required.iter().any(|capability| capability == "vision") {
        required.push("vision".into());
    }
    required.sort();
    required
}

fn route_observed_head(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    session_id: &Id,
    context_epoch: i64,
    head_digest: Option<&str>,
    tools_required: bool,
    needs_images: bool,
) -> Result<RouteChoice, TurnError> {
    route_session_head(
        engine.store().as_ref(),
        engine.inference_router.as_deref(),
        ctx,
        session_id,
        context_epoch,
        head_digest,
        tools_required,
        needs_images,
        |actor, frame| engine.command(actor, "router.route", frame),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn route_session_head(
    store: &dyn devworks_core::ports::storage::ApplicationStore,
    router: Option<&devworks_core::services::router::InferenceRouter>,
    ctx: &InvocationContext,
    session_id: &Id,
    context_epoch: i64,
    head_digest: Option<&str>,
    tools_required: bool,
    needs_images: bool,
    command: impl FnOnce(&InvocationContext, &[u8]) -> devworks_core::gateway::CommandOutcome,
) -> Result<RouteChoice, TurnError> {
    let (intent, effort, required, pin_revision, reviewer) =
        read_snapshot(store, &ReadOptions::default(), |read| {
            let session = read
                .sessions()
                .session(session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if ctx.principal_kind() != PrincipalKind::Agent
                || ctx.session_id() != Some(session_id)
                || session.agent_id != *ctx.principal()
                || session.closed()
                || session.context_epoch != context_epoch
            {
                return Err(StorageError::ScopeDenied);
            }
            let reviewer = read
                .authority()
                .principal(ctx.principal())?
                .is_some_and(|binding| {
                    binding.active
                        && binding.kind == PrincipalKind::Agent
                        && binding.role.is_some_and(AgentRole::read_only)
                });
            use devworks_core::services::router::historical_pin_block;
            let pin = read.router().session_pin(session_id)?;
            // A pre-cutover receipt may still replay its historical choice. Fence it before a
            // managed turn can consume that choice or replace its unverified billing lane.
            if let Some(pin) = &pin
                && let Some(block) = historical_pin_block(read.router(), pin)?
            {
                return Err(StorageError::InvalidRecord(block.target().into()));
            }
            match pin {
                Some(pin) => Ok((
                    serde_json::from_str::<RouteIntent>(&pin.intent)
                        .map_err(|_| StorageError::InvalidRecord("stored route intent".into()))?,
                    serde_json::from_value::<EffortName>(Value::String(pin.requested_effort))
                        .map_err(|_| StorageError::InvalidRecord("stored route effort".into()))?,
                    pin.required_capabilities,
                    pin.revision,
                    reviewer,
                )),
                None => {
                    let (intent, effort) =
                        crate::auto_routing::unpinned_selection(read, ctx, session_id)?;
                    Ok((intent, effort, Vec::new(), 0, reviewer))
                }
            }
        })?;
    let required = generation_requirements(required, tools_required, needs_images);
    let mut route_identity = format!(
        "agent-route:{}:{context_epoch}:{pin_revision}:{}:{}",
        session_id.as_str(),
        head_digest.unwrap_or("initial"),
        required.join(",")
    );
    if ctx.workspace_reply().is_some() {
        route_identity.push(':');
        route_identity.push_str(ctx.invocation_id().as_str());
    }
    if matches!(intent, RouteIntent::DevWorksAuto {}) {
        // A prior routing refusal must never mask freshly available members of the saved tier.
        static ROUTE_ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let attempt = ROUTE_ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let boot = store
            .info()
            .boot_id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_default();
        route_identity.push_str(&format!(":{boot}:{attempt}"));
    }
    let key = sha256_hex(route_identity.as_bytes());
    let frame = serde_json::to_vec(&json!({
        "mode": "Command",
        "protocol": devworks_core::protocol::CONTRACT,
        "schemaRevision": 45,
        "requestKey": format!("agent-route-r45-{key}"),
        "body": {
            "kind": "router.route",
            "sessionId": session_id,
            "expectedContextEpoch": context_epoch.to_string(),
            "expectedPinRevision": pin_revision.to_string(),
            "intent": intent,
            "effort": effort,
            "requiredCapabilities": required,
        }
    }))
    .map_err(|error| StorageError::InvalidRecord(format!("route frame: {error}")))?;
    // Reviewers cannot issue Commands. Routing is host bookkeeping for their own validated
    // session; their later selected tool inventory still uses the read-only reviewer principal.
    let route_ctx = if reviewer {
        let info = store.info();
        let mut host = HostIngress::new(store)
            .context(
                info.host_actor,
                PrincipalKind::Host,
                ctx.invocation_id().clone(),
                Id::new("agent-route-host").expect("static ingress"),
                ctx.restore_epoch().clone(),
                ctx.policy_revision().clone(),
            )
            .with_session(session_id.clone())
            .with_lineage(
                ctx.project_id().cloned(),
                ctx.root_id().cloned(),
                ctx.assignment_id().cloned(),
            );
        if let Some((activation, epoch)) = ctx.activation() {
            host = host.with_activation(activation.clone(), epoch);
        }
        host
    } else {
        ctx.clone()
    };
    let refused = |detail: String, retry| TurnError::Command { detail, retry };
    let reply = command(&route_ctx, &frame)
        .map_err(|error| refused(format!("agent route gateway: {error}"), RetryAdvice::Never))?;
    let choice = match reply {
        CommandReply::Recorded { receipt, .. } => match receipt.decision {
            DomainDecision::Applied {
                result: OperationResult::RouterRoute { value },
            }
            | DomainDecision::NoChange {
                result: OperationResult::RouterRoute { value },
            } => Ok(value),
            DomainDecision::Refused { fault } => {
                if fault.code == devworks_core::protocol::DomainErrorCode::SourceChanged
                    && fault
                        .target_kind
                        .as_ref()
                        .is_some_and(|label| label.0 == "native_pin_changed")
                {
                    return Err(TurnError::RouteChanged);
                }
                let auto = matches!(intent, RouteIntent::DevWorksAuto {});
                if auto
                    && fault.code == devworks_core::protocol::DomainErrorCode::CapacityWait
                    && let Some(until_ms) = crate::auto_routing::cooldown_for(
                        store,
                        router.ok_or(StorageError::ScopeDenied)?,
                        session_id,
                        &intent,
                        &effort,
                        &required,
                    )?
                {
                    return Err(TurnError::Cooling { until_ms });
                }
                Err(refused(
                    format!("agent route refused: {fault:?}"),
                    if auto {
                        fault.retry
                    } else {
                        RetryAdvice::Never
                    },
                ))
            }
            _ => Err(refused("agent route reply".into(), RetryAdvice::Never)),
        },
        CommandReply::Rejected { code, retry, .. } => {
            Err(refused(format!("agent route rejected: {code:?}"), retry))
        }
        // The request key is stable for this head, so a purged receipt repeats.
        CommandReply::ReceiptPurged { .. } => Err(refused(
            "agent route receipt purged".into(),
            RetryAdvice::Never,
        )),
        CommandReply::CommandStatusUnknown { .. } => Err(refused(
            "agent route status unconfirmed".into(),
            RetryAdvice::ResolveReceipt,
        )),
    }?;
    read_snapshot(store, &ReadOptions::default(), |read| {
        let pin = read
            .router()
            .session_pin(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        Ok((pin.pin_id == choice.pin_id
            && pin.revision == choice.pin_revision.get()
            && pin.model_id == choice.model_id
            && pin.connection_id == choice.connection_id)
            .then_some(choice))
    })?
    .ok_or(TurnError::RouteChanged)
}

pub(crate) fn context_has_images(context: &ProviderContext) -> bool {
    context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| match block {
            ContentBlock::Image { .. } => true,
            ContentBlock::ToolResult { content, .. } => content
                .iter()
                .any(|result| matches!(result, ResultBlock::Image { .. })),
            _ => false,
        })
}

fn context_head_has_images(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    head: &ArtifactRef,
) -> Result<bool, StorageError> {
    let bytes = engine
        .artifacts()
        .read_exact(engine.store().as_ref(), ctx, head, 32 * 1024 * 1024)
        .map_err(artifact_read_fault)?
        .0;
    let context: ProviderContext = serde_json::from_slice(&bytes)
        .map_err(|error| StorageError::InvalidRecord(format!("agent route context: {error}")))?;
    Ok(context_has_images(&context))
}

pub fn initial_context(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    agent: &AgentRecord,
) -> Result<ProviderContext, StorageError> {
    initial_assignment_context(store, ctx, agent, true)
}

/// The classifier's first native assignment excludes subsequent redirects. The actual agent
/// first-turn context below includes its entitled redirect attachments.
pub(crate) fn classifier_assignment_context(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    agent: &AgentRecord,
) -> Result<ProviderContext, StorageError> {
    initial_assignment_context(store, ctx, agent, false)
}

fn initial_assignment_context(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    include_redirects: bool,
) -> Result<ProviderContext, StorageError> {
    let (role, brief, tasks, unlinked) =
        read_snapshot(store, &ReadOptions::default(), |snapshot| {
            let assignment = snapshot
                .runs()
                .assignment(&agent.assignment_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let session = snapshot
                .sessions()
                .session(&assignment.session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let source = snapshot
                .runs()
                .agent_assignment_context(&assignment.id)?
                .ok_or(StorageError::ScopeDenied)?;
            if ctx.principal_kind() != PrincipalKind::Agent
                || snapshot.stamp().store_id != *ctx.store_id()
                || snapshot.stamp().restore_epoch != ctx.restore_epoch().get()
                || snapshot.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Agent)
                || ctx.session_id() != Some(&session.id)
                || ctx.assignment_id() != Some(&assignment.id)
                || ctx.root_id() != Some(&assignment.root_id)
                || ctx.project_id() != Some(&source.project_id)
                || session.agent_id != *ctx.principal()
                || session.closed()
                || assignment.state != AssignmentState::Active
                || agent.root_id != assignment.root_id
                || agent.role_id != source.role_id
                || source.assignment_id != assignment.id
            {
                return Err(StorageError::ScopeDenied);
            }
            let tasks: Vec<Id> = serde_json::from_value(source.task_ids)
                .map_err(|_| StorageError::InvalidRecord("stored task references".into()))?;
            if is_plan_reviewer(agent) || !include_redirects {
                return Ok((source.role_instructions, source.brief, tasks, Vec::new()));
            }
            let mut unlinked = Vec::new();
            let mut after = 0;
            loop {
                let page = snapshot
                    .runs()
                    .instructions(&assignment.root_id, after, 500)?;
                let more = page.len() == 500;
                for instruction in page {
                    after = instruction.seq;
                    if instruction.session_id.as_ref() != Some(&session.id) {
                        let attachments =
                            serde_json::from_value(instruction.attachments).map_err(|_| {
                                StorageError::InvalidRecord("stored redirect attachments".into())
                            })?;
                        unlinked.push((instruction.message, attachments));
                    }
                }
                if !more {
                    break;
                }
            }
            Ok((source.role_instructions, source.brief, tasks, unlinked))
        })?;
    render_assignment_context(role, brief, &tasks, &agent.assignment_id.0, unlinked)
}

/// Takes typed identity fields so a verified trial can compare two native renders without
/// replacing ID-like substrings inside instructions, user text, documents or patches.
pub(crate) fn render_assignment_context(
    role: String,
    brief: String,
    tasks: &[Id],
    assignment: &Id,
    redirects: Vec<(String, Vec<ArtifactRef>)>,
) -> Result<ProviderContext, StorageError> {
    let brief = if tasks.is_empty() {
        brief
    } else {
        format!(
            "{brief}\n\nAssigned task IDs: {}",
            tasks.iter().map(Id::as_str).collect::<Vec<_>>().join(", ")
        )
    };
    let mut context = ProviderContext {
        version: 1,
        instructions: if role.is_empty() {
            Vec::new()
        } else {
            vec![TextBlock {
                text: role,
                cache: None,
            }]
        },
        instruction_stamps: Vec::new(),
        skill_stamp: None,
        lesson_stamp: None,
        messages: vec![Message {
            role: MessageRole::User,
            content: vec![
                ContentBlock::Text {
                    text: brief,
                    cache: None,
                },
                ContentBlock::Text {
                    text: format!("Current assignment ID: {}", assignment.as_str()),
                    cache: None,
                },
            ],
        }],
        parameters: GenerationParameters::default(),
    };
    for (message, attachments) in redirects {
        let mut content = Vec::new();
        if !message.is_empty() {
            content.push(ContentBlock::Text {
                text: message,
                cache: None,
            });
        }
        for artifact in attachments {
            if artifact.media_type.starts_with("image/") {
                content.push(ContentBlock::Image {
                    artifact,
                    detail: None,
                    cache: None,
                });
            } else {
                content.push(ContentBlock::Text {
                    text: format!(
                        "User attachment: {} (version {}, {})",
                        artifact.artifact_id.as_str(),
                        artifact.version_id.as_str(),
                        artifact.media_type
                    ),
                    cache: None,
                });
            }
        }
        context.messages.push(Message {
            role: MessageRole::User,
            content,
        });
    }
    context
        .validate()
        .map_err(|e| StorageError::InvalidRecord(format!("agent provider context: {e:?}")))?;
    Ok(context)
}

pub(crate) use devworks_core::providers::instructions::TOOL_WINDOW_NOTICE;

/// A membership handoff advances the session epoch in the same transaction as its root change.
/// Rebuild the provider root before the destination child sends another native request.
pub fn ensure_membership_context(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
) -> Result<(), TurnError> {
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let pending = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let assignment = read
            .runs()
            .assignment(&agent.assignment_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed()
            || session.agent_id != *ctx.principal()
            || session.root_id.as_ref() != ctx.root_id()
            || assignment.session_id != *session_id
            || assignment.root_id != agent.root_id
            || assignment.state != AssignmentState::Active
        {
            return Err(StorageError::ScopeDenied);
        }
        let epoch = session.context_epoch;
        if epoch == 0 || read.sessions().epoch(session_id, epoch)?.is_some() {
            return Ok(None);
        }
        if assignment.purpose != AssignmentPurpose::Child || assignment.generation == 0 {
            return Err(StorageError::ScopeDenied);
        }
        let previous = epoch - 1;
        let head = read.sessions().provider_context_head(session_id)?;
        let source = if let Some(head) = head.filter(|head| head.context_epoch == previous) {
            Some(head.artifact)
        } else if previous > 0 {
            read.sessions()
                .epoch(session_id, previous)?
                .map(|epoch| epoch.context)
        } else {
            None
        };
        Ok(Some((epoch, session.last_durable_sequence(), source)))
    })?;
    let Some((epoch, sequence, source)) = pending else {
        return Ok(());
    };
    let fresh = initial_context(engine.store().as_ref(), ctx, agent)?;
    let host = HostIngress::new(engine.store().as_ref())
        .context(
            engine.store().info().host_actor,
            PrincipalKind::Host,
            ctx.invocation_id().clone(),
            Id::new("membership-context").expect("static ingress"),
            Counter::new(engine.store().info().restore_epoch)
                .map_err(|_| StorageError::ScopeDenied)?,
            Revision::new(1).expect("positive policy revision"),
        )
        .with_session(session_id.clone())
        .with_lineage(ctx.project_id().cloned(), ctx.root_id().cloned(), None);
    if sequence == 0 {
        append_empty_handoff_boundary(engine, &host, session_id, &agent.assignment_id, epoch)?;
        return ensure_membership_context(engine, ctx, agent);
    }
    let previous = source
        .as_ref()
        .map(|source| {
            let reference: ArtifactRef =
                serde_json::from_value(source.clone()).map_err(|_| StorageError::ScopeDenied)?;
            let (bytes, provenance) = engine
                .artifacts()
                .read_exact(engine.store().as_ref(), &host, &reference, 8 * 1024 * 1024)
                .map_err(artifact_read_fault)?;
            let context: ProviderContext =
                serde_json::from_slice(&bytes).map_err(|_| StorageError::ScopeDenied)?;
            let binding: NativeBinding =
                serde_json::from_value(provenance["derived"]["binding"].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
            let observed = provenance["derived"]["observedSequence"]
                .as_i64()
                .ok_or(StorageError::ScopeDenied)?;
            if binding.context_epoch.get() != epoch - 1 {
                return Err(StorageError::ScopeDenied);
            }
            if observed < 0 || observed > sequence {
                return Err(StorageError::ScopeDenied);
            }
            Ok((context, binding, observed, reference))
        })
        .transpose()?;
    let previous = match previous {
        Some((mut context, binding, observed, reference)) => {
            if observed < sequence {
                match unpublished_turn(engine.store().as_ref(), ctx, session_id, observed)? {
                    Some(UnpublishedTurn::Settled {
                        attempt_id,
                        has_tools,
                    }) => {
                        let material = crate::tool_turn::handoff_continuation_context(
                            engine.store().as_ref(),
                            engine.artifacts(),
                            ctx,
                            crate::tool_turn::TurnSource {
                                session_id,
                                attempt_id: &attempt_id,
                                after_sequence: observed,
                                has_tools,
                            },
                            &binding,
                            &reference,
                        )?;
                        if material.observed_sequence != sequence {
                            return Err(StorageError::ScopeDenied.into());
                        }
                        context = material.context;
                    }
                    Some(UnpublishedTurn::Interrupted {
                        sequence: interrupted_at,
                        facts,
                        ..
                    }) => {
                        if interrupted_at != sequence {
                            return Err(StorageError::ScopeDenied.into());
                        }
                        context.messages.push(Message {
                            role: MessageRole::User,
                            content: vec![ContentBlock::Text {
                                text: "Host notice: The previous assistant response was interrupted before \
                                    completion. Continue from the last completed step; do not assume the \
                                    partial response was applied.".into(),
                                cache: None,
                            }],
                        });
                        for fact in facts {
                            crate::tool_turn::append_context_fact(
                                &mut context,
                                engine.store().as_ref(),
                                engine.artifacts(),
                                &host,
                                session_id,
                                fact,
                            )?;
                        }
                    }
                    None => {
                        for fact in handoff_fact_messages(engine, session_id, observed, sequence)? {
                            crate::tool_turn::append_context_fact(
                                &mut context,
                                engine.store().as_ref(),
                                engine.artifacts(),
                                &host,
                                session_id,
                                fact,
                            )?;
                        }
                    }
                }
            }
            Some((context, binding))
        }
        None => None,
    };
    let missing_head_facts = if source.is_none() && sequence > 0 {
        if unpublished_turn(engine.store().as_ref(), ctx, session_id, 0)?.is_some() {
            return Err(StorageError::ScopeDenied.into());
        }
        handoff_fact_messages(engine, session_id, 0, sequence)?
    } else {
        Vec::new()
    };
    let tools_required = !engine
        .providers()
        .ok_or(StorageError::ScopeDenied)?
        .schemas()
        .selected_builtins(ctx)?
        .is_empty();
    let needs_images = previous.as_ref().map_or_else(
        || context_has_images(&fresh),
        |(context, _)| context_has_images(context),
    );
    let route = route_context_head(
        engine,
        ctx,
        session_id,
        epoch,
        None,
        tools_required,
        needs_images,
    )?;
    let binding = binding_for_route(engine, &route, epoch)?;
    let (mut context, omitted) = if let Some((previous, old_binding)) = previous {
        previous
            .converted_for_new_epoch(&old_binding, &binding)
            .map_err(|error| StorageError::InvalidRecord(format!("handoff context: {error:?}")))?
    } else {
        let mut context = fresh.clone();
        for fact in missing_head_facts {
            crate::tool_turn::append_context_fact(
                &mut context,
                engine.store().as_ref(),
                engine.artifacts(),
                &host,
                session_id,
                fact,
            )?;
        }
        (context, Vec::new())
    };
    context.instructions = fresh.instructions;
    context.instruction_stamps.clear();
    // The replaced instructions carried the bound skills and lesson blocks too; binding adds
    // them afresh.
    context.skill_stamp = None;
    context.lesson_stamp = None;
    context.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: format!(
                "Host notice: This assignment moved to root {}. Recheck its current requirements and plan before acting; earlier context remains history.",
                agent.root_id.0.as_str()
            ),
            cache: None,
        }],
    });
    let context = engine.bind_provider_instructions(ctx, context, &[])?;
    context
        .validate()
        .map_err(|error| StorageError::InvalidRecord(format!("handoff context: {error:?}")))?;
    let bytes = serde_json::to_vec(&context)
        .map_err(|error| StorageError::InvalidRecord(error.to_string()))?;
    let staged = engine
        .artifacts()
        .stage_host_bytes(
            engine.store().as_ref(),
            &bytes,
            json!({"kind":"ProviderContextEpoch","reason":"MembershipHandoff",
                "sessionId":session_id,"previousEpoch":epoch-1,"nextEpoch":epoch,
                "omittedNative":omitted}),
        )?
        .map_err(StorageError::InvalidRecord)?;
    let staged_for_write = staged.clone();
    let service = engine.artifacts().clone();
    let session_id = session_id.clone();
    let ctx = ctx.clone();
    let assignment_id = agent.assignment_id.clone();
    let root_id = agent.root_id.clone();
    let lessons = context.lesson_stamp.clone();
    let committed = run_write(
        engine.store().as_ref(),
        WriteOptions::observed(),
        move |tx| {
            let session = tx
                .sessions()
                .session(&session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let assignment = tx
                .runs()
                .assignment(&assignment_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if session.closed()
                || session.context_epoch != epoch
                || session.last_durable_sequence() != sequence
                || tx.sessions().epoch(&session_id, epoch)?.is_some()
                || assignment.state != AssignmentState::Active
                || assignment.root_id != root_id
            {
                return Err(StorageError::ScopeDenied);
            }
            let scope = session
                .project_id
                .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
            let version = service.commit_host_bytes_in_scope(
                tx,
                &staged_for_write,
                HostArtifactPublication {
                    title: "Membership handoff context",
                    media_type: "application/vnd.devworks.provider-context+json",
                    provenance: json!({"kind":"ProviderContextEpoch","reason":"MembershipHandoff",
                "sessionId":session_id,"previousEpoch":epoch-1,"binding":binding,
                "observedSequence":sequence,"omittedNative":omitted}),
                    scope,
                    owner: ctx.principal().clone(),
                },
            )?;
            let reference = version_ref(&version);
            let created_at_ms = tx.now_ms();
            tx.sessions().insert_epoch(&StoredEpoch {
                session_id: session_id.clone(),
                epoch,
                previous_epoch: epoch - 1,
                reason: "MembershipHandoff".into(),
                context: json!(reference),
                identity: devworks_core::services::sessions::transcript::epoch_identity(
                    &session_id,
                    epoch,
                    &reference,
                ),
                sequence,
                created_at_ms,
            })?;
            crate::context_epoch::record_lesson_delivery(tx, &session_id, lessons.as_ref())?;
            Ok(())
        },
    );
    engine
        .artifacts()
        .settle_host_bytes(engine.store().as_ref(), &staged, committed.is_ok());
    Ok(committed?)
}

/// The epoch row must name an existing transcript position. A queued child can move before
/// its first provider turn, so create a host-authored boundary that the rebuilt prompt reads.
fn append_empty_handoff_boundary(
    engine: &TurnEngine,
    host: &InvocationContext,
    session_id: &Id,
    assignment_id: &devworks_core::protocol::AssignmentId,
    epoch: i64,
) -> Result<(), StorageError> {
    let notice = "Assignment transferred before the first provider turn.";
    let staged = engine
        .artifacts()
        .stage_host_bytes(
            engine.store().as_ref(),
            notice.as_bytes(),
            json!({"kind":"MembershipHandoffBoundary","sessionId":session_id}),
        )?
        .map_err(StorageError::InvalidRecord)?;
    let pending = staged.clone();
    let artifacts = engine.artifacts().clone();
    let host = host.clone();
    let session_id = session_id.clone();
    let assignment_id = assignment_id.clone();
    let committed = run_write(
        engine.store().as_ref(),
        WriteOptions::observed(),
        move |tx| {
            let session = tx
                .sessions()
                .session(&session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let assignment = tx
                .runs()
                .assignment(&assignment_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if session.closed()
                || session.context_epoch != epoch
                || session.last_durable_sequence() != 0
                || assignment.state != AssignmentState::Active
                || assignment.session_id != session_id
                || session.root_id.as_ref() != Some(&assignment.root_id)
            {
                return Err(StorageError::ScopeDenied);
            }
            let scope = session
                .project_id
                .clone()
                .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
            let version = artifacts.commit_host_bytes_in_scope(
                tx,
                &pending,
                HostArtifactPublication {
                    title: "Membership handoff boundary",
                    media_type: "text/plain; charset=utf-8",
                    provenance: json!({"kind":"MembershipHandoffBoundary","sessionId":session_id}),
                    scope,
                    owner: host.principal().clone(),
                },
            )?;
            let batch = turn::batch_of(
                &session_id,
                tx.new_id(IdKind::TranscriptBatch),
                epoch,
                session.next_sequence,
                vec![TranscriptBody::HostNotice {
                    source: tx.new_id(IdKind::Event),
                    artifact: version_ref(&version),
                }],
                || tx.new_id(IdKind::TranscriptEntry),
            );
            match SessionWriter::append_in(tx, &host, &SessionBatch::entries(batch))? {
                BatchOutcome::Accepted(_) => Ok(()),
                BatchOutcome::Replayed(_) => Err(StorageError::ScopeDenied),
                BatchOutcome::Refused(reason) => Err(StorageError::InvalidRecord(format!(
                    "handoff boundary refused: {reason:?}"
                ))),
            }
        },
    );
    engine
        .artifacts()
        .settle_host_bytes(engine.store().as_ref(), &staged, committed.is_ok());
    committed
}

fn handoff_fact_messages(
    engine: &TurnEngine,
    session_id: &Id,
    after: i64,
    sequence: i64,
) -> Result<Vec<TranscriptBody>, StorageError> {
    let facts = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let mut position = after;
        let mut facts = Vec::new();
        while position < sequence {
            if position - after >= 10_000 {
                return Err(StorageError::InvalidRecord(
                    "handoff transcript exceeds scan bound".into(),
                ));
            }
            let page = read.sessions().entries(session_id, position, 500)?;
            if page.is_empty() {
                return Err(StorageError::InvalidRecord("handoff transcript gap".into()));
            }
            for entry in page {
                if entry.sequence != position + 1 || entry.sequence > sequence {
                    return Err(StorageError::InvalidRecord("handoff transcript gap".into()));
                }
                position = entry.sequence;
                let body: TranscriptBody =
                    serde_json::from_value(entry.body).map_err(|_| StorageError::ScopeDenied)?;
                if !matches!(
                    body,
                    TranscriptBody::UserMessage { .. }
                        | TranscriptBody::HostNotice { .. }
                        | TranscriptBody::OperationUpdate { .. }
                ) {
                    return Err(StorageError::ScopeDenied);
                }
                facts.push(body);
            }
        }
        Ok(facts)
    })?;
    Ok(facts)
}

/// Publish a materialized assignment's first bound prompt after the current route resolves.
/// The immutable role brief, repository instructions and native account binding share the
/// first durable context head.
pub fn publish_first_context(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    route: &RouteChoice,
) -> Result<(ArtifactRef, NativeBinding), StorageError> {
    publish_first_context_until(engine, ctx, agent, route, &|| false)
}

fn publish_first_context_until(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    route: &RouteChoice,
    stopped: &dyn Fn() -> bool,
) -> Result<(ArtifactRef, NativeBinding), StorageError> {
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    if engine
        .recover_native_context_head(ctx, session_id)?
        .is_some()
    {
        return Err(StorageError::ScopeDenied);
    }
    let (binding, headroom, capacity) = initial_route_binding(engine, session_id, route)?;
    let mut prompt = initial_context(engine.store().as_ref(), ctx, agent)?;
    let windows = GenerationToolWindows::new(
        engine,
        ctx,
        &binding.endpoint_profile,
        ordered_agent_tools(engine, ctx)?,
    )?;
    prepare_generation_options(
        &mut prompt,
        &binding.endpoint_profile,
        headroom,
        windows.len() > 1,
    );
    let code_review = if agent.role_id.as_str() == AgentRole::CodeReviewer.as_str() {
        crate::code_review::bound(engine, ctx)?
    } else {
        None
    };
    let isolated = is_plan_reviewer(agent) || code_review.is_some();
    let mut bound = if let Some(input) = code_review {
        crate::code_review::bind_prompt(engine, ctx, prompt, input)?
    } else if is_plan_reviewer(agent) {
        crate::plan_review::bind_prompt(engine, ctx, prompt)?
    } else {
        engine.bind_provider_instructions(ctx, prompt, &[])?
    };
    if !isolated && let Some(packages) = engine.packages() {
        use crate::package_host::context_hook::append_context_suggestions;
        use devworks_extension_protocol::package::HookPhase;
        let materialized = serde_json::to_vec(&bound)
            .map_err(|error| StorageError::InvalidRecord(format!("agent context: {error}")))?;
        let used = i64::try_from(materialized.len())
            .unwrap_or(i64::MAX)
            .saturating_add(windows.materialized_bytes(engine, ctx, 0)?);
        let mut room = capacity.map_or(4096, |tokens| {
            tokens
                .saturating_sub(headroom)
                .saturating_mul(4)
                .saturating_sub(used)
                .clamp(0, 4096)
        });
        for phase in [HookPhase::Assemble, HookPhase::Decision] {
            if room < 128 || stopped() {
                break;
            }
            let suggestions = packages.context_suggestions_until(ctx, phase, &bound, stopped);
            let fitting = suggestions
                .into_iter()
                .filter(|text| {
                    let cost = serde_json::to_vec(text)
                        .ok()
                        .and_then(|encoded| i64::try_from(encoded.len()).ok())
                        .unwrap_or(room)
                        .saturating_add(128);
                    if cost > room {
                        return false;
                    }
                    room -= cost;
                    true
                })
                .collect();
            append_context_suggestions(&mut bound, fitting);
        }
    }
    if stopped() {
        return Err(StorageError::Cancelled);
    }
    let head = engine.publish_initial_native_context(ctx, session_id, &binding, &bound)?;
    Ok((head, binding))
}

/// Apply the native renderer's first-turn output boundary and selected tool-window notice.
pub(crate) fn prepare_first_generation(
    prompt: &mut ProviderContext,
    endpoint_profile: &EndpointProfile,
    headroom: i64,
    selected_count: usize,
) {
    prepare_generation_options(
        prompt,
        endpoint_profile,
        headroom,
        tool_window_count(selected_count) > 1,
    );
}

fn prepare_generation_options(
    prompt: &mut ProviderContext,
    endpoint_profile: &EndpointProfile,
    headroom: i64,
    multiple_windows: bool,
) {
    set_tool_window_notice(&mut prompt.instructions, multiple_windows);
    if *endpoint_profile != EndpointProfile::CodexSubscriptionResponses {
        prompt.parameters.max_output_tokens = Some(headroom as u32);
    }
}

pub(crate) fn set_tool_window_notice(
    instructions: &mut Vec<TextBlock>,
    multiple_windows: bool,
) -> bool {
    let contains_notice = instructions
        .iter()
        .any(|block| block.text == TOOL_WINDOW_NOTICE);
    if contains_notice == multiple_windows {
        return false;
    }
    if multiple_windows {
        instructions.push(TextBlock {
            text: TOOL_WINDOW_NOTICE.into(),
            cache: None,
        });
    } else {
        instructions.retain(|block| block.text != TOOL_WINDOW_NOTICE);
    }
    true
}

fn route_pin_matches(pin: &StoredPin, route: &RouteChoice) -> bool {
    pin.pin_id == route.pin_id && pin.revision == route.pin_revision.get()
}

fn require_route_pin(
    session: &Id,
    pin: &StoredPin,
    route: &RouteChoice,
) -> Result<(), StorageError> {
    if route_pin_matches(pin, route) {
        return Ok(());
    }
    Err(crate::turn_error::session_route_changed(
        session,
        route.pin_revision.get(),
        pin.revision,
    ))
}

/// Validate the first durable pin and derive the native binding shared by new conversations.
pub(crate) fn initial_route_binding(
    engine: &TurnEngine,
    session_id: &Id,
    route: &RouteChoice,
) -> Result<(NativeBinding, i64, Option<i64>), StorageError> {
    read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let pin = read
            .router()
            .session_pin(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let connection = read
            .router()
            .connection(&route.connection_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let model = read
            .router()
            .route_model(&route.model_id)?
            .ok_or(StorageError::ScopeDenied)?;
        require_route_pin(session_id, &pin, route)?;
        if connection.id != pin.connection_id
            || session.context_epoch != 0
            || connection.account_revision < 1
        {
            return Err(StorageError::ScopeDenied);
        }
        let endpoint_profile =
            serde_json::from_value::<EndpointProfile>(Value::String(connection.profile))
                .map_err(|_| StorageError::InvalidRecord("route endpoint profile".into()))?;
        Ok((
            NativeBinding {
                connection_id: pin.connection_id,
                account_revision: Revision::new(connection.account_revision)
                    .map_err(|_| StorageError::ScopeDenied)?,
                endpoint_profile,
                model_id: pin.model_id,
                context_epoch: Counter::new(0).expect("zero epoch"),
            },
            output_headroom(model.context_tokens),
            model.context_tokens,
        ))
    })
}

/// Build an attributed native request from the exact published head and routed pin. The driver
/// rechecks the pin, current owner, price and context before sending anything to a provider.
#[cfg(any(test, feature = "test-support"))]
pub fn plan_generation(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
) -> Result<NativeInvocation, StorageError> {
    plan_generation_window(engine, ctx, route, binding, head, 0)
}

/// A bounded, deterministic window of the complete selected tool inventory. The caller rotates
/// across windows after settled turns so every selected binding can be offered without changing
/// the immutable alias map of an already dispatched request.
pub fn plan_generation_window(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
    window: usize,
) -> Result<NativeInvocation, StorageError> {
    let tools = if crate::code_review::bound(engine, ctx)?.is_some() {
        Vec::new()
    } else {
        ordered_agent_tools(engine, ctx)?
    };
    let windows = GenerationToolWindows::new(engine, ctx, &binding.endpoint_profile, tools)?;
    plan_prepared_generation_window(engine, ctx, route, binding, head, &windows, window)
}

pub(crate) fn plan_prepared_generation_window(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
    windows: &GenerationToolWindows,
    window: usize,
) -> Result<NativeInvocation, StorageError> {
    plan_request(engine, ctx, route, binding, head, Some((windows, window)))
}

/// A compaction request for the agent's own pinned route: the exact `input` context, no tools,
/// router purpose `Compaction`, and usage attributed like the agent's other requests.
pub(crate) fn plan_compaction(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    input: &ArtifactRef,
) -> Result<NativeInvocation, StorageError> {
    plan_request(engine, ctx, route, binding, input, None)
}

/// The run and project of a scheduled inference job's agent turn: the job's own agent principal,
/// in the job's project scope (none for an app-level job), outside any root or assignment.
pub(crate) fn scheduled_job(ctx: &InvocationContext) -> Option<(&Id, Option<&ProjectId>)> {
    let run = ctx.job_run_id()?;
    (ctx.principal_kind() == PrincipalKind::Agent
        && ctx.root_id().is_none()
        && ctx.assignment_id().is_none()
        && ctx.workspace_reply().is_none())
    .then(|| (run, ctx.project_id()))
}

/// The usage attribution of a turn outside any root: its scheduled job run, else its workspace
/// session.
pub(crate) fn unrooted_attribution(ctx: &InvocationContext, session_id: &Id) -> Attribution {
    match scheduled_job(ctx) {
        Some((run, project)) => Attribution::Job {
            run_id: run.clone(),
            project_id: project.cloned(),
        },
        None => Attribution::Workspace {
            session_id: session_id.clone(),
        },
    }
}

fn bind_planning_phase(
    read: &dyn devworks_core::ports::storage::ReadSnapshot,
    owner: &mut auxiliary::AuxiliaryOwnership,
    role: Option<AgentRole>,
) -> Result<bool, StorageError> {
    let mut readiness_planning = false;
    if let Some(dispatch) = owner.dispatch.as_mut()
        && dispatch.implementation
    {
        // These owned turns investigate readiness. Their actual tools still recheck
        // implementation eligibility, and inference retains every owner and access fence.
        readiness_planning = devworks_core::services::evals::applicability::readiness_planning(
            read,
            role,
            &dispatch.root_id.0,
        )?;
        dispatch.implementation = !readiness_planning;
    }
    Ok(readiness_planning)
}

fn scoped_material(
    read: &dyn devworks_core::ports::storage::ReadSnapshot,
    ctx: &InvocationContext,
    binding: &NativeBinding,
    owner: &auxiliary::AuxiliaryOwnership,
    material: &mut ProviderContext,
) -> Result<
    (
        Vec<devworks_core::ports::AuthorityFence>,
        Option<devworks_core::services::evals::policy::Applied>,
    ),
    StorageError,
> {
    let Some(role) = devworks_core::services::evals::skill_delivery::provider_role(&owner.role)
        .and_then(|id| AgentRole::parse(id.as_str()))
    else {
        return Ok((vec![], None));
    };
    let phase = if owner.dispatch.as_ref().is_some_and(|d| d.implementation) {
        "implementation"
    } else {
        "planning"
    };
    let mut fences = crate::evals::scoped_role::apply(read, ctx, binding, role, phase, material)?;
    fences.extend(
        devworks_core::services::instructions::scoped::apply_scoped_skills(
            read, ctx, phase, binding, material,
        )?,
    );
    fences.extend(devworks_core::services::knowledge::apply_scoped_lessons(
        read, ctx, phase, binding, material,
    )?);
    let policy = crate::guard_material::assignment_policy(read, ctx, binding, phase)?;
    fences.extend(crate::guard_material::ordinary(
        policy.as_ref(),
        binding,
        material,
    )?);
    Ok((fences, policy))
}

/// `window` selects the offered tools of a generation request; `None` plans a compaction.
fn plan_request(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    route: &RouteChoice,
    binding: &NativeBinding,
    head: &ArtifactRef,
    window: Option<(&GenerationToolWindows, usize)>,
) -> Result<NativeInvocation, StorageError> {
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let job = scheduled_job(ctx);
    let root_scope = match (ctx.root_id(), ctx.project_id()) {
        (Some(root), Some(project)) => Some((root, project)),
        (None, _) if job.is_some() => None,
        (None, None)
            if ctx.principal_kind() == PrincipalKind::Agent
                && ctx.assignment_id().is_none()
                && ctx.workspace_reply().is_some() =>
        {
            None
        }
        _ => return Err(StorageError::ScopeDenied),
    };
    if binding.model_id != route.model_id || binding.connection_id != route.connection_id {
        return Err(StorageError::ScopeDenied);
    }
    let reply_options = if window.is_some() && root_scope.is_none() && job.is_none() {
        ctx.workspace_reply()
    } else {
        None
    };
    let output_schema = reply_options.and_then(|reply| reply.output_schema.clone());
    let thinking_off = reply_options.is_some_and(|reply| reply.thinking_off_model.is_some());
    let tools = match window {
        Some((windows, window)) => windows.tools(window)?.to_vec(),
        _ => Vec::new(),
    };
    let compaction = window.is_none();
    let tool_bytes = serde_json::to_vec(&tools)
        .map_err(|error| StorageError::InvalidRecord(format!("tool schemas: {error}")))?
        .len();
    let (context_bytes, _) = engine
        .artifacts()
        .read_exact(engine.store().as_ref(), ctx, head, 32 * 1024 * 1024)
        .map_err(artifact_read_fault)?;
    let mut provider_context: ProviderContext = serde_json::from_slice(&context_bytes)
        .map_err(|error| StorageError::InvalidRecord(format!("agent context: {error}")))?;
    let requires_images = context_has_images(&provider_context);
    let instruction_targets = provider_context
        .instruction_stamps
        .iter()
        .map(|stamp| (stamp.repository_id.clone(), stamp.targets.clone()))
        .collect();
    // The epoch is part of the identity: two epochs whose roots have identical bytes must not
    // share a request, while a restart within one epoch still replays the same request.
    let mut identity = format!(
        "{}:{}:{}:{}:{}:{}",
        session_id.as_str(),
        binding.context_epoch.get(),
        head.sha256.as_str(),
        route.pin_id.as_str(),
        route.pin_revision.get(),
        window.map_or(0, |(_, index)| index)
    );
    if compaction {
        // A compaction input republished after a restart has the same bytes under a new
        // version: it is a new request, not a replay of the first one.
        identity.push(':');
        identity.push_str(head.version_id.as_str());
    }
    if root_scope.is_none() {
        // The origin of a workspace turn is its durable message intent, not a run activation.
        identity.push(':');
        identity.push_str(ctx.invocation_id().as_str());
    } else if !compaction {
        // After a disconnected carrying turn, recovery can settle its provider attempt without
        // adding a transcript entry. Keep requests stable within the turn, but let its replacement
        // send the same unacknowledged watcher input under its own resume/admission identity.
        let watch_turn = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
            let turn = read.runs().session_turn(session_id)?;
            if turn.as_ref().is_some_and(|turn| {
                ctx.activation().is_some_and(|(owner, epoch)| {
                    owner == &turn.execution_id && epoch == turn.owner_epoch
                })
            }) && !read
                .watchers()
                .watch_events(
                    session_id,
                    &[devworks_core::ports::storage::WatchEventState::Delivered],
                    1,
                )?
                .is_empty()
            {
                return Ok(turn.map(|turn| turn.turn_id));
            }
            Ok(None)
        })?;
        if let Some(turn) = watch_turn {
            identity.push(':');
            identity.push_str(turn.as_str());
        }
    }
    let info = engine.store().info();
    let (
        query,
        owner,
        quote,
        pricing,
        price_generation,
        override_revision,
        rooted,
        headroom,
        required,
        readiness_planning,
        source_fences,
        model_capacity,
    ) = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
        let pin = read
            .router()
            .session_pin(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let connection = read
            .router()
            .connection(&route.connection_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let model = read
            .router()
            .route_model(&route.model_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let principal = read.authority().principal(ctx.principal())?;
        let rooted = if let Some((root, project)) = root_scope {
            let control = read
                .runs()
                .root_control(root)?
                .ok_or(StorageError::ScopeDenied)?;
            let work = read
                .work()
                .work(&root.0)?
                .ok_or(StorageError::ScopeDenied)?;
            if work.project_id != *project || control.generation < 1 {
                return Err(StorageError::ScopeDenied);
            }
            Some((control, work.is_feature()))
        } else {
            let owned = match job {
                // A scheduled run's own session, while the run is active under this agent.
                Some((run, project)) => {
                    session.project_id.as_ref() == project
                        && session.agent_id == *ctx.principal()
                        && principal.as_ref().is_some_and(|binding| {
                            binding.active
                                && binding.kind == PrincipalKind::Agent
                                && binding.project_id.as_ref() == project
                        })
                        && read.jobs().job_run(run)?.is_some_and(|run| {
                            matches!(run.status.as_str(), "Running" | "Holding")
                                && run.agent_actor.as_ref() == Some(ctx.principal())
                                && devworks_core::services::jobs::run_target(&run).as_ref()
                                    == project
                        })
                }
                None => {
                    session.project_id.is_none()
                        && principal.as_ref().is_some_and(|binding| {
                            binding.active
                                && binding.role == Some(AgentRole::WorkspaceCoordinator)
                                && binding.project_id.is_none()
                        })
                }
            };
            if session.root_id.is_some() || !owned {
                return Err(StorageError::ScopeDenied);
            }
            None
        };
        require_route_pin(session_id, &pin, route)?;
        if pin.model_id != binding.model_id
            || pin.connection_id != binding.connection_id
            || connection.account_revision != binding.account_revision.get()
            || serde_json::from_value::<EndpointProfile>(Value::String(connection.profile.clone()))
                .ok()
                .as_ref()
                != Some(&binding.endpoint_profile)
            || session.context_epoch != binding.context_epoch.get()
            || (!tools.is_empty()
                && !pin
                    .required_capabilities
                    .iter()
                    .any(|capability| capability == "tools"))
        {
            return Err(StorageError::ScopeDenied);
        }
        let mut query = PriceQuery {
            catalog_model_id: model.id,
            provider_model_id: pin.upstream_model_id,
            connection_id: connection.id,
            endpoint_profile: connection.profile.clone(),
            service_tier: None,
            input_tokens: None,
            cache_write_ttl_ms: None,
            processing_region: None,
            required_modalities: if requires_images {
                vec!["Text".into(), "Image".into()]
            } else {
                vec!["Text".into()]
            },
        };
        let mut owner =
            auxiliary::ownership(read, &info, ctx).map_err(|_| StorageError::ScopeDenied)?;
        let readiness_planning =
            bind_planning_phase(read, &mut owner, principal.and_then(|p| p.role))?;
        let (fences, policy) = if !compaction && ctx.assignment_id().is_some() {
            scoped_material(read, ctx, binding, &owner, &mut provider_context)?
        } else {
            (vec![], None)
        };
        let prefix = policy
            .filter(|applied| applied.policy.context.stable_cache_prefixes)
            .and_then(|_| engine.providers()?.registered_capabilities(binding))
            .and_then(|caps| {
                devworks_core::providers::context_policy::StableCachePrefix::select(
                    &provider_context,
                    caps,
                )
            });
        let pricing = crate::providers::cache_pricing::pricing(prefix);
        query.cache_write_ttl_ms = pricing.cache_write_ttl_ms;
        let quote = CatalogPriceResolver.quote(read, &query)?;
        Ok((
            query,
            owner,
            quote,
            pricing,
            read.usage().price_revision()?,
            read.usage().price_override_revision(&route.model_id)?,
            rooted,
            output_headroom(model.context_tokens),
            pin.required_capabilities,
            readiness_planning,
            fences,
            model.context_tokens,
        ))
    })?;
    if readiness_planning {
        identity.push_str(":readiness-planning");
    }
    if let Some(plan) = window.and_then(|(windows, _)| windows.native.as_ref()) {
        identity.push(':');
        identity.push_str(&plan.identity);
    }
    let material_bytes = if source_fences.is_empty() {
        None
    } else {
        provider_context
            .validate()
            .map_err(|_| StorageError::ScopeDenied)?;
        let bytes = serde_json::to_vec(&provider_context).map_err(|_| StorageError::ScopeDenied)?;
        identity.push_str(
            &devworks_core::fingerprint::canonical_digest(&json!([
                source_fences,
                sha256_hex(&bytes),
                head
            ]))
            .map_err(|_| StorageError::ScopeDenied)?,
        );
        let (windows, index) = window.ok_or(StorageError::ScopeDenied)?;
        let materialized_tools = windows.materialized_bytes(engine, ctx, index)?;
        let size = measure_material(&provider_context, bytes.len() as i64, materialized_tools)?;
        if model_capacity.is_some_and(|limit| size.tokens.saturating_add(headroom) > limit) {
            return Err(StorageError::InvalidRecord(
                "Scoped instructions exceed the routed model's context window".into(),
            ));
        }
        Some(bytes)
    };
    let input_length = material_bytes
        .as_ref()
        .map_or(head.byte_length.get(), |bytes| bytes.len() as i64);
    let input_headroom = input_length
        .checked_add(i64::try_from(tool_bytes).map_err(|_| StorageError::ScopeDenied)?)
        .ok_or(StorageError::ScopeDenied)?;
    let request_id = Id::new(format!(
        "agent-{}-{}",
        if compaction { "compaction" } else { "request" },
        sha256_hex(identity.as_bytes())
    ))
    .map_err(|_| StorageError::ScopeDenied)?;
    let physical_context = match material_bytes {
        Some(bytes) => crate::evals::scoped_role::publish(
            engine,
            ctx,
            &request_id,
            head,
            &bytes,
            &source_fences,
        )?,
        None => head.clone(),
    };
    let revision = |value: i64| Revision::new(value).map_err(|_| StorageError::ScopeDenied);
    let effort_name =
        serde_json::to_value(&route.requested_effort).map_err(|_| StorageError::ScopeDenied)?;
    let effort = effort_name.as_str().ok_or(StorageError::ScopeDenied)?;
    let (generation, instruction, cancellation) = match rooted.as_ref() {
        Some((control, _)) => (
            control.generation,
            control.instruction_revision.max(1),
            control
                .stop_epoch
                .checked_add(1)
                .ok_or(StorageError::ScopeDenied)?,
        ),
        None => (1, 1, 1),
    };
    let inference = InferenceRequest {
        options: InferenceOptions {
            selection: ModelSelection::Model {
                model_id: route.model_id.clone(),
            },
            effort: if thinking_off {
                Some(EffortOption {
                    value: Id::new("none").expect("static native effort"),
                    required: true,
                })
            } else if effort == "Default" {
                None
            } else {
                Some(EffortOption {
                    value: Id::new(effort).map_err(|_| StorageError::ScopeDenied)?,
                    required: true,
                })
            },
            output_schema,
            deadline_ms: 120_000,
        },
        authority_revision: ctx.policy_revision().clone(),
        control_generation: revision(generation)?,
        instruction_revision: revision(instruction)?,
        cancellation_revision: revision(cancellation)?,
        protocol: Protocol::Draft1,
        request_id: request_id.clone(),
        purpose: if compaction {
            InferencePurpose::Compaction
        } else if root_scope.is_none() {
            InferencePurpose::Conversation
        } else if owner
            .dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.implementation)
        {
            InferencePurpose::Implementation
        } else {
            InferencePurpose::Planning
        },
        attribution: match (root_scope, rooted) {
            (Some((root, project)), Some((_, true))) => Attribution::Feature {
                project_id: project.clone(),
                root_id: root.clone(),
                assignment_id: ctx.assignment_id().cloned(),
                job_run_id: ctx.job_run_id().cloned(),
            },
            (Some((root, project)), Some((_, false))) => Attribution::Issue {
                project_id: project.clone(),
                root_id: root.clone(),
                assignment_id: ctx.assignment_id().cloned(),
                job_run_id: ctx.job_run_id().cloned(),
            },
            (None, None) => unrooted_attribution(ctx, session_id),
            _ => return Err(StorageError::ScopeDenied),
        },
        input: InferenceInput::Generation {
            session_id: session_id.clone(),
            context: physical_context,
            context_epoch: binding.context_epoch.clone(),
            tools,
            response_headroom_tokens: revision(headroom)?,
            requires_images,
            requires_parallel_tools: false,
        },
    };
    let canonical = devworks_core::jcs::canonicalize(
        &serde_json::to_value(&inference)
            .map_err(|error| StorageError::InvalidRecord(format!("agent inference: {error}")))?,
    )
    .map_err(|error| StorageError::InvalidRecord(format!("agent inference JSON: {error}")))?;
    let logical = RequestAdmission {
        request_id: request_id.clone(),
        purpose: if compaction {
            Purpose::Compaction
        } else {
            Purpose::Conversation
        },
        session_id: Some(session_id.clone()),
        project_id: root_scope
            .map(|(_, project)| project)
            .or(job.and_then(|(_, project)| project))
            .cloned(),
        root_id: root_scope.map(|(root, _)| root.clone()),
        model_id: route.model_id.clone(),
        connection_id: route.connection_id.clone(),
        pin_id: Some(route.pin_id.clone()),
        args_digest: sha256_hex(canonical.as_bytes()),
    };
    let category = ReportCategory::for_agent_role(&owner.role);
    let attempt = AttemptRequest {
        admission_key: request_id.clone(),
        request_id,
        actor_id: ctx.principal().clone(),
        work_id: owner.work_id,
        job_run_id: owner.job_run_id,
        role: owner.role,
        query,
        quote,
        price_generation,
        override_revision,
        pricing,
        selection: AttemptSelection::Conversation {
            intent: route.intent.clone(),
            effort: route.requested_effort.clone(),
            required_capabilities: required,
            pin: Some(PinFence {
                id: route.pin_id.clone(),
                revision: route.pin_revision.get(),
            }),
        },
        input_tokens: input_headroom,
        output_headroom: headroom,
        unit_headroom: vec![],
        expected_context_epoch: owner.expected_context_epoch,
        dispatch: owner.dispatch,
        cache_diagnostics: vec![],
    };
    Ok(NativeInvocation {
        source_fences,
        instruction_targets: Some(instruction_targets),
        context: ctx.clone(),
        logical,
        category,
        attempt,
        request: inference,
        nested: None,
    })
}

#[cfg(test)]
mod window_tests {
    use super::*;

    fn native_windows(costs: &[usize]) -> GenerationToolWindows {
        let aliases: Vec<ToolSchema> = costs
            .iter()
            .enumerate()
            .map(|(index, _)| {
                serde_json::from_value(json!({
                    "capabilityId": format!("test/tool-{index}"),
                    "wireName": format!("tool_{index}"),
                    "inputSchema": {"schemaId":"test/schema","revision":"1","sha256":"a".repeat(64)},
                }))
                .unwrap()
            })
            .collect();
        let native = GenerationToolWindows::build_native(&aliases, costs).unwrap();
        GenerationToolWindows {
            aliases: aliases.into(),
            native: Some(native),
        }
    }

    #[test]
    fn every_selected_alias_is_reachable_across_bounded_windows() {
        let selected: Vec<_> = (0..374).collect();
        assert_eq!(tool_window_count(selected.len()), 2);
        assert_eq!(tool_window(&selected, 0).unwrap().len(), 256);
        assert_eq!(tool_window(&selected, 1).unwrap().len(), 118);
        let projected: Vec<_> = (0..tool_window_count(selected.len()))
            .flat_map(|window| tool_window(&selected, window).unwrap().iter().copied())
            .collect();
        assert_eq!(projected, selected);
        assert!(tool_window(&selected, 2).is_err());
        assert!(tool_window::<usize>(&[], 0).unwrap().is_empty());
    }

    #[test]
    fn native_tool_windows_restart_on_same_count_repartition_and_on_legacy_checkpoints() {
        let first = native_windows(&[40_000, 6_000, 40_000]);
        let second = native_windows(&[40_000, 40_000, 6_000]);
        assert_eq!(first.len(), second.len());
        assert_ne!(
            first.tools(0).unwrap().len(),
            second.tools(0).unwrap().len()
        );

        let mut sweep = ToolWindowSweep::restore((1, 1, 2), None).unwrap();
        assert_eq!(sweep.window(&first), 0);
        assert!(!sweep.complete_window());
        let mut recovered =
            ToolWindowSweep::restore(sweep.checkpoint(), sweep.partition().map(str::to_owned))
                .unwrap();
        assert_eq!(recovered.window(&first), 1);
        assert_eq!(recovered.window(&second), 0);
        assert_eq!(recovered.checkpoint(), (0, 0, 2));
        assert!(!recovered.complete_window());
        assert!(recovered.complete_window());
    }

    #[test]
    fn native_tool_windows_reach_aliases_past_the_remote_generation_limit() {
        let windows = native_windows(&vec![EMBEDDED_TOOL_WINDOW_BYTES; 70]);
        let mut sweep = ToolWindowSweep::default();
        for index in 0..70 {
            assert_eq!(sweep.window(&windows), index);
            assert_eq!(
                windows.tools(index).unwrap()[0].wire_name,
                format!("tool_{index}")
            );
            assert_eq!(sweep.complete_window(), index == 69);
        }
    }

    #[test]
    fn native_tool_windows_update_the_notice_without_duplicating_or_removing_role_text() {
        let role = TextBlock {
            text: "A coordinator role".into(),
            cache: None,
        };
        let mut instructions = vec![role.clone()];
        assert!(set_tool_window_notice(&mut instructions, true));
        assert!(!set_tool_window_notice(&mut instructions, true));
        assert_eq!(instructions.len(), 2);
        assert!(set_tool_window_notice(&mut instructions, false));
        assert_eq!(instructions[0].text, role.text);
        assert_eq!(instructions.len(), 1);
    }

    #[test]
    fn native_tool_windows_refuse_oversized_material_after_a_catalog_refresh() {
        let plan = native_windows(&[100, 100]);
        let mut tools: Vec<_> = plan
            .aliases
            .iter()
            .map(|alias| devworks_core::providers::PreparedTool {
                wire_name: alias.wire_name.clone(),
                capability_id: alias.capability_id.clone(),
                input_schema: alias.input_schema.clone(),
                schema: json!({"type": "object"}),
                description: None,
            })
            .collect();
        assert!(verify_native_window_material(&tools).is_ok());
        tools[0].description = Some("a".repeat(EMBEDDED_TOOL_WINDOW_BYTES));
        assert!(verify_native_window_material(&tools).is_err());
        assert!(verify_native_window_material(&tools[..1]).is_ok());
    }
}
