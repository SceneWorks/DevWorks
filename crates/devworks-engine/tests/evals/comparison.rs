use super::*;
use devworks_core::fingerprint::{canonical_digest, sha256_hex};
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::{EvalStepSource, EvalSubjectKind, EvalSubjectRef};
use devworks_core::protocol::support::{BoundedText, Probability};
use devworks_core::protocol::{Counter, Revision};
use devworks_core::services::evals::attribution::{REVISION_CATEGORIES, revision_manifest};
use devworks_core::services::evals::comparison::*;
use devworks_core::services::sessions::transcript::{ContextSourceInput, SourceDisposition};

fn digest(name: &str) -> Digest {
    Digest::try_from(sha256_hex(name.as_bytes())).unwrap()
}
fn settings() -> TrialSettings {
    TrialSettings {
        models: digest("models"),
        tools: digest("tools"),
        budgets: digest("budgets"),
        environment: digest("environment"),
        other: digest("other settings"),
    }
}
fn bounded(n: i64) -> Counter {
    Counter::new(n).unwrap()
}
fn revision(n: i64) -> Revision {
    Revision::new(n).unwrap()
}
fn subject() -> SubjectComparison {
    let version = |n| SubjectRevision {
        revision: revision(n),
        content: digest(&format!("revision-{n}")),
    };
    SubjectComparison {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::Skill,
            name: BoundedText("Example skill".into()),
        },
        source_id: id("skill"),
        baseline: version(1),
        candidate: version(2),
    }
}
fn measurement(suite: &EvalSuiteSnapshot) -> MeasurementRevision {
    MeasurementRevision {
        suite_id: suite.id.clone(),
        suite_revision: suite.revision.clone(),
        suite_content: digest(&format!("suite revision {}", suite.revision.get())),
        cases: digest("cases"),
        fixtures: digest("fixtures"),
        grader: digest("grader"),
        judge: None,
        accepted_exceptions: digest("empty exceptions"),
        session_evaluator: Digest::try_from(
            canonical_digest(&json!({"evaluator": "recorded-eval-v1", "suite": suite})).unwrap(),
        )
        .unwrap(),
        mcp_evaluator: None,
    }
}
fn definition(suite: &EvalSuiteSnapshot, design: ComparisonDesign) -> ComparisonDefinition {
    ComparisonDefinition {
        subject: subject(),
        measurement: measurement(suite),
        target_metric: id("check"),
        metrics: vec![MetricDefinition {
            check_id: id("check"),
            source: MetricSource::RecordedCheck,
            direction: MetricDirection::HigherIsBetter,
            method: MetricMethod::DifferenceInMeanRunPassRates,
            uncertainty: UncertaintyMethod::Hoeffding,
            confidence: Probability::new(0.95).unwrap(),
            minimum_effect: Probability::new(0.1).unwrap(),
            minimum_sample: 2,
            minimum_coverage: Probability::new(0.85).unwrap(),
            provisional: false,
        }],
        design,
    }
}
fn host_grade(
    harness: &Harness,
    store: &dyn ApplicationStore,
    session: &StoredSession,
    suite: &EvalSuiteSnapshot,
) -> RecordedGrade {
    let grader = EvalService::new(harness.ids.clone(), harness.clock());
    let report = grader
        .grade_automatically(store, &session.id, suite)
        .unwrap();
    RecordedGrade {
        report_id: report.id,
        measurement_binding: measurement(suite).binding().unwrap(),
    }
}
fn run(
    session: &StoredSession,
    subject_revision: SubjectRevision,
    snapshot: Digest,
    fixture: Option<Digest>,
) -> TrialRun {
    TrialRun {
        transcript: TranscriptBoundary {
            session_id: session.id.clone(),
            revision: revision(session.revision),
            sequence: bounded(session.last_durable_sequence()),
        },
        subject: subject().source_id,
        subject_revision,
        snapshot,
        fixture,
        settings: settings(),
        isolation_verified: true,
    }
}
fn recorded_session(
    store: &dyn ApplicationStore,
    name: &str,
    passed: bool,
    subject_revision: i64,
    route_revision: i64,
) -> StoredSession {
    let session = StoredSession {
        id: id(name),
        conversation_id: id(&format!("conversation-{name}")),
        agent_id: ActorId(id("host")),
        project_id: None,
        root_id: None,
        title: name.into(),
        context_epoch: 0,
        revision: 1,
        created_by: ActorId(id("host")),
        created_at_ms: T0 + subject_revision,
        closed_at_ms: Some(T0 + subject_revision),
        closed_by: Some(ActorId(id("host"))),
        next_sequence: 2,
        checkpoint_sequence: 0,
    };
    let out = session.clone();
    write(store, move |tx| {
        tx.sessions().insert_session(&session)?;
        tx.sessions().insert_entry(&StoredEntry {
            session_id: session.id.clone(),
            sequence: 1,
            entry_id: id(&format!("entry-{}", session.id.as_str())),
            batch_id: id("batch"),
            context_epoch: 0,
            actor: session.agent_id,
            kind: "UserMessage".into(),
            created_at_ms: session.created_at_ms,
            body: json!({"kind": "UserMessage", "content": [{"kind": "Text", "text": if passed { "hello" } else { "goodbye" }}]}),
        })?;
        let mut sources: Vec<_> = REVISION_CATEGORIES.iter().map(|kind| {
            let (source, revision, tokens) = match *kind {
                "eval.skill" => (id("skill"), subject_revision, 1),
                "eval.routing" => (id("router-setting"), route_revision, 1),
                _ => (id(&format!("none-{}", kind.replace('.', "-"))), 1, 0),
            };
            ContextSourceInput {
                source_id: source,
                kind: (*kind).into(),
                source_revision: revision,
                artifact: None,
                token_estimate: tokens,
                disposition: SourceDisposition::Included,
            }
        }).collect();
        sources.push(revision_manifest(&sources)?);
        for (index, source) in sources.into_iter().enumerate() {
            tx.sessions().insert_context_source(&StoredContextSource {
                session_id: session.id.clone(),
                epoch: 0,
                ordinal: index as i64 + 1,
                source_id: source.source_id,
                kind: source.kind,
                source_revision: source.source_revision,
                artifact: None,
                token_estimate: source.token_estimate,
                disposition: "Included".into(),
                sequence: 1,
            })?;
        }
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn comparison_trials_measure_both_arms_and_fail_closed_on_identity_and_coverage() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        let suite = suite();
        let cases: Vec<_> = (0..16)
            .map(|index| FrozenCase {
                id: id(&format!("case-{index}")),
                snapshot: digest(&format!("snapshot-{index}")),
                fixture: digest("fixture"),
                origin: if index == 0 {
                    CaseOrigin::Motivating
                } else {
                    CaseOrigin::Independent
                },
                trial_measurement: None,
            })
            .collect();
        let mut pairs = vec![];
        for (index, case) in cases.iter().enumerate() {
            let baseline =
                recorded_session(&*store, &format!("baseline-{index}"), index == 0, 1, 1);
            let candidate = recorded_session(&*store, &format!("candidate-{index}"), true, 2, 1);
            pairs.push(TrialPair {
                case_id: case.id.clone(),
                baseline: run(
                    &baseline,
                    subject().baseline,
                    case.snapshot.clone(),
                    Some(case.fixture.clone()),
                ),
                candidate: run(
                    &candidate,
                    subject().candidate,
                    case.snapshot.clone(),
                    Some(case.fixture.clone()),
                ),
                baseline_report: Some(host_grade(&h, &*store, &baseline, &suite)),
                candidate_report: Some(host_grade(&h, &*store, &candidate, &suite)),
            });
        }
        let mut definition = definition(
            &suite,
            ComparisonDesign::MatchedTrials {
                settings: settings(),
                cases: cases.clone(),
            },
        );
        let result = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            result.label_for(&definition).unwrap(),
            EvidenceLabel::Improved
        );
        let metric = &result.metrics()[0];
        assert_eq!(metric.baseline.coverage.passed.get(), 1);
        assert_eq!(metric.candidate.coverage.graded.get(), 16);
        assert_eq!(metric.measured_cases, Some(16));
        assert_eq!(metric.planned_cases, Some(16));
        assert_eq!(metric.complete_pairs, Some(16));
        assert_eq!(metric.estimate.as_ref().unwrap().difference, 15.0 / 16.0);
        assert!(!metric.baseline.revision_groups[0].mixed);

        let mut changed = definition.clone();
        changed.subject.subject.name = BoundedText("Another named subject".into());
        assert_eq!(
            result.label_for(&changed).unwrap(),
            EvidenceLabel::Unvalidated
        );
        for field in [
            "candidate",
            "baseline",
            "suite",
            "cases",
            "fixtures",
            "grader",
            "judge",
            "exceptions",
            "settings",
        ] {
            let mut changed = definition.clone();
            match field {
                "candidate" => changed.subject.candidate.content = digest("changed"),
                "baseline" => changed.subject.baseline.content = digest("changed"),
                "suite" => changed.measurement.suite_content = digest("changed"),
                "cases" => changed.measurement.cases = digest("changed"),
                "fixtures" => changed.measurement.fixtures = digest("changed"),
                "grader" => changed.measurement.grader = digest("changed"),
                "judge" => changed.measurement.judge = Some(digest("changed")),
                "exceptions" => changed.measurement.accepted_exceptions = digest("changed"),
                "settings" => {
                    let ComparisonDesign::MatchedTrials { settings, .. } = &mut changed.design
                    else {
                        unreachable!()
                    };
                    settings.tools = digest("changed");
                }
                _ => unreachable!(),
            }
            assert_eq!(
                result.label_for(&changed).unwrap(),
                EvidenceLabel::Unvalidated,
                "{field}"
            );
        }

        let mut changed = definition.clone();
        changed.measurement.accepted_exceptions = digest("changed");
        let stale_reports = service
            .compare_recorded(
                changed.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            stale_reports.label_for(&changed).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert!(
            stale_reports.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::NonComparableMeasurement)
        );

        definition.metrics[0].direction = MetricDirection::LowerIsBetter;
        let result = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            result.label_for(&definition).unwrap(),
            EvidenceLabel::Regressed
        );

        definition.metrics[0].minimum_effect = Probability::new(0.99).unwrap();
        let result = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            result.label_for(&definition).unwrap(),
            EvidenceLabel::Inconclusive
        );
        assert!(result.metrics()[0].estimate.as_ref().unwrap().lower > 0.0);

        definition.metrics[0].minimum_effect = Probability::new(0.1).unwrap();
        let insufficient = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs[..4].to_vec(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            insufficient.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );
        definition.design = ComparisonDesign::MatchedTrials {
            settings: settings(),
            cases: cases[..4].to_vec(),
        };
        let uncertain = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs[..4].to_vec(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            uncertain.label_for(&definition).unwrap(),
            EvidenceLabel::Inconclusive
        );
        assert!(uncertain.metrics()[0].estimate.as_ref().unwrap().lower <= 0.0);
        let single = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials {
                    pairs: pairs[..1].to_vec(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            single.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );

        let mut incomplete = pairs[..4].to_vec();
        incomplete[0].candidate_report = None;
        let sparse = service
            .compare_recorded(
                definition.clone(),
                ComparisonCohorts::MatchedTrials { pairs: incomplete },
            )
            .await
            .unwrap();
        assert_eq!(
            sparse.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert_eq!(sparse.metrics()[0].candidate.coverage.ungraded.get(), 1);

        let mut mismatched = pairs[..4].to_vec();
        mismatched[0].candidate.settings.models = digest("different other models");
        let mismatch = service
            .compare_recorded(
                definition,
                ComparisonCohorts::MatchedTrials { pairs: mismatched },
            )
            .await
            .unwrap();
        assert!(mismatch.metrics()[0].estimate.is_none());
        assert!(
            mismatch.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::TrialSetupMismatch)
        );
    });
}

#[test]
fn comparison_production_keeps_regrade_provenance_and_discloses_confounding() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        let suite = suite();
        let definition = definition(&suite, ComparisonDesign::Production);
        let prior_suite = EvalSuiteSnapshot {
            revision: revision(2),
            ..suite.clone()
        };
        let cohort = |candidate: bool, route_revision| {
            let version = if candidate { 2 } else { 1 };
            let mut runs = Vec::new();
            let mut prior = None;
            for index in 0..8 {
                let session = recorded_session(
                    &*store,
                    &format!("production-{version}-{route_revision}-{index}"),
                    !candidate,
                    version,
                    route_revision,
                );
                if !candidate && index == 0 {
                    prior = Some(host_grade(&h, &*store, &session, &prior_suite));
                }
                runs.push(ProductionRun {
                    source: WorkSource::Session {
                        session_id: session.id.clone(),
                    },
                    stratum: CohortStratum {
                        task_kind: BoundedText("maintenance".into()),
                        task_size: BoundedText(if candidate { "small" } else { "medium" }.into()),
                        model: BoundedText("recorded-model".into()),
                        routing: BoundedText(format!("route-{route_revision}")),
                    },
                    report: Some(host_grade(&h, &*store, &session, &suite)),
                    prior_report: None,
                });
            }
            (
                ProductionCohort {
                    from_ms: bounded(T0 + version),
                    until_ms: bounded(T0 + version + 1),
                    runs,
                },
                prior,
            )
        };
        let compare = |baseline, candidate, overlapping_changes| {
            service.compare_recorded(
                definition.clone(),
                ComparisonCohorts::Production {
                    baseline,
                    candidate,
                    overlapping_changes,
                },
            )
        };
        let (mut baseline, prior) = cohort(false, 1);
        let (candidate, _) = cohort(true, 1);
        let common = baseline.runs[0].report.take().unwrap();
        baseline.runs[0].report = prior.clone();
        let evidence = compare(baseline.clone(), candidate.clone(), vec![])
            .await
            .unwrap();
        assert_eq!(
            evidence.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert!(evidence.metrics()[0].estimate.is_none());
        assert!(
            evidence.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::NonComparableMeasurement)
        );

        baseline.runs[0].report = Some(common);
        baseline.runs[0].prior_report = prior.clone();
        let evidence = compare(baseline.clone(), candidate.clone(), vec![])
            .await
            .unwrap();
        assert_eq!(
            evidence.label_for(&definition).unwrap(),
            EvidenceLabel::Regressed
        );
        assert_eq!(
            evidence.baseline().reports[0].prior_report,
            prior.map(|grade| grade.report_id)
        );
        assert_eq!(evidence.baseline().strata[0].stratum.task_size.0, "medium");
        assert_eq!(evidence.candidate().strata[0].stratum.task_size.0, "small");
        assert_eq!(evidence.candidate().strata[0].runs, 8);

        let mut changed_retention = baseline.clone();
        let old: EvalSuiteSnapshot = serde_json::from_value(json!({
            "id":"suite", "revision":"3", "name":"Historical record requirements",
            "checks":[{"id":"check","ruleRef":"Recorded session","measurement":"Proxy",
                "predicate":{"kind":"RecordFieldEquals","source":"Session","pointer":"/title","expected":"test"}}]
        })).unwrap();
        let retained_session = read(&*store, |snapshot| snapshot.sessions().session(&id("production-1-1-0"))).unwrap();
        changed_retention.runs[0].prior_report = Some(host_grade(&h, &*store, &retained_session, &old));
        let evidence = compare(changed_retention, candidate.clone(), vec![]).await.unwrap();
        assert_eq!(evidence.label_for(&definition).unwrap(), EvidenceLabel::Unvalidated);
        assert!(evidence.metrics()[0].limitations.contains(&ComparisonLimitation::NonComparableMeasurement));

        let (changed, _) = cohort(true, 2);
        let evidence = compare(
            baseline,
            changed,
            vec![BoundedText("Simultaneous prompt change".into())],
        )
        .await
        .unwrap();
        assert_eq!(
            evidence.label_for(&definition).unwrap(),
            EvidenceLabel::Unvalidated
        );
        assert!(evidence.metrics()[0].estimate.is_some());
        assert!(
            evidence.metrics()[0]
                .limitations
                .contains(&ComparisonLimitation::Confounded)
        );
        assert_eq!(evidence.overlapping_changes().len(), 1);
        assert_eq!(
            evidence.recorded_revision_changes()[0].source_id,
            id("router-setting")
        );
    });
}

#[test]
fn comparison_paired_contrast_resolves_actual_arm_steps_and_stays_unvalidated() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        let baseline = session(&*store, "contrast-baseline", true, None);
        let candidate = session(&*store, "contrast-candidate", true, None);
        let definition = PairedContrastDefinition {
            subject: subject(),
            snapshot: digest("frozen task"),
            fixture: None,
            settings: settings(),
        };
        let a = run(
            &baseline,
            subject().baseline,
            definition.snapshot.clone(),
            None,
        );
        let b = run(
            &candidate,
            subject().candidate,
            definition.snapshot.clone(),
            None,
        );
        let link = |session: &StoredSession| EvalStepSource {
            session_id: session.id.clone(),
            sequence: bounded(1),
            entry_id: id(&format!("entry-{}", session.id.as_str())),
            kind: BoundedText("UserMessage".into()),
        };
        let claims = vec![
            ContrastClaim {
                statement: BoundedText("The ordered steps exist".into()),
                baseline: Some(link(&baseline)),
                candidate: Some(link(&candidate)),
            },
            ContrastClaim {
                statement: BoundedText("One reference borrowed the other arm".into()),
                baseline: Some(link(&candidate)),
                candidate: Some(link(&candidate)),
            },
            ContrastClaim {
                statement: BoundedText("One reference names a nonexistent entry".into()),
                baseline: Some(link(&baseline)),
                candidate: Some(EvalStepSource {
                    entry_id: id("missing"),
                    ..link(&candidate)
                }),
            },
            ContrastClaim {
                statement: BoundedText("The candidate never supplied a reference".into()),
                baseline: Some(link(&baseline)),
                candidate: None,
            },
        ];
        let contrast = service
            .paired_contrast(definition.clone(), vec![a.clone()], vec![b.clone()], claims)
            .await
            .unwrap();
        assert_eq!(contrast.run_counts(), (1, 1));
        assert_eq!(contrast.label(), EvidenceLabel::Unvalidated);
        assert_eq!(
            contrast
                .claims()
                .iter()
                .map(|claim| claim.supported)
                .collect::<Vec<_>>(),
            [true, false, false, false]
        );
        assert!(contrast.claims()[1].baseline.is_none());
        assert!(contrast.claims()[2].candidate.is_none());
        assert!(!contrast.is_stale(&definition).unwrap());
        for name in ["baseline", "candidate", "snapshot"] {
            let mut current = definition.clone();
            match name {
                "baseline" => current.subject.baseline.content = digest("changed"),
                "candidate" => current.subject.candidate.content = digest("changed"),
                _ => current.snapshot = digest("changed"),
            }
            assert!(contrast.is_stale(&current).unwrap(), "{name}");
        }
        let mut changed = b;
        changed.settings.budgets = digest("different budgets");
        assert!(
            service
                .paired_contrast(definition, vec![a], vec![changed], vec![])
                .await
                .is_err()
        );
    });
}

#[path = "native_sources.rs"]
mod native_sources;
