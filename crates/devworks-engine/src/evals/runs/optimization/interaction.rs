//! A fresh, single-use confirmation of the two frozen harness revisions crossed
//! with the qualified local adapter and its exact base. All four arms use the
//! ordinary native trial executor, router, accounting and provider runtime.
use super::*;
use devworks_core::{
    protocol::records::RouteIntent,
    services::evals::trial::BuildEvidence,
    services::router::accounting::AttemptSelection,
    services::{
        evals::{comparison::factorial, sealed_comparison, training_dataset},
        router::qualified_adapter::{self as qualified, QualifiedAdapterRouteRecord},
        usage::accounting,
    },
};

const PLAN: &str = "optimization/interaction-plan-v1";
const REPORT: &str = "optimization/interaction-report-v1";
const DEADLINE: &str = "optimization/interaction-deadline-v1";

pub(super) fn latest(
    db: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
) -> Result<Option<Value>, StorageError> {
    db.eval_evidence(project, run, REPORT)
}

#[derive(Clone, Serialize)]
struct Routes {
    base: Id,
    adapter: Id,
    record: QualifiedAdapterRouteRecord,
    snapshot: Digest,
    producer: Digest,
}

fn snapshot(
    router: &dyn RouterRead,
    record: &QualifiedAdapterRouteRecord,
) -> Result<Digest, StorageError> {
    let base = router
        .route_model(&record.base_route_model_id)?
        .filter(|row| {
            row.enabled
                && row.endpoint_profile == qualified::QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                && !qualified::is_qualified_adapter_upstream(&row.upstream_model_id)
                && row.connection_id.as_ref() == Some(&record.connection_id)
        })
        .ok_or(StorageError::ScopeDenied)?;
    let snap = router
        .local_snapshots()?
        .into_iter()
        .find(|s| {
            s.identity == base.id.as_str() && s.enabled && s.state == LocalSnapshotState::Ready
        })
        .ok_or(StorageError::ScopeDenied)?;
    hash((
        snap.identity,
        snap.publication,
        snap.pin,
        snap.capabilities,
        base.revision,
        base.upstream_model_id,
    ))
}

impl Routes {
    fn check(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let model = tx
            .router()
            .route_model(&self.adapter)?
            .filter(|r| {
                r.enabled && r.endpoint_profile == qualified::QUALIFIED_ADAPTER_EMBEDDED_PROFILE
            })
            .ok_or(StorageError::ScopeDenied)?;
        let connection = tx.router().connection(&self.record.connection_id)?;
        let admitted = qualified::verify_catalog_adapter_eligibility(
            &model,
            connection.as_ref(),
            tx.history(),
        )
        .map_err(unavailable)?;
        if admitted.as_ref() != Some(&self.record)
            || snapshot(tx.router(), &self.record)? != self.snapshot
            || tx.running_image().as_ref() != Some(&self.producer)
        {
            return Err(unavailable(
                "The frozen base, adapter admission or installed application changed",
            ));
        }
        Ok(())
    }
}

// Recheck the active admission even for the base arms. A revocation or
// re-registration between turns invalidates the frozen experiment.
struct Custody {
    owner: InvocationContext,
    funding: Arc<dyn AttemptCustody>,
    routes: Arc<Routes>,
    model: Id,
}
impl Custody {
    fn check(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        scope::authorize_tx(tx, &self.owner)?;
        self.routes.check(tx)?;
        let admitted = accounting::snapshot(attempt)?;
        if !matches!(admitted.selection.conversation_intent(), Some(RouteIntent::Model {model_id}) if model_id == &self.model)
            || attempt.catalog_model_id != self.model
            || attempt.connection_id != self.routes.record.connection_id
            || attempt.endpoint_profile != qualified::QUALIFIED_ADAPTER_EMBEDDED_PROFILE
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}
impl AttemptCustody for Custody {
    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)?;
        self.funding.claim(tx, attempt)
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)?;
        self.funding.dispatch(tx, attempt)
    }
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)?;
        self.funding.before_send(tx, attempt)
    }
}

fn candidate(
    state: &Snapshot,
    diagnostic: bool,
) -> Result<(&Variant, &TrialSettings), StorageError> {
    let selected = state.steps.iter().find_map(|s| match s {
        Step::Selection { winner, scores, .. } => {
            Some((winner.as_ref(), &scores.first()?.settings))
        }
        _ => None,
    });
    let qualified = state.status() == "qualified"
        && state
            .report
            .as_ref()
            .is_some_and(|r| r["qualified"] == true);
    if state.cancelled || state.status() == "running" || diagnostic == qualified {
        return Err(unavailable(
            "A terminal qualified winner or an explicitly isolated diagnostic is required",
        ));
    }
    if let Some(candidate) = selected {
        return Ok(candidate);
    }
    if diagnostic {
        // Fixed selection rule. Never pick an alternative from the fresh sealed results.
        if let Some(history) = state.training().next()
            && let (Some(candidate), Some(control)) =
                (history.alternatives.first(), history.scores.first())
        {
            return Ok((candidate, &control.settings));
        }
    }
    Err(unavailable(
        "The campaign has no frozen candidate for comparison",
    ))
}

#[derive(Clone, Serialize)]
struct CasePlan {
    identity: Digest,
    lineage: Digest,
    workflow: Id,
    critical: bool,
    snapshot: Digest,
    fixture: Digest,
    check: Id,
    measurement: Digest,
    runs: [Id; 4],
}

#[derive(Serialize)]
struct BuildPair {
    arms: [BuildEvidence; 2],
    preparation: String,
}

impl BuildPair {
    fn matches(&self, receipt: &TrialReceipt, index: usize) -> bool {
        receipt.subject_field == SubjectField::Build
            && receipt.build.as_ref() == Some(&self.arms[index % 2])
            && receipt.proposal_preparation.as_ref() == Some(&self.preparation)
    }
}

fn trial_driver<'a>(
    w: &'a Worker,
    owner: &'a InvocationContext,
    campaign: &'a Campaign,
    materials: &'a Materials,
    cancel: &'a Cancellation,
    routes: Arc<Routes>,
) -> Result<drive::Driver<'a>, StorageError> {
    let c = &campaign.contract;
    let guard = Custody {
        owner: owner.clone(),
        model: c.request.model.clone(),
        routes,
        funding: funding::custody(
            owner,
            &c.funding,
            campaign.deadline,
            funding::Class::Trial,
            cancel,
        ),
    };
    let mut trials = w
        .live
        .get()
        .ok_or(StorageError::ViewUnavailable)?
        .trials
        .clone()
        .with_suite_custody(Arc::new(guard));
    if let Some((host, _)) = &materials.build {
        trials = trials.with_builds(host.clone());
    }
    Ok(drive::Driver {
        worker: w,
        ctx: owner,
        campaign,
        materials,
        cancel,
        trials,
    })
}

pub(super) fn check_dataset_lineages(
    tx: &mut dyn WriteTransaction,
    sealed: &BTreeSet<String>,
) -> Result<(), StorageError> {
    for project in sealed_comparison::list_all_store_project_ids(tx.projects())? {
        let mut after = None;
        loop {
            let ids = tx
                .evals()
                .training_dataset_ids(&project, after.as_ref(), 64)?;
            for id in &ids {
                let manifest = training_dataset::load_manifest(tx.evals(), &project, id)?
                    .ok_or(StorageError::ScopeDenied)?;
                let splits = &manifest.splits;
                let keys = training::dataset_case_keys(
                    splits
                        .training
                        .cases
                        .iter()
                        .chain(&splits.development.cases)
                        .chain(&splits.sealed_final.cases),
                )?;
                if keys.iter().any(|key| sealed.contains(key)) {
                    return Err(unavailable(
                        "The sealed comparison shares training or evaluation material with an existing dataset",
                    ));
                }
            }
            if ids.len() < 64 {
                break;
            }
            after = ids.last().cloned();
        }
    }
    Ok(())
}

pub(super) async fn compare(
    w: &Worker,
    ctx: &InvocationContext,
    request: InteractionRequest,
    cancel: Cancellation,
) -> Result<Value, StorageError> {
    if ctx.root_id().is_some()
        || ctx.assignment_id().is_some()
        || ctx.project_id() != Some(&request.project)
    {
        return Err(StorageError::ScopeDenied);
    }
    let state = load(w, ctx, &request.project, Some(&request.run))
        .await?
        .ok_or(StorageError::ScopeDenied)?;
    let (winner, settings) = candidate(&state, request.diagnostic)?;
    let parent = &state.campaign.contract;
    if request.suite == parent.request.suite {
        return Err(unavailable("Select a fresh independent suite"));
    }
    let experiment = identity("interaction", &json!([request.project, request.run]))?;
    let owner = context(w, ctx, &experiment, &request.project);
    let (parent_materials, suite, measurement, baseline, build) =
        w.materials(&owner, &parent.request).await?;
    if suite != parent.suite
        || measurement != parent.measurement
        || json!(baseline) != json!(parent.baseline)
        || build != parent.build
    {
        return Err(unavailable("The parent campaign controls have changed"));
    }

    let mut req = parent.request.clone();
    req.suite = request.suite.clone();
    req.revision = request.revision.clone();
    // Only LocalFree attempts may enter the comparison. No new paid funding is authorized.
    req.limit_micro_usd = 0;
    let (materials, suite, measurement, base, build) = w.materials(&owner, &req).await?;
    if json!(base) != json!(parent.baseline) || build != parent.build {
        return Err(StorageError::ScopeDenied);
    }
    let eligible = materials
        .inputs
        .iter()
        .filter(|i| {
            i.split == Split::Sealed
                && (request.diagnostic
                    || winner
                        .scope
                        .as_ref()
                        .is_none_or(|s| applicability::eligible(s, i, parent, false)))
        })
        .collect::<Vec<_>>();
    if eligible.is_empty()
        || (!request.diagnostic
            && winner.scope.as_ref().is_some_and(|s| {
                s.groups.iter().any(|g| {
                    eligible
                        .iter()
                        .filter(|i| applicability::context(i, parent).as_ref() == Some(g))
                        .count()
                        < parent.request.limits.min_pairs
                })
            }))
    {
        return Err(unavailable(
            "The fresh suite does not cover the frozen candidate scope",
        ));
    }
    let mut parent_cases = BTreeSet::new();
    for i in &parent_materials.inputs {
        parent_cases.extend(training::keys(i)?.into_iter().take(3));
    }
    let sealed_keys: Vec<_> = eligible
        .iter()
        .map(|i| training::keys(i).map(|keys| (false, keys)))
        .collect::<Result<_, _>>()?;
    if sealed_keys
        .iter()
        .any(|(_, keys)| keys.iter().any(|key| parent_cases.contains(key)))
    {
        return Err(unavailable("The sealed cases overlap the parent campaign"));
    }
    let max_calls = u32::try_from(eligible.len())
        .ok()
        .and_then(|n| n.checked_mul(4 * u32::from(MAX_TURNS)))
        .ok_or(StorageError::ScopeDenied)?;
    let base_funding = funding::quote(w, &owner, req.suite_request(), max_calls).await?;
    let mut adapted = req.suite_request();
    adapted.model_id = request.adapter.clone();
    let adapter_funding = funding::quote(w, &owner, adapted, max_calls).await?;
    if json!(base_funding.route_binding()) != json!(parent.funding.route_binding()) {
        return Err(unavailable("The parent campaign base route changed"));
    }
    let adapter = request.adapter.clone();
    let expected_base = req.model.clone();
    let producer = parent.producer.clone();
    let live_build = w
        .live
        .get()
        .ok_or(StorageError::ViewUnavailable)?
        .providers
        .adapter_build()?
        .clone();
    let routes = Arc::new(
        store::read(&w.store, move |read| {
            let record = qualified::load_active_qualified_adapter_route(read.history(), &adapter)?
                .ok_or_else(|| unavailable("A qualified local adapter admission is required"))?;
            live_build
                .verify_record(&record)
                .map_err(|e| unavailable(&e.to_string()))?;
            if record.base_route_model_id != expected_base
                || adapter
                    != qualified::qualified_adapter_embedded_route_id(
                        &expected_base,
                        &record.adapter_digest,
                    )
            {
                return Err(unavailable("The adapter does not match the campaign base"));
            }
            Ok(Routes {
                snapshot: snapshot(read.router(), &record)?,
                base: expected_base,
                adapter,
                record,
                producer,
            })
        })
        .await?,
    );
    let mut base_campaign = Campaign {
        run: experiment.clone(),
        deadline: 0,
        contract: Contract {
            request: req.clone(),
            funding: base_funding,
            measurement: measurement.clone(),
            suite: suite.clone(),
            ..parent.clone()
        },
    };
    let mut adapter_campaign = base_campaign.clone();
    adapter_campaign.contract.request.model = request.adapter.clone();
    adapter_campaign.contract.funding = adapter_funding;

    let build_pair = materials
        .build
        .as_ref()
        .map(|(host, images)| {
            let (_, preparation) = host.authority.proposal().ok_or(StorageError::ScopeDenied)?;
            let baseline = host.authority.bind(
                &req.project,
                &parent.baseline.id,
                BuildArm::Baseline,
                images[0].clone(),
            )?;
            let candidate = host.authority.bind(
                &req.project,
                &parent.baseline.id,
                BuildArm::Candidate,
                images[1].clone(),
            )?;
            Ok::<_, StorageError>(BuildPair {
                arms: [baseline, candidate],
                preparation: preparation.clone(),
            })
        })
        .transpose()?;
    let original = parent.original();
    let variants = [&original, winner, &original, winner];
    let driver = trial_driver(
        w,
        &owner,
        &base_campaign,
        &materials,
        &cancel,
        routes.clone(),
    )?;
    let mut cases = Vec::new();
    for i in &eligible {
        let mut ids = Vec::new();
        for (j, v) in variants.iter().enumerate() {
            let arm = driver.arm(i, v, "interaction", j)?;
            ids.push(driver.receipt(&arm, v));
        }
        let f = &i.case.frozen;
        cases.push(CasePlan {
            identity: f.case_identity(),
            lineage: i.lineage.clone(),
            workflow: i.workflow.clone(),
            critical: i.critical,
            snapshot: f.identity().to_owned().try_into().map_err(unavailable)?,
            fixture: f.fixture_digest(),
            check: i.case.check.clone(),
            measurement: f.measurement_digest(&i.case.check),
            runs: ids.try_into().map_err(|_| StorageError::ScopeDenied)?,
        });
    }
    let plan = json!({
        "parent": request.run, "experiment": experiment, "diagnostic": request.diagnostic,
        "project": request.project, "owner": parent.owner, "suite": request.suite,
        "revision": request.revision, "content": suite, "measurement": measurement,
        "scope": winner.scope, "parentScope": parent.scope, "baseline": parent.baseline.revision,
        "candidate": winner.revision, "treatment": hash(winner)?, "routes": routes.as_ref(),
        "buildPair": build_pair,
        "baseFunding": base_campaign.contract.funding, "adapterFunding": adapter_campaign.contract.funding,
        "maxCalls": max_calls, "minutes": req.minutes, "providerSeed": null, "repetition": 1,
        "maxTurns": MAX_TURNS, "settings": settings, "cases": cases, "limits": req.limits
    });
    // Bound the final report before spending a split. It retains the full
    // case bindings, four observations per case and five contrasts per workflow.
    let workflow_count = cases
        .iter()
        .map(|c| c.workflow.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    if serde_json::to_vec(&plan)
        .map_err(|_| StorageError::ScopeDenied)?
        .len()
        .saturating_add(cases.len() * 6000 + (workflow_count + 1) * 4096)
        > MAX_EVAL_REPORT_BYTES
    {
        return Err(unavailable(
            "The frozen comparison exceeds retained evidence capacity",
        ));
    }
    let binding = hash(&plan)?;
    let (actor, project, run, guard, registration, parent_id) = (
        owner.clone(),
        request.project.clone(),
        experiment.clone(),
        routes.clone(),
        binding.clone(),
        request.run.clone(),
    );
    let reserved = cases
        .iter()
        .map(|c| (c.lineage.clone(), c.identity.clone(), c.runs.to_vec()))
        .collect::<Vec<_>>();
    let manifest = hash(cases.iter().map(|c| &c.lineage).collect::<Vec<_>>())?;
    let minutes = req.minutes;
    let (bf, af) = (
        base_campaign.contract.funding.clone(),
        adapter_campaign.contract.funding.clone(),
    );
    let (deadline, previous) = store::write(&w.store, WriteOptions::command(), move |tx| {
        scope::authorize_tx(tx, &actor)?;
        scope::project_tx(tx, &actor, &project)?;
        guard.check(tx)?;
        bf.validate(tx, &actor)?;
        af.validate(tx, &actor)?;
        if let Some(previous) = tx.evals().eval_evidence(&project, &run, PLAN)? {
            if previous != plan {
                return Err(unavailable(
                    "This campaign already froze a different adapter comparison",
                ));
            }
        } else {
            let keys = sealed_keys
                .iter()
                .flat_map(|(_, keys)| keys.iter().cloned())
                .collect::<BTreeSet<_>>();
            let exclusions = qualified::adapter_comparison_exclusions(tx, &guard.record)?;
            for (identity, lineage) in exclusions {
                if keys.contains(&format!("case/{}", identity.as_str()))
                    || keys.contains(&format!("lineage/{}", lineage.as_str()))
                    || keys.contains(&format!(
                        "lineage/{}",
                        hash(("task-lineage-v1", lineage))?.as_str()
                    ))
                {
                    return Err(unavailable(
                        "The adapter qualification used this sealed case or lineage",
                    ));
                }
            }
            check_dataset_lineages(tx, &keys)?;
            training::register_splits(tx, &project, &run, &sealed_keys)?;
            rsi::reserve_cases(
                tx,
                &project,
                &run,
                &manifest,
                &registration,
                "interaction",
                &reserved,
                &[],
            )?;
            put(tx, &project, &run, PLAN, plan)?;
            let end = tx
                .now_ms()
                .checked_add(i64::from(minutes) * 60_000)
                .ok_or(StorageError::ScopeDenied)?;
            put(tx, &project, &run, DEADLINE, json!(end))?;
        }
        let end = tx
            .evals()
            .eval_evidence(&project, &run, DEADLINE)?
            .and_then(|v| v.as_i64())
            .ok_or(StorageError::ScopeDenied)?;
        Ok((end, latest(tx.evals(), &project, &parent_id)?))
    })
    .await?;
    if let Some(report) = previous {
        return Ok(report);
    }
    base_campaign.deadline = deadline;
    adapter_campaign.deadline = deadline;
    let base_driver = trial_driver(
        w,
        &owner,
        &base_campaign,
        &materials,
        &cancel,
        routes.clone(),
    )?;
    let adapter_driver = trial_driver(
        w,
        &owner,
        &adapter_campaign,
        &materials,
        &cancel,
        routes.clone(),
    )?;
    let mut evaluated = Vec::new();
    let mut economics = Vec::new();
    let mut model_controls: [Option<Digest>; 2] = [None, None];
    let mut attempts = BTreeSet::new();
    let mut effort = None;
    for (case, i) in cases.iter().zip(eligible) {
        let mut arms = Vec::new();
        let mut arm_economics = Vec::new();
        let mut instructions: [Option<Digest>; 2] = [None, None];
        let mut read_only = None;
        for (j, v) in variants.iter().enumerate() {
            let adapted = usize::from(j >= 2);
            let driver = if adapted == 0 {
                &base_driver
            } else {
                &adapter_driver
            };
            let model = &driver.campaign.contract.request.model;
            let fence = routes.clone();
            let remaining = store::write(&w.store, WriteOptions::observed(), move |tx| {
                fence.check(tx)?;
                Ok(deadline.saturating_sub(tx.now_ms()))
            })
            .await?;
            if remaining <= 0 || cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            let receipt = tokio::time::timeout(
                std::time::Duration::from_millis(remaining as u64),
                Box::pin(driver.execute(i, v, "interaction", j)),
            )
            .await
            .map_err(|_| {
                cancel.cancel();
                unavailable("The comparison reached its frozen time limit")
            })??;
            let cfg = &receipt.configuration;
            let subject_matches = match &build_pair {
                Some(builds) => builds.matches(&receipt, j),
                None => {
                    receipt.subject_field == SubjectField::Instructions
                        && receipt.build.is_none()
                        && json!(receipt.verified_subject) == json!(parent.request.subject)
                }
            };
            if receipt.id != case.runs[j]
                || !receipt.isolation_verified
                || receipt.repetition != 1
                || receipt.snapshot != case.snapshot
                || receipt.fixture != case.fixture
                || receipt.measurement != case.measurement
                || receipt.check_id != case.check
                || receipt.measurement_binding.as_ref() != Some(&measurement)
                || receipt.subject != parent.baseline.id
                || !subject_matches
                || cfg.requested_model != *model
                || cfg.effective_models != [model.clone()]
                || cfg.temperature.is_some()
                || *read_only.get_or_insert(cfg.read_only) != cfg.read_only
                || cfg.max_output_tokens != req.max_tokens
                || cfg.max_turns != MAX_TURNS
                || receipt.settings.tools != settings.tools
                || receipt.settings.environment != settings.environment
                || receipt.settings.budgets != settings.budgets
                || receipt.settings.other != settings.other
                || (adapted == 0 && receipt.settings.models != settings.models)
                || model_controls[adapted].get_or_insert_with(|| receipt.settings.models.clone())
                    != &receipt.settings.models
                || instructions[j % 2].get_or_insert_with(|| cfg.instructions_digest.clone())
                    != &cfg.instructions_digest
            {
                return Err(unavailable(
                    "A comparison arm differs from its frozen model, harness or controls",
                ));
            }
            let (producer, registration, resource) = (
                parent.producer.clone(),
                binding.clone(),
                req.limits.resource,
            );
            let (observation, physical, breakdown) = store::read(&w.store, move |read| {
                if read
                    .evals()
                    .eval_evidence(&receipt.project, &receipt.id, "trial/start-v1")?
                    != Some(json!({"registration":registration}))
                    || read.evals().eval_evidence(
                        &receipt.project,
                        &receipt.id,
                        "trial/producer-v1",
                    )? != Some(json!(producer))
                {
                    return Err(StorageError::ScopeDenied);
                }
                for step in &receipt.steps {
                    devworks_core::services::evals::trial::load_step(
                        read.evals(),
                        &receipt.project,
                        &receipt.id,
                        step,
                    )?
                    .and_then(|s| s.inference)
                    .ok_or(StorageError::ScopeDenied)?;
                }
                let (observation, usage) =
                    rsi::observation_with_economics(read, &receipt, resource)?;
                let physical = usage["attempts"]
                    .as_array()
                    .ok_or_else(|| unavailable("Physical attempt accounting is unavailable"))?
                    .iter()
                    .map(|attempt| {
                        let id: Id = serde_json::from_value(attempt["attemptId"].clone())
                            .map_err(|_| StorageError::ScopeDenied)?;
                        let row = read
                            .usage()
                            .inference_attempt(&id)?
                            .ok_or(StorageError::ScopeDenied)?;
                        if row.catalog_model_id != receipt.configuration.requested_model {
                            return Err(StorageError::ScopeDenied);
                        }
                        let AttemptSelection::NativeGeneration {
                            effective_effort, ..
                        } = accounting::snapshot(&row)?.selection
                        else {
                            return Err(StorageError::ScopeDenied);
                        };
                        Ok((id, effective_effort))
                    })
                    .collect::<Result<Vec<_>, StorageError>>()?;
                let breakdown = json!({
                    "receipt": receipt.id,
                    "totals": usage["totals"],
                    "economics": usage["economics"],
                    "attributionComplete": usage["attributionComplete"],
                    "contextRefetches": usage["contextRefetches"],
                    "gaps": usage["gaps"],
                });
                Ok((observation, physical, breakdown))
            })
            .await?;
            if physical.is_empty()
                || physical.into_iter().any(|(id, observed)| {
                    effort.get_or_insert_with(|| observed.clone()) != &observed
                        || !attempts.insert(id.as_str().to_owned())
                })
            {
                return Err(unavailable(
                    "A physical attempt is missing, duplicated or used different effort",
                ));
            }
            arms.push(observation);
            arm_economics.push(breakdown);
        }
        economics.push(json!({"case": case.identity, "arms": arm_economics}));
        evaluated.push(factorial::Case {
            identity: case.identity.clone(),
            lineage: case.lineage.clone(),
            workflow: case.workflow.clone(),
            critical: case.critical,
            arms: arms.try_into().map_err(|_| StorageError::ScopeDenied)?,
        });
    }
    let mut report = factorial::assess_adapter(&evaluated, &req.limits, request.diagnostic)?;
    report["run"] = json!(request.run);
    report["experiment"] = json!(experiment);
    report["registration"] = json!(binding);
    report["routes"] = json!(routes.as_ref());
    report["diagnostic"] = json!(request.diagnostic);
    report["scope"] = json!({"parent":parent.scope,"candidate":winner.scope,"suite":request.suite,"revision":request.revision});
    report["conditions"] = json!([
        {"harness":original.revision,"model":routes.base},
        {"harness":winner.revision,"model":routes.base},
        {"harness":original.revision,"model":routes.adapter},
        {"harness":winner.revision,"model":routes.adapter}
    ]);
    report["receiptCases"] = json!(cases);
    report["economics"] = json!(economics);
    let p = request.project;
    let run = request.run;
    store::write(&w.store, WriteOptions::command(), move |tx| {
        scope::authorize_tx(tx, &owner)?;
        scope::project_tx(tx, &owner, &p)?;
        routes.check(tx)?;
        base_campaign.contract.funding.validate(tx, &owner)?;
        adapter_campaign.contract.funding.validate(tx, &owner)?;
        if cancel.is_cancelled() || tx.now_ms() >= deadline {
            return Err(StorageError::Cancelled);
        }
        put(tx, &p, &run, REPORT, report.clone())?;
        Ok(report)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_build_proof_binds_both_model_conditions_without_an_instruction_subject() {
        let digest = "a".repeat(64);
        let build = |role: &str, name: &str| -> BuildEvidence {
            serde_json::from_value(json!({
                "role":role, "authorization":digest, "sourceCommit":"c".repeat(40),
                "artifact":{"artifactId":name,"versionId":"version","sha256":digest,
                    "byteLength":"1","mediaType":"application/octet-stream"},
                "workerProtocol":1
            }))
            .unwrap()
        };
        let pair = BuildPair {
            arms: [
                build("baseline", "installed"),
                build("candidate", "proposed"),
            ],
            preparation: "signed-owner-preparation".into(),
        };
        let settings = json!({"models":digest,"tools":digest,"budgets":digest,
            "environment":digest,"other":digest});
        let mut receipt: TrialReceipt = serde_json::from_value(json!({
            "id":"receipt","project":"project","owner":"human","repetition":1,
            "subject":"devworks-app","subjectField":"build",
            "proposalPreparation":pair.preparation,
            "subjectRevision":{"revision":"1","content":digest},
            "snapshot":digest,"fixture":digest,"settings":settings,
            "configuration":{"requestedModel":"model","effectiveModels":["model"],
                "instructionsDigest":digest,"maxOutputTokens":32,"maxTurns":64,
                "temperature":null,"readOnly":true,"gitVersion":"git","operatingSystem":"macos",
                "architecture":"aarch64"},
            "isolationVerified":true,"build":pair.arms[0],"checkId":"check",
            "measurement":digest,"detectionLimit":"fixture","steps":[]
        }))
        .unwrap();
        assert!(receipt.verified_subject.is_none());
        assert!(pair.matches(&receipt, 0));
        assert!(pair.matches(&receipt, 2));
        assert!(!pair.matches(&receipt, 1));
        receipt.build = Some(pair.arms[1].clone());
        assert!(pair.matches(&receipt, 1));
        assert!(pair.matches(&receipt, 3));
        receipt.proposal_preparation = Some("changed".into());
        assert!(!pair.matches(&receipt, 3));
    }
}
