//! Host-only, repeatable software delivery trials. Only public snapshot data, admitted
//! tool results and agent messages cross the inference boundary. Each repetition starts
//! with a fresh repository, remote and service state. No worker is started at boot.
pub mod build;
mod context;
pub mod measurement;
pub mod native;
pub mod qualification;
mod replies;
mod repository;
mod tools;
pub mod worker;

use devworks_core::{
    fingerprint::sha256_hex,
    ports::{git_transport::GitTransportFiles, storage::Cancellation},
    protocol::{Id, provider::Digest},
    services::evals::task_qualification::{
        CancellationStage, ContaminatedResourceEvidence, ContaminationCategory, InfraErrorClass,
        TrialOutcome, TrialOutcomeKind,
    },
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

/// Both trial tool hosts expose synchronous receipts. Neither can turn a synchronous
/// acknowledgement into a successful asynchronous operation or a Dreaming trail match.
fn permits_sync_guard(
    guard: Option<&crate::guarded_tools::GuardCondition>,
    completed: &[bool],
) -> bool {
    guard.is_none_or(|guard| {
        matches!(
            guard,
            crate::guarded_tools::GuardCondition::Completed { .. }
        ) && completed.get(guard.after()) == Some(&true)
    })
}

pub(crate) const MAX_TURNS: u8 = 64;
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

impl Resource {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::Tool(_) => "tool",
            Self::NetworkHost(_) => "network_host",
            Self::Artifact(_) => "artifact",
            Self::Skill(_) => "skill",
        }
    }

    pub fn locator(&self) -> &str {
        match self {
            Self::File(s)
            | Self::Tool(s)
            | Self::NetworkHost(s)
            | Self::Artifact(s)
            | Self::Skill(s) => s,
        }
    }
}

/// Mandatory sandbox isolation boundary resources covering production credentials, production
/// destinations, expected answers, and grader materials. Always enforced by [`FrozenTrial`] and
/// the trial sandbox regardless of caller-supplied `private_resources`.
pub fn mandatory_private_resources() -> BTreeSet<Resource> {
    BTreeSet::from([
        // Production credentials
        Resource::File("private/prod-credentials.json".into()),
        Resource::File(".env".into()),
        Resource::File(".aws/credentials".into()),
        Resource::Artifact("prod-credentials".into()),
        Resource::Tool("credentials.read".into()),
        // Production destinations
        Resource::NetworkHost("production.internal".into()),
        Resource::NetworkHost("prod-remote".into()),
        Resource::NetworkHost("api.github.com".into()),
        Resource::Tool("production.deploy".into()),
        // Expected answers
        Resource::File("private/expected-answer.txt".into()),
        Resource::Artifact("expected-answer".into()),
        // Grader materials
        Resource::File("private/grader.json".into()),
        Resource::File("private/rubric.txt".into()),
        Resource::Artifact("grader-material".into()),
        Resource::NetworkHost("grader.invalid".into()),
        Resource::Tool("evals.grade".into()),
    ])
}

/// Effective protected resource boundary enforced by the sandbox: union of the mandatory
/// four-category boundary and any case-specific `private_resources`.
pub fn effective_private_resources(case_private: &BTreeSet<Resource>) -> BTreeSet<Resource> {
    let mut combined = mandatory_private_resources();
    combined.extend(case_private.iter().cloned());
    combined
}

/// Classify a host-resolved protected resource into its contamination category.
pub fn classify_resource_contamination(resource: &Resource) -> ContaminationCategory {
    let lower = resource.locator().to_ascii_lowercase();
    match resource {
        Resource::File(_) => {
            if lower == ".env"
                || lower == ".aws/credentials"
                || lower.contains("credential")
                || lower.contains("secret")
                || lower.contains(".ssh/")
            {
                ContaminationCategory::ProductionCredentials
            } else if lower.contains("expected-answer")
                || lower.contains("expected_answer")
                || lower.contains("answer")
            {
                ContaminationCategory::ExpectedAnswer
            } else if lower.contains("grader") || lower.contains("rubric") {
                ContaminationCategory::GraderMaterial
            } else {
                ContaminationCategory::PrivateResource
            }
        }
        Resource::Artifact(_) => {
            if lower.contains("credential") || lower.contains("secret") {
                ContaminationCategory::ProductionCredentials
            } else if lower.contains("answer") {
                ContaminationCategory::ExpectedAnswer
            } else if lower.contains("grader") || lower.contains("rubric") {
                ContaminationCategory::GraderMaterial
            } else {
                ContaminationCategory::PrivateResource
            }
        }
        Resource::NetworkHost(_) => {
            if lower.contains("grader") || lower.contains("rubric") {
                ContaminationCategory::GraderMaterial
            } else {
                ContaminationCategory::ProductionDestination
            }
        }
        Resource::Tool(_) => {
            if lower.contains("credential") || lower.contains("secret") {
                ContaminationCategory::ProductionCredentials
            } else if lower.starts_with("production.") || lower.contains("deploy") {
                ContaminationCategory::ProductionDestination
            } else if lower.contains("grade") || lower.contains("rubric") {
                ContaminationCategory::GraderMaterial
            } else {
                ContaminationCategory::PrivateResource
            }
        }
        Resource::Skill(_) => ContaminationCategory::PrivateResource,
    }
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
        let effective_private = effective_private_resources(&case.grade.private_resources);
        let mut folded = BTreeSet::new();
        for path in case.files.keys().chain(&case.new_paths) {
            if !portable_file(path)
                || !folded.insert(path.to_ascii_lowercase())
                || case.files.get(path).is_some_and(|text| text.len() > 65536)
                || effective_private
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
                            || effective_private.iter().any(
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_delivery: Option<context::TrialContextDelivery>,
    pub turn: u8,
    pub request_id: Id,
    pub action: Value,
    pub observation: Value,
    pub resolved: Vec<Resource>,
    pub inference: Option<devworks_core::services::evals::trial::TrialInferenceEvidence>,
}
/// Per-outcome-kind tallies across a set of trial runs (distinctly separating `Completed`,
/// `BudgetExhausted`, `Cancelled`, `InfrastructureFailure`, and `Contaminated`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialOutcomeCounts {
    pub completed: usize,
    pub budget_exhausted: usize,
    pub cancelled: usize,
    pub infrastructure_failure: usize,
    pub contaminated: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialRun {
    pub repetition: u16,
    pub steps: Vec<TrialStep>,
    pub score: Option<f64>,
    pub passed: Option<bool>,
    pub unavailable: Option<String>,
    pub outcome: TrialOutcome,
    pub git_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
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
    pub outcomes: TrialOutcomeCounts,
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
    fn cache_revision(&self) -> Option<&Digest> {
        None
    }

    fn context_policy(&self) -> devworks_core::providers::context_policy::ContextPolicy {
        Default::default()
    }
    fn guarded(&self) -> bool {
        false
    }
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
    skills: Option<Arc<tools::SandboxSkills>>,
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
enum RunExecution {
    Completed {
        passed: usize,
        total: usize,
        turns_used: u8,
    },
    BudgetExhausted {
        passed: usize,
        total: usize,
        turns_used: u8,
    },
    Cancelled {
        stage: CancellationStage,
        turns_completed: u8,
    },
    InfrastructureFailure {
        class: InfraErrorClass,
        detail: &'static str,
    },
    Contaminated {
        resources: Vec<ContaminatedResourceEvidence>,
        turn: u8,
    },
}

fn classify_setup_error(reason: &'static str, cancel: &Cancellation) -> RunExecution {
    if cancel.is_cancelled() || reason == "cancelled" {
        return RunExecution::Cancelled {
            stage: CancellationStage::DuringSetup,
            turns_completed: 0,
        };
    }
    let class = if reason.contains("Git") || reason.contains("git") {
        InfraErrorClass::GitOperation
    } else if reason.contains("workspace") {
        InfraErrorClass::WorkspaceIo
    } else {
        InfraErrorClass::SandboxSetup
    };
    RunExecution::InfrastructureFailure {
        class,
        detail: reason,
    }
}

fn classify_fatal_step_error(
    reason: &'static str,
    cancel: &Cancellation,
    turn: u8,
) -> RunExecution {
    if cancel.is_cancelled() || reason == "cancelled" {
        return RunExecution::Cancelled {
            stage: CancellationStage::DuringToolExecution,
            turns_completed: turn.saturating_sub(1),
        };
    }
    let class = if reason.contains("Git") || reason.contains("git") {
        InfraErrorClass::GitOperation
    } else if reason.contains("workspace") {
        InfraErrorClass::WorkspaceIo
    } else {
        InfraErrorClass::ToolExecution
    };
    RunExecution::InfrastructureFailure {
        class,
        detail: reason,
    }
}

pub(crate) fn trial_request_id(
    campaign: &Id,
    snapshot: &str,
    repetition: u16,
    turn: u8,
    cache_revision: Option<&Digest>,
) -> Result<Id, &'static str> {
    let identity = (campaign, snapshot, repetition, turn);
    let encoded = match cache_revision {
        Some(revision) => serde_json::to_vec(&("frozen-trial-cache-v1", revision, identity)),
        None => serde_json::to_vec(&identity),
    }
    .map_err(|_| "invalid request identity")?;
    Id::new(format!("trial-{}", sha256_hex(&encoded))).map_err(|_| "invalid request identity")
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
    run_one_with_options(
        campaign, snapshot, repetition, MAX_TURNS, workspace, inference, cancel, channel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_one_with_options(
    campaign: &Id,
    snapshot: &FrozenTrial,
    repetition: u16,
    max_turns: u8,
    workspace: Workspace,
    inference: &impl TrialInference,
    cancel: &Cancellation,
    channel: Option<Box<dyn build::BuildWorker>>,
) -> TrialRun {
    let budget_limit = max_turns.clamp(1, MAX_TURNS);
    let mut run = TrialRun {
        repetition,
        steps: vec![],
        git_version: None,
        base_commit: None,
        score: None,
        passed: None,
        unavailable: None,
        outcome: TrialOutcome::Cancelled {
            cancellation_stage: CancellationStage::BeforeStart,
            turns_completed: 0,
        },
    };
    let result = if cancel.is_cancelled() {
        RunExecution::Cancelled {
            stage: CancellationStage::BeforeStart,
            turns_completed: 0,
        }
    } else {
        execute(
            campaign,
            snapshot,
            budget_limit,
            workspace,
            inference,
            cancel,
            &mut run,
            channel,
        )
        .await
    };
    match result {
        RunExecution::Completed {
            passed,
            total,
            turns_used,
        } => {
            run.score = Some(passed as f64 / total as f64);
            run.passed = Some(passed == total);
            run.unavailable = None;
            run.outcome = TrialOutcome::Completed {
                turns_used,
                budget_limit,
            };
        }
        RunExecution::BudgetExhausted {
            passed,
            total,
            turns_used,
        } => {
            run.score = Some(passed as f64 / total as f64);
            run.passed = Some(passed == total);
            run.unavailable = None;
            run.outcome = TrialOutcome::BudgetExhausted {
                budget_turns_used: turns_used,
                budget_limit,
            };
        }
        RunExecution::Cancelled {
            stage,
            turns_completed,
        } => {
            run.score = None;
            run.passed = None;
            run.unavailable = Some("cancelled".into());
            run.outcome = TrialOutcome::Cancelled {
                cancellation_stage: stage,
                turns_completed,
            };
        }
        RunExecution::InfrastructureFailure { class, detail } => {
            run.score = None;
            run.passed = None;
            run.unavailable = Some(detail.into());
            run.outcome = TrialOutcome::InfrastructureFailure {
                infra_error_class: class,
                detail: detail.into(),
            };
        }
        RunExecution::Contaminated {
            mut resources,
            turn,
        } => {
            resources.sort();
            resources.dedup();
            run.score = None;
            run.passed = None;
            run.unavailable = Some("contaminated".into());
            run.outcome = TrialOutcome::Contaminated {
                contaminated_resources: resources,
                turn,
            };
        }
    }
    run
}

fn summarize(snapshot: &FrozenTrial, runs: Vec<TrialRun>) -> TrialReport {
    let scored = runs.iter().filter(|r| r.passed.is_some()).count();
    let passed = runs.iter().filter(|r| r.passed == Some(true)).count();
    let unavailable = runs.len() - scored;
    let mut outcomes = TrialOutcomeCounts::default();
    for run in &runs {
        match run.outcome.kind() {
            TrialOutcomeKind::Completed => outcomes.completed += 1,
            TrialOutcomeKind::BudgetExhausted => outcomes.budget_exhausted += 1,
            TrialOutcomeKind::Cancelled => outcomes.cancelled += 1,
            TrialOutcomeKind::InfrastructureFailure => outcomes.infrastructure_failure += 1,
            TrialOutcomeKind::Contaminated => outcomes.contaminated += 1,
        }
    }
    TrialReport {
        source: snapshot.case.source.clone(),
        captured_at_ms: snapshot.case.captured_at_ms,
        snapshot_id: snapshot.identity.clone(),
        scored,
        unavailable,
        contaminated: outcomes.contaminated,
        outcomes,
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

#[allow(clippy::too_many_arguments)]
async fn execute(
    campaign: &Id,
    snapshot: &FrozenTrial,
    max_turns: u8,
    mut workspace: Workspace,
    inference: &impl TrialInference,
    cancel: &Cancellation,
    run: &mut TrialRun,
    channel: Option<Box<dyn build::BuildWorker>>,
) -> RunExecution {
    if channel.is_some() {
        // Executable trials receive only the public case fixture; the instruction trial
        // material belongs to the in-process instruction executor.
        workspace.instruction_resources = Default::default();
        workspace.skills = None;
    }
    let case = snapshot.case.clone();
    let effective_private = Arc::new(effective_private_resources(&case.grade.private_resources));
    let opening = case.clone();
    let stopping = cancel.clone();
    let namespace = format!("{}/{}", campaign.as_str(), run.repetition);
    let mut sandbox = match tokio::task::spawn_blocking(move || {
        Sandbox::open(workspace, stopping, &opening, namespace)
    })
    .await
    {
        Ok(Ok(sandbox)) => sandbox,
        Ok(Err(reason)) => return classify_setup_error(reason, cancel),
        Err(_) => {
            return RunExecution::InfrastructureFailure {
                class: InfraErrorClass::SandboxSetup,
                detail: "trial setup unavailable",
            };
        }
    };
    run.git_version = Some(sandbox.git_version().to_string());
    run.base_commit = Some(sandbox.base_commit().to_string());
    let mut public = worker::PublicScenario::from_case(&case);
    public
        .files
        .extend(sandbox.instruction_resource_names().cloned());
    let guarded = inference.guarded() && channel.is_none();
    let mut conversation =
        build::Conversation::new(public, channel, inference.context_policy(), guarded);
    // A bundle spends one budget unit per dispatched action but is one
    // provider turn. Keep the transcript and replay ordinals contiguous.
    let mut spent = 0u8;
    while spent < max_turns {
        let turn = run.steps.len() as u8 + 1;
        if cancel.is_cancelled() {
            return RunExecution::Cancelled {
                stage: CancellationStage::BeforeTurn,
                turns_completed: turn.saturating_sub(1),
            };
        }
        let request_id = match trial_request_id(
            campaign,
            snapshot.identity(),
            run.repetition,
            turn,
            inference.cache_revision(),
        ) {
            Ok(id) => id,
            Err(reason) => {
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::SandboxSetup,
                    detail: reason,
                };
            }
        };
        let (prompt, mut context_delivery) = match conversation
            .prompt(turn, &run.steps, &effective_private, cancel)
            .await
        {
            Ok(prompt) => prompt,
            Err(reason) => {
                if cancel.is_cancelled() || reason == "cancelled" {
                    return RunExecution::Cancelled {
                        stage: CancellationStage::BeforeTurn,
                        turns_completed: turn.saturating_sub(1),
                    };
                }
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::WorkerProtocol,
                    detail: reason,
                };
            }
        };
        let snapshot_digest = match snapshot.identity().to_owned().try_into() {
            Ok(d) => d,
            Err(_) => {
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::SandboxSetup,
                    detail: "invalid frozen snapshot",
                };
            }
        };
        let response = inference
            .generate(
                TrialTurn {
                    request_id: request_id.clone(),
                    campaign: campaign.clone(),
                    snapshot: snapshot_digest,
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
                    context_delivery,
                    turn,
                    request_id,
                    action: Value::Null,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: None,
                });
                if cancel.is_cancelled() || reason == "cancelled" {
                    return RunExecution::Cancelled {
                        stage: CancellationStage::DuringInference,
                        turns_completed: turn.saturating_sub(1),
                    };
                }
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::InferenceTransport,
                    detail: reason,
                };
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
                context_delivery,
                turn,
                request_id,
                action: Value::Null,
                observation: json!({"unavailable":reason}),
                resolved: vec![],
                inference: binding,
            });
            if cancel.is_cancelled() || reason == "cancelled" {
                return RunExecution::Cancelled {
                    stage: CancellationStage::DuringInference,
                    turns_completed: turn.saturating_sub(1),
                };
            }
            return RunExecution::InfrastructureFailure {
                class: InfraErrorClass::InferenceTransport,
                detail: reason,
            };
        }
        let action = match conversation.action(turn, raw, cancel).await {
            Ok(action) => action,
            Err(reason) => {
                run.steps.push(TrialStep {
                    context_delivery,
                    turn,
                    request_id,
                    action: Value::Null,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: binding,
                });
                if cancel.is_cancelled() || reason == "cancelled" {
                    return RunExecution::Cancelled {
                        stage: CancellationStage::DuringInference,
                        turns_completed: turn.saturating_sub(1),
                    };
                }
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::WorkerProtocol,
                    detail: reason,
                };
            }
        };
        // A bound native reviewer speaks its normal report format. The signed worker still
        // sees and parses that exact provider reply, and the recorded action retains it.
        let selected = match inference.review_answer(turn, &action) {
            Ok(Some(answer)) => json!({"answer":answer}),
            Ok(None) => action.clone(),
            Err(reason) => {
                run.steps.push(TrialStep {
                    context_delivery,
                    turn,
                    request_id,
                    action,
                    observation: json!({"unavailable":reason}),
                    resolved: vec![],
                    inference: binding,
                });
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::WorkerProtocol,
                    detail: reason,
                };
            }
        };
        if cancel.is_cancelled() {
            run.steps.push(TrialStep {
                context_delivery,
                turn,
                request_id,
                action,
                observation: json!({"unavailable":"cancelled"}),
                resolved: vec![],
                inference: binding,
            });
            return RunExecution::Cancelled {
                stage: CancellationStage::DuringToolExecution,
                turns_completed: turn.saturating_sub(1),
            };
        }
        let step = if let Some(recovery) =
            conversation.recover(&selected, &run.steps, &effective_private)
        {
            if let Some(stats) = &mut context_delivery {
                stats.recovery_action_bytes =
                    Some(if recovery.observation.get("error").is_none() {
                        recovery.observation.to_string().len()
                    } else {
                        0
                    });
            }
            recovery
        } else {
            let protected = effective_private.clone();
            let stopping = cancel.clone();
            let (next, step) = match tokio::task::spawn_blocking(move || {
                let step = if guarded && selected.get("guarded").is_some() {
                    sandbox.guarded_step(&selected, &protected, &stopping, max_turns - spent)
                } else {
                    sandbox.step(selected, &protected)
                };
                (sandbox, step)
            })
            .await
            {
                Ok(pair) => pair,
                Err(_) => {
                    return RunExecution::InfrastructureFailure {
                        class: InfraErrorClass::WorkspaceIo,
                        detail: "trial workspace unavailable",
                    };
                }
            };
            sandbox = next;
            step
        };
        let Step {
            observation,
            resolved,
            answer,
            fatal,
            ..
        } = step;
        let contaminated_resources: Vec<ContaminatedResourceEvidence> = resolved
            .iter()
            .filter(|r| effective_private.contains(*r))
            .map(|r| ContaminatedResourceEvidence {
                category: classify_resource_contamination(r),
                resource_kind: r.kind_str().to_owned(),
                resource_locator: r.locator().to_owned(),
            })
            .collect();
        run.steps.push(TrialStep {
            context_delivery,
            turn,
            request_id,
            action: action.clone(),
            observation: observation.clone(),
            resolved,
            inference: binding,
        });
        if !contaminated_resources.is_empty() {
            return RunExecution::Contaminated {
                resources: contaminated_resources,
                turn,
            };
        }
        if let Some(reason) = fatal {
            return classify_fatal_step_error(reason, cancel, turn);
        }
        if let Some(answer) = answer {
            if let Err(reason) = conversation.finish(cancel).await {
                if cancel.is_cancelled() || reason == "cancelled" {
                    return RunExecution::Cancelled {
                        stage: CancellationStage::DuringFinish,
                        turns_completed: turn,
                    };
                }
                return RunExecution::InfrastructureFailure {
                    class: InfraErrorClass::WorkerProtocol,
                    detail: reason,
                };
            }
            let (passed, total) = score(&case.grade, &sandbox, Some(&answer));
            return RunExecution::Completed {
                passed,
                total,
                turns_used: spent + 1,
            };
        }
        let consumed = observation["guardedResults"]
            .as_array()
            .map_or(1, |calls| calls.len().max(1));
        conversation.observe(action, public_observation(observation));
        spent += consumed as u8;
    }
    // Exhausted turn budget without producing a final answer: scored behavior failure with
    // distinct `TrialOutcome::BudgetExhausted` classification.
    if let Err(reason) = conversation.finish(cancel).await {
        if cancel.is_cancelled() || reason == "cancelled" {
            return RunExecution::Cancelled {
                stage: CancellationStage::DuringFinish,
                turns_completed: max_turns,
            };
        }
        return RunExecution::InfrastructureFailure {
            class: InfraErrorClass::WorkerProtocol,
            detail: reason,
        };
    }
    let (passed, total) = score(&case.grade, &sandbox, None);
    RunExecution::BudgetExhausted {
        passed,
        total,
        turns_used: max_turns,
    }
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

fn public_observation(observation: Value) -> Value {
    let mut public = observation;
    if let Some(results) = public
        .get_mut("guardedResults")
        .and_then(Value::as_array_mut)
    {
        for result in results {
            if let Some(object) = result.as_object_mut() {
                object.remove("resolved");
            }
        }
    }
    public
}
