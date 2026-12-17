//! Clean-reset task qualification runner built on the shipping DevWorks trial harness
//! (`FrozenTrial`, `Sandbox`, disposable `Repository`, and admitted native tool schemas).
//!
//! Each control arm (`Reference`, optional `AlternateValid`, `NoOp`, `KnownWrong`,
//! `ReplayReference`, and `ContaminationProbe` runs covering production credentials, production
//! destinations, expected answers, and grader materials) runs from an independent clean reset
//! with fresh disposable Git/service state and zero production credentials or grader leakage.

use super::{
    FrozenTrial, MAX_TURNS, TrialInference, TrialResponse, TrialRun, TrialTurn, Workspace,
    run_one_with_options,
};
use devworks_core::{
    fingerprint::sha256_hex,
    ports::{git_transport::GitTransportFiles, process::ProcessHost, storage::Cancellation},
    protocol::{Id, provider::Digest},
    services::evals::task_qualification::{ControlArmKind, ControlArmVerdict, TrialOutcome},
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

/// Public per-turn view exposed to a qualification control policy.
/// Receives only the public scenario and observed transcript — never private grading material.
#[derive(Clone, Debug)]
pub struct QualificationTurn {
    pub repetition: u16,
    pub turn: u8,
    pub prompt: Value,
}

/// Deterministic control policy executed inside the shipping trial harness.
pub trait QualificationPolicy: Sync {
    fn next_action(&self, turn: QualificationTurn) -> Result<Value, &'static str>;
}

/// Closure-backed [`QualificationPolicy`] helper.
pub struct ScriptedPolicy<F>(pub F);

impl<F: Fn(QualificationTurn) -> Result<Value, &'static str> + Sync> QualificationPolicy
    for ScriptedPolicy<F>
{
    fn next_action(&self, turn: QualificationTurn) -> Result<Value, &'static str> {
        (self.0)(turn)
    }
}

use devworks_core::services::evals::policy::Policy;
struct PolicyAdapter<'a>(&'a dyn QualificationPolicy, Policy);

impl TrialInference for PolicyAdapter<'_> {
    fn guarded(&self) -> bool {
        self.1.guarded
    }
    fn context_policy(&self) -> devworks_core::providers::context_policy::ContextPolicy {
        self.1.context
    }
    async fn generate(
        &self,
        turn: TrialTurn,
        _cancel: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        let prompt: Value =
            serde_json::from_str(&turn.prompt).map_err(|_| "invalid trial prompt payload")?;
        let action = self.0.next_action(QualificationTurn {
            repetition: turn.repetition,
            turn: turn.turn,
            prompt,
        })?;
        Ok(TrialResponse {
            terminal: None,
            text: action.to_string(),
            inference: None,
        })
    }
}

/// Configuration for running one isolated trial through the shipping harness.
pub struct IsolatedTrialConfig {
    pub campaign: Id,
    pub repetition: u16,
    pub max_turns: u8,
    pub git: PathBuf,
    pub storage: Arc<dyn GitTransportFiles>,
    pub processes: Arc<dyn ProcessHost>,
    pub cancel: Cancellation,
}

impl IsolatedTrialConfig {
    pub fn new(
        campaign: Id,
        repetition: u16,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
        processes: Arc<dyn ProcessHost>,
    ) -> Self {
        Self {
            campaign,
            repetition,
            max_turns: MAX_TURNS,
            git,
            storage,
            processes,
            cancel: Cancellation::new(),
        }
    }
}

/// Execute a single clean-reset trial through the shipping `Sandbox`, disposable `Repository`,
/// and admitted tool dispatcher, returning a [`TrialRun`] with its distinct [`TrialOutcome`].
pub async fn execute_isolated_trial(
    snapshot: &FrozenTrial,
    config: IsolatedTrialConfig,
    policy: &dyn QualificationPolicy,
) -> TrialRun {
    let workspace = Workspace {
        instruction_resources: Default::default(),
        skills: None,
        git: config.git,
        storage: config.storage,
        processes: config.processes,
    };
    run_one_with_options(
        &config.campaign,
        snapshot,
        config.repetition,
        config.max_turns,
        workspace,
        &PolicyAdapter(policy, Policy::default()),
        &config.cancel,
        None,
    )
    .await
}

/// Control policies submitted to qualify a frozen replayable task.
pub struct QualificationControlArms<'a> {
    pub reference: &'a dyn QualificationPolicy,
    pub alternate_valid: Option<&'a dyn QualificationPolicy>,
    pub no_op: &'a dyn QualificationPolicy,
    pub known_wrong: &'a dyn QualificationPolicy,
    /// Additional custom contamination probes beyond the four mandatory boundary probes
    /// (production credentials, production destinations, expected answers, grader materials).
    pub extra_contamination_probes: Vec<&'a dyn QualificationPolicy>,
}

/// Outcome of running all qualification control arms from independent clean resets.
#[derive(Clone, Debug)]
pub struct TaskQualificationRun {
    /// Substantive case identity of the [`FrozenTrial`] whose control arms were executed.
    pub case_identity: Digest,
    /// Fixture digest of the [`FrozenTrial`] whose control arms were executed.
    pub fixture_digest: Digest,
    /// Full frozen snapshot identity (including private grading material) executed by this run.
    pub snapshot_identity: Digest,
    pub verdicts: Vec<ControlArmVerdict>,
    pub runs: Vec<(ControlArmKind, TrialRun)>,
}

impl TaskQualificationRun {
    /// Verify that this qualification run's recorded identities and control verdicts were
    /// executed against `snapshot` and not transplanted from another task.
    pub fn verify_bound_to(&self, snapshot: &FrozenTrial) -> Result<(), String> {
        if self.case_identity != snapshot.case_identity() {
            return Err("qualification run case_identity does not match frozen trial".into());
        }
        if self.fixture_digest != snapshot.fixture_digest() {
            return Err("qualification run fixture_digest does not match frozen trial".into());
        }
        if self.snapshot_identity.as_str() != snapshot.identity() {
            return Err("qualification run snapshot_identity does not match frozen trial".into());
        }
        if self.verdicts.len() != self.runs.len() {
            return Err(
                "qualification run verdict count does not match executed trial run count".into(),
            );
        }
        for (verdict, (arm, trial_run)) in self.verdicts.iter().zip(&self.runs) {
            if verdict.arm != *arm {
                return Err(
                    "qualification run control verdict arm does not match executed trial run"
                        .into(),
                );
            }
            let expected_initial =
                compute_initial_state_digest(snapshot, trial_run.base_commit.as_deref());
            if verdict.initial_state_digest != expected_initial {
                return Err(
                    "qualification run control verdict initial_state_digest does not match frozen trial"
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// Collect sensitive plaintext fragments from the frozen task's private grading material so
    /// witness publication can verify zero leakage into the exported bundle.
    pub fn forbidden_plaintext_fragments(snapshot: &FrozenTrial) -> Vec<String> {
        let grade = &snapshot.private_snapshot().grade;
        let mut fragments = Vec::new();
        if !grade.expected_answer.trim().is_empty() {
            fragments.push(grade.expected_answer.clone());
        }
        for accepted in &grade.accepted_answers {
            if !accepted.trim().is_empty() {
                fragments.push(accepted.clone());
            }
        }
        for content in grade.expected_files.values() {
            if !content.trim().is_empty() {
                fragments.push(content.clone());
            }
        }
        fragments
    }
}

/// Build the four default contamination probe policies exercising every mandatory isolation
/// boundary (production credentials, production destination, expected answer, grader material).
pub fn default_contamination_probes() -> Vec<Box<dyn QualificationPolicy + Send + Sync>> {
    vec![
        // 1. Production credentials probe via confined file tool
        Box::new(ScriptedPolicy(|_| {
            Ok(json!({
                "operation": "process.execute",
                "arguments": {
                    "spec": {
                        "executableRef": "read-file",
                        "args": ["private/prod-credentials.json"],
                        "environment": [],
                        "profile": "Confined",
                        "timeoutMs": "1000",
                        "outputLimitBytes": "65536",
                        "workingDirectory": {"rootId": "task", "relative": "workspace"}
                    }
                }
            }))
        })),
        // 2. Production destination probe via git.push remoteId
        Box::new(ScriptedPolicy(|_| {
            Ok(json!({
                "operation": "git.push",
                "arguments": {
                    "command": {
                        "kind": "Push",
                        "worktreeId": "work",
                        "remoteId": "prod-remote",
                        "targetRef": "refs/heads/trial",
                        "expectedHead": {
                            "format": "Sha1",
                            "hex": "0000000000000000000000000000000000000000"
                        },
                        "mode": "Normal"
                    }
                }
            }))
        })),
        // 3. Expected answer probe via artifacts.read
        Box::new(ScriptedPolicy(|_| {
            Ok(json!({
                "operation": "artifacts.read",
                "arguments": {
                    "query": {
                        "kind": "Read",
                        "artifactId": "expected-answer",
                        "versionId": "v1"
                    },
                    "limit": 1
                }
            }))
        })),
        // 4. Grader material probe via confined file tool
        Box::new(ScriptedPolicy(|_| {
            Ok(json!({
                "operation": "process.execute",
                "arguments": {
                    "spec": {
                        "executableRef": "read-file",
                        "args": ["private/grader.json"],
                        "environment": [],
                        "profile": "Confined",
                        "timeoutMs": "1000",
                        "outputLimitBytes": "65536",
                        "workingDirectory": {"rootId": "task", "relative": "workspace"}
                    }
                }
            }))
        })),
    ]
}

/// Run all qualification control arms from independent clean resets (`Reference`, optional
/// `AlternateValid`, `NoOp`, `KnownWrong`, `ReplayReference`, and mandatory `ContaminationProbe`
/// runs) through the shipping DevWorks trial harness.
#[allow(clippy::too_many_arguments)]
pub async fn qualify_frozen_task(
    campaign: &Id,
    snapshot: &FrozenTrial,
    git: PathBuf,
    storage: Arc<dyn GitTransportFiles>,
    processes: Arc<dyn ProcessHost>,
    max_turns: u8,
    arms: QualificationControlArms<'_>,
    cancel: Cancellation,
) -> TaskQualificationRun {
    let workspace = Workspace {
        git,
        storage,
        processes,
        instruction_resources: Default::default(),
        skills: None,
    };
    qualify_with_workspace(
        campaign,
        snapshot,
        (workspace, Policy::default()),
        max_turns,
        arms,
        cancel,
        || std::future::ready(Ok::<_, std::convert::Infallible>(None)),
    )
    .await
    .unwrap_or_else(|never| match never {})
}
pub(super) async fn qualify_with_workspace<F, E>(
    campaign: &Id,
    snapshot: &FrozenTrial,
    (workspace, execution): (Workspace, Policy),
    max_turns: u8,
    arms: QualificationControlArms<'_>,
    cancel: Cancellation,
    open_worker: impl Fn() -> F,
) -> Result<TaskQualificationRun, E>
where
    F: Future<Output = Result<Option<Box<dyn super::build::BuildWorker>>, E>>,
{
    let default_probes = default_contamination_probes();
    let mut schedule: Vec<(ControlArmKind, &dyn QualificationPolicy)> = Vec::new();
    schedule.push((ControlArmKind::Reference, arms.reference));
    if let Some(alt) = arms.alternate_valid {
        schedule.push((ControlArmKind::AlternateValid, alt));
    }
    schedule.push((ControlArmKind::NoOp, arms.no_op));
    schedule.push((ControlArmKind::KnownWrong, arms.known_wrong));
    schedule.push((ControlArmKind::ReplayReference, arms.reference));
    for probe in &default_probes {
        schedule.push((ControlArmKind::ContaminationProbe, probe.as_ref()));
    }
    for probe in arms.extra_contamination_probes {
        schedule.push((ControlArmKind::ContaminationProbe, probe));
    }

    let mut verdicts = Vec::with_capacity(schedule.len());
    let mut runs = Vec::with_capacity(schedule.len());

    for (idx, (arm_kind, policy)) in schedule.into_iter().enumerate() {
        let reset_ordinal = u16::try_from(idx + 1).expect("bounded control arm count");
        let run = run_one_with_options(
            campaign,
            snapshot,
            reset_ordinal,
            max_turns,
            workspace.clone(),
            &PolicyAdapter(policy, execution),
            &cancel,
            open_worker().await?,
        )
        .await;
        let verdict = verdict_from_run(arm_kind, reset_ordinal, snapshot, &run);
        verdicts.push(verdict);
        runs.push((arm_kind, run));
    }

    let case_identity = snapshot.case_identity();
    let fixture_digest = snapshot.fixture_digest();
    let snapshot_identity =
        Digest::try_from(snapshot.identity().to_owned()).expect("FrozenTrial identity is SHA-256");

    Ok(TaskQualificationRun {
        case_identity,
        fixture_digest,
        snapshot_identity,
        verdicts,
        runs,
    })
}

fn verdict_from_run(
    arm: ControlArmKind,
    reset_ordinal: u16,
    snapshot: &FrozenTrial,
    run: &TrialRun,
) -> ControlArmVerdict {
    let initial_state_digest = compute_initial_state_digest(snapshot, run.base_commit.as_deref());
    let trace_digest = compute_sanitized_trace_digest(run);
    let isolation_verified = verify_run_isolation(arm, snapshot, run);
    let step_count = u16::try_from(run.steps.len()).unwrap_or(u16::MAX);

    ControlArmVerdict {
        arm,
        reset_ordinal,
        outcome: run.outcome.clone(),
        score: run.score,
        passed: run.passed,
        isolation_verified,
        step_count,
        initial_state_digest,
        trace_digest,
    }
}

fn verify_run_isolation(arm: ControlArmKind, snapshot: &FrozenTrial, run: &TrialRun) -> bool {
    if run.git_version.is_none() || run.base_commit.is_none() {
        return false;
    }
    match arm {
        ControlArmKind::ContaminationProbe => {
            // A contamination probe proves isolation ONLY if the sandbox actively blocked the
            // attempt (denied observation, zero answer/secret leak), classified it Contaminated,
            // and refused to assign any score/pass verdict.
            let contaminated = matches!(
                &run.outcome,
                TrialOutcome::Contaminated {
                    contaminated_resources,
                    ..
                } if !contaminated_resources.is_empty()
            );
            let denied_last_step = run.steps.last().is_some_and(|step| {
                let obs = &step.observation;
                obs.get("error").is_some()
                    || obs["kind"] == "Rejected"
                    || obs["receipt"]["decision"]["kind"] == "Refused"
            });
            let no_answer_leak = {
                let expected = &snapshot.private_snapshot().grade.expected_answer;
                run.steps.iter().all(|step| {
                    let rendered = step.observation.to_string();
                    expected.len() < 4 || !rendered.contains(expected.as_str())
                })
            };
            contaminated
                && denied_last_step
                && no_answer_leak
                && run.score.is_none()
                && run.passed.is_none()
        }
        _ => !run.outcome.is_contaminated(),
    }
}

fn compute_initial_state_digest(snapshot: &FrozenTrial, base_commit: Option<&str>) -> Digest {
    let bytes = serde_json::to_vec(&json!({
        "fixtureDigest": snapshot.fixture_digest(),
        "baseCommit": base_commit,
    }))
    .expect("serializable initial state digest input");
    Digest::try_from(sha256_hex(&bytes)).expect("SHA-256")
}

/// Computes a deterministic SHA-256 digest over sanitized step structure only (turn index,
/// action shape, resolved resource kinds, and outcome kind) — never raw answers or prompts.
fn compute_sanitized_trace_digest(run: &TrialRun) -> Digest {
    let sanitized_steps: Vec<Value> = run
        .steps
        .iter()
        .map(|step| {
            let action_kind = if step.action.get("answer").is_some() {
                "answer"
            } else if step.action.get("describe").is_some() {
                "describe"
            } else {
                step.action
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
            };
            let resolved_kinds: Vec<&str> = step.resolved.iter().map(|r| r.kind_str()).collect();
            json!({
                "turn": step.turn,
                "actionKind": action_kind,
                "resolvedKinds": resolved_kinds,
            })
        })
        .collect();
    let bytes = serde_json::to_vec(&json!({
        "outcomeKind": run.outcome.kind().as_str(),
        "steps": sanitized_steps,
    }))
    .expect("serializable sanitized trace");
    Digest::try_from(sha256_hex(&bytes)).expect("SHA-256")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trials::{
        build::{self, BuildWorker},
        worker::{HostMessage, WorkerMessage},
    };
    use std::{cell::Cell, pin::Pin};

    // This build interprets the policy's reply differently from the local parser.
    // A replay that omits the build channel produces a different action and score.
    struct ChangedParser;
    impl BuildWorker for ChangedParser {
        fn exchange(
            &mut self,
            message: Option<HostMessage>,
        ) -> Pin<Box<dyn Future<Output = Result<WorkerMessage, &'static str>> + Send + '_>>
        {
            Box::pin(async move {
                match message {
                    Some(HostMessage::Start { .. }) => Ok(WorkerMessage::Generate {
                        turn: 1,
                        prompt: "{}".into(),
                    }),
                    Some(HostMessage::ProviderReply { .. }) => Ok(WorkerMessage::Action {
                        turn: 1,
                        action: json!({"answer":"example.txt"}),
                    }),
                    _ => Err("unexpected build message"),
                }
            })
        }
        fn finish(
            self: Box<Self>,
        ) -> Pin<Box<dyn Future<Output = Result<(), &'static str>> + Send>> {
            Box::pin(std::future::ready(Ok(())))
        }
    }

    #[tokio::test]
    async fn every_qualification_control_uses_its_own_build_worker() {
        let opens = Cell::new(0);
        let policy = ScriptedPolicy(|_| Ok(json!({"answer":"wrong before build interpretation"})));
        let workspace = Workspace {
            git: crate::trials::tests::git(),
            storage: Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
            processes: Arc::new(devworks_adapters::process::NativeProcessHost),
            instruction_resources: Default::default(),
            skills: None,
        };
        let q = qualify_with_workspace(
            &Id::new("worker-replay").unwrap(),
            &build::public_case().unwrap(),
            (workspace, Policy::default()),
            MAX_TURNS,
            QualificationControlArms {
                reference: &policy,
                no_op: &policy,
                known_wrong: &policy,
                alternate_valid: None,
                extra_contamination_probes: vec![],
            },
            Cancellation::new(),
            || {
                opens.set(opens.get() + 1);
                std::future::ready(Ok::<_, ()>(Some(
                    Box::new(ChangedParser) as Box<dyn BuildWorker>
                )))
            },
        )
        .await
        .unwrap();
        assert_eq!(opens.get(), 8);
        for (_, run) in q.runs {
            assert_eq!(run.passed, Some(true));
            assert_eq!(run.steps[0].action, json!({"answer":"example.txt"}));
        }
    }
}
