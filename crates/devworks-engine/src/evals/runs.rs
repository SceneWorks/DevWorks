//! The effect worker for all suite run triggers. Trials, judgements and their usage retain the
//! native execution owners; this worker only selects and sequences the exact suite inputs.
use crate::effect_consumer::{PanicReasons, STANDARD_RETRY, effect_consumer};
use crate::providers::driver::NativeProviders;
use crate::trials::build::{BuildTrials, BundledManagedWorker};
use crate::trials::measurement::{FrozenMeasurement, MeasurementCase};
use crate::trials::{
    FrozenTrial, TrialCase,
    native::{NativeTrials, ProposalTrial, SubjectField, TrialArm},
};
use crate::{dispatch::Consumer, store};
use devworks_core::context::InvocationContext;
use devworks_core::fingerprint::canonical_digest;
use devworks_core::ports::storage::*;
use devworks_core::protocol::provider::{ArtifactRef, Digest};
use devworks_core::protocol::records::{EvalSubjectKind, EvalSuiteRunState, EvalSuiteRunTrigger};
use devworks_core::protocol::results::OperationResult;
use devworks_core::protocol::{AssignmentId, Id, ProjectId};
use devworks_core::services::artifacts::ArtifactService;
use devworks_core::services::effect::{EffectOutcome, JournaledEffect};
use devworks_core::services::evals::comparison::{
    self, CaseOrigin, ComparisonCohorts, NativeTrialPair, RubricSelection, WorkSource,
};
use devworks_core::services::evals::{
    EvalService,
    managed_profile::assignment::FrozenAssignment,
    rubric,
    runs::{self, Run, Selection, Terminal},
    trial::{BuildArm, TrialReceipt, load_step},
};
use devworks_core::services::router::InferenceRouter;
use devworks_core::services::usage::host::AttemptCustody;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub use devworks_core::protocol::records::{
    EvalSuiteRun as SuiteRun, EvalSuiteRunEstimate as SuiteRunEstimate,
    EvalSuiteRunState as SuiteRunState,
};
pub use devworks_core::services::evals::runs::Request as SuiteRunRequest;

fn unavailable(message: &str) -> StorageError {
    StorageError::InvalidRecord(message.to_owned())
}

pub(crate) struct Worker {
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    grading: Arc<EvalService>,
    live: OnceLock<Live>,
    service: OnceLock<Arc<runs::Service>>,
    builds: OnceLock<Arc<dyn SuiteBuildSource>>,
    managed_worker: Option<Arc<BundledManagedWorker>>,
    managed_runtime: tokio::sync::watch::Sender<Option<Weak<crate::Runtime>>>,
}

struct Live {
    trials: NativeTrials,
    providers: Arc<NativeProviders>,
    router: Arc<InferenceRouter>,
}

/// Native host access to the current signed candidate and qualified isolated build executor.
pub trait SuiteBuildSource: Send + Sync {
    fn prepare(
        &self,
        trial: &InvocationContext,
        proposal: &Id,
    ) -> Result<(BuildTrials, [ArtifactRef; 2]), StorageError>;
}

impl Worker {
    pub(crate) fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        grading: Arc<EvalService>,
        managed_worker: Option<Arc<BundledManagedWorker>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            artifacts,
            grading,
            live: OnceLock::new(),
            service: OnceLock::new(),
            builds: OnceLock::new(),
            managed_worker,
            managed_runtime: tokio::sync::watch::Sender::new(None),
        })
    }

    pub(crate) fn install_service(&self, service: Arc<runs::Service>) {
        let _ = self.service.set(service);
    }

    pub(crate) fn install_builds(&self, source: Arc<dyn SuiteBuildSource>) -> bool {
        self.builds.set(source).is_ok()
    }

    pub(crate) fn attach_managed_runtime(&self, runtime: &Arc<crate::Runtime>) {
        self.managed_runtime
            .send_replace(Some(Arc::downgrade(runtime)));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn has_managed_worker(&self) -> bool {
        self.managed_worker.is_some()
            && self
                .managed_runtime
                .borrow()
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some()
    }

    async fn managed_runtime(
        &self,
        cancel: &Cancellation,
    ) -> Result<Arc<crate::Runtime>, StorageError> {
        let mut runtime = self.managed_runtime.subscribe();
        // Recovery can claim a queued run before the desktop wraps the booted runtime in Arc.
        let wake = Wake::new();
        let generation = wake.generation();
        cancel.wake_on_cancel(&wake);
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let witness = tokio::select! { biased;
            _ = wake.changed_after(generation) => return Err(StorageError::Cancelled),
            ready = runtime.wait_for(Option::is_some) => ready,
        }
        .map_err(|_| StorageError::ViewUnavailable)?;
        witness
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or(StorageError::ViewUnavailable)
    }

    pub(crate) fn install(
        &self,
        trials: NativeTrials,
        providers: Arc<NativeProviders>,
        router: Arc<InferenceRouter>,
    ) {
        let _ = self.live.set(Live {
            trials,
            providers,
            router,
        });
    }

    pub(crate) fn consumer(self: &Arc<Self>) -> Consumer {
        effect_consumer(
            runs::CONSUMER,
            self.clone(),
            PanicReasons {
                execute: "suite execution stopped before its result was observed",
                observe: "suite result could not be read",
            },
            STANDARD_RETRY,
            Some(1),
        )
    }

    fn load(&self, operation: &OperationRecord) -> Result<Option<SuiteRun>, StorageError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            let Some(run) = runs::load_run_for_operation(read, operation)? else {
                return Ok(None);
            };
            let end = runs::terminal(read.evals(), &run)?;
            end.map(|end| runs::run_view(&run, Some(end), read.usage(), Some(operation.state)))
                .transpose()
        })
    }

    async fn drive(
        &self,
        operation: &OperationRecord,
        cancel: &Cancellation,
    ) -> Result<SuiteRun, StorageError> {
        if let Some(saved) = self.load(operation)? {
            return Ok(saved);
        }
        let run = if operation.payload.get("proposalSeed").is_some() {
            let service = self
                .service
                .get()
                .ok_or(StorageError::ViewUnavailable)?
                .clone();
            let owned = operation.clone();
            tokio::task::spawn_blocking(move || runs::materialize_proposal(&service, &owned))
                .await
                .map_err(|_| unavailable("proposal estimate task failed"))??
                .ok_or(StorageError::ScopeDenied)?
        } else {
            Run::from_operation(operation)?
        };
        if let Some(saved) = self.load(operation)? {
            return Ok(saved);
        }
        let mut end = Terminal {
            state: EvalSuiteRunState::Complete,
            trial_ids: Vec::new(),
            rubric_run_ids: Vec::new(),
            recorded_report_ids: Vec::new(),
            detail: None,
        };
        let ctx = run.execution_context(self.store.as_ref())?;
        let custody = Arc::new(Custody {
            run: run.clone(),
            operation: operation.clone(),
            paused: AtomicBool::new(false),
            uncovered: AtomicBool::new(false),
        });
        let result = self.measure(&run, &ctx, &custody, cancel, &mut end).await;
        let captured = run.clone();
        let requested = store::write(&self.store, WriteOptions::settlement(), move |tx| {
            runs::cancellation_requested(tx, &captured)
        })
        .await?;
        if requested {
            end.state = EvalSuiteRunState::Cancelled;
            end.detail = Some("Suite execution was cancelled.".into());
        } else if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        } else if custody.paused.load(Ordering::SeqCst) {
            end.state = EvalSuiteRunState::Paused;
            let reason = if custody.uncovered.load(Ordering::SeqCst) {
                "The run paused because the spending limit cannot cover a route or prior usage without a complete price."
            } else {
                "The spending limit cannot cover further tracked usage."
            };
            end.detail = Some(reason.into());
        } else if let Err(error) = result {
            if matches!(error, StorageError::Busy | StorageError::LeaseLost { .. }) {
                return Err(error);
            }
            end.state = EvalSuiteRunState::Unavailable;
            end.detail = Some(error.to_string());
        }
        let operation = operation.clone();
        store::write(&self.store, WriteOptions::settlement(), move |tx| {
            runs::hold_attempt(tx, &operation)?;
            runs::finish(tx, &run, &end)
        })
        .await
    }

    async fn measure(
        &self,
        run: &Run,
        ctx: &InvocationContext,
        custody: &Arc<Custody>,
        cancel: &Cancellation,
        end: &mut Terminal,
    ) -> Result<(), StorageError> {
        let verify = custody.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            verify.qualify(tx)
        })
        .await?;
        let request = run.plan.request.clone();
        let selected = store::read(&self.store, move |read| {
            runs::selection(read.instructions(), read.packages(), &request)
        })
        .await?;
        if run.plan.estimate.expected_trials.get() == 0 {
            return self.grade_recorded(run, &selected, cancel, end).await;
        }
        let live = self
            .live
            .get()
            .ok_or_else(|| unavailable("The isolated trial runner is unavailable."))?;
        let trials = live.trials.clone().with_suite_custody(custody.clone());
        let judges = super::rubric::RubricJudges::new(
            self.store.clone(),
            self.artifacts.clone(),
            live.providers.clone(),
            live.router.clone(),
        )
        .with_suite_custody(custody.clone());
        let prepared = self.prepare_cases(ctx, selected).await?;
        if run.proposal.is_some() {
            return self
                .measure_proposal(run, ctx, trials, &judges, prepared, custody, cancel, end)
                .await;
        }
        let mut quality = TrialQuality::default();
        for case in &prepared.cases {
            let arm = TrialArm {
                id: identity("suite-arm", &json!([run.id, &case.path]))?,
                subject: run.plan.request.suite_id.clone(),
                revision: run.plan.request.suite_revision.clone(),
                subject_field: SubjectField::Model,
                instructions: String::new(),
                model: run.plan.request.model_id.clone(),
                max_tokens: run.plan.request.max_tokens,
                temperature: None,
                check_id: case.check.clone(),
                measurement_binding: Some(prepared.suite.measurement.binding()?),
            };
            let count = run.plan.request.repetitions;
            trials.begin(ctx, arm.clone(), &case.frozen, count).await?;
            for repetition in 1..=count {
                self.check_next(custody, cancel).await?;
                let receipt = trials
                    .repetition(ctx, &arm.id, repetition, cancel.clone())
                    .await?;
                if custody.paused.load(Ordering::SeqCst) {
                    return Err(StorageError::Cancelled);
                }
                quality.record(&receipt, end);
                let outputs = self
                    .outputs(&run.plan.request.project_id, &[&receipt])
                    .await?;
                let _ = self
                    .judge(
                        run,
                        ctx,
                        &judges,
                        &prepared.rubrics,
                        outputs,
                        custody,
                        cancel,
                        end,
                    )
                    .await?;
            }
        }
        quality.finish(end);
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Both arms and judges share the same exact run and spending authority"
    )]
    async fn measure_proposal(
        &self,
        run: &Run,
        ctx: &InvocationContext,
        mut trials: NativeTrials,
        judges: &super::rubric::RubricJudges,
        prepared: PreparedCases,
        custody: &Arc<Custody>,
        cancel: &Cancellation,
        end: &mut Terminal,
    ) -> Result<(), StorageError> {
        let binding = run.proposal.as_ref().ok_or(StorageError::ScopeDenied)?;
        let managed = if matches!(binding.kind, runs::ProposalSourceKind::Settings)
            && matches!(binding.change.subject.kind, EvalSubjectKind::Routing)
            && binding.change.subject.name.0 == devworks_core::settings::catalog::MANAGED_AUTO_KEY
        {
            let assignment = run.managed_assignment_id.clone().ok_or_else(|| unavailable(
                "Managed Auto evaluation needs a live source assignment. The proposal has no bound assignment.",
            ))?;
            let owner = ctx.clone();
            let selected = assignment.clone();
            store::read(&self.store, move |read| {
                devworks_core::services::evals::managed_profile::assignment::FrozenAssignment::capture(
                    read, &owner, &selected,
                ).map(|_| ()).map_err(|_| unavailable("Managed Auto evaluation's bound assignment is no longer eligible."))
            }).await?;
            let worker = self.managed_worker.as_ref().ok_or_else(|| {
                unavailable("This app build does not include a worker for isolated Managed Auto evaluations.")
            })?;
            if prepared
                .suite
                .case_projects
                .values()
                .any(|case| !case.share_with_build_workers)
            {
                return Err(unavailable(
                    "The approved suite keeps one or more cases private. Managed Auto evaluation needs cases approved for sharing with isolated workers.",
                ));
            }
            let runtime = self.managed_runtime(cancel).await?;
            trials = trials.with_managed_runtime(&runtime).ok_or_else(|| {
                unavailable("Managed Auto evaluation needs the native isolated profile factory.")
            })?;
            let (worker, store, artifacts, owner) = (
                worker.clone(),
                self.store.clone(),
                self.artifacts.clone(),
                ctx.clone(),
            );
            let (builds, task) = tokio::task::spawn_blocking(move || {
                worker.prepare(store.as_ref(), &artifacts, &owner)
            })
            .await
            .map_err(|_| unavailable("Bundled Managed Auto worker preparation failed."))??;
            trials = trials.with_builds(builds);
            Some((task, assignment))
        } else {
            None
        };
        let scope = binding.policy_scope()?;
        let owner = ctx
            .clone()
            .with_lineage(scope.project_id().cloned(), None, None);
        let measurement = prepared.suite.measurement.binding()?;
        let project = &run.plan.request.project_id;
        let mut pairs = Vec::new();
        let mut selections = Vec::new();
        let mut settings = None;
        let mut cases = Vec::new();
        let mut images = None;
        let mut quality = TrialQuality::default();
        if matches!(binding.kind, runs::ProposalSourceKind::ApplicationUpdate) {
            let source = self
                .builds
                .get()
                .ok_or_else(|| {
                    unavailable("This host cannot isolate signed application build trials.")
                })?
                .clone();
            let owner = ctx.clone();
            let proposal = binding.proposal.clone();
            let (build, exact) =
                tokio::task::spawn_blocking(move || source.prepare(&owner, &proposal))
                    .await
                    .map_err(|_| unavailable("signed build source task failed"))??;
            trials = trials.with_builds(build);
            images = Some(exact);
        }
        // Prepare every matched pair before the first dispatch. A case can be
        // approved for the suite yet fail to describe the selected live assignment.
        let mut ready = Vec::with_capacity(prepared.cases.len());
        for case in prepared.cases {
            let case_id = identity(
                "suite-case",
                &json!([case.path, case.frozen.case_identity()]),
            )?;
            let arm_ids = if let Some((task, assignment)) = &managed {
                let arm = TrialArm {
                    id: identity_for_managed_arm(run, &case)?,
                    // The managed owner resolves the exact Settings proposal itself.
                    subject: binding.proposal.clone(),
                    revision: binding.revision.clone(),
                    subject_field: SubjectField::Model,
                    instructions: String::new(),
                    model: run.plan.request.model_id.clone(),
                    max_tokens: run.plan.request.max_tokens,
                    temperature: None,
                    check_id: case.check.clone(),
                    measurement_binding: Some(measurement.clone()),
                };
                trials
                    .begin_managed_pair(
                        ctx,
                        arm,
                        assignment.clone(),
                        (BuildArm::Candidate, task.clone()),
                        &case.frozen,
                        run.plan.request.repetitions,
                    )
                    .await
                    .map_err(|error| match error {
                        StorageError::ScopeDenied | StorageError::ViewUnavailable => unavailable(
                            "The Managed Auto proposal, assignment or approved suite case changed or is unavailable.",
                        ),
                        other => other,
                    })?
            } else {
                begin_pair(
                    &trials,
                    run,
                    binding,
                    ctx,
                    &owner,
                    &case,
                    &measurement,
                    images.as_ref(),
                )
                .await?
            };
            ready.push((case_id, case, arm_ids));
        }
        for (case_id, case, arm_ids) in ready {
            for repetition in 1..=run.plan.request.repetitions {
                self.check_next(custody, cancel).await?;
                let baseline = trials
                    .repetition_with_source(ctx, &owner, &arm_ids[0], repetition, cancel.clone())
                    .await?;
                if custody.paused.load(Ordering::SeqCst) {
                    return Err(StorageError::Cancelled);
                }
                quality.record(&baseline, end);
                self.check_next(custody, cancel).await?;
                let candidate = trials
                    .repetition_with_source(ctx, &owner, &arm_ids[1], repetition, cancel.clone())
                    .await?;
                if custody.paused.load(Ordering::SeqCst) {
                    return Err(StorageError::Cancelled);
                }
                quality.record(&candidate, end);
                settings.get_or_insert(baseline.settings.clone());
                let outputs = self.outputs(project, &[&baseline, &candidate]).await?;
                let managed_judges = if managed.is_some()
                    && !outputs.is_empty()
                    && !prepared.rubrics.is_empty()
                {
                    let (Some(base), Some(candidate)) = (&baseline.managed, &candidate.managed)
                    else {
                        return Err(StorageError::ScopeDenied);
                    };
                    if base.source_assignment != candidate.source_assignment
                        || base.source_state != candidate.source_state
                    {
                        return Err(unavailable(
                            "The managed assignment changed between the baseline and candidate trials.",
                        ));
                    }
                    Some(
                        judges
                            .clone()
                            .with_suite_custody(Arc::new(ManagedRubricCustody {
                                suite: custody.clone(),
                                owner: ctx.clone(),
                                assignment: candidate.source_assignment.clone(),
                                source: candidate.source_state.clone(),
                            })),
                    )
                } else {
                    None
                };
                selections.extend(
                    self.judge(
                        run,
                        ctx,
                        managed_judges.as_ref().unwrap_or(judges),
                        &prepared.rubrics,
                        outputs,
                        custody,
                        cancel,
                        end,
                    )
                    .await?,
                );
                pairs.push(NativeTrialPair {
                    case_id: case_id.clone(),
                    baseline_run: baseline.id,
                    candidate_run: candidate.id,
                });
            }
            cases.push(MeasurementCase {
                path: case.path,
                id: case_id,
                check: case.check,
                frozen: case.frozen,
                origin: if &case.origin == project {
                    CaseOrigin::Motivating
                } else {
                    CaseOrigin::Independent
                },
            });
        }
        quality.finish(end);
        if matches!(end.state, EvalSuiteRunState::Unavailable) {
            return Ok(());
        }
        let frozen = FrozenMeasurement {
            suite: prepared.suite,
            cases,
        };
        selections.retain(|selection| {
            frozen.suite.metrics.iter().any(|metric| {
                metric.check_id == selection.metric_id
                    && matches!(
                        metric.source,
                        comparison::MetricSource::CalibratedRubric { .. }
                    )
            })
        });
        let definition = frozen
            .definition(
                &binding.change,
                settings.ok_or(StorageError::ViewUnavailable)?,
            )
            .map_err(|e| unavailable(&e))?;
        let cohorts = ComparisonCohorts::NativeTrials {
            project_id: project.clone(),
            pairs,
        };
        let assessment = store::read(&self.store, move |read| {
            comparison::compare_with_rubrics(read, definition, &cohorts, &selections)
        })
        .await?;
        let check = custody.clone();
        let (scope, change, preparation, project) = (
            scope,
            binding.change.clone(),
            binding.preparation.clone(),
            project.clone(),
        );
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            check.qualify(tx)?;
            devworks_core::services::evals::adoption::attach_comparison(
                tx,
                &owner,
                &scope,
                &change,
                &preparation,
                &project,
                &assessment,
            )
        })
        .await
    }

    async fn grade_recorded(
        &self,
        run: &Run,
        selection: &Selection,
        cancel: &Cancellation,
        end: &mut Terminal,
    ) -> Result<(), StorageError> {
        for session in &run.plan.sessions {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            let (store, evaluator, session, expected, cancel) = (
                self.store.clone(),
                self.grading.clone(),
                session.clone(),
                run.clone(),
                cancel.clone(),
            );
            let report = tokio::task::spawn_blocking(move || {
                evaluator.grade_suite_run(&*store, &expected, &session, &|| cancel.is_cancelled())
            })
            .await
            .map_err(|_| unavailable("recorded suite grading task failed"))??;
            if let Some(report) = report {
                end.recorded_report_ids.push(report.id);
            }
        }
        if run.plan.sessions.is_empty() {
            end.state = EvalSuiteRunState::Unavailable;
            end.detail = Some(format!(
                "No eligible recorded sessions for {}.",
                selection.snapshot.name.0
            ));
        }
        Ok(())
    }

    async fn prepare_cases(
        &self,
        ctx: &InvocationContext,
        selection: Selection,
    ) -> Result<PreparedCases, StorageError> {
        let (ctx, store, artifacts) = (ctx.clone(), self.store.clone(), self.artifacts.clone());
        tokio::task::spawn_blocking(move || {
            let suite = selection
                .suite
                .ok_or_else(|| unavailable("The suite has no approved cases."))?;
            let resources = selection
                .revision
                .resources
                .as_array()
                .ok_or(StorageError::ScopeDenied)?;
            let mut cases = Vec::new();
            for (path, expected) in &suite.case_projects {
                let resource = resources
                    .iter()
                    .find(|r| r["path"].as_str() == Some(path))
                    .ok_or(StorageError::ScopeDenied)?;
                let bytes = resource_bytes(&*store, &artifacts, &ctx, resource)?;
                let trial: TrialCase = serde_json::from_slice(&bytes)
                    .map_err(|_| unavailable("Invalid frozen trial case."))?;
                let frozen = FrozenTrial::freeze(trial).map_err(unavailable)?;
                let check = expected.check_id.clone().ok_or(StorageError::ScopeDenied)?;
                if expected.case_identity != frozen.case_identity()
                    || expected.snapshot.as_ref().map(Digest::as_str) != Some(frozen.identity())
                    || expected.fixture.as_ref() != Some(&frozen.fixture_digest())
                    || !expected.permits(&check, &frozen.measurement_digest(&check))
                {
                    return Err(StorageError::ScopeDenied);
                }
                cases.push(Case {
                    path: path.clone(),
                    check,
                    origin: expected.project.clone(),
                    frozen,
                });
            }
            let rubrics = runs::load_rubrics(&*store, &artifacts, &ctx, &selection.revision)?;
            Ok(PreparedCases {
                cases,
                rubrics,
                suite,
            })
        })
        .await
        .map_err(|_| unavailable("suite input preparation task failed"))?
    }

    async fn outputs(
        &self,
        project: &ProjectId,
        receipts: &[&TrialReceipt],
    ) -> Result<Vec<rubric::Output>, StorageError> {
        let project = project.clone();
        let receipts: Vec<_> = receipts.iter().map(|r| (*r).clone()).collect();
        store::read(&self.store, move |read| {
            let mut outputs = Vec::new();
            let paired = receipts.len() == 2;
            for (index, receipt) in receipts.into_iter().enumerate() {
                if receipt.unavailable.is_some() || !receipt.isolation_verified {
                    return Ok(Vec::new());
                }
                let mut text = None;
                for step in receipt.steps.iter().rev() {
                    if let Some(evidence) = load_step(read.evals(), &project, &receipt.id, step)?
                        && let Some(value) = evidence.visible_output()
                    {
                        text = Some((step.clone(), value.to_owned()));
                        break;
                    }
                }
                let Some((step, text)) = text else {
                    return Ok(Vec::new());
                };
                outputs.push(rubric::Output {
                    id: receipt.id.clone(),
                    source: Some(rubric::OutputSource::Trial {
                        run: receipt.id,
                        step,
                    }),
                    arm: paired.then(|| if index == 0 { "baseline" } else { "candidate" }.into()),
                    revision: Some(receipt.subject_revision.revision.get().to_string()),
                    subject_digest: Some(receipt.subject_revision.content),
                    text,
                });
            }
            Ok(outputs)
        })
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "A judge uses the same run, authority, budget and cancellation"
    )]
    async fn judge(
        &self,
        run: &Run,
        ctx: &InvocationContext,
        judges: &super::rubric::RubricJudges,
        rubrics: &[rubric::Rubric],
        outputs: Vec<rubric::Output>,
        custody: &Arc<Custody>,
        cancel: &Cancellation,
        end: &mut Terminal,
    ) -> Result<Vec<RubricSelection>, StorageError> {
        if outputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut selections = Vec::new();
        for rubric in rubrics {
            self.check_next(custody, cancel).await?;
            let output_ids: Vec<_> = outputs.iter().map(|o| &o.id).collect();
            let id = identity("suite-rubric", &json!([run.id, rubric.id, output_ids]))?;
            let proposal = match &run.trigger {
                EvalSuiteRunTrigger::Proposal { proposal_id, .. } => Some(proposal_id.clone()),
                _ => None,
            };
            let manifest = judges
                .begin(
                    ctx,
                    rubric::Run {
                        id: id.clone(),
                        project: run.plan.request.project_id.clone(),
                        suite_run: run.id.clone(),
                        proposal,
                        rubric: rubric.clone(),
                        population: "Frozen suite trials".into(),
                        population_size: 1,
                        sample: vec![rubric::Instance {
                            id: id.clone(),
                            source_blind: true,
                            outputs: outputs.clone(),
                        }],
                    },
                )
                .await?;
            end.rubric_run_ids.push(id.clone());
            for vote in 0..manifest.run.rubric.judge.votes {
                self.check_next(custody, cancel).await?;
                judges.vote(ctx, &id, 0, vote, cancel.clone()).await?;
            }
            for output in &outputs {
                selections.push(RubricSelection {
                    source: WorkSource::NativeTrial {
                        project_id: run.plan.request.project_id.clone(),
                        run_id: output.id.clone(),
                    },
                    metric_id: rubric.id.clone(),
                    project_id: run.plan.request.project_id.clone(),
                    rubric_run: id.clone(),
                    sample_index: 0,
                    output_id: output.id.clone(),
                });
            }
        }
        Ok(selections)
    }

    async fn check_next(
        &self,
        custody: &Arc<Custody>,
        cancel: &Cancellation,
    ) -> Result<(), StorageError> {
        if cancel.is_cancelled() || custody.paused.load(Ordering::SeqCst) {
            return Err(StorageError::Cancelled);
        }
        let step = custody.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            step.qualify(tx)?;
            Ok(())
        })
        .await
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "Trial authority and exact proposal arm inputs remain explicit"
)]
async fn begin_pair(
    trials: &NativeTrials,
    run: &Run,
    source: &runs::ProposalBinding,
    ctx: &InvocationContext,
    source_ctx: &InvocationContext,
    case: &Case,
    measurement: &Digest,
    images: Option<&[ArtifactRef; 2]>,
) -> Result<[Id; 2], StorageError> {
    let change = &source.change;
    let revision = change
        .baseline
        .as_ref()
        .ok_or(StorageError::ViewUnavailable)?;
    let scope = source.policy_scope()?;
    let count = run.plan.request.repetitions;
    let make_arm = |candidate: bool,
                    field: SubjectField,
                    revision: &devworks_core::protocol::Revision|
     -> Result<_, StorageError> {
        Ok(TrialArm {
            id: identity("suite-arm", &json!([run.id, case.path, candidate, field]))?,
            subject: change.source_id.clone(),
            revision: revision.clone(),
            subject_field: field,
            instructions: String::new(),
            model: run.plan.request.model_id.clone(),
            max_tokens: run.plan.request.max_tokens,
            temperature: None,
            check_id: case.check.clone(),
            measurement_binding: Some(measurement.clone()),
        })
    };
    if let Some(images) = images {
        let mut arm = make_arm(false, SubjectField::Build, &revision.revision)?;
        arm.instructions = "Use the supplied public fixture and action protocol.".into();
        return trials
            .begin_build_pair(ctx, arm, images.clone(), &case.frozen, count)
            .await;
    }
    let mut ids = Vec::new();
    for (candidate, revision) in [(false, revision), (true, &change.candidate)] {
        let kind = &change.subject.kind;
        let field = match source.kind {
            runs::ProposalSourceKind::Instruction => SubjectField::Instructions,
            runs::ProposalSourceKind::Settings if matches!(kind, EvalSubjectKind::Role) => {
                SubjectField::Instructions
            }
            runs::ProposalSourceKind::Settings => SubjectField::Model,
            runs::ProposalSourceKind::Dreaming => SubjectField::ProposalMaterial,
            runs::ProposalSourceKind::ApplicationUpdate => return Err(StorageError::ScopeDenied),
        };
        let arm = make_arm(candidate, field, &revision.revision)?;
        ids.push(arm.id.clone());
        match source.kind {
            runs::ProposalSourceKind::Instruction => {
                trials
                    .begin_instruction(
                        ctx,
                        arm,
                        change.source_id.clone(),
                        &case.frozen,
                        count,
                        Some(ProposalTrial {
                            scope: scope.clone(),
                            change: change.clone(),
                            candidate,
                        }),
                    )
                    .await?;
            }
            runs::ProposalSourceKind::Settings if matches!(kind, EvalSubjectKind::Role) => {
                let role =
                    devworks_core::settings::catalog::AgentRole::parse(&change.subject.name.0)
                        .ok_or(StorageError::ScopeDenied)?;
                trials
                    .begin_settings_role(
                        ctx,
                        arm,
                        source.proposal.clone(),
                        role,
                        candidate,
                        &case.frozen,
                        count,
                    )
                    .await?;
            }
            runs::ProposalSourceKind::Settings => {
                trials
                    .begin_settings_tier(
                        ctx,
                        arm,
                        source.proposal.clone(),
                        change.subject.name.0.clone(),
                        candidate,
                        &case.frozen,
                        count,
                    )
                    .await?;
            }
            runs::ProposalSourceKind::Dreaming => {
                trials
                    .begin_dreaming_suite(
                        ctx,
                        source_ctx,
                        arm,
                        &source.proposal,
                        candidate,
                        &case.frozen,
                        count,
                    )
                    .await?;
            }
            runs::ProposalSourceKind::ApplicationUpdate => return Err(StorageError::ScopeDenied),
        }
    }
    ids.try_into().map_err(|_| StorageError::ScopeDenied)
}

#[derive(Default)]
struct TrialQuality {
    usable: usize,
    unavailable: usize,
    reason: Option<String>,
}
impl TrialQuality {
    fn record(&mut self, receipt: &TrialReceipt, end: &mut Terminal) {
        end.trial_ids.push(receipt.id.clone());
        if receipt.isolation_verified && receipt.unavailable.is_none() && receipt.passed.is_some() {
            self.usable += 1;
        } else {
            self.unavailable += 1;
            self.reason.get_or_insert_with(|| {
                receipt.unavailable.clone().unwrap_or_else(|| {
                    "A trial did not supply an isolated, gradable observation.".into()
                })
            });
        }
    }

    fn finish(self, end: &mut Terminal) {
        if self.usable == 0 {
            end.state = EvalSuiteRunState::Unavailable;
        }
        if let Some(reason) = self.reason {
            end.detail = Some(format!(
                "{} of {} trials produced usable observations. {}",
                self.usable,
                self.usable + self.unavailable,
                reason
            ));
        }
    }
}

struct Case {
    path: String,
    check: Id,
    origin: ProjectId,
    frozen: FrozenTrial,
}
struct PreparedCases {
    cases: Vec<Case>,
    rubrics: Vec<rubric::Rubric>,
    suite: devworks_core::services::evals::measurement::ResolvedSuite,
}

fn resource_bytes(
    store: &dyn ApplicationStore,
    artifacts: &ArtifactService,
    ctx: &InvocationContext,
    resource: &serde_json::Value,
) -> Result<Vec<u8>, StorageError> {
    let reference: ArtifactRef = serde_json::from_value(resource["artifact"].clone())
        .map_err(|_| StorageError::ScopeDenied)?;
    if resource["sha256"].as_str() != Some(reference.sha256.as_str()) {
        return Err(StorageError::ScopeDenied);
    }
    artifacts
        .read_exact(store, ctx, &reference, 4 * 1024 * 1024)
        .map(|(bytes, _)| bytes)
        .map_err(|error| {
            use devworks_core::services::artifacts::lifecycle::ExactReadRefusal;
            match error {
                ExactReadRefusal::NotFound => {
                    unavailable("The exact approved suite resource is unavailable in this scope.")
                }
                ExactReadRefusal::Unreadable => {
                    unavailable("The approved suite resource bytes could not be verified.")
                }
                ExactReadRefusal::TooLarge { .. } => {
                    unavailable("The approved suite resource exceeds its byte bound.")
                }
                ExactReadRefusal::Storage(error) => error,
            }
        })
}

fn identity_for_managed_arm(run: &Run, case: &Case) -> Result<Id, StorageError> {
    identity("suite-managed-arm", &json!([run.id, case.path]))
}

fn identity(prefix: &str, payload: &serde_json::Value) -> Result<Id, StorageError> {
    let digest =
        canonical_digest(payload).map_err(|_| unavailable("invalid suite evidence identity"))?;
    Id::new(format!("{prefix}-{digest}")).map_err(unavailable)
}

fn completed(operation: &OperationRecord, value: SuiteRun) -> EffectOutcome {
    let result = if operation.capability == runs::SCHEDULE {
        if matches!(
            value.state,
            EvalSuiteRunState::Unavailable | EvalSuiteRunState::Cancelled
        ) {
            return EffectOutcome::Failed(
                value
                    .detail
                    .map_or_else(|| "Suite execution ended.".into(), |detail| detail.0),
            );
        }
        OperationResult::EvalsScheduleSuiteRun { value }
    } else {
        OperationResult::EvalsStartSuiteRun { value }
    };
    EffectOutcome::Completed(json!({"result": result}))
}

impl JournaledEffect for Worker {
    fn observes_delivery_cancellation(&self) -> bool {
        true
    }

    fn resumes_after_observation(&self, _: &OperationRecord) -> bool {
        true
    }

    fn execute(&self, operation: &OperationRecord) -> EffectOutcome {
        self.execute_cancellable(operation, &Cancellation::new())
    }

    fn execute_cancellable(
        &self,
        operation: &OperationRecord,
        cancel: &Cancellation,
    ) -> EffectOutcome {
        match tokio::runtime::Handle::current().block_on(self.drive(operation, cancel)) {
            Ok(result) => completed(operation, result),
            Err(StorageError::Cancelled) => {
                EffectOutcome::Unknown("Suite execution was interrupted.".into())
            }
            Err(StorageError::Busy) => {
                EffectOutcome::NotApplied("Suite execution is waiting for its owner.".into())
            }
            Err(StorageError::ScopeDenied) => {
                EffectOutcome::Failed("The suite no longer has execution authority.".into())
            }
            Err(error) => EffectOutcome::Unknown(error.to_string()),
        }
    }

    fn observe(&self, operation: &OperationRecord) -> EffectOutcome {
        match self.load(operation) {
            Ok(Some(result)) => completed(operation, result),
            Ok(None) => EffectOutcome::NotApplied("The final suite result has not been published; exact child receipts remain available.".into()),
            Err(error) => EffectOutcome::Unknown(error.to_string()),
        }
    }
}

struct Custody {
    run: Run,
    operation: OperationRecord,
    paused: AtomicBool,
    uncovered: AtomicBool,
}
impl Custody {
    fn qualify(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        runs::hold_attempt(tx, &self.operation)?;
        self.run.validate(tx)
    }

    fn account(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.qualify(tx)?;
        if attempt.actor_id != self.run.runner
            || attempt.project_id.as_ref() != Some(&self.run.plan.request.project_id)
            || attempt.session_id.as_ref() != Some(&self.run.usage_session())
        {
            return Err(StorageError::ScopeDenied);
        }
        let Some(limit) = self.run.plan.request.limit_micro_usd else {
            return Ok(());
        };
        let usage = runs::usage_summary(tx.usage(), &self.run.usage_session())?;
        let balance = tx
            .usage()
            .attempt_balance(&attempt.attempt_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let reservation =
            devworks_core::services::usage::accounting::snapshot(attempt)?.reservation_micro_usd;
        let missing_current =
            devworks_core::services::usage::accounting::summary(&balance)?.unknown_components;
        let prior_incomplete =
            usage.monetary_incomplete_attempts.get() > i64::from(!balance.monetary_complete);
        if reservation.is_none()
            || !missing_current.is_empty()
            || prior_incomplete
            || usage.unknown_tail_attempts.get() > 0
        {
            self.uncovered.store(true, Ordering::SeqCst);
            self.paused.store(true, Ordering::SeqCst);
            return Err(StorageError::ScopeDenied);
        }
        if exceeds_limit(
            usage.spent_micro_usd.get(),
            usage.reserved_micro_usd.get(),
            limit,
        ) {
            self.paused.store(true, Ordering::SeqCst);
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}

fn exceeds_limit(spent: i64, reserved: i64, limit: i64) -> bool {
    spent >= limit || i128::from(spent) + i128::from(reserved) > i128::from(limit)
}

impl AttemptCustody for Custody {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
}

/// A judge may run after both arms finish. Keep the assignment fence in the
/// provider transaction even though the trial profiles have already closed.
struct ManagedRubricCustody {
    suite: Arc<Custody>,
    owner: InvocationContext,
    assignment: AssignmentId,
    source: Digest,
}

impl ManagedRubricCustody {
    fn account(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        if FrozenAssignment::capture_in(tx, &self.owner, &self.assignment)?.digest()? != self.source
        {
            return Err(StorageError::ScopeDenied);
        }
        self.suite.account(tx, attempt)
    }
}

impl AttemptCustody for ManagedRubricCustody {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.account(tx, attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::exceeds_limit;

    #[test]
    fn paid_usage_pauses_at_limit_and_reserves_before_send() {
        assert!(!exceeds_limit(40, 60, 100));
        assert!(exceeds_limit(40, 61, 100));
        assert!(exceeds_limit(100, 0, 100));
        assert!(exceeds_limit(i64::MAX - 1, i64::MAX, i64::MAX));
    }
}
