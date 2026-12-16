//! Native production monitor. The durable adoption journal and immutable reports survive
//! restart. The monitor never dispatches the operation described by a rollback proposal.
use super::EvalSupervisor;
use crate::store;
use devworks_core::{
    ports::storage::{StorageError, WriteOptions},
    services::evals::{
        comparison,
        monitor::{self, Adoption},
    },
};
use std::sync::atomic::Ordering;
const PAGE: u16 = 32;
impl EvalSupervisor {
    pub(super) async fn monitor_adoptions(&self) -> Result<(), StorageError> {
        let through = store::read(&self.store, |s| Ok(s.stamp().committed_sequence)).await?;
        let mut after = 0;
        let mut first_error = None;
        while !self.ticker.is_stopped() {
            let page = store::read(&self.store, move |s| {
                s.evals().eval_adoptions(after, through, PAGE)
            })
            .await?;
            let more = page.len() == usize::from(PAGE);
            for event in page {
                after = event.sequence;
                if self.ticker.is_stopped() {
                    return Ok(());
                }
                if let Some(adoption) = Adoption::from_event(event)?
                    && let Err(error) = self.monitor_one(adoption).await
                {
                    first_error.get_or_insert(error);
                }
            }
            if !more {
                break;
            }
        }
        first_error.map_or(Ok(()), Err)
    }
    async fn monitor_optimization(&self, adoption: Adoption) -> Result<(), StorageError> {
        use devworks_core::{
            locks::RwLockExt,
            ports::storage::{read_snapshot, run_write},
            services::evals::monitor::optimization,
        };
        let (store, service, stopping, fence) = (
            self.store.clone(),
            self.service.clone(),
            self.ticker.flag(),
            self.ticker.fence(),
        );
        store::blocking(move || {
            let closed = fence.read_locked();
            let stopped = || *closed || stopping.load(Ordering::SeqCst);
            if stopped() {
                return Ok(());
            }
            let measure = || {
                read_snapshot(&*store, &Default::default(), |read| {
                    Ok((
                        optimization::observe(read, &adoption)?,
                        read.stamp().committed_sequence,
                    ))
                })
            };
            let (Some(mut sample), mut sequence) = measure()? else {
                return Ok(());
            };
            if !sample.ungraded.is_empty() {
                if let Some(suite) = &sample.suite {
                    for id in &sample.ungraded {
                        if stopped() {
                            return Ok(());
                        }
                        service.grade_monitored(&*store, id, suite, &stopped)?;
                    }
                }
                let (Some(updated), current) = measure()? else {
                    return Ok(());
                };
                sample = updated;
                sequence = current;
            }
            if stopped() {
                return Ok(());
            }
            run_write(&*store, WriteOptions::observed(), move |tx| {
                if tx.committed_sequence()? == sequence {
                    optimization::publish(tx, &adoption, sample)?;
                }
                Ok(())
            })
        })
        .await
    }

    async fn monitor_one(&self, adoption: Adoption) -> Result<(), StorageError> {
        if adoption.event.payload["provenance"] == "optimization" {
            return self.monitor_optimization(adoption).await;
        }
        let target = adoption.clone();
        let suites = store::read(&self.store, move |s| {
            monitor::applicable_suites(s, &target.scope, &target.subject.subject)
        })
        .await?;
        for suite in suites {
            let (store, service, adoption, stopping, fence) = (
                self.store.clone(),
                self.service.clone(),
                adoption.clone(),
                self.ticker.flag(),
                self.ticker.fence(),
            );
            tokio::task::spawn_blocking(move || {
                use devworks_core::{
                    locks::RwLockExt,
                    ports::storage::{read_snapshot, run_write},
                };
                let closed = fence.read_locked();
                let stopped = || *closed || stopping.load(Ordering::SeqCst);
                if stopped() {
                    return Ok(());
                }
                let Some(initial) = read_snapshot(&*store, &Default::default(), |read| {
                    monitor::cohorts(read, &adoption, &suite)
                })?
                else {
                    return Ok(());
                };
                for session in initial.ungraded {
                    if stopped() {
                        return Ok(());
                    }
                    service.grade_monitored(&*store, &session, &suite, &stopped)?;
                }
                let Some((evidence, observation, sequence)) =
                    read_snapshot(&*store, &Default::default(), |read| {
                        let active = monitor::applicable_suites(
                            read,
                            &adoption.scope,
                            &adoption.subject.subject,
                        )?;
                        let expected = suite.measurement.binding()?;
                        if !active.iter().any(|current| {
                            current.measurement.binding().ok().as_ref() == Some(&expected)
                        }) {
                            return Ok(None);
                        }
                        let Some(cohorts) = monitor::cohorts(read, &adoption, &suite)? else {
                            return Ok(None);
                        };
                        let mut observation = monitor::comparison_id(&adoption, &cohorts)?;
                        let judged = cohorts.definition.metrics.iter().any(|m| {
                            matches!(m.source, comparison::MetricSource::CalibratedRubric { .. })
                        });
                        if !judged && read.history().event(&observation)?.is_some() {
                            return Ok(None);
                        }
                        let selections = comparison::recorded_selections(
                            read,
                            &cohorts.definition,
                            &cohorts.cohorts,
                        )?;
                        let evidence = comparison::compare_adopted(
                            read,
                            &adoption.event.id,
                            cohorts.definition,
                            &cohorts.cohorts,
                            &selections,
                        )?;
                        if judged {
                            // New ballots or calibration labels may qualify an unchanged population.
                            let key =
                                devworks_core::fingerprint::canonical_digest(&serde_json::json!([
                                    observation,
                                    evidence.judges()
                                ]))
                                .map_err(|_| {
                                    StorageError::InvalidRecord(
                                        "judged observation identity".into(),
                                    )
                                })?;
                            observation = devworks_core::protocol::EventId(
                                devworks_core::protocol::Id::new(key)
                                    .map_err(|e| StorageError::InvalidRecord(e.into()))?,
                            );
                            if read.history().event(&observation)?.is_some() {
                                return Ok(None);
                            }
                        }
                        Ok(Some((
                            evidence,
                            observation,
                            read.stamp().committed_sequence,
                        )))
                    })?
                else {
                    return Ok(());
                };
                if stopped() {
                    return Ok(());
                }
                run_write(&*store, WriteOptions::observed(), move |tx| {
                    // A change of owner, active suite, scope, or measured source races the
                    // snapshot. The next sweep retries against the fresh committed state.
                    if tx.committed_sequence()? != sequence {
                        return Ok(());
                    }
                    monitor::publish(tx, &adoption, &suite, &evidence, observation)
                })
            })
            .await
            .map_err(|_| StorageError::InvalidRecord("production monitor failed".into()))??;
        }
        Ok(())
    }
}

impl crate::Runtime {
    /// The authenticated notification recipient opens exactly the evidence the host published.
    pub fn eval_regression(
        &self,
        ctx: &devworks_core::context::InvocationContext,
        id: &devworks_core::protocol::Id,
    ) -> Result<serde_json::Value, StorageError> {
        use devworks_core::{ports::storage::read_snapshot, protocol::EventId};
        let mut payload = read_snapshot(&**self.store(), &Default::default(), |read| {
            super::scope::authorize(read, ctx)?;
            let event = read
                .history()
                .event(&EventId(id.clone()))?
                .filter(|e| {
                    (e.kind == "EvalRegressionObserved" && e.aggregate_kind == "eval_regression")
                        || (e.kind == "RecurringEvalFailuresObserved"
                            && e.aggregate_kind == "eval_failure_review")
                })
                .ok_or(StorageError::ScopeDenied)?;
            if ctx.root_id().is_some()
                || ctx
                    .project_id()
                    .is_some_and(|p| event.project_id.as_ref() != Some(p))
            {
                return Err(StorageError::ScopeDenied);
            }
            if let Some(p) = &event.project_id {
                super::scope::project(read, ctx, p)?;
            }
            let prefix = if event.kind == "RecurringEvalFailuresObserved" {
                "eval-failures"
            } else {
                "eval-regression"
            };
            if read
                .decisions()
                .notification_by_source(ctx.principal(), &format!("{prefix}-{}", id.as_str()))?
                .is_none()
            {
                return Err(StorageError::ScopeDenied);
            }
            let mut payload = event.payload;
            if event.kind == "RecurringEvalFailuresObserved" {
                let project = event.project_id.ok_or(StorageError::ScopeDenied)?;
                let subject = serde_json::from_value(payload["subjects"][0].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
                let selections: Vec<
                    devworks_core::services::evals::failure_review::FailureSelection,
                > = serde_json::from_value(payload["samples"].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
                let mut inspected = Vec::new();
                for selection in selections {
                    inspected.push(devworks_core::services::evals::failure_review::inspect(
                        read, &project, &selection, &subject,
                    )?);
                }
                payload["inspected"] = serde_json::json!(inspected);
            }
            Ok(payload)
        })?;
        if payload.get("adoption").is_some() {
            let adoption = serde_json::json!({"adoption":payload["adoption"]});
            let current = devworks_core::ports::storage::run_write(
                &**self.store(),
                WriteOptions::observed(),
                move |tx| monitor::reviewed_rollback(tx, &adoption),
            )?;
            payload["originalRollback"] = payload["rollback"].clone();
            payload["rollback"] = serde_json::json!(current);
        }
        Ok(payload)
    }

    /// Only the native Human review action calls this. The owner receives the exact
    /// reviewed request and applies its normal scope, revision and approval checks.
    pub fn confirm_eval_rollback(
        &self,
        ctx: &devworks_core::context::InvocationContext,
        id: &devworks_core::protocol::Id,
        reviewed: &serde_json::Value,
    ) -> Result<devworks_core::gateway::CommandOutcome, StorageError> {
        use devworks_core::{protocol::EventId, services::approvals::requests};
        let payload = self.eval_regression(ctx, id)?;
        if &payload["rollback"] != reviewed {
            return Err(StorageError::InvalidRecord("The rollback recommendation changed. Reopen the notification to review the current subject.".into()));
        }
        let proposal =
            serde_json::from_value(reviewed.clone()).map_err(|_| StorageError::ScopeDenied)?;
        let (op, args) = match proposal {
            monitor::RollbackProposal::Review {
                operation,
                arguments,
            } if operation != "workspace.approve_install" => (operation, arguments),
            _ => {
                return Err(StorageError::InvalidRecord(
                    "This rollback requires its owning review flow".into(),
                ));
            }
        };
        let revision = devworks_core::registry::find(&op)
            .and_then(|r| r.revisions.iter().max())
            .ok_or(StorageError::ScopeDenied)?;
        let key = devworks_core::fingerprint::canonical_digest(&serde_json::json!([id, reviewed]))
            .map_err(|_| StorageError::ScopeDenied)?;
        let request =
            requests::frame(&op, revision.0, &args, &key).map_err(|_| StorageError::ScopeDenied)?;
        let reviewed = ctx.with_eval_write_fence(monitor::EvalWriteFence::Rollback {
            notification: EventId(id.clone()),
            reviewed: reviewed.clone(),
        });
        Ok(self.command(&reviewed, &op, request.to_string().as_bytes()))
    }
}
