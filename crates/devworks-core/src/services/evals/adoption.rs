//! Bind a proposal or adoption to the effective baseline, candidate and measurement.
//! The result publisher accepts evidence produced by the comparison owner only.
pub(crate) mod instructions;
pub mod knowledge;
mod managed;
pub mod optimization;
pub mod routing;
pub mod settings;
use super::comparison::{ComparisonDesign, ComparisonEvidence, PairedContrast, SubjectRevision};
use crate::fingerprint::canonical_digest_or_text as digest;
use crate::ports::{IdKind, storage::*};
use crate::protocol::{ActorId, EventId, Id, Revision, provider::Digest, records::EvalSubjectRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Change {
    pub subject: EvalSubjectRef,
    pub source_id: Id,
    pub baseline: Option<SubjectRevision>,
    pub candidate: SubjectRevision,
}
/// Immutable baseline identity for a skill name with no effective instruction material.
pub fn absent_skill_revision(
    item: &StoredInstructionItem,
) -> Result<SubjectRevision, StorageError> {
    instructions::absent_skill(item)
}

/// Identity recorded by production when this skill is disabled with no replacement in effect.
pub fn disabled_skill_revision(
    item: &StoredInstructionItem,
) -> Result<SubjectRevision, StorageError> {
    revision(
        item.version,
        &digest(&json!({"enabled":false,"item":item.id})),
    )
}

pub fn revision(number: i64, content: &str) -> Result<SubjectRevision, StorageError> {
    Ok(SubjectRevision {
        revision: Revision::new(number).map_err(|e| StorageError::InvalidRecord(e.into()))?,
        content: Digest::try_from(content.to_owned())
            .map_err(|e| StorageError::InvalidRecord(e.into()))?,
    })
}

pub(crate) enum Reader<'a> {
    Snapshot(&'a dyn ReadSnapshot),
    Write(&'a mut dyn WriteTransaction),
}
#[derive(Clone, Copy)]
pub(crate) struct ManagedReview<'a> {
    pub viewer: &'a crate::context::InvocationContext,
    pub proposal: &'a Id,
    pub artifacts: Option<&'a crate::services::artifacts::ArtifactService>,
}
impl Reader<'_> {
    pub(super) fn running_image(&self) -> Option<Digest> {
        match self {
            Self::Snapshot(s) => s.running_image(),
            Self::Write(t) => t.running_image(),
        }
    }
    fn price_revision(&mut self) -> Result<i64, StorageError> {
        match self {
            Self::Snapshot(s) => s.usage().price_revision(),
            Self::Write(t) => t.usage().price_revision(),
        }
    }
    fn artifacts(&mut self) -> &dyn ArtifactRead {
        match self {
            Self::Snapshot(s) => s.artifacts(),
            Self::Write(t) => t.artifacts(),
        }
    }
    fn assignment_source(
        &mut self,
        owner: &crate::context::InvocationContext,
        assignment: &crate::protocol::AssignmentId,
        artifacts: Option<&crate::services::artifacts::ArtifactService>,
    ) -> Result<Option<Digest>, StorageError> {
        use super::managed_profile::assignment::{FrozenAssignment, IndependentReview};
        let captured = match self {
            Self::Snapshot(s) => FrozenAssignment::capture(*s, owner, assignment),
            Self::Write(t) => FrozenAssignment::capture_in(*t, owner, assignment),
        };
        match captured {
            Ok(source) => {
                if let Some(files) = artifacts {
                    let review: Box<dyn Iterator<Item = &_>> = match &source.independent_review {
                        Some(IndependentReview::Plan { draft, .. }) => {
                            Box::new(std::iter::once(&draft.content))
                        }
                        Some(IndependentReview::Code(code)) => Box::new(
                            code.input
                                .source_artifacts
                                .iter()
                                .map(|file| &file.reference),
                        ),
                        None => Box::new(std::iter::empty()),
                    };
                    let stored = self.artifacts();
                    for reference in source
                        .redirects
                        .iter()
                        .flat_map(|r| &r.attachments)
                        .chain(
                            source
                                .ancestors
                                .iter()
                                .filter_map(|a| a.checkpoint.as_ref().map(|c| &c.record.content)),
                        )
                        .chain(review)
                    {
                        if !files.exact_bytes_available(stored, reference)? {
                            return Ok(None);
                        }
                    }
                }
                source.digest().map(Some)
            }
            Err(
                StorageError::ScopeDenied
                | StorageError::ViewUnavailable
                | StorageError::NotFound { .. },
            ) => Ok(None),
            Err(error) => Err(error),
        }
    }
    pub(crate) fn instructions(&mut self) -> &dyn InstructionRead {
        match self {
            Self::Snapshot(s) => s.instructions(),
            Self::Write(t) => t.instructions(),
        }
    }
    pub(super) fn packages(&mut self) -> &dyn PackageRegistryRead {
        match self {
            Self::Snapshot(s) => s.packages(),
            Self::Write(t) => t.packages(),
        }
    }
    fn routing_environment(&mut self) -> Result<String, StorageError> {
        match self {
            Self::Snapshot(s) => {
                crate::services::router::trial_environment(s.router(), s.stamp().now_ms)
            }
            Self::Write(t) => {
                let now = t.now_ms();
                crate::services::router::trial_environment(t.router(), now)
            }
        }
    }
    pub(crate) fn config(&mut self) -> &dyn ConfigurationRead {
        match self {
            Self::Snapshot(s) => s.configuration(),
            Self::Write(t) => t.configuration(),
        }
    }
}

pub(crate) fn proposal_review(
    read: &mut Reader<'_>,
    p: &StoredApproval,
) -> Result<Option<Value>, StorageError> {
    if p.operation_kind == crate::services::dreaming::proposals::PROPOSAL_OPERATION {
        crate::services::dreaming::proposals::draft_review(read, p)
    } else {
        instructions::approved_review(read, p)
    }
}

fn namespace(change: &Change, suite: Option<&Id>) -> String {
    format!("eval.proposal.{}", digest(&json!([change, suite])))
}
fn managed_namespace(change: &Change, suite: &Id, proposal: &Id, binding: &Digest) -> String {
    format!(
        "eval.proposal.{}",
        digest(&json!([change, suite, proposal, binding]))
    )
}

// Only public active measurement revisions can contribute to approval. A draft or a
// project-confined grade must never become readable through a workspace proposal.
pub fn applicable_suites(
    read: &dyn ReadSnapshot,
    scope: &ConfigScope,
    subject: &EvalSubjectRef,
) -> Result<Vec<(StoredInstructionItem, StoredInstructionRevision)>, StorageError> {
    applicable(&mut Reader::Snapshot(read), scope, subject)
}

pub(super) fn applicable(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    subject: &EvalSubjectRef,
) -> Result<Vec<(StoredInstructionItem, StoredInstructionRevision)>, StorageError> {
    active_suites(read, scope, Some(subject))
}

pub(super) fn active_suites(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    subject: Option<&EvalSubjectRef>,
) -> Result<Vec<(StoredInstructionItem, StoredInstructionRevision)>, StorageError> {
    let mut scopes = vec![ConfigScope::Workspace];
    if let Some(project) = scope.project_id() {
        scopes.push(ConfigScope::Project(project.clone()));
    }
    if matches!(scope, ConfigScope::Repository { .. }) {
        scopes.push(scope.clone());
    }
    let filter = InstructionFilter {
        kind: Some(InstructionKind::Suite),
        scopes,
        name: None,
    };
    let mut after = None;
    let mut found = Vec::new();
    loop {
        let page = read
            .instructions()
            .instruction_items(&filter, after.as_ref(), MAX_PAGE)?;
        let done = page.len() < MAX_PAGE as usize;
        after = page.last().map(|r| r.id.clone());
        for item in page {
            if !item.present || !item.enabled || item.confined_project.is_some() {
                continue;
            }
            let Some(active) = item.active_revision else {
                continue;
            };
            let rev = read
                .instructions()
                .instruction_revision(&item.id, active)?
                .ok_or_else(|| {
                    StorageError::InvalidRecord("missing active suite revision".into())
                })?;
            if rev.state != InstructionRevisionState::Approved || rev.confined_project.is_some() {
                continue;
            }
            if item.origin == InstructionOrigin::Package
                && !crate::services::instructions::package_suites::active_for_scope(
                    read.packages(),
                    scope,
                    &rev,
                )?
            {
                continue;
            }
            let parsed = crate::services::instructions::suite::parsed_of(&rev)?;
            if subject
                .is_none_or(|subject| parsed.measures.iter().any(|s| json!(s) == json!(subject)))
            {
                found.push((item, rev));
            }
        }
        if done {
            break;
        }
    }
    Ok(found)
}

fn measured_setting(key: &str) -> bool {
    ["routing.", "roles.", "evals.", "usage.", "providers."]
        .iter()
        .any(|prefix| key.starts_with(prefix))
}

pub(crate) fn settings_changed(
    tx: &mut dyn WriteTransaction,
    scope: &ConfigScope,
    plan: &crate::settings::model::Plan,
    revision: i64,
) -> Result<(), StorageError> {
    if plan.changed.iter().any(|d| measured_setting(d.key)) {
        save(
            tx,
            scope,
            "eval.measurement.settings",
            json!({"settingsRevision":revision}),
        )?;
    }
    Ok(())
}

fn settings_digest(
    read: &dyn ConfigurationRead,
    scope: &ConfigScope,
) -> Result<String, StorageError> {
    let layers = crate::settings::model::current_chain(read, scope)?;
    let mut inputs = Vec::new();
    for layer in layers {
        let values = layer
            .values
            .into_iter()
            .filter(|(key, _)| measured_setting(key))
            .collect::<std::collections::BTreeMap<_, _>>();
        inputs.push((
            layer.scope.key(),
            values,
            read.current(&layer.scope, "eval.measurement.settings")?
                .map(|r| r.revision),
        ));
    }
    Ok(digest(&json!([
        inputs,
        read.current(&ConfigScope::Workspace, "eval.routing.inputs")?
            .map(|r| r.revision)
    ])))
}
/// Fingerprint taken before scheduling trial work. Publishing after a dependency changes
/// cannot attach old evidence to the new proposal.
pub fn preparation(
    read: &dyn ReadSnapshot,
    scope: &ConfigScope,
    change: &Change,
) -> Result<String, StorageError> {
    preparation_in(&mut Reader::Snapshot(read), scope, change)
}
pub(crate) fn preparation_in(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
) -> Result<String, StorageError> {
    let suites = applicable(read, scope, &change.subject)?;
    fingerprint(read, scope, change, &suites, None)
}

fn application(change: &Change) -> bool {
    matches!(
        change.subject.kind,
        crate::protocol::records::EvalSubjectKind::Build
    ) && change.subject.name.0 == "DevWorks"
        && change.source_id.as_str() == "devworks-app"
}
fn staged_build(
    read: &mut Reader<'_>,
    change: &Change,
) -> Result<Option<super::trial::StagedBuild>, StorageError> {
    if !application(change) {
        return Ok(None);
    }
    let current = match read {
        Reader::Snapshot(s) => s.updates()?.update_state()?,
        Reader::Write(tx) => tx.updates()?.update_state()?,
    };
    Ok(current
        .update
        .filter(|u| u.record.signature_verified && u.record.digest == change.candidate.content)
        .and_then(|u| super::trial::StagedBuild::from_stage(&u.stage))
        .filter(|b| b.executable == change.candidate.content))
}

fn fingerprint(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
    suites: &[(StoredInstructionItem, StoredInstructionRevision)],
    selected_stage: Option<&super::trial::StagedBuild>,
) -> Result<String, StorageError> {
    let skill_state = if matches!(
        change.subject.kind,
        crate::protocol::records::EvalSubjectKind::Skill
    ) {
        match read.instructions().instruction_item(&change.source_id)? {
            Some(item) => Some((
                item.enabled,
                item.present,
                instructions::effective_skill(read.instructions(), &item)?.map(|(id, _)| id),
            )),
            None => None,
        }
    } else {
        None
    };
    let preparation = digest(&json!([
        "eval-adoption-v2",
        scope.key(),
        change,
        skill_state,
        settings_digest(read.config(), scope)?,
        read.routing_environment()?,
        suites
            .iter()
            .map(|(i, r)| (&i.id, i.active_revision, &r.content_digest))
            .collect::<Vec<_>>()
    ]));
    if super::managed_profile::measures_managed_auto(&change.subject) {
        return Ok(digest(&json!([
            "eval-adoption-managed-auto-v2",
            preparation,
            read.running_image(),
            read.price_revision()?
        ])));
    }
    if application(change) {
        let staged = match selected_stage {
            Some(stage) => Some(stage.clone()),
            None => staged_build(read, change)?,
        };
        return Ok(digest(&json!([
            "staged-build-preparation-v1",
            preparation,
            staged
        ])));
    }
    Ok(preparation)
}

fn authorize_publication(
    tx: &mut dyn WriteTransaction,
    owner: &crate::context::InvocationContext,
    scope: &ConfigScope,
) -> Result<(), StorageError> {
    if owner.root_id().is_some() {
        return Err(StorageError::ScopeDenied);
    }
    super::authorize_regrade(tx, owner, scope.project_id())
}
fn save(
    tx: &mut dyn WriteTransaction,
    scope: &ConfigScope,
    key: &str,
    body: Value,
) -> Result<(), StorageError> {
    let old = tx.configuration().current(scope, key)?;
    if old.as_ref().is_some_and(|r| r.body == body) {
        return Ok(());
    }
    tx.configuration()
        .append_revision(scope, key, old.map_or(1, |r| r.revision), 1, body)?;
    Ok(())
}

/// Trusted, transaction-owned ingress after both arms have produced a DW-75 comparison.
/// Production cohorts describe observed work, and cannot justify a prospective approval.
pub fn attach_comparison(
    tx: &mut dyn WriteTransaction,
    owner: &crate::context::InvocationContext,
    scope: &ConfigScope,
    change: &Change,
    prepared: &str,
    trial_project: &crate::protocol::ProjectId,
    evidence: &ComparisonEvidence,
) -> Result<(), StorageError> {
    authorize_publication(tx, owner, scope)?;
    if scope.project_id().is_some_and(|p| p != trial_project) {
        return Err(StorageError::ScopeDenied);
    }
    super::authorize_regrade(tx, owner, Some(trial_project))?;
    let definition = evidence.definition();
    if !matches!(definition.design, ComparisonDesign::MatchedTrials { .. })
        || json!(definition.subject) != json!(change)
        || preparation_in(&mut Reader::Write(tx), scope, change)? != prepared
    {
        return Err(StorageError::InvalidRecord(
            "proposal comparison binding changed".into(),
        ));
    }
    let suites = applicable(&mut Reader::Write(tx), scope, &change.subject)?;
    let measured = suites.iter().find(|(i, r)| {
        i.id == definition.measurement.suite_id
            && r.revision == definition.measurement.suite_revision.get()
            && r.content_digest == definition.measurement.suite_content.as_str()
    });
    let Some((item, revision)) = measured else {
        return Err(StorageError::InvalidRecord(
            "proposal suite is no longer active".into(),
        ));
    };
    let selected = staged_build(&mut Reader::Write(tx), change)?;
    let owner_verified=evidence.baseline().reports.iter().chain(&evidence.candidate().reports).all(|report| {
        let Some(native)=report.native_trial.as_ref() else{return false;};
        let Some(subject)=native.verified_subject.as_ref() else{return false;};
        matches!(&report.source,super::comparison::WorkSource::NativeTrial{project_id,..} if project_id==trial_project)
            && native.proposal_preparation.as_deref()==Some(prepared) && json!(subject)==json!(change.subject)
            && (!application(change) || selected.is_some() && native.build.as_ref().and_then(|b|b.staged_release.as_ref())==selected.as_ref())
    });
    let skill_access = if matches!(
        change.subject.kind,
        crate::protocol::records::EvalSubjectKind::Skill
    ) {
        use super::trial::TrialSkillEvidence;
        let item = tx
            .instructions()
            .instruction_item(&change.source_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let expected_baseline = match instructions::effective_skill(tx.instructions(), &item)? {
            Some((instruction_id, _)) => TrialSkillEvidence::Read { instruction_id },
            None => TrialSkillEvidence::Absent,
        };
        let expected_candidate = TrialSkillEvidence::Read {
            instruction_id: item.id.clone(),
        };
        item.enabled
            && evidence.baseline().reports.iter().all(|report| {
                report
                    .native_trial
                    .as_ref()
                    .and_then(|native| native.skill_evidence.as_ref())
                    == Some(&expected_baseline)
            })
            && evidence.candidate().reports.iter().all(|report| {
                report
                    .native_trial
                    .as_ref()
                    .and_then(|native| native.skill_evidence.as_ref())
                    == Some(&expected_candidate)
            })
    } else {
        true
    };
    let mut eligible = owner_verified
        && skill_access
        && measurement_matches(trial_project, item, revision, evidence)?;
    let managed = if super::managed_profile::measures_managed_auto(&change.subject) {
        let proof = if eligible {
            managed::Proof::from_comparison(tx, owner, evidence)?
        } else {
            None
        };
        eligible &= proof.is_some();
        proof
    } else {
        None
    };
    let label = if eligible {
        evidence.label_for(definition)?
    } else {
        super::comparison::EvidenceLabel::Unvalidated
    };
    let ComparisonDesign::MatchedTrials { settings, cases } = &definition.design else {
        return Err(StorageError::ScopeDenied);
    };
    let metrics=evidence.metrics().iter().map(|metric|json!({
        "metric": metric.definition.check_id,
        "method": metric.definition.method,
        "uncertainty": metric.definition.uncertainty,
        "confidence": metric.definition.confidence,
        "minimumSample": metric.definition.minimum_sample,
        "minimumCoverage": metric.definition.minimum_coverage,
        "baselineRuns": metric.baseline.runs,
        "candidateRuns": metric.candidate.runs,
        "baselineCoverage": metric.baseline.coverage,
        "candidateCoverage": metric.candidate.coverage,
        "baselineRate": metric.baseline.mean_run_pass_rate,
        "candidateRate": metric.candidate.mean_run_pass_rate,
        "estimate": metric.estimate,
        "label": if eligible {metric.label} else {super::comparison::EvidenceLabel::Unvalidated},
        "limitations":metric.limitations
    })).collect::<Vec<_>>();
    let mut body = json!({"preparation":prepared,
        "binding":definition.binding()?,"evidenceDigest":evidence.evidence_digest(),"measurement": definition.measurement,
        "targetMetric":definition.target_metric,"settings":settings,"caseBinding":digest(&json!(cases)),"metrics":metrics,"label":label});
    let namespace = if let Some(proof) = managed {
        let key = managed_namespace(change, &item.id, proof.proposal(), proof.proposal_binding());
        body["managedTrialProvenance"] = proof.displayed_provenance();
        body["managedProof"] = json!(proof);
        key
    } else {
        namespace(change, Some(&item.id))
    };
    save(tx, scope, &namespace, body)
}

fn measurement_matches(
    motivation: &crate::protocol::ProjectId,
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
    evidence: &ComparisonEvidence,
) -> Result<bool, StorageError> {
    let definition = evidence.definition();
    let Some(suite) = super::measurement::resolve(item, revision)? else {
        return Ok(false);
    };
    let ComparisonDesign::MatchedTrials { cases, .. } = &definition.design else {
        return Ok(false);
    };
    // The suite owner declares the native case, frozen snapshot, fixture and originating
    // project independently of the run. A comparison cannot select its own held-out set.
    let exact_cases = suite.unknown_case_projects == 0
        && cases.len() == suite.case_projects.len()
        && suite.case_projects.values().all(|approved| {
            cases.iter().any(|case| {
                (!requires_worker_sharing(&definition.subject.subject)
                    || approved.share_with_build_workers)
                    && case.case_identity.as_ref() == Some(&approved.case_identity)
                    && approved.snapshot.as_ref() == Some(&case.snapshot)
                    && approved.fixture.as_ref() == Some(&case.fixture)
                    && approved.check_id.is_some()
                    && approved.scorer_digest.is_some()
                    && approved.scorer_digest == case.trial_measurement
                    && match case.origin {
                        super::comparison::CaseOrigin::Motivating => {
                            &approved.project == motivation
                        }
                        super::comparison::CaseOrigin::Independent => {
                            &approved.project != motivation
                        }
                    }
            })
        });
    let exact_reports = evidence
        .baseline()
        .reports
        .iter()
        .chain(&evidence.candidate().reports)
        .all(|report| {
            let (Some(native), Some(scorer)) = (&report.native_trial, &report.measurement) else {
                return false;
            };
            suite.case_projects.values().any(|approved| {
                native.case_identity.as_ref() == Some(&approved.case_identity)
                    && approved.snapshot.as_ref() == Some(&native.snapshot)
                    && approved.fixture.as_ref() == Some(&native.fixture)
                    && approved.permits(&native.check_id, scorer)
            })
        });
    Ok(exact_cases
        && exact_reports
        && suite.measurement == definition.measurement
        && suite.target_metric == definition.target_metric
        && json!(suite.metrics) == json!(definition.metrics))
}

/// Admission checks the actual frozen scorer against the active suite independently of
/// the arm's asserted check or measurement. A suite-free proposal can run a contrast.
#[allow(clippy::too_many_arguments)]
pub fn authorize_trial_case(
    read: &dyn ReadSnapshot,
    scope: &ConfigScope,
    subject: &EvalSubjectRef,
    binding: Option<&Digest>,
    case: &Digest,
    snapshot: &Digest,
    fixture: &Digest,
    check: &Id,
    scorer: &Digest,
) -> Result<(), StorageError> {
    let suites = applicable_suites(read, scope, subject)?;
    if binding.is_none() && suites.is_empty() {
        return Ok(());
    }
    for (item, revision) in suites {
        let Some(suite) = super::measurement::resolve(&item, &revision)? else {
            continue;
        };
        if binding == Some(&suite.measurement.binding()?)
            && suite.case_projects.values().any(|approved| {
                (!requires_worker_sharing(subject) || approved.share_with_build_workers)
                    && &approved.case_identity == case
                    && approved.snapshot.as_ref() == Some(snapshot)
                    && approved.fixture.as_ref() == Some(fixture)
                    && approved.permits(check, scorer)
            })
        {
            return Ok(());
        }
    }
    Err(StorageError::InvalidRecord(
        "trial case or scorer is outside the approved measurement".into(),
    ))
}

fn requires_worker_sharing(subject: &EvalSubjectRef) -> bool {
    matches!(
        subject.kind,
        crate::protocol::records::EvalSubjectKind::Build
    ) || super::managed_profile::measures_managed_auto(subject)
}

pub fn attach_contrast(
    tx: &mut dyn WriteTransaction,
    owner: &crate::context::InvocationContext,
    scope: &ConfigScope,
    change: &Change,
    prepared: &str,
    contrast: &PairedContrast<
        super::comparison::NativeTrialStepRef,
        super::comparison::NativeTrialRunRef,
    >,
) -> Result<(), StorageError> {
    authorize_publication(tx, owner, scope)?;
    let project = &contrast
        .runs()
        .next()
        .ok_or(StorageError::ViewUnavailable)?
        .project_id;
    if scope.project_id().is_some_and(|bound| bound != project) {
        return Err(StorageError::ScopeDenied);
    }
    super::authorize_regrade(tx, owner, Some(project))?;
    let selected = staged_build(&mut Reader::Write(tx), change)?;
    if contrast.runs().any(|r| {
        &r.project_id != project
            || (application(change)
                && (selected.is_none() || r.staged_release.as_ref() != selected.as_ref()))
            || r.proposal_preparation.as_deref() != Some(prepared)
            || r.verified_subject
                .as_ref()
                .is_none_or(|s| json!(s) != json!(change.subject))
    }) {
        return Err(StorageError::ScopeDenied);
    }
    if json!(contrast.definition().subject) != json!(change)
        || !applicable(&mut Reader::Write(tx), scope, &change.subject)?.is_empty()
        || preparation_in(&mut Reader::Write(tx), scope, change)? != prepared
    {
        return Err(StorageError::InvalidRecord("paired contrast requires the same subject and frozen preparation without an applicable suite".into()));
    }
    let display = if scope.project_id().is_some() {
        json!(contrast)
    } else {
        // Retain the linked evidence with the project that owns the steps. The shared
        // proposal exposes counts and an exact digest; claim text can include private work.
        save(
            tx,
            &ConfigScope::Project(project.clone()),
            &format!("eval.contrast.{}", contrast.evidence_digest().as_str()),
            json!(contrast),
        )?;
        let (baseline, candidate) = contrast.run_counts();
        json!({"evidenceDigest":contrast.evidence_digest(),"baselineRunCount":baseline,
            "candidateRunCount":candidate,"supportedClaims":contrast.claims().iter().filter(|c|c.supported).count(),
            "totalClaims":contrast.claims().len(),"label":contrast.label()})
    };
    save(
        tx,
        scope,
        &namespace(change, None),
        json!({"preparation":prepared,"contrast":display}),
    )
}

/// Read the evaluation an owner would display for this exact scope and subject.
pub fn evidence(
    snapshot: &dyn ReadSnapshot,
    scope: &ConfigScope,
    change: &Change,
) -> Result<Value, StorageError> {
    evaluate(&mut Reader::Snapshot(snapshot), scope, change)
}

pub(crate) fn evaluate(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
) -> Result<Value, StorageError> {
    evaluate_for(read, scope, change, None)
}

/// Bind an update owner's review to its chosen package even before its offer is persisted.
pub(crate) fn evaluate_staged_build(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
    stage: &crate::ports::update::StagedRelease,
) -> Result<Value, StorageError> {
    let selected = super::trial::StagedBuild::from_stage(stage)
        .filter(|s| s.executable == change.candidate.content)
        .ok_or(StorageError::ViewUnavailable)?;
    evaluate_selected(read, scope, change, None, Some(&selected))
}

pub(crate) fn evaluate_for(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
    reviewed: Option<ManagedReview<'_>>,
) -> Result<Value, StorageError> {
    evaluate_selected(read, scope, change, reviewed, None)
}

fn evaluate_selected(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    change: &Change,
    reviewed: Option<ManagedReview<'_>>,
    selected_stage: Option<&super::trial::StagedBuild>,
) -> Result<Value, StorageError> {
    let suites = applicable(read, scope, &change.subject)?;
    let prepared = fingerprint(read, scope, change, &suites, selected_stage)?;
    let managed_subject = super::managed_profile::measures_managed_auto(&change.subject);
    let managed_review = match reviewed {
        Some(review) if managed_subject => {
            settings::managed_proposal_binding(read.config(), review.proposal)?
                .map(|binding| (review.proposal, binding))
        }
        _ => None,
    };
    let mut results = Vec::new();
    for (item, rev) in &suites {
        let key = match &managed_review {
            Some((proposal, binding)) => managed_namespace(change, &item.id, proposal, binding),
            _ => namespace(change, Some(&item.id)),
        };
        let stored = read.config().current(scope, &key)?;
        let mut result = stored
            .filter(|r| r.body["preparation"] == prepared)
            .map(|r| r.body);
        if managed_subject {
            let proof = result
                .as_mut()
                .and_then(|body| body.as_object_mut()?.remove("managedProof"));
            let supported = match (reviewed, proof) {
                (Some(review), Some(proof)) if review.artifacts.is_some() => {
                    match serde_json::from_value::<managed::Proof>(proof) {
                        Ok(proof) => proof.is_current(
                            read,
                            review.viewer,
                            review.proposal,
                            review.artifacts,
                        )?,
                        Err(_) => false,
                    }
                }
                _ => false,
            };
            if !supported {
                result = None;
            }
        }
        results.push(json!({"id":item.id,"revision":rev.revision,"contentDigest":rev.content_digest,"label":result.as_ref().map_or("unvalidated",|r|r["label"].as_str().unwrap_or("unvalidated")),"comparison":result}));
    }
    let label = if results.is_empty() {
        "unvalidated"
    } else {
        ["regressed", "unvalidated", "inconclusive"]
            .into_iter()
            .find(|s| results.iter().any(|r| r["label"] == *s))
            .unwrap_or("improved")
    };
    let contrast = if results.is_empty() && !managed_subject {
        read.config()
            .current(scope, &namespace(change, None))?
            .filter(|r| r.body["preparation"] == prepared)
            .and_then(|r| r.body.get("contrast").cloned())
    } else {
        None
    };
    Ok(
        json!({"subject":change,"scope":scope.key(),"preparation":prepared,"label":label,"suites":results,"pairedContrast":contrast}),
    )
}

/// Scope and content participate in the displayed witness even when no suite can run.
pub(crate) fn review(results: Vec<Value>, agent_authored: bool) -> Option<Value> {
    if results.is_empty() {
        return None;
    }
    let blocked = agent_authored
        && results
            .iter()
            .any(|r| matches!(r["label"].as_str(), Some("regressed" | "unvalidated")));
    let exact = results.iter().any(|result| {
        result["subject"]["subject"]["kind"] == "Routing"
            && result["subject"]["subject"]["name"] == crate::settings::catalog::MANAGED_AUTO_KEY
    });
    let mut review = json!({"binding":digest(&json!([agent_authored,results])),"overrideRequired":blocked,"agentAuthored":agent_authored,"subjects":results});
    if exact {
        review["exactComparison"] = json!(true);
    }
    Some(review)
}

/// The native decision ingress authenticates the entire rationale. Bind explicit override
/// intent separately from ordinary approval, including the comparison actually displayed.
pub fn decision_reason(review: &Value, reason: &str, accept_override: bool) -> Option<String> {
    if reason.trim().is_empty() || (review["overrideRequired"] == true) != accept_override {
        return None;
    }
    if review["agentAuthored"] == false && review["exactComparison"] != true {
        // Human-authored proposals keep the normal decision rationale and an observation.
        return Some(reason.to_owned());
    }
    let action = if accept_override {
        "Override eval"
    } else {
        "Review eval"
    };
    Some(format!(
        "{action} {}\n{}",
        review["binding"].as_str()?,
        reason.trim()
    ))
}
pub(crate) fn accepts(review: &Value, reason: &str) -> bool {
    if review["agentAuthored"] == false && review["exactComparison"] != true {
        return !reason.trim().is_empty();
    }
    let Some((_, text)) = reason.split_once('\n') else {
        return false;
    };
    decision_reason(review, text, review["overrideRequired"] == true).as_deref() == Some(reason)
}
pub fn check_optimization_control(
    tx: &mut dyn WriteTransaction,
    ctx: &crate::context::InvocationContext,
) -> Result<(), StorageError> {
    crate::services::conventions::control::check(
        tx,
        ctx,
        &crate::protocol::OperationId(ctx.invocation_id().clone()),
        &[],
        None,
    )?;
    Ok(())
}
/// Only the scoped decision owner publishes this observation. Keep the original
/// EVAL-05 labels even if a user explicitly overrode them.
pub fn record_optimization(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    project: &crate::protocol::ProjectId,
    change: &Change,
    result: Value,
) -> Result<(), StorageError> {
    adopted(
        tx,
        actor,
        &ConfigScope::Project(project.clone()),
        change,
        result,
        "optimization",
    )
}
pub(crate) fn adopted(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    scope: &ConfigScope,
    change: &Change,
    result: Value,
    provenance: &str,
) -> Result<(), StorageError> {
    let id = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent { id, actor:actor.clone(), project_id:scope.project_id().cloned(),root_id:None,operation_id:None,
        aggregate_kind:"eval_adoption".into(),aggregate_id:change.source_id.as_str().into(),aggregate_revision:change.candidate.revision.get(),
        kind:"EvalSubjectAdopted".into(),payload:json!({"subject":change,"scope":scope.key(),"evidence":result,"provenance":provenance}) })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_observations_keep_normal_rationale_and_agent_decisions_bind_the_shown_result() {
        for label in ["regressed", "unvalidated", "inconclusive", "improved"] {
            let result = json!({"label":label,"subject":"candidate"});
            let human = review(vec![result.clone()], false).unwrap();
            assert_eq!(
                decision_reason(&human, "Reviewed change", false).as_deref(),
                Some("Reviewed change")
            );
            assert!(accepts(&human, "Reviewed change"));
            assert!(!accepts(&human, " "));
            let managed = |outcome| {
                json!({
                    "label": outcome,
                    "subject": {"subject":{"kind":"Routing", "name":crate::settings::catalog::MANAGED_AUTO_KEY}},
                })
            };
            let managed_human = review(vec![managed(label)], false).unwrap();
            let bound = decision_reason(&managed_human, "Reviewed change", false).unwrap();
            assert!(accepts(&managed_human, &bound));
            assert!(!accepts(&managed_human, "Reviewed change"));
            assert!(!accepts(
                &review(vec![managed("changed")], false).unwrap(),
                &bound
            ));
            let agent = review(vec![result], true).unwrap();
            let needs_override = matches!(label, "regressed" | "unvalidated");
            let reason = decision_reason(&agent, "Reviewed change", needs_override).unwrap();
            assert!(accepts(&agent, &reason));
            assert!(!accepts(&agent, "Reviewed change"));
            assert!(decision_reason(&agent, "Reviewed change", !needs_override).is_none());
            let changed = review(
                vec![json!({"label":label,"subject":"changed candidate"})],
                true,
            )
            .unwrap();
            assert!(!accepts(&changed, &reason));
        }
    }
}
