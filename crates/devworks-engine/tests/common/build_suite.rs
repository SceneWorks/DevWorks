use devworks_core::{
    ports::storage::*,
    protocol::{
        Id,
        provider::{ArtifactRef, Digest},
    },
    services::evals::rubric::Rubric,
};
use serde_json::json;
use std::collections::BTreeSet;

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

/// Persist a fully parsed, versioned suite and its exact resources as the test's
/// already-approved measurement. The trial cannot select alternative subjects or cases.
pub(super) fn approved_suite(
    store: &dyn ApplicationStore,
    subject: devworks_core::protocol::records::EvalSubjectRef,
    cases: &[(&devworks_engine::trials::FrozenTrial, &str)],
    share_with_build_workers: bool,
    calibrated_rubric: Option<(Rubric, Digest)>,
    publish: impl Fn(&[u8]) -> ArtifactRef,
) -> devworks_core::services::evals::measurement::ResolvedSuite {
    use devworks_core::protocol::support::Probability;
    use devworks_core::services::{
        evals::{comparison::*, measurement},
        instructions::suite,
    };
    let checks: BTreeSet<_> = cases.iter().map(|(_, check)| *check).collect();
    let definition = suite::Definition {
        measures: vec![subject],
        checks: checks.iter().map(|check| {
            serde_json::from_value(json!({"id":check,"ruleRef":"development fixture","measurement":"Proxy","predicate":{"kind":"TranscriptContains","entryKind":"UserMessage","text":"public"}})).unwrap()
        }).collect(),
    };
    let cases: Vec<_> = cases
        .iter()
        .copied()
        .enumerate()
        .map(|(index, (case, check))| (format!("cases/disposable-{index}.json"), case, check))
        .collect();
    let mut criteria = measurement::SuiteCriteria {
        target_metric: id("completion"),
        metrics: checks
            .iter()
            .map(|check| MetricDefinition {
                check_id: id(check),
                source: MetricSource::RecordedCheck,
                direction: MetricDirection::HigherIsBetter,
                method: MetricMethod::DifferenceInMeanRunPassRates,
                uncertainty: UncertaintyMethod::Hoeffding,
                confidence: Probability::new(0.95).unwrap(),
                minimum_effect: Probability::new(0.1).unwrap(),
                minimum_sample: 2,
                minimum_coverage: Probability::new(
                    cases
                        .iter()
                        .filter(|(_, _, approved)| approved == check)
                        .count() as f64
                        / cases.len() as f64,
                )
                .unwrap(),
                provisional: false,
                require_held_out_cases: false,
            })
            .collect(),
        case_projects: cases
            .iter()
            .map(|(path, case, check)| {
                let check = id(check);
                (
                    path.clone(),
                    measurement::SuiteCaseProject {
                        share_with_build_workers,
                        project: devworks_core::protocol::ProjectId(id("held-out-origin")),
                        case_identity: case.case_identity(),
                        snapshot: Some(case.identity().to_owned().try_into().unwrap()),
                        fixture: Some(case.fixture_digest()),
                        scorer_digest: Some(case.measurement_digest(&check)),
                        check_id: Some(check),
                    },
                )
            })
            .collect(),
    };
    if let Some((rubric, configuration)) = &calibrated_rubric {
        let mut metric = criteria.metrics[0].clone();
        metric.check_id = rubric.id.clone();
        metric.source = MetricSource::CalibratedRubric {
            configuration: configuration.clone(),
        };
        metric.minimum_coverage = Probability::new(1.).unwrap();
        criteria.target_metric = rubric.id.clone();
        criteria.metrics.push(metric);
    }
    let mut docs =
        "# Build evaluation\n## What it measures\nA disposable task.\n## Graders\n".to_owned();
    for check in checks {
        docs.push_str(&format!(
            "### {check}\nChecks: final response.\nCannot check: broader performance.\n"
        ));
    }
    docs.push_str("## How to run\nRun both arms.\n## Reading results\nCompare the receipts.\n");
    let mut files = vec![
        ("suite.json".into(), suite::definition_bytes(&definition)),
        (
            "comparison.json".into(),
            serde_json::to_vec(&criteria).unwrap(),
        ),
    ];
    if let Some((rubric, _)) = calibrated_rubric {
        files.push((
            format!("rubrics/{}.json", rubric.id.as_str()),
            serde_json::to_vec(&rubric).unwrap(),
        ));
    }
    files.extend(
        cases
            .into_iter()
            .map(|(path, case, _)| (path, serde_json::to_vec(case.private_snapshot()).unwrap())),
    );
    let borrowed: Vec<_> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice()))
        .collect();
    let parsed = suite::parse(&docs, &borrowed).unwrap();
    let source = publish(docs.as_bytes());
    let mut resources = vec![];
    let mut digests = vec![];
    for (path, data) in files {
        let reference = publish(&data);
        digests.push((path.clone(), reference.sha256.as_str().into(), false));
        resources.push(json!({"path":path,"artifact":reference,"sha256":reference.sha256,"byteCount":data.len(),"executable":false}));
    }
    let digest = suite::revision_digest(docs.as_bytes(), &digests);
    let (item, revision) = run_write(store, WriteOptions::fixture(), move |tx| {
        let mut item = StoredInstructionItem {
            id: id("development-suite"),
            kind: InstructionKind::Suite,
            name: "Development evaluation".into(),
            scope: ConfigScope::Workspace,
            origin: InstructionOrigin::Harness,
            root_path: Some("evals".into()),
            source_path: Some("evals/development".into()),
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: true,
            version: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            confined_project: None,
        };
        tx.instructions().insert_instruction_item(&item)?;
        let revision = StoredInstructionRevision {
            instruction_id: item.id.clone(),
            revision: 1,
            content: json!(source),
            content_digest: digest,
            state: InstructionRevisionState::Approved,
            author: tx.store().host_actor.clone(),
            origin: json!({"suite":parsed}),
            resources: json!(resources),
            applicability: vec![],
            approval_id: None,
            created_at_ms: 0,
            decided_at_ms: Some(0),
            confined_project: None,
        };
        tx.instructions().insert_instruction_revision(&revision)?;
        item.active_revision = Some(1);
        item.latest_revision = 1;
        item.version = 2;
        tx.instructions().update_instruction_item(&item)?;
        Ok((item, revision))
    })
    .unwrap();
    measurement::resolve(&item, &revision).unwrap().unwrap()
}
