//! Adapt durable session and external MCP reports to the same cohort statistics.
use super::*;
use crate::ports::storage::{EvalRead, ReadSnapshot};
use crate::protocol::records::{
    EvalInstanceResult, EvalMcpCommandReport, EvalRevisionContext, EvalSuiteSnapshot,
};
use crate::protocol::support::BoundedText;

type RevisionKey = (String, String);
pub(super) type Revisions = BTreeMap<RevisionKey, HashSet<i64>>;
type GroupKey = (Option<String>, bool, Vec<(String, String, i64, String)>);

struct Group {
    measurement: Option<Digest>,
    sources: Vec<EvalRevisionSource>,
    mixed: bool,
    runs: usize,
    counts: Counts,
}

#[derive(Default)]
pub(super) struct MetricArm {
    counts: Counts,
    groups: BTreeMap<GroupKey, Group>,
    pub scores: Vec<Option<f64>>,
    pub run_coverage: Vec<(i64, i64)>,
    pub incompatible_measurement: bool,
}

impl MetricArm {
    pub(super) fn observe(
        &mut self,
        counts: &Counts,
        measurement: Option<&Digest>,
        sources: &[EvalRevisionSource],
        eligible: bool,
    ) {
        add_group(
            self,
            measurement,
            sources,
            sources.is_empty(),
            counts,
            &mut HashSet::new(),
        );
        let mut counts = counts.clone();
        if !eligible {
            mark_unavailable(&mut counts);
        }
        self.scores.push(counts.score());
        self.run_coverage
            .push((counts.total(), counts.passed + counts.failed));
        self.counts.add(&counts);
    }

    pub(super) fn summary(&self) -> ArmMetric {
        let usable_runs = self.scores.iter().flatten().count();
        ArmMetric {
            runs: self.scores.len(),
            usable_runs,
            coverage: self.counts.coverage(),
            revision_groups: self
                .groups
                .values()
                .map(|group| RevisionGroup {
                    measurement: group.measurement.clone(),
                    sources: group.sources.clone(),
                    mixed: group.mixed,
                    runs: group.runs,
                    coverage: group.counts.coverage(),
                })
                .collect(),
            mean_run_pass_rate: (usable_runs > 0)
                .then(|| self.scores.iter().flatten().sum::<f64>() / usable_runs as f64),
        }
    }
}

pub(super) struct Arm {
    pub evidence: CohortEvidence,
    pub metrics: std::collections::HashMap<Id, MetricArm>,
    pub non_comparable: bool,
    pub(super) revisions: Revisions,
}

impl Arm {
    pub(super) fn new(definition: &ComparisonDefinition) -> Self {
        Self {
            evidence: CohortEvidence {
                reports: vec![],
                strata: vec![],
                period: None,
            },
            metrics: definition
                .metrics
                .iter()
                .map(|metric| (metric.check_id.clone(), MetricArm::default()))
                .collect(),
            non_comparable: false,
            revisions: BTreeMap::new(),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Each comparison source carries independent run and grading evidence"
    )]
    fn add(
        &mut self,
        read: &dyn ReadSnapshot,
        source: WorkSource,
        report: Option<Report>,
        prior: Option<Report>,
        definition: &ComparisonDefinition,
        measurement: &Digest,
        subject_revision: &SubjectRevision,
        eligible: bool,
        production: bool,
    ) -> Result<(), StorageError> {
        let comparable = report
            .as_ref()
            .is_none_or(|report| report.measured_under(definition, measurement));
        self.non_comparable |= !comparable;
        let mut running_images = BTreeMap::new();
        let exact = if !production {
            true
        } else if let Some(report) = &report {
            let (exact, missing_identity) = production_attribution(
                read,
                &source,
                report,
                &definition.subject,
                subject_revision,
                &mut self.revisions,
                &mut running_images,
            )?;
            self.non_comparable |= missing_identity;
            exact
        } else {
            false
        };
        self.evidence.reports.push(ReportProvenance {
            running_images,
            source: source.clone(),
            report: report.as_ref().map(|report| report.id.clone()),
            evidence: report.as_ref().map(|report| report.evidence.clone()),
            measurement: report.as_ref().map(|report| report.measurement.clone()),
            measurement_binding: report.as_ref().and_then(|report| report.binding.clone()),
            prior_report: prior.as_ref().map(|prior| prior.id.clone()),
            prior_evidence: prior.as_ref().map(|prior| prior.evidence.clone()),
            prior_measurement: prior.as_ref().map(|prior| prior.measurement.clone()),
            prior_measurement_binding: prior.and_then(|prior| prior.binding),
            native_trial: None,
            transcript: report
                .as_ref()
                .and_then(|report| match (&source, &report.boundary) {
                    (WorkSource::Session { session_id }, Boundary::Session(revision, sequence)) => {
                        Some(TranscriptBoundary {
                            session_id: session_id.clone(),
                            revision: Revision::new(*revision)
                                .expect("validated recorded revision"),
                            sequence: crate::protocol::Counter::new(*sequence)
                                .expect("validated recorded sequence"),
                        })
                    }
                    _ => None,
                }),
        });

        let measurement = report.as_ref().map(|report| &report.measurement);
        let mut by_check = std::collections::HashMap::<&Id, Vec<&EvalInstanceResult>>::new();
        if let Some(report) = &report {
            for instance in &report.instances {
                by_check
                    .entry(&instance.check_id)
                    .or_default()
                    .push(instance);
            }
        }
        for (check, arm) in &mut self.metrics {
            let mut run = Counts::default();
            let mut seen = HashSet::new();
            if let Some(instances) = by_check.get(check) {
                for instance in instances {
                    // The total upper bound protects aggregation even from a corrupt imported
                    // repository containing internally consistent but impossible counts.
                    let maximum = i64::MAX / (MAX_RUNS_PER_ARM as i64 * 500);
                    if instance.coverage.eligible.get() > maximum {
                        return Err(invalid("eval instance count exceeds the comparison bound"));
                    }
                    let native_counts = Counts::from_coverage(&instance.coverage);
                    let (sources, mixed) = match &instance.revision {
                        EvalRevisionContext::Exact { sources, .. } => (sources.0.as_slice(), false),
                        EvalRevisionContext::Mixed { sources, .. } => (sources.0.as_slice(), true),
                    };
                    add_group(
                        arm,
                        measurement,
                        sources,
                        mixed || !exact,
                        &native_counts,
                        &mut seen,
                    );
                    run.add(&native_counts);
                }
            }
            if run.total() == 0 {
                run = Counts::single(EvalOutcome::EvidenceUnavailable, 1);
                add_group(arm, measurement, &[], true, &run, &mut seen);
            } else if !(comparable && eligible && exact) {
                mark_unavailable(&mut run);
            }
            arm.scores.push(run.score());
            arm.run_coverage
                .push((run.total(), run.passed + run.failed));
            arm.counts.add(&run);
        }
        Ok(())
    }
}

fn mark_unavailable(counts: &mut Counts) {
    let graded = counts.passed + counts.failed;
    counts.passed = 0;
    counts.failed = 0;
    counts.add_outcome(EvalOutcome::EvidenceUnavailable, graded);
}

fn add_group(
    arm: &mut MetricArm,
    measurement: Option<&Digest>,
    sources: &[EvalRevisionSource],
    mixed: bool,
    counts: &Counts,
    seen: &mut HashSet<GroupKey>,
) {
    let mut identities: Vec<_> = sources
        .iter()
        .map(|source| {
            (
                source.kind.0.clone(),
                source.source_id.as_str().into(),
                source.revision.get(),
                source.disposition.0.clone(),
            )
        })
        .collect();
    identities.sort_unstable();
    let key = (
        measurement.map(|digest| digest.as_str().to_owned()),
        mixed,
        identities,
    );
    let new_run = seen.insert(key.clone());
    let group = arm.groups.entry(key).or_insert_with(|| Group {
        measurement: measurement.cloned(),
        sources: sources.to_vec(),
        mixed,
        runs: 0,
        counts: Counts::default(),
    });
    group.runs += usize::from(new_run);
    group.counts.add(counts);
}

fn production_attribution(
    read: &dyn ReadSnapshot,
    source: &WorkSource,
    report: &Report,
    subject: &SubjectComparison,
    revision: &SubjectRevision,
    observed: &mut Revisions,
    running_images: &mut BTreeMap<i64, Option<Digest>>,
) -> Result<(bool, bool), StorageError> {
    let WorkSource::Session { session_id } = source else {
        return Ok((false, true));
    };
    let Some(session) = read.sessions().session(session_id)? else {
        return Ok((false, true));
    };
    let mut found = false;
    let mut matched = true;
    let mut missing_identity = false;
    let mut verified = std::collections::HashMap::new();
    for instance in &report.instances {
        let Some(step) = &instance.source else {
            continue;
        };
        let build = matches!(subject.subject.kind, EvalSubjectKind::Build);
        let sources = match &instance.revision {
            EvalRevisionContext::Exact { sources, .. } => &sources.0,
            EvalRevisionContext::Mixed { sources, .. } if build => &sources.0,
            _ => {
                matched = false;
                continue;
            }
        };
        found = true;
        record_revisions(observed, sources);
        let key = (step.sequence.get(), step.entry_id.clone());
        let verified_step = if let Some(verified_step) = verified.get(&key) {
            *verified_step
        } else {
            let entry = super::paired::transcript_step(read.sessions(), step)?;
            let valid = if let Some(entry) = entry.filter(|e| e.session_id == session.id) {
                if build {
                    let image = super::super::attribution::running_image(read, &entry)?;
                    let matched = matches_running_build(subject, revision, image.as_ref());
                    running_images.insert(step.sequence.get(), image);
                    matched
                } else {
                    let (_, material) = super::super::attribution::revision_evidence(
                        read.sessions(),
                        &session,
                        &entry,
                    )?;
                    matches_production_source(read, &session, &material, subject, revision)?
                }
            } else {
                if build {
                    running_images.insert(step.sequence.get(), None);
                }
                false
            };
            verified.insert(key, valid);
            valid
        };
        matched &= verified_step;
        missing_identity |= !verified_step;
    }
    Ok((found && matched, missing_identity || !found))
}

/// The installed application's revision namespace is stable. The binary bytes distinguish
/// builds, even within one display version. Other context sources describe cohort differences.
pub(super) fn matches_running_build(
    subject: &SubjectComparison,
    revision: &SubjectRevision,
    image: Option<&Digest>,
) -> bool {
    matches!(subject.subject.kind, EvalSubjectKind::Build)
        && subject.subject.name.0 == "DevWorks"
        && subject.source_id.as_str() == "devworks-app"
        && revision.revision.get() == 1
        && image == Some(&revision.content)
}

/// Older boundaries predate a new override’s logical ID. Accept only the earlier effective
/// owner identified by this adoption, or the proved absence of this skill in a complete catalog.
pub(super) fn matches_production_source(
    read: &dyn ReadSnapshot,
    session: &crate::ports::storage::StoredSession,
    material: &[crate::services::sessions::transcript::ContextSourceInput],
    subject: &SubjectComparison,
    revision: &SubjectRevision,
) -> Result<bool, StorageError> {
    if matches_material(material, subject, revision) {
        return Ok(true);
    }
    if revision != &subject.baseline
        || !matches!(
            subject.subject.kind,
            EvalSubjectKind::Skill | EvalSubjectKind::Role
        )
    {
        return Ok(false);
    }
    let Some(item) = read.instructions().instruction_item(&subject.source_id)? else {
        return Ok(false);
    };
    if item
        .scope
        .project_id()
        .is_some_and(|p| Some(p) != session.project_id.as_ref())
    {
        return Ok(false);
    }
    let Some(event) = read.evals().current_eval_adoption(&item.id, &item.scope)? else {
        return Ok(false);
    };
    if event.payload["subject"] != serde_json::json!(subject) {
        return Ok(false);
    }
    let evidence = &event.payload["evidence"];
    if let Some(id) = evidence["previousInstruction"]
        .as_str()
        .and_then(|id| Id::new(id).ok())
    {
        let mut prior = subject.clone();
        prior.source_id = id;
        return Ok(matches_material(material, &prior, revision));
    }
    if matches!(subject.subject.kind, EvalSubjectKind::Skill)
        && &super::super::adoption::absent_skill_revision(&item)? == revision
        && evidence
            .get("previousInstruction")
            .is_some_and(|v| v.is_null())
    {
        let mut saw = false;
        for source in material.iter().filter(|s| s.kind == "eval.skill") {
            saw = true;
            if source.source_id.as_str() == "none-eval-skill" {
                continue;
            }
            let Some(owner) = read.instructions().instruction_item(&source.source_id)? else {
                return Ok(false);
            };
            if crate::services::instructions::skill_name_key(&owner.name)
                == crate::services::instructions::skill_name_key(&item.name)
            {
                return Ok(false);
            }
        }
        return Ok(saw);
    }
    Ok(false)
}

pub(super) fn matches_material(
    material: &[crate::services::sessions::transcript::ContextSourceInput],
    subject: &SubjectComparison,
    revision: &SubjectRevision,
) -> bool {
    material.iter().any(|source| {
        subject.is_recorded_kind(&source.kind)
            && source.source_id == subject.source_id
            && source.source_revision == revision.revision.get()
            && (source
                .artifact
                .as_ref()
                .is_some_and(|artifact| artifact.sha256 == revision.content)
                || material.iter().any(|w| {
                    w.source_id == source.source_id
                        && w.source_revision == source.source_revision
                        && w.kind
                            == format!("eval.digest.{}.{}", source.kind, revision.content.as_str())
                }))
    })
}

pub(super) fn record_revisions(observed: &mut Revisions, sources: &[EvalRevisionSource]) {
    for source in sources {
        if source.disposition.0 == "Included" {
            observed
                .entry((source.kind.0.clone(), source.source_id.as_str().into()))
                .or_default()
                .insert(source.revision.get());
        }
    }
}

pub(super) fn revision_changes(
    subject: &SubjectComparison,
    baseline: &Arm,
    candidate: &Arm,
) -> Vec<RecordedRevisionChange> {
    let keys: std::collections::BTreeSet<_> = baseline
        .revisions
        .keys()
        .chain(candidate.revisions.keys())
        .collect();
    keys.into_iter()
        .filter_map(|key @ (kind, source)| {
            let category = kind
                .strip_prefix("eval.digest.")
                .and_then(|s| s.rsplit_once('.'))
                .map(|(category, _)| category)
                .unwrap_or(kind);
            if subject.is_recorded_kind(category) && source == subject.source_id.as_str() {
                return None;
            }
            let baseline_versions = baseline.revisions.get(key);
            let candidate_versions = candidate.revisions.get(key);
            let revisions = |versions: Option<&HashSet<i64>>| {
                let mut versions: Vec<_> = versions.into_iter().flatten().copied().collect();
                versions.sort_unstable();
                versions
                    .into_iter()
                    .map(|version| Revision::new(version).expect("recorded revision"))
                    .collect()
            };
            (baseline_versions != candidate_versions).then(|| RecordedRevisionChange {
                kind: BoundedText(kind.clone()),
                source_id: Id::new(source).expect("recorded id"),
                baseline: revisions(baseline_versions),
                candidate: revisions(candidate_versions),
            })
        })
        .collect()
}

pub(super) struct Trials {
    pub baseline: Arm,
    pub candidate: Arm,
    pub case_ids: Vec<Id>,
    pub mismatch: bool,
}

pub(super) fn collect_trial(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    measurement: &Digest,
    settings: &TrialSettings,
    cases: &[FrozenCase],
    pairs: &[TrialPair],
) -> Result<Trials, StorageError> {
    if pairs.len() > MAX_RUNS_PER_ARM {
        return Err(invalid("too many trial runs"));
    }
    let mut trials = Trials {
        baseline: Arm::new(definition),
        candidate: Arm::new(definition),
        case_ids: vec![],
        mismatch: false,
    };
    let mut seen = HashSet::new();
    let cases: std::collections::HashMap<_, _> =
        cases.iter().map(|case| (&case.id, case)).collect();
    for pair in pairs {
        let case = cases
            .get(&pair.case_id)
            .ok_or_else(|| invalid("trial case was not frozen"))?;
        trials.case_ids.push(pair.case_id.clone());
        for (candidate, arm, run, report) in [
            (
                false,
                &mut trials.baseline,
                &pair.baseline,
                &pair.baseline_report,
            ),
            (
                true,
                &mut trials.candidate,
                &pair.candidate,
                &pair.candidate_report,
            ),
        ] {
            if !seen.insert(&run.transcript.session_id) {
                return Err(invalid("a trial session appears more than once"));
            }
            let source = WorkSource::Session {
                session_id: run.transcript.session_id.clone(),
            };
            let report = report
                .as_ref()
                .map(|id| load(read.evals(), &source, id))
                .transpose()?;
            let measured_boundary = report.as_ref().is_none_or(|report| {
                report.boundary
                    == Boundary::Session(
                        run.transcript.revision.get(),
                        run.transcript.sequence.get(),
                    )
            });
            let matched = measured_boundary
                && run.case_identity.is_some()
                && run.case_identity == case.case_identity
                && run.matches(
                    &definition.subject,
                    candidate,
                    &case.snapshot,
                    Some(&case.fixture),
                    settings,
                )
                && run.recorded_at_boundary(read)?;
            trials.mismatch |= !matched;
            let revision = if candidate {
                &definition.subject.candidate
            } else {
                &definition.subject.baseline
            };
            arm.add(
                read,
                source,
                report,
                None,
                definition,
                measurement,
                revision,
                matched,
                false,
            )?;
            arm.evidence
                .reports
                .last_mut()
                .expect("just appended")
                .transcript = Some(run.transcript.clone());
        }
    }
    Ok(trials)
}

pub(super) fn collect_production(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    measurement: &Digest,
    cohort: &ProductionCohort,
    candidate: bool,
    seen: &mut HashSet<WorkSource>,
) -> Result<Arm, StorageError> {
    if cohort.runs.len() > MAX_RUNS_PER_ARM || cohort.from_ms.get() >= cohort.until_ms.get() {
        return Err(invalid("invalid production cohort bounds"));
    }
    let mut arm = Arm::new(definition);
    arm.evidence.period = Some((cohort.from_ms.clone(), cohort.until_ms.clone()));
    let mut strata = BTreeMap::new();
    for run in &cohort.runs {
        if !seen.insert(run.source.clone()) {
            return Err(invalid("production cohorts reuse a source"));
        }
        let (project, at_ms) = source_details(read, &run.source)?;
        if !(cohort.from_ms.get()..cohort.until_ms.get()).contains(&at_ms) {
            return Err(invalid(
                "production source falls outside the declared cohort period",
            ));
        }
        let stratum = &run.stratum;
        for label in [
            &stratum.task_kind,
            &stratum.task_size,
            &stratum.model,
            &stratum.routing,
        ] {
            label.check().map_err(StorageError::InvalidRecord)?;
        }
        let key = (
            project
                .as_ref()
                .map(|project| project.0.as_str().to_owned()),
            stratum.task_kind.0.clone(),
            stratum.task_size.0.clone(),
            stratum.model.0.clone(),
            stratum.routing.0.clone(),
        );
        let count = strata.entry(key).or_insert_with(|| CohortStratumCount {
            project,
            stratum: stratum.clone(),
            runs: 0,
        });
        count.runs += 1;
        let load_report = |report: &Option<RecordedGrade>| {
            report
                .as_ref()
                .map(|id| load(read.evals(), &run.source, id))
                .transpose()
        };
        let report = load_report(&run.report)?;
        let prior = load_report(&run.prior_report)?;
        let retained = prior.as_ref().is_none_or(|prior| {
            report.as_ref().is_some_and(|new| {
                new.id != prior.id
                    && new.boundary == prior.boundary
                    && new.evidence == prior.evidence
            })
        });
        arm.non_comparable |= !retained;
        let eligible = retained && report.as_ref().is_none_or(|report| report.finalized);
        let revision = if candidate {
            &definition.subject.candidate
        } else {
            &definition.subject.baseline
        };
        arm.add(
            read,
            run.source.clone(),
            report,
            prior,
            definition,
            measurement,
            revision,
            eligible,
            true,
        )?;
    }
    arm.evidence.strata = strata.into_values().collect();
    Ok(arm)
}

fn source_details(
    read: &dyn ReadSnapshot,
    source: &WorkSource,
) -> Result<(Option<ProjectId>, i64), StorageError> {
    match source {
        WorkSource::Session { session_id } => read
            .sessions()
            .session(session_id)?
            .map(|session| (session.project_id, session.created_at_ms)),
        WorkSource::NativeTrial { .. } => {
            return Err(invalid("native trials are not production records"));
        }
        WorkSource::McpCommand {
            project_id,
            command_id,
        } => read
            .evals()
            .mcp_command_event(project_id, command_id)?
            .map(|event| (Some(project_id.clone()), event.created_at_ms)),
    }
    .ok_or_else(|| invalid("unknown production evidence source"))
}

#[derive(PartialEq, Eq)]
enum Boundary {
    Session(i64, i64),
    McpCommand(i64),
}

struct Report {
    id: Id,
    binding: Option<Digest>,
    evidence: Digest,
    measurement: Digest,
    suite: EvalSuiteSnapshot,
    instances: Vec<EvalInstanceResult>,
    boundary: Boundary,
    finalized: bool,
}

impl Report {
    fn measured_under(&self, definition: &ComparisonDefinition, binding: &Digest) -> bool {
        let measurement = &definition.measurement;
        let expected = match self.boundary {
            Boundary::Session(..) => Some(&measurement.session_evaluator),
            Boundary::McpCommand(..) => measurement.mcp_evaluator.as_ref(),
        };
        self.binding.as_ref() == Some(binding)
            && expected == Some(&self.measurement)
            && measurement.suite_id == self.suite.id
            && measurement.suite_revision == self.suite.revision
            && self.suite.checks.0.iter().all(|check| {
                definition.metrics.iter().any(|metric| {
                    check.id == metric.check_id
                        && matches!(metric.source, MetricSource::RecordedCheck)
                })
            })
            && definition
                .metrics
                .iter()
                .filter(|metric| matches!(metric.source, MetricSource::RecordedCheck))
                .count()
                == self.suite.checks.0.len()
    }
}

fn load(
    read: &dyn EvalRead,
    source: &WorkSource,
    grade: &RecordedGrade,
) -> Result<Report, StorageError> {
    let id = &grade.report_id;
    match source {
        WorkSource::Session { session_id } => {
            let mut row = read
                .eval_run(id)?
                .ok_or_else(|| invalid("unknown recorded eval report"))?;
            let binding = super::super::take_grading_receipt(&mut row.report)?;
            let report = super::super::stored_report(row.report)?;
            if &report.id != id
                || row.session_id != *session_id
                || report.session_id != *session_id
                || row.suite_id != report.suite.id
                || row.suite_revision != report.suite.revision.get()
                || row.session_revision != report.session_revision.get()
                || row.session_sequence != report.session_sequence.get()
                || row.measurement_digest != report.measurement_digest.as_str()
                || report.runs.0.len() != 1
                || report.runs.0[0].session_id != *session_id
            {
                return Err(invalid(
                    "recorded eval report does not attest the selected session",
                ));
            }
            Ok(Report {
                id: report.id,
                binding: binding.clone(),
                evidence: report.evidence_digest,
                measurement: report.measurement_digest,
                suite: report.suite,
                instances: report
                    .runs
                    .0
                    .into_iter()
                    .flat_map(|run| run.instances.0)
                    .collect(),
                boundary: Boundary::Session(row.session_revision, row.session_sequence),
                finalized: binding.is_some(),
            })
        }
        WorkSource::NativeTrial { .. } => {
            Err(invalid("native trials are not recorded session reports"))
        }
        WorkSource::McpCommand {
            project_id,
            command_id,
        } => {
            let mut row = read
                .mcp_eval_run(id)?
                .ok_or_else(|| invalid("unknown recorded MCP eval report"))?;
            let binding = super::super::take_grading_receipt(&mut row.report)?;
            let report: EvalMcpCommandReport = serde_json::from_value(row.report)
                .map_err(|_| invalid("stored MCP eval report"))?;
            report.check().map_err(StorageError::InvalidRecord)?;
            if &report.id != id
                || row.project_id != *project_id
                || row.command_id != *command_id
                || report.source.project_id != *project_id
                || report.source.command_id != *command_id
                || row.source_sequence != report.source.sequence.get()
                || row.measurement_digest != report.measurement_digest.as_str()
                || row.evidence_digest != report.evidence_digest.as_str()
            {
                return Err(invalid(
                    "recorded MCP eval report does not attest the selected command",
                ));
            }
            Ok(Report {
                id: report.id,
                binding: binding.clone(),
                evidence: report.evidence_digest,
                measurement: report.measurement_digest,
                suite: report.suite,
                instances: report.run.instances.0,
                boundary: Boundary::McpCommand(row.source_sequence),
                finalized: row.source_final,
            })
        }
    }
}
