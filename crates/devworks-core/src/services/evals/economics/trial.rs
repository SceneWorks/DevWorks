//! Accounted physical attempts for retained trial arms and rubric judge votes.
use super::{Expense, summarize};
use crate::{
    context::InvocationContext,
    fingerprint::canonical_digest,
    operations::evals::SuiteRunEvidenceInput,
    ports::storage::{ReadSnapshot, StorageError, StoredInferenceAttempt},
    protocol::{
        ActorId, Id, ProjectId,
        records::{EvalOutcome, EvalSuiteEvidenceKind},
    },
    services::{
        evals::{invalid, rubric, suite_run_evidence, trial},
        kernel::Failure,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Read from the same scope, run and retained evidence member used by suite inspection.
pub fn for_evidence(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteRunEvidenceInput,
) -> Result<Value, StorageError> {
    let run = suite_run_evidence::visible_run(read, ctx, input).map_err(Failure::into_storage)?;
    let mut report = match input.evidence_kind {
        EvalSuiteEvidenceKind::Trial => {
            let receipt = suite_run_evidence::trial_receipt(
                read.evals(),
                &input.project_id,
                &run,
                &input.evidence_id,
            )
            .map_err(Failure::into_storage)?;
            arm(read, &receipt)
        }
        EvalSuiteEvidenceKind::Rubric => {
            let (manifest, index) = suite_run_evidence::rubric_manifest(read.evals(), &run, input)
                .map_err(Failure::into_storage)?;
            judges(
                read,
                &manifest,
                input.instance_index.as_ref().map(|_| index),
            )
        }
        EvalSuiteEvidenceKind::RecordedSession => Err(invalid("expected a trial or rubric")),
    }?;
    report["suite"] = json!({
        "id":run.plan.request.suite_id,"revision":run.plan.request.suite_revision,"runId":run.id,
    });
    Ok(report)
}

struct Attribution<'a> {
    read: &'a dyn ReadSnapshot,
    project: &'a ProjectId,
    owner: &'a ActorId,
    attempts: BTreeMap<String, StoredInferenceAttempt>,
    gaps: Vec<String>,
}

impl<'a> Attribution<'a> {
    fn new(read: &'a dyn ReadSnapshot, project: &'a ProjectId, owner: &'a ActorId) -> Self {
        Self {
            read,
            project,
            owner,
            attempts: BTreeMap::new(),
            gaps: Vec::new(),
        }
    }

    fn owned_attempt(&self, id: &Id) -> Result<Option<StoredInferenceAttempt>, StorageError> {
        let row = self.read.usage().inference_attempt(id)?;
        if row.as_ref().is_some_and(|row| {
            row.project_id.as_ref() != Some(self.project)
                || row.actor_id != *self.owner
                || row.attempt_id != *id
        }) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(row)
    }

    fn request(
        &mut self,
        request: &Id,
        retained: Option<&Id>,
    ) -> Result<BTreeSet<String>, StorageError> {
        let mut ids = BTreeSet::new();
        let operation = if let Some(route) = self.read.router().route_request(request)? {
            if route.project_id.as_ref() != Some(self.project) || route.request_id != *request {
                return Err(StorageError::ScopeDenied);
            }
            self.read.operations().operation(&route.operation_id)?
        } else {
            None
        };
        if let Some(operation) = operation {
            for entry in operation.attempts {
                let id = entry.id.0;
                let Some(attempt) = self.owned_attempt(&id)? else {
                    self.gaps
                        .push(format!("Missing physical attempt {}", id.as_str()));
                    continue;
                };
                if attempt.request_id != *request || attempt.operation_id != operation.id {
                    return Err(StorageError::ScopeDenied);
                }
                ids.insert(id.as_str().to_owned());
                self.attempts.insert(id.as_str().to_owned(), attempt);
            }
        }
        if ids.is_empty() {
            self.gaps
                .push(format!("Missing request history for {}", request.as_str()));
        }
        if let Some(id) = retained.filter(|id| !ids.contains(id.as_str())) {
            if let Some(attempt) = self.owned_attempt(id)? {
                if attempt.request_id != *request {
                    return Err(StorageError::ScopeDenied);
                }
                self.attempts.insert(id.as_str().to_owned(), attempt);
                ids.insert(id.as_str().to_owned());
            }
            self.gaps.push(format!(
                "Attempt {} is absent from its request history",
                id.as_str()
            ));
        }
        Ok(ids)
    }

    fn managed_effect(
        &mut self,
        managed: &trial::ManagedTrialEvidence,
        effect: &trial::ManagedTrialEffect,
    ) -> Result<BTreeSet<String>, StorageError> {
        let prefix = format!("managed/effect/{}", effect.request.as_str());
        let key = &managed.profile;
        if key.project != *self.project {
            return Err(StorageError::ScopeDenied);
        }
        let profile = json!(key);
        let child = json!(managed.child_store);
        let result = self.read.evals().eval_evidence(
            self.project,
            &key.campaign,
            &format!("{prefix}/result"),
        )?;
        if let Some(result) = result {
            if canonical_digest(&result).ok().as_deref() != Some(effect.receipt_digest.as_str())
                || result["profile"] != profile
                || result["child"] != child
                || result["request"] != json!(effect.request)
                || result["attempt"] != json!(effect.attempt)
                || result["effect"] != json!(effect.effect)
            {
                return Err(StorageError::ScopeDenied);
            }
        } else {
            self.gaps.push(format!(
                "Missing managed effect receipt {}",
                effect.request.as_str()
            ));
        }

        // Recovery can give one logical effect several native reservation request IDs.
        // The immutable claims identify those requests without re-deriving IDs.
        let mut ids = BTreeSet::new();
        for number in 0..=u16::MAX {
            let claim = if number == 0 {
                format!("{prefix}/claim")
            } else {
                format!("{prefix}/claim/{number}")
            };
            let Some(claim) =
                self.read
                    .evals()
                    .eval_evidence(self.project, &key.campaign, &claim)?
            else {
                break;
            };
            if claim["profile"] != profile || claim["child"] != child {
                return Err(StorageError::ScopeDenied);
            }
            let attempt: Id = serde_json::from_value(claim["attempt"].clone())
                .map_err(|_| invalid("invalid managed claim attempt"))?;
            let request: Id = serde_json::from_value(claim["request"].clone())
                .map_err(|_| invalid("invalid managed claim request"))?;
            ids.extend(self.request(&request, Some(&attempt))?);
            if attempt == effect.attempt {
                return Ok(ids);
            }
        }
        self.gaps.push(format!(
            "Incomplete reservation history for {}",
            effect.request.as_str()
        ));
        if let Some(row) = self.owned_attempt(&effect.attempt)? {
            ids.extend(self.request(&row.request_id, Some(&effect.attempt))?);
        }
        Ok(ids)
    }

    fn finish(
        self,
        expense: Expense,
        tools: Option<u64>,
        elapsed_ms: Option<i64>,
        passed: Option<bool>,
    ) -> Result<Value, StorageError> {
        let rows = self
            .attempts
            .into_values()
            .map(|row| (row, expense))
            .collect();
        summarize(self.read, rows, tools, elapsed_ms, passed, self.gaps)
    }
}

fn sandbox_tool_attempts(step: &trial::TrialStepEvidence) -> u64 {
    if let Some(results) = step.observation["guardedResults"].as_array() {
        return results.len() as u64;
    }
    u64::from(step.action.as_object().is_some_and(|action| {
        action.len() == 2
            && action.get("operation").and_then(Value::as_str).is_some()
            && action.contains_key("arguments")
    }))
}

/// Count actual sandbox reads at the turn that performed them, including the last turn.
/// Equal requests can be required verification, so this records repeated reads without
/// attributing their cause or claiming their cost could have been avoided.
#[derive(Default)]
struct SandboxReads {
    seen: BTreeSet<String>,
    attempts: u64,
    successful: u64,
    bytes: u64,
    recovery_actions: u64,
}

impl SandboxReads {
    fn observe(&mut self, step: &trial::TrialStepEvidence, delivery: &mut Value) {
        let action = &step.action;
        let result = &step.observation;
        if let (Some(actions), Some(outcomes)) = (
            action["actions"].as_array(),
            result["guardedResults"].as_array(),
        ) {
            let (before, bytes) = (self.attempts, self.bytes);
            for (call, receipt) in actions.iter().zip(outcomes) {
                self.observe_one(call, &receipt["observation"], &mut json!({}));
            }
            delivery["refetchReads"] = json!(self.attempts - before);
            delivery["refetchBytes"] = json!(self.bytes - bytes);
            return;
        }
        self.observe_one(action, result, delivery);
    }
    fn observe_one(&mut self, action: &Value, result: &Value, delivery: &mut Value) {
        let describe = action
            .as_object()
            .is_some_and(|v| v.len() == 1 && v.get("describe").is_some_and(Value::is_string));
        let query = action.get("operation").is_some_and(Value::is_string)
            && action.get("arguments").is_some()
            && (matches!(result["kind"].as_str(), Some("Result" | "Rejected"))
                && result.get("queryId").is_some()
                || (action["operation"] == "process.execute"
                    && action
                        .pointer("/arguments/spec/executableRef")
                        .and_then(Value::as_str)
                        == Some("read-file")));
        let repeat = (query || describe)
            && !self
                .seen
                .insert(crate::fingerprint::canonical_digest_or_text(action));
        // Earlier trial evidence called the optional explicit recovery byte count refetchBytes.
        let recovery = action.get("recover").and_then(|_| {
            delivery
                .get("recoveryActionBytes")
                .unwrap_or(&delivery["refetchBytes"])
                .as_u64()
        });
        let succeeded = result.get("error").is_none()
            && (result["kind"] == "Result"
                || result
                    .pointer("/receipt/decision/kind")
                    .and_then(Value::as_str)
                    == Some("Applied")
                || (describe && result.get("schema").is_some()));
        let bytes = recovery.unwrap_or_else(|| {
            if repeat && succeeded {
                result.to_string().len() as u64
            } else {
                0
            }
        });
        let refetch = repeat || recovery.is_some();
        self.attempts += u64::from(refetch);
        self.successful += u64::from(bytes > 0);
        self.bytes = self.bytes.saturating_add(bytes);
        self.recovery_actions += u64::from(recovery.is_some());
        delivery["refetchReads"] = json!(u64::from(refetch));
        delivery["refetchBytes"] = json!(bytes);
        delivery["recoveryReads"] = json!(u64::from(recovery.is_some()));
        delivery["recoveryBytes"] = json!(recovery.unwrap_or(0));
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrialEconomics {
    elapsed_ms: Option<u64>,
    managed_tools: Option<u64>,
    context_delivery: Option<Vec<Value>>,
}

pub(in crate::services::evals) fn arm(
    read: &dyn ReadSnapshot,
    receipt: &trial::TrialReceipt,
) -> Result<Value, StorageError> {
    let measured = read
        .evals()
        .eval_evidence(&receipt.project, &receipt.id, "trial/economics-v1")?
        .map(serde_json::from_value::<TrialEconomics>)
        .transpose()
        .map_err(|_| invalid("invalid trial economics evidence"))?
        .unwrap_or_default();
    let elapsed = measured.elapsed_ms.and_then(|ms| i64::try_from(ms).ok());
    let mut attribution = Attribution::new(read, &receipt.project, &receipt.owner);
    let mut managed_links = BTreeMap::new();
    let mut tools = (!receipt.steps.is_empty()).then_some(0u64);
    if let Some(managed) = &receipt.managed {
        for effect in &managed.effects {
            let ids = attribution.managed_effect(managed, effect)?;
            managed_links.insert(effect.request.as_str(), ids);
        }
        tools = measured.managed_tools;
    }
    let mut deliveries: BTreeMap<_, _> = measured
        .context_delivery
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| Some((entry.get("requestId")?.as_str()?.to_owned(), entry)))
        .collect();
    let mut context_entries = Vec::new();
    let mut reads = SandboxReads::default();
    // Actor tool use can appear in native tool-call frames or as a sandbox action.
    let mut steps = Vec::new();
    for id in &receipt.steps {
        let Some(step) = trial::load_step(read.evals(), &receipt.project, &receipt.id, id)? else {
            tools = None;
            attribution
                .gaps
                .push(format!("Missing trial step {}", id.as_str()));
            continue;
        };
        let (request, ids) = match &step.inference {
            Some(inference) if managed_links.contains_key(inference.request.as_str()) => (
                &inference.request,
                managed_links[inference.request.as_str()].clone(),
            ),
            Some(inference) if inference.request != *id => {
                tools = None;
                attribution
                    .gaps
                    .push("Managed trial effect history unavailable".into());
                let ids = if let Some(row) = attribution.owned_attempt(&inference.attempt)? {
                    attribution.request(&row.request_id, Some(&inference.attempt))?
                } else {
                    BTreeSet::new()
                };
                (&inference.request, ids)
            }
            Some(inference) => (id, attribution.request(id, Some(&inference.attempt))?),
            None if receipt.managed.is_some() => (id, BTreeSet::new()),
            None => (id, attribution.request(id, None)?),
        };
        tools = tools.and_then(|count| count.checked_add(sandbox_tool_attempts(&step)));
        if receipt.managed.is_none() {
            let mut entry = deliveries.remove(id.as_str()).unwrap_or_else(|| {
                json!({
                    "requestId":id,"turn":step.turn,"delivery":{}
                })
            });
            reads.observe(&step, &mut entry["delivery"]);
            context_entries.push(entry);
        }
        steps.push(json!({"stepId":id,"turn":step.turn,"requestId":request,"attemptIds":ids}));
    }
    let (_, outcome) = suite_run_evidence::trial_outcome(receipt);
    let passed = match outcome {
        EvalOutcome::Passed => Some(true),
        EvalOutcome::Failed => Some(false),
        _ => None,
    };
    let tools = tools.and_then(|count| count.checked_add(reads.recovery_actions));
    let mut report = attribution.finish(Expense::Actor, tools, elapsed, passed)?;
    if !context_entries.is_empty() {
        report["contextDelivery"] = json!(context_entries);
        report["contextRefetches"] = json!({"attempts":reads.attempts,"successful":reads.successful,
            "bytes":reads.bytes,"ordinaryRereads":reads.attempts-reads.recovery_actions,
            "recoveryActions":reads.recovery_actions});
    }
    report["trial"] = json!({
        "id":receipt.id,"subject":receipt.subject,"subjectRevision":receipt.subject_revision,
        "checkId":receipt.check_id,"caseDigest":receipt.case_identity,"repetition":receipt.repetition,
        "measurementDigest":receipt.measurement,"outcome":outcome,
        "requestedModelId":receipt.configuration.requested_model,
        "elapsedSource":elapsed.map(|_| "Execution that committed the receipt, including recovery"),
        "arm":receipt.managed.as_ref().map(|m|json!(m.profile.arm)).or_else(||receipt.build.as_ref().map(|b|json!(b.role))),
        "steps":steps,"managedEffects":managed_links,
    });
    Ok(report)
}

fn judges(
    read: &dyn ReadSnapshot,
    manifest: &rubric::Manifest,
    selected: Option<usize>,
) -> Result<Value, StorageError> {
    let run = &manifest.run;
    let mut attribution = Attribution::new(read, &run.project, &manifest.owner);
    let mut instances = Vec::new();
    for index in (0..run.sample.len()).filter(|i| selected.is_none_or(|s| *i == s)) {
        let mut votes = Vec::new();
        for ordinal in 0..run.rubric.judge.votes {
            let request = manifest.request(index, ordinal)?;
            let retained = rubric::recorded::<rubric::Vote>(
                read.evals(),
                &run.project,
                &run.id,
                &rubric::vote_key(index, ordinal),
            )?;
            if retained
                .as_ref()
                .is_some_and(|vote| vote.request != request)
            {
                return Err(StorageError::ScopeDenied);
            }
            let ids = attribution.request(&request, retained.as_ref().map(|vote| &vote.attempt))?;
            votes.push(json!({"ordinal":ordinal,"requestId":request,"attemptIds":ids}));
        }
        instances
            .push(json!({"index":index,"instanceId":manifest.instance(index)?.id,"votes":votes}));
    }
    let mut report = attribution.finish(Expense::Judge, None, None, None)?;
    report["rubric"] = json!({
        "id":run.rubric.id,"revision":run.rubric.revision,"runId":run.id,
        "instances":instances,
    });
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_timing_records_keep_missing_tool_counts_unknown() {
        let receipt: TrialEconomics = serde_json::from_value(json!({"elapsedMs":17})).unwrap();
        assert_eq!(receipt.elapsed_ms, Some(17));
        assert_eq!(receipt.managed_tools, None);
        let receipt: TrialEconomics =
            serde_json::from_value(json!({"elapsedMs":0,"managedTools":0})).unwrap();
        assert_eq!(receipt.elapsed_ms, Some(0));
        assert_eq!(receipt.managed_tools, Some(0));
    }

    #[test]
    fn repeated_sandbox_reads_and_final_recovery_are_counted_in_both_arms() {
        let mut step = trial::TrialStepEvidence {
            id: Id::new("step").unwrap(),
            run: Id::new("run").unwrap(),
            turn: 1,
            action: json!({"operation":"skills.read","arguments":{"id":"a"}}),
            observation: json!({"kind":"Result","queryId":"q","result":{"value":"text"}}),
            resolved: vec![],
            inference: None,
        };
        for candidate in [false, true] {
            let mut reads = SandboxReads::default();
            let mut first = json!({});
            reads.observe(&step, &mut first);
            assert_eq!(first["refetchReads"], 0);
            let mut repeated = json!({});
            reads.observe(&step, &mut repeated);
            assert_eq!(repeated["refetchReads"], 1);
            assert_eq!(repeated["refetchBytes"], step.observation.to_string().len());
            step.action["arguments"]["id"] = json!("b");
            let mut other = json!({});
            reads.observe(&step, &mut other);
            assert_eq!(other["refetchReads"], 0);
            step.action = json!({"recover":{"turn":1}});
            let mut last = if candidate {
                json!({"recoveryActionBytes":42})
            } else {
                json!({})
            };
            reads.observe(&step, &mut last);
            assert_eq!(last["recoveryReads"], u64::from(candidate));
            assert_eq!(reads.attempts, 1 + u64::from(candidate));
            assert_eq!(reads.recovery_actions, u64::from(candidate));
            step.action = json!({"operation":"skills.read","arguments":{"id":"a"}});
        }
    }

    #[test]
    fn counts_sandbox_tool_attempts_without_counting_final_answers_or_descriptions() {
        let mut step = trial::TrialStepEvidence {
            id: Id::new("step").unwrap(),
            run: Id::new("run").unwrap(),
            turn: 1,
            action: json!({"operation":"skills.read","arguments":{}}),
            observation: json!({"error":"tool unavailable"}),
            resolved: vec![json!("first resource"), json!("second resource")],
            inference: None,
        };
        assert_eq!(sandbox_tool_attempts(&step), 1);
        for action in [
            json!({"answer":"done"}),
            json!({"describe":"skills.read"}),
            Value::Null,
        ] {
            step.action = action;
            assert_eq!(sandbox_tool_attempts(&step), 0);
        }
        step.action = json!({"guarded":"a proposal","actions":[{}, {}, {}]});
        assert_eq!(sandbox_tool_attempts(&step), 0);
        step.observation =
            json!({"guardedResults":[{"ordinal":0},{"ordinal":1}],"stopped":"guard not satisfied"});
        assert_eq!(sandbox_tool_attempts(&step), 2);
    }
}
