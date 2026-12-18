use super::*;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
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
            require_held_out_cases: false,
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
        .grade_for_comparison(store, &session.id, suite, &measurement(suite))
        .unwrap();
    RecordedGrade {
        report_id: report.id,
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
        case_identity: None,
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
    recorded_session_at_boundary(store, name, passed, subject_revision, route_revision, true)
}

fn recorded_session_at_boundary(
    store: &dyn ApplicationStore,
    name: &str,
    passed: bool,
    subject_revision: i64,
    route_revision: i64,
    terminal: bool,
) -> StoredSession {
    recorded_session_with_skill(
        store,
        name,
        passed,
        subject_revision,
        route_revision,
        terminal,
        "skill",
        true,
        "UserMessage",
    )
}
#[allow(
    clippy::too_many_arguments,
    reason = "Fixtures declare each distinct source and instruction input explicitly"
)]
fn recorded_session_with_skill(
    store: &dyn ApplicationStore,
    name: &str,
    passed: bool,
    subject_revision: i64,
    route_revision: i64,
    terminal: bool,
    skill: &str,
    complete: bool,
    entry_kind: &str,
) -> StoredSession {
    recorded_session_in(
        store,
        name,
        passed,
        subject_revision,
        route_revision,
        terminal,
        skill,
        complete,
        entry_kind,
        None,
    )
}

/// A recorded open worker session of the execution root `root`.
fn recorded_root_session(
    store: &dyn ApplicationStore,
    name: &str,
    passed: bool,
    subject_revision: i64,
    root: &str,
) -> StoredSession {
    recorded_session_in(
        store,
        name,
        passed,
        subject_revision,
        1,
        false,
        "skill",
        true,
        "UserMessage",
        Some(root),
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "Fixtures declare each distinct source and instruction input explicitly"
)]
fn recorded_session_in(
    store: &dyn ApplicationStore,
    name: &str,
    passed: bool,
    subject_revision: i64,
    route_revision: i64,
    terminal: bool,
    skill: &str,
    complete: bool,
    entry_kind: &str,
    root: Option<&str>,
) -> StoredSession {
    let skill = id(skill);
    let entry_kind = entry_kind.to_owned();
    let session = StoredSession {
        id: id(name),
        conversation_id: id(&format!("conversation-{name}")),
        agent_id: ActorId(id("host")),
        project_id: Some(ProjectId(id("project"))),
        root_id: root.map(|r| RootId(id(r))),
        title: name.into(),
        context_epoch: 0,
        revision: 1,
        created_by: ActorId(id("host")),
        created_at_ms: T0 + subject_revision,
        closed_at_ms: terminal.then_some(T0 + subject_revision),
        closed_by: terminal.then(|| ActorId(id("host"))),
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
            kind: entry_kind.clone(),
            created_at_ms: session.created_at_ms,
            body: if entry_kind=="AssistantAttempt" {json!({"kind":"AssistantAttempt","requestId":"native-request","attemptId":"native-attempt","visibleText":if passed{"hello"}else{"goodbye"},"interrupted":false})} else {json!({"kind": "UserMessage", "content": [{"kind": "Text", "text": if passed { "hello" } else { "goodbye" }}]})},
        })?;
        let mut sources: Vec<_> = REVISION_CATEGORIES.iter().map(|kind| {
            let (source, revision, tokens) = match *kind {
                "eval.skill" => (skill.clone(), subject_revision, 1),
                "eval.routing" => (id("router-setting"), route_revision, 1),
                _ => (id(&format!("none-{}", kind.replace('.', "-"))), 1, 0),
            };
            ContextSourceInput {
                source_id: source,
                kind: (*kind).into(),
                source_revision: revision,
                artifact: (*kind == "eval.skill").then(|| devworks_core::protocol::provider::ArtifactRef {
                    artifact_id: id("subject-artifact"),
                    version_id: id("subject-content"),
                    sha256: digest(&format!("revision-{subject_revision}")),
                    byte_length: bounded(1),
                    media_type: "text/plain".into(),
                }),
                token_estimate: tokens,
                disposition: SourceDisposition::Included,
            }
        }).collect();
        if route_revision == 2 {
            sources.push(ContextSourceInput {
                source_id: id("new-route-tool"), kind: "eval.tool".into(), source_revision: 1,
                artifact: None, token_estimate: 1, disposition: SourceDisposition::Included,
            });
            // Any applied execution policy, guarded or context-only, is recorded only on the
            // turns it governed.
            sources.push(ContextSourceInput {
                source_id: devworks_core::services::evals::policy::Policy::source(),
                kind: "eval.policy".into(), source_revision: 1,
                artifact: None, token_estimate: 1, disposition: SourceDisposition::Included,
            });
        }
        if complete {sources.push(revision_manifest(&sources)?);}
        for (index, source) in sources.into_iter().enumerate() {
            tx.sessions().insert_context_source(&StoredContextSource {
                session_id: session.id.clone(),
                epoch: 0,
                ordinal: index as i64 + 1,
                source_id: source.source_id,
                kind: source.kind,
                source_revision: source.source_revision,
                artifact: source.artifact.map(|artifact| serde_json::to_value(artifact).unwrap()),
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

fn comparison_context(store: &dyn ApplicationStore) -> InvocationContext {
    principal(store, "comparison-owner", PrincipalKind::Human).with_lineage(
        Some(ProjectId(id("project"))),
        None,
        None,
    )
}

fn attest(store: &dyn ApplicationStore, runs: &[TrialRun]) {
    let rows: Vec<_> = runs
        .iter()
        .map(|run| {
            (
                run.transcript.session_id.clone(),
                run.receipt_binding().unwrap(),
            )
        })
        .collect();
    write(store, move |tx| {
        for (run_id, binding) in rows {
            tx.evals().insert_eval_evidence(&EvalEvidence {
                run_id,
                project_id: ProjectId(id("project")),
                key: "trial/session-attestation".into(),
                body: json!(binding),
                calibration: None,
            })?;
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn comparison_trials_measure_both_arms_and_fail_closed_on_identity_and_coverage() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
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
                case_identity: Some(digest(&format!("session-case-{index}"))),
            })
            .collect();
        let mut pairs = vec![];
        for (index, case) in cases.iter().enumerate() {
            let baseline = recorded_session(&*store, &format!("baseline-{index}"), index < 2, 1, 1);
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
        for (pair, case) in pairs.iter_mut().zip(&cases) {
            pair.baseline.case_identity = case.case_identity.clone();
            pair.candidate.case_identity = case.case_identity.clone();
            attest(&*store, &[pair.baseline.clone(), pair.candidate.clone()]);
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
                &ctx,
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
        assert_eq!(metric.baseline.coverage.passed.get(), 2);
        assert_eq!(metric.candidate.coverage.graded.get(), 16);
        assert_eq!(metric.measured_cases, Some(15));
        assert_eq!(metric.planned_cases, Some(15));
        assert_eq!(metric.complete_pairs, Some(15));
        assert_eq!(metric.validation_origin, Some(CaseOrigin::Independent));
        assert_eq!(metric.trial_cohorts[0].run_cases.len(), 15);
        assert_eq!(metric.trial_cohorts[1].run_cases, vec![id("case-0")]);

        assert_eq!(metric.estimate.as_ref().unwrap().difference, 14.0 / 15.0);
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
                &ctx,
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
                &ctx,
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
                &ctx,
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
                &ctx,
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
                &ctx,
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
                &ctx,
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
        incomplete[1].candidate_report = None;
        let sparse = service
            .compare_recorded(
                &ctx,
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
                &ctx,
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
        seed_work(&*store);
        let ctx = comparison_context(&*store);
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
            service.compare_recorded(&ctx, definition.clone(),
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

        let current_cohorts = ComparisonCohorts::Production {
            baseline: baseline.clone(), candidate: candidate.clone(), overlapping_changes: vec![],
        };
        let mut substituted = definition.clone();
        substituted.subject.candidate.content = digest("different content at the same revision");
        let evidence = service.compare_recorded(&ctx, substituted.clone(), current_cohorts.clone()).await.unwrap();
        assert_eq!(evidence.label_for(&substituted).unwrap(), EvidenceLabel::Unvalidated);
        assert!(evidence.metrics()[0].limitations.contains(&ComparisonLimitation::NonComparableMeasurement));

        let latest = EvalSuiteSnapshot { revision: revision(4), ..suite.clone() };
        let mut regrade = definition.clone();
        regrade.measurement = measurement(&latest);
        let evidence = service.compare_recorded(&ctx, regrade.clone(), current_cohorts.clone()).await.unwrap();
        assert!(evidence.metrics()[0].estimate.is_none());
        let evidence = service.regrade_and_compare(&ctx, regrade.clone(), current_cohorts, latest).await.unwrap();
        assert_eq!(evidence.label_for(&regrade).unwrap(), EvidenceLabel::Regressed);
        assert!(evidence.baseline().reports.iter().all(|run| run.prior_report.is_some() && run.measurement_binding.is_some()));

        let (mut changed, _) = cohort(true, 2);
        changed.runs[..4].clone_from_slice(&candidate.runs[..4]);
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
        let changes = evidence.recorded_revision_changes();
        let router = changes.iter().find(|change| change.source_id == id("router-setting")).unwrap();
        assert_eq!(router.baseline.iter().map(Revision::get).collect::<Vec<_>>(), [1]);
        assert_eq!(router.candidate.iter().map(Revision::get).collect::<Vec<_>>(), [1, 2]);
        let added = changes.iter().find(|change| change.source_id == id("new-route-tool")).unwrap();
        assert!(added.baseline.is_empty());
        assert_eq!(added.candidate.len(), 1);
        let policy = changes.iter().find(|change| change.kind.0 == "eval.policy").unwrap();
        assert!(policy.baseline.is_empty());
        assert_eq!(policy.candidate.iter().map(Revision::get).collect::<Vec<_>>(), [1]);
    });
}

#[test]
fn comparison_paired_contrast_resolves_actual_arm_steps_and_stays_unvalidated() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let service = supervisor(&h, store.clone());
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let baseline = recorded_session(&*store, "contrast-baseline", true, 1, 1);
        let candidate = recorded_session(&*store, "contrast-candidate", true, 2, 1);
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
        assert!(
            service
                .paired_contrast(
                    &ctx,
                    definition.clone(),
                    vec![a.clone()],
                    vec![b.clone()],
                    vec![]
                )
                .await
                .is_err()
        );
        attest(&*store, &[a.clone(), b.clone()]);
        assert!(
            service
                .paired_contrast(&ctx, definition.clone(), vec![a.clone()], vec![], vec![])
                .await
                .is_err()
        );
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
            .paired_contrast(
                &ctx,
                definition.clone(),
                vec![a.clone()],
                vec![b.clone()],
                claims,
            )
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
                .paired_contrast(&ctx, definition, vec![a], vec![changed], vec![])
                .await
                .is_err()
        );
    });
}

#[test]
fn live_manual_grade_is_readable_and_lacks_a_terminal_grading_receipt() {
    use devworks_core::protocol::CommandReply;
    use devworks_core::protocol::results::{DomainDecision, DomainQueryReply};

    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed_work(&*store);
        let ctx = comparison_context(&*store);
        let suite = suite();
        let live = recorded_session_at_boundary(&*store, "live-manual", true, 1, 1, false);
        let terminal = recorded_session(&*store, "terminal-bound", false, 2, 1);
        let app = boot(composition(&h, store.clone(), vec![])).await.unwrap();
        let request = serde_json::to_vec(&json!({
            "mode":"Command", "protocol":"1.0-draft.1", "schemaRevision":1,
            "requestKey":"live-partial-grade",
            "body":{"kind":"evals.grade","sessionId":live.id,"suite":suite}
        })).unwrap();
        let reply = app.command(&ctx, "evals.grade", &request).unwrap();
        let CommandReply::Recorded { receipt, .. } = reply else { panic!("{reply:?}") };
        let DomainDecision::Applied { result } = receipt.decision else { panic!("{receipt:?}") };
        let result = serde_json::to_value(result).unwrap();
        let partial = serde_json::from_value(result["value"]["id"].clone()).unwrap();
        let bound = host_grade(&h, &*store, &terminal, &suite);
        let cohort = |session: StoredSession, report_id| ProductionCohort {
            from_ms: bounded(session.created_at_ms),
            until_ms: bounded(session.created_at_ms + 1),
            runs: vec![ProductionRun {
                source: WorkSource::Session { session_id: session.id },
                stratum: CohortStratum {
                    task_kind: BoundedText("recorded work".into()), task_size: BoundedText("small".into()),
                    model: BoundedText("fixture".into()), routing: BoundedText("native".into()),
                },
                report: Some(RecordedGrade { report_id }), prior_report: None,
            }],
        };
        let cohorts = ComparisonCohorts::Production {
            baseline: cohort(live, partial),
            candidate: cohort(terminal.clone(), bound.report_id),
            overlapping_changes: vec![],
        };
        let definition = definition(&suite, ComparisonDesign::Production);
        let evidence = app.evals().regrade_and_compare(&ctx, definition.clone(), cohorts, suite).await.unwrap();
        assert_eq!(evidence.label_for(&definition).unwrap(), EvidenceLabel::Unvalidated);
        assert!(evidence.baseline().reports[0].measurement_binding.is_none());
        assert!(evidence.candidate().reports[0].measurement_binding.is_some());

        let query = serde_json::to_vec(&json!({
            "mode":"Query","protocol":"1.0-draft.1","schemaRevision":1,"queryId":"bound-report-read",
            "body":{"kind":"evals.results","sessionId":terminal.id,"page":{"limit":4}}
        })).unwrap();
        let reply = app.query(&ctx, "evals.results", &query).unwrap();
        let DomainQueryReply::Result { result, .. } = reply else { panic!("{reply:?}") };
        let result = serde_json::to_value(result).unwrap();
        assert_eq!(result["value"]["items"].as_array().unwrap().len(), 1);
        assert!(!result.to_string().contains("nativeGradingReceipt"));
        app.shutdown().await;
    });
}

#[path = "native_sources.rs"]
mod native_sources;

#[path = "monitor.rs"]
pub(super) mod monitor;

#[path = "opportunities.rs"]
mod opportunities;

#[path = "comparison/rsi.rs"]
mod rsi_cases;
