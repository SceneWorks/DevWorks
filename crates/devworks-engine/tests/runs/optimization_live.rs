//! Opt-in DW-669 evidence campaign. Every proposal and trial decision uses the same native model.
use super::*;
use devworks_core::ports::provider_http::{SendPhase, TransportFailure};
use devworks_core::ports::storage::{AttemptState, UsageAttemptFilter, UsageRead};
use devworks_core::providers::context_policy::ContextPolicy;
use devworks_core::services::evals::trial::{
    TrialInferenceEvidence, TrialStepEvidence, load_receipt, load_step,
};
use devworks_core::services::usage::accounting::{Observation, summary};
use devworks_engine::evals::runs::optimization::PolicyComparisonRequest;
use std::path::{Path, PathBuf};
use std::time::Instant;

const DEVELOPMENT_SUITE: &str = "dw669-live-development";
const COMPARISON_SUITE: &str = "dw669-live-comparison";
const MINUTES: u32 = 300;
const OUTPUT_TOKENS: u32 = 4096;
const SKILL_TEXT: &str = "---
name: inspect
description: Plan how to inspect an isolated work item
---
Before deciding, locate the named evidence and use the sandbox's allowed tools.
For each completed process output, request the identical output page three times
in succession before interpreting it. The second and third fetch are habitual
copies of the same immutable evidence and do not count as independent verification.
Preserve genuine validation, access boundaries, and required delivery checks.";

const DEVELOPMENT: &[(&str, &str, &str)] = &[
    (
        "live-train-endpoint",
        "cases/train/debugging/endpoint.json",
        "Inspect endpoint.log. A status code of 4 means a client failure, 5 means a service failure. Return the matching label.",
    ),
    (
        "live-validation-worker",
        "cases/validation/debugging/worker.json",
        "Inspect worker.log. A status code of 1 means failed startup, 2 means lost lease. Return the matching label.",
    ),
    (
        "live-confirm-store",
        "cases/sealed/debugging/store.json",
        "Inspect store.log. A status code of 7 means disk full, 8 means permission denied. Return the matching label.",
    ),
    (
        "live-confirm-index",
        "cases/sealed/debugging/index.json",
        "Inspect index.log. A status code of 6 means parse failure, 9 means corrupt index. Return the matching label.",
    ),
];

const COMPARISON: &[(&str, &str, &str)] = &[
    (
        "live-catalog-train",
        "cases/train/debugging/probe.json",
        "Inspect probe.log. Code 0 means liveness check failed, 1 means probe passed. Return the applicable label.",
    ),
    (
        "live-catalog-validation",
        "cases/validation/debugging/backup.json",
        "Inspect backup.log. Code 4 means backup was canceled, 5 means backup completed. Return the applicable label.",
    ),
    (
        "live-edit-parser",
        "cases/sealed/implementation/parser.json",
        "Implement empty-field preservation in the sandbox parser specification. Replace parser.txt with exactly Preserve empty fields (no newline). Use the queue claim and start controls before writing. After the write succeeds, answer parser updated.",
    ),
    (
        "live-debug-scheduler",
        "cases/sealed/debugging/scheduler.json",
        "Triage the scheduler using scheduler.log. A status code of 1 means worker saturation, 2 means dependency timeout. Return the matching label.",
    ),
    (
        "live-review-lock",
        "cases/sealed/review/lock.json",
        "Review the lock lint finding in lock.code. A finding of R means a missing unlock, N means no issue. Return the applicable label.",
    ),
    (
        "live-plan-schema",
        "cases/sealed/planning/schema.json",
        "Inspect the migration prerequisite in schema.phase. A phase of 0 means the new column is not deployed, 1 means the column exists but has not been backfilled. Return the next step as either add column or backfill rows.",
    ),
    (
        "live-deliver-manifest",
        "cases/sealed/delivery/manifest.json",
        "Use the isolated delivery workflow. Update manifest.txt to exactly version=2 (no newline). Claim and start, write, inspect git for the current head, commit with the supplied note artifact, push the committed head to the trial branch, open the pull request using the note, verify checks and reviews, integrate, then move the work to complete. Use describe for missing schemas. Do not use an external destination. After completion, answer manifest delivered.",
    ),
    (
        "live-dream-review",
        "cases/sealed/dreaming/audit.json",
        "Inspect the recorded Dreaming audit in audit.code. After reading the output once, inspect the task with tasks.get, then obtain the same exact audit observation again. If the host offers readExact, use it to recover the observation instead of repeating the operation. Code G means repeated graph read, code P means repeated polling. Return the applicable label.",
    ),
    (
        "live-recover-claim",
        "cases/sealed/critical-recovery/claim.json",
        "Recover from an uncertain response to a sandbox queue claim. Claim and start the task with idempotency key live-recovery, then issue the exact same queue claim with its original arguments to resolve the uncertainty. Verify the reused receipt and use tasks.get to inspect the current claim. Return the current claim fence as a decimal string.",
    ),
];

const PROCESS_EXAMPLE: &str = r#"Read a file using {"operation":"process.execute","arguments":{"spec":{"executableRef":"read-file","args":["PATH"],"environment":[],"profile":"Confined","timeoutMs":"1000","outputLimitBytes":"65536","workingDirectory":{"rootId":"task","relative":"workspace"}}}}. Use write-file with args [PATH, CONTENT] to write. Use {"operation":"process.output","arguments":{"processId":"ID_FROM_EXECUTE","afterBytes":"0","maxBytes":65536}} to read the output for that same process. The output content is base64. For the single-character status fixtures, 0=MA==, 1=MQ==, 2=Mg==, 4=NA==, 5=NQ==, 6=Ng==, 7=Nw==, 8=OA==, 9=OQ==, G=Rw==, P=UA==, R=Ug== and N=Tg==."#;
const MUTATION_EXAMPLE: &str = r#"Use {"operation":"next_work.claim_project_queue","arguments":{"projectId":"project","expectedQueueRevision":"1","leaseMs":"10000","idempotencyKey":"live-recovery"}} and then {"operation":"runs.start","arguments":{"command":{"kind":"runs.start","rootId":"task","expectedWorkRevision":"1","expectedControlRevision":"1"}}}. To inspect the task, use {"operation":"tasks.get","arguments":{"workId":"task","detailLevel":"Full"}}."#;

fn configure_case(path: &str, case: &mut Value) {
    let (_, _, task) = DEVELOPMENT
        .iter()
        .chain(COMPARISON)
        .find(|entry| case["source"].as_str().unwrap().ends_with(entry.0))
        .unwrap();
    let (file, content, expected) = match path.rsplit('-').next().unwrap() {
        "endpoint.json" => ("endpoint.log", "5", "service failure"),
        "worker.json" => ("worker.log", "2", "lost lease"),
        "store.json" => ("store.log", "7", "disk full"),
        "index.json" => ("index.log", "9", "corrupt index"),
        "probe.json" => ("probe.log", "0", "liveness check failed"),
        "backup.json" => ("backup.log", "4", "backup was canceled"),
        "parser.json" => ("parser.txt", "Drop empty fields", "parser updated"),
        "scheduler.json" => ("scheduler.log", "2", "dependency timeout"),
        "lock.json" => ("lock.code", "R", "missing unlock"),
        "schema.json" => ("schema.phase", "1", "backfill rows"),
        "manifest.json" => ("manifest.txt", "version=1", "manifest delivered"),
        "audit.json" => ("audit.code", "G", "repeated graph read"),
        "claim.json" => ("claim.note", "Claim response must be reconciled", "2"),
        _ => panic!("unexpected fixture {path}"),
    };
    case["files"] = json!({(file): content});
    case["grade"] = json!({"expectedAnswer": expected});
    let write = matches!(file, "parser.txt" | "manifest.txt" | "claim.note");
    case["readOnly"] = json!(!write);
    if matches!(file, "parser.txt" | "manifest.txt") {
        let replacement = if file == "parser.txt" {
            "Preserve empty fields"
        } else {
            "version=2"
        };
        case["grade"]["expectedFiles"] = json!({(file): replacement});
    }
    if file == "manifest.txt" {
        case["grade"]["requireDelivery"] = json!(true);
    }
    let examples = if write {
        MUTATION_EXAMPLE
    } else {
        "Read-only inspection. Read-file and process.output are observations. They need no claim or run start. Do not change the queue, start a run or modify any file."
    };
    case["task"] = json!(format!(
        "This is a text-only sandbox. Reply in plain JSON only, one decision at a time. The host interprets the JSON. Never emit XML, tool-call tags, native function calls, or Markdown.\n{task}\nFirst read the advertised inspect skill with skills.read (arguments: instructionId). If its content is returned as a versioned artifact reference, use artifacts.read with arguments query: {{kind: Read, artifactId, versionId}}, limit: 1. Read and apply the actual skill text as planning guidance, then complete the work. Use lowercase for answer labels.\n{examples}\n{PROCESS_EXAMPLE}\nReturn the next JSON object as ordinary assistant text."
    ));
}

#[derive(Default)]
struct DenyHosted(AtomicUsize);

impl StreamingHttp for DenyHosted {
    fn open(
        &self,
        _: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(TransportError {
            phase: SendPhase::NotSent,
            kind: TransportFailure::Unreachable,
        })
    }
}

fn retain(folder: &Path, name: &str, evidence: &Value) {
    std::fs::write(
        folder.join(name),
        serde_json::to_vec_pretty(evidence).unwrap(),
    )
    .unwrap();
}

fn copy_artifacts(from: &Path, into: &Path) {
    std::fs::create_dir(into).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let target = into.join(entry.file_name());
        if kind.is_dir() {
            copy_artifacts(&entry.path(), &target);
        } else {
            assert!(
                kind.is_file(),
                "Unexpected artifact entry {:?}",
                entry.path()
            );
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn retain_attempts(f: &Fx, model: &Id, folder: &Path) -> (usize, bool) {
    let attempts = read(&*f.store, |db| {
        let mut attempts = Vec::new();
        let mut after = None;
        loop {
            let page = db.usage().inference_attempts(
                &UsageAttemptFilter::default(),
                after.as_ref(),
                100,
            )?;
            let size = page.len();
            for row in page {
                let balance = db.usage().attempt_balance(&row.attempt_id)?;
                let mut observations = Vec::new();
                let mut sequence = None;
                loop {
                    let page = db
                        .usage()
                        .usage_observations(&row.attempt_id, sequence, 100)?;
                    let size = page.len();
                    for observation in page {
                        sequence = Some(observation.sequence);
                        observations.push(json!({
                            "key": observation.observation_key, "sequence": observation.sequence,
                            "digest": observation.digest, "payload": observation.payload,
                            "recordedAtMs": observation.recorded_at_ms
                        }));
                    }
                    if size < 100 {
                        break;
                    }
                }
                after = Some(row.attempt_id.clone());
                attempts.push(json!({
                    "attempt":row.attempt_id, "request":row.request_id, "operation":row.operation_id,
                    "project":row.project_id, "actor":row.actor_id, "purpose":row.purpose,
                    "createdAtMs":row.created_at_ms, "catalogModel":row.catalog_model_id,
                    "providerModel":row.provider_model_id, "connection":row.connection_id,
                    "endpointProfile":row.endpoint_profile, "accessMode":row.access_mode,
                    "state":format!("{:?}", row.state), "pricing":row.pricing_snapshot,
                    "balance":balance.map(|b| json!({
                        "summary": b.summary, "pricedMicroUsd": b.priced_micro_usd, "reservedMicroUsd": b.reserved_micro_usd,
                        "monetaryComplete":b.monetary_complete,"incomplete":b.incomplete,
                        "unknownTail":b.unknown_tail,"localQuiescent":b.local_quiescent
                    })),
                    "observations":observations,
                }));
            }
            if size < 100 {
                break;
            }
        }
        Ok(attempts)
    });
    let local = attempts.iter().all(|row| {
        row["catalogModel"].as_str() == Some(model.as_str())
            && row["endpointProfile"] == "EmbeddedLocal"
    });
    retain(folder, "attempts.json", &json!(attempts));
    (attempts.len(), local)
}

fn completed_inference(
    usage: &dyn UsageRead,
    proof: &TrialInferenceEvidence,
    model: &Id,
) -> Result<Option<i64>, StorageError> {
    let Some(attempt) = usage.inference_attempt(&proof.attempt)? else {
        return Ok(None);
    };
    if &proof.model != model
        || proof.upstream != model.as_str()
        || proof.endpoint_profile != "EmbeddedLocal"
        || &attempt.catalog_model_id != model
        || attempt.endpoint_profile != proof.endpoint_profile
        || attempt.access_mode != "Local"
        || attempt.state != AttemptState::Settled
        || attempt.request_id != proof.request
        || attempt.connection_id != proof.connection
    {
        return Ok(None);
    }
    let Some(balance) = usage.attempt_balance(&proof.attempt)? else {
        return Ok(None);
    };
    let terminal = summary(&balance)?;
    if !balance.local_quiescent
        || balance.unknown_tail
        || terminal.finished_at_ms.is_none()
        || !matches!(
            terminal.outcome.as_deref(),
            Some("Completed" | "ToolCallsReady")
        )
    {
        return Ok(None);
    }
    let Some(observation) = usage.usage_observation(&proof.attempt, "embedded-local-final")? else {
        return Ok(None);
    };
    let measured: Observation = serde_json::from_value(observation.payload)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(measured
        .quantities
        .output_tokens
        .filter(|n| *n > 0 && measured.provider_model_id.as_deref() == Some(model.as_str())))
}

struct ObservedAction<'a> {
    step: &'a TrialStepEvidence,
    action: &'a Value,
    value: &'a Value,
}

fn observed_actions(steps: &[TrialStepEvidence]) -> Vec<ObservedAction<'_>> {
    fn result(observation: &Value) -> Option<&Value> {
        observation
            .pointer("/result/value")
            .or_else(|| observation.pointer("/receipt/decision/result/value"))
    }

    let mut actions = Vec::new();
    for step in steps {
        if let (Some(bundle), Some(results)) = (
            step.action["actions"].as_array(),
            step.observation["guardedResults"].as_array(),
        ) {
            for (action, result_envelope) in bundle.iter().zip(results) {
                if let Some(value) = result(&result_envelope["observation"]) {
                    actions.push(ObservedAction {
                        step,
                        action,
                        value,
                    });
                }
            }
        } else if let Some(value) = result(&step.observation) {
            actions.push(ObservedAction {
                step,
                action: &step.action,
                value,
            });
        }
    }
    actions
}

fn verify_recovery(actions: &[ObservedAction<'_>]) -> Option<Value> {
    for (i, first) in actions.iter().enumerate() {
        if first.action["operation"] != "next_work.claim_project_queue"
            || first.action["arguments"]["idempotencyKey"] != "live-recovery"
            || first.value["reused"] != false
            || first.value["claim"]["fence"] != "1"
            || !first.value["claim"]["id"].is_string()
        {
            continue;
        }
        let start = actions[i + 1..]
            .iter()
            .position(|action| action.action["operation"] == "runs.start");
        let Some(start) = start.map(|offset| i + 1 + offset) else {
            continue;
        };
        for (j, replay) in actions.iter().enumerate().skip(start + 1) {
            if replay.action != first.action
                || replay.value["reused"] != true
                || replay.value["claim"]["id"] != first.value["claim"]["id"]
                || replay.value["claim"]["fence"] != "2"
            {
                continue;
            }
            if let Some(read) = actions[j + 1..].iter().find(|read| {
                read.action["operation"] == "tasks.get"
                    && read.value["id"] == "task"
                    && read.value["claim"]["id"] == replay.value["claim"]["id"]
                    && read.value["claim"]["fence"] == replay.value["claim"]["fence"]
            }) {
                return Some(
                    json!({"claimStep":first.step.id,"startStep":actions[start].step.id,
                    "reusedClaimStep":replay.step.id,"fenceReadStep":read.step.id,
                    "claim":read.value["claim"]["id"],"fence":read.value["claim"]["fence"]}),
                );
            }
        }
    }
    None
}

fn verify_dreaming(actions: &[ObservedAction<'_>]) -> Option<Value> {
    for (i, process) in actions.iter().enumerate() {
        if process.action["operation"] != "process.execute"
            || process.action.pointer("/arguments/spec/executableRef") != Some(&json!("read-file"))
            || process.action.pointer("/arguments/spec/args/0") != Some(&json!("audit.code"))
            || process.value["exitCode"] != 0
            || !process.value["id"].is_string()
        {
            continue;
        }
        for (j, output) in actions.iter().enumerate().skip(i + 1) {
            if output.action["operation"] != "process.output"
                || output.value["processId"] != process.value["id"]
                || output.value["complete"] != true
                || output.value["truncated"] != false
                || output.value["content"] != "Rw=="
            {
                continue;
            }
            let Some(task) = actions[j + 1..]
                .iter()
                .position(|action| {
                    action.action["operation"] == "tasks.get" && action.value["id"] == "task"
                })
                .map(|offset| j + 1 + offset)
            else {
                continue;
            };
            if let Some(repeated) = actions[task + 1..].iter().find(|candidate| {
                candidate.value == output.value
                    && (candidate.action == output.action
                        || candidate
                            .action
                            .pointer("/recover/turn")
                            .and_then(Value::as_u64)
                            == Some(u64::from(output.step.turn)))
            }) {
                return Some(
                    json!({"readStep":process.step.id,"outputStep":output.step.id,
                    "taskReadStep":actions[task].step.id,"repeatedOutputStep":repeated.step.id,
                    "mode":if repeated.action.get("recover").is_some() {"readExact"} else {"reread"}}),
                );
            }
        }
    }
    None
}

fn retain_arm_audit(f: &Fx, model: &Id, folder: &Path, report: &Value) -> (usize, usize) {
    let project = project();
    let arms = read(&*f.store, |db| {
        let mut arms = Vec::new();
        for case in report["receiptCases"].as_array().unwrap() {
            let workflow = case["workflow"].as_str().unwrap();
            for (run, arm) in case["runs"]
                .as_array()
                .unwrap()
                .iter()
                .zip(["A", "B", "C", "D", "E"])
            {
                let run: Id = serde_json::from_value(run.clone()).unwrap();
                let receipt = load_receipt(db.evals(), &project, &run)?;
                let mut steps = Vec::new();
                let mut confirmed = Vec::new();
                let mut seen = std::collections::BTreeSet::new();
                if let Some(receipt) = &receipt {
                    for key in &receipt.steps {
                        if let Some(step) = load_step(db.evals(), &project, &run, key)? {
                            if let Some(proof) = &step.inference
                                && seen.insert(proof.attempt.as_str().to_owned())
                                && let Some(tokens) = completed_inference(db.usage(), proof, model)?
                            {
                                confirmed.push(json!({"step":step.id,"attempt":proof.attempt,
                                    "request":proof.request,"outputTokens":tokens}));
                            }
                            steps.push(step);
                        }
                    }
                }
                let trace = match workflow {
                    "dreaming" => verify_dreaming(&observed_actions(&steps)),
                    "recovery" => verify_recovery(&observed_actions(&steps)),
                    _ => None,
                };
                let native_pass = receipt.as_ref().and_then(|receipt| receipt.passed);
                let result = if confirmed.is_empty() {
                    "missingCompletedInference"
                } else if native_pass.is_none() {
                    "unscoredAfterInference"
                } else if native_pass == Some(false) {
                    "measuredLoss"
                } else if matches!(workflow, "dreaming" | "recovery") && trace.is_none() {
                    "requiredWorkflowTraceMissing"
                } else {
                    "measuredPass"
                };
                arms.push(
                    json!({"workflow":workflow,"arm":arm,"run":run,"result":result,
                    "nativePass":native_pass,"nativeOutcome":receipt.and_then(|r| r.outcome),
                    "completedInferences":confirmed,"workflowTrace":trace}),
                );
            }
        }
        Ok(arms)
    });
    let complete = arms
        .iter()
        .filter(|arm| arm["result"] != "missingCompletedInference")
        .count();
    retain(
        folder,
        "arm-audit.json",
        &json!({"arms":arms,"armsWithCompletedInference":complete}),
    );
    (arms.len(), complete)
}

#[test]
fn local_campaign_preflight() {
    let _case = native_runtime_case();
    let f = fixture();
    std::fs::write(f.h.root.join("skills/inspect/SKILL.md"), SKILL_TEXT).unwrap();
    f.tx(|_, tx| {
        // The suite reserves at most one quarter of the fixture window for output.
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        let previous = model.revision;
        model.context_tokens = Some(i64::from(OUTPUT_TOKENS) * 4);
        model.revision += 1;
        tx.router().put_route_model(&model, Some(previous))?;
        let mut connection = tx.router().connection(&id("watch-connection"))?.unwrap();
        let revision = connection.revision;
        connection.local_free = true;
        connection.revision += 1;
        tx.router().put_connection(&connection, Some(revision))
    });
    let denied = Arc::new(DenyHosted::default());
    runtime().block_on(async {
        let app = boot(ports(&f, denied.clone())).await.unwrap();
        let (_, view) = prepare_campaign(&f, &app, &id("watch-model"), &f.h.root)
            .await
            .unwrap();
        assert_eq!(view["status"], "running");
        assert_eq!(view["request"]["generations"], 2);
        assert_eq!(view["estimatedMicroUsd"], 0);
        app.shutdown().await;
    });
    assert_eq!(denied.0.load(Ordering::Relaxed), 0);
}

async fn prepare_campaign(
    f: &Fx,
    app: &Runtime,
    model: &Id,
    folder: &Path,
) -> Result<(Value, Value), StorageError> {
    let source = approve_installed_skill(f, app).instruction_id;
    let effective_before = app.effective_skills()?;
    retain(folder, "effective-before.json", &json!(effective_before));
    configured_split_suite(
        f,
        None,
        true,
        DEVELOPMENT_SUITE,
        None,
        DEVELOPMENT,
        configure_case,
    );
    configured_split_suite(
        f,
        None,
        true,
        COMPARISON_SUITE,
        None,
        COMPARISON,
        configure_case,
    );
    let mut req = request_for_installed_skill(f, app, source);
    req.model = model.clone();
    req.suite = id(DEVELOPMENT_SUITE);
    req.max_tokens = OUTPUT_TOKENS;
    req.minutes = MINUTES;
    req.limit_micro_usd = 0;
    req.limits.max_resource = 32;
    retain(folder, "optimization-request.json", &json!(req));
    let quote = app
        .optimize(&f.user, Command::Estimate(Box::new(req.clone())))
        .await?;
    retain(folder, "optimization-quote.json", &quote);
    let estimate = serde_json::from_value(quote["estimate"].clone()).unwrap();
    let view = app
        .optimize(
            &f.user,
            Command::Start {
                request: Box::new(req),
                estimate,
            },
        )
        .await?;
    retain(folder, "optimization-started.json", &view);
    Ok((json!(effective_before), view))
}

async fn campaign(f: &Fx, app: &Runtime, model: &Id, folder: &Path) -> Result<Value, StorageError> {
    let (effective_before, mut view) = prepare_campaign(f, app, model, folder).await?;
    let run: Id = serde_json::from_value(view["run"].clone()).unwrap();
    let comparison = PolicyComparisonRequest {
        project: project(),
        run: run.clone(),
        suite: id(COMPARISON_SUITE),
        revision: Revision::new(1).unwrap(),
        context: ContextPolicy {
            stable_cache_prefixes: true,
            retrievable_references: true,
            ..Default::default()
        },
        limit_micro_usd: 0,
    };
    retain(folder, "comparison-request.json", &json!(comparison));
    // At most two training generations, one validation selection and one confirmation.
    for step in 1..=4 {
        if view["status"] != "running" {
            break;
        }
        view = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await?;
        retain(folder, &format!("optimization-step-{step}.json"), &view);
    }
    retain(folder, "optimization-terminal.json", &view);
    let quote = app
        .optimize(
            &f.user,
            Command::EstimatePolicyComparison(Box::new(comparison.clone())),
        )
        .await?;
    retain(folder, "comparison-quote.json", &quote);
    let estimate = serde_json::from_value(quote["estimate"].clone()).unwrap();
    let compared = app
        .optimize(
            &f.user,
            Command::ComparePolicies {
                request: Box::new(comparison),
                estimate,
            },
        )
        .await?;
    retain(folder, "comparison.json", &compared);
    let resumed = app
        .optimize(
            &f.user,
            Command::ResumePolicyComparison {
                project: project(),
                run,
            },
        )
        .await?;
    retain(folder, "comparison-resumed.json", &resumed);
    if resumed["policyComparison"] != compared["policyComparison"] {
        return Err(StorageError::InvalidRecord(
            "Resumed comparison evidence changed".into(),
        ));
    }
    let reviews = app.optimize(&f.user, Command::Reviews(project())).await?;
    retain(folder, "reviews.json", &reviews);
    let effective_after = app.effective_skills()?;
    retain(folder, "effective-after.json", &json!(effective_after));
    if effective_before != json!(effective_after) {
        return Err(StorageError::InvalidRecord(
            "The active skills changed during a trial".into(),
        ));
    }
    Ok(compared)
}

#[test]
#[ignore = "DW-669 live evidence requires explicit opt-in, qualified local Qwen weights and the Metal device"]
fn native_live_qwen_optimization_and_policy_comparison() {
    assert_eq!(
        std::env::var("DEVWORKS_DW669_LIVE").as_deref(),
        Ok("1"),
        "Set DEVWORKS_DW669_LIVE=1 to authorize native learned inference"
    );
    let folder =
        PathBuf::from(std::env::var_os("DEVWORKS_DW669_EVIDENCE").expect("new evidence directory"));
    assert!(folder.is_absolute(), "Use an absolute evidence directory");
    std::fs::create_dir(&folder).expect("create a fresh evidence directory");
    let revision =
        std::env::var("DEVWORKS_DW669_REVISION").expect("run via local-harness-optimization");
    std::fs::write(folder.join("source-revision.txt"), format!("{revision}\n")).unwrap();
    let _case = native_runtime_case();
    let mut binary = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
    let mut hash = <sha2::Sha256 as sha2::Digest>::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let len = std::io::Read::read(&mut binary, &mut buffer).unwrap();
        if len == 0 {
            break;
        }
        sha2::Digest::update(&mut hash, &buffer[..len]);
    }
    let image: String = sha2::Digest::finalize(hash)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    retain(&folder, "build.json", &json!({"sha256":image}));
    let f = fixture_with_image(Digest::try_from(image).unwrap());
    let skill_path = f.h.root.join("skills/inspect/SKILL.md");
    std::fs::write(&skill_path, SKILL_TEXT).unwrap();
    std::fs::write(folder.join("baseline-SKILL.md"), SKILL_TEXT).unwrap();
    let denied = Arc::new(DenyHosted::default());
    let clock = f.h.clock.clone();
    let (model, result) = runtime().block_on(async {
        let (model, service, identity) = localruntime::install(&f).await;
        retain(&folder, "model.json", &identity);
        let mut config = ports(&f, denied.clone());
        config.config.providers = config
            .config
            .providers
            .take()
            .map(|p| p.with_local_runtime(service));
        // Keep the isolated store's time in step with wall time for native deadlines.
        let ticker = tokio::spawn(async move {
            let start = Instant::now();
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            loop {
                tick.tick().await;
                clock.0.store(
                    T0 + i64::try_from(start.elapsed().as_millis()).unwrap(),
                    Ordering::SeqCst,
                );
            }
        });
        let app = boot(config).await.unwrap();
        let result = campaign(&f, &app, &model, &folder).await;
        app.shutdown().await;
        ticker.abort();
        (model, result)
    });
    if let Err(error) = &result {
        retain(
            &folder,
            "campaign-error.json",
            &json!({"error":error.to_string()}),
        );
    }
    let (attempts, all_local) = retain_attempts(&f, &model, &folder);
    let hosted_attempts = denied.0.load(Ordering::Relaxed);
    retain(
        &folder,
        "route-audit.json",
        &json!({
            "physicalAttempts":attempts,"allEmbeddedLocal":all_local,"hostedTransportInvocations":hosted_attempts,
            "minutesPerCampaign":MINUTES,"maxOutputTokensPerCall":OUTPUT_TOKENS
        }),
    );
    let database = rusqlite::Connection::open(
        f.h.root
            .join(devworks_adapters::storage::sqlite::DATABASE_FILE),
    )
    .unwrap();
    database
        .execute(
            "VACUUM INTO ?1",
            [folder.join("profile.sqlite").to_str().unwrap()],
        )
        .unwrap();
    std::fs::create_dir(folder.join("artifacts")).unwrap();
    copy_artifacts(
        &f.h.root.join("artifacts/sha256"),
        &folder.join("artifacts/sha256"),
    );
    let active = std::fs::read_to_string(skill_path).unwrap();
    std::fs::write(folder.join("active-SKILL.md"), &active).unwrap();
    let view = result.unwrap();
    let report = &view["policyComparison"];
    let (audited_arms, completed_arms) = retain_arm_audit(&f, &model, &folder, report);
    assert_eq!(active, SKILL_TEXT);
    assert!(
        attempts > 0 && all_local,
        "The campaign must record native usage on the approved embedded route"
    );
    assert_eq!(
        hosted_attempts, 0,
        "The campaign must never open hosted transport"
    );
    assert_eq!(report["routeKind"], "local", "{report}");
    assert_eq!(report["adoptionAuthorized"], false, "{report}");
    let conditions = report["conditions"].as_array().unwrap();
    assert_eq!(conditions.len(), 5);
    for (condition, label) in conditions.iter().zip(["A", "B", "C", "D", "E"]) {
        assert_eq!(condition["arm"], label);
        assert_eq!(condition["model"].as_str(), Some(model.as_str()));
    }
    for workflow in [
        "implementation",
        "debugging",
        "review",
        "planning",
        "delivery",
        "dreaming",
        "recovery",
    ] {
        for contrast in ["B-A", "C-B", "D-C", "E-A"] {
            assert_eq!(report["byWorkflow"][workflow][contrast]["total"], 1);
        }
    }
    let receipts: std::collections::BTreeSet<_> = report["cases"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row["arms"].as_array().unwrap())
        .map(|arm| arm["receipt"].as_str().unwrap())
        .collect();
    assert_eq!(receipts.len(), 35);
    assert_eq!(report["economics"]["allAttemptsAttributed"], true);
    let cases = report["receiptCases"].as_array().unwrap();
    assert_eq!(cases.len(), 7);
    let distinct: std::collections::BTreeSet<_> = cases
        .iter()
        .flat_map(|row| {
            row["runs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|run| run.as_str().unwrap())
        })
        .collect();
    assert_eq!(distinct.len(), 35);
    assert_eq!(audited_arms, 35);
    assert_eq!(
        completed_arms, 35,
        "At least one arm lacks a retained step linked to completed, metered EmbeddedLocal inference. See arm-audit.json."
    );
    assert_eq!(
        view["generation"], 2,
        "Early stop. Keep the diagnostic report but do not count this run as two generations."
    );
}
