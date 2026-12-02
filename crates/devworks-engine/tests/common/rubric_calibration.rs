//! Qualify a scripted fixture through the same blind judge and human calibration owners.
use devworks_core::{
    context::InvocationContext,
    protocol::{Id, provider::Digest},
    services::evals::rubric::{HumanLabel, Instance, Judgment, Output, Rubric, Run, Verdict},
};
use devworks_engine::Runtime;

pub(super) async fn calibrate_pair(
    runtime: &Runtime,
    owner: &InvocationContext,
    rubric: &Rubric,
    answer: &str,
) -> Digest {
    let project = owner.project_id().unwrap();
    let id = Id::new("calibration-pair").unwrap();
    let judges = runtime.rubric_judges().unwrap();
    let reviews = runtime.rubric_reviews();
    judges
        .begin(
            owner,
            Run {
                id: id.clone(),
                project: project.clone(),
                suite_run: owner.invocation_id().clone(),
                proposal: None,
                rubric: rubric.clone(),
                population: "Calibration examples".into(),
                population_size: 1,
                sample: vec![Instance {
                    id: id.clone(),
                    source_blind: true,
                    outputs: ["example-a", "example-b"]
                        .into_iter()
                        .map(|id| Output {
                            id: Id::new(id).unwrap(),
                            arm: None,
                            revision: None,
                            source: None,
                            subject_digest: None,
                            text: answer.into(),
                        })
                        .collect(),
                }],
            },
        )
        .await
        .unwrap();
    for ordinal in 0..rubric.judge.votes {
        judges
            .vote(owner, &id, 0, ordinal, Default::default())
            .await
            .unwrap();
    }
    for position in 0..2 {
        reviews
            .label(
                owner,
                id.clone(),
                0,
                HumanLabel {
                    position,
                    judgment: Judgment {
                        verdict: Verdict::Pass,
                        reason: "The expected fixture output.".into(),
                    },
                    given_blind: true,
                },
            )
            .await
            .unwrap();
    }
    let report = reviews.result(owner, id, 0).await.unwrap();
    assert!(report.gate_eligible);
    assert_eq!(
        (report.calibration.agreed, report.calibration.given_blind),
        (2, 2)
    );
    Digest::try_from(report.configuration.unwrap()).unwrap()
}
