//! Admission and durable ownership for an evaluation suite run.
use crate::context::{HostIngress, InvocationContext, PrincipalKind};
use crate::fingerprint::canonical_digest;
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::operations::{OperationInput, evals as ops};
use crate::ports::storage::*;
use crate::ports::usage::{PriceQuery, PriceResolver};
use crate::ports::{
    AuthorityFence, CommandHandler, Decided, HandlerFailure, IdKind, IdSource, Preparation,
    Prepared, QueryAnswer, QueryHandler,
};
use crate::protocol::provider::Digest;
use crate::protocol::records::*;
use crate::protocol::results::{DomainDecision, OperationResult};
use crate::protocol::support::BoundedList;
use crate::protocol::{
    ActorId, CorrelationId, Counter, DomainErrorCode, DomainFault, EventId, Id, OperationId,
    OperationState, ProjectId, Revision, RootId, StoreId,
};
use crate::services::effect_job;
use crate::services::instructions::{package_suites, suite};
use crate::services::kernel::{
    Failure, Refusal, content, counter, decided, not_found, project_visible, query_fault, rev,
};
use crate::services::router::{AuxiliaryRequest, InferenceRouter, Purpose};
use crate::services::usage::{
    meter::InputSemantics,
    pricing::{self, PricingContext},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

pub mod funding;
mod proposal;
pub use proposal::{
    Binding as ProposalBinding, ProposalSourceKind, load_run_for_operation, materialize_proposal,
    queue_proposal,
};

pub const ESTIMATE: &str = "evals.suite_run_estimate";
pub const START: &str = "evals.start_suite_run";
pub const READ: &str = "evals.suite_run";
pub const SCHEDULE: &str = "evals.schedule_suite_run";
pub const POLICY: &str = "evals.suite_run_policy";
pub const CONFIGURE: &str = "evals.configure_suite_runs";
pub const OPERATIONS: [&str; 6] = [ESTIMATE, START, READ, SCHEDULE, CONFIGURE, POLICY];
pub const CONSUMER: &str = "eval_suite_runs";
const HEADER: &str = "suite/run";
const TERMINAL: &str = "suite/terminal";
const MAX_TRIALS: usize = 128;
const MAX_RUBRICS: usize = 16;
pub const MAX_TURNS: i64 = 64;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub project_id: ProjectId,
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub model_id: Id,
    pub repetitions: u16,
    pub max_tokens: u32,
    pub limit_micro_usd: Option<i64>,
}
impl Request {
    fn check(&self) -> Result<(), StorageError> {
        if self.repetitions == 0
            || usize::from(self.repetitions) > MAX_TRIALS
            || !(1..=4096).contains(&self.max_tokens)
            || self.limit_micro_usd.is_some_and(|limit| limit < 0)
        {
            return Err(super::invalid(
                "invalid suite repetitions, output tokens or spending limit",
            ));
        }
        Ok(())
    }
}

fn input(
    project_id: &ProjectId,
    suite_id: &Id,
    suite_revision: &Revision,
    model_id: &Id,
    repetitions: &Counter,
    max_tokens: &Counter,
    limit: Option<&Counter>,
) -> Result<Request, StorageError> {
    let request = Request {
        project_id: project_id.clone(),
        suite_id: suite_id.clone(),
        suite_revision: suite_revision.clone(),
        model_id: model_id.clone(),
        repetitions: u16::try_from(repetitions.get())
            .map_err(|_| super::invalid("trial repetitions"))?,
        max_tokens: u32::try_from(max_tokens.get())
            .map_err(|_| super::invalid("trial output tokens"))?,
        limit_micro_usd: limit.map(Counter::get),
    };
    request.check()?;
    Ok(request)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Policy {
    owner: ActorId,
    restore_epoch: i64,
    project_epoch: i64,
    enabled: bool,
    auto_run_proposals: bool,
    model_id: Id,
    repetitions: u16,
    max_tokens: u32,
    limit_micro_usd: i64,
    managed_assignment_id: Option<crate::protocol::AssignmentId>,
}

fn policy_key(suite: &Id) -> String {
    format!("eval.suite.runs.{}", suite.as_str())
}
fn policy_for(
    read: &dyn ConfigurationRead,
    request: &Request,
) -> Result<Option<(i64, Policy)>, StorageError> {
    read.current(
        &ConfigScope::Project(request.project_id.clone()),
        &policy_key(&request.suite_id),
    )?
    .map(|p| Ok((p.revision, decode(p.body)?)))
    .transpose()
}
fn match_policy(policy: &Policy, request: &Request, cap: bool) -> bool {
    policy.enabled
        && policy.model_id == request.model_id
        && policy.max_tokens >= request.max_tokens
        && policy.repetitions >= request.repetitions
        && (!cap
            || request
                .limit_micro_usd
                .is_some_and(|limit| limit <= policy.limit_micro_usd))
}

pub struct Selection {
    pub snapshot: EvalSuiteSnapshot,
    pub suite: Option<super::measurement::ResolvedSuite>,
    pub revision: StoredInstructionRevision,
    pub package: Option<EvalSuitePackage>,
    pub measured_package_contributions: Vec<String>,
}

pub fn selection(
    instructions: &dyn InstructionRead,
    packages: &dyn PackageRegistryRead,
    request: &Request,
) -> Result<Selection, StorageError> {
    let (item, revision) = active_revision(instructions, request)?;
    selection_in(packages, request, item, revision)
}

fn active_revision(
    instructions: &dyn InstructionRead,
    request: &Request,
) -> Result<(StoredInstructionItem, StoredInstructionRevision), StorageError> {
    let item = instructions
        .instruction_item(&request.suite_id)?
        .filter(|item| {
            item.kind == InstructionKind::Suite
                && item.enabled
                && item.present
                && item.confined_project.is_none()
                && item.active_revision == Some(request.suite_revision.get())
                && item
                    .scope
                    .project_id()
                    .is_none_or(|p| p == &request.project_id)
                && item.scope.repository_id().is_none()
        })
        .ok_or_else(|| StorageError::NotFound {
            kind: "active_eval_suite",
            id: request.suite_id.as_str().into(),
        })?;
    let revision = instructions
        .instruction_revision(&item.id, request.suite_revision.get())?
        .filter(|r| r.state == InstructionRevisionState::Approved && r.confined_project.is_none())
        .ok_or(StorageError::ScopeDenied)?;
    Ok((item, revision))
}

fn selection_in(
    packages: &dyn PackageRegistryRead,
    request: &Request,
    item: StoredInstructionItem,
    revision: StoredInstructionRevision,
) -> Result<Selection, StorageError> {
    let package = if item.origin == InstructionOrigin::Package {
        if !package_suites::active_for_scope(
            packages,
            &ConfigScope::Project(request.project_id.clone()),
            &revision,
        )? {
            return Err(StorageError::ScopeDenied);
        }
        let package = package_suites::origin(&revision)?;
        let version = packages
            .package_version(
                package.package_id.as_str(),
                package.manifest_digest.as_str(),
            )?
            .ok_or(StorageError::ScopeDenied)?;
        if version.approval.is_none() {
            return Err(StorageError::ScopeDenied);
        }
        Some(package)
    } else {
        None
    };
    let selected = super::measurement::resolve(&item, &revision)?;
    let parsed = suite::parsed_of(&revision)?;
    let measured_package_contributions = if package.is_some() {
        parsed
            .measures
            .into_iter()
            .map(|subject| subject.name.0)
            .collect()
    } else {
        Vec::new()
    };
    let snapshot = EvalSuiteSnapshot {
        id: item.id,
        revision: request.suite_revision.clone(),
        name: crate::services::kernel::label(&item.name, "Evaluation suite"),
        checks: BoundedList(parsed.checks),
    };
    Ok(Selection {
        snapshot,
        suite: selected,
        revision,
        package,
        measured_package_contributions,
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Quote {
    model: Id,
    connection: Id,
    upstream: String,
    profile: String,
    account_revision: i64,
    connection_revision: i64,
    model_revision: i64,
    price_generation: i64,
    price_override_revision: i64,
    cost: Option<i64>,
    complete: bool,
}

impl Quote {
    fn recheck(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        self.recheck_price(tx)?;
        self.recheck_route(tx)
    }

    fn recheck_price(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if tx.usage().price_revision()? != self.price_generation
            || tx.usage().price_override_revision(&self.model)? != self.price_override_revision
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    fn recheck_route(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if tx
            .router()
            .route_model(&self.model)?
            .is_none_or(|m| m.revision != self.model_revision)
            || tx.router().connection(&self.connection)?.is_none_or(|c| {
                c.revision != self.connection_revision
                    || c.account_revision != self.account_revision
            })
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    fn matches(&self, admitted: &crate::services::usage::accounting::AdmittedSnapshot) -> bool {
        admitted.query.catalog_model_id == self.model
            && admitted.query.connection_id == self.connection
            && admitted.query.endpoint_profile == self.profile
            && admitted.quoted_provider_model_id.as_deref() == Some(self.upstream.as_str())
            && admitted.price_generation == self.price_generation
            && admitted.override_revision == self.price_override_revision
    }
}

fn quote(
    read: &dyn ReadSnapshot,
    router: &InferenceRouter,
    model: &Id,
    max_tokens: u32,
) -> Result<Quote, StorageError> {
    let route = router
        .route_auxiliary(
            read,
            &AuxiliaryRequest {
                intent: RouteIntent::Model {
                    model_id: model.clone(),
                },
                purpose: Purpose::Enrichment,
                session_id: None,
                effort: EffortName::Default,
                required_capabilities: vec![],
            },
        )?
        .map_err(|_| super::invalid("suite model is unavailable through the router"))?;
    quote_route(read, route, max_tokens)
}

fn quote_route(
    read: &dyn ReadSnapshot,
    route: crate::services::router::AuxiliaryRoute,
    max_tokens: u32,
) -> Result<Quote, StorageError> {
    let record = read
        .router()
        .route_model(&route.model_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let connection = read
        .router()
        .connection(&route.connection_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let context_tokens = record.context_tokens.unwrap_or(16_384);
    if i64::from(max_tokens) > (context_tokens / 4).clamp(1, 4096)
        || route.endpoint_profile == "CodexSubscriptionResponses"
    {
        return Err(super::invalid(
            "suite output limit is unavailable on this model",
        ));
    }
    let tariff = crate::services::prices::CatalogPriceResolver.quote(
        read,
        &PriceQuery {
            catalog_model_id: route.model_id.clone(),
            provider_model_id: Some(route.upstream_model_id.clone()),
            connection_id: route.connection_id.clone(),
            endpoint_profile: route.endpoint_profile.clone(),
            service_tier: None,
            input_tokens: None,
            cache_write_ttl_ms: None,
            processing_region: None,
            required_modalities: vec!["Text".into()],
        },
    )?;
    let estimate = pricing::reservation(
        &tariff,
        context_tokens.saturating_sub(i64::from(max_tokens)),
        i64::from(max_tokens),
        &PricingContext {
            input_semantics: InputSemantics::Unknown,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        &[],
    )
    .map_err(|_| super::invalid("suite model price overflow"))?;
    let query_model = route.model_id.clone();
    Ok(Quote {
        model: route.model_id,
        connection: route.connection_id,
        upstream: route.upstream_model_id,
        profile: route.endpoint_profile,
        account_revision: connection.account_revision,
        connection_revision: connection.revision,
        model_revision: record.revision,
        price_generation: read.usage().price_revision()?,
        price_override_revision: read.usage().price_override_revision(&query_model)?,
        cost: estimate.tracked_micro_usd,
        complete: estimate.monetary_complete,
    })
}

/// The accepted commit binds the estimate's inputs before any provider invocation.
#[derive(Clone, Deserialize, Serialize)]
pub struct Plan {
    pub request: Request,
    pub estimate: EvalSuiteRunEstimate,
    pub content: Digest,
    pub sessions: Vec<Id>,
    pub measured_package_contributions: Vec<String>,
    quotes: Vec<Quote>,
}
impl Plan {
    fn recheck(
        &self,
        tx: &mut dyn WriteTransaction,
        check_quotes: bool,
    ) -> Result<(), StorageError> {
        let (item, revision) = active_revision(tx.instructions(), &self.request)?;
        let current = selection_in(tx.packages(), &self.request, item, revision)?;
        if current.revision.content_digest != self.content.as_str()
            || json!(current.package) != json!(self.estimate.package)
            || current.measured_package_contributions != self.measured_package_contributions
        {
            return Err(StorageError::ScopeDenied);
        }
        if !check_quotes {
            return Ok(());
        }
        for quote in &self.quotes {
            quote.recheck(tx)?;
        }
        Ok(())
    }
}

fn add_cost(total: &mut Option<i64>, quote: &Quote, count: i64) -> Result<(), StorageError> {
    if let Some(cost) = quote.cost {
        *total = Some(
            total
                .unwrap_or_default()
                .checked_add(
                    cost.checked_mul(count)
                        .ok_or_else(|| super::invalid("suite price estimate overflow"))?,
                )
                .ok_or_else(|| super::invalid("suite price estimate overflow"))?,
        );
    }
    Ok(())
}

/// Price only the votes added to a direct proposal comparison. Trial execution
/// keeps its existing request and accounting; queued suite runs quote both.
pub struct DirectRubricPlan {
    request: Request,
    content: Digest,
    archive_epoch: i64,
    quotes: Vec<Quote>,
    pub estimate: EvalSuiteRunEstimate,
}

pub struct DirectRubricInput<'a> {
    pub measurement: &'a super::comparison::MeasurementRevision,
    pub experiment: &'a Id,
    pub pairs: usize,
    pub rubrics: &'a [super::rubric::Rubric],
}

impl DirectRubricPlan {
    pub fn prepare(
        read: &dyn ReadSnapshot,
        router: &InferenceRouter,
        ctx: &InvocationContext,
        request: Request,
        input: DirectRubricInput<'_>,
    ) -> Result<Self, StorageError> {
        let DirectRubricInput {
            measurement,
            experiment,
            pairs,
            rubrics,
        } = input;
        request.check()?;
        visible(ctx, &request.project_id, read.projects())?;
        let archive_epoch = read
            .projects()
            .project(&request.project_id)?
            .ok_or(StorageError::ScopeDenied)?
            .archive_epoch;
        let (_, active) = active_revision(read.instructions(), &request)?;
        if active.content_digest != measurement.suite_content.as_str() {
            return Err(StorageError::ScopeDenied);
        }
        if pairs == 0
            || pairs > MAX_TRIALS / 2
            || rubrics.len() > MAX_RUBRICS
            || rubrics.len() * pairs > MAX_TRIALS
        {
            return Err(super::invalid("too many paired trials or rubric instances"));
        }
        let mut estimated = Some(0);
        let mut expected_votes = 0;
        let mut quotes = Vec::new();
        for rubric in rubrics {
            let route = quote(read, router, &rubric.judge.model, rubric.judge.max_tokens)?;
            let votes = pairs * usize::from(rubric.judge.votes);
            add_cost(&mut estimated, &route, votes as i64)?;
            expected_votes += votes;
            quotes.push(route);
        }
        let complete = quotes.iter().all(|quote| quote.complete);
        let fingerprint = canonical_digest(&json!([
            experiment,
            measurement,
            request,
            archive_epoch,
            pairs,
            rubrics,
            quotes
        ]))
        .map_err(|_| super::invalid("rubric estimate identity"))?;
        Ok(Self {
            request,
            content: measurement.suite_content.clone(),
            archive_epoch,
            quotes,
            estimate: EvalSuiteRunEstimate {
                fingerprint: Digest(fingerprint),
                expected_trials: counter((2 * pairs) as i64),
                expected_votes: counter(expected_votes as i64),
                expected_recorded_runs: counter(0),
                estimated_micro_usd: estimated.map(counter),
                monetary_complete: complete,
                package: None,
            },
        })
    }

    pub fn authorize_attempt(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        let (_, active) = active_revision(tx.instructions(), &self.request)?;
        if active.content_digest != self.content.as_str()
            || !tx
                .projects()
                .project(&self.request.project_id)?
                .is_some_and(|project| {
                    project.lifecycle == ACTIVE && project.archive_epoch == self.archive_epoch
                })
        {
            return Err(StorageError::ScopeDenied);
        }
        let admitted = crate::services::usage::accounting::snapshot(attempt)?;
        self.quotes
            .iter()
            .find(|quote| quote.matches(&admitted))
            .ok_or(StorageError::ScopeDenied)?
            .recheck(tx)
    }
}

pub struct Service {
    ids: Arc<dyn IdSource>,
    router: Option<Arc<InferenceRouter>>,
    trial_available: bool,
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<crate::services::artifacts::ArtifactService>,
}
impl Service {
    pub fn new(
        ids: Arc<dyn IdSource>,
        router: Option<Arc<InferenceRouter>>,
        trial_available: bool,
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<crate::services::artifacts::ArtifactService>,
    ) -> Self {
        Self {
            ids,
            router,
            trial_available,
            store,
            artifacts,
        }
    }

    fn plan(
        &self,
        read: &dyn ReadSnapshot,
        request: &Request,
        ctx: &InvocationContext,
        proposal: Option<&ProposalBinding>,
    ) -> Result<Plan, StorageError> {
        let selected = selection(read.instructions(), read.packages(), request)?;
        let is_pair = proposal.is_some();
        let native = selected
            .suite
            .as_ref()
            .filter(|_| selected.package.is_none());
        let cases = native.map_or(0, |suite| suite.case_projects.len());
        let trials = cases * usize::from(request.repetitions) * if is_pair { 2 } else { 1 };
        if trials > MAX_TRIALS || native.is_some_and(|suite| suite.unknown_case_projects != 0) {
            return Err(super::invalid(
                "the suite must define exact frozen trial cases within the run bound",
            ));
        }
        let mut quotes = Vec::new();
        let mut estimated = None;
        let mut expected_votes = 0;
        let mut route_complete = true;
        if trials > 0 {
            let router = self
                .router
                .as_deref()
                .ok_or(StorageError::ViewUnavailable)?;
            if !self.trial_available {
                return Err(super::invalid(
                    "live trial execution is unavailable for this suite",
                ));
            }
            if let Some(binding) = proposal.filter(|p| {
                matches!(p.kind, ProposalSourceKind::Settings)
                    && matches!(p.change.subject.kind, EvalSubjectKind::Routing)
            }) {
                let key = binding.change.subject.name.0.as_str();
                if crate::services::router::TIERS
                    .iter()
                    .any(|(_, name)| *name == key)
                {
                    for candidate in [false, true] {
                        let (_, _, members) = super::adoption::settings::trial_value(
                            read,
                            ctx,
                            &binding.proposal,
                            key,
                            candidate,
                        )?;
                        let members: Vec<Id> = decode(members)?;
                        for turn in 0..request.repetitions {
                            match router.trial_tier_route(read, key, members.clone(), turn) {
                                Ok(route) => {
                                    let route = quote_route(read, route, request.max_tokens)?;
                                    add_cost(&mut estimated, &route, (cases as i64) * MAX_TURNS)?;
                                    quotes.push(route);
                                }
                                Err(StorageError::ViewUnavailable) => route_complete = false,
                                Err(error) => return Err(error),
                            }
                        }
                    }
                } else {
                    // In Managed Auto the classifier output determines the conversation lane.
                    // An estimate for the form's model would hide unresolved actual routing.
                    route_complete = false;
                }
            } else {
                let route = quote(read, router, &request.model_id, request.max_tokens)?;
                add_cost(&mut estimated, &route, trials as i64 * MAX_TURNS)?;
                quotes.push(route);
            }
            let rubrics = load_rubrics(
                self.store.as_ref(),
                &self.artifacts,
                ctx,
                &selected.revision,
            )?;
            let instances = if is_pair { trials / 2 } else { trials };
            if rubrics.len() > MAX_RUBRICS || rubrics.len() * instances > MAX_TRIALS {
                return Err(super::invalid("too many suite rubric instances"));
            }
            for rubric in rubrics {
                let judge = rubric.judge;
                let route = quote(read, router, &judge.model, judge.max_tokens)?;
                let votes = instances * usize::from(judge.votes);
                add_cost(&mut estimated, &route, votes as i64)?;
                expected_votes += votes;
                quotes.push(route);
            }
        }
        let sessions = if trials == 0 && !is_pair {
            recorded_sessions(read, request, ctx)?
        } else {
            Vec::new()
        };
        let complete = route_complete && quotes.iter().all(|q| q.complete);
        if trials == 0 {
            estimated = Some(0);
        }
        let digest = canonical_digest(&json!([
            request,
            is_pair,
            selected.revision.content_digest,
            selected.package,
            sessions,
            trials,
            expected_votes,
            estimated,
            complete,
            quotes
        ]))
        .map_err(|_| super::invalid("suite estimate identity"))?;
        Ok(Plan {
            request: request.clone(),
            estimate: EvalSuiteRunEstimate {
                fingerprint: Digest(digest),
                expected_trials: counter(trials as i64),
                expected_votes: counter(expected_votes as i64),
                expected_recorded_runs: counter(sessions.len() as i64),
                estimated_micro_usd: estimated.map(counter),
                monetary_complete: complete,
                package: selected.package,
            },
            content: Digest::try_from(selected.revision.content_digest).map_err(super::invalid)?,
            sessions,
            measured_package_contributions: selected.measured_package_contributions,
            quotes,
        })
    }
}

pub fn load_rubrics(
    store: &dyn ApplicationStore,
    artifacts: &crate::services::artifacts::ArtifactService,
    ctx: &InvocationContext,
    revision: &StoredInstructionRevision,
) -> Result<Vec<super::rubric::Rubric>, StorageError> {
    let resources = revision
        .resources
        .as_array()
        .ok_or_else(|| super::invalid("invalid suite resources"))?;
    let mut rubrics: Vec<super::rubric::Rubric> = Vec::new();
    for resource in resources.iter().filter(|r| {
        r["path"]
            .as_str()
            .is_some_and(|p| p.starts_with("rubrics/") && p.ends_with(".json"))
    }) {
        let reference: crate::protocol::provider::ArtifactRef =
            decode(resource["artifact"].clone())?;
        if resource["sha256"].as_str() != Some(reference.sha256.as_str()) {
            return Err(StorageError::ScopeDenied);
        }
        let (bytes, _) = artifacts
            .read_exact(store, ctx, &reference, 64 * 1024)
            .map_err(|_| super::invalid("approved rubric unavailable"))?;
        let rubric: super::rubric::Rubric = serde_json::from_slice(&bytes)
            .map_err(|_| super::invalid("invalid executable rubric"))?;
        if rubrics.iter().any(|prior| prior.id == rubric.id)
            || !(3..=15).contains(&rubric.judge.votes)
            || !(1..=4096).contains(&rubric.judge.max_tokens)
            || rubric.instructions.trim().is_empty()
            || rubric.rule_reference.trim().is_empty()
            || rubric
                .judge
                .temperature
                .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
        {
            return Err(super::invalid("invalid or duplicate executable rubric"));
        }
        rubrics.push(rubric);
    }
    Ok(rubrics)
}

fn recorded_sessions(
    read: &dyn ReadSnapshot,
    request: &Request,
    ctx: &InvocationContext,
) -> Result<Vec<Id>, StorageError> {
    let mut after = None;
    let scope = match (ctx.root_id(), ctx.session_id()) {
        (Some(root), _) => SessionScope::Root(request.project_id.clone(), root.clone()),
        (None, Some(session)) if ctx.principal_kind() != PrincipalKind::Human => {
            SessionScope::One(session.clone())
        }
        _ => SessionScope::Project(request.project_id.clone()),
    };
    let mut ids = Vec::new();
    loop {
        let page = read
            .sessions()
            .sessions(&scope, None, after.as_ref(), MAX_PAGE)?;
        for s in &page {
            if super::automatic::automatically_eligible(read.runs(), s)? {
                ids.push(s.id.clone());
                if ids.len() >= usize::from(request.repetitions) {
                    return Ok(ids);
                }
            }
        }
        if page.len() < usize::from(MAX_PAGE) {
            return Ok(ids);
        }
        after = page.last().map(|s| SessionPosition {
            id: s.id.clone(),
            created_at_ms: s.created_at_ms,
        });
    }
}

fn decode<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, StorageError> {
    serde_json::from_value(value)
        .map_err(|e| StorageError::InvalidRecord(format!("invalid suite run data: {e}")))
}

fn visible(
    ctx: &InvocationContext,
    project: &ProjectId,
    projects: &dyn ProjectRead,
) -> Result<(), StorageError> {
    if !project_visible(ctx, Some(project))
        || !projects
            .project(project)?
            .is_some_and(|p| p.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

fn project_epoch(tx: &mut dyn WriteTransaction, project: &ProjectId) -> Result<i64, StorageError> {
    Ok(tx
        .projects()
        .project(project)?
        .ok_or(StorageError::ScopeDenied)?
        .archive_epoch)
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Run {
    pub id: Id,
    pub plan: Plan,
    pub trigger: EvalSuiteRunTrigger,
    pub runner: ActorId,
    pub caller: ActorId,
    root: Option<RootId>,
    pub proposal: Option<proposal::Binding>,
    pub managed_assignment_id: Option<crate::protocol::AssignmentId>,
    caller_kind: String,
    source_context: Value,
    store_id: StoreId,
    restore_epoch: i64,
    project_epoch: i64,
    policy_revision: Option<i64>,
    controls: Vec<(RootId, i64)>,
    assignment_generation: Option<i64>,
    fences: Vec<AuthorityFence>,
}
impl Run {
    pub fn from_operation(operation: &OperationRecord) -> Result<Self, StorageError> {
        let run: Self = decode(operation.payload.clone())?;
        if operation.id.0 != run.id || !matches!(operation.capability.as_str(), START | SCHEDULE) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(run)
    }

    pub fn validate(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let op = OperationId(self.id.clone());
        if tx
            .operations()
            .operation(&op)?
            .is_none_or(|saved| saved.state != OperationState::Dispatching)
        {
            return Err(StorageError::ScopeDenied);
        }
        let _ = effect_job::restore(
            tx,
            &effect_job::JobBinding {
                store_id: &self.store_id,
                restore_epoch: self.restore_epoch,
                fences: &self.fences,
                actor: &self.caller,
                actor_kind: &self.caller_kind,
                source_context: &self.source_context,
                control_roots: &self.controls,
                assignment_generation: self.assignment_generation,
            },
            &op,
        )?;
        let request = &self.plan.request;
        if tx.actors().actor_kind(&self.runner)? != Some(PrincipalKind::Human)
            || project_epoch(tx, &request.project_id)? != self.project_epoch
            || !tx
                .projects()
                .project(&request.project_id)?
                .is_some_and(|p| p.lifecycle == ACTIVE)
        {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(expected) = self.policy_revision {
            let current = policy_for(tx.configuration(), request)?;
            if current.is_none_or(|(revision, p)| {
                revision != expected || !match_policy(&p, request, true)
            }) {
                return Err(StorageError::ScopeDenied);
            }
        }
        if let EvalSuiteRunTrigger::Scheduled { job_run_id } = &self.trigger {
            let (owner, occurrence) = schedule_owner(tx, job_run_id, request)?;
            if owner != self.runner {
                return Err(StorageError::ScopeDenied);
            }
            // The native scheduler attaches the Accepted child after gateway admission.
            // Do not reserve against a run revision the handoff is about to replace.
            match occurrence.inner_operation_id {
                Some(inner) if inner == op => {}
                None => return Err(StorageError::Busy),
                Some(_) => return Err(StorageError::ScopeDenied),
            }
        }
        if let Some(binding) = &self.proposal {
            binding.validate(tx)?;
        }
        self.plan.recheck(tx, false)
    }

    pub fn execution_context(
        &self,
        store: &dyn ApplicationStore,
    ) -> Result<InvocationContext, StorageError> {
        let info = store.info();
        if info.store_id != self.store_id || info.restore_epoch != self.restore_epoch {
            return Err(StorageError::ScopeDenied);
        }
        let policy = read_snapshot(store, &ReadOptions::default(), |read| {
            crate::authority::policy::resolve_policy(
                read.configuration(),
                Some(&self.plan.request.project_id),
            )
        })?;
        let policy_revision = policy
            .profile_source
            .as_ref()
            .map_or(1, |source| source.revision);
        let context = HostIngress::new(store)
            .context(
                self.runner.clone(),
                PrincipalKind::Human,
                self.id.clone(),
                self.id.clone(),
                Counter::new(self.restore_epoch).map_err(super::invalid)?,
                rev(policy_revision),
            )
            .with_lineage(
                Some(self.plan.request.project_id.clone()),
                self.root.clone(),
                None,
            );
        Ok(match &self.trigger {
            EvalSuiteRunTrigger::Scheduled { job_run_id } => {
                context.with_job_run(job_run_id.clone())
            }
            _ => context,
        })
    }

    pub fn usage_session(&self) -> Id {
        usage_session(&self.id)
    }
}

pub fn usage_session(run: &Id) -> Id {
    Id::new(format!(
        "{HOST_SESSION_PREFIX}eval-{}",
        crate::fingerprint::sha256_hex(run.as_str().as_bytes())
    ))
    .expect("bounded suite usage session id")
}

fn schedule_owner(
    tx: &mut dyn WriteTransaction,
    run_id: &Id,
    request: &Request,
) -> Result<(ActorId, StoredJobRun), StorageError> {
    let run = crate::services::jobs::discovery::owned_run(tx, run_id)?;
    let job = tx
        .jobs()
        .job(&run.job_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let owner = job.authorized_by.clone().ok_or(StorageError::ScopeDenied)?;
    if run.project_id.as_ref() != Some(&request.project_id)
        || request.limit_micro_usd.is_some()
        || run.cancel_requested
        || run.hold.is_some()
        || run.status != "Running"
        || !job.authorized
        || !job.enabled
        || job.hold.is_some()
        || job.deleted_at_ms.is_some()
        || job.revision != run.job_revision
        || job.definition != run.definition
        || job.activated_epoch != tx.store().restore_epoch
        || job.project_epoch != project_epoch(tx, &request.project_id)?
        || tx.actors().actor_kind(&owner)? != Some(PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    let definition: JobDefinition = serde_json::from_str(&run.definition)
        .map_err(|_| super::invalid("invalid scheduled suite definition"))?;
    let JobDefinition::Native {
        capability_id,
        arguments,
    } = definition
    else {
        return Err(StorageError::ScopeDenied);
    };
    let approved = &arguments.value.0;
    if capability_id != crate::services::jobs::capability_id(SCHEDULE)
        || approved["projectId"] != json!(request.project_id)
        || approved["suiteId"] != json!(request.suite_id)
        || approved["suiteRevision"] != json!(request.suite_revision)
        || approved["modelId"] != json!(request.model_id)
        || approved["repetitions"] != json!(counter(i64::from(request.repetitions)))
        || approved["maxTokens"] != json!(counter(i64::from(request.max_tokens)))
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok((owner, run))
}

pub fn authorized_job_attempt(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    scheduled_run: &StoredJobRun,
) -> Result<bool, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(false);
    };
    if ctx.session_id() != Some(&usage_session(ctx.invocation_id())) {
        return Ok(false);
    }
    let Some(run) = read_run(tx.evals(), project, ctx.invocation_id())? else {
        return Ok(false);
    };
    if run.runner != *ctx.principal()
        || !matches!(&run.trigger, EvalSuiteRunTrigger::Scheduled { job_run_id } if job_run_id == &scheduled_run.id)
    {
        return Ok(false);
    }
    run.validate(tx)?;
    Ok(true)
}

fn put(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    key: &str,
    body: Value,
) -> Result<(), StorageError> {
    if let Some(existing) = tx.evals().eval_evidence(project, run, key)? {
        return if existing == body {
            Ok(())
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: run.clone(),
        key: key.into(),
        body,
        calibration: None,
    })
}

pub(crate) fn read_visible_run(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
    id: &Id,
) -> Result<Run, Failure> {
    visible(ctx, project, read.projects())?;
    let run = match read_run(read.evals(), project, id)? {
        Some(run) => Some(run),
        None => proposal::seed_projection(read, project, id)?,
    };
    run.filter(|run| {
        ctx.root_id()
            .is_none_or(|root| run.root.as_ref() == Some(root))
            && (ctx.principal() == &run.caller || ctx.principal_kind() == PrincipalKind::Human)
    })
    .ok_or_else(|| not_found("eval_suite_run", id).into())
}

pub fn read_run(
    read: &dyn EvalRead,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Run>, StorageError> {
    read.eval_evidence(project, id, HEADER)?
        .map(decode)
        .transpose()
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Terminal {
    pub state: EvalSuiteRunState,
    pub trial_ids: Vec<Id>,
    pub rubric_run_ids: Vec<Id>,
    pub recorded_report_ids: Vec<Id>,
    pub detail: Option<String>,
}

pub fn terminal(read: &dyn EvalRead, run: &Run) -> Result<Option<Terminal>, StorageError> {
    read.eval_evidence(&run.plan.request.project_id, &run.id, TERMINAL)?
        .map(decode)
        .transpose()
}

pub fn hold_attempt(
    tx: &mut dyn WriteTransaction,
    operation: &OperationRecord,
) -> Result<(), StorageError> {
    effect_job::attempt_holds(tx, operation, CONSUMER)
}

pub fn finish(
    tx: &mut dyn WriteTransaction,
    run: &Run,
    result: &Terminal,
) -> Result<EvalSuiteRun, StorageError> {
    put(
        tx,
        &run.plan.request.project_id,
        &run.id,
        TERMINAL,
        json!(result),
    )?;
    run_view(run, Some(result.clone()), tx.usage(), None)
}

pub fn run_view(
    run: &Run,
    terminal: Option<Terminal>,
    usage: &dyn UsageRead,
    state: Option<OperationState>,
) -> Result<EvalSuiteRun, StorageError> {
    let terminal = terminal.unwrap_or_else(|| Terminal {
        state: match state {
            Some(OperationState::Dispatching) => EvalSuiteRunState::Running,
            Some(OperationState::CancelledBeforeDispatch) => EvalSuiteRunState::Cancelled,
            Some(OperationState::Failed) | Some(OperationState::OutcomeUnknown) => {
                EvalSuiteRunState::Unavailable
            }
            _ => EvalSuiteRunState::Queued,
        },
        trial_ids: Vec::new(),
        rubric_run_ids: Vec::new(),
        recorded_report_ids: Vec::new(),
        detail: None,
    });
    let request = &run.plan.request;
    Ok(EvalSuiteRun {
        id: run.id.clone(),
        project_id: request.project_id.clone(),
        suite_id: request.suite_id.clone(),
        suite_revision: request.suite_revision.clone(),
        trigger: run.trigger.clone(),
        state: terminal.state,
        estimate: run.plan.estimate.clone(),
        usage: usage_summary(usage, &run.usage_session())?,
        limit_micro_usd: request.limit_micro_usd.map(counter),
        trial_ids: BoundedList(terminal.trial_ids),
        rubric_run_ids: BoundedList(terminal.rubric_run_ids),
        recorded_report_ids: BoundedList(terminal.recorded_report_ids),
        detail: terminal.detail.map(|s| content(&s)),
    })
}

pub fn usage_summary(
    usage: &dyn UsageRead,
    session: &Id,
) -> Result<EvalSuiteRunUsage, StorageError> {
    let totals = usage.session_usage_totals(session)?;
    Ok(EvalSuiteRunUsage {
        attempts: counter(totals.attempts),
        spent_micro_usd: counter(totals.spent_micro_usd),
        reserved_micro_usd: counter(totals.reserved_micro_usd),
        reported_micro_usd: counter(totals.reported_micro_usd),
        estimated_micro_usd: counter(totals.estimated_micro_usd),
        free_attempts: counter(totals.local_free_attempts),
        untracked_attempts: counter(totals.untracked_attempts),
        monetary_incomplete_attempts: counter(totals.monetary_incomplete_attempts),
        unknown_tail_attempts: counter(totals.unknown_tail_attempts),
    })
}

pub struct Spending {
    pub attempts: i64,
    pub spent: i64,
    pub reserved: i64,
    pub current_spent: i64,
    pub current_reservation: i64,
}

pub fn covered_spending(
    usage: &dyn UsageRead,
    session: &Id,
    attempt: &StoredInferenceAttempt,
) -> Result<Option<Spending>, StorageError> {
    let totals = usage_summary(usage, session)?;
    let balance = usage
        .attempt_balance(&attempt.attempt_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let current = crate::services::usage::accounting::snapshot(attempt)?.reservation_micro_usd;
    let missing = crate::services::usage::accounting::summary(&balance)?.unknown_components;
    Ok(current
        .filter(|_| {
            missing.is_empty()
                && totals.monetary_incomplete_attempts.get()
                    <= i64::from(!balance.monetary_complete)
                && totals.unknown_tail_attempts.get() == 0
        })
        .map(|current_reservation| Spending {
            attempts: totals.attempts.get(),
            spent: totals.spent_micro_usd.get(),
            reserved: totals.reserved_micro_usd.get(),
            current_spent: balance.priced_micro_usd.unwrap_or_default(),
            current_reservation,
        }))
}

fn enqueue(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    command: &AdmittedCommand,
    plan: Plan,
    scheduled: bool,
) -> Result<DomainDecision, Failure> {
    let request = &plan.request;
    visible(ctx, &request.project_id, tx.projects())?;
    plan.recheck(tx, true)?;
    let info = tx.store().clone();
    let archive = project_epoch(tx, &request.project_id)?;
    let (runner, trigger, policy_revision) = if scheduled {
        let job_run_id = ctx.job_run_id().ok_or(StorageError::ScopeDenied)?;
        if ctx.principal_kind() != PrincipalKind::Host {
            return Err(StorageError::ScopeDenied.into());
        }
        let (owner, _) = schedule_owner(tx, job_run_id, request)?;
        (
            owner,
            EvalSuiteRunTrigger::Scheduled {
                job_run_id: job_run_id.clone(),
            },
            None,
        )
    } else if ctx.principal_kind() == PrincipalKind::Human {
        (
            ctx.principal().clone(),
            EvalSuiteRunTrigger::OnDemand {},
            None,
        )
    } else {
        let policy = policy_for(tx.configuration(), request)?;
        let (revision, policy) = policy
            .filter(|(_, p)| {
                p.restore_epoch == info.restore_epoch
                    && p.project_epoch == archive
                    && match_policy(p, request, true)
            })
            .ok_or_else(|| {
                Refusal::new(
                    DomainErrorCode::ApprovalRequired,
                    "suite_run_policy",
                    Some(request.suite_id.clone()),
                )
            })?;
        (
            policy.owner,
            EvalSuiteRunTrigger::OnDemand {},
            Some(revision),
        )
    };
    if tx.actors().actor_kind(&runner)? != Some(PrincipalKind::Human) {
        return Err(StorageError::ScopeDenied.into());
    }
    let controls = crate::services::conventions::control::capture(tx, ctx)?;
    let project = request.project_id.clone();
    let run = Run {
        id: tx.new_id(IdKind::Operation),
        plan,
        trigger,
        runner,
        caller: ctx.principal().clone(),
        root: ctx.root_id().cloned(),
        proposal: None,
        managed_assignment_id: None,
        caller_kind: ctx.principal_kind().as_str().into(),
        source_context: crate::services::approvals::save_source_context(ctx),
        store_id: info.store_id,
        restore_epoch: info.restore_epoch,
        project_epoch: archive,
        policy_revision,
        controls: controls.roots,
        assignment_generation: controls.assignment_generation,
        fences: command.authorization().fences().to_vec(),
    };
    publish_intent(
        tx,
        &run.id,
        &project,
        &run.caller,
        ctx.root_id(),
        ctx.assignment_id(),
        command.descriptor().name,
        command.fingerprint().as_str(),
        json!(run),
    )?;
    put(tx, &project, &run.id, HEADER, json!(run))?;
    append_estimate(tx, &run)?;
    Ok(DomainDecision::Accepted {
        operation_id: OperationId(run.id),
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "An operation and its authoritative scope commit together"
)]
fn publish_intent(
    tx: &mut dyn WriteTransaction,
    id: &Id,
    project: &ProjectId,
    actor: &ActorId,
    root: Option<&RootId>,
    assignment: Option<&crate::protocol::AssignmentId>,
    capability: &str,
    fingerprint: &str,
    payload: Value,
) -> Result<(), StorageError> {
    let op = OperationId(id.clone());
    tx.operations().record_intent(NewOperation {
        id: op.clone(),
        root_id: root.cloned(),
        assignment_id: assignment.cloned(),
        capability: capability.into(),
        schema_version: 41,
        args_digest: fingerprint.into(),
        payload,
    })?;
    let event = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event.clone(),
        actor: actor.clone(),
        project_id: Some(project.clone()),
        root_id: root.cloned(),
        operation_id: Some(op.clone()),
        aggregate_kind: CONSUMER.into(),
        aggregate_id: id.as_str().into(),
        aggregate_revision: 1,
        kind: "EvalSuiteRunQueued".into(),
        payload: json!({"projectId":project, "runId":id}),
    })?;
    let delivery = delivery_id(id);
    let now = tx.now_ms();
    tx.queue().enqueue(NewQueueEntry {
        id: delivery,
        consumer: CONSUMER.into(),
        event_id: event,
        root_id: root.cloned(),
        operation_id: Some(op),
        partition: None,
        priority: 0,
        ready_at_ms: now,
        payload: json!({}),
    })?;
    Ok(())
}

fn append_estimate(tx: &mut dyn WriteTransaction, run: &Run) -> Result<(), StorageError> {
    let project = run.plan.request.project_id.clone();
    let event = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event, actor: run.caller.clone(), project_id: Some(project), root_id: run.root.clone(),
        operation_id: Some(OperationId(run.id.clone())), aggregate_kind: CONSUMER.into(),
        aggregate_id: run.id.as_str().into(), aggregate_revision: 2, kind: "EvalSuiteRunEstimated".into(),
        payload: json!({"suiteId":run.plan.request.suite_id, "suiteRevision":run.plan.request.suite_revision,
            "runId":run.id,"trigger":run.trigger,"estimate":run.plan.estimate,"measuredPackageContributions":run.plan.measured_package_contributions,"limitMicroUsd":run.plan.request.limit_micro_usd.map(counter)}),
    })?;
    Ok(())
}

fn delivery_id(id: &Id) -> Id {
    let digest = crate::fingerprint::sha256_hex(id.as_str().as_bytes());
    Id::new(format!("suite-delivery-{digest}")).expect("bounded delivery ID")
}

pub(crate) fn validate_schedule(
    ctx: &InvocationContext,
    project: Option<&ProjectId>,
    body: &Value,
) -> Result<(), Failure> {
    let request: ops::ScheduleSuiteRunInput = decode(body.clone())?;
    if project != Some(&request.project_id) || !project_visible(ctx, project) {
        return Err(StorageError::ScopeDenied.into());
    }
    input(
        &request.project_id,
        &request.suite_id,
        &request.suite_revision,
        &request.model_id,
        &request.repetitions,
        &request.max_tokens,
        None,
    )?;
    Ok(())
}

pub(crate) fn cancel_scheduled(
    tx: &mut dyn WriteTransaction,
    job: &StoredJobRun,
) -> Result<(), StorageError> {
    let (Some(project), Some(op)) = (job.project_id.as_ref(), job.inner_operation_id.as_ref())
    else {
        return Ok(());
    };
    let Some(run) = read_run(tx.evals(), project, &op.0)? else {
        return Ok(());
    };
    if !matches!(&run.trigger, EvalSuiteRunTrigger::Scheduled { job_run_id } if job_run_id == &job.id)
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(entry) = tx.queue().entry(&delivery_id(&op.0))?
        && entry.operation_id.as_ref() == Some(op)
        && entry.consumer == CONSUMER
        && matches!(
            entry.state,
            QueueState::Ready | QueueState::Claimed | QueueState::Reconciling
        )
    {
        tx.queue().cancel(&entry.id)?;
    }
    Ok(())
}

pub fn cancellation_requested(
    tx: &mut dyn WriteTransaction,
    run: &Run,
) -> Result<bool, StorageError> {
    if let EvalSuiteRunTrigger::Scheduled { job_run_id } = &run.trigger
        && tx
            .jobs()
            .job_run(job_run_id)?
            .is_some_and(|job| job.cancel_requested)
    {
        return Ok(true);
    }
    Ok(tx
        .queue()
        .entry(&delivery_id(&run.id))?
        .is_some_and(|entry| entry.cancel_requested))
}

fn configure(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    i: &ops::ConfigureSuiteRunsInput,
) -> Result<DomainDecision, Failure> {
    if ctx.principal_kind() != PrincipalKind::Human || ctx.root_id().is_some() {
        return Err(StorageError::ScopeDenied.into());
    }
    visible(ctx, &i.project_id, tx.projects())?;
    let revision = tx
        .instructions()
        .instruction_item(&i.suite_id)?
        .and_then(|item| item.active_revision)
        .map(rev)
        .ok_or_else(|| not_found("active_eval_suite", &i.suite_id))?;
    let request = input(
        &i.project_id,
        &i.suite_id,
        &revision,
        &i.model_id,
        &i.repetitions,
        &i.max_tokens,
        Some(&i.limit_micro_usd),
    )?;
    let (item, revision) = active_revision(tx.instructions(), &request)?;
    selection_in(tx.packages(), &request, item, revision)?;
    if let Some(assignment) = &i.managed_assignment_id {
        let owner = ctx
            .clone()
            .with_lineage(Some(i.project_id.clone()), None, None);
        super::managed_profile::assignment::FrozenAssignment::capture_in(tx, &owner, assignment)?;
    }
    let body = Policy {
        owner: ctx.principal().clone(),
        restore_epoch: tx.store().restore_epoch,
        project_epoch: project_epoch(tx, &i.project_id)?,
        enabled: i.enabled,
        auto_run_proposals: i.auto_run_proposals,
        model_id: request.model_id,
        repetitions: request.repetitions,
        max_tokens: request.max_tokens,
        limit_micro_usd: i.limit_micro_usd.get(),
        managed_assignment_id: i.managed_assignment_id.clone(),
    };
    let scope = ConfigScope::Project(i.project_id.clone());
    let saved = tx.configuration().append_revision(
        &scope,
        &policy_key(&i.suite_id),
        i.expected_revision.get(),
        1,
        json!(body),
    )?;
    Ok(DomainDecision::Applied {
        result: OperationResult::EvalsConfigureSuiteRuns {
            value: policy_view(&i.project_id, &i.suite_id, saved.revision, body),
        },
    })
}

fn policy_view(
    project: &ProjectId,
    suite: &Id,
    revision: i64,
    saved: Policy,
) -> EvalSuiteRunPolicy {
    EvalSuiteRunPolicy {
        project_id: project.clone(),
        suite_id: suite.clone(),
        revision: rev(revision),
        enabled: saved.enabled,
        auto_run_proposals: saved.auto_run_proposals,
        model_id: saved.model_id,
        repetitions: counter(i64::from(saved.repetitions)),
        max_tokens: counter(i64::from(saved.max_tokens)),
        limit_micro_usd: counter(saved.limit_micro_usd),
        managed_assignment_id: saved.managed_assignment_id,
    }
}

fn read_policy(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
    suite: &Id,
) -> Result<EvalSuiteRunPolicyStatus, StorageError> {
    if ctx.principal_kind() != PrincipalKind::Human || ctx.root_id().is_some() {
        return Err(StorageError::ScopeDenied);
    }
    visible(ctx, project, read.projects())?;
    let saved = read
        .configuration()
        .current(&ConfigScope::Project(project.clone()), &policy_key(suite))?;
    Ok(match saved {
        Some(saved) => EvalSuiteRunPolicyStatus {
            revision: rev(saved.revision),
            policy: Some(policy_view(
                project,
                suite,
                saved.revision,
                decode(saved.body)?,
            )),
        },
        None => EvalSuiteRunPolicyStatus {
            revision: rev(1),
            policy: None,
        },
    })
}

impl CommandHandler for Service {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        env: &Preparation<'_>,
    ) -> Result<Option<Prepared>, StorageError> {
        let request = match command.input() {
            OperationInput::Evals(ops::Input::StartSuiteRun(i)) => input(
                &i.project_id,
                &i.suite_id,
                &i.suite_revision,
                &i.model_id,
                &i.repetitions,
                &i.max_tokens,
                i.limit_micro_usd.as_ref(),
            )?,
            OperationInput::Evals(ops::Input::ScheduleSuiteRun(i)) => {
                if ctx.principal_kind() != PrincipalKind::Host || ctx.job_run_id().is_none() {
                    return Err(StorageError::ScopeDenied);
                }
                input(
                    &i.project_id,
                    &i.suite_id,
                    &i.suite_revision,
                    &i.model_id,
                    &i.repetitions,
                    &i.max_tokens,
                    None,
                )?
            }
            _ => return Ok(None),
        };
        let plan = env.read(|read| {
            visible(ctx, &request.project_id, read.projects())?;
            self.plan(read, &request, ctx, None)
        })?;
        Ok(Some(Prepared::new(plan)))
    }

    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        let result = (|| match command.input() {
            OperationInput::Evals(ops::Input::ConfigureSuiteRuns(i)) => configure(tx, ctx, i),
            OperationInput::Evals(ops::Input::StartSuiteRun(i)) => {
                let plan = command
                    .prepared::<Plan>()
                    .ok_or_else(|| super::invalid("missing prepared suite run"))?;
                if plan.estimate.fingerprint != i.expected_estimate {
                    return Err(Refusal::new(
                        DomainErrorCode::SourceChanged,
                        "suite_run_estimate",
                        Some(i.suite_id.clone()),
                    )
                    .into());
                }
                enqueue(tx, ctx, command, plan.clone(), false)
            }
            OperationInput::Evals(ops::Input::ScheduleSuiteRun(_)) => {
                let plan = command
                    .prepared::<Plan>()
                    .ok_or_else(|| super::invalid("missing prepared scheduled suite run"))?;
                enqueue(tx, ctx, command, plan.clone(), true)
            }
            _ => Err(Refusal::new(DomainErrorCode::UnsupportedCapability, "eval", None).into()),
        })();
        let mut outcome = decided(tx, result)?;
        if let DomainDecision::Accepted { operation_id } = &outcome.decision {
            outcome.operation_id = Some(operation_id.clone());
        }
        Ok(outcome)
    }
}

impl QueryHandler for Service {
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        read: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let result = (|| -> Result<_, Failure> {
            let (project, result) = match query.input() {
                OperationInput::Evals(ops::Input::SuiteRunPolicy(i)) => (
                    &i.project_id,
                    OperationResult::EvalsSuiteRunPolicy {
                        value: read_policy(read, ctx, &i.project_id, &i.suite_id)?,
                    },
                ),
                OperationInput::Evals(ops::Input::SuiteRunEstimate(i)) => {
                    visible(ctx, &i.project_id, read.projects())?;
                    let request = input(
                        &i.project_id,
                        &i.suite_id,
                        &i.suite_revision,
                        &i.model_id,
                        &i.repetitions,
                        &i.max_tokens,
                        i.limit_micro_usd.as_ref(),
                    )?;
                    let plan = self.plan(read, &request, ctx, None)?;
                    (
                        &i.project_id,
                        OperationResult::EvalsSuiteRunEstimate {
                            value: plan.estimate,
                        },
                    )
                }
                OperationInput::Evals(ops::Input::SuiteRun(i)) => {
                    let run = read_visible_run(read, ctx, &i.project_id, &i.run_id)?;
                    let state = read
                        .operations()
                        .operation(&OperationId(run.id.clone()))?
                        .map(|op| op.state);
                    let terminal = terminal(read.evals(), &run)?;
                    (
                        &i.project_id,
                        OperationResult::EvalsSuiteRun {
                            value: run_view(&run, terminal, read.usage(), state)?,
                        },
                    )
                }
                _ => {
                    return Err(
                        Refusal::new(DomainErrorCode::UnsupportedCapability, "eval", None).into(),
                    );
                }
            };
            Ok(QueryAnswer {
                stamp: read.stamp().read_stamp(
                    ctx.policy_revision().clone(),
                    rev(read
                        .sessions()
                        .project_scope_revision(project)?
                        .unwrap_or(1)),
                ),
                result,
            })
        })();
        result.map_err(|failure| {
            query_fault(
                failure,
                "eval_suite_run",
                CorrelationId(self.ids.next_id(IdKind::Correlation)),
            )
        })
    }
}
