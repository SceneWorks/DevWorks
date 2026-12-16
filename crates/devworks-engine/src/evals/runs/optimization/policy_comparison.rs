//! A single sealed comparison of planning, context delivery and guarded actions.
use super::*;
use devworks_core::{
    protocol::provider::{InferencePurpose, InferenceRequest, ModelSelection},
    services::evals::{
        applicability::RouteBinding, comparison::factorial, task_qualification::TrialOutcome,
    },
};

const PLAN: &str = "optimization/policy-comparison-plan-v1";
const REPORT: &str = "optimization/policy-comparison-report-v1";
const DEADLINE: &str = "optimization/policy-comparison-deadline-v1";
const AUTHORITY: &str = "optimization/policy-comparison-authority-v1";
const TICKET: &str = "optimization/policy-comparison-estimate-v1";
const ESTIMATE_KIND: &str = "policy-comparison-estimate";
const PHASE: &str = "policy-comparison";
const ARMS: [&str; 5] = ["A", "B", "C", "D", "E"];
const WORKFLOWS: [&str; 7] = [
    "implementation",
    "debugging",
    "review",
    "planning",
    "delivery",
    "dreaming",
    "recovery",
];

pub(super) fn experiment(project: &ProjectId, parent: &Id) -> Result<Id, StorageError> {
    identity(PHASE, &json!([project, parent]))
}

pub(super) enum Action {
    Estimate,
    Start(Digest),
    Resume,
}

pub(super) async fn frozen_request(
    w: &Worker,
    ctx: &InvocationContext,
    project: &ProjectId,
    run: &Id,
) -> Result<PolicyComparisonRequest, StorageError> {
    let (owner, project, run) = (ctx.clone(), project.clone(), run.clone());
    store::read(&w.store, move |read| {
        scope::authorize(read, &owner)?;
        scope::project(read, &owner, &project)?;
        let plan = read
            .evals()
            .eval_evidence(&project, &run, PLAN)?
            .ok_or_else(|| unavailable("There is no frozen policy comparison to resume"))?;
        if plan["owner"] != json!(owner.principal()) {
            return Err(StorageError::ScopeDenied);
        }
        decode(plan["request"].clone())
    })
    .await
}

#[derive(Serialize, Deserialize)]
struct AttemptAuthority {
    plan: Digest,
    project: ProjectId,
    run: Id,
    owner: ActorId,
    producer: Digest,
    policy_revision: Revision,
    route: RouteBinding,
}

/// Issued atomically with the sealed plan and reservation. An evaluation session
/// alone cannot obtain unadorned material for this experiment.
pub(crate) fn authorized_attempt(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
    run: &Id,
    request: &InferenceRequest,
    attempt: &StoredInferenceAttempt,
) -> Result<bool, StorageError> {
    let Some(record) = read.evals().eval_evidence(project, run, AUTHORITY)? else {
        return Ok(false);
    };
    let authority: AttemptAuthority = decode(record)?;
    scope::authorize(read, ctx)?;
    scope::project(read, ctx, project)?;
    if authority.project != *project
        || authority.run != *run
        || authority.owner != *ctx.principal()
        || read.running_image().as_ref() != Some(&authority.producer)
        || &authority.policy_revision != ctx.policy_revision()
        || request.authority_revision != authority.policy_revision
        || !matches!(request.purpose, InferencePurpose::Conversation)
        || !matches!(&request.options.selection, ModelSelection::Model { model_id } if model_id == &authority.route.model)
        || ctx.invocation_id() != run
        || ctx.assignment_id().is_some()
        || attempt.project_id.as_ref() != Some(project)
        || attempt.session_id.as_ref() != ctx.session_id()
        || attempt.actor_id != authority.owner
        || attempt.request_id != request.request_id
        || attempt.catalog_model_id != authority.route.model
        || attempt.connection_id != authority.route.connection
        || !funding::trial_custody_claimed(read.evals(), project, run, &attempt.attempt_id)?
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(true)
}

pub(super) fn latest(
    db: &dyn EvalRead,
    project: &ProjectId,
    parent: &Id,
) -> Result<(Option<Value>, Option<Value>), StorageError> {
    let run = experiment(project, parent)?;
    let mut summary = db
        .eval_evidence(project, &run, PLAN)?
        .map(|p| p["summary"].clone());
    if let Some(summary) = &mut summary {
        summary["deadlineMs"] = json!(db.eval_evidence(project, &run, DEADLINE)?);
    }
    Ok((db.eval_evidence(project, parent, REPORT)?, summary))
}

fn planner(state: &Snapshot) -> Result<(&Variant, &TrialSettings, bool, bool), StorageError> {
    let is_text = |v: &Variant| v.policy.unchanged() && v.replacement.is_some();
    if state.cancelled || state.status() == "running" || state.campaign.contract.build.is_some() {
        return Err(unavailable("A terminal isolated text campaign is required"));
    }
    if let Some((v, settings)) = state.steps.iter().find_map(|step| match step {
        Step::Selection { winner, scores, .. } if is_text(winner) => {
            Some((winner.as_ref(), &scores.first()?.settings))
        }
        _ => None,
    }) {
        return Ok((
            v,
            settings,
            state.status() != "qualified" || v.scope.is_none(),
            true,
        ));
    }
    state
        .training()
        .find_map(|history| {
            Some((
                history.alternatives.iter().find(|v| is_text(v))?,
                &history.scores.first()?.settings,
                true,
                false,
            ))
        })
        .ok_or_else(|| unavailable("No preregistered text alternative is available"))
}

fn variants(
    parent: &Contract,
    planner: &Variant,
    context: devworks_core::providers::context_policy::ContextPolicy,
) -> Result<[Variant; 5], StorageError> {
    let original = parent.original();
    let treatment = |base: &Variant, policy: Policy| {
        let revision = parent
            .baseline
            .treatment(base.replacement.as_deref(), policy)?;
        Ok::<_, StorageError>(Variant {
            revision,
            policy,
            ..base.clone()
        })
    };
    Ok([
        original.clone(),
        planner.clone(),
        treatment(
            planner,
            Policy {
                context,
                guarded: false,
            },
        )?,
        treatment(
            planner,
            Policy {
                context,
                guarded: true,
            },
        )?,
        treatment(
            &original,
            Policy {
                guarded: true,
                ..Policy::default()
            },
        )?,
    ])
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CasePlan {
    identity: Digest,
    lineage: Digest,
    workflow: Id,
    critical: bool,
    planner_eligible: bool,
    snapshot: Digest,
    fixture: Digest,
    measurement: Digest,
    check: Id,
    runs: [Id; 5],
}

fn effective(arms: &[Variant; 5], index: usize, eligible: bool) -> &Variant {
    if !eligible && matches!(index, 1..=3) {
        &arms[0]
    } else {
        &arms[index]
    }
}

pub(super) async fn compare(
    w: &Worker,
    ctx: &InvocationContext,
    request: PolicyComparisonRequest,
    action: Action,
    cancel: Cancellation,
) -> Result<Value, StorageError> {
    let state = load(w, ctx, &request.project, Some(&request.run))
        .await?
        .ok_or(StorageError::ScopeDenied)?;
    let parent = &state.campaign.contract;
    let run = experiment(&request.project, &request.run)?;
    let owner = context(w, ctx, &run, &request.project);
    let previous = {
        let (owner, project, run, parent) = (
            owner.clone(),
            request.project.clone(),
            run.clone(),
            request.run.clone(),
        );
        store::read(&w.store, move |read| {
            scope::authorize(read, &owner)?;
            scope::project(read, &owner, &project)?;
            Ok((
                read.evals().eval_evidence(&project, &run, PLAN)?,
                read.evals().eval_evidence(&project, &parent, REPORT)?,
                read.evals().eval_evidence(&project, &run, TICKET)?,
            ))
        })
        .await?
    };
    if let (Some(plan), existing, used_ticket) = previous {
        if plan["request"] != json!(request) {
            return Err(unavailable(
                "This campaign already froze a different policy comparison",
            ));
        }
        match action {
            Action::Resume => {
                if let Some(report) = existing {
                    return Ok(report);
                }
            }
            Action::Start(estimate) if used_ticket == Some(json!(estimate)) => {
                return existing.ok_or_else(|| unavailable("Resume the frozen comparison"));
            }
            _ => return Err(unavailable("Resume the frozen comparison")),
        }
    }

    let (planner, settings, diagnostic, selected) = planner(&state)?;
    if request.suite == parent.request.suite {
        return Err(unavailable("Select a fresh independent suite"));
    }
    if request.limit_micro_usd < 0 || request.limit_micro_usd > parent.request.limit_micro_usd {
        return Err(unavailable(
            "Comparison spending must be within the parent campaign ceiling",
        ));
    }
    if request.context.version != 1 || request.context == Default::default() {
        return Err(unavailable(
            "Select at least one supported context strategy",
        ));
    }
    let (original, suite, measurement, baseline, build) =
        w.materials(&owner, &parent.request).await?;
    if suite != parent.suite
        || measurement != parent.measurement
        || build.is_some()
        || json!(baseline) != json!(parent.baseline)
    {
        return Err(unavailable("The parent campaign controls changed"));
    }
    let mut req = parent.request.clone();
    req.suite = request.suite.clone();
    req.revision = request.revision.clone();
    req.limit_micro_usd = request.limit_micro_usd;
    let (materials, suite, measurement, baseline, build) = w.materials(&owner, &req).await?;
    if build.is_some() || json!(baseline) != json!(parent.baseline) {
        return Err(StorageError::ScopeDenied);
    }
    let sealed: Vec<_> = materials
        .inputs
        .iter()
        .filter(|i| i.split == Split::Sealed)
        .collect();
    let workflows: BTreeSet<_> = sealed.iter().map(|i| i.workflow.as_str()).collect();
    if WORKFLOWS
        .iter()
        .any(|workflow| !workflows.contains(workflow))
    {
        return Err(unavailable(
            "Use sealed cases for implementation, debugging, review, planning, delivery, Dreaming and recovery",
        ));
    }
    let treatment_scope = planner.scope.as_ref().filter(|_| selected);
    if treatment_scope.is_some_and(|scope| {
        scope.groups.iter().any(|group| {
            sealed
                .iter()
                .filter(|i| applicability::context(i, parent).as_ref() == Some(group))
                .count()
                < req.limits.min_pairs
        })
    }) {
        return Err(unavailable(
            "The sealed suite does not cover the frozen applicability scope",
        ));
    }
    let mut parent_cases = BTreeSet::new();
    for i in &original.inputs {
        parent_cases.extend(training::keys(i)?.into_iter().take(3));
    }
    let sealed_keys: Vec<_> = sealed
        .iter()
        .map(|i| training::keys(i).map(|keys| (false, keys)))
        .collect::<Result<_, _>>()?;
    if sealed_keys
        .iter()
        .any(|(_, keys)| keys.iter().any(|key| parent_cases.contains(key)))
    {
        return Err(unavailable("The sealed cases overlap the parent campaign"));
    }
    let max_calls = u32::try_from(sealed.len())
        .ok()
        .and_then(|n| n.checked_mul(ARMS.len() as u32 * u32::from(MAX_TURNS)))
        .ok_or(StorageError::ScopeDenied)?;
    let funding = funding::quote(w, &owner, req.suite_request(), max_calls).await?;
    let route = funding.route_binding();
    if json!(route) != json!(parent.funding.route_binding()) {
        return Err(unavailable("The parent campaign route changed"));
    }
    let route_kind = {
        let route = route.clone();
        store::read(&w.store, move |read| {
            let connection = read
                .router()
                .connection(&route.connection)?
                .ok_or(StorageError::ScopeDenied)?;
            let model = read
                .router()
                .route_model(&route.model)?
                .ok_or(StorageError::ScopeDenied)?;
            Ok(
                if connection.local_free || model.endpoint_profile == "EmbeddedLocal" {
                    "local"
                } else {
                    "hosted"
                },
            )
        })
        .await?
    };
    let mut summary = json!({
        "suite":request.suite,"revision":request.revision,"context":request.context,
        "model":req.model,"routeKind":route_kind,"maxCalls":max_calls,"limitMicroUsd":req.limit_micro_usd,
        "estimatedMicroUsd":funding.estimated_micro_usd(),"minutes":req.minutes,
        "workflowAttestation":"fixtureDeclared",
    });
    let mut campaign = Campaign {
        run: run.clone(),
        deadline: 0,
        contract: Contract {
            request: req.clone(),
            funding,
            measurement: measurement.clone(),
            suite: suite.clone(),
            max_calls,
            ..parent.clone()
        },
    };
    let arms = variants(parent, planner, request.context)?;
    let native = w
        .live
        .get()
        .ok_or(StorageError::ViewUnavailable)?
        .trials
        .clone();
    let driver = drive::Driver {
        worker: w,
        ctx: &owner,
        campaign: &campaign,
        materials: &materials,
        cancel: &cancel,
        trials: native.clone(),
    };
    let mut cases = Vec::new();
    for i in &sealed {
        let planner_eligible =
            treatment_scope.is_none_or(|s| applicability::eligible(s, i, parent, false));
        let mut ids = Vec::new();
        for index in 0..ARMS.len() {
            let variant = effective(&arms, index, planner_eligible);
            ids.push(driver.receipt(&driver.arm(i, variant, PHASE, index)?, variant));
        }
        let frozen = &i.case.frozen;
        cases.push(CasePlan {
            identity: frozen.case_identity(),
            lineage: i.lineage.clone(),
            workflow: i.workflow.clone(),
            critical: i.critical,
            planner_eligible,
            snapshot: frozen
                .identity()
                .to_owned()
                .try_into()
                .map_err(unavailable)?,
            fixture: frozen.fixture_digest(),
            check: i.case.check.clone(),
            measurement: frozen.measurement_digest(&i.case.check),
            runs: ids.try_into().map_err(|_| StorageError::ScopeDenied)?,
        });
    }
    let conditions = arms
        .iter()
        .zip(ARMS)
        .map(|(v, arm)| json!({"arm":arm,"harness":v.revision,"policy":v.policy,"model":req.model}))
        .collect::<Vec<_>>();
    let plan = json!({
        "request":request,"parent":request.run,"experiment":run,"owner":parent.owner,
        "content":suite,"measurement":measurement,"producer":parent.producer,"summary":summary,
        "parentScope":parent.scope,"plannerScope":treatment_scope,"planner":hash(planner)?,
        "diagnostic":diagnostic,"conditions":conditions,"funding":campaign.contract.funding,
        "settings":settings,"limits":req.limits,"providerSeed":null,"seedMatched":false,
        "workflowAttestation":"fixtureDeclared",
        "repetition":1,"maxTurns":MAX_TURNS,
        "cases":cases,
    });
    if plan
        .to_string()
        .len()
        .saturating_add(cases.len() * 12_000 + (workflows.len() + 1) * 4096)
        > MAX_EVAL_REPORT_BYTES
    {
        return Err(unavailable(
            "The sealed comparison exceeds retained evidence capacity",
        ));
    }
    let binding = hash(&plan)?;
    if matches!(action, Action::Estimate) {
        summary["estimate"] = json!(
            issue_ticket(w, &owner, &request.project, binding, ESTIMATE_KIND, TICKET,).await?
        );
        return Ok(summary);
    }
    campaign.deadline = freeze(
        w,
        &owner,
        &campaign,
        plan,
        &cases,
        sealed_keys,
        &binding,
        &cancel,
        action,
    )
    .await?;
    let driver = drive::Driver {
        worker: w,
        ctx: &owner,
        campaign: &campaign,
        materials: &materials,
        cancel: &cancel,
        trials: native.with_suite_custody(funding::comparison_custody(&owner, &campaign, &cancel)),
    };

    let mut evaluated = Vec::new();
    let mut costs = Vec::new();
    let mut attempts = std::collections::HashSet::new();
    for (case, input) in cases.iter().zip(sealed) {
        let mut observations = Vec::new();
        let mut economics = Vec::new();
        let mut controls = None;
        let mut instructions = [None, None];
        for index in 0..ARMS.len() {
            let remaining = campaign
                .deadline
                .saturating_sub(clock(w, &owner, &campaign).await?);
            if remaining <= 0 || cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            let variant = effective(&arms, index, case.planner_eligible);
            let receipt = tokio::time::timeout(
                std::time::Duration::from_millis(remaining as u64),
                Box::pin(driver.execute(input, variant, PHASE, index)),
            )
            .await
            .map_err(|_| {
                cancel.cancel();
                unavailable("The comparison reached its frozen time limit")
            })??;
            case.check(&receipt, index, &campaign.contract, settings)?;
            let cfg = &receipt.configuration;
            let text = usize::from(case.planner_eligible && matches!(index, 1..=3));
            if instructions[text].get_or_insert_with(|| cfg.instructions_digest.clone())
                != &cfg.instructions_digest
            {
                return Err(unavailable(
                    "Matched arms used different procedure instructions",
                ));
            }
            let matched = (
                cfg.read_only,
                cfg.operating_system.clone(),
                cfg.architecture.clone(),
            );
            if controls.get_or_insert_with(|| matched.clone()) != &matched {
                return Err(unavailable(
                    "The isolated execution environment changed between arms",
                ));
            }
            let (observation, cost, physical) = evidence(w, receipt, &binding, &campaign).await?;
            if physical.into_iter().any(|id| !attempts.insert(id)) {
                return Err(unavailable(
                    "A physical attempt occurs in more than one trial arm",
                ));
            }
            observations.push(observation);
            economics.push(cost);
        }
        costs.push(json!({"identity":case.identity,"workflow":case.workflow,"arms":economics}));
        evaluated.push(factorial::Case {
            identity: case.identity.clone(),
            lineage: case.lineage.clone(),
            workflow: case.workflow.clone(),
            critical: case.critical,
            arms: observations
                .try_into()
                .map_err(|_| StorageError::ScopeDenied)?,
        });
    }

    let mut report = factorial::assess_policies(&evaluated, &req.limits, diagnostic)?;
    let parent_usage = funding::usage(w, &context(w, ctx, &request.run, &request.project)).await?;
    let comparison_usage = funding::usage(w, &owner).await?;
    report["run"] = json!(request.run);
    report["experiment"] = json!(run);
    report["registration"] = json!(binding);
    report["routeKind"] = json!(route_kind);
    report["execution"] = json!("isolatedNativeTrials");
    report["workflowAttestation"] = json!("fixtureDeclared");
    report["providerSeed"] = Value::Null;
    report["seedMatched"] = json!(false);
    report["seedCoverage"] = json!(
        "Native provider sampling does not expose an RNG seed. Fixture snapshots and repetition are matched."
    );
    report["route"] = json!(route);
    report["conditions"] = json!(conditions);
    report["receiptCases"] = json!(cases);
    report["scope"] = json!({"parent":parent.scope,"planner":treatment_scope,"suite":req.suite,"revision":req.revision});
    report["economics"] = json!({
        "cases":costs, "parentCampaign":parent_usage, "comparisonCampaign":comparison_usage,
        "attributedAttempts":attempts.len(),
        "allAttemptsAttributed":usize::try_from(comparison_usage.totals.attempts.get()).ok() == Some(attempts.len()),
        "arms":arm_economics(&evaluated, &costs),
        "breakEven":break_even(parent, &parent_usage, &comparison_usage, &evaluated, &costs, &report),
    });
    let project = request.project;
    let parent_id = request.run;
    store::write(&w.store, WriteOptions::command(), move |tx| {
        guard(tx, &owner, &project)?;
        check_control(tx, &owner, &campaign)?;
        if cancel.is_cancelled() || tx.now_ms() >= campaign.deadline {
            return Err(StorageError::Cancelled);
        }
        put(tx, &project, &parent_id, REPORT, report.clone())?;
        Ok(report)
    })
    .await
}

impl CasePlan {
    fn check(
        &self,
        r: &TrialReceipt,
        index: usize,
        c: &Contract,
        settings: &TrialSettings,
    ) -> Result<(), StorageError> {
        let cfg = &r.configuration;
        let unavailable_before_model = cfg.effective_models.is_empty()
            && r.passed.is_none()
            && matches!(
                r.outcome.as_ref(),
                Some(TrialOutcome::Cancelled { .. } | TrialOutcome::InfrastructureFailure { .. })
            );
        let environment_unmeasured = unavailable_before_model && cfg.git_version.is_none();
        if r.id != self.runs[index]
            || !(r.isolation_verified || environment_unmeasured)
            || r.repetition != 1
            || r.snapshot != self.snapshot
            || r.fixture != self.fixture
            || r.measurement != self.measurement
            || r.check_id != self.check
            || r.measurement_binding.as_ref() != Some(&c.measurement)
            || r.subject != c.baseline.id
            || json!(r.verified_subject) != json!(c.request.subject)
            || cfg.requested_model != c.request.model
            || (!unavailable_before_model
                && cfg.effective_models.as_slice() != std::slice::from_ref(&c.request.model))
            || cfg.max_turns != MAX_TURNS
            || cfg.max_output_tokens != c.request.max_tokens
            || cfg.temperature.is_some()
            || (!unavailable_before_model && r.settings.models != settings.models)
            || (!environment_unmeasured && r.settings.environment != settings.environment)
            || r.settings.tools != settings.tools
            || r.settings.budgets != settings.budgets
            || r.settings.other != settings.other
        {
            return Err(unavailable(
                "A comparison arm differs from its frozen controls",
            ));
        }
        Ok(())
    }
}

fn check_control(
    tx: &mut dyn WriteTransaction,
    owner: &InvocationContext,
    c: &Campaign,
) -> Result<(), StorageError> {
    c.contract.funding.validate(tx, owner)?;
    if tx.running_image().as_ref() != Some(&c.contract.producer) {
        return Err(unavailable("The installed application changed"));
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "The sealed registration binds its exact cases and custody"
)]
async fn freeze(
    w: &Worker,
    owner: &InvocationContext,
    campaign: &Campaign,
    plan: Value,
    cases: &[CasePlan],
    keys: Vec<(bool, Vec<String>)>,
    binding: &Digest,
    cancel: &Cancellation,
    action: Action,
) -> Result<i64, StorageError> {
    let reserved = cases
        .iter()
        .map(|c| (c.lineage.clone(), c.identity.clone(), c.runs.to_vec()))
        .collect::<Vec<_>>();
    let manifest = hash(cases.iter().map(|c| &c.lineage).collect::<Vec<_>>())?;
    let (owner, campaign, binding) = (owner.clone(), campaign.clone(), binding.clone());
    let cancel = cancel.clone();
    store::write(&w.store, WriteOptions::command(), move |tx| {
        let project = &campaign.contract.request.project;
        let run = &campaign.run;
        guard(tx, &owner, project)?;
        check_control(tx, &owner, &campaign)?;
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if let Some(previous) = tx.evals().eval_evidence(project, run, PLAN)? {
            if !matches!(action, Action::Resume) || previous != plan {
                return Err(unavailable("The frozen policy comparison controls changed"));
            }
        } else {
            let Action::Start(estimate) = action else {
                return Err(unavailable(
                    "There is no frozen policy comparison to resume",
                ));
            };
            let ticket = identity(ESTIMATE_KIND, &json!(estimate))?;
            if tx.evals().eval_evidence(project, &ticket, TICKET)? != Some(json!(binding)) {
                return Err(unavailable(
                    "The comparison estimate changed. Review the current quote.",
                ));
            }
            let sealed = keys
                .iter()
                .flat_map(|(_, keys)| keys.iter().cloned())
                .collect();
            interaction::check_dataset_lineages(tx, &sealed)?;
            training::register_splits(tx, project, run, &keys)?;
            rsi::reserve_cases(tx, project, run, &manifest, &binding, PHASE, &reserved, &[])?;
            put(tx, project, run, PLAN, plan)?;
            put(tx, project, run, TICKET, json!(estimate))?;
            let authority = AttemptAuthority {
                plan: binding.clone(),
                project: project.clone(),
                run: run.clone(),
                owner: owner.principal().clone(),
                producer: campaign.contract.producer.clone(),
                policy_revision: owner.policy_revision().clone(),
                route: campaign.contract.funding.route_binding(),
            };
            put(tx, project, run, AUTHORITY, json!(authority))?;
            let deadline = tx
                .now_ms()
                .checked_add(i64::from(campaign.contract.request.minutes) * 60_000)
                .ok_or(StorageError::ScopeDenied)?;
            put(tx, project, run, DEADLINE, json!(deadline))?;
        }
        tx.evals()
            .eval_evidence(project, run, DEADLINE)?
            .and_then(|v| v.as_i64())
            .ok_or(StorageError::ScopeDenied)
    })
    .await
}

async fn evidence(
    w: &Worker,
    receipt: TrialReceipt,
    binding: &Digest,
    campaign: &Campaign,
) -> Result<(rsi::Observation, Value, Vec<Id>), StorageError> {
    let (binding, producer, resource) = (
        binding.clone(),
        campaign.contract.producer.clone(),
        campaign.contract.request.limits.resource,
    );
    store::read(&w.store, move |read| {
        if read
            .evals()
            .eval_evidence(&receipt.project, &receipt.id, "trial/start-v1")?
            != Some(json!({"registration":binding}))
            || read
                .evals()
                .eval_evidence(&receipt.project, &receipt.id, "trial/producer-v1")?
                != Some(json!(producer))
        {
            return Err(StorageError::ScopeDenied);
        }
        let (observation, mut economics, attempts) =
            rsi::policy_evidence(read, &receipt, resource)?;
        economics["outcome"] = json!(receipt.outcome);
        Ok((observation, economics, attempts))
    })
    .await
}

fn arm_economics(cases: &[factorial::Case<5>], costs: &[Value]) -> Vec<Value> {
    ARMS.iter()
        .enumerate()
        .map(|(index, arm)| {
            let rows = || costs.iter().map(|case| &case["arms"][index]);
            let sum = |section: &str, key: &str| {
                rows().try_fold(0i64, |total, row| {
                    (row["attributionComplete"] == true)
                        .then(|| total.checked_add(row[section][key].as_i64()?))
                        .flatten()
                })
            };
            let mut totals = json!({});
            for key in [
                "calls",
                "tools",
                "elapsedMs",
                "localInferenceMs",
                "inputTokens",
                "outputTokens",
                "cacheReadTokens",
                "cacheWriteTokens",
                "pricedCalls",
            ] {
                totals[key] = json!(sum("totals", key));
            }
            let bases = rows()
                .filter_map(|row| row["totals"]["priceBasis"].as_str())
                .collect::<BTreeSet<_>>();
            let basis = match bases.len() {
                0 => "Unknown",
                1 => bases.first().copied().unwrap_or("Unknown"),
                _ => "Mixed",
            };
            let comparable = basis != "Unknown" && basis != "Mixed";
            let priced = comparable
                .then(|| sum("totals", "pricedMicroUsd"))
                .flatten();
            totals["priceBasis"] = json!(basis);
            totals["pricedMicroUsd"] = json!(priced);
            let successes = cases
                .iter()
                .filter(|case| case.arms[index].passed == Some(true))
                .count();
            let measured = cases
                .iter()
                .filter(|case| case.arms[index].passed.is_some())
                .count();
            let per_success = priced
                .filter(|_| measured == cases.len() && successes > 0)
                .map(|total| total as f64 / successes as f64);
            json!({"arm":arm,"cases":cases.len(),"measuredOutcomes":measured,"successes":successes,
            "totals":totals,"costPerSuccessMicroUsd":per_success,
            "recoveryMicroUsd":comparable.then(|| sum("economics","recoveryMicroUsd")).flatten()})
        })
        .collect()
}

fn break_even(
    parent: &Contract,
    parent_usage: &funding::CampaignUsage,
    comparison_usage: &funding::CampaignUsage,
    outcomes: &[factorial::Case<5>],
    costs: &[Value],
    report: &Value,
) -> Value {
    let totals = [&parent_usage.totals, &comparison_usage.totals];
    let investment = totals.into_iter().try_fold(0i64, |cost, t| {
        if t.spent_micro_usd.get() != t.reported_micro_usd.get()
            || t.monetary_incomplete_attempts.get() != 0
            || t.unknown_tail_attempts.get() != 0
            || t.reserved_micro_usd.get() != 0
        {
            return None;
        }
        cost.checked_add(t.reported_micro_usd.get())
    });
    let mut result = json!({"investmentMicroUsd":investment,"observedTasks":parent.tasks,"windowMs":parent.window,"byContrast":{}});
    for (name, from, to) in factorial::POLICY_PAIRS {
        let compare = &report["contrasts"][name];
        let demonstrated = compare["conclusion"] == "demonstratedImprovement";
        let pairs: Option<Vec<_>> = costs
            .iter()
            .zip(outcomes)
            .map(|(case, outcome)| {
                let price = |i: usize| {
                    let arm = &case["arms"][i];
                    (arm["totals"]["priceBasis"] == "ReportedCharge")
                        .then(|| arm["totals"]["pricedMicroUsd"].as_i64())
                        .flatten()
                };
                let before = price(from)?;
                let after =
                    rsi::success_adjusted_cost(before, price(to)?, outcome.arms[to].passed?);
                Some((before, after))
            })
            .collect();
        let estimate =
            investment
                .zip(pairs)
                .filter(|_| demonstrated)
                .and_then(|(investment, pairs)| {
                    economics::break_even(
                        &pairs,
                        investment,
                        parent.tasks,
                        parent.window.unwrap_or_default(),
                    )
                });
        result["byContrast"][name] = match estimate {
            Some((tasks, days)) => json!({"tasks":tasks,"days":days}),
            None => json!({"tasks":null,"days":null}),
        };
    }
    result
}
