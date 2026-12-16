//! Human approval of one native training receipt. Publish its manifest and clean-reset
//! witness together so a failed replay cannot leave a consumable example behind.
use super::*;
use crate::evals::{
    task_qualification::qualification_input_from_manifest_and_run,
    training_dataset::{TrialCandidateSpec, candidate_from_frozen_trial},
};
use dataset::{DataPermissions, DatasetSplit, HarnessIdentity, TaskLineage};
use devworks_core::{
    authority::redact::Redactor,
    services::evals::{
        measurement, rollout_capture::assert_canonical_redaction_clean, sealed_comparison,
        task_qualification, training_dataset as dataset, trial,
    },
};

pub(crate) const PREFIX: &str = "optimized-training-";
const APPROVAL: &str = "optimization/training-approval-v1";
const DENIAL: &str = "optimization/training-refusal-v1";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Approval {
    pub(crate) actor: ActorId,
    policy: Revision,
    restore_epoch: i64,
    project_epoch: i64,
    pub(crate) route: Digest,
    pub(crate) campaign: Id,
    pub(crate) trial: Id,
    pub(crate) producer: Digest,
    pub(crate) candidate: SubjectRevision,
    pub(crate) parent: SubjectRevision,
    pub(crate) model: Id,
    pub(crate) case: Digest,
    suite: Id,
    revision: Revision,
    pub(crate) measurement: Digest,
}

fn dataset_id(run: &Id, trial: &Id) -> Result<Id, StorageError> {
    identity("optimized-training", &json!([run, trial]))
}

pub(crate) fn approval(
    read: &dyn EvalRead,
    ctx: &InvocationContext,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Approval>, StorageError> {
    if !id.as_str().starts_with(PREFIX) {
        return Ok(None);
    }
    if read.eval_evidence(project, id, DENIAL)?.is_some() {
        return Err(StorageError::ScopeDenied);
    }
    let value = read
        .eval_evidence(project, id, APPROVAL)?
        .ok_or(StorageError::ScopeDenied)?;
    let grant: Approval = serde_json::from_value(value).map_err(|_| StorageError::ScopeDenied)?;
    if grant.actor != *ctx.principal()
        || grant.policy != *ctx.policy_revision()
        || grant.restore_epoch != ctx.restore_epoch().get()
        || dataset_id(&grant.campaign, &grant.trial)? != *id
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some(grant))
}

impl Approval {
    pub(crate) fn validate_project(
        &self,
        projects: &dyn ProjectRead,
        p: &ProjectId,
    ) -> Result<(), StorageError> {
        if projects.project(p)?.is_none_or(|current| {
            current.lifecycle != ACTIVE || current.archive_epoch != self.project_epoch
        }) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    pub(crate) fn active_suite(
        &self,
        instructions: &dyn InstructionRead,
    ) -> Result<(), StorageError> {
        let item = instructions
            .instruction_item(&self.suite)?
            .ok_or(StorageError::ScopeDenied)?;
        let rev = instructions
            .instruction_revision(&self.suite, self.revision.get())?
            .ok_or(StorageError::ScopeDenied)?;
        if measurement::resolve(&item, &rev)?
            .is_none_or(|s| s.measurement.binding().ok().as_ref() != Some(&self.measurement))
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}

pub(crate) fn authorize_read(
    s: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    p: &ProjectId,
    id: &Id,
) -> Result<(), StorageError> {
    if let Some(a) = approval(s.evals(), ctx, p, id)? {
        a.validate_project(s.projects(), p)?;
        a.active_suite(s.instructions())?;
    }
    Ok(())
}

pub(super) fn keys(i: &Input) -> Result<Vec<String>, StorageError> {
    let f = &i.case.frozen;
    Ok(vec![
        format!("lineage/{}", i.lineage.as_str()),
        format!("case/{}", f.case_identity().as_str()),
        format!(
            "task/{}",
            hash(f.private_snapshot().task.trim().to_lowercase())?.as_str()
        ),
        format!("grader-id/{}", hash(&i.case.check)?.as_str()),
        format!("grader/{}", f.measurement_digest(&i.case.check).as_str()),
    ])
}
pub(super) fn split_keys(materials: &Materials) -> Result<Vec<(bool, Vec<String>)>, StorageError> {
    materials
        .inputs
        .iter()
        .map(|i| Ok((i.split == Split::Train, keys(i)?)))
        .collect()
}

// Persist exclusions before any optimization runs. An approver cannot omit a held-out
// sibling by submitting only the example they would like to export.
pub(super) fn register_splits(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    run: &Id,
    splits: &[(bool, Vec<String>)],
) -> Result<(), StorageError> {
    let projects = sealed_comparison::list_all_store_project_ids(tx.projects())?;
    for project in &projects {
        index_historical_datasets(tx, project, &projects)?;
    }
    index_training_keys(tx, p, splits, false)?;
    for (_, keys) in splits.iter().filter(|(train, _)| !train) {
        reserve_held_out(tx, p, &projects, keys)?;
    }
    put(tx, p, run, "optimization/splits-v1", json!(true))
}

// Older RSI ledgers did not distinguish training from validation. A new campaign
// cannot retroactively classify an existing, unattributed development exposure.
fn development_key(key: &str) -> Option<String> {
    key.strip_prefix("lineage/")
        .map(|s| format!("rsi/development/{s}"))
        .or_else(|| {
            key.strip_prefix("case/")
                .map(|s| format!("rsi/development-case/{s}"))
        })
}

fn index_training_keys(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    splits: &[(bool, Vec<String>)],
    historical: bool,
) -> Result<(), StorageError> {
    let ledger = sealed_comparison::spent_split_ledger_run_id();
    for (_, keys) in splits.iter().filter(|(training, _)| *training) {
        for key in keys {
            if let Some(old) = development_key(key)
                && (historical || tx.evals().eval_evidence(project, &ledger, &old)?.is_none())
            {
                put(
                    tx,
                    project,
                    &ledger,
                    &format!("optimization/training-split/{key}"),
                    json!(true),
                )?;
            }
        }
    }
    Ok(())
}

fn missing_split() -> StorageError {
    unavailable("Training split provenance is unavailable")
}

// Recovery only needs the suite pinned at Start. Later campaign settings and
// proposer schemas may differ while the historical split is still provable.
#[derive(Deserialize)]
struct HistoricalCampaign {
    run: Id,
    contract: HistoricalContract,
}
#[derive(Deserialize)]
struct HistoricalContract {
    suite: Digest,
    measurement: Digest,
    request: HistoricalSuite,
}
#[derive(Deserialize)]
struct HistoricalSuite {
    project: ProjectId,
    suite: Id,
    revision: Revision,
}

async fn recover_historical_splits(
    w: &Worker,
    ctx: &InvocationContext,
) -> Result<(), StorageError> {
    let projects = store::read(&w.store, |read| {
        sealed_comparison::list_all_store_project_ids(read.projects())
    })
    .await?;
    for project in projects {
        loop {
            let p = project.clone();
            let pending = store::read(&w.store, move |read| {
                read.evals().unindexed_optimization_campaigns(&p, 32)
            })
            .await?;
            if pending.is_empty() {
                break;
            }
            for run in pending {
                let p = project.clone();
                let campaign_id = run.clone();
                let (revision, suite) = store::read(&w.store, move |read| {
                    let value = read
                        .evals()
                        .eval_evidence(&p, &campaign_id, "optimization/plan-v1")?
                        .ok_or_else(missing_split)?;
                    let campaign: HistoricalCampaign =
                        serde_json::from_value(value).map_err(|_| missing_split())?;
                    let c = campaign.contract;
                    if campaign.run != campaign_id || c.request.project != p {
                        return Err(missing_split());
                    }
                    let item = read
                        .instructions()
                        .instruction_item(&c.request.suite)?
                        .ok_or_else(missing_split)?;
                    let revision = read
                        .instructions()
                        .instruction_revision(&item.id, c.request.revision.get())?
                        .ok_or_else(missing_split)?;
                    let suite = measurement::resolve_pinned(&item, &revision)
                        .map_err(|_| missing_split())?
                        .ok_or_else(missing_split)?;
                    if suite.unknown_case_projects != 0
                        || suite.case_projects.is_empty()
                        || revision.content_digest != c.suite.as_str()
                        || suite.measurement.binding()? != c.measurement
                    {
                        return Err(missing_split());
                    }
                    Ok((revision, suite))
                })
                .await?;
                let (store, artifacts, reader, p) = (
                    w.store.clone(),
                    w.artifacts.clone(),
                    ctx.clone(),
                    project.clone(),
                );
                let splits = tokio::task::spawn_blocking(move || {
                    suite_cases(
                        store.as_ref(),
                        &artifacts,
                        &reader,
                        &revision,
                        &suite.case_projects,
                    )?
                    .into_iter()
                    .map(|case| {
                        if case.origin != p {
                            return Err(missing_split());
                        }
                        let input = split_case(case)?;
                        Ok((input.split == Split::Train, keys(&input)?))
                    })
                    .collect::<Result<Vec<_>, StorageError>>()
                })
                .await
                .map_err(|_| missing_split())?
                .map_err(|_| missing_split())?;
                let p = project.clone();
                let principal = ctx.clone();
                store::write(&w.store, WriteOptions::observed(), move |tx| {
                    scope::authorize_tx(tx, &principal)?;
                    let projects = sealed_comparison::list_all_store_project_ids(tx.projects())?;
                    index_training_keys(tx, &p, &splits, true)?;
                    for (_, keys) in splits.iter().filter(|(training, _)| !training) {
                        reserve_held_out(tx, &p, &projects, keys)?;
                    }
                    put(tx, &p, &run, "optimization/splits-v1", json!(true))
                })
                .await?;
            }
        }
    }
    Ok(())
}

fn reserve_held_out(
    tx: &mut dyn WriteTransaction,
    owner: &ProjectId,
    projects: &[ProjectId],
    keys: &[String],
) -> Result<(), StorageError> {
    let ledger = sealed_comparison::spent_split_ledger_run_id();
    for key in keys {
        for project in projects {
            if tx
                .evals()
                .eval_evidence(project, &ledger, &format!("optimization/trained/{key}"))?
                .is_some()
            {
                return Err(unavailable(
                    "This held-out case has a relative approved for training",
                ));
            }
        }
        put(
            tx,
            owner,
            &ledger,
            &format!("optimization/held-out/{key}"),
            json!(true),
        )?;
    }
    Ok(())
}

fn held_out_keys(manifest: &dataset::TrainingDatasetManifest) -> Result<Vec<String>, StorageError> {
    dataset_case_keys(
        manifest
            .splits
            .development
            .cases
            .iter()
            .chain(&manifest.splits.sealed_final.cases),
    )
}

pub(super) fn dataset_case_keys<'a>(
    cases: impl Iterator<Item = &'a dataset::FrozenDatasetCaseRecord>,
) -> Result<Vec<String>, StorageError> {
    let mut keys = BTreeSet::new();
    for case in cases {
        let ids = &case.identities;
        keys.insert(format!("grader-id/{}", hash(&ids.grader_id)?.as_str()));
        keys.insert(format!("grader/{}", ids.grader_digest.as_str()));
        keys.insert(format!("case/{}", ids.case_identity.as_str()));
        if let Ok(id) = Digest::try_from(ids.case_id.as_str().to_owned()) {
            keys.insert(format!("case/{}", id.as_str()));
        }
        let lineage = &case.lineage;
        for id in [
            &lineage.lineage_id,
            &lineage.genealogy_group,
            &lineage.root_task_id,
            &lineage.task_id,
        ]
        .into_iter()
        .chain(&lineage.parent_task_id)
        .chain(&lineage.project_lineage_group)
        {
            // DW-473 accepts both named genealogy IDs and the already hashed IDs published by RSI.
            keys.insert(format!(
                "lineage/{}",
                hash(("task-lineage-v1", id))?.as_str()
            ));
            if let Ok(digest) = Digest::try_from(id.as_str().to_owned()) {
                keys.insert(format!("lineage/{}", digest.as_str()));
            }
        }
        for task in [&lineage.task_id, &lineage.root_task_id]
            .into_iter()
            .chain(&lineage.parent_task_id)
        {
            // The optimized manifest uses the frozen case identity as its task ID.
            if let Ok(id) = Digest::try_from(task.as_str().to_owned()) {
                keys.insert(format!("case/{}", id.as_str()));
            }
        }
    }
    Ok(keys.into_iter().collect())
}

pub(crate) fn reserve_dataset_holdouts(
    tx: &mut dyn WriteTransaction,
    owner: &ProjectId,
    manifest: &dataset::TrainingDatasetManifest,
) -> Result<(), StorageError> {
    let keys = held_out_keys(manifest)?;
    if !keys.is_empty() {
        let projects = sealed_comparison::list_all_store_project_ids(tx.projects())?;
        reserve_held_out(tx, owner, &projects, &keys)?;
    }
    Ok(())
}

// Import immutable manifests once per project. Later native freezes reserve their keys
// in the same transaction as publication, including projects created after the upgrade.
fn index_historical_datasets(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    projects: &[ProjectId],
) -> Result<(), StorageError> {
    let ledger = sealed_comparison::spent_split_ledger_run_id();
    let indexed = "optimization/historical-dataset-holdouts-v1";
    if tx
        .evals()
        .eval_evidence(project, &ledger, indexed)?
        .is_some()
    {
        return Ok(());
    }
    let mut after = None;
    loop {
        let ids = tx
            .evals()
            .training_dataset_ids(project, after.as_ref(), 64)?;
        for id in &ids {
            let manifest = dataset::load_manifest(tx.evals(), project, id)?
                .ok_or(StorageError::ScopeDenied)?;
            reserve_held_out(tx, project, projects, &held_out_keys(&manifest)?)?;
        }
        if ids.len() < 64 {
            break;
        }
        after = ids.last().cloned();
    }
    put(tx, project, &ledger, indexed, json!(true))
}

fn eligible_split(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    run: &Id,
    keys: &[String],
) -> Result<(), StorageError> {
    if tx.evals().eval_evidence(p, run, "optimization/splits-v1")? != Some(json!(true)) {
        return Err(unavailable("Training split provenance is unavailable"));
    }
    let ledger = sealed_comparison::spent_split_ledger_run_id();
    let projects = sealed_comparison::list_all_store_project_ids(tx.projects())?;
    for other in &projects {
        index_historical_datasets(tx, other, &projects)?;
        if !tx
            .evals()
            .unindexed_optimization_campaigns(other, 1)?
            .is_empty()
        {
            return Err(missing_split());
        }
        for k in keys {
            if let Some(old) = development_key(k)
                && tx.evals().eval_evidence(other, &ledger, &old)?.is_some()
                && tx
                    .evals()
                    .eval_evidence(other, &ledger, &format!("optimization/training-split/{k}"))?
                    .is_none()
            {
                return Err(unavailable("A related case belongs to a held-out split"));
            }
            if tx
                .evals()
                .eval_evidence(other, &ledger, &format!("optimization/held-out/{k}"))?
                .is_some()
                || tx
                    .evals()
                    .eval_evidence(other, &ledger, &format!("rsi/{k}"))?
                    .is_some()
            {
                return Err(unavailable("A related case belongs to a held-out split"));
            }
        }
    }
    Ok(())
}

pub(super) fn selected<'a>(
    s: &'a Snapshot,
    trial: &Id,
) -> Result<(&'a History, &'a Variant), StorageError> {
    for h in s.training() {
        for (v, score) in h.alternatives.iter().zip(h.scores.iter().skip(1)) {
            if score
                .trials
                .iter()
                .zip(&score.passed)
                .any(|(id, passed)| id == trial && *passed)
            {
                return Ok((h, v));
            }
        }
    }
    Err(unavailable(
        "Select a successful candidate receipt from a training generation",
    ))
}

pub(super) fn route(row: &StoredInferenceAttempt) -> Result<Digest, StorageError> {
    let admitted = devworks_core::services::usage::accounting::snapshot(row)?;
    hash((
        &row.catalog_model_id,
        &row.connection_id,
        &row.endpoint_profile,
        admitted.quoted_provider_model_id,
        admitted.quote.connection_revision,
    ))
}
pub(super) async fn decide(
    w: &Worker,
    ctx: &InvocationContext,
    s: &Snapshot,
    trial: &Id,
    approve: bool,
) -> Result<Value, StorageError> {
    let id = dataset_id(&s.campaign.run, trial)?;
    let p = s.campaign.contract.request.project.clone();
    let authorized = ctx.clone();
    let key = id.clone();
    let project = p.clone();
    if !approve {
        // Only native training history is addressable. Return no information about other trials.
        selected(s, trial)?;
        return store::write(&w.store, WriteOptions::command(), move |tx| {
            scope::authorize_tx(tx, &authorized)?;
            scope::project_tx(tx, &authorized, &project)?;
            put(tx, &project, &key, DENIAL, json!("owner_refused"))?;
            Ok(json!({"dataset":key,"status":"Refused"}))
        })
        .await;
    }
    let (history, variant) = selected(s, trial)?;
    let existing = store::read(&w.store, move |read| {
        scope::authorize(read, &authorized)?;
        scope::project(read, &authorized, &project)?;
        if read
            .evals()
            .eval_evidence(&project, &key, DENIAL)?
            .is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        if read
            .evals()
            .eval_evidence(&project, &key, APPROVAL)?
            .is_some()
        {
            authorize_read(read, &authorized, &project, &key)?;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .await?;
    if existing {
        return Ok(json!({"status":"Qualified for fresh capture","dataset":id}));
    }
    let result = prepare(w, ctx, s, history, variant, trial, &id).await;
    let reason = match result {
        Ok(()) => return Ok(json!({"status":"Qualified for fresh capture","dataset":id})),
        Err(StorageError::InvalidRecord(message)) => match message.as_str() {
            "A related case belongs to a held-out split" => "held_out_relative",
            "Sensitive trajectory" | "Private grading material" | "Private fixture material" => {
                "sensitive_evidence"
            }
            "Control replay failed" | "Replay does not match the dataset" => "replay_refused",
            "Training split provenance is unavailable" => "split_unverified",
            _ => "ineligible_evidence",
        },
        Err(e) => return Err(e),
    };
    let ctx = ctx.clone();
    store::write(&w.store, WriteOptions::command(), move |tx| {
        scope::authorize_tx(tx, &ctx)?;
        scope::project_tx(tx, &ctx, &p)?;
        // Keep a failed attempt out of exports. This reason contains no source text.
        put(
            tx,
            &p,
            &id,
            "optimization/training-quarantine-v1",
            json!(reason),
        )?;
        Ok(json!({"dataset":id,"status":"Quarantined","reason":reason}))
    })
    .await
}

fn contains_fragment(value: &Value, fragments: &[String]) -> bool {
    let contains = |v: &str| {
        fragments
            .iter()
            .any(|s| v == s || (s.len() >= 8 && v.contains(s.as_str())))
    };
    match value {
        Value::String(v) => contains(v),
        Value::Array(v) => v.iter().any(|x| contains_fragment(x, fragments)),
        Value::Object(v) => v
            .iter()
            .any(|(k, x)| contains(k) || contains_fragment(x, fragments)),
        _ => false,
    }
}

async fn prepare(
    w: &Worker,
    ctx: &InvocationContext,
    s: &Snapshot,
    h: &History,
    v: &Variant,
    trial: &Id,
    id: &Id,
) -> Result<(), StorageError> {
    let c = &s.campaign.contract;
    let p = c.request.project.clone();
    let req = c.request.suite_request();
    let project = p.clone();
    let viewer = ctx.clone();
    let tid = trial.clone();
    let (selection, r, steps, route, project_epoch) = store::read(&w.store, move |read| {
        scope::authorize(read, &viewer)?;
        scope::project(read, &viewer, &project)?;
        let r =
            trial::load_receipt(read.evals(), &project, &tid)?.ok_or(StorageError::ScopeDenied)?;
        if r.owner != *viewer.principal()
            || r.steps.is_empty()
            || r.steps.len() > usize::from(MAX_TURNS)
        {
            return Err(StorageError::ScopeDenied);
        }
        let steps = r
            .steps
            .iter()
            .map(|step| {
                trial::load_step(read.evals(), &project, &tid, step)?
                    .ok_or(StorageError::ScopeDenied)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut routes = BTreeSet::new();
        for step in &steps {
            let i = step.inference.as_ref().ok_or(StorageError::ScopeDenied)?;
            let a = read
                .usage()
                .inference_attempt(&i.attempt)?
                .ok_or(StorageError::ScopeDenied)?;
            if a.actor_id != r.owner
                || a.request_id != i.request
                || a.project_id.as_ref() != Some(&project)
            {
                return Err(StorageError::ScopeDenied);
            }
            routes.insert(route(&a)?.as_str().to_owned());
        }
        if routes.len() != 1 {
            return Err(unavailable("Inconsistent native training route"));
        }
        let route = Digest::try_from(routes.pop_first().ok_or(StorageError::ScopeDenied)?)
            .map_err(unavailable)?;
        Ok((
            runs::selection(read.instructions(), read.packages(), &req)?,
            r,
            steps,
            route,
            read.projects()
                .project(&project)?
                .ok_or(StorageError::ScopeDenied)?
                .archive_epoch,
        ))
    })
    .await?;
    if r.subject_revision != v.revision
        || r.configuration.effective_models != [c.request.model.clone()]
        || r.passed != Some(true)
        || !r.outcome.as_ref().is_some_and(|o| o.is_completed())
        || !r.isolation_verified
    {
        return Err(unavailable("Invalid candidate receipt"));
    }
    let prepared = w.prepare_cases(ctx, selection).await?;
    if prepared.suite.measurement.binding()? != c.measurement {
        return Err(unavailable("Suite measurement changed"));
    }
    let input = prepared
        .cases
        .into_iter()
        .map(split_case)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|i| {
            i.split == Split::Train
                && i.case.origin == p
                && Some(i.case.frozen.case_identity()) == r.case_identity
        })
        .ok_or_else(|| unavailable("Training case unavailable"))?;
    let lineage_keys = keys(&input)?;
    recover_historical_splits(w, ctx).await?;
    let check_keys = lineage_keys.clone();
    let principal = ctx.clone();
    let project = p.clone();
    let campaign = s.campaign.run.clone();
    store::write(&w.store, WriteOptions::observed(), move |tx| {
        scope::authorize_tx(tx, &principal)?;
        scope::project_tx(tx, &principal, &project)?;
        eligible_split(tx, &project, &campaign, &check_keys)
    })
    .await?;
    let frozen = &input.case.frozen;
    let redactor = Redactor::new();
    let fragments =
        crate::trials::qualification::TaskQualificationRun::forbidden_plaintext_fragments(frozen);
    let mut actions = Vec::new();
    let mut trajectory = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        if usize::from(step.turn) != n + 1
            || step
                .inference
                .as_ref()
                .is_none_or(|i| i.model != c.request.model)
        {
            return Err(unavailable("Incomplete native trajectory"));
        }
        assert_canonical_redaction_clean(&json!(step).to_string(), &redactor)
            .map_err(|_| unavailable("Sensitive trajectory"))?;
        let action = if step.visible_output().is_some() {
            json!({"finished":true})
        } else {
            step.action.clone()
        };
        let row = json!({"turn":step.turn,"action":action,"observation":step.observation, "step":step.id});
        if contains_fragment(&row, &fragments) {
            return Err(unavailable("Private grading material"));
        }
        trajectory.push(row);
        actions.push(step.action.clone());
    }
    let grant = Approval {
        actor: ctx.principal().clone(),
        policy: ctx.policy_revision().clone(),
        restore_epoch: ctx.restore_epoch().get(),
        project_epoch,
        route,
        campaign: s.campaign.run.clone(),
        trial: trial.clone(),
        producer: c.producer.clone(),
        candidate: v.revision.clone(),
        parent: h.parent.revision.clone(),
        model: c.request.model.clone(),
        case: frozen.case_identity(),
        suite: c.request.suite.clone(),
        revision: c.request.revision.clone(),
        measurement: c.measurement.clone(),
    };
    let build = if let Some(expected) = &c.build {
        let source = w.builds.get().ok_or(StorageError::ViewUnavailable)?.clone();
        let owner = ctx.clone();
        let proposal = c.request.source.clone();
        let (host, images) = tokio::task::spawn_blocking(move || source.prepare(&owner, &proposal))
            .await
            .map_err(|_| StorageError::ViewUnavailable)??;
        if expected != &v.revision || r.build.as_ref().is_none_or(|e| e.artifact != images[1]) {
            return Err(StorageError::ScopeDenied);
        }
        Some(host)
    } else {
        None
    };
    let q = w
        .live
        .get()
        .ok_or(StorageError::ViewUnavailable)?
        .trials
        .qualify_optimized_example(
            ctx,
            id,
            frozen,
            &actions,
            &c.baseline,
            &v.revision,
            v.replacement.as_deref(),
            v.policy,
            &r,
            build.as_ref(),
        )
        .await?;
    use devworks_core::services::evals::task_qualification::ControlArmKind;
    for arm in [ControlArmKind::Reference, ControlArmKind::ReplayReference] {
        let replay = &q
            .runs
            .iter()
            .find(|(kind, _)| *kind == arm)
            .ok_or_else(|| unavailable("Control replay failed"))?
            .1;
        if replay.score != r.score
            || replay.passed != r.passed
            || replay.git_version != r.configuration.git_version
            || replay.steps.len() != steps.len()
            || replay.steps.iter().zip(&steps).any(|(actual, recorded)| {
                actual.action != recorded.action
                    || actual.turn != recorded.turn
                    || json!(actual.resolved) != json!(recorded.resolved)
                    || actual.observation != recorded.observation
            })
        {
            return Err(unavailable("Control replay failed"));
        }
    }
    let replay = &q.runs[0].1;
    let base_commit = replay
        .base_commit
        .clone()
        .ok_or_else(|| unavailable("Missing clean reset repository"))?;
    let lineage = Id::new(input.lineage.as_str().to_owned()).map_err(unavailable)?;
    let case = Id::new(frozen.case_identity().as_str().to_owned()).map_err(unavailable)?;
    let harness = hash((
        &grant.producer,
        &grant.candidate,
        &r.settings,
        &r.configuration,
    ))?;
    let example = candidate_from_frozen_trial(
        &prepared.suite,
        frozen,
        Some(&r),
        TrialCandidateSpec {
            split: DatasetSplit::Training,
            case_id: case.clone(),
            check_id: input.case.check.clone(),
            lineage: TaskLineage {
                project_id: p.clone(),
                lineage_id: lineage.clone(),
                task_id: case,
                root_task_id: lineage.clone(),
                parent_task_id: None,
                genealogy_group: lineage,
                project_lineage_group: None,
            },
            repository_id: identity("trial-repository", &json!([p, base_commit]))?,
            base_commit,
            work_state_digest: r.snapshot.clone(),
            work_root_id: None,
            harness: HarnessIdentity {
                harness_id: r.subject.clone(),
                harness_version: r.subject_revision.revision.as_str().into(),
                harness_digest: harness.clone(),
                role_id: if matches!(c.request.subject.kind, EvalSubjectKind::Role) {
                    r.subject.clone()
                } else {
                    identity(
                        "native-trial-role",
                        &json!(r.configuration.instructions_digest),
                    )?
                },
                role_digest: r.configuration.instructions_digest.clone(),
                tool_schema_digest: r.settings.tools.clone(),
                model_identity: Some(grant.model.clone()),
                environment_digest: Some(r.settings.environment.clone()),
            },
            permissions: DataPermissions::approved_local_training(),
            resolved_prompts: None,
            broker_output: None,
            sampled_tokens: None,
            rewards: Some(json!({"passed":r.passed,"score":r.score})),
            derived_artifacts: Some(
                json!({"provenance":grant,"generation":h.generation,"trajectory":trajectory}),
            ),
        },
    )
    .map_err(|_| unavailable("Frozen suite binding mismatch"))?;
    if contains_fragment(&example.surfaces.source_payload, &fragments)
        || contains_fragment(&example.surfaces.fixture_provenance, &fragments)
    {
        return Err(unavailable("Private fixture material"));
    }
    let frozen_dataset = dataset::freeze_training_dataset(
        &dataset::DatasetFreezeRequest {
            dataset_id: id.clone(),
            destination: dataset::DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: false,
            allowed_projects: Some(BTreeSet::from([p.0.as_str().into()])),
            refusal_policy: dataset::RefusalPolicy::FailClosed,
            candidates: vec![example],
        },
        &redactor,
    )
    .map_err(|_| unavailable("Dataset refused"))?;
    let input = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        frozen,
        &q,
        grant.producer.as_str().to_owned(),
        Some(harness),
    )
    .map_err(|_| unavailable("Replay does not match the dataset"))?;
    let witness = task_qualification::build_qualified_task_reward_witness(
        &input,
        &frozen_dataset.manifest,
        &redactor,
    )
    .map_err(|_| unavailable("Control replay failed"))?;
    let viewer = ctx.clone();
    let id = id.clone();
    store::write(&w.store, WriteOptions::command(), move |tx| {
        scope::authorize_tx(tx, &viewer)?;
        scope::project_tx(tx, &viewer, &p)?;
        grant.validate_project(tx.projects(), &p)?;
        grant.active_suite(tx.instructions())?;
        if tx.running_image() != Some(grant.producer.clone())
            || tx.evals().eval_evidence(&p, &id, DENIAL)?.is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        eligible_split(tx, &p, &grant.campaign, &lineage_keys)?;
        put(tx, &p, &id, APPROVAL, json!(grant))?;
        let manifest_key = format!(
            "optimization/training-manifest/sha256:{}",
            frozen_dataset.manifest.manifest_digest.as_str()
        );
        put(
            tx,
            &p,
            &sealed_comparison::spent_split_ledger_run_id(),
            &manifest_key,
            json!(id),
        )?;
        let ledger = sealed_comparison::spent_split_ledger_run_id();
        for key in &lineage_keys {
            put(
                tx,
                &p,
                &ledger,
                &format!("optimization/trained/{key}"),
                json!(true),
            )?;
        }
        dataset::persist_frozen_dataset(tx, &p, &frozen_dataset, &redactor)?;
        task_qualification::persist_qualified_witness(
            tx,
            &p,
            &witness,
            &frozen_dataset.manifest,
            &redactor,
        )
    })
    .await
}
