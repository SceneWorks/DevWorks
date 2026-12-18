//! Controlled production journal fixture. No model is invoked.
use super::*;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::ports::usage::{PriceQuery, PriceResolver, PublishedTariff};
use devworks_core::services::evals::{
    applicability::{
        self, ApprovedRevision, DecisionContext, FrozenScope, RouteBinding, Treatment,
    },
    monitor,
};
use devworks_core::services::prices::CatalogPriceResolver;
use devworks_core::services::usage::{
    meter::{InputSemantics, Quantities},
    pricing::PricingContext,
};
use serde_json::Value;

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

#[path = "../common/optimization_exposure.rs"]
mod optimization_exposure;

fn attempt(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    approval: &ApprovedRevision,
    candidate: bool,
    receipt: bool,
    explicit: bool,
    ordinal: usize,
) -> Result<(), StorageError> {
    optimization_exposure::attempt(
        tx,
        session,
        approval,
        (&id("skill"), usize::from(candidate)),
        receipt,
        explicit,
        ordinal,
    )?;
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

/// What the candidate cohort's attempts change, besides the cache traffic the treatment admits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PricedCohorts {
    SameTariff,
    TariffChanged,
    InputSemanticsChanged,
}

fn tariff(kind: &str, ttl_seconds: Option<i64>, amount: &str) -> PublishedTariff {
    PublishedTariff {
        upstream_model_id: "fixture".into(),
        service_tier: "Standard".into(),
        context_lower_exclusive: None,
        context_upper_inclusive: None,
        modality: "Text".into(),
        charge_kind: kind.into(),
        cache_ttl_seconds: ttl_seconds,
        unit: "Token".into(),
        units: 1_000_000,
        amount_usd: amount.into(),
        region: None,
        endpoint_profile: None,
    }
}

/// A configured Anthropic-style tariff with distinct five-minute and one-hour cache writes.
fn priced_route(
    tx: &mut dyn WriteTransaction,
    input_usd: &str,
    expected: i64,
) -> Result<(), StorageError> {
    if expected == 1 {
        route(tx)?;
        let mut connection = tx.router().connection(&id("conn"))?.unwrap();
        connection.profile = "AnthropicMessages".into();
        connection.local_free = false;
        connection.endpoint = "https://anthropic.example".into();
        connection.revision = 2;
        tx.router().put_connection(&connection, Some(1))?;
        let mut model = tx.router().route_model(&id("model"))?.unwrap();
        model.endpoint_profile = "AnthropicMessages".into();
        model.revision = 2;
        tx.router().put_route_model(&model, Some(1))?;
    }
    tx.usage().put_price_override(
        &StoredPriceOverride {
            model_id: id("model"),
            revision: expected + 1,
            mode: "Set".into(),
            tariffs: vec![
                tariff("Input", None, input_usd),
                tariff("Output", None, "15"),
                tariff("CacheRead", None, "0.3"),
                tariff("CacheWrite", Some(300), "3.75"),
                tariff("CacheWrite", Some(3600), "6"),
            ],
            updated_by: ActorId(id("host")),
            updated_at_ms: T0,
        },
        expected,
    )
}

/// Quote the route as the native owner does for an admitted cache-write lifetime.
fn admitted(
    store: &dyn ApplicationStore,
    cache_write_ttl_ms: Option<i64>,
    input_semantics: InputSemantics,
    usage: Quantities,
) -> optimization_exposure::Priced {
    let query = PriceQuery {
        catalog_model_id: id("model"),
        provider_model_id: Some("fixture".into()),
        connection_id: id("conn"),
        endpoint_profile: "AnthropicMessages".into(),
        service_tier: None,
        input_tokens: None,
        cache_write_ttl_ms,
        processing_region: None,
        required_modalities: vec!["Text".into()],
    };
    let quote = read(store, |s| CatalogPriceResolver.quote(s, &query));
    optimization_exposure::Priced {
        query,
        quote,
        context: PricingContext {
            input_semantics,
            cache_read_possible: cache_write_ttl_ms.is_some(),
            cache_write_possible: cache_write_ttl_ms.is_some(),
            cache_write_ttl_ms,
        },
        usage,
    }
}

fn priced_monitor(cohorts: PricedCohorts) -> Value {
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
    setup_at_adoption(&h, &*store, false);
    let project = ProjectId(id("project"));
    let source = id("skill");
    let run = id("priced-optimization");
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
            model_revision: 2,
            connection: id("conn"),
            connection_revision: 2,
            account_revision: 1,
        },
        baseline: digest("approved material"),
        treatment: Treatment::Text("changed skill".into()),
    };
    let approved = approval.clone();
    let p = project.clone();
    write(&*store, move |tx| {
        priced_route(tx, "3", 1)?;
        applicability::append(tx, &p, &source, 0, Some(&approved))?;
        // Candidate costs above the cap and baseline costs below it are a cost regression.
        let evidence = json!({"optimization":{"run":approved.run,"source":source,"revision":1,"scope":approved.scope,"build":approved.build,"route":approved.route,
            "baseline":approved.baseline,"measurement":measure,"limits":{"resource":"PricedMicroUsd","maxResource":48_000,"maxMeanIncrease":1_000_000.,"minSaving":1.,"minQualityGain":0.1,
            "qualityNoninferiority":1.,"subgroupNoninferiority":1.,"confidence":0.95,"minPairs":4}}});
        tx.history().append(NewEvent{id:EventId(id("priced-scoped")),actor:ActorId(id("host")),project_id:Some(p),root_id:None,operation_id:None,aggregate_kind:"eval_adoption".into(),
            aggregate_id:"skill".into(),aggregate_revision:2,kind:"EvalSubjectAdopted".into(),payload:json!({"provenance":"optimization","scope":"project:project","subject":subject(),"evidence":evidence})})?;
        Ok(())
    })
    .unwrap();
    // Baseline: 10,000 uncached input and 1,000 output tokens, $0.045.
    let baseline = admitted(
        &*store,
        None,
        InputSemantics::Disjoint,
        Quantities {
            input_tokens: Some(10_000),
            output_tokens: Some(1_000),
            cached_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            ..Default::default()
        },
    );
    let a = approval.clone();
    let base = baseline.clone();
    write(&*store, move |tx| {
        for i in 0..12 {
            let session = id(&format!("base-{i}"));
            optimization_exposure::priced_attempt(tx, &session, &a, (&id("skill"), 0), &base, 0)?;
        }
        Ok(())
    })
    .unwrap();
    if cohorts == PricedCohorts::TariffChanged {
        write(&*store, |tx| priced_route(tx, "4", 2)).unwrap();
    }
    // A stable prefix writes 8,000 tokens to the five-minute cache, $0.051 at the same tariff.
    let (semantics, input) = if cohorts == PricedCohorts::InputSemanticsChanged {
        (InputSemantics::Inclusive, 10_000)
    } else {
        (InputSemantics::Disjoint, 2_000)
    };
    let candidate = admitted(
        &*store,
        Some(300_000),
        semantics,
        Quantities {
            input_tokens: Some(input),
            output_tokens: Some(1_000),
            cached_read_tokens: Some(0),
            cache_write_tokens: Some(8_000),
            ..Default::default()
        },
    );
    // The cache treatment narrows the quoted cache writes to its own lifetime and reserves them.
    assert_eq!(baseline.quote.rates.as_ref().unwrap().cache_writes.len(), 2);
    assert_eq!(
        candidate.quote.rates.as_ref().unwrap().cache_writes.len(),
        1
    );
    let reserve = |p: &optimization_exposure::Priced| {
        devworks_core::services::usage::pricing::reservation(
            &p.quote,
            100_000,
            10_000,
            &p.context,
            &[],
        )
        .unwrap()
        .tracked_micro_usd
        .unwrap()
    };
    assert!(reserve(&candidate) > reserve(&baseline));
    let a = approval.clone();
    let after = candidate.clone();
    write(&*store, move |tx| {
        for i in 0..12 {
            let session = id(&format!("after-{i}"));
            optimization_exposure::priced_attempt(tx, &session, &a, (&id("skill"), 1), &after, 0)?;
        }
        Ok(())
    })
    .unwrap();
    // Each attempt keeps its own admission: the candidate's cache applicability and lifetime.
    let kept = read(&*store, |s| {
        s.usage().task_attempts(None, &id("after-0"), None, 8)
    });
    let snapshot = devworks_core::services::usage::accounting::snapshot(&kept[0]).unwrap();
    assert_eq!(snapshot.pricing, candidate.context);
    assert_eq!(snapshot.quote, candidate.quote);
    h.advance(5);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );
    runtime().block_on(async { supervisor.tick().await.unwrap() });
    read(&*store, |s| {
        monitor::latest_optimization(s.evals(), &project, &run)
    })
    .unwrap()
}

#[test]
fn priced_monitor_matches_cache_treatment_attempts_on_the_same_tariff() {
    let summary = priced_monitor(PricedCohorts::SameTariff);
    assert_eq!(summary["confounded"], false, "{summary}");
    assert_eq!(summary["regressed"], true, "{summary}");
    assert_eq!(summary["coverage"]["baselineTasks"], 12);
    assert_eq!(summary["coverage"]["candidateTasks"], 12);
    assert_eq!(summary["coverage"]["unknownSessions"], 0);
    let stratum = &summary["strata"][0];
    assert_eq!(stratum["priceBasis"], "ConfiguredEstimate");
    assert_eq!(stratum["counts"], json!([12, 12]));
    // Costs are each attempt's own usage at its admitted quote.
    assert_eq!(stratum["baselineMeanResource"], 45_000.);
    assert_eq!(stratum["candidateMeanResource"], 51_000.);
    assert_eq!(stratum["aboveResourceCap"], json!([0, 12]));
    assert_eq!(stratum["costRegressed"], true);
}

#[test]
fn priced_monitor_keeps_tariff_and_accounting_changes_apart() {
    for cohorts in [
        PricedCohorts::TariffChanged,
        PricedCohorts::InputSemanticsChanged,
    ] {
        let summary = priced_monitor(cohorts);
        assert_eq!(summary["regressed"], false, "{cohorts:?}: {summary}");
        assert_eq!(summary["confounded"], true, "{cohorts:?}: {summary}");
        assert_eq!(summary["coverage"]["unknownSessions"], 0);
        assert!(
            summary["limitations"]
                .as_array()
                .unwrap()
                .contains(&json!("Too few independent tasks in a matching context")),
            "{cohorts:?}: {summary}"
        );
        let mut counts: Vec<_> = summary["strata"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["counts"].to_string())
            .collect();
        counts.sort();
        assert_eq!(counts, ["[0,12]", "[12,0]"], "{cohorts:?}");
    }
}

/// An activation of `root`, stopped when `stopped` is set.
fn root_activation(
    tx: &mut dyn WriteTransaction,
    root: &str,
    name: &str,
    generation: i64,
    stopped: Option<i64>,
) -> Result<StoredActivation, StorageError> {
    let a = StoredActivation {
        id: id(name),
        root_id: RootId(id(root)),
        boot_id: tx.store().boot_id.clone().unwrap(),
        generation,
        phase: if stopped.is_some() {
            ActivationPhase::Stopped
        } else {
            ActivationPhase::Running
        },
        purpose: ActivationPurpose::Implementation,
        owner: None,
        lease_until_ms: None,
        owner_epoch: 0,
        revision: 1,
        attempts: 0,
        ready_at_ms: T0,
        created_at_ms: T0,
        stop_cause: None,
        stop_requested_at_ms: None,
        stop_acknowledged_at_ms: None,
        stopped_at_ms: stopped,
        outcome: stopped.map(|_| ActivationOutcome::Completed),
        detail: None,
        plan_revision: None,
    };
    tx.runs().insert_activation(&a)?;
    Ok(a)
}

fn worker_assignment(
    tx: &mut dyn WriteTransaction,
    root: &str,
    session: &str,
    execution: &str,
    state: AssignmentState,
) -> Result<(), StorageError> {
    tx.runs().insert_assignment(&StoredAssignment {
        purpose: devworks_core::ports::storage::AssignmentPurpose::Primary,
        id: AssignmentId(id(&format!("asg-{session}"))),
        root_id: RootId(id(root)),
        work_id: RootId(id(root)),
        parent_id: None,
        session_id: id(session),
        execution_id: Some(id(execution)),
        state,
        generation: 1,
        slot_held: false,
        revision: 1,
        checkpoint: None,
        scope_key: None,
        scope_digest: None,
        plan_revision: None,
        instruction_revision: 0,
        created_at_ms: T0,
    })
}

/// A worker graded while its sibling still runs, then the whole task after both settle.
#[test]
fn monitor_assesses_a_settled_task_whose_first_worker_was_graded_early() {
    use devworks_test_support::seed::WorkSeed;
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
    setup_at_adoption(&h, &*store, false);
    let project = ProjectId(id("project"));
    let source = id("skill");
    let run = id("settled-optimization");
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
    // Four tasks per cohort, each with two workers on its own root.
    let tasks: Vec<(String, bool)> = (0..4)
        .flat_map(|i| {
            [
                (format!("base-task-{i}"), false),
                (format!("after-task-{i}"), true),
            ]
        })
        .collect();
    let mut work = vec![];
    for (root, _) in &tasks {
        work.push(WorkSeed::feature(root, "project"));
    }
    devworks_test_support::seed::rows(&*store, &[], &work).unwrap();
    for (root, candidate) in &tasks {
        for worker in ["first", "second"] {
            recorded_root_session(
                &*store,
                &format!("{root}-{worker}"),
                true,
                1 + i64::from(*candidate),
                root,
            );
        }
    }
    let approved = approval.clone();
    let p = project.clone();
    let rows = tasks.clone();
    write(&*store, move |tx| {
        route(tx)?;
        applicability::append(tx, &p, &source, 0, Some(&approved))?;
        // Three calls exceed the cap; two do not.
        let evidence = json!({"optimization":{"run":approved.run,"source":source,"revision":1,"scope":approved.scope,"build":approved.build,"route":approved.route,
            "baseline":approved.baseline,"measurement":measure,"limits":{"resource":"Calls","maxResource":2,"maxMeanIncrease":1.,"minSaving":1.,"minQualityGain":0.1,
            "qualityNoninferiority":0.1,"subgroupNoninferiority":0.1,"confidence":0.95,"minPairs":4}}});
        tx.history().append(NewEvent{id:EventId(id("settled-scoped")),actor:ActorId(id("host")),project_id:Some(p),root_id:None,operation_id:None,aggregate_kind:"eval_adoption".into(),
            aggregate_id:"skill".into(),aggregate_revision:2,kind:"EvalSubjectAdopted".into(),payload:json!({"provenance":"optimization","scope":"project:project","subject":subject(),"evidence":evidence})})?;
        for (root, candidate) in &rows {
            // The first worker ran in an earlier activation; its sibling runs in the current one.
            root_activation(tx, root, &format!("{root}-earlier"), 1, Some(T0 + 3))?;
            root_activation(tx, root, &format!("{root}-current"), 2, None)?;
            let first = format!("{root}-first");
            let second = format!("{root}-second");
            worker_assignment(tx, root, &first, &format!("{root}-earlier"), AssignmentState::Completed)?;
            worker_assignment(tx, root, &second, &format!("{root}-current"), AssignmentState::Waiting)?;
            attempt(tx, &id(&first), &approved, *candidate, true, false, 0)?;
            attempt(tx, &id(&second), &approved, *candidate, true, false, 0)?;
        }
        Ok(())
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
    let grade = |session: &str| {
        let report = reports(&*store, session);
        assert_eq!(report.len(), 1, "{session}");
        let report = report[0].id.clone();
        read(&*store, |s| {
            s.evals()
                .eval_evidence(&ProjectId(id("project")), &report, "task/economics-v1")
        })
        .unwrap()
    };
    runtime().block_on(async {
        supervisor.tick().await.unwrap();
        // Only the first workers are graded, and each sibling still runs.
        let early = grade("base-task-0-first");
        assert_eq!(early["attributionComplete"], false, "{early}");
        assert!(reports(&*store, "base-task-0-second").is_empty());
        let live = latest();
        assert_eq!(live["coverage"]["unknownSessions"], 8, "{live}");
        assert_eq!(live["confounded"], true);
        assert_eq!(live["regressed"], false);
        // Each candidate sibling makes one more call, then every task settles.
        let a = approval.clone();
        let rows = tasks.clone();
        write(&*store, move |tx| {
            for (root, candidate) in &rows {
                let second = format!("{root}-second");
                if *candidate {
                    attempt(tx, &id(&second), &a, true, true, false, 1)?;
                }
                let mut current = tx
                    .runs()
                    .activation(&id(&format!("{root}-current")))?
                    .unwrap();
                current.phase = ActivationPhase::Stopped;
                current.stopped_at_ms = Some(T0 + 4);
                current.outcome = Some(ActivationOutcome::Completed);
                current.revision += 1;
                tx.runs()
                    .update_activation(&current, current.revision - 1)?;
                let asg = AssignmentId(id(&format!("asg-{second}")));
                let mut assignment = tx.runs().assignment(&asg)?.unwrap();
                assignment.state = AssignmentState::Completed;
                assignment.revision += 1;
                tx.runs()
                    .update_assignment(&assignment, assignment.revision - 1)?;
            }
            Ok(())
        })
        .unwrap();
        supervisor.tick().await.unwrap();
        let settled = latest();
        assert_eq!(settled["confounded"], false, "{settled}");
        assert_eq!(settled["regressed"], true, "{settled}");
        assert_eq!(settled["coverage"]["unknownSessions"], 0);
        assert_eq!(settled["coverage"]["baselineTasks"], 4);
        assert_eq!(settled["coverage"]["candidateTasks"], 4);
        let stratum = &settled["strata"][0];
        assert_eq!(stratum["baselineMeanResource"], 2.);
        assert_eq!(stratum["candidateMeanResource"], 3.);
        assert_eq!(stratum["resourceCapRegressed"], true);
        // One case per task, carrying both workers' grades and every attempt once.
        for case in settled["cases"].as_array().unwrap() {
            assert_eq!(case["reports"].as_array().unwrap().len(), 2, "{case}");
        }
        // The early grade keeps the task as it stood when it was graded.
        assert_eq!(grade("base-task-0-first"), early);
        // Monitoring again adds nothing.
        supervisor.tick().await.unwrap();
        let again = latest();
        assert_eq!(again["identity"], settled["identity"]);
        assert_eq!(again["coverage"], settled["coverage"]);
    });
}
