//! Controlled production journal fixture. No model is invoked.
use super::*;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::{
    protocol::OperationId,
    services::evals::{
        applicability::{
            self, ApprovedRevision, DecisionContext, FrozenScope, RouteBinding, Treatment,
        },
        monitor, production_scope,
    },
};

fn route(tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
    tx.router().put_connection(
        &StoredConnection {
            id: id("conn"),
            name: "Monitor fixture".into(),
            profile: "CompatibleChat".into(),
            endpoint: "http://localhost".into(),
            enabled: true,
            local_free: true,
            open_router: None,
            credential_ref: None,
            credential_revision: 0,
            credential_epoch: None,
            lifecycle: "Connected".into(),
            state_reason: None,
            account_revision: 1,
            refresh_operation_id: None,
            account_digest: None,
            access_expires_at_ms: None,
            risk: None,
            discovered: None,
            discovered_at_ms: None,
            healthy: Some(true),
            checked_at_ms: None,
            revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
        },
        None,
    )?;
    tx.router().put_route_model(
        &StoredRouteModel {
            id: id("model"),
            display_name: "Fixture".into(),
            endpoint_profile: "CompatibleChat".into(),
            upstream_model_id: "fixture".into(),
            enabled: true,
            efforts: vec![],
            image_input: false,
            tools: true,
            context_tokens: None,
            connection_id: Some(id("conn")),
            position: 1,
            revision: 1,
            updated_at_ms: T0,
        },
        None,
    )?;
    Ok(())
}

fn attempt(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    approval: &ApprovedRevision,
    candidate: bool,
    receipt: bool,
    explicit: bool,
    ordinal: usize,
) -> Result<(), StorageError> {
    let project = ProjectId(id("project"));
    let row = tx.sessions().session(session)?.unwrap();
    let now = row.created_at_ms;
    let assignment_id = row
        .root_id
        .as_ref()
        .map(|_| AssignmentId(id(&format!("asg-{}", session.as_str()))));
    let execution_id = row.root_id.as_ref().map(|_| id("activation"));
    let request = id(&format!("request-{}-{ordinal}", session.as_str()));
    let operation = tx.operations().record_intent(NewOperation {
        id: OperationId(request.clone()),
        root_id: row.root_id.clone(),
        assignment_id: assignment_id.clone(),
        capability: "router.inference".into(),
        schema_version: 1,
        args_digest: "controlled".into(),
        payload: json!({}),
    })?;
    let physical = tx.operations().begin_attempt(
        &operation.id,
        operation.revision,
        AttemptBinding::default(),
    )?;
    tx.router().record_route_request(&StoredRouteRequest {
        request_id: request.clone(),
        operation_id: operation.id.clone(),
        purpose: "Conversation".into(),
        session_id: Some(session.clone()),
        project_id: Some(project.clone()),
        model_id: id("model"),
        connection_id: id("conn"),
        pin_id: None,
        created_at_ms: now,
    })?;
    let intent = if explicit {
        json!({"kind":"Model","modelId":"model"})
    } else {
        json!({"kind":"DevWorksAuto"})
    };
    let pricing = json!({"admission_key":request,"intent_digest":"a".repeat(64),"quote":{"classification":"LocalFree","currency":"USD","connection_revision":1,"rates":null,"tariffs":[]},
        "query":{"catalog_model_id":"model","connection_id":"conn","endpoint_profile":"CompatibleChat","access_mode":"Custom","required_modalities":["Text"]},
        "price_generation":1,"override_revision":1,"pricing":{"input_semantics":"Inclusive","cache_read_possible":false,"cache_write_possible":false},
        "selection":{"Conversation":{"intent":intent,"effort":"Default","required_capabilities":[]}},
        "admitted_boot_id":tx.store().boot_id,"cache_diagnostics":[]});
    let mut a = StoredInferenceAttempt {
        attempt_id: physical.id.0,
        request_id: request,
        operation_id: operation.id,
        attempt_number: 1,
        project_id: Some(project.clone()),
        feature_id: None,
        work_id: row.root_id.as_ref().map(|root| root.0.clone()),
        assignment_id,
        execution_root_id: row.root_id,
        execution_id,
        session_id: Some(session.clone()),
        job_run_id: None,
        actor_id: ActorId(id("host")),
        role: "worker".into(),
        purpose: "Conversation".into(),
        catalog_model_id: id("model"),
        connection_id: id("conn"),
        endpoint_profile: "CompatibleChat".into(),
        access_mode: "Custom".into(),
        provider_model_id: None,
        pricing_snapshot: pricing,
        state: AttemptState::Admitted,
        revision: 1,
        created_at_ms: now,
    };
    tx.usage().insert_inference_attempt(&a)?;
    for state in [AttemptState::Dispatched, AttemptState::Settled] {
        a.state = state;
        a.revision += 1;
        tx.usage().update_inference_attempt(&a, a.revision - 1)?;
    }
    if receipt {
        let delivery = production_scope::Delivery {
            inputs: digest("stable inputs"),
            decision: approval.scope.groups[0].clone(),
            build: approval.build.clone(),
            route: approval.route.clone(),
            dream_run: None,
            sources: vec![production_scope::Source {
                id: id("skill"),
                baseline: approval.baseline.clone(),
                run: candidate.then(|| approval.run.clone()),
                generation: usize::from(candidate),
            }],
        };
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: project,
            run_id: a.attempt_id,
            key: production_scope::SENT.into(),
            body: json!(delivery),
            calibration: None,
        })?;
    }
    Ok(())
}

#[test]
fn optimization_monitor_notifies_for_measured_harm_and_supersedes_it_on_missing_exposure() {
    let h = Harness::new();
    let image = digest("production monitor build");
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(image.clone());
    let store: Arc<dyn ApplicationStore> = Arc::new(SqliteStore::open(config).unwrap());
    let ctx = setup_at_adoption(&h, &*store, false);
    // Both adoption owners observe the same installation in this controlled fixture.
    let project = ProjectId(id("project"));
    let source = id("skill");
    let run = id("optimization");
    let measure = read(&*store, |s| {
        monitor::applicable_suites(
            s,
            &ConfigScope::Project(project.clone()),
            &subject().subject,
        )
        .and_then(|s| s[0].measurement.binding())
    });
    let approval = ApprovedRevision {
        candidate: Some(devworks_core::services::evals::trial::SubjectRevision {
            revision: subject().candidate.revision,
            content: subject().candidate.content,
        }),
        run: run.clone(),
        scope: FrozenScope {
            groups: vec![DecisionContext {
                project: project.clone(),
                model: id("model"),
                family: id("issue"),
                phase: id("implementation"),
                role: id("worker"),
            }],
        },
        build: image,
        route: RouteBinding {
            model: id("model"),
            model_revision: 1,
            connection: id("conn"),
            connection_revision: 1,
            account_revision: 1,
        },
        baseline: digest("approved material"),
        treatment: Treatment::Text("changed skill".into()),
    };
    let approved = approval.clone();
    let p = project.clone();
    write(&*store,move|tx|{
        route(tx)?;
        applicability::append(tx,&p,&source,0,Some(&approved))?;
        let evidence=json!({"optimization":{"run":approved.run,"source":source,"revision":1,"scope":approved.scope,"build":approved.build,"route":approved.route,
            "baseline":approved.baseline,"measurement":measure,"limits":{"resource":"Calls","maxResource":1,"maxMeanIncrease":1.,"minSaving":1.,"minQualityGain":0.1,
            "qualityNoninferiority":0.1,"subgroupNoninferiority":0.1,"confidence":0.95,"minPairs":4}}});
        tx.history().append(NewEvent{id:EventId(id("scoped")),actor:ActorId(id("host")),project_id:Some(p),root_id:None,operation_id:None,aggregate_kind:"eval_adoption".into(),
            aggregate_id:"skill".into(),aggregate_revision:2,kind:"EvalSubjectAdopted".into(),payload:json!({"provenance":"optimization","scope":"project:project","subject":subject(),"evidence":evidence})})?;
        for i in 0..12 {
            for (prefix,candidate) in [("base",false),("after",true)] {
                let session = id(&format!("{prefix}-{i}"));
                attempt(tx,&session,&approved,candidate,true,false,0)?;
                if candidate {
                    attempt(tx,&session,&approved,candidate,true,false,1)?;
                }
            }
        }
        Ok(())
    }).unwrap();
    let chat = recorded_session(&*store, "ordinary-chat", false, 2, 1);
    let mut managed = chat.clone();
    managed.id = id("managed");
    managed.conversation_id = id("managed-conversation");
    managed.root_id = Some(RootId(id("root")));
    managed.next_sequence = 1;
    let managed_id = managed.id.clone();
    let a = approval.clone();
    write(&*store, move |tx| {
        tx.sessions().insert_session(&managed)?;
        attempt(tx, &chat.id, &a, true, false, false, 0)
    })
    .unwrap();
    activation(&*store, ActivationPhase::Stopped);
    assignment(
        &*store,
        managed_id.as_str(),
        false,
        AssignmentState::Completed,
    );
    let explicit = managed_id.clone();
    let a = approval.clone();
    write(&*store, move |tx| {
        attempt(tx, &explicit, &a, true, false, true, 0)
    })
    .unwrap();
    h.advance(5);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );
    let latest = || {
        read(&*store, |s| {
            monitor::latest_optimization(s.evals(), &project, &run)
        })
        .unwrap()
    };
    runtime().block_on(async {
        supervisor.tick().await.unwrap();
        let summary = latest();
        assert_eq!(summary["regressed"], true, "{summary}");
        assert_eq!(summary["confounded"], false);
        assert_eq!(summary["coverage"]["baselineTasks"], 12);
        assert_eq!(summary["coverage"]["candidateTasks"], 12);
        assert_eq!(summary["coverage"]["unknownSessions"], 0);
        assert!(summary["coverage"]["excludedSessions"].as_u64().unwrap() >= 2);
        assert_eq!(summary["strata"][0]["aboveResourceCap"], json!([0, 12]));
        assert_eq!(summary["strata"][0]["resourceCapRegressed"], true);
        assert_eq!(summary["strata"][0]["candidateMeanResource"], 2.);
        assert!(summary["strata"][0]["resourceIncreaseLowerBound"].is_null());
        let notices = read(&*store, |s| {
            s.decisions().notifications(
                &NotificationFilter {
                    user_id: ctx.principal().clone(),
                    scope: ConfigScope::Project(project.clone()),
                    categories: vec![],
                    read: None,
                    unacknowledged_only: false,
                    completion_only: false,
                },
                None,
                64,
            )
        });
        assert!(
            notices
                .iter()
                .any(|n| n.source_id.starts_with("optimization-regression-"))
        );
        write(&*store, move |tx| {
            attempt(tx, &managed_id, &approval, true, false, false, 1)
        })
        .unwrap();
        supervisor.tick().await.unwrap();
        let incomplete = latest();
        assert_ne!(summary["identity"], incomplete["identity"]);
        assert_eq!(incomplete["regressed"], false);
        assert_eq!(incomplete["confounded"], true);
        assert_eq!(incomplete["coverage"]["unknownSessions"], 1);
    });
}
