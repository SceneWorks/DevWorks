//! Production-only, project-scoped monitoring of a confirmed optimization.
//! Use the approved deterministic suite and native delivery witnesses. Whole-task
//! costs include failed work, retries and other workers on the same execution root.
mod dreaming;

use super::{Adoption, ResolvedSuite, applicable_suites, invalid};
use crate::{
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{
        Id, ProjectId,
        provider::Digest,
        records::{EffortName, EvalOutcome, NotificationLink, RouteIntent},
        support::BoundedText,
    },
    services::{
        evals::{
            applicability::{self, DecisionContext, FrozenScope, RouteBinding},
            automatic,
            comparison::rsi::{Limits, Resource},
            economics, production_scope, stored_report,
        },
        notifications::{self, NotificationDraft},
        router::accounting::AttemptSelection,
        usage::accounting::{self, AdmittedSnapshot},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const WEEK: i64 = 7 * 24 * 60 * 60 * 1000;
const PAGE: u16 = 64;
const MAX_SESSIONS: usize = 1000;

#[derive(Deserialize)]
struct Binding {
    run: Id,
    source: Id,
    revision: usize,
    scope: FrozenScope,
    route: RouteBinding,
    build: Digest,
    baseline: Digest,
    limits: Limits,
    measurement: Digest,
}
impl Binding {
    fn active(&self, read: &dyn EvalRead, project: &ProjectId) -> Result<bool, StorageError> {
        let (index, approval) = applicability::head(read, project, &self.source)?;
        Ok(index == self.revision
            && approval.is_some_and(|a| {
                a.run == self.run
                    && a.baseline == self.baseline
                    && a.build == self.build
                    && json!(a.scope) == json!(self.scope)
                    && json!(a.route) == json!(self.route)
            }))
    }
}

fn summary_key(index: usize) -> String {
    format!("optimization/production-monitor-v1/{index}")
}

pub fn latest_optimization(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
) -> Result<Option<Value>, StorageError> {
    let (index, summary) =
        applicability::evidence_head(|i| read.eval_evidence(project, run, &summary_key(i)))?;
    let Some(mut body) = summary else {
        return Ok(None);
    };
    if let Some(pages) = body.as_object_mut().and_then(|m| m.remove("detailPages")) {
        for (field, count) in pages.as_object().ok_or(StorageError::ViewUnavailable)? {
            let mut rows = vec![];
            for page in 0..count.as_u64().ok_or(StorageError::ViewUnavailable)? {
                let mut part = read
                    .eval_evidence(
                        project,
                        run,
                        &format!("{}/{field}/{page}", summary_key(index)),
                    )?
                    .ok_or(StorageError::ViewUnavailable)?;
                rows.append(part.as_array_mut().ok_or(StorageError::ViewUnavailable)?);
            }
            body[field] = Value::Array(rows);
        }
    }
    Ok(Some(body))
}

pub struct Sample {
    pub suite: Option<ResolvedSuite>,
    pub ungraded: Vec<Id>,
    body: Value,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    baseline_tasks: usize,
    candidate_tasks: usize,
    unknown_sessions: usize,
    ungraded_sessions: usize,
    excluded_sessions: usize,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    task: String,
    quality_measure: &'static str,
    #[serde(skip)]
    groups: Vec<DecisionContext>,
    candidate: bool,
    stratum: String,
    reports: Vec<Id>,
    passed: bool,
    resource: u64,
    price_basis: Option<String>,
    #[serde(skip)]
    attempts: BTreeSet<String>,
}

#[derive(Default)]
struct Population {
    cases: BTreeMap<String, Case>,
    partial: Vec<Value>,
    coverage: Coverage,
    ungraded: Vec<Id>,
    gaps: BTreeSet<&'static str>,
}

fn resource(usage: &Value, metric: Resource) -> Option<(u64, Option<String>)> {
    if usage["attributionComplete"] != true {
        return None;
    }
    let totals = &usage["totals"];
    let n = |key: &str| totals[key].as_u64();
    Some(match metric {
        Resource::Calls => (n("calls")?, None),
        Resource::Tokens => (n("inputTokens")?.checked_add(n("outputTokens")?)?, None),
        Resource::ElapsedMs => (n("elapsedMs")?, None),
        Resource::LocalInferenceMs => (n("localInferenceMs")?, None),
        Resource::PricedMicroUsd => {
            let basis = totals["priceBasis"].as_str()?;
            if !matches!(
                basis,
                "ReportedCharge"
                    | "ConfiguredEstimate"
                    | "OfficialEstimate"
                    | "SubscriptionApiEquivalent"
                    | "LocalFree"
            ) {
                return None;
            }
            (n("pricedMicroUsd")?, Some(basis.into()))
        }
    })
}

/// The dispatched physical attempts a task cost summary covers.
fn physical(usage: &Value) -> BTreeSet<String> {
    usage["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["state"] != "CancelledBeforeDispatch")
        .filter_map(|a| a["attemptId"].as_str().map(str::to_owned))
        .collect()
}

enum Exposure {
    Outside,
    Unknown,
    Eligible {
        groups: Vec<DecisionContext>,
        stratum: String,
        attempts: BTreeSet<String>,
    },
}

/// Keep all other delivered revisions in the stratum. Repeated calls in the same
/// context can change under treatment and are outcomes, not matching inputs.
fn compare_delivery(
    delivery: &production_scope::Delivery,
    a: &StoredInferenceAttempt,
    project: &ProjectId,
    b: &Binding,
    candidate: bool,
) -> Result<(bool, bool, String), StorageError> {
    if &delivery.decision.project != project
        || delivery.route.model != a.catalog_model_id
        || delivery.route.connection != a.connection_id
    {
        return Err(invalid(
            "optimization receipt does not match its physical attempt",
        ));
    }
    let source = delivery.sources.iter().find(|s| s.id == b.source);
    let eligible = b.scope.allows(&delivery.decision) && source.is_some();
    let mut compatible = a.state == AttemptState::Settled
        && (!eligible
            || (source.is_some_and(|s| {
                s.baseline == b.baseline
                    && if candidate {
                        s.run.as_ref() == Some(&b.run) && s.generation == b.revision
                    } else {
                        s.run.is_none()
                    }
            }) && json!(delivery.route) == json!(b.route)
                && delivery.build == b.build));
    let mut others = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for s in &delivery.sources {
        compatible &= seen.insert(s.id.as_str());
        if !eligible || s.id != b.source {
            others.insert(s.id.as_str(), json!(s));
        }
    }
    let key = canonical_digest(&json!([
        delivery.decision,
        delivery.route,
        delivery.build,
        delivery.inputs,
        others,
        eligible,
        admitted_pricing(a, b.limits.resource)?
    ]))
    .map_err(|_| invalid("production context digest"))?;
    Ok((eligible, compatible, key))
}

/// Use the immutable quote for every attempt contributing to monetary totals.
fn admitted_pricing(
    a: &StoredInferenceAttempt,
    metric: Resource,
) -> Result<Option<String>, StorageError> {
    if !matches!(metric, Resource::PricedMicroUsd) {
        return Ok(None);
    }
    pricing_binding(&accounting::snapshot(a)?).map(Some)
}

/// The tariff an attempt was admitted under, whatever cache traffic it was admitted for.
/// A stable cache prefix admits cache reads and writes and quotes only the cache-write rows of
/// its lifetime, so those are outcomes of the treatment, not matching inputs. The publication
/// and override revisions still change with any rate, cache writes included, and the input
/// semantics still separate incompatible accounting. Each attempt keeps its own admitted
/// quote and pricing for billing.
fn pricing_binding(admitted: &AdmittedSnapshot) -> Result<String, StorageError> {
    let mut quote = admitted.quote.clone();
    quote.tariffs.retain(|t| t.charge_kind != "CacheWrite");
    if let Some(rates) = &mut quote.rates {
        rates.cache_write_usd_per_million = None;
        rates.cache_writes.clear();
    }
    canonical_digest(&json!([
        admitted.quoted_provider_model_id,
        quote,
        admitted.override_revision,
        admitted.pricing.input_semantics
    ]))
    .map_err(|_| invalid("production pricing digest"))
}

/// Ordinary chats, explicit assignment routes, and auxiliary calls cannot apply
/// an optimization through the native send gate. Retain their costs and route
/// context when they contribute to a task with eligible work.
fn unwitnessed_context(
    a: &StoredInferenceAttempt,
    metric: Resource,
) -> Result<Option<String>, StorageError> {
    let auxiliary = matches!(
        a.purpose.as_str(),
        "Compaction" | "Title" | "Embedding" | "Vision" | "TierClassification" | "Decision"
    );
    if !auxiliary && a.purpose != "Conversation" {
        return Ok(None);
    }
    let admitted = accounting::snapshot(a)?;
    let selection = match &admitted.selection {
        AttemptSelection::NativeGeneration { route, .. } => route.as_ref(),
        selection => selection,
    };
    let explicit = matches!(
        selection,
        AttemptSelection::Conversation {
            intent: RouteIntent::Model { .. },
            ..
        }
    ) || matches!(
        selection,
        AttemptSelection::Conversation { effort, .. } if !matches!(effort, EffortName::Default)
    );
    let ordinary = a.assignment_id.is_none() && admitted.dispatch.is_none();
    if !auxiliary && !ordinary && !explicit {
        return Ok(None);
    }
    let price = matches!(metric, Resource::PricedMicroUsd)
        .then(|| pricing_binding(&admitted))
        .transpose()?;
    let key = canonical_digest(&json!([
        "ineligible",
        a.purpose,
        a.role,
        a.catalog_model_id,
        a.connection_id,
        a.provider_model_id,
        admitted.quoted_provider_model_id,
        admitted.quote.connection_revision,
        admitted.selection.classifier_binding(),
        admitted.selection.conversation_intent(),
        match selection {
            AttemptSelection::Conversation { effort, .. } => Some(effort),
            _ => None,
        },
        price
    ]))
    .map_err(|_| invalid("ineligible production context digest"))?;
    Ok(Some(key))
}

/// Check the paid attempts on this task, including siblings and retries. Match on
/// pre-decision context. Output length and realized cost cannot determine membership.
fn exposure(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    b: &Binding,
    session: &StoredSession,
    candidate: bool,
    from: i64,
    until: i64,
) -> Result<Exposure, StorageError> {
    let mut attempts = BTreeSet::new();
    let mut contexts = BTreeSet::new();
    let mut cursor = None;
    let mut unknown = false;
    let mut ineligible_incomplete = false;
    let mut seen = false;
    let mut session_eligible = false;
    let mut groups = Vec::new();
    loop {
        let page = read.usage().task_attempts(
            session.root_id.as_ref(),
            &session.id,
            cursor.as_ref(),
            PAGE,
        )?;
        cursor = page.last().map(|a| a.attempt_id.clone());
        let more = page.len() == usize::from(PAGE);
        for a in page {
            if a.project_id.as_ref() != Some(project) {
                return Err(StorageError::ScopeDenied);
            }
            if a.state == AttemptState::CancelledBeforeDispatch {
                continue;
            }
            attempts.insert(a.attempt_id.as_str().to_owned());
            let Some(v) =
                read.evals()
                    .eval_evidence(project, &a.attempt_id, production_scope::SENT)?
            else {
                if let Some(key) = unwitnessed_context(&a, b.limits.resource)? {
                    contexts.insert(key);
                    ineligible_incomplete |= a.state != AttemptState::Settled
                        || !(from..until).contains(&a.created_at_ms);
                } else {
                    unknown = true;
                }
                continue;
            };
            let delivery: production_scope::Delivery = serde_json::from_value(v)
                .map_err(|_| invalid("invalid native optimization delivery receipt"))?;
            let (eligible, compatible, context) =
                compare_delivery(&delivery, &a, project, b, candidate)?;
            if delivery.dream_run.is_some() {
                unknown = true;
                continue;
            }
            if eligible && !groups.contains(&delivery.decision) {
                groups.push(delivery.decision.clone());
            }
            seen |= eligible;
            session_eligible |= eligible && a.session_id.as_ref() == Some(&session.id);
            unknown |= !compatible || !(from..until).contains(&a.created_at_ms);
            contexts.insert(context);
        }
        if !more {
            break;
        }
    }
    if unknown {
        return Ok(Exposure::Unknown);
    }
    if !seen || !session_eligible {
        return Ok(Exposure::Outside);
    }
    if ineligible_incomplete {
        return Ok(Exposure::Unknown);
    }
    Ok(Exposure::Eligible {
        groups,
        stratum: canonical_digest(&json!(contexts))
            .map_err(|_| invalid("production stratum digest"))?,
        attempts,
    })
}

impl Population {
    #[allow(
        clippy::too_many_arguments,
        reason = "Both cohort boundaries and the exact approved scope determine exposure"
    )]
    fn load(
        &mut self,
        read: &dyn ReadSnapshot,
        project: &ProjectId,
        b: &Binding,
        candidate: bool,
        from: i64,
        until: i64,
    ) -> Result<(), StorageError> {
        let mut cursor = None;
        let mut count = 0;
        // Workers of one task share its settled summary.
        let mut settled_tasks = BTreeMap::new();
        loop {
            let rows = read.evals().eval_monitor_sessions(
                Some(project),
                from,
                until,
                b.measurement.as_str(),
                cursor.as_ref(),
                PAGE,
            )?;
            cursor = rows.last().map(|r| r.session.clone());
            let more = rows.len() == usize::from(PAGE);
            for row in rows {
                let session = read
                    .sessions()
                    .session(&row.session)?
                    .ok_or(StorageError::ViewUnavailable)?;
                if session.project_id.as_ref() != Some(project) {
                    return Err(StorageError::ScopeDenied);
                }
                if read
                    .evals()
                    .eval_evidence(project, &session.id, "trial/session-attestation")?
                    .is_some()
                    || !automatic::automatically_eligible(read.runs(), &session)?
                {
                    continue;
                }
                count += 1;
                if count > MAX_SESSIONS {
                    self.coverage.truncated = true;
                    return Ok(());
                }
                let (stratum, attempts, groups) =
                    match exposure(read, project, b, &session, candidate, from, until)? {
                        Exposure::Outside => {
                            self.coverage.excluded_sessions += 1;
                            continue;
                        }
                        Exposure::Unknown => {
                            self.coverage.unknown_sessions += 1;
                            continue;
                        }
                        Exposure::Eligible {
                            stratum,
                            attempts,
                            groups,
                        } => (stratum, attempts, groups),
                    };
                let Some(id) = row.report else {
                    self.coverage.ungraded_sessions += 1;
                    self.partial.push(json!({"session":session.id,"candidate":candidate,"reason":"Awaiting terminal grade"}));
                    self.ungraded.push(session.id);
                    continue;
                };
                let grade = read
                    .evals()
                    .eval_run(&id)?
                    .ok_or(StorageError::ViewUnavailable)?;
                if grade.project_id.as_ref() != Some(project) || grade.session_id != session.id {
                    return Err(StorageError::ScopeDenied);
                }
                let report = stored_report(grade.report)?;
                let passed = match report.outcome {
                    EvalOutcome::Passed => true,
                    EvalOutcome::Failed | EvalOutcome::BudgetExhausted => false,
                    _ => {
                        self.coverage.ungraded_sessions += 1;
                        self.partial.push(json!({"session":session.id,"report":id,"outcome":report.outcome,"candidate":candidate}));
                        continue;
                    }
                };
                if report.coverage.ungraded.get() != 0 {
                    self.partial.push(json!({"session":session.id,"report":id,"outcome":report.outcome,"candidate":candidate,"reason":"Incomplete grade coverage"}));
                    self.coverage.ungraded_sessions += 1;
                    continue;
                }
                let partial = |reason: &str, resource: Option<u64>| json!({"session":session.id,"candidate":candidate,"report":id,"passed":passed,"resource":resource,"reason":reason});
                let Some(graded) = read.evals().eval_evidence(project, &id, economics::KEY)? else {
                    self.partial
                        .push(partial("Task economics unavailable", None));
                    self.coverage.unknown_sessions += 1;
                    continue;
                };
                let task = session
                    .root_id
                    .as_ref()
                    .map_or(&session.id, |r| &r.0)
                    .as_str();
                if graded["taskId"] != task
                    || graded["reportId"] != json!(id)
                    || graded["sourceWatermark"] != json!(report.source_watermark)
                {
                    self.partial.push(partial(
                        "Task binding differs",
                        resource(&graded, b.limits.resource).map(|(cost, _)| cost),
                    ));
                    self.coverage.unknown_sessions += 1;
                    continue;
                }
                // A grade taken while a sibling still ran retains the task as it stood then.
                // Once the task has settled, assess all of it; the grade keeps its snapshot.
                let usage = if resource(&graded, b.limits.resource).is_some()
                    && physical(&graded) == attempts
                {
                    graded
                } else if let Some(settled) = match settled_tasks.get(task) {
                    Some(settled) => Option::clone(settled),
                    None => {
                        let settled = economics::settled(read, &session)?;
                        settled_tasks.insert(task.to_owned(), settled.clone());
                        settled
                    }
                } && settled["taskId"] == task
                {
                    settled
                } else {
                    self.partial
                        .push(partial("Task was still running or unsettled", None));
                    self.coverage.unknown_sessions += 1;
                    continue;
                };
                let Some((cost, basis)) = resource(&usage, b.limits.resource) else {
                    self.partial
                        .push(partial("Resource unavailable or incomparable", None));
                    self.coverage.unknown_sessions += 1;
                    continue;
                };
                if attempts != physical(&usage) {
                    self.partial
                        .push(partial("Task binding differs", Some(cost)));
                    self.coverage.unknown_sessions += 1;
                    continue;
                }
                let case = self.cases.entry(task.to_owned()).or_insert_with(|| Case {
                    task: task.into(),
                    groups,
                    quality_measure: "Approved production suite",
                    candidate,
                    stratum: stratum.clone(),
                    reports: vec![],
                    passed: true,
                    resource: cost,
                    price_basis: basis.clone(),
                    attempts: attempts.clone(),
                });
                if case.candidate != candidate
                    || case.stratum != stratum
                    || case.resource != cost
                    || case.price_basis != basis
                    || case.attempts != attempts
                {
                    self.gaps
                        .insert("One task has conflicting cost, cohort or exposure records");
                }
                case.reports.push(id);
                case.passed &= passed;
            }
            if !more {
                return Ok(());
            }
        }
    }
}

impl Population {
    fn assess(&mut self, limits: &Limits) -> (bool, Vec<Value>) {
        let mut groups: BTreeMap<_, [Vec<&Case>; 2]> = BTreeMap::new();
        for case in self.cases.values() {
            let i = usize::from(case.candidate);
            groups
                .entry((&case.stratum, &case.price_basis))
                .or_default()[i]
                .push(case);
            if case.candidate {
                self.coverage.candidate_tasks += 1;
            } else {
                self.coverage.baseline_tasks += 1;
            }
        }
        if groups.is_empty() {
            self.gaps.insert("No comparable terminal tasks");
        }
        if self.coverage.truncated {
            self.gaps
                .insert("Production window exceeded the session limit");
        }
        if self.coverage.unknown_sessions != 0 {
            self.gaps
                .insert("Missing, mixed or incompatible task cost or delivery receipts");
        }
        if self.coverage.ungraded_sessions != 0 {
            self.gaps.insert("Incomplete terminal grades");
        }
        let mut strata = Vec::new();
        let mut harmed = false;
        let mut weighted_loss = 0.0;
        let mut weighted_lower_loss = 0.0;
        // Simultaneous one-sided bounds for the two outcomes in each observed stratum.
        let alpha = (1. - limits.confidence) / (2 * groups.len().max(1)) as f64;
        for ((key, basis), [base, test]) in groups {
            let counts = [base.len(), test.len()];
            let workflows = base.first().or(test.first()).map(|c| &c.groups);
            if counts.iter().any(|n| *n < limits.min_pairs) {
                self.gaps
                    .insert("Too few independent tasks in a matching context");
                strata.push(
                    json!({"context":key,"groups":workflows,"priceBasis":basis,"counts":counts}),
                );
                continue;
            }
            let means = |group: &[&Case]| {
                let n = group.len() as f64;
                (
                    group.iter().filter(|c| c.passed).count() as f64 / n,
                    group.iter().map(|c| c.resource as f64).sum::<f64>() / n,
                )
            };
            let (p0, c0) = means(&base);
            let (p1, c1) = means(&test);
            let half =
                (0.5 * (1. / alpha).ln() * (1. / (counts[0] as f64) + 1. / (counts[1] as f64)))
                    .sqrt();
            let loss = p0 - p1;
            let increase = c1 - c0;
            let lower_loss = loss - half;
            let cap = u64::from(limits.max_resource);
            let above_cap = |group: &[&Case]| group.iter().filter(|c| c.resource > cap).count();
            let cap_counts = [above_cap(&base), above_cap(&test)];
            // The preregistered range supports the mean bound only when both
            // cohorts stay within it. A new cap violation is directly observed.
            let lower_increase =
                (cap_counts == [0, 0]).then(|| increase - half * f64::from(limits.max_resource));
            let cap_harm = cap_counts[0] == 0 && cap_counts[1] > 0;
            let weight = counts[0] as f64 / self.coverage.baseline_tasks as f64;
            weighted_loss += weight * loss;
            weighted_lower_loss += weight * lower_loss;
            let quality_harm = lower_loss > limits.subgroup_noninferiority;
            let cost_harm =
                cap_harm || lower_increase.is_some_and(|n| n > limits.max_mean_increase);
            harmed |= quality_harm || cost_harm;
            strata.push(json!({"context":key,"groups":workflows,"priceBasis":basis,"counts":counts,"baselinePassRate":p0,"candidatePassRate":p1,
                "qualityLoss":loss,"qualityLossLowerBound":lower_loss,"baselineMeanResource":c0,"candidateMeanResource":c1,
                "resourceIncrease":increase,"resourceIncreaseLowerBound":lower_increase,"aboveResourceCap":cap_counts,
                "resourceCapRegressed":cap_harm,"qualityRegressed":quality_harm,"costRegressed":cost_harm}));
        }
        if self.gaps.is_empty() {
            let overall_harm = weighted_lower_loss > limits.quality_noninferiority;
            strata.push(json!({"context":"overall","weighting":"baseline task mix","qualityLoss":weighted_loss,
                "qualityLossLowerBound":weighted_lower_loss,"qualityRegressed":overall_harm}));
            harmed |= overall_harm;
        }
        (harmed && self.gaps.is_empty(), strata)
    }
}

pub fn observe(read: &dyn ReadSnapshot, a: &Adoption) -> Result<Option<Sample>, StorageError> {
    let project = a.scope.project_id().ok_or(StorageError::ScopeDenied)?;
    let b: Binding = serde_json::from_value(a.event.payload["evidence"]["optimization"].clone())
        .map_err(|_| invalid("invalid optimization adoption"))?;
    if !b.active(read.evals(), project)? {
        return Ok(None);
    }
    let mut duration = read
        .stamp()
        .now_ms
        .saturating_sub(a.event.created_at_ms)
        .clamp(0, WEEK)
        .min(a.event.created_at_ms);
    let mut suite = None;
    for current in applicable_suites(read, &a.scope, &a.subject.subject)? {
        if current.measurement.binding()? == b.measurement {
            suite = Some(current);
            break;
        }
    }
    let (mut pop, before, after) = loop {
        let before = a.event.created_at_ms.saturating_sub(duration);
        let after = read.stamp().now_ms.saturating_sub(duration);
        let mut pop = Population::default();
        if read.running_image().as_ref() != Some(&b.build) {
            pop.gaps
                .insert("The running build differs from the adopted build");
        }
        if suite.is_some() {
            for (candidate, from, until) in [
                (false, before, a.event.created_at_ms),
                (true, after, read.stamp().now_ms),
            ] {
                if b.scope
                    .groups
                    .iter()
                    .any(|g| g.phase.as_str() != "dreaming")
                {
                    pop.load(read, project, &b, candidate, from, until)?;
                }
                if b.scope
                    .groups
                    .iter()
                    .any(|g| g.phase.as_str() == "dreaming")
                {
                    pop.dream_runs(read, project, &b, candidate, from, until)?;
                }
            }
        } else {
            pop.gaps
                .insert("The approved measurement is no longer active");
        }
        if !pop.coverage.truncated || duration <= 1 {
            break (pop, before, after);
        }
        duration /= 2;
    };
    let incompatible = !pop.gaps.is_empty();
    let (regressed, strata) = pop.assess(&b.limits);
    let has_observations = !pop.cases.is_empty()
        || pop.coverage.unknown_sessions > 0
        || pop.coverage.ungraded_sessions > 0
        || pop.coverage.truncated;
    let confounded = incompatible || (has_observations && !pop.gaps.is_empty());
    let mut body = json!({"adoption":a.event.id,"project":project,"run":b.run,"source":b.source,"revision":b.revision,"scope":b.scope,
        "route":b.route,"build":b.build,"baseline":b.baseline,"measurement":b.measurement,"resource":b.limits.resource,"limits":b.limits,
        "coverage":pop.coverage,"hasObservations":has_observations,"confounded":confounded,"regressed":regressed,
        "limitations":pop.gaps,"partialCases":pop.partial,"strata":strata,"cases":pop.cases.values().collect::<Vec<_>>()});
    let identity =
        canonical_digest(&body).map_err(|_| invalid("production optimization evidence digest"))?;
    if pop.ungraded.is_empty()
        && latest_optimization(read.evals(), project, &b.run)?
            .is_some_and(|p| p["identity"] == identity)
    {
        return Ok(None);
    }
    body["identity"] = json!(identity);
    body["windows"] =
        json!({"baseline":[before,a.event.created_at_ms],"candidate":[after,read.stamp().now_ms]});
    Ok(Some(Sample {
        suite,
        ungraded: pop.ungraded,
        body,
    }))
}

pub fn publish(
    tx: &mut dyn WriteTransaction,
    a: &Adoption,
    sample: Sample,
) -> Result<(), StorageError> {
    let project = a.scope.project_id().ok_or(StorageError::ScopeDenied)?;
    let b: Binding = serde_json::from_value(a.event.payload["evidence"]["optimization"].clone())
        .map_err(|_| invalid("invalid optimization adoption"))?;
    if !b.active(tx.evals(), project)? {
        return Ok(());
    }
    let (index, previous) = applicability::evidence_head(|i| {
        tx.evals().eval_evidence(project, &b.run, &summary_key(i))
    })?;
    if previous
        .as_ref()
        .is_some_and(|p| p["identity"] == sample.body["identity"])
    {
        return Ok(());
    }
    let next = index.checked_add(1).ok_or(StorageError::ViewUnavailable)?;
    let mut retained = sample.body.clone();
    if retained.to_string().len() > MAX_EVAL_REPORT_BYTES {
        let mut pages = json!({});
        for field in ["cases", "partialCases", "strata"] {
            let rows = retained
                .as_object_mut()
                .and_then(|m| m.remove(field))
                .ok_or(StorageError::ViewUnavailable)?;
            let rows = rows.as_array().ok_or(StorageError::ViewUnavailable)?;
            // At most 1,000 session report IDs appear in an arm. Keeping 32 rows
            // together fits the evidence-row limit even at maximum ID length.
            for (page, group) in rows.chunks(32).enumerate() {
                tx.evals().insert_eval_evidence(&EvalEvidence {
                    run_id: b.run.clone(),
                    project_id: project.clone(),
                    key: format!("{}/{field}/{page}", summary_key(next)),
                    body: json!(group),
                    calibration: None,
                })?;
            }
            pages[field] = json!(rows.len().div_ceil(32));
        }
        retained["detailPages"] = pages;
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        run_id: b.run.clone(),
        project_id: project.clone(),
        key: summary_key(next),
        body: retained,
        calibration: None,
    })?;
    if sample.body["regressed"] == true && sample.body["confounded"] == false {
        production_scope::record_feedback(tx, project, &b.run, &sample.body)?;
        if previous.is_some_and(|p| p["regressed"] == true && p["confounded"] == false) {
            return Ok(());
        }
        let source = canonical_digest(&json!([a.event.id, next]))
            .map_err(|_| invalid("optimization notice identity"))?;
        notifications::publish(tx,&NotificationDraft{
            source:format!("optimization-regression-{source}"),category:notifications::FAILURE.into(),decision_id:None,project_id:Some(project.clone()),
            root_id:None,title:format!("Optimization regression in {}",a.subject.subject.name.0),
            body:"Comparable production tasks exceeded the approved quality or cost limit. Review the evidence and scoped rollback in Decisions.".into(),
            links:vec![NotificationLink{kind:BoundedText("optimizationReview".into()),target_id:Some(b.run),url:None,artifact:None,project_id:Some(project.clone())}],
            requires_input:true,priority:1,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::meter::InputSemantics;

    fn limits() -> Limits {
        Limits {
            resource: Resource::Calls,
            max_resource: 10,
            max_mean_increase: 0.5,
            min_saving: 1.,
            min_quality_gain: 0.01,
            quality_noninferiority: 0.1,
            subgroup_noninferiority: 0.1,
            confidence: 0.95,
            min_pairs: 2,
        }
    }

    fn population() -> Population {
        let mut p = Population::default();
        for i in 0..128 {
            let candidate = i % 2 == 0;
            let task = format!("task-{i}");
            p.cases.insert(
                task.clone(),
                Case {
                    task,
                    groups: vec![],
                    quality_measure: "Approved production suite",
                    candidate,
                    stratum: "same".into(),
                    reports: vec![],
                    passed: !candidate,
                    resource: if candidate { 10 } else { 1 },
                    price_basis: None,
                    attempts: BTreeSet::new(),
                },
            );
        }
        p
    }
    #[test]
    fn quality_and_whole_task_cost_harm_require_comparable_independent_tasks() {
        let (harm, strata) = population().assess(&limits());
        assert!(harm);
        assert_eq!(strata[0]["qualityRegressed"], true);
        assert_eq!(strata[0]["costRegressed"], true);
        let mut p = population();
        p.coverage.unknown_sessions = 1;
        assert!(!p.assess(&limits()).0);
        let mut p = population();
        for case in p.cases.values_mut().filter(|c| c.candidate) {
            case.stratum = "other model or revision".into();
        }
        assert!(!p.assess(&limits()).0);
    }
    #[test]
    fn resource_cap_violations_use_comparable_baselines_and_disable_the_mean_bound() {
        let mut p = population();
        for case in p.cases.values_mut() {
            case.passed = true;
            if case.candidate {
                case.resource = 11;
            }
        }
        let (harm, strata) = p.assess(&limits());
        assert!(harm);
        assert_eq!(strata[0]["aboveResourceCap"], json!([0, 64]));
        assert_eq!(strata[0]["resourceCapRegressed"], true);
        assert_eq!(strata[0]["candidateMeanResource"], 11.);
        assert!(strata[0]["resourceIncreaseLowerBound"].is_null());

        let mut p = population();
        for case in p.cases.values_mut() {
            case.passed = true;
            case.resource = 11;
        }
        let (harm, strata) = p.assess(&limits());
        assert!(!harm);
        assert_eq!(strata[0]["aboveResourceCap"], json!([64, 64]));
        assert!(strata[0]["resourceIncreaseLowerBound"].is_null());
    }

    #[test]
    fn priced_context_changes_with_the_attempt_tariff_or_override() {
        let row = |kind: &str, ttl: Option<i64>, amount: &str| {
            json!({"upstream_model_id":"up","service_tier":"Standard","context_lower_exclusive":null,"context_upper_inclusive":null,
                "modality":"Text","charge_kind":kind,"cache_ttl_seconds":ttl,"unit":"Token","units":1_000_000,"amount_usd":amount,
                "region":null,"endpoint_profile":null})
        };
        let mut admitted: AdmittedSnapshot = serde_json::from_value(json!({
            "admission_key":"request","intent_digest":"a",
            "quote":{"classification":"ConfiguredEstimate","currency":"USD","connection_revision":1,
                "rates":{"input_usd_per_million":"1","cache_read_usd_per_million":"0.1","cache_writes":[
                    {"ttl_ms":300_000,"usd_per_million":"1.25"},{"ttl_ms":3_600_000,"usd_per_million":"2"}]},
                "tariffs":[row("Input",None,"1"),row("CacheRead",None,"0.1"),row("CacheWrite",Some(300),"1.25"),row("CacheWrite",Some(3600),"2")]},
            "query":{"catalog_model_id":"model","connection_id":"conn","endpoint_profile":"AnthropicMessages","required_modalities":["Text"]},
            "price_generation":1,"override_revision":1,
            "pricing":{"input_semantics":"Disjoint","cache_read_possible":false,"cache_write_possible":false},
            "selection":{"Conversation":{"intent":{"kind":"DevWorksAuto"},"effort":"Default","required_capabilities":[]}},
            "admitted_boot_id":"boot","cache_diagnostics":[]
        }))
        .unwrap();
        let original = pricing_binding(&admitted).unwrap();
        admitted.price_generation += 1;
        assert_eq!(pricing_binding(&admitted).unwrap(), original);
        // A stable Anthropic prefix admits cache traffic and quotes only its lifetime's writes.
        let mut cached = admitted.clone();
        cached.pricing.cache_read_possible = true;
        cached.pricing.cache_write_possible = true;
        cached.pricing.cache_write_ttl_ms = Some(300_000);
        cached.query.cache_write_ttl_ms = Some(300_000);
        cached.quote.tariffs.pop();
        let rates = cached.quote.rates.as_mut().unwrap();
        rates.cache_writes.pop();
        rates.cache_write_usd_per_million = Some("1.25".into());
        assert_eq!(pricing_binding(&cached).unwrap(), original);
        let mut semantics = admitted.clone();
        semantics.pricing.input_semantics = InputSemantics::Inclusive;
        assert_ne!(pricing_binding(&semantics).unwrap(), original);
        let mut publication = admitted.clone();
        publication.quote.price_revision = Some(2);
        assert_ne!(pricing_binding(&publication).unwrap(), original);
        admitted.quote.rates.as_mut().unwrap().input_usd_per_million = Some("2".into());
        assert_ne!(pricing_binding(&admitted).unwrap(), original);
        admitted.quote.rates.as_mut().unwrap().input_usd_per_million = Some("1".into());
        admitted.override_revision += 1;
        assert_ne!(pricing_binding(&admitted).unwrap(), original);
    }

    #[test]
    fn unknown_and_mixed_price_do_not_supply_zero_cost() {
        let mut usage = json!({"totals":{"calls":2,"inputTokens":3,"outputTokens":2,"priceBasis":"Mixed","pricedMicroUsd":0},"attributionComplete":true});
        assert_eq!(resource(&usage, Resource::PricedMicroUsd), None);
        assert_eq!(resource(&usage, Resource::Tokens), Some((5, None)));
        usage["attributionComplete"] = json!(false);
        assert_eq!(resource(&usage, Resource::Calls), None);
    }
}
