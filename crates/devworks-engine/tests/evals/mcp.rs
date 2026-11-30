//! Native tests at the durable record boundary of the accepted DW-F10 incoming gateway.
use super::*;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::gateway::{AdmittedCommand, Gateway};
use devworks_core::ports::{
    CommandHandler, Decided, HandlerFailure, IdKind, Preparation, Prepared,
};
use devworks_core::protocol::results::{DomainCommandReply, DomainDecision, DomainQueryReply};
use devworks_core::protocol::{
    CommandReply, DomainErrorCode, EventId, OperationId, OperationState,
};
use devworks_engine::Runtime;
use serde_json::Value;

const PROJECT: &str = "project";
const CLIENT: &str = "mcp-fixture";
const OP: &str = "issues.edit";
const EXCLUDED: &str = "fixture-raw-command-text";
const SCHEMA: u32 = 35;

fn seed(store: &dyn ApplicationStore) {
    seed_work(store);
    devworks_test_support::seed::rows(
        store,
        &[devworks_test_support::seed::ProjectSeed::new("other")
            .name("Other")
            .created_at(0)],
        &[
            devworks_test_support::seed::WorkSeed::feature("other-root", "other")
                .title("Other root"),
        ],
    )
    .unwrap();
    principal(store, CLIENT, PrincipalKind::McpClient);
    principal(store, "operator", PrincipalKind::Human);
}

fn proof(project: &str, actor: &str) -> Value {
    json!({
        "store":"fixture-store","epoch":0,"client":actor,"settings_revision":"7",
        "client_revision":"4","generation":"3","binding":"Stdio","expires_ms":9000,
        "operation":OP,"command":true,"project":project,"repositories":[],
        "full_project_repositories":false,"recovering_receipt":null,"recovering_operation":null,
        "worktrees":[],"documents":[],"artifact":null,"index_removal":null,"overlay_reads":[],"work":[],
    })
}

struct Command {
    name: String,
    decision: &'static str,
    operation_name: &'static str,
    project: &'static str,
    actor: &'static str,
    proof: Value,
    operation: Option<OperationId>,
    witness: bool,
}
impl Command {
    fn new(name: impl Into<String>, decision: &'static str) -> Self {
        Self {
            name: name.into(),
            decision,
            operation_name: OP,
            project: PROJECT,
            actor: CLIENT,
            proof: proof(PROJECT, CLIENT),
            operation: None,
            witness: false,
        }
    }
    fn named(mut self, operation: &'static str) -> Self {
        self.operation_name = operation;
        self.proof["operation"] = json!(operation);
        self
    }
    fn linked(mut self, operation: &OperationId, witness: bool) -> Self {
        self.operation = Some(operation.clone());
        self.witness = witness;
        self
    }
    fn append(self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let actor = ActorId(id(self.actor));
        let project = ProjectId(id(self.project));
        let event = EventId(tx.new_id(IdKind::Event));
        let subject = match &self.operation {
            Some(effect) => {
                json!({"kind":"operation","dimension":"Operation","id":effect,"revision":1,"private":EXCLUDED})
            }
            None => {
                json!({"kind":"root","id":"root","dimension":"Work","revision":5,"private":EXCLUDED})
            }
        };
        tx.history().append(NewEvent {
            id: event,
            actor: actor.clone(),
            project_id: Some(project.clone()),
            root_id: None,
            operation_id: self.operation.clone(),
            aggregate_kind: "command".into(),
            aggregate_id: self.name,
            aggregate_revision: 1,
            kind: "CommandDecided".into(),
            payload: json!({
                "operation":self.operation_name,"contract":"1.0-draft.1","schemaRevision":1,
                "requestDigest":"a".repeat(64),"decision":self.decision,
                "subject":subject,
                "incomingMcpAccess": self.proof, "private":EXCLUDED,
            }),
        })?;
        if let Some(operation) = self.operation.filter(|_| self.witness) {
            let event = EventId(tx.new_id(IdKind::Event));
            tx.history().append(NewEvent {
                id: event,
                actor,
                project_id: Some(project),
                root_id: None,
                operation_id: Some(operation.clone()),
                aggregate_kind: "incoming_mcp_operation".into(),
                aggregate_id: operation.0.as_str().into(),
                aggregate_revision: 1,
                kind: "McpOperationAdmitted".into(),
                payload: json!({"incomingMcpAccess":self.proof}),
            })?;
        }
        Ok(())
    }
}

fn check(id: &str, predicate: Value) -> Value {
    json!({"id":id,"ruleRef":"MCP-10","measurement":"Proxy","predicate":predicate})
}
fn measurement(checks: Vec<Value>) -> EvalSuiteSnapshot {
    serde_json::from_value(
        json!({"id":"mcp-suite","revision":"1","name":"MCP proxy","checks":checks}),
    )
    .unwrap()
}
fn exact() -> EvalSuiteSnapshot {
    measurement(vec![check(
        "exact",
        json!({"kind":"ToolSucceeded","operation":OP}),
    )])
}
fn grade_frame(key: &str, project: &str, command: &str, suite: &EvalSuiteSnapshot) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":SCHEMA,
        "requestKey":key,"body":{"kind":"evals.grade_mcp_command","projectId":project,
        "commandId":command,"suite":suite}}),
    )
    .unwrap()
}
fn report(reply: DomainCommandReply) -> Value {
    let CommandReply::Recorded { receipt, .. } = reply else {
        panic!("{reply:?}")
    };
    let DomainDecision::Applied { result } = receipt.decision else {
        panic!("{receipt:?}")
    };
    serde_json::to_value(result).unwrap()["value"].clone()
}
fn grade(
    app: &Runtime,
    ctx: &InvocationContext,
    command: &str,
    suite: &EvalSuiteSnapshot,
) -> Value {
    report(
        app.command(
            ctx,
            "evals.grade_mcp_command",
            &grade_frame(&format!("grade-{command}"), PROJECT, command, suite),
        )
        .unwrap(),
    )
}
fn query(
    app: &Runtime,
    ctx: &InvocationContext,
    project: &str,
    command: &str,
    page: Value,
) -> Result<Value, DomainErrorCode> {
    let input = serde_json::to_vec(
        &json!({"mode":"Query","protocol":"1.0-draft.1","schemaRevision":SCHEMA,
        "queryId":"mcp-reports","body":{"kind":"evals.mcp_results","projectId":project,
        "commandId":command,"page":page}}),
    )
    .unwrap();
    match app.query(ctx, "evals.mcp_results", &input).unwrap() {
        DomainQueryReply::Result { result, .. } => {
            Ok(serde_json::to_value(result).unwrap()["value"].clone())
        }
        DomainQueryReply::Rejected { fault, .. } => Err(fault.code),
    }
}
fn stored(store: &dyn ApplicationStore, command: &str) -> Vec<StoredMcpEvalRun> {
    let command = id(command);
    read(store, |r| {
        r.evals()
            .mcp_eval_runs(&ProjectId(id(PROJECT)), &command, None, 500)
    })
}

#[test]
fn external_command_reports_keep_scope_and_only_the_selected_safe_evidence() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed(&*store);
        write(&*store, |tx| {
            Command::new("mcp-applied", "Applied").append(tx)?;
            Command::new("mcp-refused", "Refused").append(tx)?;
            Command { proof: Value::Null, ..Command::new("mcp-legacy", "Applied") }.append(tx)?;
            Command { proof: proof("other", CLIENT), ..Command::new("mcp-inconsistent", "Applied") }.append(tx)?;
            Command { actor:"operator",proof:proof(PROJECT,"operator"), ..Command::new("human-event", "Applied") }.append(tx)?;
            let event=EventId(tx.new_id(IdKind::Event));
            tx.history().append(NewEvent { id:event,actor:ActorId(id(CLIENT)),project_id:Some(ProjectId(id(PROJECT))),
                root_id:None,operation_id:None,aggregate_kind:"authority_denial".into(),
                aggregate_id:"mcp-denied".into(),aggregate_revision:1,kind:"AuthorityDenied".into(),
                payload:json!({"operation":OP}) })?;
            Ok(())
        }).unwrap();
        let person=principal(&*store,"operator",PrincipalKind::Human);
        let app=boot(composition(&h,store.clone(),vec![])).await.unwrap();
        let suite=measurement(vec![
            check("exact",json!({"kind":"ToolSucceeded","operation":OP})),
            check("wildcard",json!({"kind":"ToolSucceeded","operation":"*"})),
            check("other",json!({"kind":"ToolSucceeded","operation":"git.commit"})),
            check("decision",json!({"kind":"RecordFieldEquals","source":"HistoryEvent","pointer":"/payload/decision","expected":"Applied"})),
            check("private",json!({"kind":"RecordFieldEquals","source":"HistoryEvent","pointer":"/payload/subject/private","expected":"match"})),
            check("transcript",json!({"kind":"TranscriptContains","entryKind":"UserMessage","text":"unavailable"})),
        ]);
        let first=grade(&app,&person,"mcp-applied",&suite);
        assert_eq!(first["source"]["projectId"],PROJECT);
        assert_eq!(first["source"]["clientId"],CLIENT);
        assert_eq!(first["source"]["commandId"],"mcp-applied");
        assert_eq!(first["source"]["operation"],OP);
        assert_eq!(first["outcome"],"evidence_unavailable");
        assert_eq!(first["coverage"]["eligible"],"6");
        assert_eq!(first["coverage"]["graded"],"3");
        assert_eq!(first["coverage"]["passed"],"3");
        assert_eq!(first["coverage"]["ungraded"],"3");
        assert_eq!(first["coverage"]["passRate"].as_f64(), Some(1.0));
        assert_eq!(first["run"]["coverage"],first["coverage"]);
        assert_eq!(first["run"]["outcome"],first["outcome"]);
        let instances=first["run"]["instances"].as_array().unwrap();
        assert_eq!(instances[2]["outcome"],"not_applicable");
        assert_eq!(instances[3]["observedValue"]["value"],"Applied");
        assert_eq!(instances[4]["outcome"],"evidence_unavailable");
        assert_eq!(instances[5]["outcome"],"evidence_unavailable");
        assert_eq!(instances[0]["revision"]["kind"],"Mixed");
        assert_eq!(instances[0]["revision"]["sources"][0]["revision"],"4");
        assert_eq!(instances[0]["revision"]["sources"][1]["revision"],"7");
        assert!(!first.to_string().contains(EXCLUDED));
        assert!(!first.to_string().contains("expires_ms"));
        assert_eq!(grade(&app,&person,"mcp-applied",&suite),first);
        assert_eq!(stored(&*store,"mcp-applied").len(),1);
        assert_eq!(grade(&app,&person,"mcp-refused",&exact())["outcome"],"failed");
        for missing in ["mcp-legacy","mcp-inconsistent"] {
            let unavailable=grade(&app,&person,missing,&exact());
            assert_eq!(unavailable["outcome"],"evidence_unavailable");
            assert_eq!(unavailable["coverage"]["eligible"],"1");
            assert_eq!(unavailable["coverage"]["graded"],"0");
            assert!(unavailable["coverage"]["passRate"].is_null());
        }
        for excluded in ["human-event", "mcp-denied"] {
            assert_eq!(query(&app,&person,PROJECT,excluded,json!({"limit":10})),Err(DomainErrorCode::NotFound));
        }
        let elsewhere=person.clone().with_lineage(Some(ProjectId(id("other"))),None,None);
        assert!(query(&app,&elsewhere,PROJECT,"mcp-applied",json!({"limit":10})).is_err());
        assert_eq!(query(&app,&person,"other","mcp-applied",json!({"limit":10})),Err(DomainErrorCode::NotFound));
        assert!(read(&*store,|s| s.evals().eval_runs(&id("mcp-applied"),None,10)).is_empty());
        let page=query(&app,&person,PROJECT,"mcp-applied",json!({"limit":10})).unwrap();
        assert_eq!(page["items"][0], first);

        let author = person.clone();
        write(&*store, move |tx| {
            use devworks_core::authority::service::{bind_principal, revoke_principal};
            let actor = ActorId(id(CLIENT));
            let binding = bind_principal(tx, &author, NewPrincipalBinding {
                actor: actor.clone(),
                kind: PrincipalKind::McpClient,
                role: None,
                project_id: Some(ProjectId(id(PROJECT))),
                tool_families: None,
                bound_by: author.principal().clone(),
            }, None).map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?;
            revoke_principal(tx, &author, &actor, binding.revision)
                .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?;
            Ok(())
        }).unwrap();
        let after_revocation = app.command(&person, "evals.grade_mcp_command",
            &grade_frame("after-revocation", PROJECT, "mcp-applied", &suite)).unwrap();
        assert_eq!(report(after_revocation), first);
        assert_eq!(stored(&*store, "mcp-applied").len(), 1);

        let root_scoped = person.clone().with_lineage(Some(ProjectId(id(PROJECT))), Some(RootId(id("root"))), None);
        assert_eq!(query(&app, &root_scoped, PROJECT, "mcp-applied", json!({"limit":10})),
            Err(DomainErrorCode::NotFound));
        let purge = read(&*store, |s| s.projects().purge_planning(&ProjectId(id(PROJECT)))).unwrap();
        assert!(purge.rows.iter().any(|row| row.table == "mcp_eval_runs"
            && row.action == ProjectPurgeRowAction::Delete));
        let other = read(&*store, |s| s.projects().purge_planning(&ProjectId(id("other")))).unwrap();
        assert!(other.rows.iter().all(|row| row.table != "mcp_eval_runs"));
        app.shutdown().await;
    });
}

fn journal(
    tx: &mut dyn WriteTransaction,
    root: &str,
    target: OperationState,
) -> Result<OperationId, StorageError> {
    let key = OperationId(tx.new_id(IdKind::Operation));
    tx.operations().record_intent(NewOperation {
        id: key.clone(),
        root_id: Some(RootId(id(root))),
        assignment_id: None,
        capability: OP.into(),
        schema_version: 1,
        args_digest: "b".repeat(64),
        payload: json!({"private":EXCLUDED}),
    })?;
    if target == OperationState::IntentRecorded {
        return Ok(key);
    }
    if target == OperationState::CancelledBeforeDispatch {
        tx.operations().transition(&key, 1, None, target, None)?;
        return Ok(key);
    }
    let attempt = tx
        .operations()
        .begin_attempt(&key, 1, AttemptBinding::default())?;
    let fence = attempt.fence();
    let active =
        tx.operations()
            .transition(&key, 2, Some(&fence), OperationState::Dispatching, None)?;
    if target != OperationState::Dispatching {
        tx.operations()
            .transition(&key, active.revision, Some(&fence), target, None)?;
    }
    Ok(key)
}

#[test]
fn a_command_needs_its_own_current_journal_and_exact_admission_witness() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed(&*store);
        let person = principal(&*store, "operator", PrincipalKind::Human);
        let app = boot(composition(&h, store.clone(), vec![])).await.unwrap();
        let cases = [
            (
                "complete",
                "Accepted",
                OperationState::ObservedComplete,
                "passed",
            ),
            ("failed", "Applied", OperationState::Failed, "failed"),
            (
                "cancelled",
                "NoChange",
                OperationState::CancelledBeforeDispatch,
                "cancelled",
            ),
            (
                "unknown",
                "Accepted",
                OperationState::OutcomeUnknown,
                "unclear",
            ),
            (
                "live",
                "Applied",
                OperationState::Dispatching,
                "evidence_unavailable",
            ),
        ];
        let unknown = write(&*store, move |tx| {
            let mut unknown = None;
            for (name, decision, state, _) in cases {
                let effect = journal(tx, "root", state)?;
                Command::new(name, decision)
                    .linked(&effect, true)
                    .append(tx)?;
                if state == OperationState::OutcomeUnknown {
                    unknown = Some(effect);
                }
            }
            let unrelated = journal(tx, "root", OperationState::ObservedComplete)?;
            Command::new("unrelated-owner", "Accepted")
                .linked(&unrelated, true)
                .append(tx)?;
            Command::new("another-command", "Applied")
                .linked(&unrelated, false)
                .append(tx)?;
            let foreign = journal(tx, "other-root", OperationState::ObservedComplete)?;
            Command::new("foreign-journal", "Accepted")
                .linked(&foreign, true)
                .append(tx)?;
            Command::new("missing-effect", "Accepted").append(tx)?;
            let subject = journal(tx, "root", OperationState::ObservedComplete)?;
            Command::new("operation-subject", "Accepted")
                .named("conventions.index")
                .linked(&subject, true)
                .append(tx)?;
            Ok(unknown.unwrap())
        })
        .unwrap();
        for (name, _, _, outcome) in cases {
            let got = grade(&app, &person, name, &exact());
            assert_eq!(got["outcome"], outcome, "{name}: {got}");
            assert_eq!(got["run"]["instances"][0]["coverage"]["eligible"], "1");
        }
        for name in ["another-command", "foreign-journal", "missing-effect"] {
            let got = grade(&app, &person, name, &exact());
            assert_eq!(got["outcome"], "evidence_unavailable", "{name}: {got}");
            assert!(got["coverage"]["passRate"].is_null());
            assert!(!got.to_string().contains(EXCLUDED));
        }
        let operation_subject = measurement(vec![check(
            "recorded-subject",
            json!({"kind":"RecordFieldEquals","source":"HistoryEvent",
                "pointer":"/payload/subject/dimension","expected":"Operation"}),
        )]);
        let fact = grade(&app, &person, "operation-subject", &operation_subject);
        assert_eq!(fact["outcome"], "passed");
        assert!(!fact.to_string().contains(EXCLUDED));
        let before = stored(&*store, "unknown")[0].clone();
        write(&*store, move |tx| {
            let current = tx.operations().operation(&unknown)?.unwrap();
            tx.operations().transition(
                &unknown,
                current.revision,
                None,
                OperationState::ObservedComplete,
                None,
            )?;
            Ok(())
        })
        .unwrap();
        let after = report(
            app.command(
                &person,
                "evals.grade_mcp_command",
                &grade_frame("reconciled", PROJECT, "unknown", &exact()),
            )
            .unwrap(),
        );
        assert_eq!(after["outcome"], "passed");
        assert_ne!(
            before.evidence_digest,
            after["evidenceDigest"].as_str().unwrap()
        );
        let first = query(&app, &person, PROJECT, "unknown", json!({"limit":1})).unwrap();
        let cursor = first["nextCursor"].as_str().unwrap();
        let second = query(
            &app,
            &person,
            PROJECT,
            "unknown",
            json!({"limit":1,"cursor":cursor}),
        )
        .unwrap();
        assert_ne!(first["items"][0]["id"], second["items"][0]["id"]);
        assert!(
            query(
                &app,
                &person,
                PROJECT,
                "complete",
                json!({"limit":1,"cursor":cursor})
            )
            .is_err()
        );
        app.shutdown().await;
    });
}

#[test]
fn indexing_receipts_require_the_owned_run_and_wait_for_its_terminal_state() {
    use devworks_core::protocol::results::OperationResult;
    const INDEX: &str = "indexing.index";
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed(&*store);
        let person = principal(&*store, "operator", PrincipalKind::Human);
        let run = write(&*store, |tx| {
            tx.projects().insert_repository(&StoredRepository {
                id: id("index-source"),
                location: "fixture-index-source".into(),
                name: "Index source".into(),
                remote_url: None,
                primary: true,
                lifecycle: ACTIVE.into(),
                languages: Vec::new(),
                revision: 1,
                registered_at_ms: T0,
            })?;
            let run = StoredIndexRun {
                id: id("index-run"),
                batch_id: id("index-run"),
                kind: RUN_INDEX.into(),
                repository_id: id("index-source"),
                project_id: Some(ProjectId(id(PROJECT))),
                overlay_id: None,
                state: RUN_QUEUED.into(),
                stage: "queued".into(),
                revision: 1,
                attempt: 0,
                max_attempts: 1,
                owner: None,
                lease_until_ms: None,
                cancel_requested_at_ms: None,
                config_revision: 1,
                config_digest: "a".repeat(64),
                source_oid: None,
                generation_id: None,
                completed_units: 0,
                total_units: None,
                output_view_id: None,
                error_code: None,
                error_message: None,
                deterministic: false,
                warnings: Vec::new(),
                requested_by: ActorId(id(CLIENT)),
                created_at_ms: T0,
                started_at_ms: None,
                finished_at_ms: None,
                next_attempt_at_ms: T0,
            };
            tx.indexing().insert_run(&run)?;
            Command::new("index-command", "Applied").named(INDEX).append(tx)?;
            Command::new("wrong-receipt", "NoChange").named(INDEX).append(tx)?;
            Ok(run)
        }).unwrap();
        let event = read(&*store, |s| s.evals().mcp_command_event(&ProjectId(id(PROJECT)), &id("index-command"))).unwrap();
        // DW-F10's producer is on the inbound feature branch. Seed the native receipt
        // in its durable gateway format, with an exact sequence and a mismatched replay.
        {
            let db = rusqlite::Connection::open(h.root.join(devworks_adapters::storage::sqlite::DATABASE_FILE)).unwrap();
            for (command, decision) in [("index-command", "Applied"), ("wrong-receipt", "NoChange")] {
                let result = OperationResult::IndexingIndex {
                    value: devworks_core::services::indexing::status::run_record(&run),
                };
                let fingerprint = "a".repeat(64);
                let receipt = json!({"contract":"1.0-draft.1","schemaRevision":1,"receipt":{
                    "commandId":command,"committedSequence":event.sequence.to_string(),
                    "acceptedAtMs":T0.to_string(),"requestDigest":fingerprint,
                    "decision":{"kind":decision,"result":result},
                }});
                db.execute(
                    "INSERT INTO command_receipts (actor_id,scope_key,idempotency_key,command_kind,payload_digest,result_json,created_at)
                     VALUES (?1,'fixture',?2,?3,?4,?5,?6)",
                    rusqlite::params![CLIENT, command, INDEX, fingerprint, receipt.to_string(), T0],
                ).unwrap();
            }
        }
        let suite = measurement(vec![check("index-result", json!({"kind":"ToolSucceeded","operation":INDEX}))]);
        let app = boot(composition(&h, store.clone(), vec![])).await.unwrap();
        let evaluator = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![suite.clone()],
        );
        assert_eq!(evaluator.tick().await.unwrap(), 1);
        assert!(stored(&*store, "index-command").is_empty());
        let queued = grade(&app, &person, "index-command", &suite);
        assert_eq!(queued["outcome"], "evidence_unavailable");
        assert!(!stored(&*store, "index-command")[0].source_final);
        assert_eq!(stored(&*store, "wrong-receipt")[0].report["outcome"], "evidence_unavailable");

        write(&*store, move |tx| {
            let mut run = run;
            run.state = RUN_FAILED.into();
            run.stage = "failed".into();
            run.revision += 1;
            run.finished_at_ms = Some(T0);
            run.error_message = Some(EXCLUDED.into());
            tx.indexing().update_run(&run, 1)
        }).unwrap();
        assert_eq!(evaluator.tick().await.unwrap(), 1);
        let reports = stored(&*store, "index-command");
        assert_eq!(reports.len(), 2);
        let failed = reports.iter().find(|report| report.source_final).unwrap();
        assert_eq!(failed.report["outcome"], "failed");
        assert_ne!(failed.report["evidenceDigest"], queued["evidenceDigest"]);
        assert!(!failed.report.to_string().contains(EXCLUDED));
        assert_eq!(evaluator.tick().await.unwrap(), 0);
        evaluator.drain().await;
        app.shutdown().await;
    });
}

#[test]
fn automatic_catch_up_crosses_pages_and_revisits_deferred_work_after_restart() {
    let h = Harness::new();
    runtime().block_on(async {
        let counted = h.open_counted();
        let store = counted.store.clone();
        seed(&*store);
        let deferred = write(&*store, |tx| {
            let effect = journal(tx, "root", OperationState::IntentRecorded)?;
            Command::new("first-live", "Accepted")
                .linked(&effect, true)
                .append(tx)?;
            for index in 0..66 {
                Command::new(format!("sweep-{index}"), "Applied").append(tx)?;
            }
            Ok(effect)
        })
        .unwrap();
        let run = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![exact()],
        );
        assert_eq!(run.tick().await.unwrap(), 66);
        assert!(stored(&*store, "first-live").is_empty());
        let tail = stored(&*store, "sweep-65");
        assert_eq!(tail.len(), 1);
        assert!(tail[0].source_final);
        let digest = tail[0].measurement_digest.clone();
        let candidate_page = || {
            read(&*store, |s| {
                s.evals().mcp_command_events(
                    0,
                    s.stamp().committed_sequence,
                    &digest,
                    None,
                    &[],
                    500,
                )
            })
        };
        let (pending, before) = counted.count(candidate_page);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].aggregate_id, "first-live");
        write(&*store, |tx| {
            for index in 0..1000 {
                Command {
                    actor: "operator",
                    ..Command::new(format!("native-{index}"), "Applied")
                }
                .append(tx)?;
            }
            Ok(())
        })
        .unwrap();
        let (pending, after) = counted.count(candidate_page);
        assert_eq!(pending.len(), 1);
        assert_no_growth(
            "external MCP candidate query with 1,000 unrelated native commands",
            before,
            after,
        );
        assert_eq!(run.tick().await.unwrap(), 0);
        run.drain().await;
        drop(run);
        drop(counted);
        drop(store);

        let store = h.open();
        write(&*store, move |tx| {
            let current = tx.operations().operation(&deferred)?.unwrap();
            tx.operations().transition(
                &deferred,
                current.revision,
                None,
                OperationState::CancelledBeforeDispatch,
                None,
            )?;
            Ok(())
        })
        .unwrap();
        let new = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![exact()],
        );
        assert_eq!(new.tick().await.unwrap(), 1);
        assert_eq!(stored(&*store, "sweep-65"), tail);
        assert_eq!(
            stored(&*store, "first-live")[0].report["outcome"],
            "cancelled"
        );
        assert!(
            read(&*store, |s| {
                s.evals().mcp_command_events(
                    0,
                    s.stamp().committed_sequence,
                    &digest,
                    None,
                    &[],
                    500,
                )
            })
            .is_empty()
        );
        let mut updated = exact();
        updated.revision = devworks_core::protocol::Revision::new(2).unwrap();
        let updated = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![updated],
        );
        assert_eq!(updated.tick().await.unwrap(), 67);
        assert_eq!(stored(&*store, "sweep-65").len(), 2);
        assert_eq!(stored(&*store, "first-live").len(), 2);
        new.drain().await;
        updated.drain().await;
    });
}

struct TransitionAfterPreparation {
    inner: EvalService,
    store: Arc<dyn ApplicationStore>,
    operation: OperationId,
}
impl CommandHandler for TransitionAfterPreparation {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        env: &Preparation<'_>,
    ) -> Result<Option<Prepared>, StorageError> {
        let report = self.inner.prepare(ctx, command, env)?;
        let operation = self.operation.clone();
        write(&*self.store, move |tx| {
            let current = tx.operations().operation(&operation)?.unwrap();
            tx.operations().transition(
                &operation,
                current.revision,
                None,
                OperationState::ObservedComplete,
                None,
            )?;
            Ok(())
        })?;
        Ok(report)
    }
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        self.inner.decide(ctx, command, tx)
    }
}

#[test]
fn a_changed_journal_after_preparation_refuses_stale_report_publication() {
    let h = Harness::new();
    let store = h.open();
    seed(&*store);
    let operation = write(&*store, |tx| {
        let effect = journal(tx, "root", OperationState::OutcomeUnknown)?;
        Command::new("race", "Accepted")
            .linked(&effect, true)
            .append(tx)?;
        Ok(effect)
    })
    .unwrap();
    let ctx = principal(&*store, "operator", PrincipalKind::Human);
    let authority = Authority;
    let gateway = Gateway {
        authority: &authority,
        store: &*store,
        ids: &*h.ids,
    };
    let raced = gateway
        .command(
            &ctx,
            "evals.grade_mcp_command",
            &grade_frame("race", PROJECT, "race", &exact()),
            Arc::new(TransitionAfterPreparation {
                inner: EvalService::new(h.ids.clone(), h.clock()),
                store: store.clone(),
                operation,
            }),
        )
        .unwrap();
    assert!(
        matches!(raced,CommandReply::Recorded { receipt, .. }
        if matches!(&receipt.decision,DomainDecision::Refused { fault }
            if fault.code==DomainErrorCode::RevisionConflict)),
        "expected exact evidence fence"
    );
    assert!(stored(&*store, "race").is_empty());
    let fresh = report(
        gateway
            .command(
                &ctx,
                "evals.grade_mcp_command",
                &grade_frame("after-race", PROJECT, "race", &exact()),
                Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            )
            .unwrap(),
    );
    assert_eq!(fresh["outcome"], "passed");
}

#[test]
fn automatic_mcp_grades_join_the_approved_failure_review_without_an_adoption() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed(&*store);
        let suite = exact();
        let selected = suite.clone();
        write(&*store, |tx| {
            for name in ["declined-a", "declined-b"] {
                Command::new(name, "Refused").append(tx)?;
            }
            Ok(())
        })
        .unwrap();
        let evals = EvalSupervisor::new(
            store.clone(),
            Arc::new(EvalService::new(h.ids.clone(), h.clock())),
            vec![suite],
        );
        assert_eq!(evals.tick().await.unwrap(), 2);
        let first = stored(&*store, "declined-a");
        assert_eq!(first.len(), 1);
        assert!(first[0].report["nativeGradingReceipt"].is_null());
        let binding = write(&*store, move |tx| {
            super::comparison::monitor::activate_automatic_suite(tx, &selected)
        })
        .unwrap();
        assert_eq!(evals.tick().await.unwrap(), 2);
        let project = ProjectId(id(PROJECT));
        let rows = stored(&*store, "declined-a");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.report["nativeGradingReceipt"] == json!(binding))
        );
        let group = devworks_core::fingerprint::canonical_digest(&json!([
            "recurring-eval-failure",
            project,
            binding,
            "exact"
        ]))
        .unwrap();
        let event = read(&*store, |s| s.history().event(&EventId(id(&group)))).unwrap();
        assert_eq!(event.kind, "RecurringEvalFailuresObserved");
        assert_eq!(event.payload["samples"].as_array().unwrap().len(), 2);
        assert_eq!(evals.tick().await.unwrap(), 0);
        evals.drain().await;
    });
}

#[test]
fn suite_results_merge_recorded_sources_and_bind_page_to_the_exact_visible_scope() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed(&*store);
        session(&*store, "project-recorded", true, Some("root"));
        session(&*store, "workspace-recorded", true, None);
        write(&*store, |tx| Command::new("suite-mcp-command", "Applied").append(tx)).unwrap();
        let person = principal(&*store, "operator", PrincipalKind::Human);
        let project_agent = principal(&*store, "suite-agent", PrincipalKind::Agent)
            .with_lineage(Some(ProjectId(id(PROJECT))), None, None);
        let app = boot(composition(&h, store.clone(), vec![])).await.unwrap();
        let mut measurement = exact();
        let evaluator = EvalService::new(h.ids.clone(), h.clock());
        for session in ["project-recorded", "workspace-recorded"] {
            evaluator.grade_automatically(&*store, &id(session), &measurement).unwrap();
        }
        measurement.revision = devworks_core::protocol::Revision::new(2).unwrap();
        let mcp_report = grade(&app, &person, "suite-mcp-command", &measurement);
        let list = |ctx: &InvocationContext, project: Option<&str>, revision: Option<&str>, cursor: Option<&Value>| {
            let mut body = json!({"kind":"evals.suite_results","suiteId":measurement.id,"page":{"limit":1}});
            if let Some(project) = project { body["projectId"] = json!(project); }
            if let Some(revision) = revision { body["suiteRevision"] = json!(revision); }
            if let Some(cursor) = cursor { body["page"]["cursor"] = cursor.clone(); }
            let envelope = json!({"mode":"Query","protocol":"1.0-draft.1","schemaRevision":41,"queryId":"suite-results","body":body});
            match app.query(ctx, "evals.suite_results", &serde_json::to_vec(&envelope).unwrap()) {
                Ok(DomainQueryReply::Result { result, .. }) => Ok(serde_json::to_value(result).unwrap()["value"].clone()),
                Ok(DomainQueryReply::Rejected { fault, .. }) => Err(fault.code),
                Err(error) => panic!("{error:?}"),
            }
        };
        let first = list(&person, Some(PROJECT), None, None).unwrap();
        assert_eq!(first["items"][0]["kind"], "RecordedMcpCommand");
        assert_eq!(first["items"][0]["report"], mcp_report);
        assert_eq!(first["hasMore"], true);
        let cursor = &first["nextCursor"];
        let second = list(&person, Some(PROJECT), None, Some(cursor)).unwrap();
        assert_eq!(second["items"][0]["kind"], "RecordedSession");
        assert_eq!(second["items"][0]["report"]["sessionId"], "project-recorded");
        assert_eq!(second["hasMore"], false);
        assert_eq!(list(&person, Some(PROJECT), Some("1"), Some(cursor)), Err(DomainErrorCode::CursorExpired));
        assert_eq!(list(&person, Some(PROJECT), Some("1"), None).unwrap(), second);
        assert_eq!(list(&person, Some("other"), None, Some(cursor)), Err(DomainErrorCode::CursorExpired));
        assert!(list(&person, Some("other"), None, None).unwrap()["items"].as_array().unwrap().is_empty());
        let workspace = list(&person, None, None, None).unwrap();
        assert_eq!(workspace["items"][0]["report"]["sessionId"], "workspace-recorded");
        assert_eq!(workspace["hasMore"], false);
        assert_eq!(list(&project_agent, None, None, None), Err(DomainErrorCode::PermissionDenied));
        assert_eq!(list(&project_agent, Some("other"), None, None), Err(DomainErrorCode::PermissionDenied));
        let from_agent = list(&project_agent, Some(PROJECT), None, None).unwrap();
        assert_eq!(from_agent["items"], first["items"]);
        assert_eq!(list(&project_agent, Some(PROJECT), None, Some(cursor)), Err(DomainErrorCode::CursorExpired));
        let scoped_person = person.clone().with_lineage(Some(ProjectId(id(PROJECT))), None, None);
        let before = list(&scoped_person, Some(PROJECT), None, None).unwrap();
        let scoped_cursor = &before["nextCursor"];
        let rooted = scoped_person.clone().with_lineage(
            Some(ProjectId(id(PROJECT))), Some(RootId(id("root"))), None
        );
        assert_eq!(list(&rooted, Some(PROJECT), None, Some(scoped_cursor)), Err(DomainErrorCode::CursorExpired));
        assert_eq!(list(&rooted, Some(PROJECT), None, None).unwrap()["items"][0]["report"]["sessionId"], "project-recorded");

        app.shutdown().await;
    });
}
