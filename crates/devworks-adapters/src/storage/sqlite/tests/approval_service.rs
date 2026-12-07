//! Approval business behavior on the real durable store; no inference or external effects.
use super::{Harness, T0};
use crate::storage::sqlite::SqliteStore;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::ports::storage::*;
use devworks_core::ports::{AuthorityDenial, AuthorityPort, AuthorityRequest, Authorization};
use devworks_core::protocol::records::SettingAssignment;
use devworks_core::protocol::results::{DomainDecision, DomainQueryReply, OperationResult};
use devworks_core::protocol::{ActorId, CommandReply, Counter, DomainErrorCode, Id, Revision};
use devworks_core::services::{UseCases, approvals::ApprovalService, runs::ControlService};
use devworks_core::settings::catalog::{AgentRole, PrincipalRoles, descriptor};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}
fn actor(s: &str) -> ActorId {
    ActorId(id(s))
}
struct Roles;
impl PrincipalRoles for Roles {
    fn role(&self, _: &InvocationContext) -> Option<AgentRole> {
        Some(AgentRole::WorkspaceCoordinator)
    }
}
struct Allow;
impl AuthorityPort for Allow {
    fn authorize(
        &self,
        _: &InvocationContext,
        _: &AuthorityRequest<'_>,
    ) -> Result<Authorization, AuthorityDenial> {
        Ok(Authorization::direct())
    }
}
struct Fx {
    h: Harness,
    s: SqliteStore,
    cases: UseCases,
    n: AtomicU64,
}
impl Fx {
    fn new() -> Self {
        let h = Harness::new();
        let s = h.store();
        run_write(&s, WriteOptions::fixture(), |tx| {
            for (w, k) in [
                ("user", PrincipalKind::Human),
                ("agent", PrincipalKind::Agent),
            ] {
                tx.actors().register(&actor(w), k, w)?;
            }
            tx.decisions().bind_notification_user(&actor("user"))?;
            Ok(())
        })
        .unwrap();
        let control = Arc::new(ControlService::new(h.ids.clone()));
        let base = UseCases::new().with_projects(Arc::new(
            devworks_core::services::projects::ProjectService::new(h.ids.clone(), control.clone()),
        ));
        let svc = Arc::new(
            ApprovalService::new(h.ids.clone(), h.clock.clone(), Arc::new(Roles), control)
                .with_catalog(
                    devworks_core::services::approvals::ApprovalCatalog::qualified(&base),
                )
                .with_owners(Arc::new(
                    devworks_core::services::approvals::owner_preview::NativeOwnerPreviews::default()
                        .register(Arc::new(devworks_core::services::projects::ProjectApprovals)),
                )),
        );
        Self {
            h,
            s,
            cases: base.with_approvals(svc),
            n: AtomicU64::new(0),
        }
    }
    fn ctx(&self, who: &str) -> InvocationContext {
        let info = self.s.info();
        HostIngress::new(&self.s).context(
            actor(who),
            if who == "user" {
                PrincipalKind::Human
            } else {
                PrincipalKind::Agent
            },
            id("invoke"),
            id("main"),
            Counter::new(info.restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
    }
    fn gateway(&self) -> devworks_core::gateway::Gateway<'_> {
        devworks_core::gateway::Gateway {
            authority: &Allow,
            store: &self.s,
            ids: &*self.h.ids,
        }
    }
    fn command(&self, ctx: &InvocationContext, op: &str, mut body: Value) -> DomainDecision {
        body["kind"] = json!(op);
        let frame = json!({
            "protocol": "1.0-draft.1",
            "mode": "Command",
            "schemaRevision": 3,
            "requestKey": format!("key-{}", self.n.fetch_add(1, Ordering::SeqCst)),
            "body": body
        });
        match self
            .cases
            .command(&self.gateway(), ctx, op, frame.to_string().as_bytes())
            .unwrap()
        {
            CommandReply::Recorded { receipt, .. } => receipt.decision,
            r => panic!("unrecorded: {r:?}"),
        }
    }
    fn query(&self, op: &str, mut body: Value) -> OperationResult {
        body["kind"] = json!(op);
        let frame = json!({"protocol":"1.0-draft.1","mode":"Query","schemaRevision":3,"queryId":"query","body":body});
        match self
            .cases
            .query(
                &self.gateway(),
                &self.ctx("user"),
                op,
                frame.to_string().as_bytes(),
            )
            .unwrap()
        {
            DomainQueryReply::Result { result, .. } => result,
            r => panic!("query refused: {r:?}"),
        }
    }
    fn stage(&self) -> devworks_core::ports::storage::ProposalRecord {
        let context = self.ctx("agent");
        let d = descriptor("delivery.autoMerge").unwrap();
        let entries: Vec<SettingAssignment> = serde_json::from_value(
            json!([{"key":"delivery.autoMerge","value":{"schema":d.schema_ref(),"value":false}}]),
        )
        .unwrap();
        run_write(&self.s, WriteOptions::fixture(), move |tx| {
            devworks_core::services::settings::stage_proposal(
                tx,
                &context,
                &Roles,
                &ConfigScope::Workspace,
                1,
                &entries,
            )
            .map_err(|e| panic!("stage: {e:?}"))
        })
        .unwrap()
    }
}
fn proposal(result: OperationResult) -> devworks_core::protocol::records::ApprovalViewRecord {
    match result {
        OperationResult::ApprovalsInspect { value }
        | OperationResult::ApprovalsRecordHumanDecision { value }
        | OperationResult::ApprovalsPropose { value } => value,
        r => panic!("unexpected result {r:?}"),
    }
}
#[test]
fn settings_decision_requires_exact_host_human_witness_and_persists_reviewed_snapshot() {
    let f = Fx::new();
    let p = f.stage();
    let inspected = proposal(f.query("approvals.inspect", json!({"proposalId":p.id})));
    assert!(inspected.reviewed_source.is_some());
    let input = json!({
        "proposalId": p.id,
        "expectedRevision": "1",
        "contentDigest": p.body["contentDigest"],
        "decision": "Approve",
        "rationale": "Reviewed the exact change"
    });
    assert!(matches!(
        f.command(
            &f.ctx("user"),
            "approvals.record_human_decision",
            input.clone(),
        ),
        DomainDecision::Refused { fault }
            if fault.code == DomainErrorCode::PermissionDenied
    ));
    let typed = serde_json::from_value(input.clone()).unwrap();
    let bound = HostIngress::new(&f.s)
        .human_decision_context(&f.ctx("user"), &typed)
        .unwrap();
    let mut changed = input.clone();
    changed["rationale"] = json!("Changed after interaction");
    assert!(
        matches!(f.command(&bound,"approvals.record_human_decision",changed),DomainDecision::Refused{fault}if fault.code==DomainErrorCode::PermissionDenied)
    );
    let DomainDecision::Applied { result } =
        f.command(&bound, "approvals.record_human_decision", input)
    else {
        panic!("approval failed")
    };
    assert!(matches!(
        proposal(result).state,
        devworks_core::protocol::records::ApprovalState::Approved
    ));
    let history = proposal(f.query("approvals.inspect", json!({"proposalId":p.id})));
    assert_eq!(history.stale, Some(false));
    assert_eq!(history.rationale.unwrap().0, "Reviewed the exact change");
    let audit = read_snapshot(&f.s, &ReadOptions::default(), |s| {
        s.decisions()
            .human_decision(ApprovalSource::Settings, &p.id)
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        audit.reviewed_snapshot["reviewedSource"]["entries"],
        p.body["entries"]
    );
    assert_eq!(audit.actor, actor("user"));
}
/// A settings proposal is shown exactly wherever it is reviewed, so a value the shared redaction
/// would change (a token in role instructions, a credential in a package index URL) is refused
/// before it is staged, and never appears in `approvals.inspect` or the decision audit. An
/// ordinary value is staged, shown exactly and approved as stored.
#[test]
fn settings_proposals_whose_values_would_be_redacted_are_refused_before_review() {
    let f = Fx::new();
    let instructions = descriptor(AgentRole::ALL[0].instructions_key()).unwrap();
    let index = descriptor("packages.indexSources").unwrap();
    let connections = descriptor("packages.connections").unwrap();
    let connection = |header: &str| {
        json!([{"name":"api","endpointId":"ep1","baseUrl":"https://api.example/v1",
            "credential":{"secretRef":"dwsecret-0123456789abcdefABCDEF"},"credentialHeader":header}])
    };
    let entry = |d: &devworks_core::settings::catalog::SettingDescriptor, value: Value| {
        serde_json::from_value::<SettingAssignment>(
            json!({"key":d.key,"value":{"schema":d.schema_ref(),"value":value}}),
        )
        .unwrap()
    };
    let stage = |entries: Vec<SettingAssignment>| {
        let ctx = f.ctx("agent");
        run_write(&f.s, WriteOptions::fixture(), move |tx| {
            Ok(
                match devworks_core::services::settings::stage_proposal(
                    tx,
                    &ctx,
                    &Roles,
                    &ConfigScope::Workspace,
                    1,
                    &entries,
                ) {
                    Ok(p) => Ok(p),
                    Err(devworks_core::services::settings::Failure::Refused(r)) => Err(r),
                    Err(devworks_core::services::settings::Failure::Storage(e)) => return Err(e),
                },
            )
        })
        .unwrap()
    };
    // A high-confidence token is already refused by settings validation (`credential_value`).
    // A password in a URL or a `password:` value in prose is not a recognised token shape, but
    // the shared redaction would rewrite it: that is now refused too.
    let token = "ghp_0123456789abcdefghijklmnopqrstuvwxyzAB";
    let password = "hunter2-plain-value";
    for (entries, expected) in [
        (
            vec![entry(
                instructions,
                json!(format!("Push with the token {token} when asked.")),
            )],
            ["credential_value", "settings_proposal_unreviewable"].as_slice(),
        ),
        (
            vec![entry(
                index,
                json!([{"location":format!("https://agent:{password}@index.example/devworks"),
                    "publicKey":"a".repeat(64)}]),
            )],
            ["settings_proposal_unreviewable"].as_slice(),
        ),
        (
            vec![entry(
                instructions,
                json!(format!("Log in with password: {password} when asked.")),
            )],
            ["settings_proposal_unreviewable"].as_slice(),
        ),
        // A connection header name is shown as written, but one holding a token is refused.
        (
            vec![entry(
                connections,
                connection("sk-proj0123456789abcdefghijklmn"),
            )],
            ["credential_value", "settings_proposal_unreviewable"].as_slice(),
        ),
    ] {
        match stage(entries.clone()) {
            Err(refusal) => {
                assert_eq!(refusal.code, DomainErrorCode::InvalidArgument);
                assert!(
                    expected.contains(&refusal.target_kind),
                    "{}",
                    refusal.target_kind
                );
            }
            Ok(p) => panic!(
                "a value the redaction would change was staged: {:?}",
                p.body
            ),
        }
    }
    let listed = serde_json::to_string(&f.query(
        "approvals.list",
        json!({"scope":{"kind":"Workspace"},"page":{"limit":20}}),
    ))
    .unwrap();
    assert!(
        !listed.contains(token) && !listed.contains(password),
        "{listed}"
    );

    // A connection's header name and secret reference are metadata, not secrets: the proposal is
    // staged and shown exactly.
    let header = vec![entry(connections, connection("X-Api-Key"))];
    let staged = stage(header.clone()).expect("a connection with a header name is staged");
    let inspected = proposal(f.query("approvals.inspect", json!({"proposalId":staged.id})));
    assert_eq!(
        serde_json::to_value(&inspected).unwrap()["reviewedSource"]["entries"],
        serde_json::to_value(&header).unwrap()
    );

    // An ordinary value is staged, inspected exactly, and approved as stored.
    let plain = vec![entry(
        instructions,
        json!("Prefer small, reviewed changes."),
    )];
    let p = stage(plain.clone()).expect("ordinary instructions are staged");
    let inspected = proposal(f.query("approvals.inspect", json!({"proposalId":p.id})));
    assert_eq!(
        serde_json::to_value(&inspected).unwrap()["reviewedSource"]["entries"],
        serde_json::to_value(&plain).unwrap()
    );
    let wire = serde_json::to_value(&inspected).unwrap();
    let evaluation = &wire["reviewedContent"]["evaluation"];
    let reason = devworks_core::services::evals::adoption::decision_reason(
        evaluation,
        "Keep the reviewed role instructions",
        true,
    )
    .expect("authenticated evaluation override rationale");
    let input = json!({"proposalId":p.id,"expectedRevision":"1","contentDigest":p.body["contentDigest"],"decision":"Approve","rationale":reason});
    let typed = serde_json::from_value(input.clone()).unwrap();
    let bound = HostIngress::new(&f.s)
        .human_decision_context(&f.ctx("user"), &typed)
        .unwrap();
    assert!(matches!(
        f.command(&bound, "approvals.record_human_decision", input),
        DomainDecision::Applied { .. }
    ));
    let audit = read_snapshot(&f.s, &ReadOptions::default(), |s| {
        s.decisions()
            .human_decision(ApprovalSource::Settings, &p.id)
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        audit.reviewed_snapshot["reviewedSource"]["entries"],
        serde_json::to_value(&plain).unwrap()
    );
}

#[test]
fn stale_settings_content_cannot_approve_a_new_revision() {
    let f = Fx::new();
    let p = f.stage();
    let context = f.ctx("user");
    run_write(&f.s, WriteOptions::fixture(), move |tx| {
        let current = tx
            .configuration()
            .current(&ConfigScope::Workspace, "settings")?;
        assert!(current.is_none());
        tx.configuration()
            .append_revision(
                &ConfigScope::Workspace,
                "settings",
                1,
                1,
                json!({"values":{}}),
            )
            .map(|_| ())
    })
    .unwrap();
    let input = json!({"proposalId":p.id,"expectedRevision":"1","contentDigest":p.body["contentDigest"],"decision":"Approve","rationale":"Exact prior change"});
    let typed = serde_json::from_value(input.clone()).unwrap();
    let bound = HostIngress::new(&f.s)
        .human_decision_context(&context, &typed)
        .unwrap();
    assert!(matches!(
        f.command(&bound, "approvals.record_human_decision", input),
        DomainDecision::Refused { .. }
    ));
    assert!(
        read_snapshot(&f.s, &ReadOptions::default(), |s| s
            .decisions()
            .human_decision(ApprovalSource::Settings, &p.id))
        .unwrap()
        .is_none()
    );
}
#[test]
fn list_has_no_more_when_the_rows_equal_the_limit() {
    let f = Fx::new();
    f.stage();
    let OperationResult::ApprovalsList { value } = f.query(
        "approvals.list",
        json!({"scope":{"kind":"Workspace"},"page":{"limit":1}}),
    ) else {
        panic!("not a list");
    };
    assert_eq!(value.items.0.len(), 1);
    assert!(!value.has_more);
    assert!(value.next_cursor.is_none());
}

#[test]
fn large_typed_plan_inspection_uses_frozen_snapshot_and_list_stays_compact_across_restart() {
    let f = Fx::new();
    let plan = json!({
        "content": {
            "artifactId": "artifact",
            "versionId": "version",
            "sha256": "a".repeat(64),
            "byteLength": "1",
            "mediaType": "text/markdown"
        },
        "goals": vec!["x".repeat(30000); 20],
        "requirements": [],
        "acceptance": [],
        "acceptanceTests": [],
        "repositoryIds": []
    });
    let typed: devworks_core::protocol::records::PlanDraft =
        serde_json::from_value(plan.clone()).unwrap();
    let digest = devworks_core::services::work::plan_digest(&typed);
    let saved = plan.clone();
    run_write(&f.s, WriteOptions::fixture(), move |tx| {
        tx.projects().insert_project(&StoredProject {
            id: devworks_core::protocol::ProjectId(id("project")),
            name: "Project".into(),
            description: String::new(),
            lifecycle: "Active".into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 0,
            archive_stop_pending: false,
        })?;
        tx.work().insert_work(&StoredWork {
            id: id("feature"),
            project_id: devworks_core::protocol::ProjectId(id("project")),
            kind: FEATURE.into(),
            parent_feature_id: None,
            status_id: None,
            title: "Feature".into(),
            priority: 0,
            manual_order: 0,
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            created_by: None,
            updated_by: None,
            search_key: "feature".into(),
            caller_ref: None,
            completion: None,
            brief: json!({}),
        })?;
        tx.work().put_feature_plan(
            &StoredFeaturePlan {
                feature_id: id("feature"),
                revision: 1,
                approved: None,
                approved_by: None,
                approved_at_ms: None,
                pending: Some(json!({"draft":saved,"digest":digest})),
                pending_revision: Some(1),
            },
            None,
        )?;
        tx.work().put_proposal(
            &StoredProposal {
                id: id("plan-proposal"),
                feature_id: id("feature"),
                revision: 1,
                plan_revision: 1,
                plan_digest: digest.clone(),
                state: "Pending".into(),
                requested_by: actor("agent"),
                requested_at_ms: T0,
                decided_by: None,
                decided_at_ms: None,
                summary: "Review plan".into(),
                reviewed_snapshot: Some(json!({"draft":saved,"digest":digest})),
            },
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let shown = proposal(f.query("approvals.inspect", json!({"proposalId":"plan-proposal"})));
    let value = serde_json::to_value(shown).unwrap();
    assert_eq!(value["reviewedSource"]["plan"], plan);
    assert!(value.to_string().len() > 524288);
    let listed = f.query(
        "approvals.list",
        json!({"scope":{"kind":"Workspace"},"page":{"limit":20}}),
    );
    assert!(serde_json::to_vec(&listed).unwrap().len() < 2000);
    run_write(&f.s, WriteOptions::fixture(), |tx| {
        let mut slot = tx.work().feature_plan(&id("feature"))?.unwrap();
        slot.revision += 1;
        slot.pending = Some(json!({"draft":{"changed":true},"digest":"changed"}));
        slot.pending_revision = Some(2);
        tx.work().put_feature_plan(&slot, Some(1))
    })
    .unwrap();
    let shown = proposal(f.query("approvals.inspect", json!({"proposalId":"plan-proposal"})));
    assert_eq!(
        serde_json::to_value(&shown).unwrap()["reviewedSource"]["plan"],
        plan
    );
    assert_eq!(shown.stale, Some(true));
    let Fx { h, s, cases, n } = f;
    drop(s);
    let reopened = h.store();
    let f = Fx {
        h,
        s: reopened,
        cases,
        n,
    };
    let shown = proposal(f.query("approvals.inspect", json!({"proposalId":"plan-proposal"})));
    assert_eq!(
        serde_json::to_value(shown).unwrap()["reviewedSource"]["plan"],
        plan
    );
}
#[test]
fn legal_multibyte_settings_snapshot_exceeds_dynamic_json_but_inspects_without_truncation() {
    let f = Fx::new();
    let entries = AgentRole::ALL
        .iter()
        .map(|role| {
            let d = descriptor(role.instructions_key()).unwrap();
            serde_json::from_value::<SettingAssignment>(
                json!({"key":d.key,"value":{"schema":d.schema_ref(),"value":"界".repeat(65536)}}),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let wanted = serde_json::to_value(&entries).unwrap();
    assert!(wanted.to_string().len() > 1048576);
    let ctx = f.ctx("agent");
    let p = run_write(&f.s, WriteOptions::fixture(), move |tx| {
        devworks_core::services::settings::stage_proposal(
            tx,
            &ctx,
            &Roles,
            &ConfigScope::Workspace,
            1,
            &entries,
        )
        .map_err(|e| panic!("source refused legal instructions: {e:?}"))
    })
    .unwrap();
    let shown = proposal(f.query("approvals.inspect", json!({"proposalId":p.id})));
    assert_eq!(
        serde_json::to_value(shown).unwrap()["reviewedSource"]["entries"],
        wanted
    );
    let list = f.query(
        "approvals.list",
        json!({"scope":{"kind":"Workspace"},"page":{"limit":20}}),
    );
    assert!(serde_json::to_vec(&list).unwrap().len() < 2000);
}
#[test]
fn saved_project_archive_preserves_workspace_agent_scope_and_replays_exact_receipt() {
    let f = Fx::new();
    let human = f.ctx("user");
    let agent = f.ctx("agent");
    run_write(&f.s, WriteOptions::fixture(), move |tx| {
        devworks_core::authority::service::bind_principal(
            tx,
            &human,
            NewPrincipalBinding {
                actor: actor("agent"),
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::WorkspaceCoordinator),
                project_id: None,
                tool_families: None,
                bound_by: actor("user"),
            },
            None,
        )
        .unwrap();
        tx.projects().insert_project(&StoredProject {
            id: devworks_core::protocol::ProjectId(id("project")),
            name: "Project".into(),
            description: String::new(),
            lifecycle: "Active".into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: None,
            deleted_at_ms: None,
            archive_epoch: 0,
            archive_stop_pending: false,
        })
    })
    .unwrap();
    let input = json!({"projectId":"project","expectedRevision":"1"});
    let decoded =
        devworks_core::services::approvals::requests::decode("projects.archive", 1, &input, true)
            .unwrap();
    let digest = decoded.fingerprint.as_str().to_owned();
    let DomainDecision::Applied { result } = f.command(
        &agent,
        "approvals.propose",
        json!({
            "scope": {"kind": "Project", "projectId": "project"},
            "operationKind": "projects.archive",
            "target": {"id": "project", "revision": "1"},
            "contentDigest": digest,
            "summary": "caller text is not authoritative",
            "payload": {
                "kind": "SavedOperation",
                "schemaRevision": "1",
                "input": input
            }
        }),
    ) else {
        panic!("stage archive failed")
    };
    let p = proposal(result);
    assert_ne!(p.summary.0, "caller text is not authoritative");
    let decision = json!({"proposalId":p.id,"expectedRevision":"1","contentDigest":digest,"decision":"Approve","rationale":"Archive this exact project"});
    let typed = serde_json::from_value(decision.clone()).unwrap();
    let bound = HostIngress::new(&f.s)
        .human_decision_context(&f.ctx("user"), &typed)
        .unwrap();
    assert!(matches!(
        f.command(&bound, "approvals.record_human_decision", decision),
        DomainDecision::Applied { .. }
    ));
    let r = read_snapshot(&f.s, &ReadOptions::default(), |s| {
        s.decisions().approval_resume(&p.id)
    })
    .unwrap()
    .unwrap();
    let marker = read_snapshot(&f.s, &ReadOptions::default(), |s| {
        s.decisions().approval(&p.id)
    })
    .unwrap()
    .unwrap();
    assert_eq!(marker.author_kind, PrincipalKind::Agent);
    assert_eq!(r.principal, actor("agent"));
    assert_eq!(r.invocation["project"], Value::Null);
    let frame = devworks_core::services::approvals::requests::frame(
        "projects.archive",
        1,
        &input,
        r.request_key.as_str(),
    )
    .unwrap();
    let agent = agent.with_authority_source(r.grant_id.unwrap());
    let authority = devworks_core::authority::HostAuthority {
        store: &f.s,
        clock: &*f.h.clock,
        protected_branches: &[],
    };
    let gateway = devworks_core::gateway::Gateway {
        authority: &authority,
        store: &f.s,
        ids: &*f.h.ids,
    };
    let first = f
        .cases
        .command(
            &gateway,
            &agent,
            "projects.archive",
            frame.to_string().as_bytes(),
        )
        .unwrap();
    assert!(
        matches!(first,CommandReply::Recorded{receipt,..}if matches!(receipt.decision,DomainDecision::Applied{..}))
    );
    let again = f
        .cases
        .command(
            &gateway,
            &agent,
            "projects.archive",
            frame.to_string().as_bytes(),
        )
        .unwrap();
    assert!(matches!(
        again,
        CommandReply::Recorded { replayed: true, .. }
    ));
    let service = ApprovalService::new(
        f.h.ids.clone(),
        f.h.clock.clone(),
        Arc::new(Roles),
        Arc::new(ControlService::new(f.h.ids.clone())),
    )
    .with_catalog(devworks_core::services::approvals::ApprovalCatalog::qualified(&f.cases))
    .with_owners(Arc::new(
        devworks_core::services::approvals::owner_preview::NativeOwnerPreviews::default().register(
            Arc::new(devworks_core::services::projects::ProjectApprovals),
        ),
    ));
    let devworks_core::services::approvals::ResumePreparation::Ready(request) =
        service.prepare_resume(&f.s, &p.id).unwrap()
    else {
        panic!("pending resume")
    };
    let unknown = Ok(CommandReply::CommandStatusUnknown {
        protocol: devworks_core::protocol::Protocol::Draft1,
        request_key: devworks_core::protocol::RequestKey(r.request_key.clone()),
        correlation_id: devworks_core::protocol::CorrelationId(id("lost-ack")),
    });
    service.settle_resume(&f.s, &request, &unknown).unwrap();
    assert_eq!(
        read_snapshot(&f.s, &ReadOptions::default(), |s| s
            .decisions()
            .approval_resume(&p.id))
        .unwrap()
        .unwrap()
        .state,
        "Unknown"
    );
    let human = f.ctx("user");
    run_write(&f.s, WriteOptions::fixture(), move |tx| {
        devworks_core::authority::service::revoke_principal(tx, &human, &actor("agent"), 1)
            .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))?;
        Ok(())
    })
    .unwrap();
    let devworks_core::services::approvals::ResumePreparation::Ready(request) =
        service.prepare_resume(&f.s, &p.id).unwrap()
    else {
        panic!("exact receipt remains recoverable")
    };
    let refused = f.cases.command(
        &gateway,
        &request.context,
        &request.operation,
        &request.frame,
    );
    assert!(matches!(
        refused,
        Ok(CommandReply::Rejected {
            code: devworks_core::protocol::Rejection::PermissionDenied,
            ..
        })
    ));
    service.settle_resume(&f.s, &request, &refused).unwrap();
    assert_eq!(
        read_snapshot(&f.s, &ReadOptions::default(), |s| s
            .decisions()
            .approval_resume(&p.id))
        .unwrap()
        .unwrap()
        .state,
        "Admitted",
        "a new authority denial does not erase the prior durable exact applied receipt"
    );
}

#[test]
fn protected_context_requires_the_exact_human_decision_at_dispatch() {
    use devworks_core::services::approvals::disclosure::{self, Admission, Destination, Request};
    let f = Fx::new();
    run_write(&f.s, WriteOptions::fixture(), |tx| {
        tx.sessions().insert_session(&StoredSession {
            id: id("conversation"),
            conversation_id: id("thread"),
            agent_id: actor("agent"),
            project_id: None,
            root_id: None,
            title: "Home".into(),
            context_epoch: 0,
            revision: 1,
            created_by: actor("user"),
            created_at_ms: T0,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })?;
        tx.router().put_session_pin(
            &StoredPin {
                session_id: id("conversation"),
                pin_id: id("initial-local"),
                revision: 1,
                model_id: id(&"a".repeat(64)),
                connection_id: id("embedded-local"),
                intent: json!({"kind":"Tier","tier":"High"}).to_string(),
                requested_effort: "Default".into(),
                effective_effort: "Default".into(),
                required_capabilities: vec![],
                reason: "Initial".into(),
                replaced_pin_id: None,
                updated_at_ms: T0,
                upstream_model_id: Some("a".repeat(64)),
                endpoint_profile: Some("EmbeddedLocal".into()),
                identity_origin: "Resolved".into(),
            },
            None,
        )?;
        for (connection, endpoint) in [("remote", "https://a.test"), ("other", "https://b.test")] {
            tx.router().put_connection(
                &StoredConnection {
                    id: id(connection),
                    name: connection.into(),
                    profile: "CompatibleChat".into(),
                    endpoint: endpoint.into(),
                    enabled: true,
                    local_free: false,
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
                    healthy: None,
                    checked_at_ms: None,
                    revision: 1,
                    created_at_ms: T0,
                    updated_at_ms: T0,
                },
                None,
            )?;
        }
        Ok(())
    })
    .unwrap();
    let request = Request {
        session: id("conversation"),
        purpose: "Conversation".into(),
        conversation_intent: Some(devworks_core::protocol::records::RouteIntent::Model {
            model_id: id("chat"),
        }),
        input_digest: "b".repeat(64),
        destination: Destination::Provider {
            connection: id("remote"),
            model: id("chat"),
        },
        intent: json!({"kind":"Model","modelId":"chat"}),
    };
    let prepare = |r: &Request| {
        let r = r.clone();
        let ctx = f.ctx("agent").with_session(id("conversation"));
        run_write(&f.s, WriteOptions::fixture(), move |tx| {
            disclosure::prepare(tx, &ctx, &r)
        })
    };
    let dispatch = |r: &Request, approval: Option<&Id>| {
        let r = r.clone();
        let approval = approval.cloned();
        run_write(&f.s, WriteOptions::fixture(), move |tx| {
            disclosure::dispatch(tx, &r, approval.as_ref())
        })
    };
    let decide = |pid: &Id, decision: &str| {
        let inspected = proposal(f.query("approvals.inspect", json!({"proposalId":pid})));
        let input = json!({"proposalId":pid,"expectedRevision":"1","contentDigest":inspected.content_digest,
            "decision":decision,"rationale":"Reviewed exact destination and session sequence."});
        let owner = HostIngress::new(&f.s).context(
            actor("user"),
            PrincipalKind::Human,
            id("review"),
            id("desktop-ui"),
            Counter::new(f.s.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        );
        let bound = HostIngress::new(&f.s)
            .human_decision_context(&owner, &serde_json::from_value(input.clone()).unwrap())
            .unwrap();
        assert!(matches!(
            f.command(&bound, "approvals.record_human_decision", input),
            DomainDecision::Applied { .. }
        ));
    };
    let select = |connection: &'static str| {
        run_write(&f.s, WriteOptions::fixture(), move |tx| {
            let mut pin = tx.router().session_pin(&id("conversation"))?.unwrap();
            let before = pin.revision;
            pin.replaced_pin_id = Some(pin.pin_id);
            pin.pin_id = id(&format!("selected-{connection}-{before}"));
            pin.revision += 1;
            pin.model_id = id("chat");
            pin.upstream_model_id = Some("chat".into());
            pin.connection_id = id(connection);
            pin.endpoint_profile = Some("CompatibleChat".into());
            pin.intent = json!({"kind":"Model","modelId":"chat"}).to_string();
            pin.reason = "SelectionChanged".into();
            tx.router().put_session_pin(&pin, Some(before)).map(|_| ())
        })
        .unwrap();
    };
    assert!(prepare(&request).is_err());
    assert!(dispatch(&request, None).is_err());
    select("remote");
    let mut mismatched = request.clone();
    mismatched.conversation_intent = Some(devworks_core::protocol::records::RouteIntent::Model {
        model_id: id("unselected"),
    });
    assert!(prepare(&mismatched).is_err());
    let Admission::Pending(id1) = prepare(&request).unwrap() else {
        panic!("missing review");
    };
    assert!(dispatch(&request, Some(&id1)).is_err());
    decide(&id1, "Approve");
    run_write(&f.s,WriteOptions::fixture(),|tx|{
        let mut s=tx.sessions().session(&id("conversation"))?.unwrap();
        tx.sessions().insert_entry(&StoredEntry{session_id:s.id.clone(),sequence:s.next_sequence,entry_id:id("later-message"),
            batch_id:id("later-batch"),context_epoch:s.context_epoch,actor:actor("user"),kind:"UserMessage".into(),
            created_at_ms:T0,body:json!({"kind":"UserMessage","content":[{"kind":"Text","text":"Later Home input"}]})})?;
        s.next_sequence+=1;s.revision+=1;tx.sessions().update_session(&s)
    }).unwrap();
    assert!(dispatch(&request, Some(&id1)).is_err());
    let Admission::Pending(id2) = prepare(&request).unwrap() else {
        panic!("stale approval");
    };
    decide(&id2, "Approve");
    let mut changed = request.clone();
    changed.input_digest = "d".repeat(64);
    assert!(dispatch(&changed, Some(&id2)).is_err());
    changed = request.clone();
    changed.purpose = "Vision".into();
    assert!(dispatch(&changed, Some(&id2)).is_err());
    dispatch(&request, Some(&id2)).unwrap();
    assert!(dispatch(&request, Some(&id2)).is_err());
    changed = request.clone();
    changed.input_digest = "e".repeat(64);
    assert!(matches!(
        prepare(&changed).unwrap(),
        Admission::Allowed(None)
    ));
    changed.destination = Destination::Provider {
        connection: id("other"),
        model: id("chat"),
    };
    assert!(prepare(&changed).is_err());
    select("other");
    assert!(dispatch(&request, None).is_err());
    let Admission::Pending(id3) = prepare(&changed).unwrap() else {
        panic!("new destination");
    };
    decide(&id3, "Reject");
    assert!(dispatch(&changed, Some(&id3)).is_err());
    assert!(dispatch(&changed, None).is_err());
    // An approved auxiliary use never opens a conversational lane or authorizes a replay.
    let mut vision = request.clone();
    vision.purpose = "Vision".into();
    let Admission::Pending(once) = prepare(&vision).unwrap() else {
        panic!("auxiliary review");
    };
    decide(&once, "Approve");
    dispatch(&vision, Some(&once)).unwrap();
    assert!(prepare(&vision).is_err());
    let mut cancelled = vision.clone();
    cancelled.input_digest = "0".repeat(64);
    let poll = std::cell::Cell::new(0);
    assert!(matches!(
        disclosure::await_owner(&f.s, &f.ctx("agent"), &cancelled, || {
            poll.set(poll.get() + 1);
            poll.get() > 1
        }),
        Err(StorageError::Cancelled)
    ));
    assert!(prepare(&cancelled).is_err());

    // Children get separate source scopes, even when the parent already approved this provider.
    f.h.raw().execute_batch("INSERT INTO projects(id,title,lifecycle,revision,scope_revision,created_at)
        VALUES('project','Project','Active',1,1,1);
        INSERT INTO work_items(id,project_id,kind,title,priority,manual_order,revision,scope_revision,created_at,brief_json)
        VALUES('work','project','issue','Work',1,0,1,1,1,'{}');
        INSERT INTO assignments(id,root_id,work_id,parent_id,session_id,state,generation,slot_held,revision,created_at,purpose)
        VALUES('parent','work','work',NULL,'conversation','Completed',1,0,1,0,'Primary');").unwrap();
    use devworks_core::protocol::records::HostedAgentSelection;
    use devworks_core::protocol::{AssignmentId, ProjectId};
    for (child, connector) in [
        (
            "claude-child",
            HostedAgentSelection::ClaudeCode {
                model: id("claude"),
                worktree: None,
                worktree_revision: None,
            },
        ),
        (
            "antigravity-child",
            HostedAgentSelection::Antigravity {
                model: id("gemini"),
                thinking: Some(id("high")),
                worktree: None,
                worktree_revision: None,
            },
        ),
    ] {
        let connector_for_db = connector.clone();
        run_write(&f.s, WriteOptions::fixture(), move |tx| {
            let mut session = tx.sessions().session(&id("conversation"))?.unwrap();
            session.id = id(child);
            session.conversation_id = id(child);
            session.project_id = Some(ProjectId(id("project")));
            session.revision = 1;
            session.next_sequence = 1;
            tx.sessions().insert_session(&session)?;
            tx.sessions()
                .bind_hosted_agent(&session.id, &connector_for_db)
        })
        .unwrap();
        f.h.raw().execute("INSERT INTO assignments(id,root_id,work_id,parent_id,session_id,state,generation,slot_held,revision,created_at,purpose)
            VALUES(?1,'work','work','parent',?1,'Ready',1,0,1,0,'Child')",[child]).unwrap();
        let context = f
            .ctx("agent")
            .with_lineage(Some(ProjectId(id("project"))), None, None)
            .with_session(id(child));
        let mut native = request.clone();
        native.session = id(child);
        native.purpose = "Vision".into();
        let stage = |r: &Request| {
            let r = r.clone();
            let ctx = context.clone();
            run_write(&f.s, WriteOptions::fixture(), move |tx| {
                disclosure::prepare(tx, &ctx, &r)
            })
        };
        let Admission::Pending(native_id) = stage(&native).unwrap() else {
            panic!("parent approval leaked");
        };
        let hosted = Request {
            session: id(child),
            purpose: "HostedDelegation".into(),
            conversation_intent: None,
            input_digest: "e".repeat(64),
            intent: json!({"turn":child}),
            destination: Destination::Delegation {
                assignment: AssignmentId(id(child)),
                connector,
            },
        };
        let Admission::Pending(hosted_id) = stage(&hosted).unwrap() else {
            panic!("missing hosted review");
        };
        assert_ne!(native_id, hosted_id);
        assert!(dispatch(&hosted, Some(&native_id)).is_err());
        let prompt = |r: &Request, approval: Option<Id>| {
            let ctx = context.clone();
            let r = r.clone();
            run_write(&f.s, WriteOptions::fixture(), move |tx| {
                disclosure::hosted_prompt(
                    tx,
                    &ctx,
                    Some(&disclosure::HostedClearance {
                        request: r,
                        approval,
                    }),
                )
            })
        };
        assert!(prompt(&hosted, None).is_err());
        decide(&hosted_id, "Approve");
        let mut changed = hosted.clone();
        changed.input_digest = "a".repeat(64);
        assert!(prompt(&changed, Some(hosted_id.clone())).is_err());
        prompt(&hosted, Some(hosted_id.clone())).unwrap();
        assert!(prompt(&hosted, Some(hosted_id)).is_err());
    }
}
