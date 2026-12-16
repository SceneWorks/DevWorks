//! Runs the frozen case through its signed task worker and the disposable assignment's native route.
use super::managed_assignment::ManagedProfile;
use super::managed_effect::{ManagedRecovery, ManagedResponse, ManagedResult};
use super::*;
use crate::{Runtime, auto_routing, turn_error::TurnError};
use devworks_core::{
    authority::HostAuthority,
    gateway::Gateway,
    ports::storage::{ClaimRequest, ReadOptions, Settlement, StoredPin, read_snapshot},
    protocol::{
        OperationState,
        records::{RouteIntent, TierName},
    },
    services::{
        UseCases,
        evals::managed_profile::ManagedEffectRef,
        router::{
            auto_routing::{Assignment, ClassifierKind, LowCandidate, Source},
            decisions::{self, DecisionIntent},
        },
    },
};

pub(super) struct TaskLaunch {
    pub(super) native: bool,
    pub(super) executable: Digest,
    pub(super) profile: Digest,
    pub(super) environment: Digest,
    pub(super) authorization: Digest,
    pub(super) protocol: u8,
}
pub(super) struct ManagedExecution {
    pub(super) run: TrialRun,
    pub(super) launch: Option<TaskLaunch>,
    pub(super) session: Id,
    pub(super) tier: Option<TierName>,
    pub(super) decision: Option<Assignment>,
    pub(super) pin: Option<StoredPin>,
    pub(super) stages: Vec<ManagedRecovery>,
}
struct ManagedAgent<'a> {
    next_turn: std::sync::atomic::AtomicU16,
    review: std::sync::Mutex<Option<(u8, String)>>,
    retry: std::sync::Mutex<Option<StorageError>>,
    trials: &'a NativeTrials,
    parent: Arc<Runtime>,
    profile: Arc<ManagedProfile>,
}

impl NativeTrials {
    pub(super) async fn execute_managed_case(
        &self,
        parent: Arc<Runtime>,
        profile: Arc<ManagedProfile>,
        case: &FrozenTrial,
        repetition: u16,
        task: &BuildEvidence,
        cancel: Cancellation,
    ) -> Result<ManagedExecution, StorageError> {
        let owner = self.clone();
        let case = case.clone();
        let task = task.clone();
        // Drive this bounded worker independently of the proposal/gateway call stack. Dropping
        // the waiter aborts the worker; only the paid transport owns an already accepted result.
        let mut worker = tokio::task::JoinSet::new();
        worker.spawn(async move {
            owner
                .run_managed_case(parent, profile, &case, repetition, &task, cancel)
                .await
        });
        worker
            .join_next()
            .await
            .ok_or(StorageError::ViewUnavailable)?
            .map_err(|_| StorageError::ViewUnavailable)?
    }

    async fn run_managed_case(
        &self,
        parent: Arc<Runtime>,
        profile: Arc<ManagedProfile>,
        case: &FrozenTrial,
        repetition: u16,
        task: &BuildEvidence,
        cancel: Cancellation,
    ) -> Result<ManagedExecution, StorageError> {
        let key = profile.key();
        if key.repetition != repetition
            || key.snapshot.as_str() != case.identity()
            || key.case_identity != case.case_identity()
            || key.parent_store != parent.store().info().store_id
            || self.store.info().store_id != key.parent_store
        {
            return Err(StorageError::ScopeDenied);
        }
        let check = profile.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            check.authorize_parent(tx)?;
            check.authorize_measurement(tx)
        })
        .await?;
        let agent = ManagedAgent {
            next_turn: 1.into(),
            review: Default::default(),
            retry: Default::default(),
            trials: self,
            parent,
            profile: profile.clone(),
        };
        let session = profile
            .actor()
            .session_id()
            .cloned()
            .ok_or(StorageError::ScopeDenied)?;
        let host = self.builds.as_ref().ok_or(StorageError::ViewUnavailable)?;
        host.current(
            &key.project,
            &Id::new("devworks-app").expect("known build subject"),
            task,
        )
        .map_err(|_| StorageError::ScopeDenied)?;
        if !host
            .authority
            .permits_managed_case(profile.assignment_producer(), &key.case_identity)
        {
            return Err(StorageError::ScopeDenied);
        }
        let opened = host
            .open(
                self.store.clone(),
                self.artifacts.clone(),
                profile.parent_person().clone(),
                task,
                &cancel,
            )
            .await;
        let mut launch = None;
        let unavailable = |reason: &str| {
            let is_cancelled = cancel.is_cancelled() || reason == "cancelled";
            TrialRun {
                repetition,
                steps: vec![],
                score: None,
                passed: None,
                unavailable: Some(if is_cancelled {
                    "cancelled".into()
                } else {
                    reason.into()
                }),
                outcome: if is_cancelled {
                    TrialOutcome::Cancelled {
                        cancellation_stage: CancellationStage::DuringSetup,
                        turns_completed: 0,
                    }
                } else {
                    TrialOutcome::InfrastructureFailure {
                        infra_error_class: InfraErrorClass::WorkerProtocol,
                        detail: reason.into(),
                    }
                },
                git_version: None,
                base_commit: None,
            }
        };
        let run = match opened {
            Err(reason) => unavailable(reason),
            Ok(opened) => {
                launch = Some(TaskLaunch {
                    native: host.native,
                    executable: opened.executable,
                    profile: opened.profile,
                    environment: opened.environment,
                    authorization: task.authorization.clone(),
                    protocol: task.worker_protocol,
                });
                match Box::pin(agent.select(&cancel)).await {
                    Ok(()) => {
                        Box::pin(run_one_with_worker(
                            &key.campaign,
                            case,
                            repetition,
                            self.workspace.clone(),
                            &agent,
                            &cancel,
                            Some(opened.worker),
                        ))
                        .await
                    }
                    Err(TurnError::Store(
                        error @ (StorageError::Busy | StorageError::CommitUnknown),
                    )) => {
                        return Err(error);
                    }
                    Err(err) => {
                        unavailable(&format!("managed assignment routing unavailable: {err:?}"))
                    }
                }
            }
        };
        if let Some(error) = agent.retry.into_inner().expect("managed trial retry lock") {
            return Err(error);
        }
        if run.score.is_some() {
            profile.end_execution_turn().await?;
        }
        let sid = session.clone();
        let (decision, pin) = store::read(profile.store(), move |s| {
            let decision = s
                .router()
                .auto_route(&sid)?
                .and_then(|a| a.decision)
                .map(serde_json::from_value::<Assignment>)
                .transpose()
                .map_err(|_| StorageError::ScopeDenied)?;
            Ok((decision, s.router().session_pin(&sid)?))
        })
        .await?;
        let tier = match (&decision, &pin) {
            (Some(a), _) => Some(a.tier.clone()),
            (None, Some(p)) => match serde_json::from_str::<RouteIntent>(&p.intent)
                .map_err(|_| StorageError::ScopeDenied)?
            {
                RouteIntent::Tier {
                    tier: TierName::High,
                } => Some(TierName::High),
                _ => return Err(StorageError::ScopeDenied),
            },
            (None, None) => None,
        };
        let p = profile.clone();
        let stages = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            p.effect_recovery(tx)
        })
        .await?;
        Ok(ManagedExecution {
            run,
            launch,
            session,
            tier,
            decision,
            pin,
            stages,
        })
    }
}
impl ManagedAgent<'_> {
    async fn selected(&self, publish: bool) -> Result<bool, StorageError> {
        let profile = self.profile.clone();
        store::write(
            self.profile.parent_store(),
            WriteOptions::host_state(),
            move |tx| {
                profile.authorize_effect(tx)?;
                let key = profile.key();
                let session = profile
                    .actor()
                    .session_id()
                    .ok_or(StorageError::ScopeDenied)?;
                let tag = format!(
                    "managed/route/{}/{}",
                    key.digest()?.as_str(),
                    session.as_str()
                );
                let prior = tx
                    .evals()
                    .eval_evidence(&key.project, &key.campaign, &tag)?;
                if !publish && prior.is_none() {
                    return Ok(false);
                }
                let session = profile
                    .actor()
                    .session_id()
                    .ok_or(StorageError::ScopeDenied)?;
                let observed =
                    read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                        let pin = s
                            .router()
                            .session_pin(session)?
                            .ok_or(StorageError::ScopeDenied)?;
                        let decision = s
                            .router()
                            .auto_route(session)?
                            .and_then(|route| route.decision);
                        Ok(json!({
                            "child": profile.store().info().store_id,
                            "actor": profile.actor().principal(),
                            "session": session,
                            "assignment": profile.actor().assignment_id(),
                            "source": profile.source_digest(),
                            "decision": decision,
                            "pin": devworks_core::services::router::choice_of(&pin)?,
                        }))
                    })?;
                match prior {
                    Some(saved) if saved == observed => Ok(true),
                    Some(_) => Err(StorageError::ScopeDenied),
                    None => {
                        profile.authorize_dispatch(tx)?;
                        put(tx, &key.project, &key.campaign, tag, observed)?;
                        Ok(true)
                    }
                }
            },
        )
        .await
    }
    async fn select(&self, cancel: &Cancellation) -> Result<(), TurnError> {
        let p = &self.profile;
        if self.selected(false).await? {
            return Ok(());
        }
        p.begin_execution_turn().await?;
        let actor = p.actor();
        let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
        let (auto, assigned) = read_snapshot(p.store().as_ref(), &ReadOptions::default(), |s| {
            let (intent, _) = auto_routing::unpinned_selection(s, actor, session)?;
            Ok((
                matches!(intent, RouteIntent::DevWorksAuto {}),
                s.router()
                    .auto_route(session)?
                    .is_some_and(|r| r.decision.is_some()),
            ))
        })?;
        if auto && !assigned {
            let source = p.capture_classifier(cancel).await?;
            if !Box::pin(self.classify_systemone(&source, cancel)).await? {
                let (_, images) =
                    auto_routing::material_for_decision(&p.classifier_rendered_context().await?)?;
                auto_routing::assign_low(
                    p.store(),
                    self.parent.turn_engine().clock.as_ref(),
                    &Arc::new(p.local_router()),
                    self,
                    actor,
                    &source,
                    !images.is_empty(),
                    cancel,
                )
                .await?;
            }
        }
        let context = p.agent_context().await?;
        let needs_images = crate::agent_turns::context_has_images(&context);
        loop {
            let p = p.clone();
            let clock = self.parent.turn_engine().clock.clone();
            let route = tokio::task::spawn_blocking(move || {
                let actor = p.actor();
                let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
                let router = Arc::new(p.local_router());
                let ids = p.local_ids();
                let authority = HostAuthority {
                    store: p.store().as_ref(),
                    clock: clock.as_ref(),
                    protected_branches: &[],
                };
                let gateway = Gateway {
                    authority: &authority,
                    store: p.store().as_ref(),
                    ids: ids.as_ref(),
                };
                let cases = UseCases::new().with_router(router.clone());
                let tools = p.agent().role_id.as_str()
                    == devworks_core::settings::catalog::AgentRole::PlanReviewer.as_str()
                    && !crate::providers::schemas::managed_plan_tools(p.store().as_ref(), actor)?
                        .is_empty();
                crate::agent_turns::route_session_head(
                    p.store().as_ref(),
                    Some(&router),
                    actor,
                    session,
                    0,
                    None,
                    tools,
                    needs_images,
                    |route_actor, frame| {
                        cases.command(&gateway, route_actor, "router.route", frame)
                    },
                )
            })
            .await
            .map_err(|_| StorageError::ViewUnavailable)?;
            match route {
                Ok(_) => break,
                Err(TurnError::Cooling { until_ms }) => {
                    auto_routing::wait_until(self.parent.turn_engine(), until_ms, cancel).await?
                }
                Err(error) => return Err(error),
            }
        }
        self.selected(true).await?;
        Ok(())
    }
    async fn classify_systemone(
        &self,
        source: &Source,
        cancel: &Cancellation,
    ) -> Result<bool, TurnError> {
        let p = &self.profile;
        let Some(operation) = p.enqueue_classifier(cancel).await? else {
            return Ok(false);
        };
        let opid = operation.clone();
        let owner = self.profile.actor().principal().0.clone();
        let delivery = store::write(p.store(), WriteOptions::settlement(), move |tx| {
            let op = tx
                .operations()
                .operation(&opid)?
                .ok_or(StorageError::ScopeDenied)?;
            let intent: DecisionIntent = serde_json::from_value(op.payload.clone())
                .map_err(|_| StorageError::ScopeDenied)?;
            let mut entry = tx
                .queue()
                .entry(&intent.delivery_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if op.state == OperationState::Failed
                && op.latest_attempt().is_some_and(|a| {
                    a.observations
                        .iter()
                        .any(|v| v.get("managedPoolExhausted") == Some(&Value::Bool(true)))
                })
            {
                return Ok(None);
            }
            if op.state == OperationState::IntentRecorded {
                entry = tx
                    .queue()
                    .claim_ready(&ClaimRequest {
                        consumer: decisions::CONSUMER.into(),
                        owner: owner.clone(),
                        lease_ms: 180000,
                        limit: 1,
                    })?
                    .pop()
                    .filter(|q| {
                        q.id == intent.delivery_id
                            && q.operation_id.as_ref() == Some(&opid)
                            && !q.cancel_requested
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                crate::dispatch::begin_claimed_effect(tx, &op, &entry, &owner)?;
            } else if op.state != OperationState::Dispatching
                || entry.owner.as_ref() != Some(&owner)
                || entry.cancel_requested
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(Some(entry))
        })
        .await?;
        let Some(delivery) = delivery else {
            return Ok(false);
        };
        let candidates = self
            .trials
            .allocate_managed_classifier(p.clone(), operation.clone())
            .await?;
        let mut choice = None;
        for reference in candidates {
            let claim = delivery.clone();
            store::write(p.store(), WriteOptions::settlement(), move |tx| {
                let fence = claim.fence().ok_or(StorageError::ScopeDenied)?;
                let renewed = tx.queue().renew(&claim.id, &fence, 180000)?;
                if renewed.cancel_requested {
                    return Err(StorageError::Cancelled);
                }
                Ok(())
            })
            .await?;
            let receipt = self
                .trials
                .managed_effect(p.clone(), reference.clone(), cancel.clone())
                .await?;
            match receipt.response {
                ManagedResponse::Tier { tier } => {
                    choice = Some(auto_routing::assignment(
                        source,
                        tier,
                        ClassifierKind::SystemOne,
                        receipt.model,
                        receipt.request,
                    ));
                    break;
                }
                ManagedResponse::Unusable { .. } => {
                    self.trials
                        .acknowledge_classifier_rejection(p.clone(), &reference)
                        .await?
                }
                ManagedResponse::Cancelled => return Err(StorageError::Cancelled.into()),
                _ => return Err(StorageError::ViewUnavailable.into()),
            }
        }
        let assigned = choice.is_some();
        let actor = p.actor().clone();
        let source = source.clone();
        let stop = cancel.clone();
        let settle = move |tx: &mut dyn WriteTransaction| {
            let op = tx
                .operations()
                .operation(&operation)?
                .ok_or(StorageError::ScopeDenied)?;
            let claim = delivery.fence().ok_or(StorageError::ScopeDenied)?;
            let active = tx
                .queue()
                .entry(&delivery.id)?
                .filter(|e| e.fence() == Some(claim.clone()) && !e.cancel_requested)
                .ok_or(StorageError::ScopeDenied)?;
            let attempt = op.latest_attempt().ok_or(StorageError::ScopeDenied)?;
            if attempt.binding.owner_generation != Some(active.generation) {
                return Err(StorageError::ScopeDenied);
            }
            let (state, note) = if let Some(choice) = choice {
                auto_routing::commit_assignment_in(tx, &actor, &source, &choice, &stop)?;
                (
                    OperationState::ObservedComplete,
                    json!({"managedAssignment":choice}),
                )
            } else {
                (
                    OperationState::Failed,
                    json!({"managedPoolExhausted":true,"effect":{"cause":"No eligible candidate returned a validated tier"}}),
                )
            };
            tx.operations().transition(
                &operation,
                op.revision,
                Some(&attempt.fence()),
                state,
                Some(note),
            )?;
            tx.queue()
                .settle(&delivery.id, &claim, Settlement::Completed)?;
            Ok(())
        };
        store::write(p.store(), WriteOptions::settlement(), settle).await?;
        Ok(assigned)
    }
}
impl auto_routing::LowClassifier for ManagedAgent<'_> {
    async fn classify(
        &self,
        ctx: &InvocationContext,
        source: &Source,
        candidate: &LowCandidate,
        _: &[String],
        _: bool,
        cancel: &Cancellation,
    ) -> Result<auto_routing::LowResult, TurnError> {
        let reference = ManagedEffectRef::Low {
            local_session: ctx.session_id().ok_or(StorageError::ScopeDenied)?.clone(),
            candidate_id: candidate.model_id.clone(),
            candidate_revision: Revision::new(candidate.model_revision)
                .map_err(|_| StorageError::ScopeDenied)?,
            ordinal: candidate.ordinal,
        };
        let row = self
            .trials
            .managed_effect(self.profile.clone(), reference.clone(), cancel.clone())
            .await?;
        match row.response {
            ManagedResponse::Tier { tier } => Ok(auto_routing::LowResult::Assigned(
                auto_routing::assignment(source, tier, ClassifierKind::Low, row.model, row.request),
            )),
            ManagedResponse::Unusable { retry_at_ms } => {
                self.trials
                    .acknowledge_classifier_rejection(self.profile.clone(), &reference)
                    .await?;
                if let Some(until) = retry_at_ms {
                    let router = self.profile.local_router();
                    store::write(
                        self.profile.store(),
                        WriteOptions::host_state(),
                        move |tx| {
                            router
                                .record_cooldown(tx, &row.model, until, "provider")
                                .map(|_| ())
                        },
                    )
                    .await?;
                    Ok(auto_routing::LowResult::Cooling(until))
                } else {
                    Ok(auto_routing::LowResult::Unusable)
                }
            }
            ManagedResponse::Cancelled => Err(StorageError::Cancelled.into()),
            _ => Err(StorageError::ViewUnavailable.into()),
        }
    }
}

#[path = "managed_transcript.rs"]
mod transcript;

impl TrialInference for ManagedAgent<'_> {
    fn generate(
        &self,
        turn: TrialTurn,
        cancel: Cancellation,
    ) -> impl Future<Output = Result<TrialResponse, &'static str>> + Send {
        Box::pin(self.run_turn(turn, cancel))
    }
    fn review_answer(
        &self,
        turn: u8,
        worker_action: &Value,
    ) -> Result<Option<String>, &'static str> {
        let Some((delivered, text)) = self
            .review
            .lock()
            .map_err(|_| "review delivery unavailable")?
            .take()
        else {
            return Ok(None);
        };
        if delivered != turn
            || devworks_core::framing::parse(text.as_bytes()).ok().as_ref() != Some(worker_action)
        {
            return Err("task worker changed the native review report");
        }
        Ok(Some(text))
    }
}

impl ManagedAgent<'_> {
    fn inference_evidence(
        &self,
        row: &ManagedResult,
    ) -> Result<Option<TrialInferenceEvidence>, &'static str> {
        let Some(upstream) = &row.upstream else {
            return Ok(None);
        };
        let effective_effort = if row.transcript.is_some() {
            let ManagedEffectRef::Conversation { pin_id, .. } = &row.effect else {
                return Err("invalid managed conversation receipt");
            };
            let pin = read_snapshot(
                self.profile.store().as_ref(),
                &ReadOptions::default(),
                |store| store.router().session_pin(&row.session),
            )
            .map_err(|_| "managed pin unavailable")?
            .filter(|pin| {
                &pin.pin_id == pin_id
                    && pin.model_id == row.model
                    && pin.connection_id == row.connection
            })
            .ok_or("managed receipt pin changed")?;
            Some(pin.effective_effort)
        } else {
            None
        };
        Ok(Some(TrialInferenceEvidence {
            request: row.request.clone(),
            attempt: row.attempt.clone(),
            model: row.model.clone(),
            upstream: upstream.clone(),
            reported_model: row.reported_upstream.clone(),
            connection: row.connection.clone(),
            account_revision: Revision::new(row.account_revision)
                .map_err(|_| "invalid managed account revision")?,
            endpoint_profile: row.endpoint_profile.clone(),
            effective_effort,
        }))
    }

    async fn run_turn(
        &self,
        mut turn: TrialTurn,
        cancel: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        let sandbox_turn = turn.turn;
        loop {
            if cancel.is_cancelled() {
                return Err("cancelled");
            }
            let ordinal = self
                .next_turn
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            turn.turn = u8::try_from(ordinal)
                .ok()
                .filter(|n| (1..=MAX_TURNS).contains(n))
                .ok_or("managed turn limit")?;
            let reference =
                Box::pin(turn.managed_reference(self.trials, self.profile.clone(), sandbox_turn))
                    .await
                    .map_err(|error| {
                        self.record_retry(error, "managed sandbox admission unavailable")
                    })?;
            let row = self
                .trials
                .managed_effect(self.profile.clone(), reference, cancel.clone())
                .await
                .map_err(|error| self.record_retry(error, "managed provider unavailable"))?;
            let inference = self.inference_evidence(&row)?;
            match row.response {
                ManagedResponse::Text { .. } | ManagedResponse::Turn { .. } => {}
                ManagedResponse::Uncertain => {
                    return Ok(TrialResponse {
                        terminal: Some("managed provider outcome unknown"),
                        text: String::new(),
                        inference,
                    });
                }
                _ => {
                    return Ok(TrialResponse {
                        terminal: Some("managed provider result unavailable"),
                        text: String::new(),
                        inference,
                    });
                }
            }
            let (text, tools) = match Box::pin(transcript::consume(self, &row, &cancel)).await {
                Ok(output) => output,
                Err(error) => {
                    self.record_retry(error, "managed transcript delivery unavailable");
                    return Ok(TrialResponse {
                        terminal: Some("managed transcript delivery unavailable"),
                        text: String::new(),
                        inference,
                    });
                }
            };
            if tools {
                continue;
            }
            let role = self.profile.agent().role_id.as_str();
            let reviewer =
                if role == devworks_core::settings::catalog::AgentRole::PlanReviewer.as_str() {
                    let report = devworks_core::services::work::plan_review::parse_report(&text)
                        .map_err(|_| "invalid native plan review report")?;
                    if report.needs_source {
                        let enabled = read_snapshot(
                            self.profile.store().as_ref(),
                            &ReadOptions::default(),
                            |s| crate::plan_review::source_enabled(s.work(), self.profile.actor()),
                        )
                        .map_err(|_| "native source phase unavailable")?;
                        if !enabled {
                            self.profile
                                .enable_plan_sources()
                                .await
                                .map_err(|_| "native plan source unavailable")?;
                        }
                        continue;
                    }
                    true
                } else if role == devworks_core::settings::catalog::AgentRole::CodeReviewer.as_str()
                    && read_snapshot(
                        self.profile.store().as_ref(),
                        &ReadOptions::default(),
                        |s| {
                            devworks_core::services::reviews::bound_local_review(
                                s,
                                self.profile.actor(),
                            )
                        },
                    )
                    .map_err(|_| "review binding unavailable")?
                    .is_some()
                {
                    serde_json::from_str::<devworks_core::services::reviews::CodeReviewReport>(
                        text.trim(),
                    )
                    .map_err(|_| "invalid native code review report")?;
                    true
                } else {
                    false
                };
            if reviewer {
                *self
                    .review
                    .lock()
                    .map_err(|_| "review delivery unavailable")? =
                    Some((sandbox_turn, text.clone()));
            }
            return Ok(TrialResponse {
                terminal: None,
                text,
                inference,
            });
        }
    }

    fn record_retry(&self, error: StorageError, diagnostic: &'static str) -> &'static str {
        #[cfg(feature = "test-support")]
        if std::env::var_os("DEVWORKS_TRIAL_QUALIFICATION").is_some() {
            // The qualification log records only the rejection class, never adapter text.
            let class = match &error {
                StorageError::ScopeDenied => "scope denied",
                StorageError::Busy => "busy",
                StorageError::CommitUnknown => "commit unknown",
                StorageError::Cancelled => "cancelled",
                StorageError::ViewUnavailable => "view unavailable",
                StorageError::InvalidRecord(_) => "invalid record",
                StorageError::StorageUnavailable { cause, .. } => {
                    eprintln!("managed qualification: {diagnostic}: {cause:?}");
                    "storage unavailable"
                }
                _ => "other storage rejection",
            };
            eprintln!("managed qualification: {diagnostic}: {class}");
        }
        if matches!(error, StorageError::Busy | StorageError::CommitUnknown) {
            *self.retry.lock().expect("managed trial retry lock") = Some(error);
        }
        diagnostic
    }
}

#[cfg(feature = "test-support")]
impl NativeTrials {
    /// Exercise the bounded native owner in isolation from proposal reduction in integration tests.
    pub async fn scripted_managed_execution(
        &self,
        parent: Arc<Runtime>,
        profile: Arc<ManagedProfile>,
        case: &FrozenTrial,
        task: &BuildEvidence,
    ) -> Result<(TrialRun, Vec<ManagedRecovery>, Value), StorageError> {
        let observed = self
            .execute_managed_case(parent, profile, case, 1, task, Cancellation::new())
            .await?;
        let route = json!({"session":observed.session,"pin":observed.pin.as_ref().map(|p|&p.pin_id),"tier":observed.tier,"decision":observed.decision,
            "launch":observed.launch.as_ref().map(|l|json!({"native":l.native,"executable":l.executable,"profile":l.profile,"environment":l.environment,"authorization":l.authorization,"protocol":l.protocol}))});
        Ok((observed.run, observed.stages, route))
    }
}
