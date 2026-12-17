//! Host-owned confirmation of a frozen harness selection. Reserve the lineages and the
//! exact executions in a committed transaction before dispatching any sealed trial.
//! This module neither proposes revisions nor changes approval or adapter admission.
mod assess;
use super::{SubjectComparison, SubjectRevision, TrialSettings, digest, invalid, native};
use crate::ports::storage::{
    ApplicationStore, EvalEvidence, ReadOptions, StorageError, WriteOptions, WriteTransaction,
    read_snapshot, run_write,
};
use crate::protocol::{ActorId, Id, ProjectId, provider::Digest};
use crate::services::evals::{economics, sealed_comparison as sealed, trial};
pub(super) use assess::interval;
pub use assess::{CaseResult, Contrast, Interval, Observation, Path, Report};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

const PLAN: &str = "rsi/preregistration-v1";
const REPORT: &str = "rsi/confirmation-v1";
pub const SUITE_EXPOSURE: &str = "suite/case-exposure-v1";

/// A failed treatment earns no savings. Any extra cost still counts.
pub fn success_adjusted_cost<T: Ord>(baseline: T, treatment: T, passed: bool) -> T {
    if passed {
        treatment
    } else {
        baseline.max(treatment)
    }
}

pub fn task_lineage(name: &Id) -> Result<Digest, StorageError> {
    let digest = crate::fingerprint::canonical_digest(&json!(("task-lineage-v1", name)))
        .map_err(|_| invalid("invalid task lineage"))?;
    digest.try_into().map_err(invalid)
}

pub fn suite_case_lineage(path: &str) -> Result<Option<Digest>, StorageError> {
    let Some(path) = path.strip_suffix(".json") else {
        return Ok(None);
    };
    let parts: Vec<_> = path.split('/').collect();
    let name = match parts.as_slice() {
        ["cases", "train" | "validation" | "sealed", _, name]
        | ["cases", "train" | "validation" | "sealed", _, _, _, name] => name,
        _ => return Ok(None),
    };
    Id::new(*name).ok().as_ref().map(task_lineage).transpose()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Resource {
    Calls,
    Tokens,
    ElapsedMs,
    LocalInferenceMs,
    PricedMicroUsd,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    pub resource: Resource,
    /// Maximum per-task resource under either arm. Also bounds the uncertainty calculation.
    pub max_resource: u32,
    pub max_mean_increase: f64,
    pub min_saving: f64,
    pub min_quality_gain: f64,
    pub quality_noninferiority: f64,
    pub subgroup_noninferiority: f64,
    pub confidence: f64,
    pub min_pairs: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Case {
    pub identity: Digest,
    pub lineage: Digest,
    pub snapshot: Digest,
    pub fixture: Digest,
    pub measurement: Digest,
    pub check: Id,
    pub critical: bool,
    pub workflow: Id,
    /// Native repetition index, identical across arms.
    pub repetition: u16,
    /// Original baseline, current incumbent, selected candidate, in that order.
    pub runs: [Id; 3],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Plan {
    pub owner: ActorId,
    pub producer: Digest,
    pub model: Id,
    pub temperature: Option<f64>,
    pub max_output_tokens: u32,
    pub max_turns: u8,
    /// The native route currently exposes no provider RNG seed; a required seed refuses registration.
    pub required_provider_seed: Option<u64>,
    /// The campaign owner's training-frozen candidate, scope, and analysis chosen on validation.
    pub selection: Digest,
    pub scope: Digest,
    pub policy: Digest,
    pub training_lineages: Vec<Digest>,
    pub validation_lineages: Vec<Digest>,
    pub sealed_manifest: Digest,
    /// Baseline field is the incumbent. The original revision stays fixed across generations.
    pub subject: SubjectComparison,
    pub original: SubjectRevision,
    pub settings: TrialSettings,
    pub measurement_binding: Digest,
    pub cases: Vec<Case>,
    pub limits: Limits,
}

fn validate(plan: &Plan) -> Result<(), StorageError> {
    plan.subject.check()?;
    if plan.required_provider_seed.is_some() {
        return Err(invalid(
            "native sampling cannot attest a required provider seed",
        ));
    }
    validate_limits(&plan.limits)?;
    if plan.max_turns == 0
        || plan.max_output_tokens == 0
        || plan.temperature.is_some_and(|t| !(0.0..=2.0).contains(&t))
        || plan.original == plan.subject.candidate
        || plan.cases.is_empty()
        || plan.cases.len() > super::MAX_RUNS_PER_ARM
        || plan.training_lineages.is_empty()
        || plan.validation_lineages.is_empty()
    {
        return Err(invalid("invalid optimization population or settings"));
    }
    let mut lineages = HashSet::new();
    let mut identities = HashSet::new();
    let mut runs = HashSet::new();
    for lineage in plan
        .training_lineages
        .iter()
        .chain(&plan.validation_lineages)
    {
        if !lineages.insert(lineage.as_str()) {
            return Err(invalid("development splits overlap"));
        }
    }
    for c in &plan.cases {
        if c.repetition == 0
            || !lineages.insert(c.lineage.as_str())
            || !identities.insert(c.identity.as_str())
            || !c.runs.iter().all(|r| runs.insert(r))
        {
            return Err(invalid(
                "duplicate trial, case or related lineage in design",
            ));
        }
    }
    // Each report repeats its case bindings, three compact observations, two changes and
    // two workflow summaries. Allow for maximal integer and finite-f64 JSON lengths.
    let size = serde_json::to_vec(plan)
        .map_err(|_| invalid("invalid sealed plan"))?
        .len();
    let groups = plan
        .cases
        .iter()
        .map(|c| &c.workflow)
        .collect::<HashSet<_>>()
        .len();
    if size.saturating_add(plan.cases.len() * 1024 + groups * 1536 + 4096)
        > crate::ports::storage::MAX_EVAL_REPORT_BYTES
    {
        return Err(invalid(
            "plan and bounded confirmation must fit retained evidence",
        ));
    }
    Ok(())
}

fn put(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    run: &Id,
    key: &str,
    value: &impl Serialize,
) -> Result<(), StorageError> {
    let body = serde_json::to_value(value).map_err(|_| invalid("invalid harness evidence"))?;
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: p.clone(),
        run_id: run.clone(),
        key: key.into(),
        body,
        calibration: None,
    })
}

const START: &str = "trial/start-v1";
const RESUMED: &str = "trial/resumed-v1";

/// Native producer writes this before any trial effect. Absence of a sealed claim is
/// durably recorded as an unreserved start. A later registration cannot adopt that run.
pub fn start_trial(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    run: &Id,
    manifest: &Id,
) -> Result<(), StorageError> {
    let ledger = sealed::spent_split_ledger_run_id();
    let claim = tx
        .evals()
        .eval_evidence(p, &ledger, &format!("rsi/trial/{}", run.as_str()))?;
    let legacy = tx
        .evals()
        .eval_evidence(p, manifest, "trial/start-tracking-v1")?
        .is_none();
    if legacy && claim.is_some() {
        return Err(invalid("cannot attest the start of a legacy native trial"));
    }
    let witness = serde_json::json!({"registration":claim});
    if let Some(previous) = tx.evals().eval_evidence(p, run, START)? {
        if previous != witness {
            return Err(invalid("trial reservation changed after start"));
        }
        if tx.evals().eval_evidence(p, run, RESUMED)?.is_none() {
            put(tx, p, run, RESUMED, &true)?;
        }
    } else {
        put(tx, p, run, START, &witness)?;
        if legacy {
            put(tx, p, run, RESUMED, &true)?;
        }
    }
    Ok(())
}

/// An execution resumed without a terminal receipt cannot attest total elapsed time.
pub fn trial_resumed(
    read: &dyn crate::ports::storage::EvalRead,
    p: &ProjectId,
    run: &Id,
) -> Result<bool, StorageError> {
    Ok(read.eval_evidence(p, run, RESUMED)?.is_some())
}

/// Caller has verified project owner authority and resolved the selection from the campaign.
/// An identical retry is safe. A new selection cannot reserve a previously opened lineage.
pub fn preregister(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    plan: &Plan,
) -> Result<(), StorageError> {
    validate(plan)?;
    let binding = digest(PLAN, plan)?;
    if let Some(existing) = tx.evals().eval_evidence(project, run, PLAN)? {
        let prior: Plan = serde_json::from_value(existing)
            .map_err(|_| invalid("corrupt harness registration"))?;
        return if digest(PLAN, &prior)? == binding {
            Ok(())
        } else {
            Err(invalid("harness registration is frozen"))
        };
    }
    let cases = plan
        .cases
        .iter()
        .map(|c| (c.lineage.clone(), c.identity.clone(), c.runs.to_vec()))
        .collect::<Vec<_>>();
    let development = plan
        .training_lineages
        .iter()
        .chain(&plan.validation_lineages)
        .cloned()
        .collect::<Vec<_>>();
    reserve_cases(
        tx,
        project,
        run,
        &plan.sealed_manifest,
        &binding,
        "harness",
        &cases,
        &development,
    )?;
    put(tx, project, run, PLAN, plan)
}

/// Atomically reserve an unopened population and its exact native receipt IDs.
/// The caller commits its immutable plan in this same transaction and checks retries against it.
#[allow(clippy::too_many_arguments)]
pub fn reserve_cases(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    manifest: &Digest,
    binding: &Digest,
    kind: &str,
    cases: &[(Digest, Digest, Vec<Id>)],
    development_lineages: &[Digest],
) -> Result<(), StorageError> {
    if sealed::find_spent_sealed_split_in_tx(tx, project, &[], manifest.as_str())?.is_some() {
        return Err(invalid("sealed manifest already spent"));
    }
    if cases.is_empty() {
        return Err(invalid("sealed manifest is empty"));
    }
    let ledger = sealed::spent_split_ledger_run_id();
    let mut keys = BTreeSet::new();
    sealed::reserve_manifest(tx, project, run, manifest.as_str(), kind, binding.as_str())?;
    for (lineage, identity, runs) in cases {
        if runs.is_empty()
            || !keys.insert(format!("rsi/lineage/{}", lineage.as_str()))
            || !keys.insert(format!("rsi/case/{}", identity.as_str()))
        {
            return Err(invalid("duplicate or empty sealed case"));
        }
        for id in runs {
            if trial::load_receipt(tx.evals(), project, id)?.is_some()
                || tx.evals().eval_evidence(project, id, START)?.is_some()
            {
                return Err(invalid("sealed trial predates registration"));
            }
            if !keys.insert(format!("rsi/trial/{}", id.as_str())) {
                return Err(invalid("duplicate sealed trial"));
            }
        }
    }
    let development: Vec<_> = development_lineages
        .iter()
        .map(|d| format!("rsi/lineage/{}", d.as_str()))
        .collect();
    if development.iter().any(|key| keys.contains(key)) {
        return Err(invalid("development and sealed lineages overlap"));
    }
    let mut projects = sealed::list_all_store_project_ids(tx.projects())?;
    if !projects.contains(project) {
        projects.push(project.clone());
    }
    let lineages = cases
        .iter()
        .map(|(lineage, _, _)| lineage.as_str())
        .collect::<BTreeSet<_>>();
    let identities = cases
        .iter()
        .map(|(_, identity, _)| identity.as_str())
        .collect::<BTreeSet<_>>();
    for p in projects {
        check_legacy_suite_exposure(tx, &p, &lineages, &identities)?;
        for (lineage, identity, _) in cases {
            if tx
                .evals()
                .eval_evidence(
                    &p,
                    &ledger,
                    &format!("rsi/development/{}", lineage.as_str()),
                )?
                .is_some()
            {
                return Err(invalid("sealed lineage used during development"));
            }
            if tx
                .evals()
                .eval_evidence(
                    &p,
                    &ledger,
                    &format!("rsi/development-case/{}", identity.as_str()),
                )?
                .is_some()
            {
                return Err(invalid("sealed case used during development"));
            }
        }
        for key in keys.iter().chain(&development) {
            if tx.evals().eval_evidence(&p, &ledger, key)?.is_some() {
                return Err(invalid("sealed split, case or trial already reserved"));
            }
        }
    }
    for d in development_lineages {
        let key = format!("rsi/development/{}", d.as_str());
        if tx.evals().eval_evidence(project, &ledger, &key)?.is_none() {
            put(tx, project, &ledger, &key, &true)?;
        }
    }
    for key in keys {
        put(tx, project, &ledger, &key, &binding)?;
    }
    Ok(())
}

// Earlier suite workers committed the exact approved revision before preparing their
// trials. Treat all bound cases in that revision as exposed, including after partial runs.
fn check_legacy_suite_exposure(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    lineages: &BTreeSet<&str>,
    identities: &BTreeSet<&str>,
) -> Result<(), StorageError> {
    use crate::services::{evals::runs, instructions::suite};
    let unverifiable = || invalid("An earlier suite run has unverified case exposure");
    let mut after = None;
    loop {
        let runs = tx
            .evals()
            .unindexed_suite_runs(project, after.as_ref(), 64)?;
        for id in &runs {
            let run = runs::read_run(tx.evals(), project, id)?.ok_or_else(unverifiable)?;
            if &run.id != id || &run.plan.request.project_id != project {
                return Err(unverifiable());
            }
            if run.plan.estimate.expected_trials.get() == 0 {
                continue;
            }
            let request = &run.plan.request;
            let revision = tx
                .instructions()
                .instruction_revision(&request.suite_id, request.suite_revision.get())?
                .filter(|r| r.content_digest == run.plan.content.as_str())
                .ok_or_else(unverifiable)?;
            let definition = suite::parsed_of(&revision)?;
            let criteria = definition.comparison.ok_or_else(unverifiable)?;
            if criteria.case_projects.is_empty() {
                return Err(unverifiable());
            }
            for (path, case) in criteria.case_projects {
                if identities.contains(case.case_identity.as_str())
                    || suite_case_lineage(&path)?
                        .is_some_and(|lineage| lineages.contains(lineage.as_str()))
                {
                    return Err(invalid(
                        "A sealed case or lineage was exposed by an earlier suite run",
                    ));
                }
            }
        }
        if runs.len() < 64 {
            return Ok(());
        }
        after = runs.last().cloned();
    }
}

/// Read host-owned trial evidence in one snapshot. Finalization is idempotent, including
/// re-opening an inconclusive result after restart. Invoke once sealed execution is terminal.
pub fn confirm(
    store: &dyn ApplicationStore,
    project: &ProjectId,
    run: &Id,
) -> Result<Report, StorageError> {
    let report = read_snapshot(store, &ReadOptions::default(), |read| {
        if let Some(row) = read.evals().eval_evidence(project, run, REPORT)? {
            return serde_json::from_value(row).map_err(|_| invalid("corrupt harness report"));
        }
        let value = read
            .evals()
            .eval_evidence(project, run, PLAN)?
            .ok_or_else(|| invalid("missing preregistration"))?;
        let plan: Plan =
            serde_json::from_value(value).map_err(|_| invalid("corrupt preregistration"))?;
        let binding = digest(PLAN, &plan)?;
        let mut cases = Vec::new();
        let mut attempts = HashSet::new();
        let mut original = plan.subject.clone();
        original.baseline = plan.original.clone();
        for c in &plan.cases {
            let mut arms = Vec::new();
            let mut receipts = Vec::new();
            for (index, id) in c.runs.iter().enumerate() {
                if read.evals().eval_evidence(project, id, START)?
                    != Some(serde_json::json!({"registration":binding}))
                {
                    return Err(invalid(
                        "sealed trial did not start under this registration",
                    ));
                }
                let receipt = trial::load_receipt(read.evals(), project, id)?
                    .ok_or_else(|| invalid("sealed trial has no terminal receipt"))?;
                let candidate = index == 2;
                let subject = if index == 0 { &original } else { &plan.subject };
                let lost = receipt
                    .outcome
                    .as_ref()
                    .is_some_and(|o| o.is_infrastructure_failure() || o.is_cancelled());
                // Environment and provider bindings may be unavailable during setup. A
                // typed loss never contributes a score or saving, but still belongs in coverage.
                let expected = if candidate {
                    &subject.candidate
                } else {
                    &subject.baseline
                };
                if read
                    .evals()
                    .eval_evidence(project, id, "trial/producer-v1")?
                    != Some(serde_json::json!(plan.producer))
                    || receipt.configuration.temperature != plan.temperature
                    || receipt.configuration.max_output_tokens != plan.max_output_tokens
                    || receipt.configuration.max_turns != plan.max_turns
                    || receipt.configuration.requested_model != plan.model
                    || receipt
                        .configuration
                        .effective_models
                        .iter()
                        .any(|m| m != &plan.model)
                    || (!lost && receipt.configuration.effective_models.is_empty())
                    || receipt.owner != plan.owner
                    || receipt.subject != subject.source_id
                    || &receipt.subject_revision != expected
                    || receipt.snapshot != c.snapshot
                    || receipt.fixture != c.fixture
                    || receipt.settings.tools != plan.settings.tools
                    || receipt.settings.budgets != plan.settings.budgets
                    || receipt.settings.other != plan.settings.other
                    || (!lost
                        && (!receipt.isolation_verified
                            || !native::setup_matches(
                                &receipt,
                                subject,
                                candidate,
                                &c.snapshot,
                                Some(&c.fixture),
                                &plan.settings,
                            )))
                    || receipt.repetition != c.repetition
                    || receipt.check_id != c.check
                    || receipt.measurement != c.measurement
                    || receipt.measurement_binding.as_ref() != Some(&plan.measurement_binding)
                    || receipt.case_identity.as_ref() != Some(&c.identity)
                    || (!lost
                        && receipt.build.is_none()
                        && !receipt.verified_subject.as_ref().is_some_and(|s| {
                            std::mem::discriminant(&s.kind)
                                == std::mem::discriminant(&subject.subject.kind)
                                && s.name.0 == subject.subject.name.0
                        }))
                {
                    return Err(invalid("sealed trial differs from preregistered controls"));
                }
                let usage = economics::trial::arm(read, &receipt)?;
                for a in usage["attempts"]
                    .as_array()
                    .ok_or_else(|| invalid("missing attempt accounting"))?
                {
                    let attempt = a["attemptId"]
                        .as_str()
                        .ok_or_else(|| invalid("missing physical attempt identity"))?;
                    if !attempts.insert(attempt.to_owned()) {
                        return Err(invalid("physical attempt reused in sealed executions"));
                    }
                }
                arms.push(assess::observation(&receipt, &usage, plan.limits.resource)?);
                if !lost {
                    receipts.push((index, receipt));
                }
            }
            if let Some((_, first)) = receipts.first()
                && receipts.iter().skip(1).any(|(_, r)| {
                    let baseline = &first.configuration;
                    let cfg = &r.configuration;
                    cfg.read_only != baseline.read_only
                        || cfg.git_version != baseline.git_version
                        || cfg.operating_system != baseline.operating_system
                        || cfg.architecture != baseline.architecture
                        || (r.subject_field != trial::TrialSubjectField::Instructions
                            && cfg.instructions_digest != baseline.instructions_digest)
                })
            {
                return Err(invalid("native execution controls differ across arms"));
            }
            if let Some((_, candidate)) = receipts.iter().find(|(index, _)| *index == 2)
                && crate::services::evals::managed_profile::measures_managed_auto(
                    &plan.subject.subject,
                )
            {
                for (_, baseline) in receipts.iter().filter(|(index, _)| *index != 2) {
                    if !crate::services::evals::managed_profile::evidence::matched_pair(
                        read, baseline, candidate,
                    )? {
                        return Err(invalid("managed trial evidence is unmatched"));
                    }
                }
            }
            cases.push(CaseResult::new(
                c.clone(),
                arms.try_into()
                    .map_err(|_| invalid("missing comparison arm"))?,
            ));
        }
        assess::report(&plan, cases)
    })?;
    let (project, run) = (project.clone(), run.clone());
    run_write(store, WriteOptions::observed(), move |tx| {
        if let Some(existing) = tx.evals().eval_evidence(&project, &run, REPORT)? {
            return serde_json::from_value(existing).map_err(|_| invalid("corrupt harness report"));
        }
        put(tx, &project, &run, REPORT, &report)?;
        Ok(report)
    })
}

/// Use the sealed scorer for development too, without allowing development rows
/// into a confirmation. Caller supplies a receipt from its authorized run.
pub fn development_observation(
    read: &dyn crate::ports::storage::ReadSnapshot,
    receipt: &trial::TrialReceipt,
    resource: Resource,
) -> Result<Observation, StorageError> {
    development_evidence(read, receipt, resource).map(|(observation, _)| observation)
}

/// Keep the independent cost and delivery measurements alongside the selected
/// objective, even when a policy fails to improve that objective.
pub fn development_evidence(
    read: &dyn crate::ports::storage::ReadSnapshot,
    receipt: &trial::TrialReceipt,
    resource: Resource,
) -> Result<(Observation, Value), StorageError> {
    let (observation, usage) = observation_with_economics(read, receipt, resource)?;
    Ok((
        observation,
        json!({"totals":usage["totals"],"contextDelivery":usage["contextDelivery"],"attributionComplete":usage["attributionComplete"]}),
    ))
}

/// Return the selected outcome and full native trial economics from the same evidence.
pub fn observation_with_economics(
    read: &dyn crate::ports::storage::ReadSnapshot,
    receipt: &trial::TrialReceipt,
    resource: Resource,
) -> Result<(Observation, Value), StorageError> {
    let usage = economics::trial::arm(read, receipt)?;
    Ok((assess::observation(receipt, &usage, resource)?, usage))
}

/// Compact comparison evidence retains all cost classes and every attributed
/// physical attempt ID, including retries no longer referenced by a trial step.
pub fn policy_evidence(
    read: &dyn crate::ports::storage::ReadSnapshot,
    receipt: &trial::TrialReceipt,
    resource: Resource,
) -> Result<(Observation, Value, Vec<Id>), StorageError> {
    let (observation, usage) = observation_with_economics(read, receipt, resource)?;
    let attempts = usage["attempts"]
        .as_array()
        .ok_or_else(|| invalid("missing trial attempts"))?;
    let ids = attempts
        .iter()
        .map(|row| {
            serde_json::from_value(row["attemptId"].clone())
                .map_err(|_| invalid("invalid trial attempt identity"))
        })
        .collect::<Result<_, _>>()?;
    Ok((
        observation,
        json!({
            "totals":usage["totals"],"economics":usage["economics"],
            "attributionComplete":usage["attributionComplete"],"gaps":usage["gaps"],
            "contextRefetches":usage["contextRefetches"],
        }),
        ids,
    ))
}

/// Register development exposure before sending a single training example.
/// A crashed/no-win campaign still consumes these lineages for future confirmation.
pub fn expose_development(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    cases: &[(Digest, Digest)],
) -> Result<(), StorageError> {
    expose_cases(
        tx,
        project,
        cases
            .iter()
            .map(|(lineage, identity)| (Some(lineage), identity)),
    )
}

/// The suite worker calls this only after verifying every approved case against its frozen input.
pub fn expose_suite_cases(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    cases: &[(Option<Digest>, Digest)],
) -> Result<(), StorageError> {
    expose_cases(
        tx,
        project,
        cases
            .iter()
            .map(|(lineage, identity)| (lineage.as_ref(), identity)),
    )?;
    if tx
        .evals()
        .eval_evidence(project, run, SUITE_EXPOSURE)?
        .is_none()
    {
        put(tx, project, run, SUITE_EXPOSURE, &true)?;
    }
    Ok(())
}

fn expose_cases<'a>(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    cases: impl IntoIterator<Item = (Option<&'a Digest>, &'a Digest)>,
) -> Result<(), StorageError> {
    let ledger = sealed::spent_split_ledger_run_id();
    let mut projects = sealed::list_all_store_project_ids(tx.projects())?;
    if !projects.contains(project) {
        projects.push(project.clone());
    }
    for (lineage, identity) in cases {
        for p in &projects {
            for key in [
                lineage.map(|lineage| format!("rsi/lineage/{}", lineage.as_str())),
                Some(format!("rsi/case/{}", identity.as_str())),
            ]
            .into_iter()
            .flatten()
            {
                if tx.evals().eval_evidence(p, &ledger, &key)?.is_some() {
                    return Err(invalid("sealed material cannot be used for development"));
                }
            }
        }
        for key in [
            lineage.map(|lineage| format!("rsi/development/{}", lineage.as_str())),
            Some(format!("rsi/development-case/{}", identity.as_str())),
        ]
        .into_iter()
        .flatten()
        {
            if tx.evals().eval_evidence(project, &ledger, &key)?.is_none() {
                put(tx, project, &ledger, &key, &true)?;
            }
        }
    }
    Ok(())
}

pub fn validate_limits(l: &Limits) -> Result<(), StorageError> {
    if l.min_pairs < 2
        || l.max_resource == 0
        || !(0.5..1.).contains(&l.confidence)
        || !(0.0..=1.).contains(&l.min_quality_gain)
        || l.min_quality_gain == 0.
        || !(0.0..1.).contains(&l.quality_noninferiority)
        || !(0.0..1.).contains(&l.subgroup_noninferiority)
        || !(0.0..=f64::from(l.max_resource)).contains(&l.max_mean_increase)
        || !(0.0..=f64::from(l.max_resource)).contains(&l.min_saving)
        || l.min_saving == 0.
    {
        return Err(invalid("invalid harness comparison design or limits"));
    }
    Ok(())
}

/// Return only a report tied to the same immutable preregistration.
pub fn reviewed(
    db: &dyn crate::ports::storage::EvalRead,
    project: &ProjectId,
    run: &Id,
) -> Result<(Plan, Report), StorageError> {
    let load = |key| {
        db.eval_evidence(project, run, key)?
            .ok_or(StorageError::ScopeDenied)
    };
    let plan: Plan = serde_json::from_value(load(PLAN)?).map_err(|_| StorageError::ScopeDenied)?;
    let report: Report =
        serde_json::from_value(load(REPORT)?).map_err(|_| StorageError::ScopeDenied)?;
    if digest(PLAN, &plan)? != report.preregistration {
        return Err(StorageError::ScopeDenied);
    }
    Ok((plan, report))
}
