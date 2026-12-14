use super::*;
use devworks_core::protocol::{Id, records::EvalMeasurementKind};
use devworks_core::services::evals::{rubric, trial::*};

fn insert(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    key: String,
    body: impl serde::Serialize,
    calibration: Option<(String, bool, bool)>,
) -> Result<(), StorageError> {
    tx.evals().insert_eval_evidence(&EvalEvidence {
        run_id: run.clone(),
        project_id: project.clone(),
        key,
        body: serde_json::to_value(body).unwrap(),
        calibration,
    })
}

fn native_receipts(
    store: &dyn ApplicationStore,
    project: &ProjectId,
    cases: &[FrozenCase],
    binding: Digest,
) -> Vec<NativeTrialPair> {
    bound_native_receipts(store, project, cases, binding, None, [false, true], None)
}

pub(super) fn bound_native_receipts(
    store: &dyn ApplicationStore,
    project: &ProjectId,
    cases: &[FrozenCase],
    binding: Digest,
    prepared: Option<String>,
    passed: [bool; 2],
    absent_baseline: Option<SubjectRevision>,
) -> Vec<NativeTrialPair> {
    let project = project.clone();
    let cases = cases.to_vec();
    write(store, move |tx| {
        let mut pairs = Vec::new();
        for (index, case) in cases.iter().enumerate() {
            let suffix = match passed {
                [false, true] => "".into(),
                [a, b] => format!("-{}-{}", u8::from(a), u8::from(b)),
            };
            let baseline_run = id(&format!("runner-base-{index}{suffix}"));
            let candidate_run = id(&format!("runner-cand-{index}{suffix}"));
            for (run, candidate) in [(&baseline_run, false), (&candidate_run, true)] {
                let step = TrialStepEvidence {
                    id: id("recorded-step"),
                    run: run.clone(),
                    turn: 1,
                    action: json!({"answer": text(candidate)}),
                    observation: json!({"finished": true}),
                    resolved: vec![],
                    inference: None,
                };
                let receipt = TrialReceipt {
                    build: None,
                    managed: None,
                    id: run.clone(),
                    project: project.clone(),
                    owner: ActorId(id("host")),
                    repetition: 1,
                    subject: subject().source_id,
                    subject_field: TrialSubjectField::Instructions,
                    skill_evidence: absent_baseline.as_ref().map(|_| {
                        if candidate {
                            TrialSkillEvidence::Read {
                                instruction_id: subject().source_id,
                            }
                        } else {
                            TrialSkillEvidence::Absent
                        }
                    }),
                    verified_subject: prepared.as_ref().map(|_| subject().subject),
                    proposal_preparation: prepared.clone(),
                    subject_revision: if candidate {
                        subject().candidate
                    } else {
                        absent_baseline
                            .clone()
                            .unwrap_or_else(|| subject().baseline)
                    },
                    snapshot: case.snapshot.clone(),
                    fixture: case.fixture.clone(),
                    settings: settings(),
                    configuration: TrialConfiguration {
                        requested_model: id("test-model"),
                        effective_models: vec![id("test-model")],
                        instructions_digest: digest("instructions"),
                        max_output_tokens: 1024,
                        max_turns: 8,
                        temperature: None,
                        read_only: false,
                        git_version: Some("fixture".into()),
                        operating_system: "macos".into(),
                        architecture: "aarch64".into(),
                    },
                    isolation_verified: true,
                    check_id: id("check"),
                    measurement: case.trial_measurement.clone().unwrap(),
                    measurement_binding: Some(binding.clone()),
                    case_identity: case.case_identity.clone(),
                    score: Some(if passed[usize::from(candidate)] {
                        1.0
                    } else {
                        0.0
                    }),
                    passed: Some(passed[usize::from(candidate)]),
                    unavailable: None,
                    outcome: None,
                    detection_limit: "Only recorded accesses were checked.".into(),
                    steps: vec![step.id.clone()],
                };
                insert(tx, &project, run, "trial/receipt".into(), receipt, None)?;
                insert(
                    tx,
                    &project,
                    run,
                    format!("trial/step/{}", step.id.as_str()),
                    step,
                    None,
                )?;
            }
            pairs.push(NativeTrialPair {
                case_id: case.id.clone(),
                baseline_run,
                candidate_run,
            });
        }
        Ok(pairs)
    })
    .unwrap()
}

fn text(candidate: bool) -> &'static str {
    if candidate {
        "Record meets the criterion."
    } else {
        "Record contains a defect."
    }
}

pub(super) fn cases(n: usize) -> Vec<FrozenCase> {
    (0..n)
        .map(|index| FrozenCase {
            id: id(&format!("native-case-{index}")),
            snapshot: digest(&format!("runner snapshot {index}")),
            fixture: digest("runner fixtures"),
            origin: CaseOrigin::Independent,
            trial_measurement: Some(digest(&format!("scorer for case {index}"))),
            case_identity: Some(digest(&format!("case content {index}"))),
        })
        .collect()
}

#[test]
fn comparison_uses_native_trial_receipts_and_real_step_rows() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let cases = cases(8);
        let pairs = native_receipts(
            &*store,
            &project,
            &cases,
            measurement(&suite()).binding().unwrap(),
        );
        let definition = definition(
            &suite(),
            ComparisonDesign::MatchedTrials {
                settings: settings(),
                cases: cases.clone(),
            },
        );
        let cohorts = ComparisonCohorts::NativeTrials {
            project_id: project.clone(),
            pairs: pairs.clone(),
        };
        let evidence = service
            .compare_recorded(&ctx, definition.clone(), cohorts.clone())
            .await
            .unwrap();
        assert_eq!(
            evidence.label_for(&definition).unwrap(),
            EvidenceLabel::Improved
        );
        assert_eq!(evidence.metrics()[0].measured_cases, Some(8));
        assert_eq!(
            evidence.baseline().reports[0]
                .native_trial
                .as_ref()
                .unwrap()
                .passed,
            Some(false)
        );

        seed_root(&*store, "foreign-trial-root");
        let foreign = ctx
            .clone()
            .with_lineage(Some(ProjectId(id("project-a"))), None, None);
        let agent = principal(&*store, "comparison-agent", PrincipalKind::Agent).with_lineage(
            Some(project.clone()),
            None,
            None,
        );
        let stale = HostIngress::new(&*store)
            .context(
                ctx.principal().clone(),
                PrincipalKind::Human,
                id("stale-review"),
                id("stale-ui"),
                bounded(ctx.restore_epoch().get() + 1),
                ctx.policy_revision().clone(),
            )
            .with_lineage(Some(project.clone()), None, None);
        for denied in [&foreign, &agent, &stale] {
            assert!(matches!(
                service
                    .compare_recorded(denied, definition.clone(), cohorts.clone())
                    .await,
                Err(StorageError::ScopeDenied)
            ));
        }
        let mut forged = definition.clone();
        forged.measurement.accepted_exceptions = digest("a later exception set");
        let evidence = service
            .compare_recorded(&ctx, forged.clone(), cohorts.clone())
            .await
            .unwrap();
        assert_eq!(
            evidence.label_for(&forged).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert!(evidence.metrics()[0].estimate.is_none());

        let mut motivating = definition.clone();
        let ComparisonDesign::MatchedTrials {
            cases: motivating_cases,
            ..
        } = &mut motivating.design
        else {
            unreachable!()
        };
        for case in motivating_cases {
            case.origin = CaseOrigin::Motivating;
        }
        let exploratory = service
            .compare_recorded(&ctx, motivating.clone(), cohorts.clone())
            .await
            .unwrap();
        assert_eq!(
            exploratory.metrics()[0].validation_origin,
            Some(CaseOrigin::Motivating)
        );
        motivating.metrics[0].require_held_out_cases = true;
        let held_out = service
            .compare_recorded(&ctx, motivating.clone(), cohorts.clone())
            .await
            .unwrap();
        assert_eq!(
            held_out.label_for(&motivating).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert_eq!(held_out.metrics()[0].trial_cohorts[0].measured_cases, 8);
        assert_eq!(held_out.metrics()[0].validation_origin, None);

        let mut wrong_subject = definition.clone();
        wrong_subject.subject.subject.kind = EvalSubjectKind::Routing;
        let subject_mismatch = service
            .compare_recorded(&ctx, wrong_subject, cohorts.clone())
            .await
            .unwrap();
        assert!(subject_mismatch.metrics()[0].estimate.is_none());
        assert!(
            subject_mismatch.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::TrialSetupMismatch)
        );

        let mut wrong = definition;
        let ComparisonDesign::MatchedTrials {
            cases: wrong_cases, ..
        } = &mut wrong.design
        else {
            unreachable!()
        };
        wrong_cases[0].trial_measurement = Some(digest("different scorer"));
        let evidence = service
            .compare_recorded(&ctx, wrong, cohorts)
            .await
            .unwrap();
        assert!(
            evidence.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::NonComparableMeasurement)
        );

        let definition = PairedContrastDefinition {
            subject: subject(),
            snapshot: cases[0].snapshot.clone(),
            fixture: Some(cases[0].fixture.clone()),
            settings: settings(),
        };
        let baseline = pairs[0].baseline_run.clone();
        let candidate = pairs[0].candidate_run.clone();
        let source = |id: &Id| NativeTrialStepRef {
            run_id: id.clone(),
            step_id: super::id("recorded-step"),
        };
        let contrast = service
            .paired_trial_contrast(
                &ctx,
                project,
                definition,
                vec![baseline.clone()],
                vec![candidate.clone()],
                vec![
                    ContrastClaim {
                        statement: BoundedText("The final answers differ.".into()),
                        baseline: Some(source(&baseline)),
                        candidate: Some(source(&candidate)),
                    },
                    ContrastClaim {
                        statement: BoundedText("A step reference crosses to the other arm.".into()),
                        baseline: Some(source(&candidate)),
                        candidate: Some(source(&candidate)),
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(contrast.label(), EvidenceLabel::Unvalidated);
        assert_eq!(contrast.run_counts(), (1, 1));
        assert!(contrast.claims()[0].supported);
        assert!(!contrast.claims()[1].supported);
    });
}

#[test]
fn refreezing_identical_native_case_retains_one_independent_lineage() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let mut cases = cases(8);
        for case in &mut cases {
            case.case_identity = Some(digest("the same task and fixture"));
        }
        let definition = definition(
            &suite(),
            ComparisonDesign::MatchedTrials {
                settings: settings(),
                cases: cases.clone(),
            },
        );
        let pairs = native_receipts(
            &*store,
            &project,
            &cases,
            definition.measurement.binding().unwrap(),
        );
        let result = service
            .compare_recorded(
                &ctx,
                definition.clone(),
                ComparisonCohorts::NativeTrials {
                    project_id: project,
                    pairs,
                },
            )
            .await
            .unwrap();
        assert_eq!(result.metrics()[0].measured_cases, Some(1));
        assert_eq!(result.metrics()[0].complete_pairs, Some(8));
        assert_eq!(
            result.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );
    });
}

fn judge_evidence(
    store: &dyn ApplicationStore,
    project: &ProjectId,
    pairs: &[NativeTrialPair],
    session_kind: Option<&str>,
) -> (Id, Digest, Vec<RubricSelection>) {
    let project = project.clone();
    let run_id = id("comparison-rubric-run");
    let metric_id = id("comparison-rubric");
    let mut sample = Vec::new();
    let mut selections = Vec::new();
    for (index, pair) in pairs.iter().enumerate() {
        let mut outputs = Vec::new();
        for (run, candidate) in [(&pair.baseline_run, false), (&pair.candidate_run, true)] {
            let arm = if candidate { "candidate" } else { "baseline" };
            let output = id(&format!("output-{index}-{arm}"));
            let revision = if candidate {
                subject().candidate
            } else {
                subject().baseline
            };
            outputs.push(rubric::Output {
                id: output.clone(),
                arm: Some(arm.into()),
                revision: Some(revision.revision.get().to_string()),
                // The last candidate verdict cites an existing step but misquotes it.
                text: if session_kind.is_some() {
                    if candidate { "goodbye" } else { "hello" }
                } else if candidate && index == pairs.len() - 1 {
                    "Invented answer."
                } else {
                    text(candidate)
                }
                .into(),
                subject_digest: Some(revision.content),
                source: Some(if let Some(session_kind) = session_kind {
                    rubric::OutputSource::Session {
                        step: EvalStepSource {
                            session_id: run.clone(),
                            sequence: bounded(1),
                            entry_id: id(&format!("entry-{}", run.as_str())),
                            kind: BoundedText(session_kind.into()),
                        },
                    }
                } else {
                    rubric::OutputSource::Trial {
                        run: run.clone(),
                        step: id("recorded-step"),
                    }
                }),
            });
            selections.push(RubricSelection {
                source: if session_kind.is_some() {
                    WorkSource::Session {
                        session_id: run.clone(),
                    }
                } else {
                    WorkSource::NativeTrial {
                        project_id: project.clone(),
                        run_id: run.clone(),
                    }
                },
                metric_id: metric_id.clone(),
                project_id: project.clone(),
                rubric_run: run_id.clone(),
                sample_index: index,
                output_id: output,
            });
        }
        sample.push(rubric::Instance {
            id: id(&format!("instance-{index}")),
            source_blind: true,
            outputs,
        });
    }
    let manifest = rubric::Manifest {
        owner: ActorId(id("host")),
        reversed: vec![false; sample.len()],
        run: rubric::Run {
            id: run_id.clone(),
            project: project.clone(),
            suite_run: id("suite-campaign"),
            proposal: None,
            rubric: rubric::Rubric {
                id: metric_id.clone(),
                revision: revision(1),
                rule_reference: "Record format".into(),
                measurement: EvalMeasurementKind::EnforcedRule,
                instructions: "Evaluate the output for the specified criterion.".into(),
                judge: rubric::Judge {
                    model: id("judge"),
                    max_tokens: 624,
                    temperature: None,
                    votes: 3,
                },
            },
            population: "Frozen trial outputs".into(),
            population_size: sample.len() as u32,
            sample,
        },
    };
    let regression = session_kind == Some("AssistantAttempt");
    let configuration = write(store, move |tx| {
        let project = &manifest.run.project;
        let run = &manifest.run.id;
        insert(tx, project, run, "manifest".into(), &manifest, None)?;
        for index in 0..manifest.run.sample.len() {
            for ordinal in 0..3 {
                let vote = rubric::Vote {
                    blind: true,
                    request: id(&format!("request-{index}-{ordinal}")),
                    attempt: id(&format!("attempt-{index}-{ordinal}")),
                    binding: serde_json::from_value(json!({
                        "catalog_model":"judge", "upstream_model":"actual-judge", "reported_model":null,
                        "connection":"connection", "account_revision":"1", "endpoint_profile":"test",
                        "effective_effort":null,
                    })).unwrap(),
                    judgments: vec![
                        rubric::Judgment { verdict: if regression {rubric::Verdict::Pass} else {rubric::Verdict::Fail}, reason: "Observed first output.".into() },
                        rubric::Judgment { verdict: if regression {rubric::Verdict::Fail} else {rubric::Verdict::Pass}, reason: "Observed second output.".into() },
                    ],
                    grader_error: None,
                };
                insert(tx, project, run, rubric::vote_key(index, ordinal), vote, None)?;
            }
        }
        Ok(rubric::report(tx.evals(), project, run, 0)?.configuration.unwrap())
    }).unwrap();
    (
        metric_id,
        Digest::try_from(configuration).unwrap(),
        selections,
    )
}

#[test]
fn comparison_uses_calibrated_judgments_only_for_exact_producer_outputs() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let cases = cases(10);
        let rubric_pairs: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(index, case)| NativeTrialPair {
                case_id: case.id.clone(),
                baseline_run: id(&format!("runner-base-{index}")),
                candidate_run: id(&format!("runner-cand-{index}")),
            })
            .collect();
        let (rubric_id, configuration, selections) =
            judge_evidence(&*store, &project, &rubric_pairs, None);
        let mut measured = measurement(&suite());
        measured.judge = Some(configuration.clone());
        let pairs = native_receipts(&*store, &project, &cases, measured.binding().unwrap());
        let cohorts = ComparisonCohorts::NativeTrials {
            project_id: project.clone(),
            pairs,
        };

        let mut definition = definition(
            &suite(),
            ComparisonDesign::MatchedTrials {
                settings: settings(),
                cases,
            },
        );
        let mut judged = definition.metrics[0].clone();
        judged.check_id = rubric_id.clone();
        judged.source = MetricSource::CalibratedRubric {
            configuration: configuration.clone(),
        };
        definition.metrics.push(judged);
        definition.measurement.judge = Some(configuration.clone());
        let actual = service
            .compare_with_rubrics(
                &ctx,
                definition.clone(),
                cohorts.clone(),
                selections.clone(),
            )
            .await
            .unwrap();
        assert_eq!(actual.metrics()[0].label, EvidenceLabel::Improved);
        assert_eq!(actual.metrics()[1].label, EvidenceLabel::Unvalidated);
        assert_eq!(actual.metrics()[1].candidate.coverage.graded.get(), 0);
        assert!(
            actual
                .judges()
                .iter()
                .all(|observation| !observation.eligible)
        );

        let run = selections[0].rubric_run.clone();
        write(&*store, {
            let configuration = configuration.clone();
            let project = project.clone();
            move |tx| {
                insert(
                    tx,
                    &project,
                    &run,
                    "human/0/0".into(),
                    json!({"label":"fail"}),
                    Some((configuration.as_str().into(), true, true)),
                )
            }
        })
        .unwrap();
        let actual = service
            .compare_with_rubrics(
                &ctx,
                definition.clone(),
                cohorts.clone(),
                selections.clone(),
            )
            .await
            .unwrap();
        assert_eq!(actual.metrics()[1].candidate.coverage.graded.get(), 9);
        assert_eq!(actual.metrics()[1].baseline.coverage.graded.get(), 10);
        assert_eq!(
            actual.label_for(&definition).unwrap(),
            EvidenceLabel::Improved
        );
        let report = actual.judges().last().unwrap();
        assert_eq!(report.split.passed, 3);
        assert_eq!(report.calibration.agreement_rate, Some(1.0));
        assert!(!report.source_verified);
        assert!(!report.eligible);

        definition.metrics[1].source = MetricSource::CalibratedRubric {
            configuration: digest("different configured judge"),
        };
        let actual = service
            .compare_with_rubrics(&ctx, definition, cohorts, selections)
            .await
            .unwrap();
        assert_eq!(actual.metrics()[0].label, EvidenceLabel::Improved);
        assert!(
            actual.metrics()[1]
                .limitations
                .contains(&ComparisonLimitation::NonComparableMeasurement)
        );
        assert!(actual.metrics()[1].estimate.is_none());
    });
}

#[test]
fn rubric_cannot_qualify_user_input_even_when_the_text_and_revision_match() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let baseline = recorded_session(&*store, "judge-input-base", true, 1, 1);
        let candidate = recorded_session(&*store, "judge-input-cand", false, 2, 1);
        let sources = [NativeTrialPair {
            case_id: id("judge-input-case"),
            baseline_run: baseline.id.clone(),
            candidate_run: candidate.id.clone(),
        }];
        let (rubric_id, configuration, selections) =
            judge_evidence(&*store, &project, &sources, Some("UserMessage"));
        let suite = suite();
        let mut definition = definition(&suite, ComparisonDesign::Production);
        let mut metric = definition.metrics[0].clone();
        metric.check_id = rubric_id;
        metric.source = MetricSource::CalibratedRubric {
            configuration: configuration.clone(),
        };
        definition.metrics.push(metric);
        definition.measurement.judge = Some(configuration.clone());
        let config = configuration.as_str().to_owned();
        let run = selections[0].rubric_run.clone();
        write(&*store, move |tx| {
            insert(
                tx,
                &project,
                &run,
                "human/0/0".into(),
                json!({"label":"fail"}),
                Some((config, true, true)),
            )
        })
        .unwrap();
        let grader = EvalService::new(h.ids.clone(), h.clock());
        let cohort = |session: StoredSession| {
            let report = grader
                .grade_for_comparison(&*store, &session.id, &suite, &definition.measurement)
                .unwrap();
            ProductionCohort {
                from_ms: bounded(session.created_at_ms),
                until_ms: bounded(session.created_at_ms + 1),
                runs: vec![ProductionRun {
                    source: WorkSource::Session {
                        session_id: session.id,
                    },
                    stratum: CohortStratum {
                        task_kind: BoundedText("comparison".into()),
                        task_size: BoundedText("small".into()),
                        model: BoundedText("fixture".into()),
                        routing: BoundedText("native".into()),
                    },
                    report: Some(RecordedGrade {
                        report_id: report.id,
                    }),
                    prior_report: None,
                }],
            }
        };
        let cohorts = ComparisonCohorts::Production {
            baseline: cohort(baseline),
            candidate: cohort(candidate),
            overlapping_changes: vec![],
        };
        let evidence = service
            .compare_with_rubrics(&ctx, definition, cohorts, selections)
            .await
            .unwrap();
        assert_eq!(evidence.judges().len(), 2);
        assert!(
            evidence
                .judges()
                .iter()
                .all(|judge| judge.calibration.labeled == 1
                    && !judge.source_verified
                    && !judge.eligible)
        );
        assert_eq!(evidence.metrics()[1].baseline.coverage.graded.get(), 0);
        assert_eq!(evidence.metrics()[1].candidate.coverage.graded.get(), 0);
    });
}

#[test]
fn only_native_arms_prepared_for_the_active_suite_can_qualify_a_proposal() {
    use devworks_core::services::evals::{adoption, measurement};
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let scope = ConfigScope::Project(project.clone());
        let cases = cases(16);
        let mut definition = definition(
            &suite(),
            ComparisonDesign::MatchedTrials {
                cases: cases.clone(),
                settings: settings(),
            },
        );
        let measure_scope = ConfigScope::Workspace;
        let metrics = definition.metrics.clone();
        let declared_cases = cases.clone();
        let (item, revision) = write(&*store, move |tx| {
            let mut item = StoredInstructionItem {
                id: suite().id,
                kind: InstructionKind::Suite,
                name: "Recorded proxy".into(),
                scope: measure_scope,
                origin: InstructionOrigin::Harness,
                root_path: Some("evals".into()),
                source_path: Some("evals/recorded".into()),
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
            let mut projects = std::collections::BTreeMap::new();
            let mut resources = Vec::new();
            for case in declared_cases {
                let path = format!("cases/{}.jsonl", case.id.as_str());
                projects.insert(
                    path.clone(),
                    measurement::SuiteCaseProject {
                        share_with_build_workers: false,
                        project: ProjectId(id("held-out-origin")),
                        case_identity: case.case_identity.unwrap(),
                        snapshot: Some(case.snapshot.clone()),
                        fixture: Some(case.fixture),
                        check_id: Some(id("check")),
                        scorer_digest: case.trial_measurement,
                    },
                );
                resources.push(json!({"path":path,"sha256":case.snapshot}));
            }
            let parsed = devworks_core::services::instructions::suite::Parsed {
                description: None,
                comparison: Some(measurement::SuiteCriteria {
                    target_metric: id("check"),
                    metrics,
                    case_projects: projects,
                }),
                measures: vec![subject().subject],
                checks: suite().checks.0,
                exceptions: vec![],
            };
            let revision = StoredInstructionRevision {
                instruction_id: item.id.clone(),
                revision: 1,
                content: json!({}),
                content_digest: digest("approved-suite").as_str().into(),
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
        definition.measurement = measurement::resolve(&item, &revision)
            .unwrap()
            .unwrap()
            .measurement;
        let skill = StoredInstructionItem {
            id: subject().source_id,
            kind: InstructionKind::Skill,
            name: subject().subject.name.0,
            scope: scope.clone(),
            origin: InstructionOrigin::Harness,
            root_path: Some("skills".into()),
            source_path: Some("skills/example".into()),
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: false,
            version: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            confined_project: None,
        };
        let absent = adoption::absent_skill_revision(&skill).unwrap();
        write(&*store, move |tx| {
            tx.instructions().insert_instruction_item(&skill)
        })
        .unwrap();
        definition.subject.baseline = absent.clone();
        let change: adoption::Change = serde_json::from_value(json!(definition.subject)).unwrap();
        let service = supervisor(&h, store.clone());
        let prepared = service
            .proposal_preparation(&ctx, scope.clone(), change.clone())
            .await
            .unwrap();
        let pairs = bound_native_receipts(
            &*store,
            &project,
            &cases,
            definition.measurement.binding().unwrap(),
            Some(prepared.clone()),
            [false, true],
            Some(absent.clone()),
        );
        let show = || read(&*store, |s| adoption::evidence(s, &scope, &change));
        assert_eq!(show()["label"], "unvalidated");
        service
            .record_proposal_comparison(
                &ctx,
                scope.clone(),
                change.clone(),
                prepared.clone(),
                project.clone(),
                definition.clone(),
                pairs.clone(),
                vec![],
            )
            .await
            .unwrap();
        let first = &cases[0];
        read(&*store, |read| {
            let binding = definition.measurement.binding()?;
            let source = first.case_identity.as_ref().unwrap();
            let scorer = first.trial_measurement.as_ref().unwrap();
            adoption::authorize_trial_case(
                read,
                &scope,
                &change.subject,
                Some(&binding),
                source,
                &first.snapshot,
                &first.fixture,
                &id("check"),
                scorer,
            )?;
            assert!(
                adoption::authorize_trial_case(
                    read,
                    &scope,
                    &change.subject,
                    Some(&binding),
                    source,
                    &first.snapshot,
                    &first.fixture,
                    &id("different-check"),
                    scorer
                )
                .is_err()
            );
            assert!(
                adoption::authorize_trial_case(
                    read,
                    &scope,
                    &change.subject,
                    Some(&binding),
                    source,
                    &first.snapshot,
                    &first.fixture,
                    &id("check"),
                    &digest("wrong scorer")
                )
                .is_err()
            );
            Ok(())
        });
        let exact = show();
        assert_eq!(exact["label"], "improved", "{exact}");
        let toggle = |enabled| {
            write(&*store, move |tx| {
                let mut skill = tx
                    .instructions()
                    .instruction_item(&subject().source_id)?
                    .unwrap();
                skill.enabled = enabled;
                skill.version += 1;
                tx.instructions().update_instruction_item(&skill)
            })
            .unwrap();
        };
        toggle(false);
        assert_eq!(show()["label"], "unvalidated");
        toggle(true);
        assert_eq!(show()["label"], "improved");

        assert_eq!(
            exact["suites"][0]["comparison"]["metrics"][0]["baselineRuns"],
            16
        );
        let mut forged_pairs = pairs.clone();
        let original = forged_pairs[0].candidate_run.clone();
        let forged_id = id("trial-forged-check");
        let owner_project = project.clone();
        let selected = forged_id.clone();
        write(&*store, move |tx| {
            let mut forged = load_receipt(tx.evals(), &owner_project, &original)?.unwrap();
            forged.id = selected.clone();
            forged.check_id = id("different-check");
            insert(
                tx,
                &owner_project,
                &selected,
                "trial/receipt".into(),
                forged,
                None,
            )
        })
        .unwrap();
        forged_pairs[0].candidate_run = forged_id;
        service
            .record_proposal_comparison(
                &ctx,
                scope.clone(),
                change.clone(),
                prepared.clone(),
                project.clone(),
                definition.clone(),
                forged_pairs,
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(show()["label"], "unvalidated");

        for (outcomes, label) in [([true, false], "regressed"), ([true, true], "inconclusive")] {
            let cases = bound_native_receipts(
                &*store,
                &project,
                &cases,
                definition.measurement.binding().unwrap(),
                Some(prepared.clone()),
                outcomes,
                Some(absent.clone()),
            );
            service
                .record_proposal_comparison(
                    &ctx,
                    scope.clone(),
                    change.clone(),
                    prepared.clone(),
                    project.clone(),
                    definition.clone(),
                    cases,
                    vec![],
                )
                .await
                .unwrap();
            assert_eq!(show()["label"], label);
        }
        let mut other = definition.clone();
        if let ComparisonDesign::MatchedTrials { cases, .. } = &mut other.design {
            cases[0].snapshot = digest("changed only frozen input");
        }
        service
            .record_proposal_comparison(
                &ctx,
                scope.clone(),
                change.clone(),
                prepared.clone(),
                project.clone(),
                other,
                pairs.clone(),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(show()["label"], "unvalidated");
        let mut alternative = change.clone();
        alternative.candidate.content = digest("different bytes");
        assert_eq!(
            read(&*store, |s| adoption::evidence(s, &scope, &alternative))["label"],
            "unvalidated"
        );
        assert!(
            service
                .record_proposal_comparison(
                    &ctx,
                    scope.clone(),
                    alternative,
                    prepared,
                    project,
                    definition,
                    pairs,
                    vec![]
                )
                .await
                .is_err()
        );
    });
}

#[test]
fn shared_paired_contrast_keeps_claims_and_step_references_in_the_originating_project() {
    use devworks_core::services::evals::adoption;
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed_work(&*store);
        let project = ProjectId(id("project"));
        let project_owner = comparison_context(&*store);
        let owner = principal(&*store, "workspace-reviewer", PrincipalKind::Human);
        let scope = ConfigScope::Workspace;
        let change: adoption::Change = serde_json::from_value(json!(subject())).unwrap();
        let service = supervisor(&h, store.clone());
        let prepared = service
            .proposal_preparation(&owner, scope.clone(), change.clone())
            .await
            .unwrap();
        let cases = cases(1);
        let pairs = bound_native_receipts(
            &*store,
            &project,
            &cases,
            digest("unused-suite"),
            Some(prepared.clone()),
            [false, true],
            None,
        );
        let pair = &pairs[0];
        let definition = PairedContrastDefinition {
            subject: subject(),
            snapshot: cases[0].snapshot.clone(),
            fixture: Some(cases[0].fixture.clone()),
            settings: settings(),
        };
        let step = |run: &Id| NativeTrialStepRef {
            run_id: run.clone(),
            step_id: id("recorded-step"),
        };
        let claim = || ContrastClaim {
            statement: BoundedText("Project private observation.".into()),
            baseline: Some(step(&pair.baseline_run)),
            candidate: Some(step(&pair.candidate_run)),
        };
        for ctx in [&project_owner, &owner] {
            let published = service
                .record_proposal_contrast(
                    ctx,
                    scope.clone(),
                    change.clone(),
                    prepared.clone(),
                    project.clone(),
                    definition.clone(),
                    vec![pair.baseline_run.clone()],
                    vec![pair.candidate_run.clone()],
                    vec![claim()],
                )
                .await;
            if ctx.project_id().is_some() {
                assert!(matches!(published, Err(StorageError::ScopeDenied)));
            } else {
                published.unwrap();
            }
        }
        let shown = read(&*store, |s| adoption::evidence(s, &scope, &change));
        assert_eq!(shown["label"], "unvalidated");
        let contrast = &shown["pairedContrast"];
        assert_eq!(contrast["supportedClaims"], 1);
        assert_eq!(contrast["baselineRunCount"], 1);
        assert!(
            !contrast.to_string().contains("Project private")
                && !contrast.to_string().contains("runner-base")
        );
        let full = read(&*store, |s| {
            s.configuration().current(
                &ConfigScope::Project(project.clone()),
                &format!(
                    "eval.contrast.{}",
                    contrast["evidenceDigest"].as_str().unwrap()
                ),
            )
        })
        .unwrap();
        assert_eq!(
            full.body["claims"][0]["statement"],
            "Project private observation."
        );
    });
}

#[test]
fn monitor_resolves_durable_calibrated_outputs_and_revisits_an_unlabeled_population() {
    use super::monitor::seed_revisions;
    use devworks_core::protocol::EventId;
    let h = Harness::new();
    runtime().block_on(async {
        let store=h.open();seed_work(&*store);
        let ctx=comparison_context(&*store);
        let project=ProjectId(id("project"));
        let mut pairs=Vec::new();
        for i in 0..12 {
            let make=|arm:&str,n,good|recorded_session_with_skill(&*store,&format!("{arm}-{i}"),good,n,1,true,"skill",true,"AssistantAttempt").id;
            pairs.push(NativeTrialPair{case_id:id(&format!("case-{i}")),baseline_run:make("old",1,true),candidate_run:make("new",2,false)});
        }
        let (metric,config,runs)=judge_evidence(&*store,&project,&pairs,Some("AssistantAttempt"));
        h.advance(2);
        let anchor=ctx.principal().clone();
        let snapshot=serde_json::from_value::<EvalSuiteSnapshot>(json!({"id":"measured-rubric","name":"Approved judge","revision":"2","checks":[{"id":"check","ruleRef":"ordinary transcript","measurement":"Proxy","predicate":{"kind":"TranscriptContains","entryKind":"AssistantAttempt","text":"e"}}]})).unwrap();
        let project_copy=project.clone(); let config_copy=config.clone();
        write(&*store,move|tx|{
            let base=definition(&snapshot,ComparisonDesign::Production);
            let mut judged=base.metrics[0].clone();judged.check_id=metric.clone();judged.source=MetricSource::CalibratedRubric{configuration:config_copy};
            let origin=json!({"suite":{"comparison":{"metrics":[base.metrics[0],judged],"targetMetric":metric},"measures":[subject().subject],"checks":snapshot.checks,"exceptions":[]}});
            seed_revisions(tx,InstructionKind::Suite,snapshot.id.as_str(),&snapshot.name.0,ConfigScope::Workspace,vec![(digest("earlier suite"),origin)])?;
            let mut rev=tx.instructions().instruction_revision(&snapshot.id,1)?.unwrap();
            rev.revision=2;rev.content_digest=digest("versioned judged suite").as_str().into();rev.resources=json!([{"path":"rubrics/check","sha256":digest("rubric bytes")}]);
            tx.instructions().insert_instruction_revision(&rev)?;
            let mut item=tx.instructions().instruction_item(&snapshot.id)?.unwrap();item.latest_revision=2;item.active_revision=Some(2);item.version+=1;tx.instructions().update_instruction_item(&item)?;
            seed_revisions(tx,InstructionKind::Skill,"skill","Example skill",ConfigScope::Project(project_copy.clone()),vec![(subject().baseline.content,json!({})),(subject().candidate.content,json!({}))])?;
            tx.decisions().bind_notification_user(&anchor)?;
            tx.history().append(NewEvent{id:EventId(id("judge-adoption")),actor:anchor,project_id:Some(project_copy),root_id:None,operation_id:None,aggregate_kind:"eval_adoption".into(),aggregate_id:"skill".into(),aggregate_revision:2,kind:"EvalSubjectAdopted".into(),payload:json!({"scope":"project:project","subject":subject()})})?;
            Ok(())
        }).unwrap();
        h.advance(6);
        let evals=EvalSupervisor::new(store.clone(),Arc::new(EvalService::new(h.ids.clone(),h.clock())),vec![]);
        let alerts=||read(&*store,|r|Ok(r.history().page(&EventFilter::Aggregate{kind:"eval_regression".into(),id:"skill".into()},0,10)?.events));
        evals.tick().await.unwrap();assert!(alerts().is_empty());
        write(&*store,move|tx|insert(tx,&project,&runs[0].rubric_run,"human/0/0".into(),json!({"label":"pass"}),Some((config.as_str().into(),true,true)))).unwrap();
        evals.tick().await.unwrap();
        let published=alerts();assert_eq!(published.len(),1);
        let report=&published[0].payload["comparison"];
        assert_eq!(report["judges"].as_array().unwrap().len(),24);
        assert!(report["judges"].as_array().unwrap().iter().all(|j|j["eligible"]==true));
        evals.drain().await;
    });
}
