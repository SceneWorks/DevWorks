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
    let transcript;
    let output = if capability == "devworks-query/sessions.transcript" {
        transcript=serde_json::to_vec(&json!({"protocol":"1.0-draft.1","queryId":native,"stamp":{"storeId":"store","restoreEpoch":"1","scopeRevision":"1","policyRevision":"1","sequence":seq.to_string()},"sessionId":s.id,"entries":[],"nextCursor":format!("end-{seq}"),"hasMore":false})).unwrap();
        transcript.as_slice()
    } else {
        output
    };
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
    runtime().block_on(replay(&h));
}

async fn replay(h: &Harness) {
    let store = h.open();
    seed_work(&*store);
    let app = boot(composition(h, store.clone(), vec![])).await.unwrap();
    let owner = comparison_context(&*store);
    let project = ProjectId(id("project"));
    write(&*store,|tx|{
            let repo=id("review-repository");
            let project=ProjectId(id("project"));
            tx.projects().insert_repository(&StoredRepository{id:repo.clone(),location:"review-fixture".into(),name:"Review fixture".into(),remote_url:None,primary:true,lifecycle:ACTIVE.into(),languages:vec![],revision:1,registered_at_ms:T0})?;
            tx.projects().set_members(&project,std::slice::from_ref(&repo))?;
            tx.work().set_work_repositories(&id("root"),std::slice::from_ref(&repo))?;
            for (key,scope,subject,operation) in [
                ("repository-work-gate", ConfigScope::Workspace,json!({"kind":"Skill","name":"Review skill"}),"devworks-query/sessions.transcript"),
                ("unrelated-role-gate",ConfigScope::Workspace,json!({"kind":"Role","name":"worker"}),"devworks-analysis/graph_cluster")
            ] {
                let parsed=json!({"suite":{"measures":[subject],"checks":[{"id":"check","ruleRef":"verify","measurement":"Proxy","predicate":{"kind":"ToolSucceeded","operation":operation}}],"exceptions":[]}});
                monitor::seed_revisions(tx,InstructionKind::Suite,key,key,scope,vec![(digest(key),parsed)])?;
            }
            for (source,name) in [("skill","Example skill"),("repo-skill","Review skill")] {
                monitor::seed_revisions(tx,InstructionKind::Skill,source,name,ConfigScope::Project(project.clone()),vec![(digest(source),json!({}))])?;
            }
            Ok(())
        }).unwrap();
    let stopped = session(&*store, "coordinator", false, Some("root"));
    activation(&*store, ActivationPhase::Stopped);
    assignment(&*store, "coordinator", false, AssignmentState::Waiting);
    let passed = recorded_session(&*store, "passed", true, 1, 1);
    let failed = recorded_session(&*store, "failed", false, 2, 1);
    let live = recorded_session_at_boundary(&*store, "active", true, 1, 1, false);
    let mixed = recorded_session_with_skill(
        &*store,
        "mixed",
        true,
        1,
        1,
        true,
        "skill",
        false,
        "UserMessage",
    );
    let donor = recorded_session_with_skill(
        &*store,
        "prior-review",
        true,
        1,
        1,
        false,
        "repo-skill",
        true,
        "UserMessage",
    );
    let sources = read(&*store, |r| {
        r.sessions().context_sources(&donor.id, 0, 0, 500)
    });
    write(&*store, move |tx| {
        for mut row in sources {
            row.session_id = id("coordinator");
            tx.sessions().insert_context_source(&row)?;
        }
        Ok(())
    })
    .unwrap();
    let cap = "devworks-analysis/graph_cluster";
    let required = "devworks-query/roles.read";
    let mut grade = suite();
    let mut gate = grade.checks.0[0].clone();
    gate.id = id("required");
    gate.predicate =
        serde_json::from_value(json!({"kind":"ToolSucceeded","operation":required})).unwrap();
    for s in [&stopped, &passed, &failed, &live, &mixed] {
        for (tool, args, answer) in [
            (cap, "a", "x"),
            (cap, "b", "x"),
            ("devworks-query/repositories.list", "one-off", "list"),
            (cap, "a", "x"),
            (cap, "b", "y"),
            ("devworks-query/sessions.transcript", "t", "content"),
            ("devworks-query/sessions.transcript", "t", "content"),
            (required, "r", "v"),
            (required, "r", "v"),
        ] {
            append(&app, s, tool, args.as_bytes(), answer.as_bytes());
        }
    }
    grade.checks.0.push(gate);
    for s in [&passed, &failed, &stopped, &mixed] {
        host_grade(h, &*store, s, &grade);
    }
    let rows = app.eval_opportunities(&owner, &project).unwrap();
    assert_eq!(rows.len(), 2);
    let transcript = rows
        .iter()
        .find(|r| r.capability == "devworks-query/sessions.transcript")
        .unwrap();
    assert_eq!(transcript.distinct_tasks, 2);
    assert!(
        transcript
            .evidence
            .iter()
            .all(|e| e.session == passed.id || e.session == failed.id)
    );
    let row = rows.iter().find(|r| r.capability == cap).unwrap();
    assert_eq!(row.pattern, Pattern::UnchangedGraphQuery);
    assert_eq!(
        (row.distinct_tasks, row.eligible_tasks, row.evidence.len()),
        (3, 4, 3)
    );
    assert_eq!(row.priced_attempts, 0);
    assert_eq!(row.observed_window_ms, Some(2));
    assert!(
        row.evidence
            .iter()
            .all(|e| e.previous_call.is_some() && e.sequence == 8 && e.priced_micro_usd.is_none())
    );
    assert!(
        row.evidence
            .iter()
            .any(|e| e.session == stopped.id && e.outcome == "Completed")
    );
    assert!(
        row.evidence
            .iter()
            .any(|e| e.session == failed.id
                && e.grades.iter().any(|(_, outcome)| outcome == "failed"))
    );
    assert!(
        row.evidence
            .iter()
            .any(|e| e.session == passed.id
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
}
