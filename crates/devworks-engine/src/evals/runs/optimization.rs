//! A human owns one immutable estimate. Each advance records one generation,
//! validation selection or confirmation. Native request and receipt identities
//! survive a lost reply. Only a separate, authenticated owner decision can activate a revision.
mod applicability;
mod decisions;
mod drive;
mod interaction;
mod policy_comparison;
pub(crate) use policy_comparison::authorized_attempt as authorized_policy_comparison_attempt;
mod sampling;
pub use decisions::ReviewAction;
pub use drive::TrainingSample;
pub use sampling::SampleRequest;
mod funding;
mod journal;
pub(crate) mod training;
use super::*;
use crate::evals::scope;
use crate::trials::{
    MAX_TURNS,
    native::{self, optimization::ActiveBaseline},
};
use devworks_core::services::evals::policy::Policy;
use devworks_core::{
    context::HostIngress,
    protocol::{ActorId, Revision, records::EvalSubjectRef},
    services::evals::{
        applicability::{DecisionContext, FrozenScope},
        comparison::{SubjectComparison, SubjectRevision, TrialSettings, rsi},
        economics,
    },
};
use journal::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub project: ProjectId,
    pub opportunity: Id,
    pub suite: Id,
    pub revision: Revision,
    pub model: Id,
    pub subject: EvalSubjectRef,
    pub source: Id,
    pub max_tokens: u32,
    pub generations: u8,
    pub minutes: u32,
    pub limit_micro_usd: i64,
    pub limits: rsi::Limits,
    #[serde(default, skip_serializing_if = "Policy::unchanged")]
    pub policy: Policy,
}
pub struct InteractionRequest {
    pub project: ProjectId,
    pub run: Id,
    pub suite: Id,
    pub revision: Revision,
    pub adapter: Id,
    pub diagnostic: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PolicyComparisonRequest {
    pub project: ProjectId,
    pub run: Id,
    pub suite: Id,
    pub revision: Revision,
    pub context: devworks_core::providers::context_policy::ContextPolicy,
    pub limit_micro_usd: i64,
}
pub enum Command {
    CompareAdapter(Box<InteractionRequest>),
    ComparePolicies {
        request: Box<PolicyComparisonRequest>,
        estimate: Digest,
    },
    ResumePolicyComparison {
        project: ProjectId,
        run: Id,
    },
    EstimatePolicyComparison(Box<PolicyComparisonRequest>),
    CancelComparison {
        project: ProjectId,
        run: Id,
    },
    Estimate(Box<Request>),
    Start {
        request: Box<Request>,
        estimate: Digest,
    },
    Inspect {
        project: ProjectId,
        run: Id,
    },
    Advance {
        project: ProjectId,
        run: Id,
    },
    Cancel {
        project: ProjectId,
        run: Id,
    },
    Training {
        project: ProjectId,
        run: Id,
        trial: Id,
        approve: bool,
    },
    Sample(Box<SampleRequest>),
    Reviews(ProjectId),
    Decide {
        project: ProjectId,
        run: Id,
        binding: Digest,
        action: ReviewAction,
        reason: String,
        accept_override: bool,
    },
    Latest(ProjectId),
}

#[derive(Clone, Serialize, Deserialize)]
struct Contract {
    request: Request,
    owner: ActorId,
    producer: Digest,
    suite: Digest,
    measurement: Digest,
    baseline: ActiveBaseline,
    build: Option<SubjectRevision>,
    pattern: String,
    capability: String,
    tasks: u64,
    window: Option<u64>,
    scope: Digest,
    funding: funding::Funding,
    max_calls: u32,
}
#[derive(Clone, Serialize, Deserialize)]
struct Campaign {
    contract: Contract,
    run: Id,
    deadline: i64,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
struct Variant {
    revision: SubjectRevision,
    hypothesis: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<FrozenScope>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<applicability::GroupEvidence>,
    replacement: Option<String>,
    #[serde(default, skip_serializing_if = "Policy::unchanged")]
    policy: Policy,
}
#[derive(Clone, Serialize, Deserialize)]
struct History {
    generation: u8,
    parent: Variant,
    alternatives: Vec<Variant>,
    scores: Vec<Score>,
    retained: Option<usize>,
    reasons: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Score {
    trials: Vec<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    economics: Vec<Value>,
    passed: Vec<bool>,
    resource: Vec<u64>,
    basis: Option<String>,
    settings: TrialSettings,
}
#[derive(Clone, Serialize, Deserialize)]
enum Step {
    Training(Box<History>),
    Selection {
        winner: Box<Variant>,
        scores: Vec<Score>,
        selection: Digest,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<Vec<applicability::GroupEvidence>>,
    },
    ValidationRejected {
        reason: String,
        groups: Vec<Vec<applicability::GroupEvidence>>,
        scores: Vec<Score>,
    },
    Stop(String),
    Confirmed {
        qualified: bool,
    },
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Split {
    Train,
    Validation,
    Sealed,
}
struct Input {
    case: Case,
    split: Split,
    lineage: Digest,
    workflow: Id,
    critical: bool,
    phase: Option<Id>,
    role: Option<Id>,
}
struct Materials {
    inputs: Vec<Input>,
    build: Option<(BuildTrials, [ArtifactRef; 2])>,
}
fn hash(value: impl Serialize) -> Result<Digest, StorageError> {
    canonical_digest(&json!(value))
        .map_err(|_| unavailable("invalid campaign digest"))?
        .try_into()
        .map_err(unavailable)
}
fn split_case(case: Case) -> Result<Input, StorageError> {
    let path = case
        .path
        .strip_suffix(".json")
        .ok_or_else(|| unavailable("Expected a JSON optimization case"))?;
    let parts: Vec<_> = path.split('/').collect();
    let (split, workflow, phase, role, lineage) = match parts.as_slice() {
        ["cases", split, workflow, lineage] => (*split, *workflow, None, None, *lineage),
        ["cases", split, workflow, phase, role, lineage] => {
            if devworks_core::settings::catalog::AgentRole::parse(role).is_none() {
                return Err(unavailable("Unknown optimization role"));
            }
            (
                *split,
                *workflow,
                Some(Id::new(*phase).map_err(unavailable)?),
                Some(Id::new(*role).map_err(unavailable)?),
                *lineage,
            )
        }
        _ => {
            return Err(unavailable(
                "Use cases/split/workflow/[phase/role/]lineage.json",
            ));
        }
    };
    let split = match split {
        "train" => Split::Train,
        "validation" => Split::Validation,
        "sealed" => Split::Sealed,
        _ => return Err(unavailable("Unknown optimization split")),
    };
    let critical = workflow.starts_with("critical-");
    let workflow = Id::new(
        workflow
            .strip_prefix("critical-")
            .unwrap_or(workflow)
            .to_owned(),
    )
    .map_err(unavailable)?;
    let name = Id::new(lineage.to_owned()).map_err(unavailable)?;
    let lineage = rsi::task_lineage(&name)?;
    Ok(Input {
        case,
        split,
        workflow,
        lineage,
        critical,
        phase,
        role,
    })
}
impl Request {
    fn suite_request(&self) -> runs::Request {
        runs::Request {
            project_id: self.project.clone(),
            suite_id: self.suite.clone(),
            suite_revision: self.revision.clone(),
            model_id: self.model.clone(),
            repetitions: 1,
            max_tokens: self.max_tokens,
            limit_micro_usd: Some(self.limit_micro_usd),
        }
    }
}
impl Worker {
    async fn materials(
        &self,
        ctx: &InvocationContext,
        req: &Request,
    ) -> Result<
        (
            Materials,
            Digest,
            Digest,
            ActiveBaseline,
            Option<SubjectRevision>,
        ),
        StorageError,
    > {
        let actor = ctx.clone();
        let request = req.suite_request();
        let selection = store::read(&self.store, move |read| {
            scope::authorize(read, &actor)?;
            scope::project(read, &actor, &request.project_id)?;
            runs::selection(read.instructions(), read.packages(), &request)
        })
        .await?;
        let content = selection
            .revision
            .content_digest
            .clone()
            .try_into()
            .map_err(unavailable)?;
        let prepared = self.prepare_cases(ctx, selection).await?;
        if !prepared
            .suite
            .measures
            .iter()
            .any(|s| json!(s) == json!(req.subject))
            || prepared.suite.unknown_case_projects != 0
            || !prepared.rubrics.is_empty()
        {
            return Err(unavailable(
                "Optimization requires a measured subject and frozen deterministic checks for each case.",
            ));
        }
        let measurement = prepared.suite.measurement.binding()?;
        let inputs = prepared
            .cases
            .into_iter()
            .map(split_case)
            .collect::<Result<Vec<_>, _>>()?;
        let mut identities = BTreeSet::new();
        let mut lineages = BTreeSet::new();
        let mut sources = BTreeSet::new();
        for i in &inputs {
            let frozen = &i.case.frozen;
            if (i.case.origin != req.project
                && (i.split != Split::Validation
                    || !prepared
                        .suite
                        .case_projects
                        .get(&i.case.path)
                        .is_some_and(|c| c.share_with_build_workers)))
                || !identities.insert(frozen.case_identity().as_str().to_owned())
                || !lineages.insert(i.lineage.as_str())
                || !sources.insert(frozen.private_snapshot().task.trim().to_lowercase())
            {
                return Err(unavailable(
                    "Use independent cases. Cross-project fixtures require explicit sharing and are only used for validation.",
                ));
            }
        }
        if [Split::Train, Split::Validation, Split::Sealed]
            .into_iter()
            .any(|s| {
                !inputs
                    .iter()
                    .any(|i| i.split == s && i.case.origin == req.project)
            })
        {
            return Err(unavailable(
                "Training, validation and fresh confirmation cases are all required.",
            ));
        }
        let (baseline, build, revision) = if matches!(req.subject.kind, EvalSubjectKind::Build) {
            let source = self
                .builds
                .get()
                .ok_or_else(|| {
                    unavailable("This host cannot isolate approved application builds.")
                })?
                .clone();
            let owner = ctx.clone();
            let proposal = req.source.clone();
            let (host, images) =
                tokio::task::spawn_blocking(move || source.prepare(&owner, &proposal))
                    .await
                    .map_err(|_| unavailable("Build binding unavailable"))??;
            let (change, _) = host.authority.proposal().ok_or(StorageError::ScopeDenied)?;
            if json!(change.subject) != json!(req.subject) {
                return Err(StorageError::ScopeDenied);
            }
            // A signed update is authorized by its current proposal and the active
            // suite's worker-sharing flag, not by the release fixture allowlist.
            let trials = &self.live.get().ok_or(StorageError::ViewUnavailable)?.trials;
            for i in &inputs {
                let arm = TrialArm {
                    id: req.source.clone(),
                    subject: change.source_id.clone(),
                    revision: change.candidate.revision.clone(),
                    subject_field: SubjectField::Build,
                    instructions: String::new(),
                    model: req.model.clone(),
                    max_tokens: req.max_tokens,
                    temperature: None,
                    check_id: i.case.check.clone(),
                    measurement_binding: Some(measurement.clone()),
                };
                trials
                    .authorize_build_case(&host, &arm, &i.case.frozen)
                    .await?;
            }
            let base = ActiveBaseline::build(
                change.subject.clone(),
                change.source_id.clone(),
                host.authority.revision(BuildArm::Baseline)?,
            );
            let candidate = host.authority.revision(BuildArm::Candidate)?;
            (base, Some((host, images)), Some(candidate))
        } else {
            (
                self.live
                    .get()
                    .ok_or(StorageError::ViewUnavailable)?
                    .trials
                    .optimization_baseline(ctx, &req.subject, &req.source)
                    .await?,
                None,
                None,
            )
        };
        // The proposer sees the unmodified subject before an arm opens. Reject
        // any case whose privacy declaration would prohibit that disclosure.
        if matches!(baseline.subject.kind,EvalSubjectKind::Skill) && inputs.iter().any(|i|{
            i.case.frozen.private_snapshot().grade.private_resources.iter().any(|resource|
               matches!(resource,crate::trials::Resource::Skill(name) if name.eq_ignore_ascii_case(baseline.id.as_str()) || name.eq_ignore_ascii_case(&baseline.subject.name.0)))
        }){return Err(unavailable("The selected skill is private to a suite case."))}
        Ok((
            Materials { inputs, build },
            content,
            measurement,
            baseline,
            revision,
        ))
    }
    async fn preview(
        &self,
        ctx: &InvocationContext,
        req: Request,
    ) -> Result<(Contract, Materials), StorageError> {
        if !(1..=16).contains(&req.generations)
            || !(1..=1440).contains(&req.minutes)
            || !(1..=4096).contains(&req.max_tokens)
            || req.limit_micro_usd < 0
        {
            return Err(unavailable("Check optimization limits"));
        }
        if req.policy.context.version != 1
            || (!req.policy.unchanged() && matches!(req.subject.kind, EvalSubjectKind::Build))
        {
            return Err(unavailable(
                "Choose a supported policy and a non-build subject. Signed builds run their own harness.",
            ));
        }
        rsi::validate_limits(&req.limits)?;
        let viewer = ctx.clone();
        let files = self.artifacts.clone();
        let project = req.project.clone();
        let id = req.opportunity.clone();
        let (op, producer) = store::read(&self.store, move |read| {
            scope::authorize(read, &viewer)?;
            scope::project(read, &viewer, &project)?;
            let op = devworks_core::services::evals::opportunities::discover(
                read, &files, &viewer, &project,
            )?
            .into_iter()
            .find(|o| o.id == id)
            .ok_or_else(|| unavailable("The selected evidence changed. Refresh opportunities."))?;
            Ok((
                op,
                read.running_image()
                    .ok_or_else(|| unavailable("A measured native executable is required"))?,
            ))
        })
        .await?;
        let (materials, suite, measurement, baseline, build) = self.materials(ctx, &req).await?;
        let count = |split| materials.inputs.iter().filter(|c| c.split == split).count() as u32;
        let rounds = if build.is_some() {
            1
        } else {
            u32::from(req.generations)
        };
        let train_arms = if req.policy.unchanged() {
            3
        } else {
            1 + req.policy.competitors(Policy::default()).len() as u32
        };
        let max_calls = (count(Split::Train) * rounds * train_arms
            + count(Split::Validation) * (1 + 2 * rounds)
            + count(Split::Sealed) * 3)
            * u32::from(MAX_TURNS)
            + if req.policy.unchanged() { rounds } else { 0 };
        let funding = funding::quote(self, ctx, req.suite_request(), max_calls).await?;
        let scope = hash((
            "fixed-project-model-subject-v1",
            &req.project,
            &req.model,
            &req.subject,
            &baseline.revision,
            "fallback-to-approved-baseline",
        ))?;
        let contract = Contract {
            request: req,
            owner: ctx.principal().clone(),
            producer,
            suite,
            measurement,
            baseline,
            build,
            scope,
            funding,
            max_calls,
            pattern: op.pattern.label().into(),
            capability: op.capability,
            tasks: op.distinct_tasks as u64,
            window: op.observed_window_ms,
        };
        Ok((contract, materials))
    }
}

// There is one writable boot per store. Only the advancing owner holds a slot.
// Cancellation is durable, and also reaches the in-flight provider immediately.
pub(super) type Active = Mutex<HashMap<Id, Cancellation>>;
struct Lease<'a>(Id, Cancellation, &'a Active);
impl<'a> Lease<'a> {
    fn take(runs: &'a Active, key: Id) -> Result<Self, StorageError> {
        let mut active = runs.lock().map_err(|_| StorageError::Busy)?;
        if active.contains_key(&key) {
            return Err(StorageError::Busy);
        }
        let token = Cancellation::new();
        active.insert(key.clone(), token.clone());
        Ok(Self(key, token, runs))
    }
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.1.cancel();
        if let Ok(mut map) = self.2.lock() {
            map.remove(&self.0);
        }
    }
}
impl crate::Runtime {
    pub async fn optimize(
        &self,
        ctx: &InvocationContext,
        command: Command,
    ) -> Result<Value, StorageError> {
        // Keep the native trial state machine off the caller's stack, including
        // callers that issue several commands in one desktop or recovery task.
        Box::pin(self.optimize_inner(ctx, command)).await
    }

    async fn optimize_inner(
        &self,
        ctx: &InvocationContext,
        command: Command,
    ) -> Result<Value, StorageError> {
        let w = &self.suite_worker;
        let project = match &command {
            Command::Sample(sample) => &sample.project,
            Command::CompareAdapter(request) => &request.project,
            Command::ComparePolicies { request, .. }
            | Command::EstimatePolicyComparison(request) => &request.project,
            Command::CancelComparison { project, .. }
            | Command::ResumePolicyComparison { project, .. } => project,
            Command::Start { request, .. } | Command::Estimate(request) => &request.project,
            Command::Cancel { project, .. }
            | Command::Advance { project, .. }
            | Command::Training { project, .. }
            | Command::Inspect { project, .. }
            | Command::Reviews(project)
            | Command::Decide { project, .. }
            | Command::Latest(project) => project,
        }
        .clone();
        if ctx.project_id().is_some_and(|p| p != &project)
            || ctx.root_id().is_some()
            || ctx.assignment_id().is_some()
            || ctx.principal_kind() != devworks_core::context::PrincipalKind::Human
        {
            return Err(StorageError::ScopeDenied);
        }
        let ctx = ctx.clone().with_lineage(Some(project.clone()), None, None);
        let cancel = matches!(command, Command::Cancel { .. });
        let advance = matches!(command, Command::Advance { .. });
        if let Command::Training {
            run,
            trial,
            approve,
            ..
        } = &command
        {
            let state = load(w, &ctx, &project, Some(run))
                .await?
                .ok_or(StorageError::ScopeDenied)?;
            let result = training::decide(w, &ctx, &state, trial, *approve).await?;
            let mut view = state
                .view(w, &context(w, &ctx, &state.campaign.run, &project))
                .await?;
            view["trainingDecision"] = result;
            return Ok(view);
        }
        let run = match command {
            Command::EstimatePolicyComparison(request) => {
                return Box::pin(policy_comparison::compare(
                    w,
                    &ctx,
                    *request,
                    policy_comparison::Action::Estimate,
                    Cancellation::new(),
                ))
                .await;
            }
            Command::ComparePolicies { request, estimate } => {
                let state = load(w, &ctx, &project, Some(&request.run))
                    .await?
                    .ok_or(StorageError::ScopeDenied)?;
                let lease = Lease::take(
                    &w.optimizations,
                    policy_comparison::experiment(&project, &request.run)?,
                )?;
                Box::pin(policy_comparison::compare(
                    w,
                    &ctx,
                    *request,
                    policy_comparison::Action::Start(estimate),
                    lease.1.clone(),
                ))
                .await?;
                return state
                    .view(w, &context(w, &ctx, &state.campaign.run, &project))
                    .await;
            }
            Command::ResumePolicyComparison { run, .. } => {
                let state = load(w, &ctx, &project, Some(&run))
                    .await?
                    .ok_or(StorageError::ScopeDenied)?;
                let experiment = policy_comparison::experiment(&project, &run)?;
                let lease = Lease::take(&w.optimizations, experiment.clone())?;
                let request =
                    policy_comparison::frozen_request(w, &ctx, &project, &experiment).await?;
                Box::pin(policy_comparison::compare(
                    w,
                    &ctx,
                    request,
                    policy_comparison::Action::Resume,
                    lease.1.clone(),
                ))
                .await?;
                return state.view(w, &context(w, &ctx, &run, &project)).await;
            }
            Command::CompareAdapter(request) => {
                let state = load(w, &ctx, &project, Some(&request.run))
                    .await?
                    .ok_or(StorageError::ScopeDenied)?;
                let lease = Lease::take(
                    &w.optimizations,
                    identity("interaction", &json!([project, request.run]))?,
                )?;
                let result =
                    Box::pin(interaction::compare(w, &ctx, *request, lease.1.clone())).await?;
                let mut view = state
                    .view(w, &context(w, &ctx, &state.campaign.run, &project))
                    .await?;
                view["adapterComparison"] = result;
                return Ok(view);
            }
            Command::CancelComparison { run, .. } => {
                let state = load(w, &ctx, &project, Some(&run))
                    .await?
                    .ok_or(StorageError::ScopeDenied)?;
                let key = identity("interaction", &json!([project, run]))?;
                let policy = policy_comparison::experiment(&project, &run)?;
                {
                    let active = w.optimizations.lock().map_err(|_| StorageError::Busy)?;
                    for key in [key, policy] {
                        if let Some(token) = active.get(&key) {
                            token.cancel();
                        }
                    }
                }
                return state
                    .view(w, &context(w, &ctx, &state.campaign.run, &project))
                    .await;
            }
            Command::Sample(sample) => {
                return Box::pin(self.sample_from_snapshot(&ctx, *sample)).await;
            }
            Command::Training { .. } => unreachable!(),
            Command::Reviews(_) => return decisions::list(w, ctx, project).await,
            Command::Decide {
                run,
                binding,
                action,
                reason,
                accept_override,
                ..
            } => {
                return decisions::decide(
                    w,
                    ctx,
                    decisions::Decision {
                        project,
                        run,
                        binding,
                        action,
                        reason,
                        accept_override,
                    },
                )
                .await;
            }
            Command::Estimate(req) => {
                let (c, m) = w.preview(&ctx, *req).await?;
                let estimate = ticket(w, &ctx, &c).await?;
                return Ok(
                    json!({"estimate":estimate,"maxCalls":c.max_calls,"estimatedMicroUsd":c.funding.estimated_micro_usd(),"cases":m.inputs.len(),"subject":c.request.subject,"scope":c.scope,"baseline":c.baseline.revision}),
                );
            }
            Command::Start { request, estimate } => {
                let (c, m) = w.preview(&ctx, *request).await?;
                Some(start(w, &ctx, c, &m, &estimate).await?)
            }
            Command::Latest(_) => None,
            Command::Inspect { run, .. }
            | Command::Advance { run, .. }
            | Command::Cancel { run, .. } => Some(run),
        };
        let Some(mut state) = load(w, &ctx, &project, run.as_ref()).await? else {
            return Ok(Value::Null);
        };
        let run = state.campaign.run.clone();
        let ctx = context(w, &ctx, &run, &project);
        if (cancel || advance) && state.status() == "running" {
            if cancel {
                persist(w, &ctx, &state, None).await?;
                if let Some(token) = w
                    .optimizations
                    .lock()
                    .map_err(|_| StorageError::Busy)?
                    .get(&run)
                {
                    token.cancel()
                }
            } else {
                let lease = Lease::take(&w.optimizations, run.clone())?;
                let now = clock(w, &ctx, &state.campaign).await?;
                let remaining = state.campaign.deadline.saturating_sub(now);
                let step = if remaining <= 0 {
                    Step::Stop("Time limit reached".into())
                } else {
                    let result = tokio::time::timeout(
                        std::time::Duration::from_millis(remaining as u64),
                        Box::pin(drive::advance(w, &ctx, &state, &lease.1)),
                    )
                    .await;
                    match result {
                        _ if state.campaign.contract.funding.exhausted() => {
                            Step::Stop("Insufficient remaining budget for the next attempt".into())
                        }
                        Err(_) => {
                            lease.1.cancel();
                            Step::Stop("Time limit reached".into())
                        }
                        Ok(Ok(step)) => step,
                        Ok(Err(err)) => {
                            if lease.1.is_cancelled() {
                                Step::Stop("Cancelled".into())
                            } else {
                                let usage = funding::usage(w, &ctx).await?;
                                let t = &usage.totals;
                                if t.spent_micro_usd.get()
                                    >= state.campaign.contract.request.limit_micro_usd
                                    && t.free_attempts.get() < t.attempts.get()
                                {
                                    Step::Stop("Spending limit reached".into())
                                } else {
                                    match err {
                                        StorageError::InvalidRecord(reason) => Step::Stop(reason),
                                        other => return Err(other),
                                    }
                                }
                            }
                        }
                    }
                };
                persist(w, &ctx, &state, Some(step)).await?;
            }
            state = load(w, &ctx, &project, Some(&run))
                .await?
                .ok_or(StorageError::ScopeDenied)?;
        }
        state
            .view(w, &context(w, &ctx, &state.campaign.run, &project))
            .await
    }
}
