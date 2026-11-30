//! The native Evals screen uses the actual gateway, captured suite and report.
mod common;
use common::*;
use devworks_core::{
    ports::storage::{StoredEntry, StoredSession, WriteOptions, run_write},
    protocol::Id,
};
use devworks_desktop::{host::Engine, route::Route};
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

#[test]
fn native_eval_uses_exact_suite_help_and_links_failing_evidence() {
    let root = Root::new("native-evals");
    let shared = root.dir("shared-evals");
    let suite = shared.join("recorded-text");
    std::fs::create_dir_all(suite.join("cases")).unwrap();
    std::fs::write(
        suite.join("cases").join("recorded.txt"),
        "The closed session is the case.",
    )
    .unwrap();
    std::fs::write(
        suite.join("SUITE.md"),
        "# Recorded text\n\n## What it measures\nAn exact recorded message.\n\n## Graders\n### text-check\nChecks: the expected phrase.\nCannot check: whether the result was correct.\n\n## How to run\nGrade a closed session.\n\n## Reading results\nRead failures and coverage together.\n",
    ).unwrap();
    std::fs::write(suite.join("suite.json"), json!({
        "measures": [{"kind":"Role","name":"implementation"}],
        "checks": [{
            "id":"text-check","ruleRef":"Expected message","measurement":"Proxy",
            "predicate":{"kind":"TranscriptContains","entryKind":"UserMessage","text":"expected phrase"}
        }]
    }).to_string()).unwrap();

    let mut cfg = config(&root.0);
    cfg.shared_evals = Some(shared);
    let engine = Engine::start(cfg).unwrap();
    assert_agent_eval_tools(&engine);
    let actor = engine.host().user().principal().clone();
    let id = |value| Id::new(value).unwrap();
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            let now = tx.now_ms();
            tx.sessions().insert_session(&StoredSession {
                id: id("eval-native-session"),
                conversation_id: id("eval-native-conversation"),
                agent_id: actor.clone(),
                project_id: None,
                root_id: None,
                title: "Evals fixture".into(),
                context_epoch: 0,
                revision: 1,
                created_by: actor.clone(),
                created_at_ms: now,
                closed_at_ms: Some(now),
                closed_by: Some(actor.clone()),
                next_sequence: 2,
                checkpoint_sequence: 0,
            })?;
            tx.sessions().insert_entry(&StoredEntry {
            session_id: id("eval-native-session"),
            sequence: 1,
            entry_id: id("eval-native-message"),
            batch_id: id("eval-native-batch"),
            context_epoch: 0,
            actor,
            kind: "UserMessage".into(),
            created_at_ms: now,
            body: json!({"kind":"UserMessage","content":[{"kind":"Text","text":"was different"}]}),
        })
        },
    )
    .unwrap();

    let mut h = harness(shell(&engine, &root, Script::default()), 1600.0, 1650.0);
    h.state_mut().navigate(Route::Evals);
    settle(&mut h);
    click(&mut h, Role::Button, "recorded-text · Shared · revision 1");
    click(&mut h, Role::Button, "Read this revision in Help");
    assert_eq!(h.state().route(), Route::Help);
    assert!(has_text(&h, "suite revision 1"));
    assert!(has_text(
        &h,
        "Cannot check: whether the result was correct."
    ));
    click(&mut h, Role::Button, "Back to previous screen");
    assert_eq!(h.state().route(), Route::Evals);

    click(&mut h, Role::DisclosureTriangle, "Cases");
    click(&mut h, Role::Button, "cases/recorded.txt");
    assert!(has_text(&h, "The closed session is the case."));
    click(&mut h, Role::DisclosureTriangle, "Graders");
    assert!(has_text(&h, "text-check · Expected message"));
    if has_text(&h, "Activate this revision") {
        click(&mut h, Role::Button, "Activate this revision");
    }
    assert!(has_text(&h, "active revision 1"));
    click(&mut h, Role::DisclosureTriangle, "Grade recorded work");
    h.get_by_role_and_label(Role::TextInput, "Recorded session ID")
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Recorded session ID")
        .type_text("eval-native-session");
    settle(&mut h);
    click(&mut h, Role::Button, "Run recorded grading");
    assert!(
        has_text(&h, "Saved the recorded evaluation."),
        "{:?}",
        labels(&h, Role::Label)
    );
    assert!(has_text(&h, "0.0% passed · 1 graded of 1 eligible"));
    assert!(has_text(&h, "Latest results by revision"));

    let row = h
        .query_all_by_role(Role::DisclosureTriangle)
        .filter_map(|node| node.accesskit_node().label())
        .find(|label| label.contains("revision 1 · Session · Failed"))
        .unwrap();
    click(&mut h, Role::DisclosureTriangle, &row);
    click(&mut h, Role::DisclosureTriangle, "text-check · Failed");
    assert!(has_text(&h, "entry eval-native-message · sequence 1"));
    assert!(has_text(&h, "Open source session"));
    click(&mut h, Role::Button, "Review exception");
    h.get_by_role_and_label(Role::TextInput, "Exception reason")
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Exception reason")
        .type_text("Expected variation in this exact case.");
    settle(&mut h);
    click(&mut h, Role::Button, "Accept this exception");
    assert!(has_text(&h, "Accepted exception in suite revision 1"));
    assert!(has_text(&h, "active revision 1"));
    assert!(has_text(&h, "recorded-text · Harness · revision 1"));
    let row = h
        .query_all_by_role(Role::DisclosureTriangle)
        .filter_map(|node| node.accesskit_node().label())
        .find(|label| label.contains("revision 1 · Session · Failed"))
        .unwrap();
    if !has_text(&h, "text-check · Failed") {
        click(&mut h, Role::DisclosureTriangle, &row);
    }
    if !has_text(&h, "Accepted exception · revision") {
        click(&mut h, Role::DisclosureTriangle, "text-check · Failed");
    }
    assert!(has_text(&h, "Expected variation in this exact case."));

    let b = engine.backend();
    let stored = b.query(
        "evals.suites",
        &devworks_desktop::frame::build(
            &*b,
            devworks_desktop::frame::Negotiate::Latest,
            Some(devworks_core::operations::OperationInput::Evals(
                devworks_core::operations::evals::Input::Suites(
                    devworks_core::operations::evals::SuitesInput {
                        page: devworks_desktop::frame::page(10, None).unwrap(),
                    },
                ),
            )),
        ),
    );
    let (result, _) = devworks_desktop::ops::query_result(stored).unwrap();
    let devworks_core::protocol::results::OperationResult::EvalsSuites { value } = result else {
        panic!("suite list");
    };
    let shared = value
        .items
        .0
        .iter()
        .find(|suite| {
            matches!(
                suite.origin,
                devworks_core::protocol::records::EvalSuiteOrigin::Shared
            )
        })
        .unwrap();
    click(&mut h, Role::Button, "recorded-text · Harness · revision 1");
    h.get_by_role_and_label(Role::TextInput, "Suite ID").focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, "Suite ID")
        .type_text(shared.id.as_str());
    settle(&mut h);
    click(&mut h, Role::Button, "Open suite history");
    assert!(has_text(&h, "Latest results by revision"));
    assert!(has_text(&h, "Expected variation in this exact case."));
}

fn assert_agent_eval_tools(engine: &Engine) {
    use devworks_core::{
        context::{HostIngress, PrincipalKind},
        ports::storage::{NewPrincipalBinding, StorageError},
        protocol::{
            ActorId, Counter, DomainErrorCode, ProjectId, Revision,
            results::{DomainQueryReply, OperationResult},
        },
        settings::catalog::AgentRole,
    };
    let runtime = engine.host().runtime();
    let store = runtime.store();
    let user = engine.host().user().clone();
    let project = ProjectId(Id::new("eval-project").unwrap());
    devworks_test_support::seed::rows(
        &**store,
        &[devworks_test_support::seed::ProjectSeed::new(project.0.as_str()).name("Eval project")],
        &[],
    )
    .unwrap();
    let bound_project = project.clone();
    let agent = ActorId(Id::new("eval-native-agent").unwrap());
    let actor = agent.clone();
    run_write(&**store, WriteOptions::fixture(), move |tx| {
        tx.actors()
            .register(&actor, PrincipalKind::Agent, "Eval agent")?;
        devworks_core::authority::service::bind_principal(
            tx,
            &user,
            NewPrincipalBinding {
                actor,
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::WorkspaceCoordinator),
                project_id: Some(bound_project),
                tool_families: Some(vec!["evals".into(), "approvals".into()]),
                bound_by: user.principal().clone(),
            },
            None,
        )
        .map(|_| ())
        .map_err(|error| StorageError::InvalidRecord(format!("{error:?}")))
    })
    .unwrap();
    let ctx = HostIngress::new(&**store)
        .context(
            agent,
            PrincipalKind::Agent,
            Id::new("eval-agent-invocation").unwrap(),
            Id::new("eval-agent-ingress").unwrap(),
            Counter::new(store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_lineage(Some(project.clone()), None, None);
    let tools = runtime
        .providers()
        .unwrap()
        .schemas()
        .selected_agent_tools(&ctx)
        .unwrap();
    for name in [
        "evals_suites_query",
        "evals_suite_query",
        "evals_suite_history_query",
        "evals_suite_results_query",
        "evals_suite_run_estimate_query",
        "evals_start_suite_run_command",
        "evals_suite_run_query",
        "evals_suite_run_history_query",
        "evals_suite_run_evidence_query",
        "evals_grade_command",
        "evals_draft_suite_command",
    ] {
        assert!(tools.iter().any(|tool| tool.wire_name == name), "{name}");
    }
    for name in [
        "approvals_record_human_decision_command",
        "evals_accept_exception_command",
        "evals_configure_suite_runs_command",
    ] {
        assert!(!tools.iter().any(|tool| tool.wire_name == name), "{name}");
    }
    let request = |project: Option<&ProjectId>| {
        let mut body =
            json!({"kind":"evals.suite_results","suiteId":"recorded-text","page":{"limit":1}});
        if let Some(project) = project {
            body["projectId"] = json!(project);
        }
        json!({"mode":"Query","protocol":"1.0-draft.1","schemaRevision":41,"queryId":"native-agent-eval-results","body":body}).to_string()
    };
    assert!(matches!(
        runtime
            .query(
                &ctx,
                "evals.suite_results",
                request(Some(&project)).as_bytes()
            )
            .unwrap(),
        DomainQueryReply::Result {
            result: OperationResult::EvalsSuiteResults { .. },
            ..
        }
    ));
    assert!(matches!(
        runtime.query(&ctx, "evals.suite_results", request(None).as_bytes()).unwrap(),
        DomainQueryReply::Rejected { fault, .. } if fault.code == DomainErrorCode::PermissionDenied
    ));
}
