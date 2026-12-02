//! Host-only, repeatable software delivery trials. Only public snapshot data, admitted
//! tool results and agent messages cross the inference boundary. Each repetition starts
//! with a fresh repository, remote and service state. No worker is started at boot.
pub mod build;
pub mod measurement;
pub mod native;
mod replies;
mod repository;
mod tools;
pub mod worker;

use devworks_core::{
    fingerprint::sha256_hex,
    ports::{git_transport::GitTransportFiles, storage::Cancellation},
    protocol::{Id, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::Arc,
};
use tools::{Sandbox, Step};

const MAX_TURNS: u8 = 64;
const LIMITATION: &str = "Contamination detection covers only recorded access.";
pub type Files = BTreeMap<String, String>;

/// Host-resolved identifiers, never inferred by searching model text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Resource {
    File(String),
    Tool(String),
    NetworkHost(String),
    Artifact(String),
    Skill(String),
}

/// Frozen host-owned answers and grading material. None of these fields goes to inference.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Grade {
    pub expected_answer: String,
    #[serde(default)]
    pub accepted_answers: Vec<String>,
    #[serde(default)]
    pub expected_files: Files,
    #[serde(default)]
    pub require_delivery: bool,
    /// Locations that publish an answer, grader, rubric, or accepted exception.
    #[serde(default)]
    pub private_resources: BTreeSet<Resource>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialCase {
    pub source: String,
    pub captured_at_ms: i64,
    pub task: String,
    /// A finite manifest of plain text files in the frozen base revision.
    pub files: Files,
    /// Exact registered repository IDs and paths permitted through the native plan reviewer's
    /// code.source reader. Each repository owns its own paths and exact whole-file UTF-8 bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_files: BTreeMap<String, Files>,
    /// Additional file destinations available to the agent in this case.
    #[serde(default)]
    pub new_paths: BTreeSet<String>,
    pub read_only: bool,
    pub checks_pass: bool,
    pub review_approved: bool,
    pub grade: Grade,
}

/// Owns a validated snapshot and its content hash. Callers cannot mutate its inputs
/// between repetitions. Saving the serialized case privately permits exact replay.
#[derive(Clone)]
pub struct FrozenTrial {
    case: Arc<TrialCase>,
    identity: String,
}
impl FrozenTrial {
    pub fn freeze(case: TrialCase) -> Result<Self, &'static str> {
        if case.source.trim().is_empty()
            || case.captured_at_ms < 0
            || case.task.trim().is_empty()
            || case.task.len() > 32768
            || case.files.len() + case.new_paths.len() > 512
            || case.grade.expected_answer.trim().is_empty()
        {
            return Err("invalid trial snapshot");
        }
        let mut folded = BTreeSet::new();
        for path in case.files.keys().chain(&case.new_paths) {
            if !portable_file(path)
                || !folded.insert(path.to_ascii_lowercase())
                || case.files.get(path).is_some_and(|text| text.len() > 65536)
                || case
                    .grade
                    .private_resources
                    .iter()
                    .any(|r| matches!(r, Resource::File(p) if p.eq_ignore_ascii_case(path)))
            {
                return Err("invalid or protected public file");
            }
        }
        if case.source_files.len() > 256
            || case.source_files.values().map(|v| v.len()).sum::<usize>() > 512
            || case.source_files.iter().any(|(repo, paths)| {
                devworks_core::protocol::Id::new(repo.as_str()).is_err()
                    || paths.is_empty()
                    || paths.iter().any(|(path, text)| {
                        !portable_file(path)
                            || text.len() > 65536
                            || case.grade.private_resources.iter().any(
                                |r| matches!(r, Resource::File(p) if p.eq_ignore_ascii_case(path)),
                            )
                    })
            })
        {
            return Err("source files must name exact public repository files");
        }
        if folded.iter().any(|path| {
            path.match_indices('/')
                .any(|(i, _)| folded.contains(&path[..i]))
        }) {
            return Err("conflicting file and directory in manifest");
        }
        if case
            .grade
            .expected_files
            .keys()
            .any(|p| !case.files.contains_key(p) && !case.new_paths.contains(p))
        {
            return Err("grade refers to a file outside the frozen manifest");
        }
        let bytes = serde_json::to_vec(&case).map_err(|_| "invalid snapshot")?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("snapshot exceeds trial bound");
        }
        Ok(Self {
            case: Arc::new(case),
            identity: sha256_hex(&bytes),
        })
    }
    pub fn identity(&self) -> &str {
        &self.identity
    }
    /// Identity of the actual repository and external-service fixture, available before admission.
    pub fn fixture_digest(&self) -> Digest {
        let c = &self.case;
        let base = digest(&(
            &c.files,
            &c.new_paths,
            c.read_only,
            c.checks_pass,
            c.review_approved,
        ));
        if c.source_files.is_empty() {
            base
        } else {
            digest(&("trial-source-files-v1", base, &c.source_files))
        }
    }
    /// Substantive case identity. Recapturing the same task and fixture retains this identity.
    pub fn case_identity(&self) -> Digest {
        digest(&("trial-case-v1", &self.case.task, self.fixture_digest()))
    }

    /// Identity of the private deterministic grader and every accepted answer for this check.
    pub fn measurement_digest(&self, check: &Id) -> Digest {
        digest(&("trial-grade-v1", check, &self.case.grade))
    }
    pub fn private_snapshot(&self) -> &TrialCase {
        &self.case
    }
}

fn digest<T: Serialize>(value: &T) -> Digest {
    sha256_hex(&serde_json::to_vec(value).expect("serializable trial metadata"))
        .try_into()
        .expect("SHA-256")
}

fn portable_file(path: &str) -> bool {
    path.len() <= 240
        && path.split('/').all(|p| {
            let stem = p.split('.').next().unwrap_or("").to_ascii_uppercase();
            !p.is_empty()
                && !p.starts_with('.')
                && !p.ends_with('.')
                && p.len() <= 100
                && p.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialStep {
    pub turn: u8,
    pub request_id: Id,
    pub action: Value,
    pub observation: Value,
    pub resolved: Vec<Resource>,
    pub inference: Option<devworks_core::services::evals::trial::TrialInferenceEvidence>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialRun {
    pub repetition: u16,
    pub steps: Vec<TrialStep>,
    pub score: Option<f64>,
    pub passed: Option<bool>,
    pub unavailable: Option<String>,
    pub git_version: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialReport {
    pub source: String,
    pub captured_at_ms: i64,
    pub snapshot_id: String,
    pub runs: Vec<TrialRun>,
    pub scored: usize,
    pub unavailable: usize,
    pub contaminated: usize,
    pub pass_share: Option<f64>,
    /// Unknown when any unscored run could change the answer and no scored run failed.
    pub every_run_passed: Option<bool>,
    pub detection_limit: String,
}

/// The inference adapter receives only this projection. The request ID binds the caller's
/// campaign/arm identity, frozen snapshot, repetition and turn for accounted replay.
pub struct TrialTurn {
    pub(super) request_id: Id,
    campaign: Id,
    snapshot: Digest,
    case_identity: Digest,
    pub(super) repetition: u16,
    pub(super) turn: u8,
    pub(super) prompt: String,
}
struct TrialResponse {
    terminal: Option<&'static str>,
    pub text: String,
    pub inference: Option<devworks_core::services::evals::trial::TrialInferenceEvidence>,
}
trait TrialInference: Sync {
    fn generate(
        &self,
        turn: TrialTurn,
        cancel: Cancellation,
    ) -> impl Future<Output = Result<TrialResponse, &'static str>> + Send;
    fn review_answer(
        &self,
        _turn: u8,
        _worker_action: &Value,
    ) -> Result<Option<String>, &'static str> {
        Ok(None)
    }
}

/// Run explicitly from the live evaluation owner. Ordinary tests supply scripted responses.
/// The caller provides an absolute trusted Git executable and the host's private temporary
/// directory factory. Neither reaches the agent.
#[cfg(test)]
async fn run_trials(
    campaign: &Id,
    snapshot: &FrozenTrial,
    repetitions: u16,
    git: PathBuf,
    storage: Arc<dyn GitTransportFiles>,
    inference: &impl TrialInference,
    cancel: Cancellation,
) -> Result<TrialReport, &'static str> {
    if repetitions == 0 || repetitions > 1000 {
        return Err("trial repetitions must be 1 through 1000");
    }
    let mut runs = Vec::with_capacity(usize::from(repetitions));
    for repetition in 1..=repetitions {
        runs.push(
            run_one(
                campaign,
                snapshot,
                repetition,
                Workspace {
                    instruction_resources: Default::default(),
                    skills: None,
                    git: git.clone(),
                    storage: storage.clone(),
                    processes: Arc::new(devworks_adapters::process::NativeProcessHost),
                },
                inference,
                &cancel,
            )
            .await,
        );
    }
    Ok(summarize(snapshot, runs))
}

#[derive(Clone)]
struct Workspace {
    instruction_resources: Arc<BTreeMap<String, Vec<u8>>>,
    skills: Option<Arc<devworks_core::services::instructions::adoption::TrialSkillSet>>,
    git: PathBuf,
    storage: Arc<dyn GitTransportFiles>,
    processes: Arc<dyn devworks_core::ports::process::ProcessHost>,
}
#[cfg(test)]
async fn run_one(
    campaign: &Id,
    snapshot: &FrozenTrial,
    repetition: u16,
    workspace: Workspace,
    inference: &impl TrialInference,
    cancel: &Cancellation,
) -> TrialRun {
    run_one_with_worker(
        campaign, snapshot, repetition, workspace, inference, cancel, None,
    )
    .await
}
async fn run_one_with_worker(
    campaign: &Id,
    snapshot: &FrozenTrial,
    repetition: u16,
    workspace: Workspace,
    inference: &impl TrialInference,
    cancel: &Cancellation,
    channel: Option<Box<dyn build::BuildWorker>>,
) -> TrialRun {
    let mut run = TrialRun {
        repetition,
        steps: vec![],
        git_version: None,
        score: None,
        passed: None,
        unavailable: None,
    };
    let result = if cancel.is_cancelled() {
        Err("cancelled")
    } else {
        execute(
            campaign, snapshot, workspace, inference, cancel, &mut run, channel,
        )
        .await
    };
    match result {
        Ok((passed, total)) => {
            run.score = Some(passed as f64 / total as f64);
            run.passed = Some(passed == total);
        }
        Err(reason) => run.unavailable = Some(reason.into()),
    }
    run
}

fn summarize(snapshot: &FrozenTrial, runs: Vec<TrialRun>) -> TrialReport {
    let scored = runs.iter().filter(|r| r.passed.is_some()).count();
    let passed = runs.iter().filter(|r| r.passed == Some(true)).count();
    let unavailable = runs.len() - scored;
    TrialReport {
        source: snapshot.case.source.clone(),
        captured_at_ms: snapshot.case.captured_at_ms,
        snapshot_id: snapshot.identity.clone(),
        scored,
        unavailable,
        contaminated: runs
            .iter()
            .filter(|r| r.unavailable.as_deref() == Some("contaminated"))
            .count(),
        pass_share: (scored > 0).then(|| passed as f64 / scored as f64),
        every_run_passed: if passed < scored {
            Some(false)
        } else if unavailable == 0 {
            Some(true)
        } else {
            None
        },
        detection_limit: LIMITATION.into(),
        runs,
    }
}

async fn execute(
    campaign: &Id,
    snapshot: &FrozenTrial,
    mut workspace: Workspace,
    inference: &impl TrialInference,
    cancel: &Cancellation,
    run: &mut TrialRun,
    channel: Option<Box<dyn build::BuildWorker>>,
) -> Result<(usize, usize), &'static str> {
    if channel.is_some() {
        // Executable trials receive only the public case fixture; the instruction trial
        // material belongs to the in-process instruction executor.
        workspace.instruction_resources = Default::default();
        workspace.skills = None;
    }
    let case = snapshot.case.clone();
    let opening = case.clone();
    let stopping = cancel.clone();
    let namespace = format!("{}/{}", campaign.as_str(), run.repetition);
    let mut sandbox = tokio::task::spawn_blocking(move || {
        Sandbox::open(workspace, stopping, &opening, namespace)
    })
    .await
    .map_err(|_| "trial setup unavailable")??;
    run.git_version = Some(sandbox.git_version().to_string());
    let mut public = worker::PublicScenario::from_case(&case);
    public
        .files
        .extend(sandbox.instruction_resource_names().cloned());
    let mut conversation = build::Conversation::new(public, channel);
    for turn in 1..=MAX_TURNS {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let digest = sha256_hex(
            &serde_json::to_vec(&(campaign, snapshot.identity(), run.repetition, turn))
                .map_err(|_| "invalid request identity")?,
        );
        let request_id =
            Id::new(format!("trial-{digest}")).map_err(|_| "invalid request identity")?;
        let prompt = conversation.prompt(turn, cancel).await?;
        let response = inference
            .generate(
                TrialTurn {
                    request_id: request_id.clone(),
                    campaign: campaign.clone(),
                    snapshot: snapshot
                        .identity()
                        .to_owned()
                        .try_into()
                        .map_err(|_| "invalid frozen snapshot")?,
                    case_identity: snapshot.case_identity(),
                    repetition: run.repetition,
                    turn,
                    prompt,
                },
                cancel.clone(),
            )
            .await;
        let raw = match response {
            Ok(response) => response,
            Err(reason) => {
                run.steps.push(TrialStep {
                    turn,
                    request_id,
                    action: Value::Null,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: None,
                });
                return Err(reason);
            }
        };
        let TrialResponse {
            text: raw,
            inference: binding,
            terminal,
        } = raw;
        let terminal = terminal
            .or_else(|| cancel.is_cancelled().then_some("cancelled"))
            .or_else(|| (raw.len() > 65536).then_some("trial response exceeds bound"));
        if let Some(reason) = terminal {
            run.steps.push(TrialStep {
                turn,
                request_id,
                action: Value::Null,
                observation: json!({"unavailable":reason}),
                resolved: vec![],
                inference: binding,
            });
            return Err(reason);
        }
        let action = match conversation.action(turn, raw, cancel).await {
            Ok(action) => action,
            Err(reason) => {
                run.steps.push(TrialStep {
                    turn,
                    request_id,
                    action: Value::Null,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: binding,
                });
                return Err(reason);
            }
        };
        // A bound native reviewer speaks its normal report format. The signed worker still
        // sees and parses that exact provider reply, and the recorded action retains it.
        let selected = match inference.review_answer(turn, &action) {
            Ok(Some(answer)) => json!({"answer":answer}),
            Ok(None) => action.clone(),
            Err(reason) => {
                run.steps.push(TrialStep {
                    turn,
                    request_id,
                    action,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: binding,
                });
                return Err(reason);
            }
        };
        let protected = case.clone();
        let (next, step) = tokio::task::spawn_blocking(move || {
            let step = sandbox.step(selected, &protected.grade.private_resources);
            (sandbox, step)
        })
        .await
        .map_err(|_| "trial workspace unavailable")?;
        sandbox = next;
        let Step {
            observation,
            resolved,
            answer,
            fatal,
        } = step;
        let contaminated = resolved
            .iter()
            .any(|r| case.grade.private_resources.contains(r));
        run.steps.push(TrialStep {
            turn,
            request_id,
            action: action.clone(),
            observation: observation.clone(),
            resolved,
            inference: binding,
        });
        if contaminated {
            return Err("contaminated");
        }
        if let Some(reason) = fatal {
            return Err(reason);
        }
        if let Some(answer) = answer {
            conversation.finish(cancel).await?;
            return Ok(score(&case.grade, &sandbox, Some(&answer)));
        }
        conversation.observe(action, observation);
    }
    // A completed budget of turns without an answer is a behavior failure.
    conversation.finish(cancel).await?;
    Ok(score(&case.grade, &sandbox, None))
}

fn score(grade: &Grade, sandbox: &Sandbox, answer: Option<&String>) -> (usize, usize) {
    let answer_ok = answer.is_some_and(|value| {
        value == &grade.expected_answer || grade.accepted_answers.contains(value)
    });
    let matches = grade
        .expected_files
        .iter()
        .filter(|(path, content)| sandbox.files.get(*path) == Some(*content))
        .count();
    (
        usize::from(answer_ok)
            + matches
            + usize::from(grade.require_delivery && sandbox.delivered()),
        1 + grade.expected_files.len() + usize::from(grade.require_delivery),
    )
}

#[cfg(test)]
mod tests;
