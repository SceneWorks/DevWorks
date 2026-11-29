//! Recorded-work grading through native SQLite, host transcript writes and the gateway.
use super::*;
use devworks_core::protocol::records::{
    EvalOutcome, EvalReport, EvalReportPage, EvalRevisionContext, EvalSuiteSnapshot,
};
use devworks_core::services::evals::{
    EvalService,
    attribution::{REVISION_CATEGORIES, revision_manifest},
};

fn fixture() -> Fx {
    let mut fx = Fx::new();
    enable(&mut fx);
    fx.seed_session("session-a", "agent-a", Some("root-a"));
    fx
}
fn enable(fx: &mut Fx) {
    let service = Arc::new(EvalService::new(fx.h.ids.clone(), fx.h.clock.clone()));
    fx.cases = std::mem::replace(&mut fx.cases, UseCases::new()).with_evals(service);
}
fn suite(checks: Vec<Value>) -> EvalSuiteSnapshot {
    serde_json::from_value(
        json!({"id":"suite-a","revision":"1","name":"Recorded checks","checks":checks}),
    )
    .unwrap()
}
fn contains(name: &str, kind: &str, needle: &str) -> Value {
    json!({"id":name,"ruleRef":"recorded acceptance evidence","measurement":"Proxy",
        "predicate":{"kind":"TranscriptContains","entryKind":kind,"text":needle}})
}
fn tool_check() -> Value {
    json!({"id":"tools","ruleRef":"recorded tool completion","measurement":"Proxy",
        "predicate":{"kind":"ToolSucceeded","operation":"*"}})
}
fn grade(fx: &Fx, suite: &EvalSuiteSnapshot) -> EvalReport {
    match applied(fx.command(
        &fx.user(),
        "evals.grade",
        json!({"sessionId":"session-a","suite":suite}),
    )) {
        OperationResult::EvalsGrade { value } => value,
        other => panic!("unexpected grade: {other:?}"),
    }
}
fn results(
    fx: &Fx,
    ctx: &InvocationContext,
    session: &str,
    cursor: Option<&str>,
) -> DomainQueryReply {
    let mut page = json!({"limit":1});
    if let Some(cursor) = cursor {
        page["cursor"] = json!(cursor);
    }
    fx.query(
        ctx,
        "evals.results",
        json!({"sessionId":session,"page":page}),
    )
}
fn page(reply: DomainQueryReply) -> EvalReportPage {
    match result(reply) {
        OperationResult::EvalsResults { value } => value,
        other => panic!("{other:?}"),
    }
}
fn assistant(value: &str, interrupted: bool) -> Value {
    json!({"kind":"AssistantAttempt","requestId":"request-a","attemptId":"attempt-a",
        "visibleText":value,"interrupted":interrupted})
}
fn append_values(fx: &Fx, name: &str, bodies: Vec<Value>, sources: Vec<ContextSourceInput>) {
    let first = fx.session("session-a").next_sequence;
    let entries = bodies
        .into_iter()
        .enumerate()
        .map(|(i, body)| entry(&format!("{name}-{i}"), first + i as i64, body))
        .collect();
    let mut batch = SessionBatch::entries(tbatch(name, "session-a", 0, first, entries));
    batch.context_sources = sources;
    accepted(fx.append(&fx.worker("agent-a", "session-a"), batch));
}
fn manifest(revision: i64) -> Vec<ContextSourceInput> {
    let mut sources: Vec<_> = REVISION_CATEGORIES
        .iter()
        .map(|kind| ContextSourceInput {
            source_id: id(&format!("none-{}", kind.replace('.', "-"))),
            kind: (*kind).into(),
            source_revision: 1,
            artifact: None,
            token_estimate: 0,
            disposition: SourceDisposition::Included,
        })
        .collect();
    sources[0].source_id = id("effective-skill");
    sources[0].source_revision = revision;
    sources.push(revision_manifest(&sources).unwrap());
    sources
}
fn outcome(report: &EvalReport, expected: EvalOutcome) -> bool {
    report.runs.0.iter().flat_map(|r| &r.instances.0).any(|i| {
        serde_json::to_value(&i.outcome).unwrap() == serde_json::to_value(&expected).unwrap()
    })
}
/// Capture entire stored rows in all owned work/repository/Knowledge tables, including empty
/// tables. Evaluation receipts/reports/history are intentionally outside this invariant.
fn protected_rows(fx: &Fx) -> Vec<(String, Vec<String>)> {
    fx.store
        .with_writer_connection(|c| {
            let mut tables = c
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='table' AND (name LIKE \
            'knowledge_%' OR name LIKE 'work_%' OR name LIKE 'project_%' OR \
            name='projects' OR name='repositories' OR name LIKE 'git_%') ORDER BY \
            name",
                )
                .unwrap();
            let names: Vec<String> = tables
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let mut snapshots = Vec::new();
            for name in names {
                let mut statement = c.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
                let count = statement.column_count();
                let mut rows = statement
                    .query_map([], |r| {
                        let mut cells = Vec::new();
                        for n in 0..count {
                            cells.push(format!("{:?}", r.get_ref(n)?));
                        }
                        Ok(cells.join("|"))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>();
                rows.sort();
                snapshots.push((name, rows));
            }
            Ok(snapshots)
        })
        .unwrap()
}

#[test]
fn recorded_grades_persist_without_work_repository_or_knowledge_mutations() {
    let fx = fixture();
    append_values(
        &fx,
        "observed",
        vec![
            assistant("verified", false),
            json!({"kind":"ToolCallRecorded","toolCall":call("success",0)}),
            json!({"kind":"ToolResponseRecorded","call":key("success",0),"outcome":{"kind":"Completed","artifacts":[]}}),
        ],
        manifest(1),
    );
    let before = protected_rows(&fx);
    let measurement = suite(vec![
        contains("text", "AssistantAttempt", "verified"),
        tool_check(),
    ]);
    let report = grade(&fx, &measurement);
    assert!(matches!(report.outcome, EvalOutcome::Passed));
    assert_eq!(report.coverage.eligible.get(), 2);
    assert_eq!(report.coverage.graded.get(), 2);
    assert!(
        report.runs.0[0]
            .instances
            .0
            .iter()
            .all(|i| matches!(i.revision, EvalRevisionContext::Exact { .. }))
    );
    assert_eq!(protected_rows(&fx), before);
    let again = grade(&fx, &measurement);
    assert_eq!(report.id, again.id);
    assert_eq!(
        page(results(&fx, &fx.user(), "session-a", None))
            .items
            .0
            .len(),
        1
    );
    assert_eq!(protected_rows(&fx), before);
    let mut fx = fx.restart();
    enable(&mut fx);
    let persisted = page(results(&fx, &fx.user(), "session-a", None));
    assert_eq!(
        serde_json::to_value(&persisted.items.0[0]).unwrap(),
        serde_json::to_value(&report).unwrap()
    );
    assert_eq!(protected_rows(&fx), before);
}

#[test]
fn each_step_uses_its_recorded_revision_and_unmanifested_steps_are_explicitly_mixed() {
    let fx = fixture();
    append_values(&fx, "missing", vec![assistant("ok", false)], vec![]);
    // Both entries in each batch must see its sources from the first sequence.
    append_values(
        &fx,
        "first",
        vec![assistant("ok", false), assistant("ok", false)],
        manifest(1),
    );
    append_values(
        &fx,
        "second",
        vec![assistant("ok", false), assistant("ok", false)],
        manifest(2),
    );
    let report = grade(
        &fx,
        &suite(vec![contains("text", "AssistantAttempt", "ok")]),
    );
    let instances = &report.runs.0[0].instances.0;
    assert_eq!(instances.len(), 5);
    assert!(matches!(
        instances[0].revision,
        EvalRevisionContext::Mixed { .. }
    ));
    for (instance, revision) in instances[1..].iter().zip([1, 1, 2, 2]) {
        match &instance.revision {
            EvalRevisionContext::Exact {
                context_epoch,
                sources,
            } => {
                assert_eq!(context_epoch.get(), 0);
                assert_eq!(
                    sources
                        .0
                        .iter()
                        .find(|s| s.kind.0 == "eval.skill")
                        .unwrap()
                        .revision
                        .get(),
                    revision
                );
            }
            other => panic!("expected exact: {other:?}"),
        }
    }
}

#[test]
fn host_append_without_session_revision_change_creates_new_report_and_scoped_cursors() {
    let fx = fixture();
    let measurement = suite(vec![contains("text", "AssistantAttempt", "ok")]);
    append_values(&fx, "first", vec![assistant("ok", false)], vec![]);
    let revision = fx.session("session-a").revision;
    let first = grade(&fx, &measurement);
    append_values(&fx, "next", vec![assistant("ok", false)], vec![]);
    assert_eq!(fx.session("session-a").revision, revision);
    let next = grade(&fx, &measurement);
    assert_ne!(first.id, next.id);
    assert_ne!(first.session_sequence.get(), next.session_sequence.get());
    let first_page = page(results(&fx, &fx.user(), "session-a", None));
    assert!(first_page.has_more);
    let cursor = first_page.next_cursor.unwrap().0;
    let second_page = page(results(&fx, &fx.user(), "session-a", Some(&cursor)));
    assert!(!second_page.has_more);
    assert_ne!(first_page.items.0[0].id, second_page.items.0[0].id);
    fx.seed_session("other-session", "agent-a", Some("root-a"));
    assert_eq!(
        fault(results(&fx, &fx.user(), "other-session", Some(&cursor))).code,
        DomainErrorCode::CursorExpired
    );
    let keyed_body = json!({"sessionId":"session-a","suite":measurement});
    let original = fx.command_keyed(
        &fx.user(),
        "evals.grade",
        "scope-bound-grade",
        keyed_body.clone(),
    );
    assert!(!recorded(original).1);
    let replay = fx.command_keyed(
        &fx.user(),
        "evals.grade",
        "scope-bound-grade",
        keyed_body.clone(),
    );
    assert!(recorded(replay).1);
    let confined = fx.ctx("agent-p", PrincipalKind::Agent, Some("project-a"));
    let confined_body = json!({"sessionId":"session-a","suite":measurement});
    applied(fx.command_keyed(
        &confined,
        "evals.grade",
        "confined-replay",
        confined_body.clone(),
    ));
    let prior_revision = fx
        .read(|read| read.authority().principal(&actor("agent-p")))
        .unwrap()
        .revision;
    let by = fx.user();
    fx.write(move |tx| {
        auth::bind_principal(
            tx,
            &by,
            NewPrincipalBinding {
                actor: actor("agent-p"),
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::Worker),
                project_id: Some(project("project-b")),
                tool_families: None,
                bound_by: actor("user-a"),
            },
            Some(prior_revision),
        )
        .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
    });
    // Current stored authority must govern a receipt replay, even when the caller retains
    // its formerly valid invocation context and request key.
    let denied_replay =
        fx.command_keyed(&confined, "evals.grade", "confined-replay", confined_body);
    assert_eq!(rejected(denied_replay), Rejection::PermissionDenied);
    let foreign = fx.ctx("agent-b", PrincipalKind::Agent, Some("project-b"));
    assert_eq!(
        fault(results(&fx, &foreign, "session-a", None)).code,
        DomainErrorCode::NotFound
    );
    assert_eq!(
        refused(fx.command(
            &foreign,
            "evals.grade",
            json!({"sessionId":"session-a","suite":measurement})
        ))
        .code,
        DomainErrorCode::NotFound
    );
}

#[test]
fn recorded_nonbinary_outcomes_stay_out_of_the_pass_rate_and_incomplete_never_passes() {
    let fx = fixture();
    let mut bodies = vec![
        assistant("ok", false),
        assistant("different", false),
        assistant("ok", true),
    ];
    for (ordinal, status) in [
        json!({"kind":"Completed","artifacts":[]}),
        json!({"kind":"Failed","code":"failed"}),
        json!({"kind":"DependencyBlocked","blockerIds":["blocker-a"]}),
        json!({"kind":"CancelledBeforeDispatch"}),
    ]
    .into_iter()
    .enumerate()
    {
        let native = format!("call-{ordinal}");
        bodies.push(json!({"kind":"ToolCallRecorded","toolCall":call(&native,ordinal as u32)}));
        bodies.push(json!({"kind":"ToolResponseRecorded","call":key(&native,ordinal as u32),"outcome":status}));
    }
    append_values(&fx, "outcomes", bodies, vec![]);
    // A literal-text check on a valid non-text variant is an explicit grader error. Host
    // notices are host-authored; a worker can no longer forge one in its batch.
    let info = fx.store.info();
    let host = HostIngress::new(&*fx.store)
        .context(
            info.host_actor,
            PrincipalKind::Host,
            id("notice-invocation"),
            id("host-ui"),
            Counter::new(info.restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_session(id("session-a"));
    let next = fx.session("session-a").next_sequence;
    accepted(fx.append(
        &host,
        SessionBatch::entries(tbatch(
            "notice",
            "session-a",
            0,
            next,
            vec![entry(
                "notice-entry",
                next,
                json!({"kind":"HostNotice","source":"host-notice","artifact":art()}),
            )],
        )),
    ));
    let report = grade(
        &fx,
        &suite(vec![
            contains("text", "AssistantAttempt", "ok"),
            tool_check(),
            contains("unsupported", "HostNotice", "ok"),
            contains("absent", "UserMessage", "ok"),
        ]),
    );
    for expected in [
        EvalOutcome::Passed,
        EvalOutcome::Failed,
        EvalOutcome::EvidenceUnavailable,
        EvalOutcome::Unclear,
        EvalOutcome::Cancelled,
        EvalOutcome::GraderError,
        EvalOutcome::NotApplicable,
    ] {
        assert!(outcome(&report, expected));
    }
    assert_eq!(report.coverage.graded.get(), 4);
    assert_eq!(report.coverage.passed.get(), 2);
    assert_eq!(report.coverage.failed.get(), 2);
    assert_eq!(
        serde_json::to_value(report.coverage.pass_rate).unwrap(),
        json!(0.5)
    );
    assert!(!matches!(report.outcome, EvalOutcome::Passed));
    let interrupted = grade(
        &fx,
        &suite(vec![contains("interrupted", "AssistantAttempt", "ok")]),
    );
    assert!(!matches!(interrupted.outcome, EvalOutcome::Passed));
    let incomplete = fixture();
    append_values(
        &incomplete,
        "partial",
        vec![assistant("ok", false), assistant("ok", true)],
        vec![],
    );
    let partial = grade(
        &incomplete,
        &suite(vec![contains("partial", "AssistantAttempt", "ok")]),
    );
    assert_eq!(partial.coverage.passed.get(), 1);
    assert_eq!(partial.coverage.failed.get(), 0);
    assert_eq!(partial.coverage.ungraded.get(), 1);
    assert_eq!(
        serde_json::to_value(partial.coverage.pass_rate).unwrap(),
        json!(1.0)
    );
    assert!(!matches!(partial.outcome, EvalOutcome::Passed));
}

#[test]
fn more_than_one_transcript_page_preserves_every_candidate_in_bounded_coverage() {
    let fx = fixture();
    for chunk in 0..5 {
        let count = if chunk == 4 { 1 } else { 128 };
        append_values(
            &fx,
            &format!("page-{chunk}"),
            (0..count).map(|_| assistant("ok", false)).collect(),
            vec![],
        );
    }
    let report = grade(
        &fx,
        &suite(vec![contains("text", "AssistantAttempt", "ok")]),
    );
    assert_eq!(report.coverage.eligible.get(), 513);
    assert_eq!(
        report.coverage.graded.get() + report.coverage.ungraded.get(),
        513
    );
    assert!(report.runs.0[0].instances.0.len() <= 499);
    assert!(outcome(&report, EvalOutcome::BudgetExhausted));
    assert!(report.coverage.ungraded.get() > 0);
    assert!(!matches!(report.outcome, EvalOutcome::Passed));
    let persisted = page(results(&fx, &fx.user(), "session-a", None));
    assert_eq!(persisted.items.0[0].coverage.eligible.get(), 513);
}

fn record_check(name: &str, source: &str, pointer: &str, expected: Value) -> Value {
    json!({"id":name,"ruleRef":"native recorded source acceptance","measurement":"Proxy",
        "predicate":{"kind":"RecordFieldEquals","source":source,"pointer":pointer,"expected":expected}})
}

#[test]
fn every_native_record_source_is_graded_without_replaying_or_mutating_observed_work() {
    let fx = fixture();
    fx.store
        .with_writer_connection(|c| {
            super::super::super::conn::db(c.execute_batch(
                "INSERT INTO workflow_statuses VALUES('ready-a','project-a','Ready',\
            'Ready',1,1); UPDATE work_items SET status_id='ready-a' WHERE \
            id='root-a';",
            ))
        })
        .unwrap();
    let user = fx.user();
    fx.write(move |tx| {
        for kind in [LinkKind::Git, LinkKind::PullRequest, LinkKind::Review] {
            let is_review = kind == LinkKind::Review;
            record_link(
                tx,
                &user,
                NewHistoryLink {
                    root_id: root("root-a"),
                    kind,
                    git: (!is_review).then(|| GitFacts {
                        repository_id: id("repo-a"),
                        worktree_id: None,
                        branch: Some("feature/recorded".into()),
                        pull_request_url: Some("https://example.test/pr/42".into()),
                        head: serde_json::from_value(json!({"format":"Sha1","hex":"d".repeat(40)}))
                            .unwrap(),
                    }),
                    artifact: None,
                    target: is_review.then(|| ("review_run".into(), "review-a".into())),
                    summary: "Native recorded acceptance".into(),
                    supersedes: None,
                },
            )?
            .map_err(|r| StorageError::InvalidRecord(format!("{r:?}")))?;
        }
        let event_id =
            devworks_core::protocol::EventId(tx.new_id(devworks_core::ports::IdKind::Event));
        tx.history().append(NewEvent {
            id: event_id,
            actor: actor("user-a"),
            project_id: Some(project("project-a")),
            root_id: Some(root("root-a")),
            operation_id: None,
            aggregate_kind: "custom_native_fact".into(),
            aggregate_id: "acceptance-a".into(),
            aggregate_revision: 1,
            kind: "NativeAcceptanceRecorded".into(),
            payload: json!({"accepted":true}),
        })?;
        Ok(())
    });
    let before = protected_rows(&fx);
    let measurement = suite(vec![
        record_check("session", "Session", "/title", json!("Seeded")),
        record_check("history", "HistoryEvent", "/rootId", json!("root-a")),
        record_check("git", "GitLink", "/body/head/hex", json!("d".repeat(40))),
        record_check(
            "pr",
            "PullRequestLink",
            "/body/pullRequestUrl",
            json!("https://example.test/pr/42"),
        ),
        record_check("review", "ReviewLink", "/targetId", json!("review-a")),
        record_check("work", "WorkState", "/statusId", json!("ready-a")),
    ]);
    let report = grade(&fx, &measurement);
    assert!(matches!(report.outcome, EvalOutcome::Passed));
    for kind in [
        "Session",
        "HistoryEvent",
        "GitLink",
        "PullRequestLink",
        "ReviewLink",
        "WorkState",
    ] {
        assert!(
            report.runs.0[0]
                .instances
                .0
                .iter()
                .any(|i| i.source.as_ref().is_some_and(|s| s.kind.0 == kind)),
            "missing {kind}"
        );
    }
    assert!(
        report.runs.0[0]
            .instances
            .0
            .iter()
            .all(|i| matches!(i.revision, EvalRevisionContext::Mixed { .. }))
    );
    assert_eq!(protected_rows(&fx), before);
    // An arbitrary native domain event outside the public command-history projection must
    // still be visible to the full durable HistoryEvent source.
    let custom = grade(
        &fx,
        &suite(vec![record_check(
            "custom",
            "HistoryEvent",
            "/kind",
            json!("NativeAcceptanceRecorded"),
        )]),
    );
    assert!(
        custom.runs.0[0]
            .instances
            .0
            .iter()
            .any(|i| matches!(i.outcome, EvalOutcome::Passed))
    );
    let failures = grade(
        &fx,
        &suite(vec![
            record_check("wrong", "Session", "/title", json!("different")),
            record_check("missing", "Session", "/does-not-exist", Value::Null),
            record_check("invalid", "Session", "/title~2", Value::Null),
        ]),
    );
    for expected in [
        EvalOutcome::Failed,
        EvalOutcome::EvidenceUnavailable,
        EvalOutcome::GraderError,
    ] {
        assert!(outcome(&failures, expected));
    }
    assert_eq!(protected_rows(&fx), before);
    let transcript = fx.session("session-a");
    fx.write(|tx| {
        let mut work = tx.work().work(&id("root-a"))?.unwrap();
        let prior = work.revision;
        work.status_id = None;
        work.revision += 1;
        tx.work().update_work(&work, prior)
    });
    let changed = grade(&fx, &measurement);
    assert_ne!(
        changed.id, report.id,
        "a changed recorded source must produce a fresh report"
    );
    assert!(matches!(changed.outcome, EvalOutcome::Failed));
    assert_ne!(
        changed.evidence_digest.as_str(),
        report.evidence_digest.as_str()
    );
    assert_eq!(fx.session("session-a"), transcript);
    let old_id = report.id.clone();
    let mut reopened = fx.restart();
    enable(&mut reopened);
    let stored = reopened
        .read(|snapshot| snapshot.evals().eval_run(&old_id))
        .unwrap()
        .report;
    let work = stored
        .pointer("/runs/0/instances")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i.get("checkId") == Some(&json!("work")))
        .unwrap();
    assert_eq!(
        work.pointer("/observedValue/value"),
        Some(&json!("ready-a")),
        "persisted report must retain the earlier observed mutable status after change and reopen"
    );
}

#[test]
fn native_history_grading_excludes_its_own_root_scoped_audit_receipts() {
    let fx = fixture();
    let worker = fx.worker("agent-a", "session-a");
    let missing = grade(
        &fx,
        &suite(vec![record_check(
            "missing-git",
            "GitLink",
            "/revision",
            json!("missing"),
        )]),
    );
    assert!(outcome(&missing, EvalOutcome::EvidenceUnavailable));
    // Provide at least one ordinary domain event, then grade with root-bound authority so the
    // gateway's own evals.grade CommandDecided event is attached to the same root.
    append_values(
        &fx,
        "history-input",
        vec![assistant("original", false)],
        vec![],
    );
    let measurement = suite(vec![record_check(
        "history",
        "HistoryEvent",
        "/rootId",
        json!("root-a"),
    )]);
    let body = json!({"sessionId":"session-a","suite":measurement});
    let extract = |reply| match applied(reply) {
        OperationResult::EvalsGrade { value } => value,
        other => panic!("{other:?}"),
    };
    let first = extract(fx.command(&worker, "evals.grade", body.clone()));
    let attached_eval_audit = fx.read(|snapshot| {
        Ok(snapshot
            .history()
            .page(&EventFilter::Root(root("root-a")), 0, 500)?
            .events
            .iter()
            .any(|event| event.payload.get("operation") == Some(&json!("evals.grade"))))
    });
    assert!(
        attached_eval_audit,
        "feedback regression requires an eval audit event on the observed root"
    );
    let second = extract(fx.command(&worker, "evals.grade", body));
    assert_eq!(
        first.id, second.id,
        "evaluation audit output must not create a new source digest"
    );
    assert_eq!(
        first.coverage.eligible.get(),
        second.coverage.eligible.get()
    );
}

/// Deterministically model a different writer committing after the evaluator's read snapshot
/// and before gateway decision. The evaluator itself still receives its ordinary read ports.
struct ChangeWorkAfterPreparation {
    inner: EvalService,
    store: Arc<SqliteStore>,
}
impl devworks_core::ports::CommandHandler for ChangeWorkAfterPreparation {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &devworks_core::gateway::AdmittedCommand,
        env: &devworks_core::ports::Preparation<'_>,
    ) -> Result<Option<devworks_core::ports::Prepared>, StorageError> {
        let prepared = self.inner.prepare(ctx, command, env)?;
        run_write(&*self.store, WriteOptions::fixture(), |tx| {
            let mut work = tx.work().work(&id("root-a"))?.unwrap();
            let prior_revision = work.revision;
            work.title = "Changed by concurrent writer".into();
            work.search_key = "changed by concurrent writer".into();
            work.revision += 1;
            tx.work().update_work(&work, prior_revision)
        })?;
        Ok(prepared)
    }
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &devworks_core::gateway::AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<devworks_core::ports::Decided, devworks_core::ports::HandlerFailure> {
        self.inner.decide(ctx, command, tx)
    }
}

#[test]
fn a_work_source_changed_after_preparation_refuses_stale_evidence_without_losing_the_update() {
    let mut fx = fixture();
    let session_before = fx.session("session-a");
    let work_revision_before = fx
        .read(|snapshot| snapshot.work().work(&id("root-a")))
        .unwrap()
        .revision;
    let stale = suite(vec![record_check(
        "title",
        "WorkState",
        "/title",
        json!("Feature A"),
    )]);
    fx.cases.register(
        "evals.grade",
        None,
        Some(Arc::new(ChangeWorkAfterPreparation {
            inner: EvalService::new(fx.h.ids.clone(), fx.h.clock.clone()),
            store: fx.store.clone(),
        })),
    );
    let denied = refused(fx.command(
        &fx.user(),
        "evals.grade",
        json!({"sessionId":"session-a","suite":stale}),
    ));
    assert_eq!(denied.code, DomainErrorCode::RevisionConflict);
    assert_eq!(
        denied.target_kind.as_ref().map(|s| s.0.as_str()),
        Some("evaluation_evidence")
    );
    assert_eq!(
        fx.session("session-a"),
        session_before,
        "the fence must detect changed WorkState independently of the session revision/sequence"
    );
    assert!(
        fx.read(|snapshot| snapshot.evals().eval_runs(&id("session-a"), None, 500))
            .is_empty()
    );
    let updated = fx
        .read(|snapshot| snapshot.work().work(&id("root-a")))
        .unwrap();
    assert_eq!(updated.title, "Changed by concurrent writer");
    assert_eq!(updated.revision, work_revision_before + 1);
    enable(&mut fx);
    let fresh = grade(
        &fx,
        &suite(vec![record_check(
            "title",
            "WorkState",
            "/title",
            json!("Changed by concurrent writer"),
        )]),
    );
    assert!(matches!(fresh.outcome, EvalOutcome::Passed));
    let stored = serde_json::to_value(&fresh).unwrap();
    assert_eq!(
        stored.pointer("/runs/0/instances/0/observedValue/value"),
        Some(&json!("Changed by concurrent writer"))
    );
    assert_eq!(
        fx.read(|snapshot| snapshot.evals().eval_runs(&id("session-a"), None, 500))
            .len(),
        1
    );
}

fn measured_turn(
    fx: &Fx,
    session: &str,
    attempt: &str,
    context_revision: &str,
    tokens: u64,
    sources: &[(&str, &str, &str)],
    calls: Vec<Value>,
) {
    let first = fx.session(session).next_sequence;
    let mut response = assistant("observed", false);
    response["attemptId"] = json!(attempt);
    let entries = std::iter::once(response)
        .chain(calls)
        .enumerate()
        .map(|(i, body)| entry(&format!("{attempt}-{i}"), first + i as i64, body))
        .collect();
    accepted(fx.append(
        &fx.worker("agent-a", session),
        SessionBatch::entries(tbatch(attempt, session, 0, first, entries)),
    ));
    let event = NewEvent {
        id: devworks_core::protocol::EventId(id(&format!("event-{attempt}"))),
        actor: actor("agent-a"),
        project_id: Some(project("project-a")),
        root_id: Some(root("root-a")),
        operation_id: None,
        aggregate_kind: "provider_result".into(),
        aggregate_id: attempt.into(),
        aggregate_revision: 1,
        kind: "ProviderResultRecorded".into(),
        payload: json!({
            "sessionId": session, "attemptId": attempt, "binding": binding(),
            "turnStartSequence": first - 1, "evalRole": "worker",
            "evalSkillEligibility": {"projectId":"project-a","revisions":
                sources.iter().map(|(id, revision, _)| json!({
                    "instructionId": id, "revision": revision,
                })).collect::<Vec<_>>()},
            "evalRevisions": {"roleRevision":"role-7","routingRevision":context_revision,"appRevision":"app-1"},
            "evalContext": {
                "tokenEstimate": tokens, "roleInstructionDigest": format!("prompt-{tokens}"),
                "sources": sources.iter().map(|(id, revision, disposition)| json!({
                    "skill": {"instructionId": id, "revision": revision},
                    "disposition": disposition,
                })).collect::<Vec<_>>(),
            },
        }),
    };
    fx.write(move |tx| tx.history().append(event));
}

#[test]
fn skill_delivery_report_uses_distinct_sessions_and_preserves_unavailable_coverage() {
    use devworks_core::services::evals::skill_delivery::{
        AlwaysOnRevision, SkillDeliveryPeriod, SkillDeliveryScope,
    };

    let fx = fixture();
    for session in [
        "session-b",
        "session-mixed",
        "session-legacy",
        "session-unseen",
    ] {
        fx.seed_session(session, "agent-a", Some("root-a"));
    }
    fx.h.set_now(T0 + 1);
    fx.store
        .with_writer_connection(|connection| {
            // Production writes immutable provenance at artifact publication. This fixture assigns
            // it to the arguments artifact seeded by the shared SQLite session fixture.
            super::super::super::conn::db(
                connection.execute(
                    "UPDATE artifacts SET provenance_json=?1 WHERE id='artifact-a'",
                    [json!({"principalKind":"Host","derived":{
                        "kind":"ProviderEvidence","sessionId":"session-a","attemptId":"turn-a",
                        "evalSkillRead":{"instructionId":"skill-a","revision":"1"}
                    }})
                    .to_string()],
                ),
            )
        })
        .unwrap();
    let reads: Vec<_> = ["open-a", "open-again"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let mut call = call(name, i as u32);
            call["capabilityId"] = json!("devworks-query/skills.read");
            call["call"]["attemptId"] = json!("turn-a");
            json!({"kind":"ToolCallRecorded","toolCall":call})
        })
        .collect();
    let sources = [
        ("skill-a", "1", "Included"),
        ("skill-unreachable", "3", "Omitted"),
        ("skill-unopened", "4", "Truncated"),
    ];
    measured_turn(&fx, "session-a", "turn-a", "context-1", 10, &sources, reads);
    measured_turn(
        &fx,
        "session-b",
        "turn-b",
        "context-1",
        21,
        &sources,
        vec![],
    );
    measured_turn(
        &fx,
        "session-mixed",
        "turn-m1",
        "context-1",
        10,
        &sources,
        vec![],
    );
    measured_turn(
        &fx,
        "session-mixed",
        "turn-m2",
        "context-2",
        70,
        &[("skill-a", "2", "Included")],
        vec![],
    );
    accepted(fx.append(
        &fx.worker("agent-a", "session-legacy"),
        SessionBatch::entries(tbatch(
            "legacy",
            "session-legacy",
            0,
            1,
            vec![entry(
                "legacy-entry",
                1,
                assistant("retained text only", false),
            )],
        )),
    ));
    fx.write(|tx| {
        tx.actors().register(
            &actor("external-client"),
            PrincipalKind::McpClient,
            "External",
        )?;
        for project_id in ["project-a", "project-b"] {
            tx.history().append(NewEvent {
                id: devworks_core::protocol::EventId(id(&format!("external-{project_id}"))),
                actor: actor("external-client"),
                project_id: Some(project(project_id)),
                root_id: None,
                operation_id: None,
                aggregate_kind: "command".into(),
                aggregate_id: format!("command-{project_id}"),
                aggregate_revision: 1,
                kind: "CommandDecided".into(),
                payload: json!({}),
            })?;
        }
        Ok(())
    });
    fx.h.set_now(T0 + 10);
    measured_turn(
        &fx,
        "session-b",
        "excluded",
        "context-3",
        100,
        &[("skill-a", "9", "Included")],
        vec![],
    );
    let before = fx.read(|snapshot| Ok(snapshot.stamp().committed_sequence));
    let grader = EvalService::new(fx.h.ids.clone(), fx.h.clock.clone());
    let report = grader
        .skill_delivery_report(
            fx.store.as_ref(),
            &SkillDeliveryScope::Project(project("project-a")),
            SkillDeliveryPeriod {
                start_ms: T0,
                end_ms: T0 + 10,
            },
            &ReadOptions::default(),
        )
        .unwrap();
    assert_eq!(report.source_watermark, before);
    assert_eq!(
        fx.read(|snapshot| Ok(snapshot.stamp().committed_sequence)),
        before
    );
    assert_eq!(report.native_sessions, 5);
    assert_eq!(report.external_mcp_records_evidence_unavailable, 1);
    assert_eq!(report.delivery_evidence_unavailable, 2);
    assert_eq!(report.opening_evidence_unavailable, 2);
    assert_eq!(report.always_on_evidence_unavailable, 2);
    let skill = |id: &str, rev| {
        report
            .skills
            .iter()
            .find(|row| row.skill.instruction_id.as_str() == id && row.skill.revision.get() == rev)
            .unwrap()
    };
    let seen = skill("skill-a", 1);
    assert_eq!(seen.eligible_sessions, 3);
    assert_eq!(seen.delivery_observed_sessions, 3);
    assert_eq!(seen.delivered_sessions, 3);
    assert_eq!(seen.opening_observed_sessions, 3);
    assert_eq!(seen.opened_sessions, 1);
    assert!(!seen.unused);
    let omitted = skill("skill-unreachable", 3);
    assert!(omitted.unreachable && omitted.unused);
    assert_eq!(omitted.delivery_observed_sessions, 3);
    let truncated = skill("skill-unopened", 4);
    assert_eq!(truncated.delivered_sessions, 3);
    assert!(!truncated.unreachable && truncated.unused);
    assert_eq!(report.skills.len(), 4);
    assert_eq!(report.always_on.len(), 2);
    let exact = report
        .always_on
        .iter()
        .find(|row| matches!(row.revision, AlwaysOnRevision::Exact { .. }))
        .unwrap();
    assert_eq!(exact.session_count, 2);
    assert_eq!(
        (exact.min_tokens, exact.median_tokens, exact.max_tokens),
        (10, 15.5, 21)
    );
    let mixed = report
        .always_on
        .iter()
        .find(|row| matches!(row.revision, AlwaysOnRevision::Mixed))
        .unwrap();
    assert_eq!(
        (mixed.session_count, mixed.min_tokens, mixed.max_tokens),
        (1, 70, 70)
    );
}

#[test]
fn skill_delivery_report_uses_the_recorded_result_for_an_unversioned_read() {
    use devworks_core::services::evals::skill_delivery::{SkillDeliveryPeriod, SkillDeliveryScope};

    let fx = fixture();
    fx.seed_session("session-pending", "agent-a", Some("root-a"));
    let skill_call = |attempt: &str, argument: &str| {
        let mut call = call("unversioned", 0);
        call["call"]["attemptId"] = json!(attempt);
        call["capabilityId"] = json!("devworks/skills.read");
        call["arguments"]["artifactId"] = json!(argument);
        call["arguments"]["versionId"] = json!(format!("version-{argument}"));
        call
    };
    let resolved = skill_call("turn-resolved", "arguments-resolved");
    let pending = skill_call("turn-pending", "arguments-pending");
    let recorded_target = json!({"instructionId":"skill-a","revision":null});
    let call_key = resolved["call"].clone();
    fx.write(move |tx| {
        let artifact = tx.artifacts().artifact(&id("artifact-a"))?.unwrap();
        let version = tx.artifacts().version(&id("version-a"))?.unwrap();
        for (name, derived) in [
            (
                "arguments-resolved",
                json!({"kind":"ProviderEvidence","sessionId":"session-a",
                "attemptId":"turn-resolved","evalSkillRead":recorded_target}),
            ),
            (
                "arguments-pending",
                json!({"kind":"ProviderEvidence","sessionId":"session-pending",
                "attemptId":"turn-pending","evalSkillRead":recorded_target}),
            ),
            (
                "skill-result",
                json!({"kind":"ToolResult","sessionId":"session-a","call":call_key,
                "evalSkillRead":{"instructionId":"skill-a","revision":"2"}}),
            ),
        ] {
            let mut artifact = artifact.clone();
            artifact.id = id(name);
            artifact.current_version_id = None;
            artifact.provenance = json!({"principalKind":"Host","derived":derived});
            tx.artifacts().insert_artifact(&artifact)?;
            let mut version = version.clone();
            version.id = id(&format!("version-{name}"));
            version.artifact_id = artifact.id.clone();
            tx.artifacts().insert_version(&version)?;
            artifact.current_version_id = Some(version.id);
            tx.artifacts().update_artifact(&artifact)?;
        }
        Ok(())
    });
    let mut response = art();
    response["artifactId"] = json!("skill-result");
    response["versionId"] = json!("version-skill-result");
    measured_turn(
        &fx,
        "session-a",
        "turn-resolved",
        "old-context",
        21,
        &[("skill-a", "1", "Included")],
        vec![
            json!({"kind":"ToolCallRecorded","toolCall":resolved}),
            json!({"kind":"ToolResponseRecorded","call":resolved["call"],
                "outcome":{"kind":"Completed","artifacts":[response]}}),
        ],
    );
    measured_turn(
        &fx,
        "session-a",
        "turn-adopted",
        "new-context",
        22,
        &[("skill-a", "2", "Included")],
        vec![],
    );
    measured_turn(
        &fx,
        "session-pending",
        "turn-pending",
        "old-context",
        21,
        &[("skill-a", "1", "Included")],
        vec![json!({"kind":"ToolCallRecorded","toolCall":pending})],
    );
    let report = EvalService::new(fx.h.ids.clone(), fx.h.clock.clone())
        .skill_delivery_report(
            fx.store.as_ref(),
            &SkillDeliveryScope::Project(project("project-a")),
            SkillDeliveryPeriod {
                start_ms: T0,
                end_ms: T0 + 1,
            },
            &ReadOptions::default(),
        )
        .unwrap();
    assert_eq!(report.opening_evidence_unavailable, 1);
    let old = &report.skills[0];
    assert_eq!(old.skill.revision.get(), 1);
    assert_eq!(
        (
            old.eligible_sessions,
            old.opening_observed_sessions,
            old.opened_sessions
        ),
        (2, 1, 0)
    );
    assert!(!old.unused);
    let new = &report.skills[1];
    assert_eq!(new.skill.revision.get(), 2);
    assert_eq!(new.opened_sessions, 1);
}

#[test]
fn skill_delivery_query_is_authorized_bounded_and_ignores_out_of_period_payloads() {
    use devworks_core::protocol::records::EvalSkillDeliveryRow;

    let fx = fixture();
    append_values(
        &fx,
        "old",
        vec![assistant("outside the period", false)],
        vec![],
    );
    // A bad historical payload outside the declared period must never be decoded by this query.
    fx.store.with_writer_connection(|connection| {
        super::super::super::conn::db(connection.execute_batch(
            "PRAGMA ignore_check_constraints=ON;
             UPDATE transcript_chunks SET payload_json='invalid' WHERE session_id='session-a' AND seq=1;
             PRAGMA ignore_check_constraints=OFF;",
        ))
    }).unwrap();
    fx.h.set_now(T0 + 2);
    measured_turn(
        &fx,
        "session-a",
        "new",
        "route-1",
        10,
        &[("skill-a", "1", "Included"), ("skill-b", "1", "Omitted")],
        vec![],
    );
    let query = |ctx: &InvocationContext, project_id: &str, cursor: Option<&str>| {
        let mut page = json!({"limit":1});
        if let Some(cursor) = cursor {
            page["cursor"] = json!(cursor);
        }
        fx.raw_query(ctx, "evals.skill_delivery_report", json!({
            "protocol":"1.0-draft.1","mode":"Query","schemaRevision":36,"queryId":"report-query",
            "body":{"kind":"evals.skill_delivery_report","scope":{"kind":"Project","projectId":project_id},
                "startMs":(T0+1).to_string(),"endMs":(T0+3).to_string(),"page":page}
        }))
    };
    let user = fx.user();
    let worker = fx.worker("agent-p", "session-a");
    for caller in [&user, &worker] {
        let OperationResult::EvalsSkillDeliveryReport { value } =
            result(query(caller, "project-a", None))
        else {
            panic!("expected skill delivery report")
        };
        assert_eq!(value.coverage.native_sessions.get(), 1);
        assert_eq!(value.coverage.delivery_evidence_unavailable.get(), 0);
        assert_eq!(value.items.0.len(), 1);
        assert!(matches!(
            value.items.0[0],
            EvalSkillDeliveryRow::Skill { .. }
        ));
        assert!(value.has_more);
        let cursor = value.next_cursor.as_ref().unwrap();
        let OperationResult::EvalsSkillDeliveryReport { value: next } =
            result(query(caller, "project-a", Some(&cursor.0)))
        else {
            panic!("expected next page")
        };
        assert_ne!(
            serde_json::to_value(&value.items).unwrap(),
            serde_json::to_value(next.items).unwrap()
        );
    }
    assert!(matches!(
        query(&worker, "project-b", None),
        DomainQueryReply::Rejected { .. }
    ));
}

#[test]
fn skill_delivery_context_groups_use_route_and_app_witnesses_instead_of_prompt_bytes() {
    use devworks_core::services::evals::skill_delivery::{
        AlwaysOnRevision, SkillDeliveryPeriod, SkillDeliveryScope,
    };

    let fx = fixture();
    fx.seed_session("session-app", "agent-a", Some("root-a"));
    fx.seed_session("session-stable", "agent-a", Some("root-a"));
    for (session, attempt, route, tokens) in [
        ("session-a", "route-before", "route-1", 10),
        ("session-a", "route-after", "route-2", 10),
        ("session-app", "app-before", "route-1", 10),
        ("session-app", "app-after", "route-1", 10),
        ("session-stable", "prompt-short", "route-1", 10),
        ("session-stable", "prompt-long", "route-1", 25),
    ] {
        measured_turn(
            &fx,
            session,
            attempt,
            route,
            tokens,
            &[("skill-a", "1", "Included")],
            vec![],
        );
    }
    fx.store.with_writer_connection(|connection| {
        super::super::super::conn::db(connection.execute(
            "UPDATE events SET payload_json=json_set(payload_json,'$.evalRevisions.appRevision','app-2') WHERE aggregate_kind='provider_result' AND aggregate_id='app-after'",
            [],
        ))
    }).unwrap();
    let report = EvalService::new(fx.h.ids.clone(), fx.h.clock.clone())
        .skill_delivery_report(
            fx.store.as_ref(),
            &SkillDeliveryScope::Project(project("project-a")),
            SkillDeliveryPeriod {
                start_ms: T0,
                end_ms: T0 + 1,
            },
            &ReadOptions::default(),
        )
        .unwrap();
    let mixed = report
        .always_on
        .iter()
        .find(|group| matches!(group.revision, AlwaysOnRevision::Mixed))
        .unwrap();
    assert_eq!(mixed.session_count, 2);
    let exact = report
        .always_on
        .iter()
        .find(|group| matches!(group.revision, AlwaysOnRevision::Exact { .. }))
        .unwrap();
    assert_eq!(exact.session_count, 1);
    assert_eq!(exact.median_tokens, 25.0);
}
