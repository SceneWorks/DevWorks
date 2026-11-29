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
                if let Some(adoption) = Adoption::from_event(event)? {
                    if let Err(error) = self.monitor_one(adoption).await {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if !more {
                break;
            }
        }
        first_error.map_or(Ok(()), Err)
    }
    async fn monitor_one(&self, adoption: Adoption) -> Result<(), StorageError> {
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
                let Some((evidence, sequence)) =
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
                        let evidence = comparison::compare_recorded(
                            read,
                            cohorts.definition,
                            &cohorts.cohorts,
                        )?;
                        Ok(Some((evidence, read.stamp().committed_sequence)))
                    })?
                else {
                    return Ok(());
                };
                if stopped()
                    || !evidence.metrics().iter().any(|m| {
                        m.label == comparison::EvidenceLabel::Regressed && m.limitations.is_empty()
                    })
                {
                    return Ok(());
                }
                run_write(&*store, WriteOptions::observed(), move |tx| {
                    // A change of owner, active suite, scope, or measured source races the
                    // snapshot. The next sweep retries against the fresh committed state.
                    if tx.committed_sequence()? != sequence {
                        return Ok(());
                    }
                    monitor::publish(tx, &adoption, &suite, &evidence)
                })
            })
            .await
            .map_err(|_| StorageError::InvalidRecord("production monitor failed".into()))??;
        }
        Ok(())
    }
}
