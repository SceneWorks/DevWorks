//! Replay through the native owner API against SQLite and real content-addressed artifacts.
use super::*;
use devworks_core::{
    protocol::provider::{ArtifactRef, CompleteToolCall, ToolOutcome},
    services::{
        artifacts::{host::HostArtifactPublication, version_ref},
        evals::opportunities::Pattern,
    },
};
use devworks_engine::runtime::Runtime;

fn artifact(app: &Runtime, bytes: &[u8], provenance: serde_json::Value) -> ArtifactRef {
    let service = app.artifacts().clone();
    let staged = service
        .stage_host_bytes(&**app.store(), bytes, json!({"kind":"fixture"}))
        .unwrap()
        .unwrap();
    let pending = staged.clone();
    let version = write(&**app.store(), move |tx| {
        service.commit_host_bytes_in_scope(
            tx,
            &pending,
            HostArtifactPublication {
                title: "Native evidence",
                media_type: "application/json",
                provenance,
                scope: ArtifactScope::Project(ProjectId(id("project"))),
                owner: ActorId(id("host")),
            },
        )
    })
    .unwrap();
    app.artifacts()
        .settle_host_bytes(&**app.store(), &staged, true);
    version_ref(&version)
}

fn append(app: &Runtime, session: &StoredSession, capability: &str, args: &[u8], output: &[u8]) {
    let store = &**app.store();
    let mut s = read(store, |r| r.sessions().session(&session.id)).unwrap();
    let seq = s.next_sequence;
    let native = format!("{}-call-{seq}", s.id.as_str());
    let attempt = format!("{}-attempt-{seq}", s.id.as_str());
    let key = json!({"attemptId":attempt,"nativeCallId":native,"ordinal":"0"});
    let arguments = artifact(
        app,
        args,
        json!({"kind":"ProviderEvidence","sessionId":s.id,"attemptId":attempt}),
    );
    let result = artifact(
        app,
        output,
        json!({"kind":"ToolResult","sessionId":s.id,"call":key}),
    );
    let capability = capability.to_owned();
    let call:CompleteToolCall = serde_json::from_value(json!({"call":key,"capabilityId":capability,"inputSchema":{"schemaId":"test/query","revision":"1","sha256":digest("schema")},"arguments":arguments,"nativeItem":arguments})).unwrap();
    let outcome = ToolOutcome::Completed {
        artifacts: vec![result],
    };
    write(store, move |tx| {
        let mut stored = StoredToolCall {
            session_id: s.id.clone(),
            attempt_id: id(&attempt),
            native_call_id: native.clone(),
            ordinal: 0,
            capability_id: capability,
            call_sequence: seq,
            response_sequence: None,
            outcome: None,
            operation_id: None,
        };
        for (offset, kind, body) in [
            (
                0,
                "ToolCallRecorded",
                json!({"kind":"ToolCallRecorded","toolCall":call}),
            ),
            (
                1,
                "ToolResponseRecorded",
                json!({"kind":"ToolResponseRecorded","call":key,"outcome":outcome}),
            ),
        ] {
            tx.sessions().insert_entry(&StoredEntry {
                session_id: s.id.clone(),
                sequence: seq + offset,
                entry_id: id(&format!("{native}-{offset}")),
                batch_id: id("batch"),
                context_epoch: 0,
                actor: s.agent_id.clone(),
                kind: kind.into(),
                created_at_ms: T0,
                body,
            })?;
        }
        tx.sessions().insert_tool_call(&stored)?;
        stored.response_sequence = Some(seq + 1);
        stored.outcome = Some("Completed".into());
        tx.sessions().record_response(&stored)?;
        s.next_sequence += 2;
        tx.sessions().update_session(&s)
    })
    .unwrap();
}

#[test]
fn dw660_opportunities_replay_terminal_histories_and_protect_required_checks() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        seed_work(&*store);
        let app = boot(composition(&h, store.clone(), vec![])).await.unwrap();
        let owner = comparison_context(&*store);
        let project = ProjectId(id("project"));
        let stopped = session(&*store, "coordinator", false, Some("root"));
        activation(&*store, ActivationPhase::Stopped);
        assignment(&*store, "coordinator", false, AssignmentState::Waiting);
        let passed = recorded_session(&*store, "passed", true, 1, 1);
        let failed = recorded_session(&*store, "failed", false, 2, 1);
        let live = recorded_session_at_boundary(&*store, "active", true, 1, 1, false);
        let cap = "devworks-analysis/graph_cluster";
        let required = "devworks-query/roles.read";
        let mut grade = suite();
        let mut gate = grade.checks.0[0].clone();
        gate.id = id("required");
        gate.measurement = devworks_core::protocol::records::EvalMeasurementKind::EnforcedRule;
        gate.predicate =
            serde_json::from_value(json!({"kind":"ToolSucceeded","operation":required})).unwrap();
        for s in [&stopped, &passed, &failed, &live] {
            for (tool, args, answer) in [
                (cap, "a", "x"),
                (cap, "a", "x"),
                (cap, "b", "x"),
                (cap, "b", "y"),
                (required, "r", "v"),
                (required, "r", "v"),
            ] {
                append(&app, s, tool, args.as_bytes(), answer.as_bytes());
            }
        }
        grade.checks.0.push(gate);
        for s in [&passed, &failed, &stopped] {
            host_grade(&h, &*store, s, &grade);
        }
        let rows = app.eval_opportunities(&owner, &project).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.pattern, Pattern::UnchangedGraphQuery);
        assert_eq!(
            (row.distinct_tasks, row.eligible_tasks, row.evidence.len()),
            (3, 3, 3)
        );
        assert_eq!(row.priced_attempts, 0);
        assert_eq!(row.observed_window_ms, Some(2));
        assert!(
            row.evidence.iter().all(|e| e.previous_call.is_some()
                && e.sequence == 4
                && e.priced_micro_usd.is_none())
        );
        assert!(
            row.evidence
                .iter()
                .any(|e| e.session == stopped.id && e.outcome == "Completed")
        );
        assert!(
            row.evidence.iter().any(|e| e.session == failed.id
                && e.grades.iter().any(|(_, outcome)| outcome == "failed"))
        );
        assert!(
            row.evidence.iter().any(|e| e.session == passed.id
                && e.grades.iter().any(|(_, outcome)| outcome == "passed"))
        );
        assert_eq!(
            app.eval_opportunities(&owner, &project).unwrap()[0].id,
            row.id
        );
        for ctx in [
            owner
                .clone()
                .with_lineage(Some(ProjectId(id("another-project"))), None, None),
            owner
                .clone()
                .with_lineage(Some(project.clone()), Some(RootId(id("root"))), None),
            principal(&*store, "reader-agent", PrincipalKind::Agent),
        ] {
            assert!(matches!(
                app.eval_opportunities(&ctx, &project),
                Err(StorageError::ScopeDenied)
            ));
        }
        app.shutdown().await;
    });
}
