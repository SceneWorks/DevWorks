//! Comparison adapters for the trial runner's immutable receipts and recorded steps.
use super::paired::{build_contrast, resolve_claims};
use super::recorded::{Arm, Trials};
use super::*;
use crate::protocol::support::BoundedText;
use crate::services::evals::trial::{TrialReceipt, TrialSubjectField, load_receipt, load_step};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeTrialPair {
    pub case_id: Id,
    pub baseline_run: Id,
    pub candidate_run: Id,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTrialSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_subject: Option<crate::protocol::records::EvalSubjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_preparation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<crate::services::evals::trial::BuildEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<crate::services::evals::trial::ManagedTrialEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_evidence: Option<crate::services::evals::trial::TrialSkillEvidence>,
    pub check_id: Id,
    pub case_identity: Option<Digest>,
    pub snapshot: Digest,
    pub fixture: Digest,
    pub score: Option<f64>,
    pub passed: Option<bool>,
    pub unavailable: Option<String>,
    pub detection_limit: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeTrialStepRef {
    pub run_id: Id,
    pub step_id: Id,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTrialRunRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_release: Option<crate::services::evals::trial::StagedBuild>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_subject: Option<crate::protocol::records::EvalSubjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_preparation: Option<String>,
    pub project_id: ProjectId,
    pub run_id: Id,
    pub receipt: Digest,
}

/// Host-only query over one project. Each run ID must name a unique isolated execution of the
/// same frozen snapshot. Only links resolved against the recorded step rows become supported.
pub fn paired_trial_contrast(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    definition: PairedContrastDefinition,
    baseline: &[Id],
    candidate: &[Id],
    claims: &[ContrastClaim<NativeTrialStepRef>],
) -> Result<PairedContrast<NativeTrialStepRef, NativeTrialRunRef>, StorageError> {
    let binding = definition.binding()?;
    paired::check_bounds(baseline.len(), candidate.len(), claims.len())?;
    let mut seen = HashSet::new();
    let mut capture = |runs: &[Id], candidate| {
        runs.iter()
            .map(|run| {
                if !seen.insert(run.clone()) {
                    return Err(invalid("a trial run appears more than once"));
                }
                let receipt = load(read, project, run)?;
                if !receipt.isolation_verified
                    || !setup_matches(
                        &receipt,
                        &definition.subject,
                        candidate,
                        &definition.snapshot,
                        definition.fixture.as_ref(),
                        &definition.settings,
                    )
                {
                    return Err(invalid("paired contrast requires isolated native runs under matched settings on the frozen snapshot"));
                }
                Ok(receipt)
            })
            .collect::<Result<Vec<_>, StorageError>>()
    };
    let baseline = capture(baseline, false)?;
    let candidate = capture(candidate, true)?;
    let steps = |receipts: &[TrialReceipt]| {
        receipts
            .iter()
            .map(|receipt| {
                (
                    receipt.id.clone(),
                    receipt.steps.iter().cloned().collect::<HashSet<_>>(),
                )
            })
            .collect::<HashMap<_, _>>()
    };
    let baseline_steps = steps(&baseline);
    let candidate_steps = steps(&candidate);
    let claims = resolve_claims(claims, |link, candidate| {
        let arm = if candidate {
            &candidate_steps
        } else {
            &baseline_steps
        };
        if !arm
            .get(&link.run_id)
            .is_some_and(|steps| steps.contains(&link.step_id))
        {
            return Ok(false);
        }
        Ok(
            load_step(read.evals(), project, &link.run_id, &link.step_id)?
                .is_some_and(|step| step.run == link.run_id && step.id == link.step_id),
        )
    })?;
    let run_refs = |receipts: Vec<TrialReceipt>| {
        receipts
            .into_iter()
            .map(|receipt| {
                let evidence = digest("eval-native-trial-receipt-v1", &receipt)?;
                Ok(NativeTrialRunRef {
                    staged_release: receipt
                        .build
                        .as_ref()
                        .and_then(|b| b.staged_release.clone()),
                    verified_subject: receipt.verified_subject,
                    proposal_preparation: receipt.proposal_preparation,
                    run_id: receipt.id,
                    project_id: receipt.project,
                    receipt: evidence,
                })
            })
            .collect::<Result<Vec<_>, StorageError>>()
    };
    build_contrast(
        binding,
        definition,
        run_refs(baseline)?,
        run_refs(candidate)?,
        claims,
    )
}

pub(super) fn collect_trial(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    measurement: &Digest,
    settings: &TrialSettings,
    cases: &[FrozenCase],
    project: &ProjectId,
    pairs: &[NativeTrialPair],
) -> Result<Trials, StorageError> {
    if pairs.len() > MAX_RUNS_PER_ARM {
        return Err(invalid("too many native trial runs"));
    }
    let mut trials = Trials {
        baseline: Arm::new(definition),
        candidate: Arm::new(definition),
        case_ids: Vec::with_capacity(pairs.len()),
        mismatch: false,
    };
    let cases: HashMap<_, _> = cases.iter().map(|case| (&case.id, case)).collect();
    let mut seen = HashSet::new();
    for pair in pairs {
        let case = cases
            .get(&pair.case_id)
            .ok_or_else(|| invalid("native trial case was not frozen"))?;
        trials.case_ids.push(pair.case_id.clone());
        if !seen.insert(&pair.baseline_run) || !seen.insert(&pair.candidate_run) {
            return Err(invalid("a native trial run appears more than once"));
        }
        let baseline = load(read, project, &pair.baseline_run)?;
        let candidate = load(read, project, &pair.candidate_run)?;
        let managed_match = if crate::services::evals::managed_profile::measures_managed_auto(
            &definition.subject.subject,
        ) {
            crate::services::evals::managed_profile::evidence::matched_pair(
                read, &baseline, &candidate,
            )?
        } else {
            true
        };
        let same_repetition = baseline.repetition == candidate.repetition;
        let same_check = baseline.check_id == candidate.check_id;
        for (candidate, arm, receipt) in [
            (false, &mut trials.baseline, baseline),
            (true, &mut trials.candidate, candidate),
        ] {
            let matched = managed_match
                && same_repetition
                && setup_matches(
                    &receipt,
                    &definition.subject,
                    candidate,
                    &case.snapshot,
                    Some(&case.fixture),
                    settings,
                );
            trials.mismatch |= !matched;
            let compatible = same_check
                && Some(&receipt.measurement) == case.trial_measurement.as_ref()
                && receipt.measurement_binding.as_ref() == Some(measurement)
                && receipt.case_identity.is_some()
                && receipt.case_identity == case.case_identity;
            arm.non_comparable |= !compatible;
            observe_trial(arm, definition, receipt, matched && compatible)?;
        }
    }
    Ok(trials)
}

pub(super) fn load(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    run: &Id,
) -> Result<TrialReceipt, StorageError> {
    let receipt = load_receipt(read.evals(), project, run)?.ok_or(StorageError::ScopeDenied)?;
    if receipt.id != *run || receipt.project != *project {
        return Err(invalid(
            "native trial receipt scope or identity does not match",
        ));
    }
    Ok(receipt)
}

pub(super) fn setup_matches(
    receipt: &TrialReceipt,
    subject: &SubjectComparison,
    candidate: bool,
    snapshot: &Digest,
    fixture: Option<&Digest>,
    settings: &TrialSettings,
) -> bool {
    if crate::services::evals::managed_profile::measures_managed_auto(&subject.subject)
        && receipt.managed.is_none()
    {
        return false;
    }
    let expected = if candidate {
        &subject.candidate
    } else {
        &subject.baseline
    };
    let field = match subject.subject.kind {
        EvalSubjectKind::Routing => Some(TrialSubjectField::Model),
        EvalSubjectKind::LessonRule
            if receipt.subject_field == TrialSubjectField::ProposalMaterial =>
        {
            Some(TrialSubjectField::ProposalMaterial)
        }
        EvalSubjectKind::Skill
        | EvalSubjectKind::Role
        | EvalSubjectKind::Convention
        | EvalSubjectKind::LessonRule => Some(TrialSubjectField::Instructions),
        EvalSubjectKind::Build => {
            use crate::services::evals::trial::BuildArm;
            let role = if candidate {
                BuildArm::Candidate
            } else {
                BuildArm::Baseline
            };
            if !receipt.build.as_ref().is_some_and(|b| {
                b.role == role
                    && b.worker_protocol == 1
                    && b.artifact.sha256 == expected.content
                    && crate::fingerprint::is_lower_hex(&b.source_commit, 40)
            }) {
                return false;
            }
            Some(TrialSubjectField::Build)
        }
        EvalSubjectKind::PackageContribution => None,
    };
    Some(receipt.subject_field) == field
        && receipt.subject == subject.source_id
        && &receipt.subject_revision == expected
        && &receipt.snapshot == snapshot
        && Some(&receipt.fixture) == fixture
        && &receipt.settings == settings
}

fn observe_trial(
    arm: &mut Arm,
    definition: &ComparisonDefinition,
    receipt: TrialReceipt,
    eligible: bool,
) -> Result<(), StorageError> {
    let evidence = digest("eval-native-trial-receipt-v1", &receipt)?;
    let outcome = match (
        receipt.passed,
        receipt.unavailable.as_deref(),
        receipt.isolation_verified,
    ) {
        (Some(true), None, true) => EvalOutcome::Passed,
        (Some(false), None, true) => EvalOutcome::Failed,
        (_, Some("cancelled"), _) => EvalOutcome::Cancelled,
        (_, Some("budget_exhausted" | "budget exhausted"), _) => EvalOutcome::BudgetExhausted,
        _ => EvalOutcome::EvidenceUnavailable,
    };
    let revision = EvalRevisionSource {
        source_id: receipt.subject.clone(),
        kind: BoundedText(definition.subject.category().to_owned()),
        revision: receipt.subject_revision.revision.clone(),
        disposition: BoundedText("Included".into()),
    };
    for (check, metric) in &mut arm.metrics {
        let outcome = if check == &receipt.check_id {
            outcome.clone()
        } else {
            EvalOutcome::EvidenceUnavailable
        };
        metric.observe(
            &Counts::single(outcome, 1),
            Some(&receipt.measurement),
            std::slice::from_ref(&revision),
            eligible,
        );
    }
    arm.evidence.reports.push(ReportProvenance {
        source: WorkSource::NativeTrial {
            project_id: receipt.project,
            run_id: receipt.id,
        },
        report: None,
        evidence: Some(evidence),
        measurement: Some(receipt.measurement),
        measurement_binding: receipt.measurement_binding,
        prior_report: None,
        prior_evidence: None,
        prior_measurement: None,
        prior_measurement_binding: None,
        transcript: None,
        running_images: BTreeMap::new(),
        native_trial: Some(NativeTrialSummary {
            verified_subject: receipt.verified_subject,
            proposal_preparation: receipt.proposal_preparation,
            build: receipt.build,
            managed: receipt.managed,
            check_id: receipt.check_id,
            skill_evidence: receipt.skill_evidence,
            case_identity: receipt.case_identity,
            snapshot: receipt.snapshot,
            fixture: receipt.fixture,
            score: receipt.score,
            passed: receipt.passed,
            unavailable: receipt.unavailable,
            detection_limit: receipt.detection_limit,
        }),
    });
    Ok(())
}
