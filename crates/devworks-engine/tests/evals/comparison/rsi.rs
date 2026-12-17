//! Real SQLite transactions and immutable native trial receipts. No provider dispatch.
use super::*;
use devworks_core::services::evals::comparison::rsi::{self, Case, Limits, Plan, Resource};
use devworks_core::services::evals::{task_qualification::TrialOutcome, trial::*};
use devworks_test_support::seed;
fn plan() -> Plan {
    let subject = subject();
    Plan {
        owner: ActorId(id("owner")),
        producer: digest("producer"),
        temperature: None,
        max_output_tokens: 128,
        max_turns: 2,
        required_provider_seed: None,
        model: id("model"),
        selection: digest("selected"),
        scope: digest("scope"),
        policy: digest("policy"),
        training_lineages: vec![digest("train")],
        validation_lineages: vec![digest("valid")],
        sealed_manifest: digest("sealed manifest"),
        original: subject.baseline.clone(),
        subject,
        settings: settings(),
        measurement_binding: digest("measurement suite"),
        cases: (0..2)
            .map(|n| Case {
                identity: digest(&format!("case {n}")),
                lineage: digest(&format!("task {n}")),
                snapshot: digest("snapshot"),
                fixture: digest("fixture"),
                measurement: digest("measurement"),
                check: id("check"),
                critical: true,
                workflow: id("review"),
                repetition: 1,
                runs: std::array::from_fn(|i| id(&format!("trial-{n}-{i}"))),
            })
            .collect(),
        limits: Limits {
            resource: Resource::Calls,
            max_resource: 10,
            max_mean_increase: 2.,
            min_saving: 1.,
            min_quality_gain: 0.1,
            quality_noninferiority: 0.1,
            subgroup_noninferiority: 0.15,
            confidence: 0.95,
            min_pairs: 2,
        },
    }
}
fn insert_receipts(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    plan: &Plan,
    mismatch: bool,
) -> Result<(), StorageError> {
    let manifest = id("manifest");
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: p.clone(),
        run_id: manifest.clone(),
        key: "trial/start-tracking-v1".into(),
        body: json!(true),
        calibration: None,
    })?;
    for case in &plan.cases {
        for (arm, run) in case.runs.iter().enumerate() {
            let outcome = if arm == 2 {
                TrialOutcome::BudgetExhausted {
                    budget_turns_used: 2,
                    budget_limit: 2,
                }
            } else {
                TrialOutcome::Completed {
                    turns_used: 1,
                    budget_limit: 2,
                }
            };
            let mut receipt = TrialReceipt {
                id: run.clone(),
                project: p.clone(),
                owner: plan.owner.clone(),
                repetition: 1,
                subject: plan.subject.source_id.clone(),
                subject_field: TrialSubjectField::Instructions,
                verified_subject: Some(plan.subject.subject.clone()),
                proposal_preparation: None,
                skill_evidence: Some(TrialSkillEvidence::Read {
                    instruction_id: id("skill"),
                }),
                subject_revision: if arm == 2 {
                    plan.subject.candidate.clone()
                } else {
                    plan.subject.baseline.clone()
                },
                snapshot: case.snapshot.clone(),
                fixture: case.fixture.clone(),
                settings: plan.settings.clone(),
                configuration: TrialConfiguration {
                    requested_model: id("model"),
                    effective_models: vec![id("model")],
                    instructions_digest: digest("skill catalog"),
                    max_output_tokens: 128,
                    max_turns: 2,
                    temperature: None,
                    read_only: true,
                    git_version: Some("test git".into()),
                    operating_system: "test".into(),
                    architecture: "test".into(),
                },
                isolation_verified: true,
                build: None,
                managed: None,
                check_id: case.check.clone(),
                measurement: case.measurement.clone(),
                measurement_binding: Some(plan.measurement_binding.clone()),
                case_identity: Some(if arm == 2 && mismatch {
                    digest("different")
                } else {
                    case.identity.clone()
                }),
                score: Some(1.),
                passed: Some(true),
                unavailable: None,
                outcome: Some(outcome),
                detection_limit: "fixture".into(),
                steps: vec![],
            };
            rsi::start_trial(tx, p, run, &manifest)?;
            if arm == 0 {
                receipt.outcome=Some(TrialOutcome::InfrastructureFailure{infra_error_class:devworks_core::services::evals::task_qualification::InfraErrorClass::SandboxSetup,detail:"unavailable git".into()});
                receipt.configuration.effective_models.clear();
                receipt.isolation_verified = false;
                receipt.configuration.git_version = None;
                receipt.settings.environment = digest("no git");
                receipt.settings.models = digest("no inference");
            }
            for (key, body) in [
                ("trial/receipt", json!(receipt)),
                ("trial/producer-v1", json!(plan.producer)),
            ] {
                tx.evals().insert_eval_evidence(&EvalEvidence {
                    project_id: p.clone(),
                    run_id: run.clone(),
                    key: key.into(),
                    body,
                    calibration: None,
                })?;
            }
        }
    }
    Ok(())
}
#[test]
fn rsi_concurrent_reservation_survives_reopen_and_rejects_retargeting() {
    let h = Harness::new();
    let store = h.open();
    let project = ProjectId(id("p"));
    seed::projects(store.as_ref(), &[seed::ProjectSeed::new("p")]).unwrap();
    let winner = std::thread::scope(|scope| {
        let futures: Vec<_> = (0..2)
            .map(|i| {
                let p = project.clone();
                let store = store.clone();
                scope.spawn(move || {
                    let run = id(&format!("campaign-{i}"));
                    let key = run.clone();
                    write(store.as_ref(), move |tx| {
                        rsi::preregister(tx, &p, &run, &plan())
                    })
                    .ok()
                    .map(|_| key)
                })
            })
            .collect();
        let winners: Vec<_> = futures
            .into_iter()
            .filter_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(winners.len(), 1);
        winners.into_iter().next().unwrap()
    });
    drop(store);
    let store = h.open();
    let (p, run) = (project.clone(), winner.clone());
    write(store.as_ref(), move |tx| {
        rsi::preregister(tx, &p, &run, &plan())
    })
    .unwrap();
    let (p, run) = (project.clone(), winner.clone());
    assert!(
        write(store.as_ref(), move |tx| {
            let mut changed = plan();
            changed.scope = digest("narrower");
            rsi::preregister(tx, &p, &run, &changed)
        })
        .is_err()
    );
    assert!(rsi::confirm(store.as_ref(), &project, &winner).is_err());
    let p = project.clone();
    write(store.as_ref(), move |tx| {
        insert_receipts(tx, &p, &plan(), false)
    })
    .unwrap();
    let report = rsi::confirm(store.as_ref(), &project, &winner).unwrap();
    assert!(!report.qualified);
    assert_eq!(report.incumbent.critical_losses, 2);
    assert_eq!(report.incumbent.overall.covered, 0);
    assert!(report.original.overall.quality.is_none());
    assert!(report.cases[0].arms[2].budget_exhausted);
    assert_eq!(report.cases[0].arms[2].passed, Some(false));
    assert_eq!(
        json!(report),
        json!(rsi::confirm(store.as_ref(), &project, &winner).unwrap())
    );
}
#[test]
fn rsi_refuses_contaminated_design_and_mismatched_native_case() {
    let h = Harness::new();
    let store = h.open();
    seed::projects(store.as_ref(), &[seed::ProjectSeed::new("p")]).unwrap();
    let project = || ProjectId(id("p"));
    assert!(
        write(store.as_ref(), move |tx| {
            let mut contaminated = plan();
            contaminated.validation_lineages[0] = contaminated.cases[0].lineage.clone();
            rsi::preregister(tx, &project(), &id("run"), &contaminated)
        })
        .is_err()
    );
    write(store.as_ref(), move |tx| {
        rsi::preregister(tx, &project(), &id("run"), &plan())
    })
    .unwrap();
    write(store.as_ref(), move |tx| {
        insert_receipts(tx, &project(), &plan(), true)
    })
    .unwrap();
    assert!(rsi::confirm(store.as_ref(), &project(), &id("run")).is_err());
}

#[test]
fn rsi_preexisting_start_cannot_be_promoted_and_recovery_invalidates_timing() {
    let h = Harness::new();
    let store = h.open();
    let p = ProjectId(id("p"));
    let m = id("manifest");
    seed::projects(store.as_ref(), &[seed::ProjectSeed::new("p")]).unwrap();
    write(store.as_ref(), move |tx| {
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: p.clone(),
            run_id: m.clone(),
            key: "trial/start-tracking-v1".into(),
            body: json!(true),
            calibration: None,
        })?;
        let run = &plan().cases[0].runs[0];
        rsi::start_trial(tx, &p, run, &m)?;
        assert!(!rsi::trial_resumed(tx.evals(), &p, run)?);
        Ok(())
    })
    .unwrap();
    drop(store);
    let store = h.open();
    assert!(
        write(store.as_ref(), |tx| rsi::preregister(
            tx,
            &ProjectId(id("p")),
            &id("campaign"),
            &plan()
        ))
        .is_err()
    );
    write(store.as_ref(), |tx| {
        let p = ProjectId(id("p"));
        let run = &plan().cases[0].runs[0];
        rsi::start_trial(tx, &p, run, &id("manifest"))?;
        assert!(rsi::trial_resumed(tx.evals(), &p, run)?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn rsi_adapter_and_harness_reservations_exclude_each_other_in_both_orders() {
    for adapter_first in [false, true] {
        let h = Harness::new();
        let store = h.open();
        seed::projects(store.as_ref(), &[seed::ProjectSeed::new("p")]).unwrap();
        let adapter = |tx: &mut dyn WriteTransaction| {
            use devworks_core::services::evals::sealed_comparison::persist_sealed_preregistration;
            let p = ProjectId(id("p"));
            persist_sealed_preregistration(
                tx,
                &p,
                &id("adapter"),
                std::slice::from_ref(&p),
                &crate::sealed_comparison::harness_comparison_registration(),
                &Default::default(),
            )
        };
        let harness = |tx: &mut dyn WriteTransaction| {
            let mut plan = plan();
            plan.sealed_manifest = digest("rsi-reservation");
            rsi::preregister(tx, &ProjectId(id("p")), &id("harness"), &plan)
        };
        if adapter_first {
            write(store.as_ref(), adapter).unwrap();
            write(store.as_ref(), adapter).unwrap();
            assert!(write(store.as_ref(), harness).is_err());
        } else {
            write(store.as_ref(), harness).unwrap();
            write(store.as_ref(), harness).unwrap();
            assert!(write(store.as_ref(), adapter).is_err());
        }
    }
}
