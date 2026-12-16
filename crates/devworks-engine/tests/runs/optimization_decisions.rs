//! Controlled qualification fixture for the Decisions lifecycle. The native two-case
//! confirmation is inconclusive. No result here establishes a measured improvement.
use super::*;
use devworks_core::services::evals::applicability::{self, ApprovedRevision, Treatment};
use devworks_engine::evals::runs::optimization::ReviewAction;

const SCOPED_CASES: &[(&str, &str, &str)] = &[
    (
        "train-a",
        "cases/train/issue/implementation/worker/a.json",
        "Trace a failing branch.",
    ),
    (
        "train-b",
        "cases/train/issue/implementation/worker/b.json",
        "Identify the missing condition.",
    ),
    (
        "validation-c",
        "cases/validation/issue/implementation/worker/c.json",
        "Explain the failed check.",
    ),
    (
        "validation-d",
        "cases/validation/issue/implementation/worker/d.json",
        "Review the error message.",
    ),
    (
        "sealed-e",
        "cases/sealed/issue/implementation/worker/e.json",
        "Locate the stuck task.",
    ),
    (
        "sealed-f",
        "cases/sealed/issue/implementation/worker/f.json",
        "Inspect the timeout.",
    ),
];

async fn reviews(f: &Fx, app: &Runtime) -> Value {
    app.optimize(&f.user, Command::Reviews(project()))
        .await
        .unwrap()
}

async fn controlled_review(f: &Fx, app: &Runtime) -> (Id, Value) {
    let source = approve_installed_skill(f, app).instruction_id;
    split_suite_with_cases(f, None, false, SCOPED_CASES);
    let mut req = request_for_installed_skill(f, app, source.clone());
    req.generations = 1;
    let run = start(f, app, req).await;
    let advance = || Command::Advance {
        project: project(),
        run: run.clone(),
    };
    let trained = app.optimize(&f.user, advance()).await.unwrap();
    assert_eq!(trained["history"][0]["retained"], 0, "{trained}");
    let selected = app.optimize(&f.user, advance()).await.unwrap();
    let winner = &selected["history"][1]["Selection"]["winner"];
    assert_eq!(
        winner["scope"]["groups"],
        json!([{
            "project": project(), "model":"watch-model", "family":"issue",
            "phase":"implementation", "role":"worker"
        }]),
        "{selected}"
    );
    assert_eq!(reviews(f, app).await, json!([]));

    // Keep the native preregistration binding, case results and selected revision.
    // Substitute only the two decision-input flags, and only for a negative result.
    let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute_batch("
        CREATE TRIGGER controlled_review_report BEFORE INSERT ON eval_evidence
        WHEN NEW.evidence_key = 'rsi/confirmation-v1' AND json_type(NEW.body, '$.qualified') = 'false'
        BEGIN
            INSERT INTO eval_evidence(project_id, run_id, evidence_key, body)
            VALUES(NEW.project_id, NEW.run_id, NEW.evidence_key, json_set(NEW.body, '$.qualified', json('true')));
            SELECT RAISE(IGNORE);
        END;
        CREATE TRIGGER controlled_review_step BEFORE INSERT ON eval_evidence
        WHEN NEW.evidence_key = 'optimization/step-v1/2' AND json_type(NEW.body, '$.Confirmed.qualified') = 'false'
        BEGIN
            INSERT INTO eval_evidence(project_id, run_id, evidence_key, body)
            VALUES(NEW.project_id, NEW.run_id, NEW.evidence_key, json_set(NEW.body, '$.Confirmed.qualified', json('true')));
            SELECT RAISE(IGNORE);
        END;
    ").unwrap();
    app.optimize(&f.user, advance()).await.unwrap();
    db.execute_batch("DROP TRIGGER controlled_review_report; DROP TRIGGER controlled_review_step;")
        .unwrap();
    let sealed = inspect(f, app, &run).await;
    assert_eq!(sealed["status"], "qualified", "{sealed}");
    assert_eq!(sealed["report"]["cases"].as_array().unwrap().len(), 2);
    for arm in ["original", "incumbent"] {
        assert!(
            sealed["report"][arm]["path"].is_null(),
            "The two-case fixture did not demonstrate an improvement"
        );
    }
    let items = reviews(f, app).await;
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    let pending = items[0].clone();
    assert_eq!(pending["run"], json!(run));
    assert_eq!(pending["project"], json!(project()));
    assert_eq!(pending["candidate"], *winner);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["canApprove"], true, "{pending}");
    assert_eq!(pending["canRollback"], false);
    assert_eq!(pending["review"]["overrideRequired"], true, "{pending}");
    assert!(
        pending["review"]["subjects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["label"] == "unvalidated")
    );
    (source, pending)
}

fn decide(review: &Value, action: ReviewAction, accept_override: bool) -> Command {
    Command::Decide {
        project: project(),
        run: serde_json::from_value(review["run"].clone()).unwrap(),
        binding: serde_json::from_value(review["binding"].clone()).unwrap(),
        action,
        reason: "Owner decision for the controlled lifecycle fixture".into(),
        accept_override,
    }
}

fn head(f: &Fx, source: &Id) -> (usize, Option<ApprovedRevision>) {
    read(&*f.store, |s| {
        applicability::head(s.evals(), &project(), source)
    })
}

#[test]
fn controlled_review_activates_exact_revision_requires_override_and_restores_baseline() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = Arc::new(SkillWire::default());
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let (source, pending) = controlled_review(&f, &app).await;
        for actor in [
            &f.agent,
            &f.user
                .clone()
                .with_lineage(Some(ProjectId(id("project-b"))), None, None),
        ] {
            assert!(
                app.optimize(actor, Command::Reviews(project()))
                    .await
                    .is_err()
            );
            assert!(
                app.optimize(actor, decide(&pending, ReviewAction::Approve, true))
                    .await
                    .is_err()
            );
        }
        assert!(
            app.optimize(&f.user, decide(&pending, ReviewAction::Approve, false))
                .await
                .is_err()
        );
        assert_eq!(head(&f, &source).0, 0);
        let active = app
            .optimize(&f.user, decide(&pending, ReviewAction::Approve, true))
            .await
            .unwrap();
        assert_eq!(active["status"], "active", "{active}");
        assert_eq!(active["canRollback"], true);
        assert_eq!(active["review"]["subjects"], pending["review"]["subjects"]);
        let (sequence, approved) = head(&f, &source);
        assert_eq!(sequence, 1);
        let approved = approved.unwrap();
        assert_eq!(json!(approved.run), pending["run"]);
        assert_eq!(json!(approved.candidate), pending["candidate"]["revision"]);
        let resolved = || {
            read(&*f.store, |s| {
                applicability::resolve(
                    s,
                    &source,
                    Some(&approved.scope.groups[0]),
                    &approved.route.connection,
                    &approved.baseline,
                    false,
                )
            })
        };
        let Some(Treatment::Text(text)) = resolved() else {
            panic!("the approved skill must apply in its exact scope")
        };
        assert_eq!(json!(text), pending["candidate"]["replacement"]);
        assert!(
            app.optimize(&f.user, decide(&pending, ReviewAction::Rollback, false))
                .await
                .is_err()
        );
        assert_eq!(head(&f, &source).0, sequence);
        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire)).await.unwrap();
        // A price refresh fences new spending without changing the installed baseline.
        f.tx(|_, tx| {
            let revision = tx.usage().price_revision()?;
            tx.usage().advance_price_revision(revision)?;
            Ok(())
        });
        let reloaded = reviews(&f, &app).await;
        assert_eq!(reloaded[0]["status"], "active");
        assert_eq!(reloaded[0]["canRollback"], true);
        let restored = app
            .optimize(&f.user, decide(&reloaded[0], ReviewAction::Rollback, false))
            .await
            .unwrap();
        assert_eq!(restored["status"], "reverted", "{restored}");
        assert_eq!(restored["canRollback"], false);
        let (sequence, after) = head(&f, &source);
        assert_eq!(sequence, 2);
        assert!(after.is_none());
        assert!(resolved().is_none());
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}

#[test]
fn controlled_review_rejection_is_terminal_and_leaves_the_production_head_empty() {
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let app = boot(ports(&f, Arc::new(SkillWire::default())))
            .await
            .unwrap();
        let (source, pending) = controlled_review(&f, &app).await;
        let rejected = app
            .optimize(&f.user, decide(&pending, ReviewAction::Reject, false))
            .await
            .unwrap();
        assert_eq!(rejected["status"], "rejected", "{rejected}");
        assert_eq!(rejected["canApprove"], false);
        assert_eq!(reviews(&f, &app).await[0], rejected);
        for snapshot in [&pending, &rejected] {
            assert!(
                app.optimize(&f.user, decide(snapshot, ReviewAction::Approve, true))
                    .await
                    .is_err()
            );
        }
        assert_eq!(head(&f, &source).0, 0);
        app.shutdown().await;
    });
}

#[test]
fn controlled_review_cannot_roll_back_over_a_later_owner_edit() {
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let app = boot(ports(&f, Arc::new(SkillWire::default())))
            .await
            .unwrap();
        let (source, pending) = controlled_review(&f, &app).await;
        let active = app
            .optimize(&f.user, decide(&pending, ReviewAction::Approve, true))
            .await
            .unwrap();
        assert_eq!(active["canRollback"], true);
        // Capture an ordinary edit of the installed skill through the native instruction owner.
        let path = f.h.root.join("skills/inspect/SKILL.md");
        let edited = SKILL.replace(
            "Read the task carefully before answering.",
            "Check the owner's current instructions.",
        );
        std::fs::write(&path, &edited).unwrap();
        assert_eq!(app.instructions().unwrap().sync().unwrap().observed, 1);
        let after_edit = reviews(&f, &app).await;
        assert_ne!(active["binding"], after_edit[0]["binding"]);
        assert_eq!(after_edit[0]["canRollback"], false);
        for snapshot in [&active, &after_edit[0]] {
            assert!(
                app.optimize(&f.user, decide(snapshot, ReviewAction::Rollback, false))
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            head(&f, &source).0,
            1,
            "a refused rollback cannot append a new head"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
        app.shutdown().await;
    });
}
