//! Automatic recorded grading over host-authorized immutable suites. The durable session and
//! activation state is the queue: boot and periodic keyset sweeps repair lost wakeups. No
//! provider or inference port is available here. Suite selection/activation belongs to DW-72.
pub mod rubric;
use crate::store;
use crate::workers::Ticker;
use devworks_core::locks::RwLockExt;
use devworks_core::ports::storage::{
    ApplicationStore, SessionPosition, SessionScope, StorageError,
};
use devworks_core::protocol::records::EvalSuiteSnapshot;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::evals::{
    EvalService,
    skill_delivery::{SkillDeliveryPeriod, SkillDeliveryReport, SkillDeliveryScope},
};
use devworks_core::services::evals::comparison::{
    self, ComparisonCohorts, ComparisonDefinition, ComparisonEvidence, ContrastClaim,
    NativeTrialRunRef, NativeTrialStepRef, PairedContrast, PairedContrastDefinition,
    RubricSelection, TrialRun,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;

const PAGE: u16 = 64;

enum Target {
    Session(Id),
    McpCommand(ProjectId, Id),
}

/// Latest completed background catch-up pass, including an observable storage failure.
#[derive(Clone, Debug)]
pub struct EvalPass {
    /// Successful session/suite observations, including reports already recorded unchanged.
    pub result: Result<usize, StorageError>,
}

/// One owned grading loop. Memory and each read are bounded by a page; a sweep follows its
/// keyset through the whole durable population so older sessions cannot starve behind the head.
/// There is one grade in flight, and shutdown fences and drains it before returning.
pub struct EvalSupervisor {
    store: Arc<dyn ApplicationStore>,
    service: Arc<EvalService>,
    suites: Vec<EvalSuiteSnapshot>,
    ticker: Ticker,
    ticking: tokio::sync::Mutex<()>,
    status: watch::Sender<Option<EvalPass>>,
}
impl EvalSupervisor {
    /// The host MUST supply only already authorized immutable suites. An empty set disables
    /// automatic grading and performs no session or assignment scans.
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        service: Arc<EvalService>,
        suites: Vec<EvalSuiteSnapshot>,
    ) -> Arc<Self> {
        let (status, _) = watch::channel(None);
        Arc::new(Self {
            store,
            service,
            suites,
            ticker: Ticker::new(),
            ticking: tokio::sync::Mutex::new(()),
            status,
        })
    }
    /// Native host entry point for a retrospective skill and context report.
    pub async fn skill_delivery_report(
        &self,
        scope: SkillDeliveryScope,
        period: SkillDeliveryPeriod,
        options: devworks_core::ports::storage::ReadOptions,
    ) -> Result<SkillDeliveryReport, StorageError> {
        let store = self.store.clone();
        let service = self.service.clone();
        tokio::task::spawn_blocking(move || {
            service.skill_delivery_report(store.as_ref(), &scope, period, &options)
        })
        .await
        .map_err(|_| {
            StorageError::unavailable(
                devworks_core::ports::storage::Unavailable::HandlerPanicked,
                "skill delivery report task failed",
            )
        })?
    }

    /// Read recorded cohorts through the same coherent store used for grading.
    /// Cohort membership and trial receipts are supplied by trusted runtime callers.
    pub async fn compare_recorded(
        &self,
        definition: ComparisonDefinition,
        cohorts: ComparisonCohorts,
    ) -> Result<ComparisonEvidence, StorageError> {
        store::read(&self.store, move |snapshot| {
            comparison::compare_recorded(snapshot, definition, &cohorts)
        })
        .await
    }

    /// Compare recorded cohorts with calibrated model verdicts that belong to the exact run.
    pub async fn compare_with_rubrics(
        &self,
        definition: ComparisonDefinition,
        cohorts: ComparisonCohorts,
        rubrics: Vec<RubricSelection>,
    ) -> Result<ComparisonEvidence, StorageError> {
        store::read(&self.store, move |snapshot| {
            comparison::compare_with_rubrics(snapshot, definition, &cohorts, &rubrics)
        })
        .await
    }

    /// Read claim links and receipts directly from the native trial runner's durable evidence.
    pub async fn paired_trial_contrast(
        &self,
        project: ProjectId,
        definition: PairedContrastDefinition,
        baseline: Vec<Id>,
        candidate: Vec<Id>,
        claims: Vec<ContrastClaim<NativeTrialStepRef>>,
    ) -> Result<PairedContrast<NativeTrialStepRef, NativeTrialRunRef>, StorageError> {
        store::read(&self.store, move |snapshot| {
            comparison::paired_trial_contrast(
                snapshot, &project, definition, &baseline, &candidate, &claims,
            )
        })
        .await
    }

    /// Resolve both arms' claim links against the exact frozen trial transcript boundaries.
    pub async fn paired_contrast(
        &self,
        definition: PairedContrastDefinition,
        baseline: Vec<TrialRun>,
        candidate: Vec<TrialRun>,
        claims: Vec<ContrastClaim>,
    ) -> Result<PairedContrast, StorageError> {
        store::read(&self.store, move |snapshot| {
            comparison::paired_contrast(snapshot, definition, &baseline, &candidate, &claims)
        })
        .await
    }

    pub fn watch(&self) -> watch::Receiver<Option<EvalPass>> {
        self.status.subscribe()
    }
    pub fn notify(&self) {
        self.ticker.notify();
    }
    pub fn stop(&self) {
        self.ticker.stop();
    }

    /// Stops admission and synchronously drains the one local grading transaction. Blocking
    /// jobs cannot be cancelled by dropping a Tokio handle, so the write fence is mandatory:
    /// after it closes no orphaned blocking job can persist a report.
    pub async fn drain(&self) {
        self.stop();
        self.ticker.drain().await;
    }
    /// Drop's synchronous equivalent, also fencing jobs that have not begun yet.
    pub(crate) fn close(&self) {
        self.stop();
        self.ticker.close();
    }
    pub async fn run(self: Arc<Self>, every: Duration) {
        self.ticker
            .run(every, || async {
                let result = self.tick().await;
                self.status.send_replace(Some(EvalPass { result }));
            })
            .await;
    }
    /// A complete catch-up sweep, serialized with the background loop. Failed sessions do not
    /// starve later ones: the first error is returned after the rest of the sweep is attempted.
    pub async fn tick(&self) -> Result<usize, StorageError> {
        let _one = self.ticking.lock().await;
        if self.suites.is_empty() || self.ticker.is_stopped() {
            return Ok(0);
        }
        let mut after = None;
        let mut graded = 0;
        let mut failure = None;
        loop {
            if self.ticker.is_stopped() {
                break;
            }
            let cursor = after.clone();
            let page = store::read(&self.store, move |s| {
                s.sessions()
                    .sessions(&SessionScope::All, None, cursor.as_ref(), PAGE)
            })
            .await?;
            let more = page.len() == usize::from(PAGE);
            after = page.last().map(|s| SessionPosition {
                created_at_ms: s.created_at_ms,
                id: s.id.clone(),
            });
            for session in page {
                if self.ticker.is_stopped() {
                    break;
                }
                let candidate = session.clone();
                if !store::read(&self.store, move |s| {
                    devworks_core::services::evals::automatic::automatically_eligible(
                        s.runs(),
                        &candidate,
                    )
                })
                .await?
                {
                    continue;
                }
                for suite in &self.suites {
                    if self.ticker.is_stopped() {
                        break;
                    }
                    let result = self
                        .grade_one(Target::Session(session.id.clone()), suite)
                        .await;
                    match result {
                        Ok(true) => graded += 1,
                        Ok(false) => {}
                        Err(StorageError::Cancelled) if self.ticker.is_stopped() => {}
                        Err(StorageError::InvalidRecord(reason))
                            if reason == "eval session is no longer terminal"
                                || reason == "automatic grading stopped" => {}
                        Err(e) => {
                            if failure.is_none() {
                                failure = Some(e);
                            }
                        }
                    }
                }
            }
            if !more {
                break;
            }
            tokio::task::yield_now().await;
        }
        self.grade_mcp_commands(&mut graded, &mut failure).await;
        match failure {
            Some(e) => Err(e),
            None => Ok(graded),
        }
    }

    async fn grade_one(
        &self,
        target: Target,
        suite: &EvalSuiteSnapshot,
    ) -> Result<bool, StorageError> {
        let (store, service, suite, fence, stopping) = (
            self.store.clone(),
            self.service.clone(),
            suite.clone(),
            self.ticker.fence(),
            self.ticker.flag(),
        );
        tokio::task::spawn_blocking(move || {
            let closed = fence.read_locked();
            let stopped = || stopping.load(Ordering::SeqCst);
            if *closed || stopped() {
                return Ok(false);
            }
            match target {
                Target::Session(session) => service
                    .grade_automatically_cancellable(&*store, &session, &suite, &stopped)
                    .map(|_| true),
                Target::McpCommand(project, command) => {
                    service.grade_mcp_automatically(&*store, &project, &command, &suite, &stopped)
                }
            }
        })
        .await
        .map_err(|_| StorageError::InvalidRecord("automatic grading task panicked".into()))?
    }

    async fn grade_mcp_commands(&self, graded: &mut usize, failure: &mut Option<StorageError>) {
        if self.ticker.is_stopped() || self.suites.is_empty() {
            return;
        }
        let through = match store::read(&self.store, |s| Ok(s.stamp().committed_sequence)).await {
            Ok(through) => through,
            Err(error) => {
                failure.get_or_insert(error);
                return;
            }
        };
        for suite in &self.suites {
            let measurement = match EvalService::mcp_measurement_digest(suite) {
                Ok(digest) => digest,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };
            let mut after = 0;
            while !self.ticker.is_stopped() {
                let digest = measurement.clone();
                let page = match store::read(&self.store, move |s| {
                    s.evals().mcp_command_events(after, through, &digest, PAGE)
                })
                .await
                {
                    Ok(page) => page,
                    Err(error) => {
                        failure.get_or_insert(error);
                        return;
                    }
                };
                let more = page.len() == usize::from(PAGE);
                for event in page {
                    if self.ticker.is_stopped() {
                        return;
                    }
                    after = event.sequence;
                    let (Some(project), Ok(command)) =
                        (event.project_id, Id::new(event.aggregate_id))
                    else {
                        failure.get_or_insert_with(|| {
                            StorageError::InvalidRecord("invalid MCP grading candidate".into())
                        });
                        continue;
                    };
                    match self
                        .grade_one(Target::McpCommand(project, command), suite)
                        .await
                    {
                        Ok(true) => *graded += 1,
                        Ok(false) | Err(StorageError::RevisionConflict(_)) => {}
                        Err(StorageError::Cancelled) if self.ticker.is_stopped() => return,
                        Err(error) => {
                            failure.get_or_insert(error);
                        }
                    }
                }
                if !more {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
    }
}
