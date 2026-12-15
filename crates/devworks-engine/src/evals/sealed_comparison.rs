//! Engine orchestration for paired sealed-split comparisons between a frozen base model
//! and a frozen candidate adapter (DW-477 / DW-F23 E5).
//!
//! Responsibilities:
//! - Enforce caller and per-project scope against the coherent `ApplicationStore` on both read
//!   and write transactions (closing TOCTOU windows before persistence).
//! - Enforce sealed-only (`DatasetSplit::SealedFinal`) preregistrations and observations, arm
//!   symmetry, exact 1:1 task-lineage and seed pairing, and single-use sealed splits via the
//!   durable spent-sealed-split ledger in `eval_evidence` (zero SQLite schema migrations).
//! - Execute deterministic paired statistical scoring inside `tokio::task::spawn_blocking`.
//! - Persist durable preregistrations, decision reports, spent-sealed-split ledger rows, and
//!   sanitized content-addressed refusal audits in `eval_evidence`, propagating all storage
//!   errors without swallowing them.

use super::{EvalSupervisor, scope};
use crate::store;
use devworks_core::{
    authority::redact::Redactor,
    context::InvocationContext,
    ports::storage::{ReadSnapshot, StorageError, Unavailable, WriteOptions, WriteTransaction},
    protocol::{Id, ProjectId, provider::Digest},
    services::evals::sealed_comparison::{
        self, ArmCaseObservation, BuildParityEvidence, SealedComparisonError,
        SealedComparisonPreregistration, SealedComparisonRefusalAudit, SealedComparisonReport,
        SpentSealedSplitMatch, SpentSealedSplitRecord, evaluate_sealed_comparison,
        is_valid_digest_ref,
    },
};
use std::{collections::BTreeSet, fmt};

/// Error returned by engine-level sealed comparison orchestration.
#[derive(Clone, Debug)]
pub enum EngineSealedComparisonError {
    Storage(StorageError),
    Refused {
        error: SealedComparisonError,
        audit_digest: Option<Digest>,
    },
}

impl EngineSealedComparisonError {
    pub fn comparison_error(&self) -> Option<&SealedComparisonError> {
        match self {
            Self::Refused { error, .. } => Some(error),
            Self::Storage(_) => None,
        }
    }

    pub fn audit_digest(&self) -> Option<&Digest> {
        match self {
            Self::Refused { audit_digest, .. } => audit_digest.as_ref(),
            Self::Storage(_) => None,
        }
    }
}

impl From<StorageError> for EngineSealedComparisonError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}

impl fmt::Display for EngineSealedComparisonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Refused { error, .. } => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for EngineSealedComparisonError {}

/// Input bundle passed to [`EvalSupervisor::run_sealed_comparison`].
#[derive(Clone, Debug)]
pub struct SealedComparisonRequest {
    pub preregistration: SealedComparisonPreregistration,
    pub expected_preregistration_digest: String,
    pub base_observations: Vec<ArmCaseObservation>,
    pub adapter_observations: Vec<ArmCaseObservation>,
    pub parity_evidence: Option<BuildParityEvidence>,
}

enum AtomicCommitOutcome {
    Committed,
    AlreadySpent(SpentSealedSplitMatch),
    PreregistrationTampered { expected: String, found: String },
}

enum AtomicPreregOutcome {
    Committed,
    AlreadySpent(SpentSealedSplitMatch),
}

impl EvalSupervisor {
    /// Validate and durably preregister a sealed comparison plan BEFORE scoring observations.
    ///
    /// Refuses non-sealed splits, arm asymmetry, invalid thresholds, secrets, or already-spent
    /// sealed splits, persisting a sanitized content-addressed refusal audit on refusal.
    #[allow(clippy::too_many_arguments)]
    pub async fn preregister_sealed_comparison(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
        source_projects: Vec<ProjectId>,
        preregistration: SealedComparisonPreregistration,
        redactor: Redactor,
    ) -> Result<SealedComparisonPreregistration, EngineSealedComparisonError> {
        let all_projects =
            collect_authorized_projects(&source_projects, &preregistration, &[], &[]);
        self.verify_sealed_comparison_scope(ctx, &owner_project, &all_projects)
            .await?;

        if let Err(err) = preregistration.validate(&redactor) {
            let audit = self
                .persist_sealed_refusal_audit(
                    ctx,
                    &owner_project,
                    &run_id,
                    &preregistration.comparison_id,
                    &all_projects,
                    &err,
                    &redactor,
                )
                .await?;
            return Err(EngineSealedComparisonError::Refused {
                error: err,
                audit_digest: Some(audit.audit_digest),
            });
        }

        let write_ctx = ctx.clone();
        let write_owner = owner_project.clone();
        let write_run = run_id.clone();
        let write_projects = all_projects.clone();
        let write_prereg = preregistration.clone();
        let write_redactor = redactor.clone();

        let commit = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            scope::authorize_tx(tx, &write_ctx)?;
            scope::project_tx(tx, &write_ctx, &write_owner)?;
            for p in &write_projects {
                scope::project_tx(tx, &write_ctx, p)?;
            }
            if let Some(spent) = find_spent_sealed_split_scoped_tx(
                tx,
                &write_ctx,
                &write_owner,
                &write_projects,
                &write_prereg.bindings.sealed_split_manifest_digest,
            )? {
                return Ok(AtomicPreregOutcome::AlreadySpent(spent));
            }
            sealed_comparison::persist_sealed_preregistration(
                tx,
                &write_owner,
                &write_run,
                &write_projects,
                &write_prereg,
                &write_redactor,
            )?;
            Ok(AtomicPreregOutcome::Committed)
        })
        .await?;

        match commit {
            AtomicPreregOutcome::Committed => Ok(preregistration),
            AtomicPreregOutcome::AlreadySpent(spent) => {
                let err = spent.into_error();
                let audit = self
                    .persist_sealed_refusal_audit(
                        ctx,
                        &owner_project,
                        &run_id,
                        &preregistration.comparison_id,
                        &all_projects,
                        &err,
                        &redactor,
                    )
                    .await?;
                Err(EngineSealedComparisonError::Refused {
                    error: err,
                    audit_digest: Some(audit.audit_digest),
                })
            }
        }
    }

    /// Execute a preregistered paired sealed comparison between frozen base and adapter arms,
    /// persisting the preregistration, decision report, and spent-sealed-split ledger atomically
    /// in `eval_evidence`, or a sanitized content-addressed refusal audit on any gate refusal.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_sealed_comparison(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
        source_projects: Vec<ProjectId>,
        request: SealedComparisonRequest,
        redactor: Redactor,
    ) -> Result<SealedComparisonReport, EngineSealedComparisonError> {
        let all_projects = collect_authorized_projects(
            &source_projects,
            &request.preregistration,
            &request.base_observations,
            &request.adapter_observations,
        );
        self.verify_sealed_comparison_scope(ctx, &owner_project, &all_projects)
            .await?;

        // Snapshot existing preregistration (if any) and spent-split ledger state before running
        // blocking statistical evaluation.
        let read_ctx = ctx.clone();
        let read_owner = owner_project.clone();
        let read_run = run_id.clone();
        let read_projects = all_projects.clone();
        let split_digest = request
            .preregistration
            .bindings
            .sealed_split_manifest_digest
            .clone();

        let (stored_prereg, spent_entry) = store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &read_ctx)?;
            scope::project(snapshot, &read_ctx, &read_owner)?;
            for p in &read_projects {
                scope::project(snapshot, &read_ctx, p)?;
            }
            let stored_prereg = sealed_comparison::load_sealed_preregistration(
                snapshot.evals(),
                &read_owner,
                &read_run,
            )?;
            let spent = if is_valid_digest_ref(&split_digest) {
                find_spent_sealed_split_scoped_snapshot(
                    snapshot,
                    &read_ctx,
                    &read_owner,
                    &read_projects,
                    &split_digest,
                )?
            } else {
                None
            };
            Ok((stored_prereg, spent))
        })
        .await?;

        if let Some(existing) = stored_prereg
            && existing.preregistration.preregistration_digest
                != request.preregistration.preregistration_digest
        {
            let err = SealedComparisonError::PreregistrationDigestMismatch {
                expected: existing.preregistration.preregistration_digest,
                found: request.preregistration.preregistration_digest.clone(),
            };
            let audit = self
                .persist_sealed_refusal_audit(
                    ctx,
                    &owner_project,
                    &run_id,
                    &request.preregistration.comparison_id,
                    &all_projects,
                    &err,
                    &redactor,
                )
                .await?;
            return Err(EngineSealedComparisonError::Refused {
                error: err,
                audit_digest: Some(audit.audit_digest),
            });
        }

        // Run deterministic paired bootstrap & report evaluation off the async executor thread.
        let eval_prereg = request.preregistration.clone();
        let eval_expected_digest = request.expected_preregistration_digest.clone();
        let eval_base = request.base_observations.clone();
        let eval_adapter = request.adapter_observations.clone();
        let eval_parity = request.parity_evidence.clone();
        let eval_spent = spent_entry.clone();
        let eval_redactor = redactor.clone();

        let eval_result = tokio::task::spawn_blocking(move || {
            evaluate_sealed_comparison(
                &eval_prereg,
                &eval_expected_digest,
                &eval_base,
                &eval_adapter,
                eval_parity.as_ref(),
                eval_spent.as_ref(),
                &eval_redactor,
            )
        })
        .await
        .map_err(|_| {
            StorageError::unavailable(
                Unavailable::HandlerPanicked,
                "sealed comparison evaluation task failed",
            )
        })?;

        let report = match eval_result {
            Ok(report) => report,
            Err(err) => {
                let audit = self
                    .persist_sealed_refusal_audit(
                        ctx,
                        &owner_project,
                        &run_id,
                        &request.preregistration.comparison_id,
                        &all_projects,
                        &err,
                        &redactor,
                    )
                    .await?;
                return Err(EngineSealedComparisonError::Refused {
                    error: err,
                    audit_digest: Some(audit.audit_digest),
                });
            }
        };

        // Atomically commit preregistration, decision report, and spent-sealed-split ledger,
        // re-checking scope, existing preregistration, and spent-split ledger inside the write
        // transaction to eliminate any TOCTOU window.
        let write_ctx = ctx.clone();
        let write_owner = owner_project.clone();
        let write_run = run_id.clone();
        let write_projects = all_projects.clone();
        let write_prereg = request.preregistration.clone();
        let write_report = report.clone();
        let write_redactor = redactor.clone();

        let commit = store::write(&self.store, WriteOptions::host_state(), move |tx| {
            scope::authorize_tx(tx, &write_ctx)?;
            scope::project_tx(tx, &write_ctx, &write_owner)?;
            for p in &write_projects {
                scope::project_tx(tx, &write_ctx, p)?;
            }
            if let Some(existing) = sealed_comparison::load_sealed_preregistration(
                tx.evals(),
                &write_owner,
                &write_run,
            )? && existing.preregistration.preregistration_digest
                != write_prereg.preregistration_digest
            {
                return Ok(AtomicCommitOutcome::PreregistrationTampered {
                    expected: existing.preregistration.preregistration_digest,
                    found: write_prereg.preregistration_digest,
                });
            }
            if let Some(spent) = find_spent_sealed_split_scoped_tx(
                tx,
                &write_ctx,
                &write_owner,
                &write_projects,
                &write_prereg.bindings.sealed_split_manifest_digest,
            )? {
                return Ok(AtomicCommitOutcome::AlreadySpent(spent));
            }
            sealed_comparison::persist_sealed_comparison_outcome(
                tx,
                &write_owner,
                &write_run,
                &write_projects,
                &write_prereg,
                &write_report,
                &write_redactor,
            )?;
            Ok(AtomicCommitOutcome::Committed)
        })
        .await?;

        match commit {
            AtomicCommitOutcome::Committed => Ok(report),
            AtomicCommitOutcome::AlreadySpent(spent) => {
                let err = spent.into_error();
                let audit = self
                    .persist_sealed_refusal_audit(
                        ctx,
                        &owner_project,
                        &run_id,
                        &request.preregistration.comparison_id,
                        &all_projects,
                        &err,
                        &redactor,
                    )
                    .await?;
                Err(EngineSealedComparisonError::Refused {
                    error: err,
                    audit_digest: Some(audit.audit_digest),
                })
            }
            AtomicCommitOutcome::PreregistrationTampered { expected, found } => {
                let err = SealedComparisonError::PreregistrationDigestMismatch { expected, found };
                let audit = self
                    .persist_sealed_refusal_audit(
                        ctx,
                        &owner_project,
                        &run_id,
                        &request.preregistration.comparison_id,
                        &all_projects,
                        &err,
                        &redactor,
                    )
                    .await?;
                Err(EngineSealedComparisonError::Refused {
                    error: err,
                    audit_digest: Some(audit.audit_digest),
                })
            }
        }
    }

    pub async fn load_sealed_comparison_preregistration(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
    ) -> Result<Option<SealedComparisonPreregistration>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) = sealed_comparison::load_sealed_preregistration(
                snapshot.evals(),
                &owner_project,
                &run_id,
            )?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec.preregistration))
        })
        .await
    }

    pub async fn load_sealed_comparison_report(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
    ) -> Result<Option<SealedComparisonReport>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) = sealed_comparison::load_sealed_comparison_report(
                snapshot.evals(),
                &owner_project,
                &run_id,
            )?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec.report))
        })
        .await
    }

    pub async fn load_spent_sealed_split(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        sealed_split_manifest_digest: String,
    ) -> Result<Option<SpentSealedSplitRecord>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) = sealed_comparison::load_spent_sealed_split(
                snapshot.evals(),
                &owner_project,
                &sealed_split_manifest_digest,
            )?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec))
        })
        .await
    }

    pub async fn load_sealed_comparison_refusal(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
        audit_digest: Digest,
    ) -> Result<Option<SealedComparisonRefusalAudit>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(audit) = sealed_comparison::load_sealed_comparison_refusal(
                snapshot.evals(),
                &owner_project,
                &run_id,
                &audit_digest,
            )?
            else {
                return Ok(None);
            };
            for p in &audit.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(audit))
        })
        .await
    }

    async fn verify_sealed_comparison_scope(
        &self,
        ctx: &InvocationContext,
        owner_project: &ProjectId,
        projects: &[ProjectId],
    ) -> Result<(), EngineSealedComparisonError> {
        if projects.is_empty() {
            return Err(EngineSealedComparisonError::Refused {
                error: SealedComparisonError::MissingRequiredField("source_projects".into()),
                audit_digest: None,
            });
        }
        let auth_ctx = ctx.clone();
        let auth_owner = owner_project.clone();
        let check_projects = projects.to_vec();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &auth_ctx)?;
            scope::project(snapshot, &auth_ctx, &auth_owner)?;
            for p in &check_projects {
                scope::project(snapshot, &auth_ctx, p)?;
            }
            Ok(())
        })
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_sealed_refusal_audit(
        &self,
        ctx: &InvocationContext,
        owner_project: &ProjectId,
        run_id: &Id,
        comparison_id: &str,
        source_projects: &[ProjectId],
        error: &SealedComparisonError,
        redactor: &Redactor,
    ) -> Result<SealedComparisonRefusalAudit, StorageError> {
        let audit = SealedComparisonRefusalAudit::build(
            run_id.clone(),
            comparison_id,
            source_projects.to_vec(),
            error.reason_code(),
            error.to_string(),
            redactor,
        )
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

        let write_ctx = ctx.clone();
        let write_owner = owner_project.clone();
        let write_projects = source_projects.to_vec();
        let write_audit = audit.clone();
        let write_redactor = redactor.clone();

        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            scope::authorize_tx(tx, &write_ctx)?;
            scope::project_tx(tx, &write_ctx, &write_owner)?;
            for p in &write_projects {
                scope::project_tx(tx, &write_ctx, p)?;
            }
            sealed_comparison::persist_sealed_comparison_refusal(
                tx,
                &write_owner,
                &write_audit,
                &write_redactor,
            )
        })
        .await?;

        Ok(audit)
    }
}

fn find_spent_sealed_split_scoped_snapshot(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    owner_project: &ProjectId,
    authorized_projects: &[ProjectId],
    sealed_split_manifest_digest: &str,
) -> Result<Option<SpentSealedSplitMatch>, StorageError> {
    let Some((found_project, prior)) = sealed_comparison::find_spent_sealed_split_in_snapshot(
        snapshot,
        owner_project,
        authorized_projects,
        sealed_split_manifest_digest,
    )?
    else {
        return Ok(None);
    };

    let mut allowed: BTreeSet<&str> = authorized_projects.iter().map(|p| p.0.as_str()).collect();
    allowed.insert(owner_project.0.as_str());

    let mut in_scope = allowed.contains(found_project.0.as_str())
        && project_visible_in_snapshot(snapshot, ctx, &found_project)?;
    if in_scope {
        for p in &prior.source_projects {
            if !allowed.contains(p.0.as_str()) || !project_visible_in_snapshot(snapshot, ctx, p)? {
                in_scope = false;
                break;
            }
        }
    }

    if in_scope {
        Ok(Some(SpentSealedSplitMatch::InScope(Box::new(prior))))
    } else {
        Ok(Some(SpentSealedSplitMatch::CrossProjectRedacted {
            sealed_split_manifest_digest: prior.sealed_split_manifest_digest,
        }))
    }
}

fn find_spent_sealed_split_scoped_tx(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    owner_project: &ProjectId,
    authorized_projects: &[ProjectId],
    sealed_split_manifest_digest: &str,
) -> Result<Option<SpentSealedSplitMatch>, StorageError> {
    let Some((found_project, prior)) = sealed_comparison::find_spent_sealed_split_in_tx(
        tx,
        owner_project,
        authorized_projects,
        sealed_split_manifest_digest,
    )?
    else {
        return Ok(None);
    };

    let mut allowed: BTreeSet<&str> = authorized_projects.iter().map(|p| p.0.as_str()).collect();
    allowed.insert(owner_project.0.as_str());

    let mut in_scope = allowed.contains(found_project.0.as_str())
        && project_visible_in_tx(tx, ctx, &found_project)?;
    if in_scope {
        for p in &prior.source_projects {
            if !allowed.contains(p.0.as_str()) || !project_visible_in_tx(tx, ctx, p)? {
                in_scope = false;
                break;
            }
        }
    }

    if in_scope {
        Ok(Some(SpentSealedSplitMatch::InScope(Box::new(prior))))
    } else {
        Ok(Some(SpentSealedSplitMatch::CrossProjectRedacted {
            sealed_split_manifest_digest: prior.sealed_split_manifest_digest,
        }))
    }
}

fn project_visible_in_snapshot(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<bool, StorageError> {
    match scope::project(snapshot, ctx, project) {
        Ok(()) => Ok(true),
        Err(StorageError::ScopeDenied) => Ok(false),
        Err(err) => Err(err),
    }
}

fn project_visible_in_tx(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<bool, StorageError> {
    match scope::project_tx(tx, ctx, project) {
        Ok(()) => Ok(true),
        Err(StorageError::ScopeDenied) => Ok(false),
        Err(err) => Err(err),
    }
}

fn collect_authorized_projects(
    source_projects: &[ProjectId],
    preregistration: &SealedComparisonPreregistration,
    base_observations: &[ArmCaseObservation],
    adapter_observations: &[ArmCaseObservation],
) -> Vec<ProjectId> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let mut push = |p: &ProjectId| {
        if set.insert(p.0.as_str().to_owned()) {
            out.push(p.clone());
        }
    };
    for p in source_projects {
        push(p);
    }
    for c in &preregistration.planned_cases {
        push(&c.project_id);
    }
    for o in base_observations {
        push(&o.project_id);
    }
    for o in adapter_observations {
        push(&o.project_id);
    }
    out.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    out
}
