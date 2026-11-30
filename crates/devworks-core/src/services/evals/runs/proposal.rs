//! Transaction-owned proposal triggers. The enqueue owner is the proposal's original writer;
//! the execution worker only receives a frozen source, measurement and spending policy.
use super::*;
use crate::services::evals::adoption::{self, Change, Reader};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum ProposalSourceKind {
    Instruction,
    Settings,
    Dreaming,
    ApplicationUpdate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Binding {
    pub kind: ProposalSourceKind,
    pub proposal: Id,
    pub revision: Revision,
    pub scope: String,
    pub change: Change,
    pub preparation: String,
    pub assignment: Option<crate::protocol::AssignmentId>,
    source_content: String,
}

impl Binding {
    pub fn policy_scope(&self) -> Result<ConfigScope, StorageError> {
        ConfigScope::from_key(&self.scope).ok_or(StorageError::ScopeDenied)
    }

    pub(super) fn validate(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let current = match self.kind {
            ProposalSourceKind::Instruction | ProposalSourceKind::Dreaming => {
                tx.decisions().approval(&self.proposal)?.is_some_and(|p| {
                    p.state == "Pending"
                        && p.revision == self.revision.get()
                        && p.content_digest == self.source_content
                        && p.restore_epoch == tx.store().restore_epoch
                })
            }
            ProposalSourceKind::Settings => tx
                .configuration()
                .proposal(&self.proposal)?
                .is_some_and(|p| {
                    p.state == ProposalState::Pending
                        && p.revision == self.revision.get()
                        && p.body["contentDigest"].as_str() == Some(self.source_content.as_str())
                        && p.body["provenance"]["assignmentId"].as_str()
                            == self.assignment.as_ref().map(|id| id.0.as_str())
                }),
            ProposalSourceKind::ApplicationUpdate => {
                tx.updates()?.update_state()?.update.is_some_and(|update| {
                    update.proposal_id == self.proposal
                        && update.record.revision == self.revision
                        && update.stage.manifest_digest == self.source_content
                        && update.record.state == OperationState::NeedsInput
                })
            }
        };
        if !current
            || adoption::preparation_in(
                &mut Reader::Write(tx),
                &self.policy_scope()?,
                &self.change,
            )? != self.preparation
        {
            return Err(StorageError::ScopeDenied);
        }
        if matches!(self.kind, ProposalSourceKind::Dreaming) {
            crate::services::dreaming::require_trial_source(tx, &self.proposal, &self.change)?;
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Seed {
    binding: Binding,
    plan: Plan,
    policy_revision: i64,
    managed_assignment_id: Option<crate::protocol::AssignmentId>,
    owner: ActorId,
    store: StoreId,
    restore_epoch: i64,
    archive_epoch: i64,
}

fn policy_candidate(
    tx: &mut dyn WriteTransaction,
    project: &StoredProject,
    template: &Request,
) -> Result<Option<(Request, i64, Policy)>, StorageError> {
    if project.lifecycle != ACTIVE {
        return Ok(None);
    }
    let mut request = template.clone();
    request.project_id = project.id.clone();
    let Some((revision, policy)) = policy_for(tx.configuration(), &request)? else {
        return Ok(None);
    };
    if !policy.enabled
        || !policy.auto_run_proposals
        || policy.restore_epoch != tx.store().restore_epoch
        || policy.project_epoch != project.archive_epoch
        || tx.actors().actor_kind(&policy.owner)? != Some(PrincipalKind::Human)
    {
        return Ok(None);
    }
    request.model_id = policy.model_id.clone();
    request.repetitions = policy.repetitions;
    request.max_tokens = policy.max_tokens;
    request.limit_micro_usd = Some(policy.limit_micro_usd);
    Ok(Some((request, revision, policy)))
}

fn choose_policy(
    tx: &mut dyn WriteTransaction,
    scope: &ConfigScope,
    hint: Option<&ProjectId>,
    template: &Request,
) -> Result<Option<(Request, i64, Policy)>, StorageError> {
    if let Some(id) = scope.project_id().or(hint)
        && let Some(project) = tx.projects().project(id)?
        && let Some(policy) = policy_candidate(tx, &project, template)?
    {
        return Ok(Some(policy));
    }
    // Project-owned proposals cannot make another project pay. Workspace proposals without an
    // enabled policy in their originating project choose one explicitly enabled project.
    if scope.project_id().is_some() {
        return Ok(None);
    }
    let filter = ProjectFilter {
        only: None,
        lifecycles: vec![ACTIVE.into()],
    };
    let mut after = None;
    let mut chosen = None;
    loop {
        let page = tx.projects().projects(&filter, after.as_ref(), MAX_PAGE)?;
        for project in &page {
            if let Some(policy) = policy_candidate(tx, project, template)?
                && chosen.replace(policy).is_some()
            {
                return Ok(None);
            }
        }
        if page.len() < usize::from(MAX_PAGE) {
            return Ok(chosen);
        }
        after = page.last().map(|project| ProjectPosition {
            id: project.id.clone(),
            created_at_ms: project.created_at_ms,
        });
    }
}

/// Called in the transaction creating the exact proposal. The evaluation review already
/// resolves every applicable approved suite and its source subject through the owning service.
#[allow(
    clippy::too_many_arguments,
    reason = "The source owner supplies its exact native proposal witness"
)]
pub fn queue_proposal(
    tx: &mut dyn WriteTransaction,
    kind: ProposalSourceKind,
    id: &Id,
    revision: i64,
    source_content: &str,
    project_hint: Option<&ProjectId>,
    assignment: Option<&crate::protocol::AssignmentId>,
    review: &Value,
) -> Result<(), StorageError> {
    let Some(subjects) = review["subjects"].as_array() else {
        return Ok(());
    };
    for subject in subjects {
        let Some(entries) = subject["suites"].as_array() else {
            continue;
        };
        if entries.is_empty() {
            continue;
        }
        let scope = subject["scope"]
            .as_str()
            .and_then(ConfigScope::from_key)
            .ok_or(StorageError::ScopeDenied)?;
        let change: Change = decode(subject["subject"].clone())?;
        let binding = Binding {
            kind,
            proposal: id.clone(),
            revision: rev(revision),
            scope: scope.key(),
            change,
            preparation: subject["preparation"]
                .as_str()
                .ok_or(StorageError::ScopeDenied)?
                .into(),
            source_content: source_content.to_owned(),
            assignment: assignment.cloned(),
        };
        for entry in entries {
            let suite_id: Id = decode(entry["id"].clone())?;
            let suite_revision = entry["revision"]
                .as_i64()
                .and_then(|n| Revision::new(n).ok())
                .ok_or(StorageError::ScopeDenied)?;
            let template = Request {
                project_id: scope
                    .project_id()
                    .cloned()
                    .or_else(|| project_hint.cloned())
                    .unwrap_or_else(|| ProjectId(suite_id.clone())),
                model_id: suite_id.clone(),
                suite_id,
                suite_revision,
                repetitions: 1,
                max_tokens: 1,
                limit_micro_usd: None,
            };
            let Some((request, policy_revision, policy)) =
                choose_policy(tx, &scope, project_hint, &template)?
            else {
                continue;
            };
            let (item, revision) = match active_revision(tx.instructions(), &request) {
                Ok(active) => active,
                Err(StorageError::NotFound { .. } | StorageError::ScopeDenied) => continue,
                Err(error) => return Err(error),
            };
            let selected = match selection_in(tx.packages(), &request, item, revision) {
                Ok(selected) => selected,
                Err(StorageError::NotFound { .. } | StorageError::ScopeDenied) => continue,
                Err(error) => return Err(error),
            };
            let project = request.project_id.clone();
            let expected_trials = selected
                .suite
                .as_ref()
                .filter(|_| selected.package.is_none())
                .map_or(0, |suite| {
                    suite.case_projects.len() * usize::from(request.repetitions) * 2
                });
            let content = Digest::try_from(selected.revision.content_digest)
                .map_err(super::super::invalid)?;
            let estimate = EvalSuiteRunEstimate {
                fingerprint: Digest(
                    canonical_digest(&json!([&binding, &request, &content]))
                        .map_err(|_| super::super::invalid("proposal preview identity"))?,
                ),
                expected_trials: counter(expected_trials as i64),
                expected_votes: counter(0),
                expected_recorded_runs: counter(0),
                estimated_micro_usd: None,
                monetary_complete: false,
                package: selected.package,
            };
            let seed = Seed {
                binding: binding.clone(),
                plan: Plan {
                    request,
                    estimate,
                    content,
                    sessions: Vec::new(),
                    quotes: Vec::new(),
                    measured_package_contributions: selected.measured_package_contributions,
                },
                managed_assignment_id: policy
                    .managed_assignment_id
                    .clone()
                    .or_else(|| binding.assignment.clone()),
                owner: policy.owner.clone(),
                policy_revision,
                store: tx.store().store_id.clone(),
                restore_epoch: policy.restore_epoch,
                archive_epoch: policy.project_epoch,
            };
            let digest =
                canonical_digest(&json!([&binding, &project, &seed.plan.request.suite_id]))
                    .map_err(|_| super::super::invalid("proposal suite run identity"))?;
            let run_id =
                Id::new(format!("proposal-suite-{digest}")).map_err(super::super::invalid)?;
            if tx
                .operations()
                .operation(&OperationId(run_id.clone()))?
                .is_some()
            {
                continue;
            }
            publish_intent(
                tx,
                &run_id,
                &project,
                &policy.owner,
                None,
                None,
                START,
                &digest,
                json!({"proposalSeed":seed}),
            )?;
            put(
                tx,
                &project,
                id,
                &format!("suite/run/{}", run_id.as_str()),
                json!(run_id),
            )?;
        }
    }
    Ok(())
}

impl Seed {
    fn view(&self, operation: &OperationRecord) -> Run {
        Run {
            id: operation.id.0.clone(),
            plan: self.plan.clone(),
            trigger: EvalSuiteRunTrigger::Proposal {
                proposal_id: self.binding.proposal.clone(),
                proposal_revision: self.binding.revision.clone(),
            },
            runner: self.owner.clone(),
            caller: self.owner.clone(),
            root: None,
            proposal: Some(self.binding.clone()),
            managed_assignment_id: self.managed_assignment_id.clone(),
            caller_kind: PrincipalKind::Human.as_str().into(),
            source_context: Value::Null,
            store_id: self.store.clone(),
            restore_epoch: self.restore_epoch,
            project_epoch: self.archive_epoch,
            policy_revision: Some(self.policy_revision),
            controls: Vec::new(),
            assignment_generation: None,
            fences: Vec::new(),
        }
    }
}

pub(super) fn seed_projection(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Run>, StorageError> {
    let Some(operation) = read.operations().operation(&OperationId(id.clone()))? else {
        return Ok(None);
    };
    if operation.capability != START {
        return Ok(None);
    }
    let Some(seed) = operation.payload.get("proposalSeed") else {
        return Ok(None);
    };
    let seed: Seed = decode(seed.clone())?;
    if &seed.plan.request.project_id != project || seed.store != read.stamp().store_id {
        return Ok(None);
    }
    Ok(Some(seed.view(&operation)))
}

fn transient(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Busy
            | StorageError::CommitUnknown
            | StorageError::LeaseLost { .. }
            | StorageError::Cancelled
    )
}

/// The worker publishes the full estimate before inference. Permanent preparation failures
/// publish a readable result against the same project/suite/proposal identity.
pub fn materialize_proposal(
    service: &Service,
    operation: &OperationRecord,
) -> Result<Option<Run>, StorageError> {
    let Some(seed) = operation.payload.get("proposalSeed") else {
        return Ok(None);
    };
    if operation.capability != START {
        return Err(StorageError::ScopeDenied);
    }
    let seed: Seed = decode(seed.clone())?;
    let store = service.store.clone();
    let info = store.info();
    if seed.store != info.store_id || seed.restore_epoch != info.restore_epoch {
        return Err(StorageError::ScopeDenied);
    }
    let project = seed.plan.request.project_id.clone();
    if let Some(saved) = read_snapshot(&*store, &ReadOptions::default(), |read| {
        read_run(read.evals(), &project, &operation.id.0)
    })? {
        return Ok(Some(saved));
    }
    let mut run = seed.view(operation);
    let ctx = run.execution_context(&*store)?;
    run.source_context = crate::services::approvals::save_source_context(&ctx);
    let mut preparation_issue = None;
    match read_snapshot(&*store, &ReadOptions::default(), |read| {
        service.plan(read, &seed.plan.request, &ctx, Some(&seed.binding))
    }) {
        Ok(plan) => run.plan = plan,
        Err(error) if transient(&error) => return Err(error),
        Err(error) => preparation_issue = Some(error.to_string()),
    }
    let operation = operation.clone();
    run_write(&*store, WriteOptions::host_state(), move |tx| {
        hold_attempt(tx, &operation)?;
        if let Err(error) = run.validate(tx).and_then(|()| run.plan.recheck(tx, true)) {
            if transient(&error) {
                return Err(error);
            }
            preparation_issue.get_or_insert_with(|| error.to_string());
        }
        put(tx, &project, &run.id, HEADER, json!(run))?;
        append_estimate(tx, &run)?;
        if let Some(detail) = preparation_issue {
            finish(
                tx,
                &run,
                &Terminal {
                    state: EvalSuiteRunState::Unavailable,
                    trial_ids: Vec::new(),
                    rubric_run_ids: Vec::new(),
                    recorded_report_ids: Vec::new(),
                    detail: Some(format!("Proposal evaluation could not start. {detail}")),
                },
            )?;
        }
        Ok(Some(run))
    })
}

pub fn load_run_for_operation(
    read: &dyn ReadSnapshot,
    operation: &OperationRecord,
) -> Result<Option<Run>, StorageError> {
    if let Some(seed) = operation.payload.get("proposalSeed") {
        let seed: Seed = decode(seed.clone())?;
        return read_run(read.evals(), &seed.plan.request.project_id, &operation.id.0);
    }
    Run::from_operation(operation).map(Some)
}
