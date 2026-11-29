//! Real named-model routing and SQLite accounting. The transport supplies scripted ballots.
use super::*;
use devworks_core::protocol::{ProjectId, records::EvalMeasurementKind};
use devworks_core::services::evals::rubric::*;
use devworks_engine::evals::rubric::{RubricJudges, RubricReviews};

fn ballot(verdict: &str) -> String {
    let content = json!([{"verdict":verdict,"reason":"Observed behavior in first output"},
        {"verdict":verdict,"reason":"Observed behavior in second output"}])
    .to_string();
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]})
    )
}
fn run(ctx: &InvocationContext) -> Run {
    Run {
        id: id("judge-run"),
        suite_run: ctx.invocation_id().clone(),
        project: ctx.project_id().unwrap().clone(),
        proposal: Some(id("proposal-secret")),
        population: "All eligible pairs in the retained suite".into(),
        population_size: 17,
        rubric: Rubric {
            id: id("response-quality"),
            revision: Revision::new(2).unwrap(),
            rule_reference: "E1 / specified user-visible behavior".into(),
            measurement: EvalMeasurementKind::EnforcedRule,
            instructions: "Check whether each output answered the question.".into(),
            judge: Judge {
                model: id("model"),
                votes: 3,
                temperature: None,
                max_tokens: 256,
            },
        },
        sample: (0..2)
            .map(|i| Instance {
                id: id(&format!("instance-{i}")),
                source_blind: i == 0,
                outputs: vec![
                    Output {
                        id: id("output-source-one"),
                        arm: Some("control-secret".into()),
                        revision: Some("base-secret".into()),
                        source: None,
                        subject_digest: None,
                        text: "Standalone response one".into(),
                    },
                    Output {
                        id: id("output-source-two"),
                        arm: Some("candidate-secret".into()),
                        revision: Some("head-secret".into()),
                        source: None,
                        subject_digest: None,
                        text: "Standalone response two".into(),
                    },
                ],
            })
            .collect(),
    }
}

#[test]
fn routed_blind_votes_replay_calibration_and_measurement_changes() {
    runtime().block_on(async {
        let f = Fx::new("CompatibleChat", Script::sse(""), false);
        seed_root(f.store.as_ref(), "work");
        let project = ProjectId(id("project-a"));
        let owner = principal(f.store.as_ref(), "judge-owner", PrincipalKind::Human).with_lineage(
            Some(project.clone()),
            None,
            None,
        );
        let judges = RubricJudges::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.driver.clone(),
            Arc::new(InferenceRouter::new(
                f.h.ids.clone(),
                f.h.clock(),
                f.connections.clone(),
            )),
        );
        let spec = run(&owner);
        let manifest = judges.begin(&owner, spec.clone()).await.unwrap();
        assert_eq!(
            manifest.reversed,
            judges.begin(&owner, spec.clone()).await.unwrap().reversed
        );
        let instance_report = |run: &Id, index| {
            read(f.store.as_ref(), |s| {
                report(s.evals(), &project, run, index)
            })
        };
        for index in 0..2 {
            for ordinal in 0..3 {
                f.http.lock().unwrap().repeat_body =
                    Some(ballot(if ordinal == 1 { "fail" } else { "pass" }).into_bytes());
                let v = judges
                    .vote(&owner, &spec.id, index, ordinal, Cancellation::new())
                    .await
                    .unwrap();
                assert_eq!(v.request, manifest.request(index, ordinal).unwrap());
                assert_eq!(v.binding.upstream_model, "fixture-model");
                assert_eq!(
                    v.judgments[0].reason,
                    if manifest.reversed[index] {
                        "Observed behavior in second output"
                    } else {
                        "Observed behavior in first output"
                    }
                );
                assert_eq!(v.blind, index == 0);
                let v2 = judges
                    .vote(&owner, &spec.id, index, ordinal, Cancellation::new())
                    .await
                    .unwrap();
                assert_eq!(v.attempt, v2.attempt);
            }
        }
        {
            let http = f.http.lock().unwrap();
            let requests = http.requests.lock().unwrap();
            assert_eq!(requests.len(), 6);
            for (number, request) in requests.iter().enumerate() {
                let body = std::str::from_utf8(request.body.as_deref().unwrap()).unwrap();
                let first = body.find("Standalone response one").unwrap();
                let second = body.find("Standalone response two").unwrap();
                assert_eq!(first > second, manifest.reversed[number / 3]);
                for private in [
                    "secret",
                    "source-one",
                    "source-two",
                    "judge-run",
                    "instance-",
                    "Observed behavior",
                ] {
                    assert!(!body.contains(private), "{private}");
                }
                assert!(
                    body.contains("Standalone response one")
                        && body.contains("Standalone response two")
                );
            }
        }
        let review = RubricReviews::new(f.store.clone());
        let presentation = review
            .presentation(&owner, spec.id.clone(), 0)
            .await
            .unwrap();
        assert_eq!(
            presentation.outputs,
            manifest.presentation(0).unwrap().outputs
        );
        let before = review.result(&owner, spec.id.clone(), 0).await.unwrap();
        assert!(!before.gate_eligible && before.calibration.agreement_rate.is_none());
        assert_eq!((before.splits[0].passed, before.splits[0].failed), (2, 1));
        let label = |context: InvocationContext, index, position, verdict, given_blind| {
            let review = &review;
            let run = spec.id.clone();
            async move {
                review
                    .label(
                        &context,
                        run,
                        index,
                        HumanLabel {
                            position,
                            judgment: Judgment {
                                verdict,
                                reason: "Human review".into(),
                            },
                            given_blind,
                        },
                    )
                    .await
            }
        };
        label(owner.clone(), 0, 0, Verdict::Pass, true)
            .await
            .unwrap();
        label(owner.clone(), 0, 0, Verdict::Pass, true)
            .await
            .unwrap();
        label(owner.clone(), 0, 1, Verdict::Fail, false)
            .await
            .unwrap();
        label(owner.clone(), 1, 0, Verdict::Pass, true)
            .await
            .unwrap();
        let after = instance_report(&spec.id, 0);
        assert!(after.gate_eligible);
        assert_eq!(
            (
                after.calibration.agreed,
                after.calibration.labeled,
                after.calibration.given_blind
            ),
            (1, 2, 1)
        );
        assert_eq!(after.calibration.agreement_rate, Some(0.5));
        assert!(!instance_report(&spec.id, 1).gate_eligible);
        let other = principal(f.store.as_ref(), "judge-agent", PrincipalKind::McpClient)
            .with_lineage(Some(project.clone()), None, None);
        assert!(matches!(
            label(other, 0, 0, Verdict::Fail, false).await,
            Err(StorageError::ScopeDenied)
        ));
        for (name, revision, tokens) in [("changed-rubric", 3, 256), ("changed-settings", 2, 200)] {
            let mut changed = spec.clone();
            changed.id = id(name);
            changed.rubric.judge.max_tokens = tokens;
            changed.rubric.revision = Revision::new(revision).unwrap();
            judges.begin(&owner, changed.clone()).await.unwrap();
            for ordinal in 0..3 {
                judges
                    .vote(&owner, &changed.id, 0, ordinal, Cancellation::new())
                    .await
                    .unwrap();
            }
            let result = instance_report(&changed.id, 0);
            assert_ne!(result.configuration, after.configuration);
            assert_eq!(result.calibration.labeled, 0);
            assert!(!result.gate_eligible);
        }
        let mut wrong_model = spec.clone();
        wrong_model.id = id("different-model");
        wrong_model.rubric.judge.model = id("unavailable-judge");
        judges.begin(&owner, wrong_model.clone()).await.unwrap();
        assert!(
            judges
                .vote(&owner, &wrong_model.id, 0, 0, Cancellation::new())
                .await
                .is_err()
        );
        assert!(!instance_report(&wrong_model.id, 0).gate_eligible);
        let mut embedded_identity = spec.clone();
        embedded_identity.id = id("identity-in-output");
        embedded_identity.sample[0].outputs[0].text = "From proposal-secret".into();
        assert!(
            !judges
                .begin(&owner, embedded_identity)
                .await
                .unwrap()
                .blind(0)
                .unwrap()
        );
        for (name, votes, compared) in [
            ("no-consensus", ["pass", "fail", "unclear"], 2),
            ("unclear-majority", ["unclear", "unclear", "pass"], 3),
        ] {
            let mut r = spec.clone();
            r.id = id(name);
            judges.begin(&owner, r.clone()).await.unwrap();
            for (n, v) in votes.iter().enumerate() {
                f.http.lock().unwrap().repeat_body = Some(ballot(v).into_bytes());
                judges
                    .vote(&owner, &r.id, 0, n as u8, Cancellation::new())
                    .await
                    .unwrap();
            }
            review
                .label(
                    &owner,
                    r.id.clone(),
                    0,
                    HumanLabel {
                        position: 0,
                        judgment: Judgment {
                            verdict: Verdict::Unclear,
                            reason: "Ambiguous".into(),
                        },
                        given_blind: true,
                    },
                )
                .await
                .unwrap();
            let result = instance_report(&r.id, 0);
            assert_eq!(result.calibration.labeled, compared);
            assert_eq!(result.calibration.agreed, compared - 1);
            assert!(!result.gate_eligible);
        }
        let mut failed = spec.clone();
        failed.id = id("terminal-provider-failure");
        judges.begin(&owner, failed.clone()).await.unwrap();
        let count = || f.http.lock().unwrap().requests.lock().unwrap().len();
        let before_failure = count();
        f.http.lock().unwrap().status = 400;
        let v = judges
            .vote(&owner, &failed.id, 0, 0, Cancellation::new())
            .await
            .unwrap();
        assert!(v.judgments.is_empty());
        assert_eq!(
            v.grader_error.as_deref(),
            Some("Judge inference ended with Failed")
        );
        assert_eq!(
            judges
                .vote(&owner, &failed.id, 0, 0, Cancellation::new())
                .await
                .unwrap()
                .attempt,
            v.attempt
        );
        assert_eq!(count(), before_failure + 1);
        assert!(!instance_report(&failed.id, 0).gate_eligible);
        let cancel = Cancellation::new();
        cancel.cancel();
        assert!(matches!(
            judges.vote(&owner, &spec.id, 0, 0, cancel).await,
            Err(StorageError::Cancelled)
        ));
    });
}

#[test]
fn short_arm_and_revision_labels_require_an_identity_marker() {
    let f = Fx::new("CompatibleChat", Script::sse(""), false);
    let ctx = principal(f.store.as_ref(), "reader", PrincipalKind::Human).with_lineage(
        Some(ProjectId(id("project-a"))),
        None,
        None,
    );
    let mut m = Manifest {
        owner: ctx.principal().clone(),
        run: run(&ctx),
        reversed: vec![false, true],
    };
    let pair = &mut m.run.sample[0].outputs;
    pair[0].arm = Some("A".into());
    pair[1].arm = Some("B".into());
    pair[0].revision = Some("1".into());
    pair[1].revision = Some("2".into());
    pair[0].text = "A buyer ordered 12 items. Output 1 uses a table.".into();
    pair[1].text = "There are 2 items. Revisions in general can improve them.".into();
    assert!(m.blind(0).unwrap());
    for source in [
        "Arm: A",
        "Revision 2",
        "From proposal-secret",
        "Output ID: output-source-one",
    ] {
        m.run.sample[0].outputs[0].text = source.into();
        assert!(!m.blind(0).unwrap(), "{source}");
    }
    m.run.sample[0].outputs[0].text =
        "The task mentions proposed changes and a proposal-secretary.".into();
    assert!(m.blind(0).unwrap());
}
